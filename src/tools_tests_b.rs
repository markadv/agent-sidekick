use std::sync::{Arc, Mutex};
use std::time::Duration;

use rmcp::model::{CallToolResult, JsonObject};
use serde_json::{Value, json};
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

use super::*;
use crate::pool::harness::{FakeClient, PromptOutcome, harness, held_turn};
use crate::pool::{LOCAL_OWNER, Pool, lock};
use crate::types::LaneState;

fn object(value: Value) -> JsonObject {
    match value {
        Value::Object(object) => object,
        _ => unreachable!("test tool arguments are objects"),
    }
}

fn result_text(result: &CallToolResult) -> String {
    let encoded = serde_json::to_value(result).expect("tool result serializes");
    encoded["content"][0]["text"]
        .as_str()
        .expect("tool result starts with a text block")
        .to_owned()
}

fn result_json(result: &CallToolResult) -> Value {
    serde_json::from_str(&result_text(result)).expect("tool result text is JSON")
}

async fn call_json(tools: &Tools, name: &str, args: Value) -> CallToolResult {
    tools
        .call(name, object(args), CancellationToken::new())
        .await
        .expect("the tool exists")
}

fn test_roles() -> Roles {
    serde_json::from_value(json!({
        "executor": ["devin", "claude"],
        "reviewer": ["devin"],
        "labeller": ["devin"]
    }))
    .expect("test roles deserialize")
}

async fn wait_until_running(pool: &Pool, cwd: &str, session: Option<&str>) {
    for _ in 0..50 {
        if pool.status(cwd, session, false).state == LaneState::Running {
            return;
        }
        sleep(Duration::from_millis(1)).await;
    }
    panic!("lane did not enter running state");
}

async fn complete_unclaimed_turn(
    tools: &Tools,
    pool: &Pool,
    clients: &Arc<Mutex<Vec<Arc<FakeClient>>>>,
) {
    let turn = held_turn(clients);
    let running = timeout(
        Duration::from_secs(1),
        call_json(
            tools,
            "agent_send",
            json!({ "prompt": "held", "timeout_ms": 1 }),
        ),
    )
    .await
    .expect("timed-out send finishes");
    assert_eq!(result_json(&running)["status"], json!("running"));
    wait_until_running(pool, "/repo", None).await;
    turn.send(PromptOutcome {
        stop_reason: "end_turn".to_owned(),
        ..PromptOutcome::default()
    })
    .expect("held turn receiver is waiting");
}

#[tokio::test(flavor = "multi_thread")]
async fn agent_status_passes_through_the_lanes_updates_tail_only_when_verbose() {
    let harness = harness();
    let pool = Pool::new(harness.deps);
    let tools = Tools::new(
        pool.for_owner(LOCAL_OWNER),
        240_000,
        Some("/repo".to_owned()),
        None,
        None,
    );
    call_json(
        &tools,
        "agent_send",
        json!({ "prompt": "p", "cwd": "/repo" }),
    )
    .await;

    let plain_result = call_json(&tools, "agent_status", json!({ "cwd": "/repo" })).await;
    let plain = result_json(&plain_result);
    assert!(
        !plain
            .as_object()
            .expect("status result is an object")
            .contains_key("updatesTail")
    );

    let verbose_result = call_json(
        &tools,
        "agent_status",
        json!({ "cwd": "/repo", "verbose": true }),
    )
    .await;
    let verbose = result_json(&verbose_result);
    assert_eq!(
        verbose["updatesTail"],
        json!([
            {
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "chunk one" }
            },
            {
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "chunk two" }
            }
        ])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn agent_reset_forwards_session_cwd() {
    let harness = harness();
    let pool = Pool::new(harness.deps);
    let tools = Tools::new(
        pool.for_owner(LOCAL_OWNER),
        240_000,
        Some("/repo".to_owned()),
        None,
        None,
    );
    call_json(
        &tools,
        "agent_send",
        json!({ "prompt": "a", "session": "a", "cwd": "/repo" }),
    )
    .await;
    call_json(
        &tools,
        "agent_send",
        json!({ "prompt": "other", "session": "other", "cwd": "/other" }),
    )
    .await;
    {
        let calls = lock(&harness.spawn_calls);
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0.as_str(), "/repo");
        assert_eq!(calls[1].0.as_str(), "/other");
    }

    let result = call_json(
        &tools,
        "agent_reset",
        json!({ "session": "a", "cwd": "/repo" }),
    )
    .await;

    assert_eq!(result.is_error, None);
    assert_eq!(result_json(&result), json!({ "status": "reset" }));
    let clients = lock(&harness.clients);
    assert_eq!(clients.len(), 2);
    assert!(clients[0].closed());
    assert!(!clients[1].closed());
}

