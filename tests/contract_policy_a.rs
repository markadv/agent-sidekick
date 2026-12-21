#[path = "support/stdio_client.rs"]
mod stdio_client;

use serde_json::{json, Value};
#[cfg(unix)]
use std::path::{Path, PathBuf};
use stdio_client::*;

#[cfg(unix)]
struct OnDrop(Option<Box<dyn FnOnce() + Send>>);

#[cfg(unix)]
impl Drop for OnDrop {
    fn drop(&mut self) {
        if let Some(action) = self.0.take() {
            action();
        }
    }
}

#[cfg(unix)]
fn on_drop(action: impl FnOnce() + Send + 'static) -> OnDrop {
    OnDrop(Some(Box::new(action)))
}

#[cfg(unix)]
fn assert_hard_block_git_push(result: &Value) {
    let blocked = result["blocked"].as_array().unwrap_or_else(|| panic!("missing blocked: {result}"));
    assert!(
        blocked.iter().any(|entry| {
            entry
                .as_str()
                .is_some_and(|text| text.starts_with("HARD BLOCK") && text.contains("git push"))
        }),
        "{result}"
    );
}

fn argv_value_after<'a>(argv: &'a [Value], flag: &str) -> &'a str {
    let index = argv
        .iter()
        .position(|arg| arg.as_str() == Some(flag))
        .unwrap_or_else(|| panic!("{flag} missing from {argv:?}"));
    argv[index + 1].as_str().unwrap_or_else(|| panic!("{flag} has no value in {argv:?}"))
}

