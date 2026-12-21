#[path = "support/stdio_client.rs"]
mod stdio_client;

use serde_json::json;
use stdio_client::*;

#[tokio::test(flavor = "multi_thread")]
async fn a_result_event_with_no_stop_reason_fails_the_turn() {
    let sidekick = Sidekick::start(json!([fake_claude_entry("claude", &["--mutate=no-stop-reason"], None)])).await;

    let result = sidekick.send("hello", json!({ "adapter": "claude" })).await;

    assert_eq!(result["status"], "error");
    assert!(result["error"].as_str().expect("error text").contains("stop_reason"), "{result}");
    sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_result_with_is_error_ends_the_turn_as_an_error_even_with_a_stop_reason() {
    let sidekick = Sidekick::start(json!([fake_claude_entry("claude", &[], None)])).await;

    let result = sidekick.send("IS_ERROR_STOP", json!({ "adapter": "claude" })).await;

    assert_eq!(result["status"], "error");
    assert_eq!(result["error"], "blew up mid-turn");
    sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_is_error_result_with_no_error_text_names_itself() {
    let sidekick = Sidekick::start(json!([fake_claude_entry("claude", &[], None)])).await;

    let result = sidekick.send("IS_ERROR_EMPTY", json!({ "adapter": "claude" })).await;

    assert_eq!(result["status"], "error");
    assert_eq!(result["error"], "claude result is_error");
    sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_prompt_starting_with_dash_travels_on_stdin_not_argv() {
    let sidekick = Sidekick::start(json!([fake_claude_entry("claude", &[], None)])).await;

    let result = sidekick.send("- dash lead", json!({ "adapter": "claude" })).await;

    assert_eq!(result["status"], "done");
    assert_eq!(result["summary"], "chunk onechunk two");
    let argv_lines = read_jsonl(&sidekick.path(".fake-claude-argv.jsonl"));
    let argv = argv_lines[0].as_array().expect("argv array");
    assert!(!argv.iter().any(|arg| arg.as_str() == Some("- dash lead")));
    sidekick.close().await;
}

// no Rust counterpart: the stdio server always uses the binary's own policy-hook subcommand by design;
// moved to src/cli/resume_hardening_tests.rs::a_lane_refuses_to_open_when_the_policy_hook_path_is_broken.

// no Rust counterpart: the stdio server always uses the binary's own policy-hook subcommand by design;
// moved to src/cli/resume_hardening_tests.rs::a_hook_that_exits_non_zero_without_a_verdict_refuses_the_lane.

#[tokio::test(flavor = "multi_thread")]
async fn a_tool_call_the_hook_cannot_name_is_denied() {
    let sidekick = Sidekick::start(json!([fake_claude_entry("claude", &[], None)])).await;

    let result = sidekick.send("MISSING_TOOLNAME", json!({ "adapter": "claude" })).await;

    assert_eq!(result["status"], "done");
    let blocked = result["blocked"].as_array().expect("blocked array");
    assert!(
        blocked.iter().any(|entry| {
            let entry = entry.as_str().expect("blocked entry text");
            entry.starts_with("HARD BLOCK") && entry.contains("git push")
        }),
        "{result}"
    );
    sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_kills_the_turns_whole_process_group() {
    let sidekick = Sidekick::start(json!([fake_claude_entry("claude", &[], None)])).await;

    let first = sidekick.send("HANG_TREE", json!({ "adapter": "claude", "timeout_ms": SHORT_MS })).await;
    assert_eq!(first, json!({ "status": "running" }));
    let pid_path = sidekick.path(".fake-claude-pid");
    wait_for_file(&pid_path, 5_000).await;
    let pid = std::fs::read_to_string(&pid_path).expect("pid file").trim().to_owned();
    let gcpid_path = sidekick.path(".fake-claude-gcpid");
    wait_for_file(&gcpid_path, 5_000).await;
    let gcpid = std::fs::read_to_string(&gcpid_path).expect("grandchild pid file").trim().to_owned();

    let cancelled = sidekick.json("agent_cancel", json!({})).await;

    assert_eq!(cancelled["stopReason"], "cancelled");
    let process_alive = |pid: &str| {
        std::process::Command::new("kill")
            .args(["-0", pid])
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    };
    assert!(!process_alive(&pid), "process {pid} survived the cancel");
    let mut grandchild_dead = false;
    for _ in 0..100 {
        if !process_alive(&gcpid) {
            grandchild_dead = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(grandchild_dead, "grandchild {gcpid} survived the cancel");
    sidekick.close().await;
}

// Windows ends the turn's whole job object, so the late .gc-done writer never runs.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_turns_late_close_never_reaches_the_next_turns_blocked_list() {
    let sidekick = Sidekick::start(json!([fake_claude_entry("claude", &[], None)])).await;

    let a = sidekick.send("DENY_HANG_HOLD", json!({ "adapter": "claude", "timeout_ms": SHORT_MS })).await;
    assert_eq!(a, json!({ "status": "running" }));
    let deny_done = sidekick.path(".deny-done");
    wait_for_file(&deny_done, 5_000).await;
    let cancelled_a = sidekick.json("agent_cancel", json!({})).await;
    assert_eq!(cancelled_a["stopReason"], "cancelled");

    let b = sidekick.send("PUSH", json!({ "timeout_ms": 10_000 })).await;

    assert_eq!(b["status"], "done");
    assert_eq!(b["blocked"].as_array().expect("blocked array").len(), 1, "{b}");
    let gc_done = sidekick.path(".gc-done");
    wait_for_file(&gc_done, 5_000).await;
    for _ in 0..25 {
        let status = sidekick.json("agent_status", json!({})).await;
        let empty = Vec::new();
        let blocked = status["blocked"].as_array().unwrap_or(&empty);
        assert_eq!(blocked.len(), 1, "lane.blocked leaked: {blocked:?}");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    sidekick.close().await;
}
