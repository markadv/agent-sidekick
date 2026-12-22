use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use tokio::time::sleep;

use super::harness::{
    harness, held_turn, temp_lanes_path, LoadSessionHook, PromptHook, PromptOutcome,
};
use super::{lock, Pool, SendOptions};
use crate::agent_client::{AgentClient, BoxFuture, PromptError};
use crate::transports::SpawnRequest;
use crate::types::{LaneState, TurnStatus};

#[tokio::test(flavor = "multi_thread")]
async fn shutdown_closes_every_lane_client() {
    let harness = harness();
    let pool = Pool::new(harness.deps);
    pool.send(
        "/repo",
        "a1",
        SendOptions {
            lane: Some("a".to_owned()),
            ..SendOptions::default()
        },
    )
    .await;
    pool.send(
        "/repo",
        "b1",
        SendOptions {
            lane: Some("b".to_owned()),
            ..SendOptions::default()
        },
    )
    .await;

    pool.shutdown().await;

    let clients = lock(&harness.clients);
    assert_eq!(clients.len(), 2);
    assert!(clients.iter().all(|client| client.closed()));
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_settles_a_held_turn_as_cancelled_and_the_lane_frees_up() {
    let harness = harness();
    let pool = Pool::new(harness.deps);
    pool.send("/repo", "first", SendOptions::default()).await;

    let turn = held_turn(&harness.clients);
    let pending_pool = pool.clone();
    let pending = tokio::spawn(async move {
        pending_pool
            .send("/repo", "second", SendOptions::default())
            .await
    });
    for _ in 0..50 {
        if pool.status("/repo", None, false).state == LaneState::Running {
            break;
        }
        sleep(Duration::from_millis(1)).await;
    }
    assert_eq!(pool.status("/repo", None, false).state, LaneState::Running);

    let result = pool.cancel("/repo", None, None).await;
    assert_eq!(result.status, TurnStatus::Done);
    assert_eq!(result.stop_reason.as_deref(), Some("cancelled"));
    assert_eq!(
        lock(&harness.clients)[0].cancels(),
        vec!["sess-1".to_owned()]
    );
    let pending_result = pending.await.expect("pending send task finishes");
    assert_eq!(pending_result.status, TurnStatus::Done);
    assert_eq!(pending_result.stop_reason.as_deref(), Some("cancelled"));
    assert_eq!(pool.status("/repo", None, false).state, LaneState::Idle);

    turn.send(PromptOutcome {
        stop_reason: "end_turn".to_owned(),
        ..PromptOutcome::default()
    })
    .expect("held turn receiver is waiting");
    let next = pool.send("/repo", "third", SendOptions::default()).await;
    assert_eq!(next.status, TurnStatus::Done);
    assert_eq!(next.stop_reason.as_deref(), Some("end_turn"));
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_with_nothing_running_returns_an_error() {
    let harness = harness();
    let pool = Pool::new(harness.deps);

    let missing = pool.cancel("/repo", None, None).await;
    assert_eq!(missing.status, TurnStatus::Error);
    assert_eq!(
        missing.error.as_deref(),
        Some("no turn running on lane 'default'")
    );

    pool.send("/repo", "hi", SendOptions::default()).await;
    let idle = pool.cancel("/repo", None, None).await;
    assert_eq!(idle.status, TurnStatus::Error);
    assert!(idle
        .error
        .as_deref()
        .expect("idle cancel carries an error")
        .contains("no turn running"));
}

#[tokio::test(flavor = "multi_thread")]
async fn blocked_entries_raised_during_a_turn_land_on_the_result_and_clear_next_turn() {
    let harness = harness();
    let pool = Pool::new(harness.deps);
    pool.send("/repo", "first", SendOptions::default()).await;

    let client = lock(&harness.clients)[0].clone();
    let blocked_client = Arc::clone(&client);
    let hook: PromptHook = Arc::new(move |_, _| {
        blocked_client.emit_blocked("execute denied by bridge policy: git push");
        blocked_client.emit_blocked("edit denied by devin config: /repo/.env");
        let future: BoxFuture<Result<PromptOutcome, PromptError>> = Box::pin(async move {
            Ok(PromptOutcome {
                stop_reason: "end_turn".to_owned(),
                ..PromptOutcome::default()
            })
        });
        future
    });
    client.set_prompt_impl(Some(hook));

    let result = pool.send("/repo", "push it", SendOptions::default()).await;
    assert_eq!(result.status, TurnStatus::Done);
    assert_eq!(
        result.blocked,
        Some(vec![
            "execute denied by bridge policy: git push".to_owned(),
            "edit denied by devin config: /repo/.env".to_owned(),
        ])
    );

    client.set_prompt_impl(None);
    let clean = pool.send("/repo", "again", SendOptions::default()).await;
    assert_eq!(clean.blocked, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restarted_pool_reattaches_a_persisted_session_via_load_session_no_context_lost() {
    let (_directory, lanes_path) = temp_lanes_path();
    let first = harness();
    let mut first_deps = first.deps;
    first_deps.lanes_path = Some(lanes_path.clone());
    Pool::new(first_deps)
        .send("/repo", "hello", SendOptions::default())
        .await;
    assert_eq!(
        lock(&first.clients)[0].sessions(),
        vec!["sess-1".to_owned()]
    );

    let second = harness();
    let mut second_deps = second.deps;
    second_deps.lanes_path = Some(lanes_path);
    let pool = Pool::new(second_deps);
    let result = pool.send("/repo", "again", SendOptions::default()).await;

    assert_eq!(result.status, TurnStatus::Done);
    assert_eq!(result.context_lost, None);
    assert_eq!(
        lock(&second.clients)[0].loads(),
        vec![("/repo".to_owned(), "sess-1".to_owned())]
    );
    assert_eq!(lock(&second.clients)[0].sessions(), Vec::<String>::new());
    assert_eq!(
        pool.status("/repo", None, false).session_id.as_deref(),
        Some("sess-1")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stale_persisted_session_falls_back_to_new_session_with_context_lost() {
    let (_directory, lanes_path) = temp_lanes_path();
    let first = harness();
    let mut first_deps = first.deps;
    first_deps.lanes_path = Some(lanes_path.clone());
    Pool::new(first_deps)
        .send("/repo", "hello", SendOptions::default())
        .await;

    let second = harness();
    let mut deps = second.deps;
    deps.lanes_path = Some(lanes_path);
    let real_spawn = deps.spawn_client.clone();
    let spawned_clients = Arc::clone(&second.clients);
    deps.spawn_client = Arc::new(move |request: SpawnRequest| {
        let real_spawn = Arc::clone(&real_spawn);
        let spawned_clients = Arc::clone(&spawned_clients);
        let future: BoxFuture<Result<Arc<dyn AgentClient>, String>> = Box::pin(async move {
            let client = (real_spawn)(request).await?;
            let fake = lock(&spawned_clients)
                .last()
                .cloned()
                .expect("real spawn records a fake client");
            let hook: LoadSessionHook = Arc::new(|_, _| {
                let future: BoxFuture<Result<(), PromptError>> = Box::pin(async move {
                    Err(PromptError::new("session not found"))
                });
                future
            });
            fake.set_load_session_impl(Some(hook));
            Ok(client)
        });
        future
    });
    let pool = Pool::new(deps);
    let result = pool.send("/repo", "again", SendOptions::default()).await;

    assert_eq!(result.status, TurnStatus::Done);
    assert_eq!(result.context_lost, Some(true));
    assert_eq!(
        lock(&second.clients)[0].loads(),
        vec![("/repo".to_owned(), "sess-1".to_owned())]
    );
    assert_eq!(
        lock(&second.clients)[0].sessions(),
        vec!["sess-1".to_owned()]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unguarded_persisted_session_fails_without_starting_fresh() {
    let (_directory, lanes_path) = temp_lanes_path();
    let first = harness();
    let mut first_deps = first.deps;
    first_deps.lanes_path = Some(lanes_path.clone());
    Pool::new(first_deps)
        .send("/repo", "hello", SendOptions::default())
        .await;

    let second = harness();
    let mut deps = second.deps;
    deps.lanes_path = Some(lanes_path.clone());
    let real_spawn = deps.spawn_client.clone();
    let spawned_clients = Arc::clone(&second.clients);
    deps.spawn_client = Arc::new(move |request: SpawnRequest| {
        let real_spawn = Arc::clone(&real_spawn);
        let spawned_clients = Arc::clone(&spawned_clients);
        let future: BoxFuture<Result<Arc<dyn AgentClient>, String>> = Box::pin(async move {
            let client = (real_spawn)(request).await?;
            let fake = lock(&spawned_clients)
                .last()
                .cloned()
                .expect("real spawn records a fake client");
            let hook: LoadSessionHook = Arc::new(|_, _| {
                let future: BoxFuture<Result<(), PromptError>> = Box::pin(async move {
                    Err(PromptError {
                        message: "lane is unguarded".to_owned(),
                        rate_limited: false,
                        unguarded: true,
                    })
                });
                future
            });
            fake.set_load_session_impl(Some(hook));
            Ok(client)
        });
        future
    });
    let pool = Pool::new(deps);
    let result = pool.send("/repo", "again", SendOptions::default()).await;

    assert_eq!(result.status, TurnStatus::Error);
    assert_eq!(result.error.as_deref(), Some("lane is unguarded"));
    assert_eq!(
        lock(&second.clients)[0].loads(),
        vec![("/repo".to_owned(), "sess-1".to_owned())]
    );
    assert_eq!(lock(&second.clients)[0].sessions(), Vec::<String>::new());
    let persisted: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(&lanes_path).expect("lanes file exists after the failed send"),
    )
    .expect("lanes file is JSON");
    let key = super::persist_key("/repo", "default");
    assert_eq!(
        persisted
            .get(&key)
            .and_then(|lane| lane.get("sessionId"))
            .and_then(serde_json::Value::as_str),
        Some("sess-1")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn reset_removes_the_persisted_lane_entry() {
    let (_directory, lanes_path) = temp_lanes_path();
    let harness = harness();
    let mut deps = harness.deps;
    deps.lanes_path = Some(lanes_path.clone());
    let pool = Pool::new(deps);
    pool.send("/repo", "hello", SendOptions::default()).await;
    let persisted: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(&lanes_path).expect("lanes file exists after send"),
    )
    .expect("lanes file is JSON");
    assert_eq!(
        persisted
            .as_object()
            .expect("lanes file root is an object")
            .len(),
        1
    );

    pool.reset("/repo", None).await;

    let persisted: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(&lanes_path).expect("lanes file exists after reset"),
    )
    .expect("lanes file is JSON");
    assert_eq!(persisted, json!({}));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_abandoned_caller_keeps_a_concurrent_live_callers_claim() {
    let turn = super::PendingTurn::new(false, None, false, String::new());
    let live = tokio_util::sync::CancellationToken::new();
    let abandoned = tokio_util::sync::CancellationToken::new();
    let live_turn = Arc::clone(&turn);
    let live_call = tokio::spawn(async move {
        super::turn::mark_delivered_unless_abandoned(&live_turn, Some(&live)).await;
    });
    let abandoned_turn = Arc::clone(&turn);
    let abandoned_signal = abandoned.clone();
    let abandoned_call = tokio::spawn(async move {
        super::turn::mark_delivered_unless_abandoned(&abandoned_turn, Some(&abandoned_signal)).await;
    });
    sleep(Duration::from_millis(5)).await;
    abandoned.cancel();
    abandoned_call.await.expect("abandoned call ends");
    live_call.await.expect("live call ends");
    assert!(
        lock(&turn.state).claims > 0,
        "the live caller received the result, so it must not be handed out again"
    );
}
