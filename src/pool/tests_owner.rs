use serde_json::json;

use super::harness::{harness, held_turn, temp_lanes_path, PromptOutcome};
use super::{lock, Pool, SendOptions};
use crate::types::TurnStatus;

#[tokio::test(flavor = "multi_thread")]
async fn two_owners_same_folder_and_lane_name_get_separate_lanes() {
    let harness = harness();
    let pool = Pool::new(harness.deps);
    pool.for_owner("A")
        .send(
            "/w",
            "hi",
            SendOptions {
                lane: Some("default".to_owned()),
                ..SendOptions::default()
            },
        )
        .await;
    pool.for_owner("B")
        .send(
            "/w",
            "hi",
            SendOptions {
                lane: Some("default".to_owned()),
                ..SendOptions::default()
            },
        )
        .await;

    assert_eq!(lock(&harness.spawn_calls).len(), 2);
    let lanes = pool.for_owner("A").list();
    assert_eq!(lanes.len(), 1);
    assert_eq!(
        serde_json::to_value(&lanes[0].owner).expect("owner serializes"),
        json!("A")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_owner_cannot_see_or_reset_another_live_owners_lane() {
    let (_directory, lanes_path) = temp_lanes_path();
    let harness = harness();
    let mut deps = harness.deps;
    deps.lanes_path = Some(lanes_path);
    let pool = Pool::new(deps);
    pool.for_owner("A")
        .send(
            "/w",
            "hi",
            SendOptions {
                lane: Some("default".to_owned()),
                ..SendOptions::default()
            },
        )
        .await;

    let seen_by_b = pool.for_owner("B").status("/w", Some("default"), false);
    assert_eq!(
        serde_json::to_value(seen_by_b.state).expect("lane state serializes"),
        json!("none")
    );
    assert_eq!(seen_by_b.session_id, None);
    pool.for_owner("B").reset("/w", Some("default")).await;
    assert_eq!(
        serde_json::to_value(pool.for_owner("A").status("/w", Some("default"), false).state)
            .expect("lane state serializes"),
        json!("idle")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn release_orphans_the_lane_the_next_sender_with_the_same_folder_and_name_adopts_it_without_a_new_spawn() {
    let harness = harness();
    let pool = Pool::new(harness.deps);
    pool.for_owner("A")
        .send(
            "/w",
            "hi",
            SendOptions {
                lane: Some("default".to_owned()),
                ..SendOptions::default()
            },
        )
        .await;

    pool.release("A");
    let lanes = pool.for_owner("B").list();
    assert_eq!(lanes.len(), 1);
    assert_eq!(
        serde_json::to_value(lanes[0].orphan).expect("orphan serializes"),
        json!(true)
    );
    pool.for_owner("B")
        .send(
            "/w",
            "again",
            SendOptions {
                lane: Some("default".to_owned()),
                ..SendOptions::default()
            },
        )
        .await;

    assert_eq!(lock(&harness.spawn_calls).len(), 1);
    assert_eq!(
        serde_json::to_value(&pool.for_owner("B").status("/w", Some("default"), false).owner)
            .expect("owner serializes"),
        json!("B")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_orphans_unclaimed_result_goes_to_the_adopters_wait() {
    let harness = harness();
    let pool = Pool::new(harness.deps);
    pool.for_owner("A")
        .send(
            "/w",
            "first",
            SendOptions {
                lane: Some("default".to_owned()),
                ..SendOptions::default()
            },
        )
        .await;

    let turn = held_turn(&harness.clients);
    let running = pool
        .for_owner("A")
        .send(
            "/w",
            "slow",
            SendOptions {
                lane: Some("default".to_owned()),
                timeout_ms: Some(50),
                ..SendOptions::default()
            },
        )
        .await;
    assert_eq!(running.status, TurnStatus::Running);

    pool.release("A");
    lock(&harness.clients)[0].emit_chunk("late text");
    turn.send(PromptOutcome {
        stop_reason: "end_turn".to_owned(),
        ..PromptOutcome::default()
    })
    .expect("held turn receiver is waiting");
    let result = pool.for_owner("B").wait("/w", Some("default"), None, None).await;

    assert_eq!(result.status, TurnStatus::Done);
    assert_eq!(result.summary.as_deref(), Some("late text"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_persisted_lane_is_adopted_by_any_owner_after_restart() {
    let (_directory, lanes_path) = temp_lanes_path();
    let first = harness();
    let mut first_deps = first.deps;
    first_deps.lanes_path = Some(lanes_path.clone());
    Pool::new(first_deps)
        .for_owner("A")
        .send(
            "/w",
            "hi",
            SendOptions {
                lane: Some("default".to_owned()),
                ..SendOptions::default()
            },
        )
        .await;

    let second = harness();
    let mut second_deps = second.deps;
    second_deps.lanes_path = Some(lanes_path);
    Pool::new(second_deps)
        .for_owner("B")
        .send(
            "/w",
            "again",
            SendOptions {
                lane: Some("default".to_owned()),
                ..SendOptions::default()
            },
        )
        .await;

    assert_eq!(
        lock(&second.clients)[0].loads(),
        vec![("/w".to_owned(), "sess-1".to_owned())]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_live_owners_first_turn_on_the_same_folder_and_lane_is_not_context_lost() {
    let harness = harness();
    let pool = Pool::new(harness.deps);
    pool.for_owner("A")
        .send(
            "/w",
            "hi",
            SendOptions {
                lane: Some("default".to_owned()),
                ..SendOptions::default()
            },
        )
        .await;

    let result = pool
        .for_owner("B")
        .send(
            "/w",
            "hi",
            SendOptions {
                lane: Some("default".to_owned()),
                ..SendOptions::default()
            },
        )
        .await;

    assert_eq!(result.status, TurnStatus::Done);
    assert_eq!(result.context_lost, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_adopted_lane_whose_process_died_reports_context_lost_to_the_adopter() {
    let harness = harness();
    let pool = Pool::new(harness.deps);
    pool.for_owner("A")
        .send(
            "/w",
            "hi",
            SendOptions {
                lane: Some("default".to_owned()),
                ..SendOptions::default()
            },
        )
        .await;
    pool.release("A");
    pool.for_owner("B").wait("/w", Some("default"), None, None).await;
    lock(&harness.clients)[0].fire_exit(None);

    let result = pool
        .for_owner("B")
        .send(
            "/w",
            "again",
            SendOptions {
                lane: Some("default".to_owned()),
                ..SendOptions::default()
            },
        )
        .await;

    assert_eq!(result.context_lost, Some(true));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lanes_file_written_by_the_ts_server_loads_unchanged() {
    let directory = tempfile::tempdir().expect("temporary lanes directory");
    let lanes_path = directory.path().join("lanes.json");
    std::fs::write(
        &lanes_path,
        include_str!("../../tests/fixtures/ts-lanes.json"),
    )
    .expect("TS lanes fixture copies to lanes.json");
    std::fs::write(
        directory.path().join("agent-sidekick-unclaimed.json"),
        include_str!("../../tests/fixtures/ts-unclaimed.json"),
    )
    .expect("TS unclaimed fixture copies beside lanes.json");
    let harness = harness();
    let mut deps = harness.deps;
    deps.lanes_path = Some(lanes_path.to_string_lossy().into_owned());
    let pool = Pool::new(deps);

    let status = pool.for_owner("B").status("/w/other", Some("review"), false);
    assert_eq!(status.session_id.as_deref(), Some("sess-1"));
    assert_eq!(status.model.as_deref(), Some("swe-2-other"));
    assert_eq!(
        serde_json::to_value(&status.adapter).expect("adapter serializes"),
        json!("devin")
    );
    let result = pool.for_owner("B").wait("/w", Some("default"), None, None).await;
    assert_eq!(result.status, TurnStatus::Done);
    assert_eq!(result.summary.as_deref(), Some("kept text"));
    let result = pool
        .for_owner("B")
        .send(
            "/w",
            "again",
            SendOptions {
                lane: Some("default".to_owned()),
                ..SendOptions::default()
            },
        )
        .await;

    assert_eq!(result.status, TurnStatus::Done);
    assert_eq!(result.context_lost, None);
    assert_eq!(
        lock(&harness.clients)[0].loads(),
        vec![("/w".to_owned(), "sess-1".to_owned())]
    );
}