#[tokio::test(flavor = "multi_thread")]
async fn agent_sessions_returns_the_lane_list() {
    let harness = harness();
    let pool = Pool::new(harness.deps);
    let tools = Tools::new(
        pool.for_owner(LOCAL_OWNER),
        240_000,
        Some("/repo".to_owned()),
        None,
        None,
    );
    call_json(
        &tools,
        "agent_send",
        json!({ "prompt": "set up b", "session": "b", "cwd": "/repo" }),
    )
    .await;
    call_json(
        &tools,
        "agent_send",
        json!({ "prompt": "set up default", "session": "default", "cwd": "/repo" }),
    )
    .await;

    let turn = held_turn(&harness.clients);
    let send = tokio::spawn({
        let tools = tools.clone();
        async move {
            tools
                .call(
                    "agent_send",
                    object(json!({ "prompt": "hold b", "session": "b", "cwd": "/repo" })),
                    CancellationToken::new(),
                )
                .await
                .expect("agent_send exists")
        }
    });
    wait_until_running(&pool, "/repo", Some("b")).await;

    let result = call_json(&tools, "agent_sessions", json!({})).await;
    let lanes = result_json(&result);
    let lanes = lanes.as_array().expect("agent_sessions returns an array");
    assert_eq!(lanes.len(), 2);
    let lane = |name: &str| {
        lanes
            .iter()
            .find(|lane| lane["name"].as_str() == Some(name))
            .expect("lane is listed")
    };
    for (name, state) in [("b", "running"), ("default", "idle")] {
        let entry = lane(name);
        assert_eq!(entry["name"], json!(name));
        assert_eq!(entry["state"], json!(state));
        assert_eq!(entry["adapter"], json!("devin"));
        assert_eq!(entry["model"], json!("swe-2-high"));
        assert_eq!(entry["cwd"], json!("/repo"));
    }

    turn.send(PromptOutcome {
        stop_reason: "end_turn".to_owned(),
        ..PromptOutcome::default()
    })
    .expect("held turn receiver is waiting");
    let finished = timeout(Duration::from_secs(1), send)
        .await
        .expect("held send finishes")
        .expect("send task finishes");
    assert_eq!(result_json(&finished)["status"], json!("done"));
}

#[tokio::test(flavor = "multi_thread")]
async fn agent_send_agent_wait_and_agent_status_results_carry_verdict_owed_when_the_ledger_names_lanes()
 {
    let harness = harness();
    let pool = Pool::new(harness.deps);
    let owed: Owed = Arc::new(|| vec!["verdict owed: work".to_owned()]);
    let tools = Tools::new(
        pool.for_owner(LOCAL_OWNER),
        240_000,
        Some("/repo".to_owned()),
        None,
        Some(owed),
    );

    let sent_result = call_json(&tools, "agent_send", json!({ "prompt": "p" })).await;
    let sent = result_json(&sent_result);
    assert_eq!(sent["status"], json!("done"));
    assert_eq!(sent["verdict_owed"], json!(["verdict owed: work"]));

    complete_unclaimed_turn(&tools, &pool, &harness.clients).await;
    let waited_result = call_json(&tools, "agent_wait", json!({ "timeout_ms": 1000 })).await;
    let waited = result_json(&waited_result);
    assert_eq!(waited["status"], json!("done"));
    assert_eq!(waited["verdict_owed"], json!(["verdict owed: work"]));

    let status_result = call_json(&tools, "agent_status", json!({})).await;
    let status = result_json(&status_result);
    assert_eq!(status["verdict_owed"], json!(["verdict owed: work"]));
}

