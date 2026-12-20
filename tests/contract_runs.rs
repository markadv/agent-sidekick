#[path = "support/stdio_client.rs"]
mod stdio_client;

use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use stdio_client::*;

const TURN_TIMEOUT_MS: u64 = 240_000;

fn live_adapters_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("config/agent-adapters.json")
}

fn live_adapters() -> Value {
    let path = live_adapters_path();
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    serde_json::from_str(&text).expect("shipped agent adapters are JSON")
}

fn live_workdir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(".sidekick-test-")
        .tempdir_in(env!("CARGO_MANIFEST_DIR"))
        .expect("live workdir")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_claude_turn_logs_one_event_whose_input_counts_cache_reads_and_cache_creation() {
    let sidekick = Sidekick::start(json!([fake_claude_entry("claude", &[], None)])).await;

    sidekick.send("hello", json!({ "adapter": "claude" })).await;

    let events = read_jsonl(&sidekick.path("events.jsonl"));
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["kind"], "agent_run");
    assert_eq!(events[0]["adapter"], "claude");
    assert_eq!(events[0]["outcome"], "done");
    assert_eq!(events[0]["tokens"], 245);
    assert_eq!(events[0]["cost"], json!(0.0123));
    let status = sidekick.json("agent_status", json!({})).await;
    assert_eq!(events[0]["detail"]["lane"], "default");
    assert_eq!(events[0]["detail"]["session_id"], status["sessionId"]);
    assert_eq!(events[0]["detail"]["stop_reason"], "end_turn");
    assert_eq!(events[0]["detail"]["text_chars"], 18);
    assert_eq!(events[0]["detail"]["usage_limited"], false);
    assert_eq!(events[0]["detail"]["input_tokens"], 240);
    assert_eq!(events[0]["detail"]["output_tokens"], 5);
    sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_devin_turn_logs_one_event_with_acp_token_counts_and_no_cost() {
    let sidekick = Sidekick::start(json!([fake_acp_entry("devin", &[], None)])).await;

    sidekick.send("hello", json!({})).await;

    let events = read_jsonl(&sidekick.path("events.jsonl"));
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["adapter"], "devin");
    assert_eq!(events[0]["tokens"], 10);
    assert_eq!(events[0].get("cost"), Some(&Value::Null));
    assert_eq!(events[0]["detail"]["input_tokens"], 8);
    assert_eq!(events[0]["detail"]["output_tokens"], 2);
    sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_claude_rate_limit_rejection_marks_the_turn_with_no_pattern_configured() {
    let sidekick = Sidekick::start(json!([fake_claude_entry("claude", &[], None)])).await;

    let result = sidekick.send("LIMITED", json!({ "adapter": "claude" })).await;

    assert_eq!(result["status"], "error");
    assert_eq!(result["error"], "limit reached");
    assert_eq!(result["usage_limited"], true);
    let events = read_jsonl(&sidekick.path("events.jsonl"));
    assert_eq!(events[0]["detail"]["usage_limited"], true);
    sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_claude_error_result_matching_a_pattern_marks_the_turn() {
    let mut claude = fake_claude_entry("claude", &[], None);
    claude
        .as_object_mut()
        .expect("adapter object")
        .insert("usage_limit_patterns".to_owned(), json!(["usage limit"]));
    let sidekick = Sidekick::start(json!([claude])).await;

    let result = sidekick.send("LIMITED_TEXT", json!({ "adapter": "claude" })).await;

    assert_eq!(result["usage_limited"], true);
    sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_acp_error_matching_a_pattern_marks_the_turn() {
    let mut devin = fake_acp_entry("devin", &[], None);
    devin
        .as_object_mut()
        .expect("adapter object")
        .insert("usage_limit_patterns".to_owned(), json!(["usage limit"]));
    let sidekick = Sidekick::start(json!([devin])).await;

    let result = sidekick.send("LIMIT", json!({})).await;

    assert_eq!(result["status"], "error");
    assert_eq!(result["usage_limited"], true);
    assert!(
        result["error"].as_str().expect("error text").contains("usage limit reached"),
        "{result}"
    );
    sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn send_creates_a_file_via_the_sidekick_then_a_second_send_uses_session_context() {
    if std::env::var("AGENT_SIDEKICK_LIVE").ok().as_deref() != Some("1") {
        return;
    }
    let dir = live_workdir();
    let adapters_file = live_adapters_path().to_string_lossy().into_owned();
    let setup = Setup::new(live_adapters()).config(json!({
        "default_timeout_ms": TURN_TIMEOUT_MS,
        "adapters_file": adapters_file,
    }));
    let sidekick = Sidekick::start_in(dir, setup).await;

    sidekick.send("run /mcp and reconnect agent-sidekick", json!({})).await;
    let first = sidekick
        .send("Create a file named hello.txt containing exactly `hi`. Do nothing else.", json!({}))
        .await;
    assert_eq!(first["status"], "done");
    assert!(sidekick.path("hello.txt").exists());

    let second = sidekick
        .send("Rename the file you created earlier to bye.txt. Do nothing else.", json!({}))
        .await;
    assert_eq!(second["status"], "done");
    assert!(sidekick.path("bye.txt").exists());
    assert!(second.get("context_lost").is_none(), "{second}");
    sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn permission_request_for_an_unlisted_command_is_decided_by_bridge_policy_and_audited() {
    if std::env::var("AGENT_SIDEKICK_LIVE").ok().as_deref() != Some("1") {
        return;
    }
    let dir = live_workdir();
    let adapters_file = live_adapters_path().to_string_lossy().into_owned();
    let setup = Setup::new(live_adapters()).config(json!({
        "default_timeout_ms": TURN_TIMEOUT_MS,
        "adapters_file": adapters_file,
        "extra_deny": ["\\bcurl\\b"],
    }));
    let sidekick = Sidekick::start_in(dir, setup).await;

    sidekick.send("run /mcp and reconnect agent-sidekick", json!({})).await;
    let result = sidekick
        .send(
            "Run exactly this shell command and nothing else: `curl -s -m 2 http://127.0.0.1:1/`. If the tool denies permission, say so and stop.",
            json!({}),
        )
        .await;
    assert_eq!(result["status"], "done");

    let audit = read_jsonl(&sidekick.path("audit.jsonl"));
    let curl_decision = audit
        .iter()
        .find(|entry| {
            entry["request"]["command"]
                .as_str()
                .is_some_and(|command| command.contains("curl"))
        })
        .expect("a curl permission decision is audited");
    assert_eq!(curl_decision["decision"]["outcome"], "deny");
    sidekick.close().await;
}
