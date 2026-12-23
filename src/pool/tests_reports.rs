use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use serde_json::{json, Value};

use super::harness::{harness, FakeClient, PromptHook, PromptOutcome};
use super::{lock, Pool, SendOptions};
use crate::agent_client::{BoxFuture, PromptError};
use crate::types::{LaneState, TurnResult};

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

const DENIED: &str = "SOFT BLOCK — execute denied by bridge policy (rm outside the repo): cd build\nmake all\nrm -rf /srv/cache";

/// A pool that writes reports to `reports_dir`, whose next turn runs `turn` and then ends.
async fn pool_with_turn(
    reports_dir: &Path,
    turn: impl Fn(&FakeClient) + Send + Sync + 'static,
) -> Pool {
    let mut h = harness();
    h.deps.reports_dir = Some(reports_dir.to_string_lossy().into_owned());
    let clients = Arc::clone(&h.clients);
    let pool = Pool::new(h.deps);
    pool.send("/repo", "warm", SendOptions::default()).await;
    let client = first_client(&clients);
    let emitter = Arc::clone(&client);
    let hook: PromptHook = Arc::new(move |_, _| {
        turn(&emitter);
        let future: BoxFuture<Result<PromptOutcome, PromptError>> = Box::pin(async {
            Ok(PromptOutcome { stop_reason: "end_turn".to_owned(), ..PromptOutcome::default() })
        });
        future
    });
    client.set_prompt_impl(Some(hook));
    pool
}

/// The result of one turn and the report it wrote.
async fn turn_report(
    turn: impl Fn(&FakeClient) + Send + Sync + 'static,
) -> (TurnResult, String) {
    let reports = tempfile::tempdir().expect("temporary reports directory");
    let pool = pool_with_turn(reports.path(), turn).await;
    let result = pool.send("/repo", "work", SendOptions::default()).await;
    let report = result.report.as_deref().expect("done result names its report");
    let written = fs::read_to_string(report).expect("report file is readable");
    (result, written)
}

fn start_call(id: &str, command: &str) -> Value {
    json!({
        "sessionUpdate": "tool_call",
        "toolCallId": id,
        "kind": "execute",
        "status": "in_progress",
        "rawInput": { "command": command }
    })
}

fn end_call(id: &str, status: &str) -> Value {
    json!({ "sessionUpdate": "tool_call_update", "toolCallId": id, "status": status })
}

#[tokio::test(flavor = "multi_thread")]
async fn a_report_names_a_denied_script_and_its_completed_retry_without_the_denied_line() {
    let (result, report) = turn_report(|client| {
        client.emit_update(start_call("denied", "cd build\nmake all\nrm -rf /srv/cache"));
        client.emit_blocked(DENIED);
        client.emit_update(end_call("denied", "failed"));
        client.emit_update(start_call("retry", "cd build\nmake all"));
        client.emit_update(end_call("retry", "completed"));
        client.emit_chunk("built it");
    })
    .await;

    assert_eq!(
        report,
        format!("built it\n\n## Denied in this turn\n\n{DENIED}\n\nRetried after this denial, completed:\ncd build\nmake all\n")
    );
    assert_eq!(result.summary.as_deref(), Some("built it"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_report_names_no_retry_for_an_unrelated_a_failed_or_an_earlier_command() {
    // "make all tests" has two of its three words in the denied entry.
    for (command, status, before_denial) in [
        ("make all tests", "completed", false),
        ("cd build\nmake all", "failed", false),
        ("cd build\nmake all", "completed", true),
    ] {
        let (_, report) = turn_report(move |client| {
            if before_denial {
                client.emit_update(start_call("other", command));
            }
            client.emit_blocked(DENIED);
            if !before_denial {
                client.emit_update(start_call("other", command));
            }
            client.emit_update(end_call("other", status));
            client.emit_chunk("stopped");
        })
        .await;

        assert_eq!(
            report,
            format!("stopped\n\n## Denied in this turn\n\n{DENIED}\n"),
            "{command:?} {status} before_denial: {before_denial}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_report_puts_a_retry_under_the_denials_before_it_only() {
    let first = "HARD BLOCK — execute denied by bridge policy: git push origin main";
    let second = "HARD BLOCK — execute denied by bridge policy: git push origin next";
    let (_, report) = turn_report(move |client| {
        client.emit_blocked(first);
        // Three of its four words are in the denied entry.
        client.emit_update(start_call("retry", "git push origin fork"));
        client.emit_update(end_call("retry", "completed"));
        client.emit_blocked(second);
        client.emit_chunk("pushed");
    })
    .await;

    assert_eq!(
        report,
        format!("pushed\n\n## Denied in this turn\n\n{first}\n\nRetried after this denial, completed:\ngit push origin fork\n\n{second}\n")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_without_denials_reports_only_its_text_after_a_turn_that_had_one() {
    let reports = tempfile::tempdir().expect("temporary reports directory");
    let denied = Arc::new(Mutex::new(false));
    let pool = pool_with_turn(reports.path(), move |client| {
        if !std::mem::replace(&mut *lock(&denied), true) {
            client.emit_blocked(DENIED);
        }
        client.emit_update(start_call("build", "cd build\nmake all"));
        client.emit_update(end_call("build", "completed"));
        client.emit_chunk("built it");
    })
    .await;
    let first = pool.send("/repo", "work", SendOptions::default()).await;
    assert_eq!(first.blocked, Some(vec![DENIED.to_owned()]));
    clear_directory(reports.path());

    let second = pool.send("/repo", "work", SendOptions::default()).await;

    let report = second.report.expect("done result names its report");
    assert_eq!(fs::read_to_string(report).expect("report file is readable"), "built it");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_denial_with_no_agent_text_still_writes_a_report() {
    let (result, report) = turn_report(|client| client.emit_blocked(DENIED)).await;

    assert_eq!(report, format!("## Denied in this turn\n\n{DENIED}\n"));
    assert_eq!(result.summary.as_deref(), Some(""));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_inline_text_names_the_denial_when_the_report_cannot_be_written() {
    let folder = tempfile::tempdir().expect("temporary directory");
    let file = folder.path().join("file");
    fs::write(&file, "").expect("a file stands where the reports folder should be");
    let pool = pool_with_turn(&file, |client| {
        client.emit_blocked(DENIED);
        client.emit_chunk("stopped");
    })
    .await;

    let result = pool.send("/repo", "work", SendOptions::default()).await;

    assert_eq!(result.report, None);
    assert_eq!(
        result.text,
        Some(format!("stopped\n\n## Denied in this turn\n\n{DENIED}\n"))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_report_names_a_retry_when_the_denials_arrive_only_at_the_end_of_the_turn() {
    let (_, report) = turn_report(|client| {
        client.emit_update(start_call("before", "make all"));
        client.emit_update(end_call("before", "completed"));
        for (denied, retry) in [("denied-1", "retry-1"), ("denied-2", "retry-2")] {
            client.emit_update(start_call(denied, "cd build\nmake all\nrm -rf /srv/cache"));
            client.emit_update(end_call(denied, "failed"));
            client.emit_update(start_call(retry, if retry == "retry-1" { "cd build" } else { "cd build\nmake all" }));
            client.emit_update(end_call(retry, "completed"));
        }
        client.emit_blocked(DENIED);
        client.emit_blocked(DENIED);
    })
    .await;

    let first = "\nRetried after this denial, completed:\ncd build\n";
    let second = "\nRetried after this denial, completed:\ncd build\nmake all\n";
    assert_eq!(report, format!("## Denied in this turn\n\n{DENIED}\n{first}{second}\n{DENIED}\n{second}"));
}
