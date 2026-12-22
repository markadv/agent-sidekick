use std::time::Duration;

use tokio::time::sleep;

use super::harness::{harness, held_turn, temp_lanes_path, test_adapters, Harness, PromptOutcome};
use super::{lock, Pool, SendOptions};
use crate::types::{LaneState, TurnStatus};

const IDLE_MS: u64 = 40;

fn idle_harness(idle_stop_ms: Option<u64>) -> (Harness, tempfile::TempDir) {
    let mut harness = harness();
    let (directory, lanes_path) = temp_lanes_path();
    harness.deps.lanes_path = Some(lanes_path);
    let mut adapters = test_adapters();
    adapters[0].idle_stop_ms = idle_stop_ms;
    harness.deps.adapters = adapters;
    (harness, directory)
}

async fn wait_for_prompt_count(harness: &Harness, client_index: usize, expected: usize) {
    for _ in 0..50 {
        if lock(&harness.clients)[client_index].prompts().len() == expected {
            return;
        }
        sleep(Duration::from_millis(1)).await;
    }
    assert_eq!(lock(&harness.clients)[client_index].prompts().len(), expected);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_idle_lanes_process_stops_after_the_idle_time_the_lane_and_its_session_stay() {
    let (harness, _directory) = idle_harness(Some(IDLE_MS));
    let lanes_path = harness.deps.lanes_path.clone().expect("idle harness has a lanes path");
    let pool = Pool::new(harness.deps.clone());
    pool.send("/repo", "hello", SendOptions::default()).await;
    assert!(!lock(&harness.clients)[0].closed());

    sleep(Duration::from_millis(IDLE_MS * 3)).await;

    assert!(lock(&harness.clients)[0].closed());
    let status = pool.status("/repo", None, false);
    assert_eq!(status.state, LaneState::None);
    assert_eq!(status.session_id.as_deref(), Some("sess-1"));
    let lanes: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(lanes_path).expect("lanes file is readable"),
    )
    .expect("lanes file is valid JSON");
    assert_eq!(lanes.as_object().expect("lanes file is an object").len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_next_send_starts_a_new_process_and_reloads_the_saved_session_with_no_context_lost() {
    let (harness, _directory) = idle_harness(Some(IDLE_MS));
    let pool = Pool::new(harness.deps.clone());
    pool.send("/repo", "hello", SendOptions::default()).await;
    sleep(Duration::from_millis(IDLE_MS * 3)).await;

    let result = pool.send("/repo", "again", SendOptions::default()).await;

    assert_eq!(result.status, TurnStatus::Done);
    assert!(result.context_lost.is_none());
    assert_eq!(lock(&harness.spawn_calls).len(), 2);
    assert_eq!(
        lock(&harness.clients)[1].loads(),
        vec![("/repo".to_owned(), "sess-1".to_owned())]
    );
    assert!(lock(&harness.clients)[1].sessions().is_empty());
    assert_eq!(lock(&harness.clients)[1].prompts().len(), 1);
    assert_eq!(pool.status("/repo", None, false).session_id.as_deref(), Some("sess-1"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_send_inside_the_idle_time_keeps_the_same_process() {
    // Margins well above Windows' 15.6 ms timer tick, which a 40 ms idle time with a 10 ms margin missed.
    let idle_ms = 400;
    let (harness, _directory) = idle_harness(Some(idle_ms));
    let pool = Pool::new(harness.deps.clone());
    pool.send("/repo", "hello", SendOptions::default()).await;
    sleep(Duration::from_millis(idle_ms / 2)).await;
    pool.send("/repo", "again", SendOptions::default()).await;
    sleep(Duration::from_millis(idle_ms / 2 + 50)).await;

    assert_eq!(lock(&harness.clients).len(), 1);
    assert!(!lock(&harness.clients)[0].closed());
    assert_eq!(pool.status("/repo", None, false).state, LaneState::Idle);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_running_turn_is_never_stopped_however_long_it_takes() {
    let (harness, _directory) = idle_harness(Some(IDLE_MS));
    let pool = Pool::new(harness.deps.clone());
    pool.send("/repo", "first", SendOptions::default()).await;
    let turn = held_turn(&harness.clients);
    let pending_pool = pool.clone();
    let pending = tokio::spawn(async move {
        pending_pool
            .send("/repo", "second", SendOptions::default())
            .await
    });
    wait_for_prompt_count(&harness, 0, 2).await;

    sleep(Duration::from_millis(IDLE_MS * 3)).await;
    assert!(!lock(&harness.clients)[0].closed());
    turn.send(PromptOutcome {
        stop_reason: "end_turn".to_owned(),
        ..PromptOutcome::default()
    })
    .expect("held turn receiver is waiting");
    assert_eq!(pending.await.expect("pending send task finishes").status, TurnStatus::Done);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reset_after_an_idle_stop_drops_the_saved_session_so_the_next_send_reports_context_lost() {
    let (harness, _directory) = idle_harness(Some(IDLE_MS));
    let pool = Pool::new(harness.deps.clone());
    pool.send("/repo", "hello", SendOptions::default()).await;
    sleep(Duration::from_millis(IDLE_MS * 3)).await;

    pool.reset("/repo", None).await;
    let result = pool.send("/repo", "again", SendOptions::default()).await;

    assert_eq!(result.status, TurnStatus::Done);
    assert_eq!(result.context_lost, Some(true));
}

#[tokio::test(flavor = "multi_thread")]
async fn resetting_a_lane_mid_turn_leaves_no_idle_timer_that_closes_the_client_again() {
    let (harness, _directory) = idle_harness(Some(IDLE_MS));
    let pool = Pool::new(harness.deps.clone());
    pool.send("/repo", "first", SendOptions::default()).await;
    let _turn = held_turn(&harness.clients);
    let pending_pool = pool.clone();
    let _pending = tokio::spawn(async move {
        pending_pool
            .send("/repo", "second", SendOptions::default())
            .await
    });
    wait_for_prompt_count(&harness, 0, 2).await;

    pool.reset("/repo", None).await;
    let closes = lock(&harness.clients)[0].close_calls();
    sleep(Duration::from_millis(IDLE_MS * 3)).await;

    assert_eq!(lock(&harness.clients)[0].close_calls(), closes);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_adapter_without_idle_stop_ms_is_never_stopped() {
    let (harness, _directory) = idle_harness(None);
    let pool = Pool::new(harness.deps.clone());
    pool.send("/repo", "hello", SendOptions::default()).await;
    sleep(Duration::from_millis(IDLE_MS * 3)).await;

    assert!(!lock(&harness.clients)[0].closed());
    assert_eq!(pool.status("/repo", None, false).state, LaneState::Idle);
}
