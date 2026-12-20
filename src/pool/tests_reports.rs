use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use serde_json::json;

use super::harness::{harness, FakeClient, PromptHook, PromptOutcome};
use super::{lock, Pool, SendOptions};
use crate::agent_client::{BoxFuture, PromptError};
use crate::types::LaneState;

fn first_client(clients: &Arc<Mutex<Vec<Arc<FakeClient>>>>) -> Arc<FakeClient> {
    lock(clients)
        .first()
        .cloned()
        .expect("the first send spawned a client")
}

fn emit_text_prompt(client: &Arc<FakeClient>, text: impl Into<String>) {
    let text = text.into();
    let emitter = Arc::clone(client);
    let hook: PromptHook = Arc::new(move |_, _| {
        let emitter = Arc::clone(&emitter);
        let text = text.clone();
        let future: BoxFuture<Result<PromptOutcome, PromptError>> = Box::pin(async move {
            emitter.emit_chunk(&text);
            Ok(PromptOutcome {
                stop_reason: "end_turn".to_owned(),
                ..PromptOutcome::default()
            })
        });
        future
    });
    client.set_prompt_impl(Some(hook));
}

fn clear_directory(directory: &Path) {
    for entry in fs::read_dir(directory).expect("reports directory is readable") {
        let entry = entry.expect("report directory entry is readable");
        fs::remove_file(entry.path()).expect("warm-up report is removed");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn turn_text_concatenates_only_that_turns_agent_message_chunk_updates() {
    let h = harness();
    let clients = Arc::clone(&h.clients);
    let pool = Pool::new(h.deps);

    let first = pool.send("/repo", "one", SendOptions::default()).await;
    assert_eq!(first.summary.as_deref(), Some("chunk onechunk two"));

    let client = first_client(&clients);
    emit_text_prompt(&client, "second turn only");
    let second = pool.send("/repo", "two", SendOptions::default()).await;
    assert_eq!(second.summary.as_deref(), Some("second turn only"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_done_result_exposes_a_summary_instead_of_text() {
    let h = harness();
    let pool = Pool::new(h.deps);

    let result = pool.send("/repo", "hello", SendOptions::default()).await;

    assert_eq!(result.text, None);
    assert_eq!(result.summary.as_deref(), Some("chunk onechunk two"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_summary_line_supplies_the_summary() {
    let h = harness();
    let clients = Arc::clone(&h.clients);
    let pool = Pool::new(h.deps);
    pool.send("/repo", "warm", SendOptions::default()).await;

    let client = first_client(&clients);
    emit_text_prompt(&client, "details\nSUMMARY:   did X  \ntrailing");
    let result = pool.send("/repo", "work", SendOptions::default()).await;

    assert_eq!(result.summary.as_deref(), Some("did X"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_long_text_without_a_summary_line_truncates_to_300_chars() {
    let h = harness();
    let clients = Arc::clone(&h.clients);
    let pool = Pool::new(h.deps);
    pool.send("/repo", "warm", SendOptions::default()).await;
    let expected = "012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789";

    let client = first_client(&clients);
    emit_text_prompt(&client, format!("{expected}{}", "x".repeat(700)));
    let result = pool.send("/repo", "work", SendOptions::default()).await;

    assert_eq!(result.summary.as_deref(), Some(expected));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_long_cjk_text_truncates_to_300_chars_not_bytes() {
    let h = harness();
    let clients = Arc::clone(&h.clients);
    let pool = Pool::new(h.deps);
    pool.send("/repo", "warm", SendOptions::default()).await;
    let text = "漢".repeat(3000);

    let client = first_client(&clients);
    emit_text_prompt(&client, text.clone());
    let result = pool.send("/repo", "work", SendOptions::default()).await;

    assert_eq!(result.summary.as_deref(), Some("漢".repeat(300).as_str()));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_done_result_writes_its_full_text_to_reports_dir() {
    let mut h = harness();
    let reports = tempfile::tempdir().expect("temporary reports directory");
    h.deps.reports_dir = Some(reports.path().to_string_lossy().into_owned());
    let clients = Arc::clone(&h.clients);
    let pool = Pool::new(h.deps);
    pool.send("/repo", "warm", SendOptions::default()).await;
    clear_directory(reports.path());
    let full_text = "the full report body";

    let client = first_client(&clients);
    emit_text_prompt(&client, full_text);
    let result = pool.send("/repo", "work", SendOptions::default()).await;

    let files: Vec<String> = fs::read_dir(reports.path())
        .expect("reports directory is readable")
        .map(|entry| {
            entry
                .expect("report directory entry is readable")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert_eq!(files.len(), 1);
    let report = result.report.expect("done result names its report");
    assert_eq!(
        report,
        reports.path().join(&files[0]).to_string_lossy().into_owned()
    );
    assert_eq!(
        fs::read_to_string(&report).expect("report file is readable"),
        full_text
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&report)
            .expect("report file metadata is readable")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn writing_a_report_deletes_reports_older_than_7_days_and_keeps_newer_ones() {
    let mut h = harness();
    let reports = tempfile::tempdir().expect("temporary reports directory");
    h.deps.reports_dir = Some(reports.path().to_string_lossy().into_owned());
    let clients = Arc::clone(&h.clients);
    let pool = Pool::new(h.deps);
    pool.send("/repo", "warm", SendOptions::default()).await;
    clear_directory(reports.path());

    let old_path = reports.path().join("old.md");
    let recent_path = reports.path().join("recent.md");
    fs::write(&old_path, "old").expect("old report fixture is written");
    fs::write(&recent_path, "recent").expect("recent report fixture is written");
    let now = SystemTime::now();
    let old_time = now
        .checked_sub(Duration::from_secs(8 * 24 * 60 * 60))
        .expect("eight days ago is representable");
    let recent_time = now
        .checked_sub(Duration::from_secs(6 * 24 * 60 * 60))
        .expect("six days ago is representable");
    let old_times = fs::FileTimes::new()
        .set_accessed(old_time)
        .set_modified(old_time);
    fs::OpenOptions::new()
        .write(true)
        .open(&old_path)
        .expect("old report fixture opens")
        .set_times(old_times)
        .expect("old report fixture time is set");
    let recent_times = fs::FileTimes::new()
        .set_accessed(recent_time)
        .set_modified(recent_time);
    fs::OpenOptions::new()
        .write(true)
        .open(&recent_path)
        .expect("recent report fixture opens")
        .set_times(recent_times)
        .expect("recent report fixture time is set");

    let client = first_client(&clients);
    emit_text_prompt(&client, "body");
    let result = pool.send("/repo", "work", SendOptions::default()).await;

    let report = result.report.expect("done result names its report");
    let report_name = Path::new(&report)
        .file_name()
        .expect("report path has a file name")
        .to_string_lossy()
        .into_owned();
    let mut names: Vec<String> = fs::read_dir(reports.path())
        .expect("reports directory is readable")
        .map(|entry| {
            entry
                .expect("report directory entry is readable")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    names.sort();
    let mut expected = vec![report_name, "recent.md".to_owned()];
    expected.sort();
    assert_eq!(names, expected);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_done_result_whose_report_cannot_be_written_returns_the_full_text_inline() {
    let mut h = harness();
    let reports = tempfile::tempdir().expect("temporary reports directory");
    let blocker = reports.path().join("a-file");
    fs::write(&blocker, "not a directory").expect("blocker fixture is written");
    h.deps.reports_dir = Some(blocker.join("reports").to_string_lossy().into_owned());
    let clients = Arc::clone(&h.clients);
    let pool = Pool::new(h.deps);
    pool.send("/repo", "warm", SendOptions::default()).await;
    let full_text = "the full report body";

    let client = first_client(&clients);
    emit_text_prompt(&client, full_text);
    let result = pool.send("/repo", "work", SendOptions::default()).await;

    assert_eq!(result.report, None);
    assert_eq!(result.text.as_deref(), Some(full_text));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lane_name_with_path_segments_still_writes_its_report_inside_reports_dir() {
    let mut h = harness();
    let reports = tempfile::tempdir().expect("temporary reports directory");
    let inner = reports.path().join("inner");
    h.deps.reports_dir = Some(inner.to_string_lossy().into_owned());
    let clients = Arc::clone(&h.clients);
    let pool = Pool::new(h.deps);
    let lane = SendOptions {
        lane: Some("../escape".into()),
        ..SendOptions::default()
    };
    pool.send("/repo", "warm", lane.clone()).await;
    clear_directory(&inner);

    let client = first_client(&clients);
    emit_text_prompt(&client, "body");
    let result = pool.send("/repo", "work", lane).await;

    let report = result.report.expect("done result names its report");
    assert_eq!(Path::new(&report).parent(), Some(inner.as_path()));
    let entries: Vec<String> = fs::read_dir(reports.path())
        .expect("reports directory is readable")
        .map(|entry| {
            entry
                .expect("report directory entry is readable")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert_eq!(entries, vec!["inner".to_owned()]);
}

#[tokio::test(flavor = "multi_thread")]
async fn status_exposes_the_lanes_recent_update_tail_only_when_verbose() {
    let h = harness();
    let pool = Pool::new(h.deps);

    assert_eq!(pool.status("/repo", None, false).updates_tail, None);

    pool.send("/repo", "hello", SendOptions::default()).await;
    assert_eq!(pool.status("/repo", None, false).updates_tail, None);

    let status = pool.status("/repo", None, true);
    assert_eq!(status.state, LaneState::Idle);
    assert_eq!(
        status.updates_tail,
        Some(vec![
            json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "chunk one" }
            }),
            json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "chunk two" }
            }),
        ])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn status_keeps_the_last_turns_blocked_list_so_a_lost_result_cannot_hide_a_denial() {
    let h = harness();
    let clients = Arc::clone(&h.clients);
    let pool = Pool::new(h.deps);

    assert_eq!(pool.status("/repo", None, false).blocked, None);

    pool.send("/repo", "hello", SendOptions::default()).await;
    let entry = "HARD BLOCK — execute denied by devin config: git push origin main";
    first_client(&clients).emit_blocked(entry);

    assert_eq!(
        pool.status("/repo", None, false).blocked,
        Some(vec![entry.to_owned()])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn session_config_frames_never_enter_the_update_tail() {
    let h = harness();
    let clients = Arc::clone(&h.clients);
    let pool = Pool::new(h.deps);

    pool.send("/repo", "hello", SendOptions::default()).await;
    let client = first_client(&clients);
    client.emit_update(json!({
        "sessionUpdate": "available_commands_update",
        "availableCommands": ["x"]
    }));
    client.emit_update(json!({
        "sessionUpdate": "config_option_update",
        "options": ["y"]
    }));

    let tail = pool
        .status("/repo", None, true)
        .updates_tail
        .unwrap_or_default();
    assert_eq!(tail.len(), 2);
    assert!(
        !serde_json::to_string(&tail)
            .expect("update tail serializes")
            .contains("config_option_update")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_oversized_update_is_replaced_by_a_size_marker_in_the_tail() {
    let h = harness();
    let clients = Arc::clone(&h.clients);
    let pool = Pool::new(h.deps);

    pool.send("/repo", "hello", SendOptions::default()).await;
    first_client(&clients).emit_update(json!({
        "sessionUpdate": "tool_call",
        "blob": "z".repeat(200_000)
    }));

    let tail = pool
        .status("/repo", None, true)
        .updates_tail
        .unwrap_or_default();
    assert!(
        serde_json::to_string(&tail)
            .expect("update tail serializes")
            .len()
            < 5000
    );
    assert_eq!(
        tail.last()
            .and_then(|update| update.get("sessionUpdate"))
            .and_then(|kind| kind.as_str()),
        Some("tool_call")
    );
}