#[tokio::test(flavor = "multi_thread")]
async fn verdict_ledger_controls_the_verdict_owed_surface() {
    let agent_send_description = |tools: &Tools| {
        let encoded: Vec<Value> = tools
            .definitions()
            .iter()
            .map(|tool| serde_json::to_value(tool).expect("tool definition serializes"))
            .collect();
        let agent_send = encoded
            .iter()
            .find(|tool| tool["name"].as_str() == Some("agent_send"))
            .expect("agent_send is registered");
        agent_send["description"]
            .as_str()
            .expect("agent_send has a description")
            .to_owned()
    };

    let off_harness = harness();
    let off_pool = Pool::new(off_harness.deps);
    let off_tools = Tools::new(
        off_pool.for_owner(LOCAL_OWNER),
        240_000,
        Some("/repo".to_owned()),
        None,
        None,
    );
    let sent_result = call_json(&off_tools, "agent_send", json!({ "prompt": "p" })).await;
    let sent = result_json(&sent_result);
    assert_eq!(sent["status"], json!("done"));
    assert!(
        !sent
            .as_object()
            .expect("send result is an object")
            .contains_key("verdict_owed")
    );
    assert!(!agent_send_description(&off_tools).contains("verdict_owed"));

    let on_harness = harness();
    let on_pool = Pool::new(on_harness.deps);
    let owed: Owed = Arc::new(Vec::new);
    let on_tools = Tools::new(
        on_pool.for_owner(LOCAL_OWNER),
        240_000,
        Some("/repo".to_owned()),
        None,
        Some(owed),
    );
    assert!(agent_send_description(&on_tools).contains("verdict_owed"));
}

#[tokio::test(flavor = "multi_thread")]
async fn no_owed_lanes_means_no_verdict_owed_key() {
    let harness = harness();
    let pool = Pool::new(harness.deps);
    let owed: Owed = Arc::new(Vec::new);
    let tools = Tools::new(
        pool.for_owner(LOCAL_OWNER),
        240_000,
        Some("/repo".to_owned()),
        None,
        Some(owed),
    );

    let sent_result = call_json(&tools, "agent_send", json!({ "prompt": "p" })).await;
    let sent = result_json(&sent_result);
    assert!(
        !sent
            .as_object()
            .expect("send result is an object")
            .contains_key("verdict_owed")
    );

    complete_unclaimed_turn(&tools, &pool, &harness.clients).await;
    let waited_result = call_json(&tools, "agent_wait", json!({ "timeout_ms": 1000 })).await;
    let waited = result_json(&waited_result);
    assert!(
        !waited
            .as_object()
            .expect("wait result is an object")
            .contains_key("verdict_owed")
    );
}

// no Rust counterpart: Pool methods return turn results rather than throwing; pool failures are normal tool results.

