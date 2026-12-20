use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

use super::*;
use crate::pool::harness::{harness, held_turn, FakeClient, PromptOutcome};
use crate::pool::{Pool, LOCAL_OWNER};

fn object(value: Value) -> JsonObject {
    serde_json::from_value(value).expect("tool arguments are an object")
}

fn result_text(result: &CallToolResult) -> String {
    let serialized = serde_json::to_value(result).expect("tool result serializes");
    serialized
        .get("content")
        .and_then(|content| content.get(0))
        .and_then(|block| block.get("text"))
        .and_then(Value::as_str)
        .expect("tool result starts with a text block")
        .to_owned()
}

fn result_json(result: &CallToolResult) -> Value {
    serde_json::from_str(&result_text(result)).expect("tool result text is JSON")
}

async fn call_json(tools: &Tools, name: &str, arguments: Value) -> Value {
    let result = tools
        .call(name, object(arguments), CancellationToken::new())
        .await
        .expect("tool exists");
    assert_eq!(result.is_error, None);
    result_json(&result)
}

async fn call_within_one_second(tools: &Tools, name: &str, arguments: Value) -> CallToolResult {
    timeout(
        Duration::from_secs(1),
        tools.call(name, object(arguments), CancellationToken::new()),
    )
    .await
    .expect("tool call settles within one second")
    .expect("tool exists")
}

async fn wait_for_prompt_count(client: &Arc<FakeClient>, count: usize) {
    for _ in 0..100 {
        if client.prompts().len() == count {
            return;
        }
        sleep(Duration::from_millis(1)).await;
    }
    assert_eq!(client.prompts().len(), count);
}

fn end_turn() -> PromptOutcome {
    PromptOutcome { stop_reason: "end_turn".to_owned(), ..PromptOutcome::default() }
}

#[tokio::test(flavor = "multi_thread")]
async fn agent_send_forwards_prompt_session_cwd_timeout_ms_and_stringifies_the_turn_result() {
    let harness = harness();
    let pool = Pool::new(harness.deps);
    let tools = Tools::new(pool.for_owner(LOCAL_OWNER), 240_000, None, None, None);
    call_json(
        &tools,
        "agent_send",
        json!({"prompt": "setup", "session": "review", "cwd": "/repo"}),
    )
    .await;
    let client = harness.clients.lock().expect("clients lock")[0].clone();
    let turn = held_turn(&harness.clients);

    let result = call_within_one_second(
        &tools,
        "agent_send",
        json!({
            "prompt": "fix the bug",
            "session": "review",
            "cwd": "/repo",
            "timeout_ms": 20
        }),
    )
    .await;

    let prompts = client.prompts();
    assert_eq!(prompts.len(), 2);
    assert!(prompts[0].ends_with("\n\nsetup"));
    assert_eq!(prompts[1], "fix the bug");
    assert_eq!(result.is_error, None);
    assert_eq!(result_json(&result), json!({"status": "running"}));
    let status = call_json(
        &tools,
        "agent_status",
        json!({"session": "review", "cwd": "/repo"}),
    )
    .await;
    assert_eq!(status["name"], json!("review"));
    assert_eq!(status["cwd"], json!("/repo"));

    turn.send(end_turn()).expect("held turn receiver is waiting");
    let collected = call_json(
        &tools,
        "agent_wait",
        json!({"session": "review", "cwd": "/repo", "timeout_ms": 1_000}),
    )
    .await;
    assert_eq!(collected["status"], json!("done"));
    assert_eq!(collected["stopReason"], json!("end_turn"));

    let done = tools
        .call(
            "agent_send",
            object(json!({"prompt": "finish", "session": "review", "cwd": "/repo"})),
            CancellationToken::new(),
        )
        .await
        .expect("agent_send exists");
    assert_eq!(done.is_error, None);
    let done = result_json(&done);
    assert_eq!(done["status"], json!("done"));
    assert_eq!(done["stopReason"], json!("end_turn"));
}

