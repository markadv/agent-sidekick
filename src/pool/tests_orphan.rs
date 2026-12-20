use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::time::sleep;

use super::harness::{harness, held_turn, temp_lanes_path, FakeClient, PromptOutcome};
use super::{lock, Pool, SendOptions, SpawnClient};
use crate::agent_client::{AgentClient, BoxFuture};
use crate::transports::SpawnRequest;
use crate::types::{LaneState, TurnStatus};

fn spawn_with_own_session_ids(
    real_spawn: SpawnClient,
    spawned_clients: Arc<Mutex<Vec<Arc<FakeClient>>>>,
) -> SpawnClient {
    let spawned = Arc::new(Mutex::new(0u32));
    Arc::new(move |request: SpawnRequest| {
        let real_spawn = Arc::clone(&real_spawn);
        let spawned_clients = Arc::clone(&spawned_clients);
        let spawned = Arc::clone(&spawned);
        let future: BoxFuture<Result<Arc<dyn AgentClient>, String>> = Box::pin(async move {
            let client = (real_spawn)(request).await?;
            let fake = lock(&spawned_clients)
                .last()
                .cloned()
                .expect("real spawn records a fake client");
            let number = {
                let mut spawned = lock(&spawned);
                *spawned += 1;
                *spawned
            };
            fake.set_session_id(&format!("own-{number}"));
            Ok(client)
        });
        future
    })
}

