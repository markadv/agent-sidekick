#[path = "support/stdio_client.rs"]
mod stdio_client;

use serde_json::{json, Value};
use std::time::Duration;
use stdio_client::*;

fn flag_position(argv: &[Value], flag: &str) -> usize {
    argv.iter()
        .position(|value| value.as_str() == Some(flag))
        .unwrap_or_else(|| panic!("{flag} missing from {argv:?}"))
}

fn has_flag(argv: &[Value], flag: &str) -> bool {
    argv.iter().any(|value| value.as_str() == Some(flag))
}

#[tokio::test(flavor = "multi_thread")]
async fn send_finishes_a_turn_with_its_text_and_the_stream_json_invocation() {
    let sidekick = Sidekick::start(json!([fake_claude_entry("claude", &[], None)])).await;

    let result = sidekick.send("hello", json!({ "adapter": "claude" })).await;

    assert_eq!(result["status"], "done", "{result}");
    assert_eq!(result["stopReason"], "end_turn", "{result}");
    assert!(result["summary"].is_string(), "{result}");
    assert_eq!(result["summary"], "chunk onechunk two");

    let log = read_jsonl(&sidekick.path(".fake-claude-argv.jsonl"));
    let argv = log[0].as_array().expect("argv log entry is an array");
    assert!(has_flag(argv, "-p"));
    assert!(has_flag(argv, "--session-id"));
    assert!(has_flag(argv, "--output-format"));
    assert_eq!(argv[flag_position(argv, "--output-format") + 1], "stream-json");
    assert!(has_flag(argv, "--verbose"));
    assert!(has_flag(argv, "--strict-mcp-config"));
    assert_eq!(argv[flag_position(argv, "--permission-mode") + 1], "bypassPermissions");
    assert_eq!(argv[flag_position(argv, "--setting-sources") + 1], "user");
    assert!(has_flag(argv, "--settings"));
    let settings: Value = serde_json::from_str(
        argv[flag_position(argv, "--settings") + 1].as_str().expect("settings argument is a string"),
    )
    .expect("settings argument is JSON");
    assert_eq!(settings["disableAllHooks"], json!(false));
    assert_eq!(settings["hooks"]["PreToolUse"][0]["hooks"][0]["timeout"], json!(15));
    assert!(!has_flag(argv, "--bare"));
    assert!(!has_flag(argv, "--resume"));
    sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_send_on_a_claude_lane_resumes_the_same_session_id() {
    let sidekick = Sidekick::start(json!([fake_claude_entry("claude", &[], None)])).await;

    let first = sidekick.send("SESSION_TAG", json!({ "session": "work", "adapter": "claude" })).await;
    let status = sidekick.json("agent_status", json!({ "session": "work" })).await;
    let session_id = status["sessionId"].as_str().expect("claude lane has a sessionId");
    assert_eq!(first["summary"], json!(format!("mode:new sid:{session_id}")));

    let second = sidekick.send("SESSION_TAG", json!({ "session": "work" })).await;
    assert_eq!(second["summary"], json!(format!("mode:resumed sid:{session_id}")));

    let log = read_jsonl(&sidekick.path(".fake-claude-argv.jsonl"));
    let first_argv = log[0].as_array().expect("first argv log entry is an array");
    let second_argv = log[1].as_array().expect("second argv log entry is an array");
    assert_eq!(first_argv[flag_position(first_argv, "--session-id") + 1], json!(session_id));
    assert_eq!(second_argv[flag_position(second_argv, "--resume") + 1], json!(session_id));
    assert!(!has_flag(second_argv, "--session-id"));
    assert!(has_flag(second_argv, "--settings"));
    sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_model_reaches_the_harness_through_model_flag() {
    let sidekick = Sidekick::start(json!([fake_claude_entry("claude", &[], None)])).await;

    let result = sidekick.send("ECHO_ARGV", json!({ "adapter": "claude", "model": "m-test" })).await;

    let report = result["report"].as_str().expect("ECHO_ARGV result has no report");
    let argv: Value = serde_json::from_str(&std::fs::read_to_string(report).expect("report reads")).expect("report is JSON");
    let argv = argv.as_array().expect("report is an argv array");
    assert_eq!(argv[flag_position(argv, "--model") + 1], "m-test");
    sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_long_turn_returns_running_then_agent_cancel_kills_the_child() {
    let sidekick = Sidekick::start(json!([fake_claude_entry("claude", &[], None)])).await;

    let first = sidekick.send("HANG", json!({ "adapter": "claude", "timeout_ms": SHORT_MS })).await;
    assert_eq!(first, json!({ "status": "running" }));
    wait_for_file(&sidekick.path(".fake-claude-pid"), 5_000).await;
    let pid: u32 = std::fs::read_to_string(sidekick.path(".fake-claude-pid"))
        .expect("fake claude pid reads")
        .trim()
        .parse()
        .expect("fake claude pid is numeric");
    for i in 0..100 {
        let status = sidekick.json("agent_status", json!({ "verbose": true })).await;
        let saw_init = status["updatesTail"].as_array().is_some_and(|tail| {
            tail.iter().any(|update| update["sessionUpdate"] == "session_init")
        });
        if saw_init {
            break;
        }
        assert_ne!(i, 99, "session_init never surfaced");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let cancelled = sidekick.json("agent_cancel", json!({})).await;
    assert_eq!(cancelled["stopReason"], "cancelled");
    let kill_status = std::process::Command::new("sh")
        .arg("-c")
        .arg(format!("kill -0 {pid}"))
        .status()
        .expect("kill -0 runs");
    assert!(!kill_status.success(), "process {pid} still exists");
    let status = sidekick.json("agent_status", json!({})).await;
    assert_eq!(status["state"], "idle");

    let next = sidekick.send("SESSION_TAG", json!({})).await;
    assert_eq!(next["status"], "done");
    assert!(next["summary"].as_str().expect("next summary is a string").contains("mode:resumed"));
    sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn reset_drops_the_session_the_next_send_starts_a_new_one() {
    let sidekick = Sidekick::start(json!([fake_claude_entry("claude", &[], None)])).await;

    sidekick.send("SESSION_TAG", json!({ "adapter": "claude" })).await;
    let status = sidekick.json("agent_status", json!({})).await;
    let first_sid = status["sessionId"].as_str().expect("first claude lane has a sessionId");

    sidekick.json("agent_reset", json!({})).await;
    let second = sidekick.send("SESSION_TAG", json!({})).await;

    let summary = second["summary"].as_str().expect("second summary is a string");
    assert!(summary.contains("mode:new"), "{summary}");
    let first_tag = format!("sid:{first_sid}");
    assert!(!summary.contains(first_tag.as_str()), "{summary}");
    sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cli_resume_done_result_does_not_carry_usage() {
    let sidekick = Sidekick::start(json!([fake_claude_entry("claude", &[], None)])).await;

    let result = sidekick.send("hello", json!({ "adapter": "claude" })).await;

    assert_eq!(result["status"], "done");
    assert_eq!(result["summary"], "chunk onechunk two");
    assert!(!result.as_object().expect("result is an object").contains_key("usage"));
    sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_completed_bash_call_counts_as_a_command_in_did() {
    let sidekick = Sidekick::start(json!([fake_claude_entry("claude", &[], None)])).await;

    let result = sidekick.send("RUN ls -la", json!({ "adapter": "claude" })).await;

    assert_eq!(result["health"]["did"], json!({ "reads": 0, "edits": 0, "commands": 1 }));
    sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_mutated_fake_emitting_bad_json_fails_the_turn() {
    let sidekick = Sidekick::start(json!([fake_claude_entry("claude", &["--mutate=bad-json"], None)])).await;

    let result = sidekick.send("hello", json!({ "adapter": "claude" })).await;

    assert_eq!(result["status"], "error");
    assert!(result["error"].as_str().expect("error is a string").contains("non-JSON"));
    sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_mutated_fake_dropping_the_result_event_fails_the_turn() {
    let sidekick = Sidekick::start(json!([fake_claude_entry("claude", &["--mutate=no-result"], None)])).await;

    let result = sidekick.send("hello", json!({ "adapter": "claude" })).await;

    assert_eq!(result["status"], "error");
    assert!(result["error"].as_str().expect("error is a string").contains("without a result event"));
    sidekick.close().await;
}
