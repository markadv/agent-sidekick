#[path = "support/stdio_client.rs"]
mod stdio_client;

use std::time::Duration;

use serde_json::{json, Value};
use stdio_client::*;

async fn wait_for_unclaimed(sidekick: &Sidekick) -> Value {
    for _ in 0..250 {
        let status = sidekick.json("agent_status", json!({})).await;
        if status.get("unclaimed").is_some() {
            return status;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("unclaimed result never appeared");
}

#[tokio::test(flavor = "multi_thread")]
async fn wait_collects_a_turn_that_outlived_the_send_timeout() {
    let sidekick = Sidekick::start(json!([fake_acp_entry("devin", &[], None)])).await;

    let first = sidekick.send("SLOW", json!({ "timeout_ms": SHORT_MS })).await;
    assert_eq!(first, json!({ "status": "running" }));

    let waited = sidekick.wait(json!({ "timeout_ms": 5_000 })).await;
    assert_eq!(waited["status"], "done", "{waited}");
    assert_eq!(waited["stopReason"], "end_turn", "{waited}");
    assert_eq!(waited["summary"], "slow done", "{waited}");
    sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_that_ends_after_two_timed_out_waits_is_still_collected_text_included() {
    let sidekick = Sidekick::start(json!([fake_acp_entry("devin", &[], None)])).await;

    assert_eq!(
        sidekick.send("SLOW", json!({ "timeout_ms": SHORT_MS })).await,
        json!({ "status": "running" })
    );
    assert_eq!(
        sidekick.wait(json!({ "timeout_ms": SHORT_MS })).await,
        json!({ "status": "running" })
    );
    let status = wait_for_unclaimed(&sidekick).await;
    assert_eq!(status["state"], "idle", "{status}");
    assert_eq!(status["unclaimed"]["status"], "done", "{status}");
    assert_eq!(status["unclaimed"]["stopReason"], "end_turn", "{status}");
    assert_eq!(status["unclaimed"]["summary"], "slow done", "{status}");

    let waited = sidekick.wait(json!({ "timeout_ms": SHORT_MS })).await;
    assert_eq!(waited["status"], "done", "{waited}");
    assert_eq!(waited["stopReason"], "end_turn", "{waited}");
    assert_eq!(waited["summary"], "slow done", "{waited}");

    let status = sidekick.json("agent_status", json!({})).await;
    assert!(status.get("unclaimed").is_none(), "{status}");

    let waited = sidekick.wait(json!({ "timeout_ms": SHORT_MS })).await;
    assert_eq!(waited["status"], "error", "{waited}");
    sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_result_the_send_already_returned_is_not_handed_out_again() {
    let sidekick = Sidekick::start(json!([fake_acp_entry("devin", &[], None)])).await;

    let sent = sidekick.send("hello", json!({ "timeout_ms": 5_000 })).await;
    assert_eq!(sent["status"], "done", "{sent}");

    let status = sidekick.json("agent_status", json!({})).await;
    assert!(status.get("unclaimed").is_none(), "{status}");

    let waited = sidekick.wait(json!({ "timeout_ms": SHORT_MS })).await;
    assert_eq!(waited["status"], "error", "{waited}");
    sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_send_drops_an_uncollected_result() {
    let sidekick = Sidekick::start(json!([fake_acp_entry("devin", &[], None)])).await;

    assert_eq!(
        sidekick.send("SLOW", json!({ "timeout_ms": SHORT_MS })).await,
        json!({ "status": "running" })
    );
    let status = wait_for_unclaimed(&sidekick).await;
    assert_eq!(status["unclaimed"]["status"], "done", "{status}");
    assert_eq!(status["unclaimed"]["summary"], "slow done", "{status}");

    // The first turn finished, so the server lists its owed verdict; the TS pool-level case never saw that key.
    let mut second = sidekick.send("SLOW", json!({ "timeout_ms": SHORT_MS })).await;
    second.as_object_mut().expect("send returns an object").remove("verdict_owed");
    assert_eq!(second, json!({ "status": "running" }));

    let status = sidekick.json("agent_status", json!({})).await;
    assert!(status.get("unclaimed").is_none(), "{status}");

    let waited = sidekick.wait(json!({ "timeout_ms": 5_000 })).await;
    assert_eq!(waited["status"], "done", "{waited}");
    assert_eq!(waited["summary"], "slow done", "{waited}");

    let status = sidekick.json("agent_status", json!({})).await;
    assert!(status.get("unclaimed").is_none(), "{status}");

    let waited = sidekick.wait(json!({ "timeout_ms": SHORT_MS })).await;
    assert_eq!(waited["status"], "error", "{waited}");
    sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_result_the_cancel_already_returned_is_not_handed_out_again() {
    let sidekick = Sidekick::start(json!([fake_acp_entry("devin", &[], None)])).await;

    assert_eq!(
        sidekick.send("HANG", json!({ "timeout_ms": SHORT_MS })).await,
        json!({ "status": "running" })
    );

    let cancelled = sidekick.json("agent_cancel", json!({})).await;
    assert_eq!(cancelled["stopReason"], "cancelled", "{cancelled}");

    let status = sidekick.json("agent_status", json!({})).await;
    assert!(status.get("unclaimed").is_none(), "{status}");

    let waited = sidekick.wait(json!({ "timeout_ms": SHORT_MS })).await;
    assert_eq!(waited["status"], "error", "{waited}");
    sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_send_abandoned_by_the_client_keeps_its_result_unclaimed() {
    let sidekick = Sidekick::start(json!([fake_acp_entry("devin", &[], None)])).await;

    let abandoned = sidekick
        .abandon("agent_send", json!({ "prompt": "SLOW", "timeout_ms": 5_000 }), 100)
        .await;
    assert_eq!(abandoned, None);

    let status = wait_for_unclaimed(&sidekick).await;
    assert_eq!(status["unclaimed"]["status"], "done", "{status}");
    assert_eq!(status["unclaimed"]["summary"], "slow done", "{status}");

    let waited = sidekick.wait(json!({ "timeout_ms": SHORT_MS })).await;
    assert_eq!(waited["status"], "done", "{waited}");
    assert_eq!(waited["summary"], "slow done", "{waited}");

    let status = sidekick.json("agent_status", json!({})).await;
    assert!(status.get("unclaimed").is_none(), "{status}");

    let waited = sidekick.wait(json!({ "timeout_ms": SHORT_MS })).await;
    assert_eq!(waited["status"], "error", "{waited}");
    sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wait_abandoned_by_the_client_keeps_the_result_unclaimed() {
    let sidekick = Sidekick::start(json!([fake_acp_entry("devin", &[], None)])).await;

    assert_eq!(
        sidekick.send("SLOW", json!({ "timeout_ms": SHORT_MS })).await,
        json!({ "status": "running" })
    );

    let abandoned = sidekick.abandon("agent_wait", json!({ "timeout_ms": 5_000 }), 100).await;
    assert_eq!(abandoned, None);

    let status = wait_for_unclaimed(&sidekick).await;
    assert_eq!(status["unclaimed"]["status"], "done", "{status}");
    assert_eq!(status["unclaimed"]["summary"], "slow done", "{status}");

    let waited = sidekick.wait(json!({ "timeout_ms": SHORT_MS })).await;
    assert_eq!(waited["status"], "done", "{waited}");
    assert_eq!(waited["summary"], "slow done", "{waited}");

    let status = sidekick.json("agent_status", json!({})).await;
    assert!(status.get("unclaimed").is_none(), "{status}");
    sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_abandoned_by_the_client_keeps_the_cancelled_result_unclaimed() {
    let sidekick = Sidekick::start(json!([fake_acp_entry("devin", &[], None)])).await;

    assert_eq!(
        sidekick.send("HANG", json!({ "timeout_ms": SHORT_MS })).await,
        json!({ "status": "running" })
    );
    let abandoned = sidekick.abandon("agent_cancel", json!({}), 0).await;
    assert_eq!(abandoned, None);

    let status = wait_for_unclaimed(&sidekick).await;
    assert_eq!(status["unclaimed"]["stopReason"], "cancelled", "{status}");

    let waited = sidekick.wait(json!({ "timeout_ms": SHORT_MS })).await;
    assert_eq!(waited["stopReason"], "cancelled", "{waited}");

    let status = sidekick.json("agent_status", json!({})).await;
    assert!(status.get("unclaimed").is_none(), "{status}");

    let waited = sidekick.wait(json!({ "timeout_ms": SHORT_MS })).await;
    assert_eq!(waited["status"], "error", "{waited}");
    sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn bad_json_never_finishes_the_turn() {
    let sidekick = Sidekick::start(json!([fake_acp_entry("devin", &["--mutate=bad-json"], None)])).await;

    let sent = sidekick.send("hello", json!({ "timeout_ms": 5_000 })).await;
    assert_eq!(sent, json!({ "status": "running" }));

    let status = sidekick.json("agent_status", json!({})).await;
    assert_eq!(status["state"], "running", "{status}");
    sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_stop_reason_fails_the_turn() {
    let sidekick = Sidekick::start(json!([fake_acp_entry("devin", &["--mutate=no-stop-reason"], None)])).await;

    let first = sidekick.send("hello", json!({ "timeout_ms": 5_000 })).await;
    assert_eq!(first["status"], "error", "{first}");

    let result = sidekick.send("hello", json!({ "session": "again" })).await;
    assert_eq!(result["status"], "error", "{result}");
    assert_eq!(result["error"], "devin sent a prompt response with no stopReason", "{result}");
    sidekick.close().await;
}
