#[path = "support/stdio_client.rs"]
mod stdio_client;

use serde_json::json;
use stdio_client::*;

fn expect_finished_turn(result: &serde_json::Value) {
    assert_eq!(result["status"], "done", "{result}");
    assert_eq!(result["stopReason"], "end_turn", "{result}");
    assert!(result["summary"].is_string(), "{result}");
}

fn summary_json(result: &serde_json::Value) -> serde_json::Value {
    serde_json::from_str(result["summary"].as_str().expect("summary is a string"))
        .expect("summary is JSON")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_long_turn_returns_running_then_wait_collects_it() {
    let sidekick = Sidekick::start(json!([fake_acp_entry("devin", &[], None)])).await;

    let first = sidekick.send("HANG", json!({ "timeout_ms": SHORT_MS })).await;
    assert_eq!(first, json!({ "status": "running" }));
    assert_eq!(sidekick.json("agent_status", json!({})).await["state"], "running");

    let waited = sidekick.wait(json!({ "timeout_ms": SHORT_MS })).await;
    assert_eq!(waited, json!({ "status": "running" }));

    let cancelled = sidekick.json("agent_cancel", json!({})).await;
    assert_eq!(cancelled["stopReason"], "cancelled");
    assert_eq!(sidekick.json("agent_status", json!({})).await["state"], "idle");
    sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_follow_up_on_the_same_lane_reuses_the_session() {
    let sidekick = Sidekick::start(json!([fake_acp_entry("devin", &[], None)])).await;

    let first = sidekick.send("TURN_COUNT", json!({ "session": "work" })).await;
    let second = sidekick.send("TURN_COUNT", json!({ "session": "work" })).await;

    assert_eq!(first["summary"], "session:fake-1 turn:1");
    assert_eq!(second["summary"], "session:fake-1 turn:2");
    assert_eq!(sidekick.json("agent_status", json!({ "session": "work" })).await["sessionId"], "fake-1");
    sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_lane_works_again_after_a_cancel() {
    let sidekick = Sidekick::start(json!([fake_acp_entry("devin", &[], None)])).await;
    sidekick.send("HANG", json!({ "timeout_ms": SHORT_MS })).await;
    sidekick.json("agent_cancel", json!({})).await;

    let next = sidekick.send("TURN_COUNT", json!({})).await;

    expect_finished_turn(&next);
    assert_eq!(next["summary"], "session:fake-1 turn:2");
    sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_send_right_after_cancel_cannot_inherit_the_stale_cancel() {
    let sidekick = Sidekick::start(json!([fake_acp_entry("devin", &[], None)])).await;

    let hung = sidekick.send("HANG_LATE", json!({ "timeout_ms": SHORT_MS })).await;
    assert_eq!(hung, json!({ "status": "running" }));

    let cancelled = sidekick.json("agent_cancel", json!({})).await;
    assert_eq!(cancelled["stopReason"], "cancelled");
    assert_eq!(sidekick.json("agent_status", json!({})).await["state"], "idle");

    let next = sidekick.send("TURN_COUNT", json!({})).await;
    expect_finished_turn(&next);
    assert_eq!(next["summary"], "session:fake-1 turn:2");
    sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn reset_kills_the_process_and_the_next_send_starts_a_new_session() {
    let sidekick = Sidekick::start(json!([fake_acp_entry("devin", &[], None)])).await;
    sidekick.send("TURN_COUNT", json!({})).await;

    sidekick.json("agent_reset", json!({})).await;
    assert_eq!(sidekick.json("agent_status", json!({})).await["state"], "none");
    let next = sidekick.send("TURN_COUNT", json!({})).await;

    assert_eq!(next["summary"], "session:fake-1 turn:1");
    let sessions = sidekick.json("agent_sessions", json!({})).await;
    let states: Vec<&str> = sessions
        .as_array()
        .expect("agent_sessions returns an array")
        .iter()
        .map(|lane| lane["state"].as_str().expect("lane state is a string"))
        .collect();
    assert_eq!(states, vec!["idle"]);
    sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_model_reaches_the_harness_through_model_flag() {
    let sidekick = Sidekick::start(json!([fake_acp_entry("devin", &[], None)])).await;

    let result = sidekick.send("ECHO_ARGV", json!({ "model": "m-test" })).await;

    assert_eq!(summary_json(&result), json!([fake_agent_bin(), "--model", "m-test"]));
    sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_model_sent_to_an_adapter_without_model_flag_is_refused() {
    let mut entry = fake_acp_entry("devin", &[], None);
    entry.as_object_mut().expect("entry is an object").remove("model_flag");
    let sidekick = Sidekick::start(json!([entry])).await;

    let refused = sidekick.send("TURN_COUNT", json!({ "session": "work", "model": "m-test" })).await;
    assert_eq!(refused["status"], "error", "{refused}");
    assert!(
        refused["error"].as_str().expect("error text").contains("cannot choose a model"),
        "{refused}"
    );

    let result = sidekick.send("TURN_COUNT", json!({ "session": "work" })).await;
    expect_finished_turn(&result);
    assert_eq!(result["summary"], "session:fake-1 turn:1");
    sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_adapters_default_model_reaches_the_harness_when_no_model_is_sent() {
    let sidekick = Sidekick::start(json!([fake_acp_entry("devin", &[], Some("m-default"))])).await;

    let result = sidekick.send("ECHO_ARGV", json!({})).await;

    assert_eq!(summary_json(&result), json!([fake_agent_bin(), "--model", "m-default"]));
    sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn no_model_and_no_default_model_passes_no_model_flag() {
    let sidekick = Sidekick::start(json!([fake_acp_entry("devin", &[], None)])).await;

    let result = sidekick.send("ECHO_ARGV", json!({})).await;

    assert_eq!(summary_json(&result), json!([fake_agent_bin()]));
    sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_acp_adapter_entry_runs_a_lane_with_no_code_change() {
    let sidekick = Sidekick::start(json!([
        fake_acp_entry("devin", &[], None),
        fake_acp_entry("second-acp", &["--as=second"], None),
    ]))
    .await;

    let result = sidekick
        .send("ECHO_ARGV", json!({ "session": "b", "adapter": "second-acp" }))
        .await;

    expect_finished_turn(&result);
    assert_eq!(summary_json(&result), json!([fake_agent_bin(), "--as=second"]));
    assert_eq!(sidekick.json("agent_status", json!({ "session": "b" })).await["adapter"], "second-acp");
    sidekick.close().await;
}
