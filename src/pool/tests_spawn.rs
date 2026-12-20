use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use tokio::time::{sleep, timeout};

use super::harness::{deferred, harness, held_turn, FakeClient, PromptHook, PromptOutcome};
use super::{executor_preamble, lock, rules_pointer, Pool, SendOptions};
use crate::agent_client::{AgentClient, BoxFuture, PromptError};
use crate::transports::SpawnRequest;
use crate::types::{LaneState, TurnStatus};

fn expected_prompt(prompt: &str) -> String {
    format!(
        "{}\n\n{}\n\n{prompt}",
        executor_preamble(Some("/b/brief.md")),
        rules_pointer(Some("/r/RULES.md")).expect("rules pointer is set")
    )
}

async fn wait_for_lane_state(pool: &Pool, cwd: &str, lane: Option<&str>, expected: LaneState) {
    for _ in 0..50 {
        if pool.status(cwd, lane, false).state == expected {
            return;
        }
        sleep(Duration::from_millis(1)).await;
    }
    assert_eq!(pool.status(cwd, lane, false).state, expected);
}

#[tokio::test(flavor = "multi_thread")]
async fn first_send_on_a_lane_goes_none_connecting_idle_and_returns_done() {
    let harness = harness();
    let pool = Pool::new(harness.deps);

    let result = pool.send("/repo", "hello", SendOptions::default()).await;

    assert_eq!(result.status, TurnStatus::Done);
    assert_eq!(result.stop_reason.as_deref(), Some("end_turn"));
    assert!(result.context_lost.is_none());
    assert_eq!(
        *lock(&harness.spawn_calls),
        vec![(
            "/repo".to_owned(),
            "devin".to_owned(),
            Some("swe-2-high".to_owned()),
        )]
    );
    assert_eq!(
        lock(&harness.clients)[0].sessions(),
        vec!["sess-1".to_owned()]
    );
    let status = pool.status("/repo", None, false);
    assert_eq!(status.state, LaneState::Idle);
    assert_eq!(status.session_id.as_deref(), Some("sess-1"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_connecting_lane_reports_connecting_and_rejects_a_concurrent_send() {
    let harness = harness();
    let mut deps = harness.deps;
    let (gate_sender, gate_receiver) = deferred::<()>();
    deps.spawn_client = Arc::new(move |request: SpawnRequest| {
        let gate_receiver = gate_receiver.clone();
        let future: BoxFuture<Result<Arc<dyn AgentClient>, String>> = Box::pin(async move {
            gate_receiver
                .recv()
                .await
                .map_err(|_| "spawn gate dropped".to_owned())?;
            let client: Arc<dyn AgentClient> =
                Arc::new(FakeClient::new(request.on_update, request.on_blocked));
            Ok(client)
        });
        future
    });
    let pool = Pool::new(deps);

    let first_pool = pool.clone();
    let first = tokio::spawn(async move {
        first_pool
            .send("/repo", "hello", SendOptions::default())
            .await
    });
    wait_for_lane_state(&pool, "/repo", None, LaneState::Connecting).await;

    let busy = timeout(
        Duration::from_millis(20),
        pool.send("/repo", "again", SendOptions::default()),
    )
    .await
    .expect("the concurrent send settles instead of queueing");
    assert_eq!(busy.status, TurnStatus::Error);
    assert!(busy
        .error
        .as_deref()
        .expect("busy result carries an error")
        .contains("busy"));

    gate_sender.send(()).expect("spawn gate receiver is waiting");
    let result = first.await.expect("first send task finishes");
    assert_eq!(result.status, TurnStatus::Done);
    assert_eq!(pool.status("/repo", None, false).state, LaneState::Idle);
}

#[tokio::test(flavor = "multi_thread")]
async fn idle_running_idle_a_held_turn_reports_running_then_resolves_done() {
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
    wait_for_lane_state(&pool, "/repo", None, LaneState::Running).await;

    turn.send(PromptOutcome {
        stop_reason: "end_turn".to_owned(),
        ..PromptOutcome::default()
    })
    .expect("held turn receiver is waiting");
    let result = pending.await.expect("pending send task finishes");
    assert_eq!(result.status, TurnStatus::Done);
    assert_eq!(pool.status("/repo", None, false).state, LaneState::Idle);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_running_lane_rejects_a_second_send_instead_of_queuing_it() {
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
    wait_for_lane_state(&pool, "/repo", None, LaneState::Running).await;
    for _ in 0..50 {
        if lock(&harness.clients)[0].prompts().len() == 2 {
            break;
        }
        sleep(Duration::from_millis(1)).await;
    }

    let busy = timeout(
        Duration::from_millis(20),
        pool.send("/repo", "third", SendOptions::default()),
    )
    .await
    .expect("the second send settles instead of queueing");
    assert_eq!(busy.status, TurnStatus::Error);
    assert_eq!(
        busy.error.as_deref(),
        Some("lane 'default' is busy — use another session name or agent_wait")
    );
    let preamble = executor_preamble(Some("/b/brief.md"));
    assert_eq!(
        lock(&harness.clients)[0].prompts(),
        vec![expected_prompt("first"), format!("{preamble}\n\nsecond")]
    );

    turn.send(PromptOutcome {
        stop_reason: "end_turn".to_owned(),
        ..PromptOutcome::default()
    })
    .expect("held turn receiver is waiting");
    pending.await.expect("pending send task finishes");
}

#[tokio::test(flavor = "multi_thread")]
async fn send_past_timeout_ms_returns_running_wait_later_returns_the_real_result() {
    let harness = harness();
    let pool = Pool::new(harness.deps);
    pool.send("/repo", "first", SendOptions::default()).await;

    let turn = held_turn(&harness.clients);
    let result = pool
        .send(
            "/repo",
            "slow",
            SendOptions {
                timeout_ms: Some(50),
                ..SendOptions::default()
            },
        )
        .await;
    assert_eq!(result.status, TurnStatus::Running);
    assert_eq!(pool.status("/repo", None, false).state, LaneState::Running);

    lock(&harness.clients)[0].emit_chunk("late text");
    turn.send(PromptOutcome {
        stop_reason: "end_turn".to_owned(),
        ..PromptOutcome::default()
    })
    .expect("held turn receiver is waiting");
    let final_result = pool.wait("/repo", None, None, None).await;
    assert_eq!(final_result.status, TurnStatus::Done);
    assert_eq!(final_result.stop_reason.as_deref(), Some("end_turn"));
    assert_eq!(final_result.summary.as_deref(), Some("late text"));
    assert_eq!(pool.status("/repo", None, false).state, LaneState::Idle);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wait_during_the_next_sends_spawn_window_does_not_collect_the_previous_result() {
    let harness = harness();
    let mut deps = harness.deps;
    let real_spawn = deps.spawn_client.clone();
    let gate_enabled = Arc::new(AtomicBool::new(false));
    let spawn_gate_enabled = Arc::clone(&gate_enabled);
    let (gate_sender, gate_receiver) = deferred::<()>();
    deps.spawn_client = Arc::new(move |request: SpawnRequest| {
        let real_spawn = Arc::clone(&real_spawn);
        let gate_enabled = Arc::clone(&spawn_gate_enabled);
        let gate_receiver = gate_receiver.clone();
        let future: BoxFuture<Result<Arc<dyn AgentClient>, String>> = Box::pin(async move {
            let client = (real_spawn)(request).await?;
            if gate_enabled.load(Ordering::SeqCst) {
                gate_receiver
                    .recv()
                    .await
                    .map_err(|_| "spawn gate dropped".to_owned())?;
            }
            Ok(client)
        });
        future
    });
    let pool = Pool::new(deps);
    pool.send("/repo", "first", SendOptions::default()).await;

    let turn = held_turn(&harness.clients);
    let timed_out = pool
        .send(
            "/repo",
            "slow",
            SendOptions {
                timeout_ms: Some(50),
                ..SendOptions::default()
            },
        )
        .await;
    assert_eq!(timed_out.status, TurnStatus::Running);
    turn.send(PromptOutcome {
        stop_reason: "end_turn".to_owned(),
        ..PromptOutcome::default()
    })
    .expect("held turn receiver is waiting");
    for _ in 0..50 {
        if pool.status("/repo", None, false).unclaimed.is_some() {
            break;
        }
        sleep(Duration::from_millis(1)).await;
    }
    assert_eq!(
        pool.status("/repo", None, false)
            .unclaimed
            .as_ref()
            .map(|result| result.status),
        Some(TurnStatus::Done)
    );

    lock(&harness.clients)[0].fire_exit(Some(1));
    assert_eq!(pool.status("/repo", None, false).state, LaneState::Dead);

    gate_enabled.store(true, Ordering::SeqCst);
    let pending_pool = pool.clone();
    let pending = tokio::spawn(async move {
        pending_pool
            .send("/repo", "next", SendOptions::default())
            .await
    });
    wait_for_lane_state(&pool, "/repo", None, LaneState::Connecting).await;

    let waited = pool.wait("/repo", None, Some(50), None).await;
    assert_eq!(waited.status, TurnStatus::Error);

    gate_sender.send(()).expect("spawn gate receiver is waiting");
    let result = pending.await.expect("pending send task finishes");
    assert_eq!(result.status, TurnStatus::Done);
}

#[tokio::test(flavor = "multi_thread")]
async fn wait_on_a_lane_with_no_running_turn_is_an_error() {
    let harness = harness();
    let pool = Pool::new(harness.deps);

    let missing = pool.wait("/repo", None, None, None).await;
    assert_eq!(missing.status, TurnStatus::Error);
    assert_eq!(
        missing.error.as_deref(),
        Some("no turn running on lane 'default'")
    );

    pool.send("/repo", "hello", SendOptions::default()).await;
    let idle = pool.wait("/repo", None, None, None).await;
    assert_eq!(idle.status, TurnStatus::Error);
    assert!(idle
        .error
        .as_deref()
        .expect("idle wait carries an error")
        .contains("no turn running"));
}

#[tokio::test(flavor = "multi_thread")]
async fn process_exit_marks_the_lane_dead_next_send_respawns_with_context_lost() {
    let harness = harness();
    let pool = Pool::new(harness.deps);
    pool.send("/repo", "first", SendOptions::default()).await;

    lock(&harness.clients)[0].fire_exit(Some(1));
    assert_eq!(pool.status("/repo", None, false).state, LaneState::Dead);

    let result = pool.send("/repo", "second", SendOptions::default()).await;
    assert_eq!(result.status, TurnStatus::Done);
    assert_eq!(result.context_lost, Some(true));
    assert_eq!(lock(&harness.spawn_calls).len(), 2);
    assert_eq!(
        lock(&harness.clients)[1].sessions(),
        vec!["sess-1".to_owned()]
    );
    assert_eq!(pool.status("/repo", None, false).state, LaneState::Idle);
}

#[tokio::test(flavor = "multi_thread")]
async fn process_exit_mid_turn_resolves_the_pending_send_with_an_error() {
    let harness = harness();
    let pool = Pool::new(harness.deps);
    pool.send("/repo", "first", SendOptions::default()).await;

    let _turn = held_turn(&harness.clients);
    let pending_pool = pool.clone();
    let pending = tokio::spawn(async move {
        pending_pool
            .send("/repo", "second", SendOptions::default())
            .await
    });
    wait_for_lane_state(&pool, "/repo", None, LaneState::Running).await;
    lock(&harness.clients)[0].emit_chunk("partial output");
    lock(&harness.clients)[0].fire_exit(Some(0));

    let result = pending.await.expect("pending send task finishes");
    assert_eq!(result.status, TurnStatus::Error);
    assert_eq!(result.error.as_deref(), Some("sidekick process exited"));
    assert!(result
        .updates_tail
        .as_ref()
        .expect("process exit result carries the updates tail")
        .contains(&json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": "partial output" },
        })));
    assert_eq!(pool.status("/repo", None, false).state, LaneState::Dead);
}

#[tokio::test(flavor = "multi_thread")]
async fn process_exit_mid_turn_on_a_respawned_lane_still_reports_context_lost() {
    let harness = harness();
    let mut deps = harness.deps;
    let real_spawn = deps.spawn_client.clone();
    let spawned_clients = Arc::clone(&harness.clients);
    let hook_enabled = Arc::new(AtomicBool::new(false));
    let spawn_hook_enabled = Arc::clone(&hook_enabled);
    let (_turn_sender, turn_receiver) = deferred::<PromptOutcome>();
    deps.spawn_client = Arc::new(move |request: SpawnRequest| {
        let real_spawn = Arc::clone(&real_spawn);
        let spawned_clients = Arc::clone(&spawned_clients);
        let hook_enabled = Arc::clone(&spawn_hook_enabled);
        let turn_receiver = turn_receiver.clone();
        let future: BoxFuture<Result<Arc<dyn AgentClient>, String>> = Box::pin(async move {
            let client = (real_spawn)(request).await?;
            if hook_enabled.load(Ordering::SeqCst) {
                let fake = lock(&spawned_clients)
                    .last()
                    .cloned()
                    .expect("real spawn records a fake client");
                let hook: PromptHook = Arc::new(move |_, _| {
                    let turn_receiver = turn_receiver.clone();
                    let future: BoxFuture<Result<PromptOutcome, PromptError>> = Box::pin(async move {
                        turn_receiver
                            .recv()
                            .await
                            .map_err(|_| PromptError::new("held turn sender dropped"))
                    });
                    future
                });
                fake.set_prompt_impl(Some(hook));
            }
            Ok(client)
        });
        future
    });
    let pool = Pool::new(deps);
    pool.send("/repo", "first", SendOptions::default()).await;

    lock(&harness.clients)[0].fire_exit(Some(1));
    assert_eq!(pool.status("/repo", None, false).state, LaneState::Dead);

    hook_enabled.store(true, Ordering::SeqCst);
    let pending_pool = pool.clone();
    let mut pending = tokio::spawn(async move {
        pending_pool
            .send("/repo", "second", SendOptions::default())
            .await
    });
    assert!(timeout(Duration::from_millis(20), &mut pending).await.is_err());
    wait_for_lane_state(&pool, "/repo", None, LaneState::Running).await;

    lock(&harness.clients)[1].fire_exit(Some(0));
    let result = pending.await.expect("pending send task finishes");
    assert_eq!(result.status, TurnStatus::Error);
    assert_eq!(result.error.as_deref(), Some("sidekick process exited"));
    assert_eq!(result.context_lost, Some(true));
    assert_eq!(pool.status("/repo", None, false).state, LaneState::Dead);
}

#[tokio::test(flavor = "multi_thread")]
async fn spawn_failure_leaves_the_lane_dead_and_the_next_send_has_no_context_lost() {
    let harness = harness();
    let mut deps = harness.deps;
    let real_spawn = deps.spawn_client.clone();
    let fail = Arc::new(AtomicBool::new(true));
    let attempts = Arc::new(AtomicUsize::new(0));
    let spawn_fail = Arc::clone(&fail);
    let spawn_attempts = Arc::clone(&attempts);
    deps.spawn_client = Arc::new(move |request: SpawnRequest| {
        let real_spawn = Arc::clone(&real_spawn);
        let fail = Arc::clone(&spawn_fail);
        let attempts = Arc::clone(&spawn_attempts);
        let future: BoxFuture<Result<Arc<dyn AgentClient>, String>> = Box::pin(async move {
            attempts.fetch_add(1, Ordering::SeqCst);
            if fail.load(Ordering::SeqCst) {
                return Err("spawn blew up".to_owned());
            }
            (real_spawn)(request).await
        });
        future
    });
    let pool = Pool::new(deps);

    let failed = pool.send("/repo", "hi", SendOptions::default()).await;
    assert_eq!(failed.status, TurnStatus::Error);
    assert!(failed
        .error
        .as_deref()
        .expect("spawn failure carries an error")
        .contains("spawn blew up"));
    assert_eq!(pool.status("/repo", None, false).state, LaneState::Dead);

    fail.store(false, Ordering::SeqCst);
    let result = pool.send("/repo", "hi", SendOptions::default()).await;
    assert_eq!(result.status, TurnStatus::Done);
    assert!(result.context_lost.is_none());
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn reset_closes_the_lane_the_next_send_spawns_fresh_with_context_lost() {
    let harness = harness();
    let pool = Pool::new(harness.deps);
    pool.send("/repo", "first", SendOptions::default()).await;

    pool.reset("/repo", None).await;
    assert!(lock(&harness.clients)[0].closed());
    assert_eq!(pool.status("/repo", None, false).state, LaneState::None);

    let result = pool.send("/repo", "second", SendOptions::default()).await;
    assert_eq!(result.status, TurnStatus::Done);
    assert_eq!(result.context_lost, Some(true));
    assert_eq!(lock(&harness.spawn_calls).len(), 2);
    assert_eq!(
        lock(&harness.clients)[1].sessions(),
        vec!["sess-1".to_owned()]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn reset_on_a_lane_that_never_held_a_session_gives_no_context_lost() {
    let harness = harness();
    let pool = Pool::new(harness.deps);

    pool.reset("/repo", None).await;
    let result = pool.send("/repo", "hi", SendOptions::default()).await;
    assert_eq!(result.status, TurnStatus::Done);
    assert!(result.context_lost.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn named_lanes_run_independent_clients_and_sessions() {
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

    assert_eq!(lock(&harness.spawn_calls).len(), 2);
    assert_eq!(
        lock(&harness.clients)[0].prompts(),
        vec![expected_prompt("a1")]
    );
    assert_eq!(
        lock(&harness.clients)[1].prompts(),
        vec![expected_prompt("b1")]
    );
    let mut names = pool
        .list()
        .into_iter()
        .map(|lane| lane.name)
        .collect::<Vec<_>>();
    names.sort();
    assert_eq!(names, vec!["a".to_owned(), "b".to_owned()]);

    lock(&harness.clients)[0].fire_exit(Some(1));
    assert_eq!(pool.status("/repo", Some("a"), false).state, LaneState::Dead);
    assert_eq!(pool.status("/repo", Some("b"), false).state, LaneState::Idle);
}

#[tokio::test(flavor = "multi_thread")]
async fn lanes_whose_concatenated_cwd_and_name_collide_stay_independent() {
    let harness = harness();
    let pool = Pool::new(harness.deps);

    pool.send(
        "/repo",
        "one",
        SendOptions {
            lane: Some("ab".to_owned()),
            ..SendOptions::default()
        },
    )
    .await;
    pool.send(
        "/repoa",
        "two",
        SendOptions {
            lane: Some("b".to_owned()),
            ..SendOptions::default()
        },
    )
    .await;

    assert_eq!(lock(&harness.spawn_calls).len(), 2);
    assert_eq!(
        lock(&harness.clients)[0].prompts(),
        vec![expected_prompt("one")]
    );
    assert_eq!(
        lock(&harness.clients)[1].prompts(),
        vec![expected_prompt("two")]
    );
    assert_eq!(pool.status("/repo", Some("ab"), false).state, LaneState::Idle);
    assert_eq!(pool.status("/repoa", Some("b"), false).state, LaneState::Idle);
    assert_eq!(pool.list().len(), 2);
}