#[tokio::test(flavor = "multi_thread")]
async fn agent_send_forwards_adapter_and_model_in_the_options() {
    let harness = harness();
    let pool = Pool::new(harness.deps);
    let tools = Tools::new(pool.for_owner(LOCAL_OWNER), 240_000, None, None, None);

    call_json(
        &tools,
        "agent_send",
        json!({"prompt": "p", "cwd": "/repo", "adapter": "other", "model": "m"}),
    )
    .await;

    assert_eq!(
        *harness.spawn_calls.lock().expect("spawn calls lock"),
        vec![("/repo".to_owned(), "other".to_owned(), Some("m".to_owned()))]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn agent_send_forwards_extra_signal_to_pool_send() {
    let harness = harness();
    let pool = Pool::new(harness.deps);
    let tools = Tools::new(pool.for_owner(LOCAL_OWNER), 240_000, None, None, None);
    call_json(&tools, "agent_send", json!({"prompt": "setup", "cwd": "/repo"})).await;
    let client = harness.clients.lock().expect("clients lock")[0].clone();
    let turn = held_turn(&harness.clients);
    let token = CancellationToken::new();
    let pending_tools = tools.clone();
    let pending_token = token.clone();
    let pending = tokio::spawn(async move {
        pending_tools
            .call(
                "agent_send",
                object(json!({"prompt": "p", "cwd": "/repo"})),
                pending_token,
            )
            .await
    });
    wait_for_prompt_count(&client, 2).await;

    token.cancel();
    turn.send(end_turn()).expect("held turn receiver is waiting");
    let _result = timeout(Duration::from_secs(1), pending)
        .await
        .expect("agent_send settles after the turn completes")
        .expect("agent_send task finishes")
        .expect("agent_send exists");

    let collected = call_json(
        &tools,
        "agent_wait",
        json!({"cwd": "/repo", "timeout_ms": 1_000}),
    )
    .await;
    assert_eq!(collected["status"], json!("done"));
    assert_eq!(collected["stopReason"], json!("end_turn"));

    let control_turn = held_turn(&harness.clients);
    let control_tools = tools.clone();
    let control = tokio::spawn(async move {
        control_tools
            .call(
                "agent_send",
                object(json!({"prompt": "control", "cwd": "/repo"})),
                CancellationToken::new(),
            )
            .await
    });
    wait_for_prompt_count(&client, 3).await;
    control_turn.send(end_turn()).expect("control turn receiver is waiting");
    let _control_result = timeout(Duration::from_secs(1), control)
        .await
        .expect("control agent_send settles after the turn completes")
        .expect("control agent_send task finishes")
        .expect("agent_send exists");

    let leftover = call_within_one_second(
        &tools,
        "agent_wait",
        json!({"cwd": "/repo", "timeout_ms": 20}),
    )
    .await;
    assert_eq!(result_json(&leftover)["status"], json!("error"));
}

#[tokio::test(flavor = "multi_thread")]
async fn agent_send_defaults_cwd_to_the_servers_launch_cwd() {
    let harness = harness();
    let pool = Pool::new(harness.deps);
    let tools = Tools::new(pool.for_owner(LOCAL_OWNER), 240_000, Some("/launch-cwd".to_owned()), None, None);

    call_json(&tools, "agent_send", json!({"prompt": "hi"})).await;

    assert_eq!(
        harness.spawn_calls.lock().expect("spawn calls lock")[0].0,
        "/launch-cwd"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn without_a_default_folder_a_call_without_cwd_is_refused_and_nothing_is_sent() {
    let harness = harness();
    let pool = Pool::new(harness.deps);
    let tools = Tools::new(pool.for_owner(LOCAL_OWNER), 240_000, None, None, None);

    let result = tools
        .call(
            "agent_send",
            object(json!({"prompt": "hi"})),
            CancellationToken::new(),
        )
        .await
        .expect("agent_send exists");

    assert_eq!(result.is_error, Some(true));
    assert_eq!(
        result_text(&result),
        "pass 'cwd': the shared server has no folder of its own"
    );
    assert!(harness.spawn_calls.lock().expect("spawn calls lock").is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn agent_wait_forwards_session_cwd_timeout_ms() {
    let harness = harness();
    let pool = Pool::new(harness.deps);
    let tools = Tools::new(pool.for_owner(LOCAL_OWNER), 240_000, None, None, None);
    call_json(
        &tools,
        "agent_send",
        json!({"prompt": "setup", "session": "a", "cwd": "/repo"}),
    )
    .await;
    let client = harness.clients.lock().expect("clients lock")[0].clone();
    let turn = held_turn(&harness.clients);
    call_within_one_second(
        &tools,
        "agent_send",
        json!({"prompt": "held", "session": "a", "cwd": "/repo", "timeout_ms": 20}),
    )
    .await;
    wait_for_prompt_count(&client, 2).await;

    let running = call_within_one_second(
        &tools,
        "agent_wait",
        json!({"session": "a", "cwd": "/repo", "timeout_ms": 20}),
    )
    .await;

    assert_eq!(result_json(&running), json!({"status": "running"}));
    turn.send(end_turn()).expect("held turn receiver is waiting");
    let collected = call_json(
        &tools,
        "agent_wait",
        json!({"session": "a", "cwd": "/repo", "timeout_ms": 1_000}),
    )
    .await;
    assert_eq!(collected["status"], json!("done"));
    assert_eq!(collected["stopReason"], json!("end_turn"));
}

#[tokio::test(flavor = "multi_thread")]
async fn agent_wait_forwards_extra_signal_to_pool_wait() {
    let harness = harness();
    let pool = Pool::new(harness.deps);
    let tools = Tools::new(pool.for_owner(LOCAL_OWNER), 240_000, None, None, None);
    call_json(
        &tools,
        "agent_send",
        json!({"prompt": "setup", "session": "a", "cwd": "/repo"}),
    )
    .await;
    let client = harness.clients.lock().expect("clients lock")[0].clone();
    let turn = held_turn(&harness.clients);
    call_within_one_second(
        &tools,
        "agent_send",
        json!({"prompt": "held", "session": "a", "cwd": "/repo", "timeout_ms": 20}),
    )
    .await;
    wait_for_prompt_count(&client, 2).await;
    let token = CancellationToken::new();
    let pending_tools = tools.clone();
    let pending_token = token.clone();
    let pending = tokio::spawn(async move {
        pending_tools
            .call(
                "agent_wait",
                object(json!({"session": "a", "cwd": "/repo", "timeout_ms": 60_000})),
                pending_token,
            )
            .await
    });

    token.cancel();
    turn.send(end_turn()).expect("held turn receiver is waiting");
    let _result = timeout(Duration::from_secs(1), pending)
        .await
        .expect("agent_wait settles after the turn completes")
        .expect("agent_wait task finishes")
        .expect("agent_wait exists");

    let collected = call_json(
        &tools,
        "agent_wait",
        json!({"session": "a", "cwd": "/repo", "timeout_ms": 1_000}),
    )
    .await;
    assert_eq!(collected["status"], json!("done"));
    assert_eq!(collected["stopReason"], json!("end_turn"));

    let control_turn = held_turn(&harness.clients);
    call_within_one_second(
        &tools,
        "agent_send",
        json!({"prompt": "control held", "session": "a", "cwd": "/repo", "timeout_ms": 20}),
    )
    .await;
    wait_for_prompt_count(&client, 3).await;
    let control_tools = tools.clone();
    let control = tokio::spawn(async move {
        control_tools
            .call(
                "agent_wait",
                object(json!({"session": "a", "cwd": "/repo", "timeout_ms": 60_000})),
                CancellationToken::new(),
            )
            .await
    });
    control_turn.send(end_turn()).expect("control turn receiver is waiting");
    let _control_result = timeout(Duration::from_secs(1), control)
        .await
        .expect("control agent_wait settles after the turn completes")
        .expect("control agent_wait task finishes")
        .expect("agent_wait exists");

    let leftover = call_within_one_second(
        &tools,
        "agent_wait",
        json!({"session": "a", "cwd": "/repo", "timeout_ms": 20}),
    )
    .await;
    assert_eq!(result_json(&leftover)["status"], json!("error"));
}

// The signal-forwarding case above races the turn's end against the wait's start; this pins the
// order where the result is already unclaimed when a wait arrives with its caller gone.
#[tokio::test(flavor = "multi_thread")]
async fn a_wait_whose_caller_already_cancelled_leaves_the_unclaimed_result() {
    let harness = harness();
    let pool = Pool::new(harness.deps);
    let tools = Tools::new(pool.for_owner(LOCAL_OWNER), 240_000, None, None, None);
    call_json(&tools, "agent_send", json!({"prompt": "setup", "session": "a", "cwd": "/repo"})).await;
    let turn = held_turn(&harness.clients);
    call_within_one_second(
        &tools,
        "agent_send",
        json!({"prompt": "held", "session": "a", "cwd": "/repo", "timeout_ms": 20}),
    )
    .await;
    turn.send(end_turn()).expect("held turn receiver is waiting");
    for _ in 0..100 {
        let status = call_json(&tools, "agent_status", json!({"session": "a", "cwd": "/repo"})).await;
        if status.get("unclaimed").is_some() {
            break;
        }
        sleep(Duration::from_millis(5)).await;
    }

    let gone = CancellationToken::new();
    gone.cancel();
    tools
        .call("agent_wait", object(json!({"session": "a", "cwd": "/repo", "timeout_ms": 20})), gone)
        .await
        .expect("agent_wait exists");

    let collected = call_json(&tools, "agent_wait", json!({"session": "a", "cwd": "/repo", "timeout_ms": 20})).await;
    assert_eq!(collected["status"], json!("done"));
    assert_eq!(collected["stopReason"], json!("end_turn"));
}

#[tokio::test(flavor = "multi_thread")]
async fn agent_cancel_forwards_session_cwd_and_returns_the_settled_result() {
    let harness = harness();
    let pool = Pool::new(harness.deps);
    let tools = Tools::new(pool.for_owner(LOCAL_OWNER), 240_000, None, None, None);
    call_json(
        &tools,
        "agent_send",
        json!({"prompt": "setup", "session": "a", "cwd": "/repo"}),
    )
    .await;
    let client = harness.clients.lock().expect("clients lock")[0].clone();
    let _turn = held_turn(&harness.clients);
    call_within_one_second(
        &tools,
        "agent_send",
        json!({"prompt": "held", "session": "a", "cwd": "/repo", "timeout_ms": 20}),
    )
    .await;
    wait_for_prompt_count(&client, 2).await;

    let result = tools
        .call(
            "agent_cancel",
            object(json!({"session": "a", "cwd": "/repo"})),
            CancellationToken::new(),
        )
        .await
        .expect("agent_cancel exists");

    assert_eq!(result.is_error, None);
    let cancelled = result_json(&result);
    assert_eq!(cancelled["status"], json!("done"));
    assert_eq!(cancelled["stopReason"], json!("cancelled"));
    assert_eq!(
        harness.clients.lock().expect("clients lock")[0].cancels(),
        vec!["sess-1".to_owned()]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn agent_status_forwards_session_cwd_and_returns_the_lane_status() {
    let harness = harness();
    let pool = Pool::new(harness.deps);
    let tools = Tools::new(pool.for_owner(LOCAL_OWNER), 240_000, None, None, None);
    call_json(
        &tools,
        "agent_send",
        json!({"prompt": "hi", "session": "a", "cwd": "/repo"}),
    )
    .await;

    let result = tools
        .call(
            "agent_status",
            object(json!({"session": "a", "cwd": "/repo"})),
            CancellationToken::new(),
        )
        .await
        .expect("agent_status exists");

    assert_eq!(result.is_error, None);
    let status = result_json(&result);
    assert_eq!(status["name"], json!("a"));
    assert_eq!(status["state"], json!("idle"));
    assert_eq!(status["adapter"], json!("devin"));
    assert_eq!(status["model"], json!("swe-2-high"));
    assert_eq!(status["cwd"], json!("/repo"));
}