fn default_lane() -> SendOptions {
    SendOptions {
        lane: Some("default".to_owned()),
        ..SendOptions::default()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_idle_stopped_lane_reloads_its_own_session_after_another_owner_saved_the_same_folder_and_lane() {
    let (_directory, lanes_path) = temp_lanes_path();
    let harness = harness();
    let mut deps = harness.deps;
    deps.lanes_path = Some(lanes_path);
    deps.adapters[0].idle_stop_ms = Some(20);
    let real_spawn = deps.spawn_client.clone();
    deps.spawn_client = spawn_with_own_session_ids(real_spawn, Arc::clone(&harness.clients));
    let pool = Pool::new(deps);
    pool.for_owner("A").send("/w", "hi", default_lane()).await;
    pool.for_owner("B").send("/w", "hi", default_lane()).await;
    for _ in 0..500 {
        if lock(&harness.clients)[0].closed() {
            break;
        }
        sleep(Duration::from_millis(1)).await;
    }
    assert!(lock(&harness.clients)[0].closed());

    let result = pool.for_owner("A").send("/w", "again", default_lane()).await;

    assert_eq!(result.context_lost, None);
    assert_eq!(
        lock(&harness.clients)[2].loads(),
        vec![("/w".to_owned(), "own-1".to_owned())]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unclaimed_result_survives_shutdown_and_goes_to_the_next_wait_on_its_folder_and_lane() {
    let (_directory, lanes_path) = temp_lanes_path();
    let first = harness();
    let mut first_deps = first.deps;
    first_deps.lanes_path = Some(lanes_path.clone());
    let before = Pool::new(first_deps);
    before.for_owner("A").send("/w", "warm", default_lane()).await;
    let turn = held_turn(&first.clients);
    let running = before
        .for_owner("A")
        .send(
            "/w",
            "slow",
            SendOptions {
                lane: Some("default".to_owned()),
                timeout_ms: Some(20),
                ..SendOptions::default()
            },
        )
        .await;
    assert_eq!(running.status, TurnStatus::Running);
    lock(&first.clients)[0].emit_chunk("kept text");
    turn.send(PromptOutcome {
        stop_reason: "end_turn".to_owned(),
        ..PromptOutcome::default()
    })
    .expect("held turn receiver is waiting");
    for _ in 0..500 {
        if before.for_owner("A").status("/w", Some("default"), false).state == LaneState::Idle {
            break;
        }
        sleep(Duration::from_millis(1)).await;
    }
    assert_eq!(
        before.for_owner("A").status("/w", Some("default"), false).state,
        LaneState::Idle
    );
    before.shutdown().await;

    let second = harness();
    let mut second_deps = second.deps;
    second_deps.lanes_path = Some(lanes_path);
    let after = Pool::new(second_deps);

    let kept = after
        .for_owner("B")
        .wait("/w", Some("default"), None, None)
        .await;
    assert_eq!(kept.status, TurnStatus::Done);
    assert_eq!(kept.summary.as_deref(), Some("kept text"));
    let empty = after
        .for_owner("B")
        .wait("/w", Some("default"), None, None)
        .await;
    assert_eq!(empty.status, TurnStatus::Error);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lane_whose_process_died_still_refuses_a_different_model() {
    let harness = harness();
    let pool = Pool::new(harness.deps);
    pool.for_owner("A").send("/w", "hi", default_lane()).await;
    lock(&harness.clients)[0].fire_exit(None);

    let result = pool
        .for_owner("A")
        .send(
            "/w",
            "again",
            SendOptions {
                lane: Some("default".to_owned()),
                model: Some("swe-2-other".to_owned()),
                ..SendOptions::default()
            },
        )
        .await;

    assert!(result
        .error
        .as_deref()
        .expect("a dead lane refuses another model")
        .contains("already bound to model swe-2-high"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dying_lane_leaves_another_owners_lanes_json_entry_in_place() {
    let (_directory, lanes_path) = temp_lanes_path();
    let harness = harness();
    let mut deps = harness.deps;
    deps.lanes_path = Some(lanes_path.clone());
    let real_spawn = deps.spawn_client.clone();
    deps.spawn_client = spawn_with_own_session_ids(real_spawn, Arc::clone(&harness.clients));
    let pool = Pool::new(deps);
    pool.for_owner("A").send("/w", "hi", default_lane()).await;
    pool.for_owner("B").send("/w", "hi", default_lane()).await;

    lock(&harness.clients)[0].fire_exit(None);
    pool.for_owner("A").reset("/w", Some("default")).await;

    let persisted: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(&lanes_path).expect("lanes file exists after reset"),
    )
    .expect("lanes file is JSON");
    let entries = persisted.as_object().expect("lanes file root is an object");
    assert_eq!(entries.len(), 1);
    let entry = entries.values().next().expect("one lane entry remains");
    assert_eq!(
        entry.get("sessionId").and_then(|value| value.as_str()),
        Some("own-2")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn public_methods_act_for_owner_local() {
    let harness = harness();
    let pool = Pool::new(harness.deps);
    pool.send("/w", "hi", default_lane()).await;

    assert_eq!(
        pool.for_owner("local").status("/w", Some("default"), false).state,
        LaneState::Idle
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn status_adopts_an_orphan_whose_turn_is_in_flight() {
    let harness = harness();
    let pool = Pool::new(harness.deps);
    pool.for_owner("A").send("/w", "warm", default_lane()).await;
    let _turn = held_turn(&harness.clients);
    let running = pool
        .for_owner("A")
        .send(
            "/w",
            "slow",
            SendOptions {
                lane: Some("default".to_owned()),
                timeout_ms: Some(20),
                ..SendOptions::default()
            },
        )
        .await;
    assert_eq!(running.status, TurnStatus::Running);
    pool.release("A");

    let status = pool.for_owner("B").status("/w", Some("default"), false);

    assert_eq!(status.state, LaneState::Running);
    assert_eq!(status.owner.as_deref(), Some("B"));
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_adopts_an_orphan_and_cancels_its_turn() {
    let harness = harness();
    let pool = Pool::new(harness.deps);
    pool.for_owner("A").send("/w", "warm", default_lane()).await;
    let _turn = held_turn(&harness.clients);
    let running = pool
        .for_owner("A")
        .send(
            "/w",
            "slow",
            SendOptions {
                lane: Some("default".to_owned()),
                timeout_ms: Some(20),
                ..SendOptions::default()
            },
        )
        .await;
    assert_eq!(running.status, TurnStatus::Running);
    pool.release("A");

    let result = pool
        .for_owner("B")
        .cancel("/w", Some("default"), None)
        .await;

    assert_eq!(result.status, TurnStatus::Done);
    assert_eq!(result.stop_reason.as_deref(), Some("cancelled"));
    assert_eq!(result.error, None);
    assert_eq!(
        lock(&harness.clients)[0].cancels(),
        vec!["sess-1".to_owned()]
    );
}