#[tokio::test(flavor = "multi_thread")]
async fn agent_send_with_a_role_sends_on_the_roles_first_adapter() {
    let harness = harness();
    let pool = Pool::new(harness.deps);
    let tools = Tools::new(
        pool.for_owner(LOCAL_OWNER),
        240_000,
        Some("/repo".to_owned()),
        Some(Arc::new(test_roles())),
        None,
    );

    call_json(
        &tools,
        "agent_send",
        json!({ "prompt": "p", "role": "executor" }),
    )
    .await;

    {
        let clients = lock(&harness.clients);
        assert_eq!(clients.len(), 1);
        let prompts = clients[0].prompts();
        assert_eq!(prompts.len(), 1);
        assert!(prompts[0].ends_with("\n\np"));
    }
    assert_eq!(
        *lock(&harness.spawn_calls),
        vec![(
            "/repo".to_owned(),
            "devin".to_owned(),
            Some("swe-2-high".to_owned())
        )]
    );
    let status_result = call_json(&tools, "agent_status", json!({})).await;
    let status = result_json(&status_result);
    assert_eq!(status["name"], json!("default"));
    assert_eq!(status["cwd"], json!("/repo"));
}

#[tokio::test(flavor = "multi_thread")]
async fn agent_send_with_a_role_forwards_extra_signal_to_pool_send() {
    let harness = harness();
    let pool = Pool::new(harness.deps);
    let tools = Tools::new(
        pool.for_owner(LOCAL_OWNER),
        240_000,
        Some("/repo".to_owned()),
        Some(Arc::new(test_roles())),
        None,
    );
    call_json(
        &tools,
        "agent_send",
        json!({ "prompt": "first", "role": "executor" }),
    )
    .await;
    let turn = held_turn(&harness.clients);
    let token = CancellationToken::new();
    let send = tokio::spawn({
        let tools = tools.clone();
        let token = token.clone();
        async move {
            tools
                .call(
                    "agent_send",
                    object(json!({ "prompt": "p", "role": "executor" })),
                    token,
                )
                .await
                .expect("agent_send exists")
        }
    });
    wait_until_running(&pool, "/repo", None).await;

    token.cancel();
    turn.send(PromptOutcome {
        stop_reason: "end_turn".to_owned(),
        ..PromptOutcome::default()
    })
    .expect("held turn receiver is waiting");
    let undelivered = timeout(Duration::from_secs(1), send)
        .await
        .expect("cancelled send finishes after the held turn is released")
        .expect("send task finishes");
    assert_eq!(result_json(&undelivered)["status"], json!("done"));

    let waited_result = call_json(&tools, "agent_wait", json!({ "timeout_ms": 1000 })).await;
    let waited = result_json(&waited_result);
    assert_eq!(waited["status"], json!("done"));
    assert_eq!(waited["stopReason"], json!("end_turn"));
}

#[tokio::test(flavor = "multi_thread")]
async fn agent_send_refuses_role_and_adapter_together() {
    let harness = harness();
    let pool = Pool::new(harness.deps);
    let tools = Tools::new(
        pool.for_owner(LOCAL_OWNER),
        240_000,
        Some("/repo".to_owned()),
        Some(Arc::new(test_roles())),
        None,
    );

    let result = call_json(
        &tools,
        "agent_send",
        json!({ "prompt": "p", "role": "executor", "adapter": "claude" }),
    )
    .await;

    assert_eq!(result.is_error, Some(true));
    assert_eq!(
        result_text(&result),
        "pass either 'role' or 'adapter', not both"
    );
    assert!(lock(&harness.spawn_calls).is_empty());
    assert!(lock(&harness.clients).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_agent_send_description_stays_under_1_200_chars_since_every_calling_session_loads_it() {
    let harness = harness();
    let pool = Pool::new(harness.deps);
    let tools = Tools::new(
        pool.for_owner(LOCAL_OWNER),
        240_000,
        Some("/repo".to_owned()),
        None,
        None,
    );

    let encoded: Vec<Value> = tools
        .definitions()
        .iter()
        .map(|tool| serde_json::to_value(tool).expect("tool definition serializes"))
        .collect();
    let agent_send = encoded
        .iter()
        .find(|tool| tool["name"].as_str() == Some("agent_send"))
        .expect("agent_send is registered");
    let description = agent_send["description"]
        .as_str()
        .expect("agent_send has a description");

    assert!(description.chars().count() < 1200);
}