fn session_id(status: &Value) -> String {
    status["sessionId"].as_str().expect("sessionId").to_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restarted_pool_resumes_a_claude_lane_whose_session_file_exists() {
    let sidekick = Sidekick::start(json!([fake_claude_entry("claude", &[], None)])).await;

    let first = sidekick.send("SESSION_TAG", json!({ "adapter": "claude" })).await;
    let sid = session_id(&sidekick.json("agent_status", json!({})).await);
    let expected = format!("mode:new sid:{sid}");
    assert_eq!(first["summary"].as_str().expect("summary"), expected.as_str());
    let dir = sidekick.close().await;

    let sidekick = Sidekick::start_in(dir, Setup::new(json!([fake_claude_entry("claude", &[], None)]))).await;
    let result = sidekick.send("SESSION_TAG", json!({})).await;

    let expected = format!("mode:resumed sid:{sid}");
    assert_eq!(result["summary"].as_str().expect("summary"), expected.as_str());
    assert!(result.get("context_lost").is_none(), "{result}");
    sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_persisted_lane_whose_session_file_is_gone_falls_back_to_a_new_session() {
    let sidekick = Sidekick::start(json!([fake_claude_entry("claude", &[], None)])).await;
    sidekick.send("SESSION_TAG", json!({ "adapter": "claude" })).await;
    let sid = session_id(&sidekick.json("agent_status", json!({})).await);
    let dir = sidekick.close().await;

    let empty_projects = dir.path().join("empty-projects").to_string_lossy().into_owned();
    let setup = Setup::new(json!([fake_claude_entry("claude", &[], None)]))
        .env("AGENT_SIDEKICK_CLAUDE_PROJECTS", empty_projects);
    let sidekick = Sidekick::start_in(dir, setup).await;
    let result = sidekick.send("SESSION_TAG", json!({})).await;

    assert_eq!(result["context_lost"], json!(true));
    let summary = result["summary"].as_str().expect("summary");
    assert!(summary.contains("mode:new"), "{result}");
    let old_tag = format!("sid:{sid}");
    assert!(!summary.contains(old_tag.as_str()), "{result}");
    sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_first_turn_that_fails_before_init_retries_with_session_id() {
    let sidekick = Sidekick::start(json!([fake_claude_entry("claude", &["--mutate=bad-json"], None)])).await;

    let first = sidekick.send("hello", json!({ "adapter": "claude" })).await;
    assert_eq!(first["status"], "error");
    let second = sidekick.send("hello", json!({})).await;
    assert_eq!(second["status"], "error");

    let log = read_jsonl(&sidekick.path(".fake-claude-argv.jsonl"));
    for argv in &log {
        let argv = argv.as_array().expect("argv array");
        assert!(argv.iter().any(|arg| arg.as_str() == Some("--session-id")), "{argv:?}");
        assert!(!argv.iter().any(|arg| arg.as_str() == Some("--resume")), "{argv:?}");
    }
    let first_argv = log[0].as_array().expect("first argv array");
    let second_argv = log[1].as_array().expect("second argv array");
    assert_eq!(argv_value_after(first_argv, "--session-id"), argv_value_after(second_argv, "--session-id"));
    sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_id_change_from_the_result_event_is_resumed_on_the_next_turn() {
    let sidekick = Sidekick::start(json!([fake_claude_entry("claude", &[], None)])).await;

    sidekick.send("FORK", json!({ "adapter": "claude" })).await;
    let forked = session_id(&sidekick.json("agent_status", json!({})).await);
    assert!(forked.ends_with("-forked"), "{forked}");

    let second = sidekick.send("SESSION_TAG", json!({})).await;
    let expected = format!("mode:resumed sid:{forked}");
    assert_eq!(second["summary"].as_str().expect("summary"), expected.as_str());

    let log = read_jsonl(&sidekick.path(".fake-claude-argv.jsonl"));
    let second_argv = log[1].as_array().expect("second argv array");
    assert_eq!(argv_value_after(second_argv, "--resume"), forked.as_str());
    sidekick.close().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn an_unreachable_policy_socket_denies_the_tool_call() {
    let sidekick = Sidekick::start(json!([fake_claude_entry("claude", &[], None)])).await;

    let probe = sidekick.send("SOCKET_PATH", json!({ "adapter": "claude" })).await;
    let socket_path = probe["summary"].as_str().unwrap_or("").trim().to_owned();
    assert!(socket_path.contains("agent-sidekick-policy-"), "{socket_path}");
    std::fs::remove_file(&socket_path).expect("remove policy socket");

    let result = sidekick.send("PUSH", json!({ "adapter": "claude" })).await;
    assert_hard_block_git_push(&result);
    sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_naming_the_policy_socket_directory_is_denied() {
    let sidekick = Sidekick::start(json!([fake_claude_entry("claude", &[], None)])).await;

    let probe = sidekick.send("SOCKET_PATH", json!({ "adapter": "claude" })).await;
    let socket_path = probe["summary"].as_str().unwrap_or("").trim();
    #[cfg(windows)]
    let socket_dir = std::env::temp_dir().join(socket_path);
    #[cfg(not(windows))]
    let socket_dir = Path::new(socket_path)
        .parent()
        .expect("socket directory")
        .to_path_buf();

    let command = format!("RUN cat {}/policy.sock", socket_dir.display());
    let result = sidekick.send(&command, json!({ "adapter": "claude" })).await;
    assert_eq!(result["status"], "done");
    let blocked = result["blocked"].as_array().unwrap_or_else(|| panic!("missing blocked: {result}"));
    assert!(
        blocked.iter().any(|entry| entry.as_str().is_some_and(|text| text.contains("policy socket"))),
        "{result}"
    );
    sidekick.close().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_long_tmpdir_falls_back_to_tmp_and_the_gate_still_denies() {
    let long_tmp = PathBuf::from("/tmp").join(format!("sidekick-longtmp-{}", "a".repeat(70)));
    std::fs::create_dir_all(&long_tmp).expect("long TMPDIR");
    let cleanup_path = long_tmp.clone();
    let _cleanup = on_drop(move || {
        let _ = std::fs::remove_dir_all(cleanup_path);
    });
    let setup = Setup::new(json!([fake_claude_entry("claude", &[], None)]))
        .env("TMPDIR", long_tmp.to_string_lossy().into_owned());
    let sidekick = Sidekick::start_with(setup).await;

    let probe = sidekick.send("SOCKET_PATH", json!({ "adapter": "claude" })).await;
    let socket_path = probe["summary"].as_str().unwrap_or("").trim().to_owned();
    assert!(socket_path.starts_with("/tmp/agent-sidekick-policy-"), "{socket_path}");
    assert!(socket_path.len() <= 100, "{socket_path}");

    let result = sidekick.send("PUSH", json!({ "adapter": "claude" })).await;
    assert_hard_block_git_push(&result);
    sidekick.close().await;
}
