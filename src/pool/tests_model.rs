use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use serde_json::json;

use super::harness::{harness, temp_lanes_path, Harness, PromptHook, PromptOutcome};
use super::{executor_preamble, lock, rules_pointer, LaneUsage, Pool, SendOptions, ServerFreshness};
use crate::agent_client::{BoxFuture, PromptError};
use crate::types::TurnStatus;

#[tokio::test(flavor = "multi_thread")]
async fn usage_update_lands_on_lane_status_and_prompt_usage_stays_off_the_turn_result() {
    let Harness { deps, clients, .. } = harness();
    let pool = Pool::new(deps);
    pool.send("/repo", "first", SendOptions::default()).await;

    let client = lock(&clients)
        .first()
        .cloned()
        .expect("first send spawns a client");
    let hook_client = Arc::clone(&client);
    let hook: PromptHook = Arc::new(move |_, _| {
        hook_client.emit_update(json!({
            "sessionUpdate": "usage_update",
            "used": 1234,
            "size": 200_000,
            "_meta": { "inputTokens": 1000, "outputTokens": 234 }
        }));
        let future: BoxFuture<Result<PromptOutcome, PromptError>> = Box::pin(async move {
            let mut usage = serde_json::Map::new();
            usage.insert("totalTokens".to_owned(), json!(10));
            usage.insert("inputTokens".to_owned(), json!(8));
            Ok(PromptOutcome {
                stop_reason: "end_turn".to_owned(),
                usage: Some(usage),
                ..PromptOutcome::default()
            })
        });
        future
    });
    client.set_prompt_impl(Some(hook));
    let result = pool.send("/repo", "second", SendOptions::default()).await;

    assert_eq!(result.status, TurnStatus::Done);
    let result_json = serde_json::to_value(&result).expect("turn result serializes");
    assert!(result_json.get("usage").is_none());
    assert_eq!(
        pool.status("/repo", None, false).usage,
        Some(LaneUsage { used: 1234, size: 200_000 })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_model_passed_on_the_first_send_is_used_when_spawning_the_lane() {
    let Harness { deps, spawn_calls, .. } = harness();
    let pool = Pool::new(deps);

    let result = pool
        .send(
            "/repo",
            "hello",
            SendOptions {
                lane: Some("fast".to_owned()),
                model: Some("swe-2-max".to_owned()),
                ..SendOptions::default()
            },
        )
        .await;

    assert_eq!(result.status, TurnStatus::Done);
    assert_eq!(
        *lock(&spawn_calls),
        vec![(
            "/repo".to_owned(),
            "devin".to_owned(),
            Some("swe-2-max".to_owned())
        )]
    );
    assert_eq!(
        pool.status("/repo", Some("fast"), false).model.as_deref(),
        Some("swe-2-max")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_send_with_the_same_model_on_a_live_lane_succeeds() {
    let Harness { deps, clients, spawn_calls } = harness();
    let pool = Pool::new(deps);
    pool.send(
        "/repo",
        "first",
        SendOptions {
            model: Some("swe-2-max".to_owned()),
            ..SendOptions::default()
        },
    )
    .await;

    let result = pool
        .send(
            "/repo",
            "second",
            SendOptions {
                model: Some("swe-2-max".to_owned()),
                ..SendOptions::default()
            },
        )
        .await;

    assert_eq!(result.status, TurnStatus::Done);
    assert_eq!(lock(&spawn_calls).len(), 1);
    let client = lock(&clients)
        .first()
        .cloned()
        .expect("first send spawns a client");
    let executor_preamble = executor_preamble(Some("/b/brief.md"));
    let rules_pointer = rules_pointer(Some("/r/RULES.md")).expect("rules file gives a pointer");
    assert_eq!(
        client.prompts(),
        vec![
            format!("{executor_preamble}\n\n{rules_pointer}\n\nfirst"),
            format!("{executor_preamble}\n\nsecond"),
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_send_with_a_different_model_on_a_live_lane_errors_and_does_not_respawn() {
    let Harness { deps, spawn_calls, .. } = harness();
    let pool = Pool::new(deps);
    pool.send(
        "/repo",
        "first",
        SendOptions {
            model: Some("swe-2-max".to_owned()),
            ..SendOptions::default()
        },
    )
    .await;

    let result = pool
        .send(
            "/repo",
            "second",
            SendOptions {
                model: Some("swe-1-7".to_owned()),
                ..SendOptions::default()
            },
        )
        .await;

    assert_eq!(result.status, TurnStatus::Error);
    assert_eq!(
        result.error.as_deref(),
        Some(
            "lane 'default' is already bound to model swe-2-max; use a different session name to run swe-1-7"
        )
    );
    assert_eq!(lock(&spawn_calls).len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_model_outside_the_adapters_allowed_models_is_refused_before_any_spawn_and_the_lane_name_stays_free(
) {
    let Harness { mut deps, spawn_calls, .. } = harness();
    let mut devin = deps.adapters.remove(0);
    devin.default_model = Some("swe-2-1-max".to_owned());
    devin.allowed_models = Some(
        fancy_regex::Regex::new("^swe-2-1(-max)?$").expect("allowed model pattern compiles"),
    );
    deps.adapters = vec![devin];
    let pool = Pool::new(deps);

    let refused = pool
        .send(
            "/repo",
            "hello",
            SendOptions {
                model: Some("claude-sonnet-5-low".to_owned()),
                ..SendOptions::default()
            },
        )
        .await;
    let allowed = pool.send("/repo", "hello", SendOptions::default()).await;

    assert_eq!(
        serde_json::to_value(&refused).expect("turn result serializes"),
        json!({
            "status": "error",
            "error": "adapter devin runs only models matching /^swe-2-1(-max)?$/; refused claude-sonnet-5-low"
        })
    );
    assert_eq!(allowed.status, TurnStatus::Done);
    assert_eq!(
        *lock(&spawn_calls),
        vec![(
            "/repo".to_owned(),
            "devin".to_owned(),
            Some("swe-2-1-max".to_owned())
        )]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn once_dist_is_rebuilt_after_the_server_started_the_next_send_is_refused_and_spawns_nothing() {
    let Harness { mut deps, spawn_calls, .. } = harness();
    let built_at = Arc::new(Mutex::new(UNIX_EPOCH + Duration::from_secs(1_767_254_400)));
    let built_at_reader = Arc::clone(&built_at);
    deps.freshness = Some(ServerFreshness {
        started_at: UNIX_EPOCH + Duration::from_secs(1_767_258_000),
        built_at: Arc::new(move || *lock(&built_at_reader)),
        reload: "run agent-sidekick restart".to_owned(),
    });
    let pool = Pool::new(deps);

    let fresh = pool
        .send(
            "/repo",
            "hello",
            SendOptions {
                lane: Some("a".to_owned()),
                ..SendOptions::default()
            },
        )
        .await;
    *lock(&built_at) = UNIX_EPOCH + Duration::from_secs(1_767_261_600);
    let stale = pool
        .send(
            "/repo",
            "hello",
            SendOptions {
                lane: Some("b".to_owned()),
                ..SendOptions::default()
            },
        )
        .await;

    assert_eq!(fresh.status, TurnStatus::Done);
    assert_eq!(
        serde_json::to_value(&stale).expect("turn result serializes"),
        json!({
            "status": "error",
            "error": "sidekick is stale: dist/ rebuilt at 2026-01-01T10:00:00.000Z after this server started at 2026-01-01T09:00:00.000Z; run agent-sidekick restart"
        })
    );
    assert_eq!(lock(&spawn_calls).len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lane_created_with_no_model_uses_the_default_model() {
    let Harness { deps, spawn_calls, .. } = harness();
    let pool = Pool::new(deps);

    pool.send("/repo", "hello", SendOptions::default()).await;

    assert_eq!(
        *lock(&spawn_calls),
        vec![(
            "/repo".to_owned(),
            "devin".to_owned(),
            Some("swe-2-high".to_owned())
        )]
    );
    assert_eq!(
        pool.status("/repo", None, false).model.as_deref(),
        Some("swe-2-high")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restarted_pool_keeps_the_persisted_lanes_model_not_the_default() {
    let (_directory, lanes_path) = temp_lanes_path();
    let Harness { mut deps, .. } = harness();
    deps.lanes_path = Some(lanes_path.clone());
    let first_pool = Pool::new(deps);
    first_pool
        .send(
            "/repo",
            "hello",
            SendOptions {
                model: Some("swe-2-max".to_owned()),
                ..SendOptions::default()
            },
        )
        .await;

    let Harness { mut deps, spawn_calls, .. } = harness();
    deps.lanes_path = Some(lanes_path);
    let pool = Pool::new(deps);
    let result = pool.send("/repo", "again", SendOptions::default()).await;

    assert_eq!(result.status, TurnStatus::Done);
    assert_eq!(
        *lock(&spawn_calls),
        vec![(
            "/repo".to_owned(),
            "devin".to_owned(),
            Some("swe-2-max".to_owned())
        )]
    );
    assert_eq!(
        pool.status("/repo", None, false).model.as_deref(),
        Some("swe-2-max")
    );
}
