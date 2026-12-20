use std::fs;
use std::sync::Arc;

use serde_json::json;
use tempfile::TempDir;

use super::harness::{harness, temp_lanes_path};
use super::{executor_preamble, lock, persist_key, rules_pointer, Pool, SendOptions, SpawnClient};
use crate::agent_client::AgentClient;
use crate::types::TurnStatus;

fn adapter_send_options(adapter: &str) -> SendOptions {
    SendOptions { adapter: Some(adapter.to_owned()), ..Default::default() }
}

fn lanes_file_with_persisted_lane(adapter: &str, model: Option<&str>) -> (TempDir, String) {
    let (directory, path) = temp_lanes_path();
    let mut lane = json!({
        "sessionId": "sess-1",
        "cwd": "/repo",
        "adapter": adapter,
        "route": null,
    });
    if let Some(model) = model {
        lane.as_object_mut()
            .expect("persisted lane is an object")
            .insert("model".to_owned(), json!(model));
    }
    let mut lanes = serde_json::Map::new();
    lanes.insert(persist_key("/repo", "default"), lane);
    let contents = serde_json::to_string(&lanes).expect("lanes JSON serializes");
    fs::write(&path, contents).expect("write lanes.json");
    (directory, path)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lane_opened_on_a_named_adapter_spawns_that_adapter_with_its_own_default_model() {
    let h = harness();
    let pool = Pool::new(h.deps);

    let result = pool.send("/repo", "hello", adapter_send_options("other")).await;

    assert_eq!(result.status, TurnStatus::Done);
    assert_eq!(
        *lock(&h.spawn_calls),
        vec![("/repo".to_owned(), "other".to_owned(), None)]
    );
    assert_eq!(pool.status("/repo", None, false).adapter, "other");
    assert_eq!(pool.status("/repo", None, false).model, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_send_naming_another_adapter_on_a_live_lane_errors_and_does_not_respawn() {
    let h = harness();
    let pool = Pool::new(h.deps);
    pool.send("/repo", "first", adapter_send_options("other")).await;

    let result = pool.send("/repo", "second", adapter_send_options("devin")).await;

    assert_eq!(result.status, TurnStatus::Error);
    assert_eq!(
        result.error.as_deref(),
        Some("lane 'default' is already bound to adapter other; use a different session name to run devin")
    );
    assert_eq!(lock(&h.spawn_calls).len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_follow_up_send_with_no_adapter_stays_on_the_lanes_adapter() {
    let h = harness();
    let pool = Pool::new(h.deps);
    pool.send("/repo", "first", adapter_send_options("other")).await;

    let result = pool.send("/repo", "second", SendOptions::default()).await;

    assert_eq!(result.status, TurnStatus::Done);
    assert_eq!(lock(&h.spawn_calls).len(), 1);
    let preamble = executor_preamble(Some("/b/brief.md"));
    let rules = rules_pointer(Some("/r/RULES.md")).expect("rules pointer");
    assert_eq!(
        lock(&h.clients)[0].prompts(),
        vec![
            format!("{preamble}\n\n{rules}\n\nfirst"),
            format!("{preamble}\n\nsecond"),
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unknown_adapter_errors_spawns_nothing_and_opens_no_lane() {
    let h = harness();
    let pool = Pool::new(h.deps);

    let result = pool.send("/repo", "hello", adapter_send_options("nope")).await;

    assert_eq!(
        serde_json::to_value(result).expect("TurnResult serializes"),
        json!({
            "status": "error",
            "error": "unknown adapter 'nope'; known: devin, other, claude",
        })
    );
    assert_eq!(lock(&h.spawn_calls).len(), 0);
    assert_eq!(pool.list().len(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restarted_pool_keeps_the_persisted_lanes_adapter() {
    let (_directory, lanes_path) = lanes_file_with_persisted_lane("other", None);
    let mut h = harness();
    h.deps.lanes_path = Some(lanes_path);
    let pool = Pool::new(h.deps);

    let result = pool.send("/repo", "again", SendOptions::default()).await;

    assert_eq!(result.status, TurnStatus::Done);
    assert_eq!(
        *lock(&h.spawn_calls),
        vec![("/repo".to_owned(), "other".to_owned(), None)]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restarted_pool_refuses_another_adapter_on_a_persisted_lane() {
    let (_directory, lanes_path) = lanes_file_with_persisted_lane("other", None);
    let mut h = harness();
    h.deps.lanes_path = Some(lanes_path);
    let pool = Pool::new(h.deps);

    let result = pool.send("/repo", "again", adapter_send_options("devin")).await;

    assert_eq!(result.status, TurnStatus::Error);
    assert_eq!(
        result.error.as_deref(),
        Some("lane 'default' is already bound to adapter other; use a different session name to run devin")
    );
    assert_eq!(lock(&h.spawn_calls).len(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unopened_lane_reports_the_default_adapter_and_its_default_model() {
    let h = harness();
    let pool = Pool::new(h.deps);

    let status = pool.status("/repo", None, false);

    assert_eq!(
        serde_json::to_value(status).expect("LaneStatus serializes"),
        json!({
            "name": "default",
            "state": "none",
            "adapter": "devin",
            "model": "swe-2-high",
            "cwd": "/repo",
        })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_adapter_stays_refused_on_retry() {
    let (_directory, lanes_path) = lanes_file_with_persisted_lane("other", None);
    let mut h = harness();
    h.deps.lanes_path = Some(lanes_path);
    let pool = Pool::new(h.deps);

    let refused = pool.send("/repo", "again", adapter_send_options("devin")).await;
    let retried = pool.send("/repo", "again", adapter_send_options("devin")).await;

    for result in [refused, retried] {
        assert_eq!(result.status, TurnStatus::Error);
        assert_eq!(
            result.error.as_deref(),
            Some("lane 'default' is already bound to adapter other; use a different session name to run devin")
        );
    }
    assert_eq!(lock(&h.spawn_calls).len(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lane_whose_spawn_failed_refuses_another_adapter() {
    let mut h = harness();
    let recorded_spawn_calls = Arc::clone(&h.spawn_calls);
    let spawn_client: SpawnClient = Arc::new(move |request| {
        lock(&recorded_spawn_calls).push((
            request.cwd.clone(),
            request.adapter.name.clone(),
            request.model.clone(),
        ));
        Box::pin(async move {
            Err::<Arc<dyn AgentClient>, String>("spawn blew up".to_owned())
        })
    });
    h.deps.spawn_client = spawn_client;
    let pool = Pool::new(h.deps);

    let failed = pool.send("/repo", "hello", adapter_send_options("other")).await;
    let refused = pool.send("/repo", "again", adapter_send_options("devin")).await;

    assert_eq!(failed.status, TurnStatus::Error);
    assert_eq!(refused.status, TurnStatus::Error);
    assert_eq!(
        refused.error.as_deref(),
        Some("lane 'default' is already bound to adapter other; use a different session name to run devin")
    );
    assert_eq!(
        *lock(&h.spawn_calls),
        vec![("/repo".to_owned(), "other".to_owned(), None)]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_persisted_lane_on_a_removed_adapter_errors_and_reset_frees_it() {
    let (_directory, lanes_path) = lanes_file_with_persisted_lane("gone", None);
    let mut h = harness();
    h.deps.lanes_path = Some(lanes_path.clone());
    let pool = Pool::new(h.deps);

    let result = pool.send("/repo", "again", SendOptions::default()).await;

    assert_eq!(
        serde_json::to_value(result).expect("TurnResult serializes"),
        json!({
            "status": "error",
            "error": "lane 'default' is bound to adapter 'gone', which is not in the adapter file (known: devin, other, claude); agent_reset the lane or use a different session name",
        })
    );
    assert_eq!(lock(&h.spawn_calls).len(), 0);

    pool.reset("/repo", None).await;
    let saved = fs::read_to_string(&lanes_path).expect("lanes.json exists");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&saved).expect("lanes.json parses"),
        json!({})
    );

    let next = pool.send("/repo", "hello", SendOptions::default()).await;
    assert_eq!(next.status, TurnStatus::Done);
    assert_eq!(
        *lock(&h.spawn_calls),
        vec![(
            "/repo".to_owned(),
            "devin".to_owned(),
            Some("swe-2-high".to_owned()),
        )]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn status_reports_a_persisted_lane_that_is_not_loaded() {
    let (_directory, lanes_path) = lanes_file_with_persisted_lane("other", Some("m-test"));
    let mut h = harness();
    h.deps.lanes_path = Some(lanes_path);
    let pool = Pool::new(h.deps);

    let status = pool.status("/repo", None, false);

    assert_eq!(
        serde_json::to_value(status).expect("LaneStatus serializes"),
        json!({
            "name": "default",
            "state": "none",
            "adapter": "other",
            "model": "m-test",
            "cwd": "/repo",
            "sessionId": "sess-1",
        })
    );
}
