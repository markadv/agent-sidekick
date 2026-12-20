//! ts/test/contract.test.ts over `agent-sidekick stdio`: every case drives the real binary with
//! an rmcp client and the fake-agent binary as the harness.

#[path = "support/stdio_client.rs"]
mod stdio_client;

use serde_json::json;
use stdio_client::*;

/// expectFinishedTurn
fn expect_finished_turn(result: &serde_json::Value) {
    assert_eq!(result["status"], "done", "{result}");
    assert_eq!(result["stopReason"], "end_turn", "{result}");
    assert!(result["summary"].is_string(), "{result}");
}

#[tokio::test(flavor = "multi_thread")]
async fn send_finishes_a_turn_with_its_text() {
    let sidekick = Sidekick::start(json!([fake_acp_entry("devin", &[], None)])).await;

    let result = sidekick.send("hello", json!({ "timeout_ms": SHORT_MS })).await;

    expect_finished_turn(&result);
    assert_eq!(result["summary"], "chunk onechunk two");
    sidekick.close().await;
}

/// The plan's wrong-answer gate: a pool error is a normal result, never `isError`.
#[tokio::test(flavor = "multi_thread")]
async fn a_send_to_a_busy_lane_is_an_error_result_without_is_error() {
    let sidekick = Sidekick::start(json!([fake_acp_entry("devin", &[], None)])).await;
    assert_eq!(sidekick.send("HANG", json!({ "timeout_ms": SHORT_MS })).await, json!({ "status": "running" }));

    let busy = sidekick.call("agent_send", json!({ "prompt": "again", "timeout_ms": SHORT_MS })).await;

    assert_eq!(busy.is_error, None);
    let busy: serde_json::Value = serde_json::from_str(&text(&busy)).expect("JSON text");
    assert_eq!(busy["status"], "error");
    assert!(busy["error"].as_str().unwrap().contains("is busy"), "{busy}");
    sidekick.json("agent_cancel", json!({})).await;
    sidekick.close().await;
}
