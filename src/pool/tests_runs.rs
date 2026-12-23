use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use fancy_regex::RegexBuilder;
use serde_json::{json, Map, Value};
use tokio::time::sleep;

use super::harness::{harness, held_turn, temp_lanes_path, Harness, PromptHook};
use super::{lock, Pool, PoolDeps, SendOptions};
use crate::agent_client::{BoxFuture, PromptError, PromptOutcome};
use crate::events::read_events;
use crate::model_routing::brief_sha;
use crate::run_event::{create_run_recorder, run_event, RunRecord, RunRecorder};
use crate::types::{LaneState, TurnStatus, TurnWork};

fn recorded_runs(deps: &mut PoolDeps) -> Arc<Mutex<Vec<RunRecord>>> {
    let runs = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&runs);
    let recorder: RunRecorder = Arc::new(move |run| lock(&sink).push(run.clone()));
    deps.record_run = Some(recorder);
    runs
}

fn limited_harness() -> (Harness, Arc<Mutex<Vec<RunRecord>>>) {
    let mut h = harness();
    let mut pattern = RegexBuilder::new("usage limit");
    pattern.case_insensitive(true);
    h.deps.adapters[0].usage_limit_patterns =
        vec![pattern.build().expect("usage-limit pattern compiles")];
    let runs = recorded_runs(&mut h.deps);
    (h, runs)
}

fn object_map(value: Value) -> Map<String, Value> {
    value.as_object().expect("usage is an object").clone()
}

fn end_turn() -> PromptOutcome {
    PromptOutcome { stop_reason: "end_turn".to_owned(), ..PromptOutcome::default() }
}

fn lane_options(lane: &str) -> SendOptions {
    SendOptions { lane: Some(lane.to_owned()), ..SendOptions::default() }
}

#[tokio::test(flavor = "multi_thread")]
async fn each_finished_turn_records_one_run() {
    let mut h = harness();
    let runs = recorded_runs(&mut h.deps);
    let pool = Pool::new(h.deps);

    pool.send("/repo", "hi", SendOptions::default()).await;

    let runs = lock(&runs);
    assert_eq!(runs.len(), 1);
    let run = &runs[0];
    assert_eq!(run.lane, "default");
    assert_eq!(run.adapter, "devin");
    assert_eq!(run.model.as_deref(), Some("swe-2-high"));
    assert_eq!(run.session_id.as_deref(), Some("sess-1"));
    assert_eq!(run.result.status, TurnStatus::Done);
    assert_eq!(run.result.stop_reason.as_deref(), Some("end_turn"));
    assert_eq!(run.result.text.as_deref(), Some("chunk onechunk two"));
    assert_eq!(run.work, TurnWork { reads: 0, edits: 0, commands: 0 });
    assert!(!run.usage_limited);
    assert_eq!(run.role, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_turn_records_once_and_its_late_response_records_nothing() {
    let mut h = harness();
    let runs = recorded_runs(&mut h.deps);
    let pool = Pool::new(h.deps);
    pool.send("/repo", "first", SendOptions::default()).await;

    let turn = held_turn(&h.clients);
    let sending_pool = pool.clone();
    let pending = tokio::spawn(async move {
        sending_pool.send("/repo", "second", SendOptions::default()).await
    });
    sleep(Duration::from_millis(10)).await;
    pool.cancel("/repo", None, None).await;
    pending.await.expect("send task finished");
    turn.send(end_turn()).expect("held turn resolves");
    sleep(Duration::from_millis(10)).await;

    {
        let runs = lock(&runs);
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0].result.stop_reason.as_deref(), Some("end_turn"));
        assert_eq!(runs[1].result.stop_reason.as_deref(), Some("cancelled"));
    }
    pool.send("/repo", "third", SendOptions::default()).await;
    assert_eq!(lock(&runs).len(), 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn role_and_completed_tool_work_land_on_the_run() {
    let mut h = harness();
    let runs = recorded_runs(&mut h.deps);
    let pool = Pool::new(h.deps);
    pool.send("/repo", "warm up", SendOptions::default()).await;

    let client = lock(&h.clients).first().cloned().expect("one client");
    let weak_client = Arc::downgrade(&client);
    let hook: PromptHook = Arc::new(move |_, _| {
        let client = weak_client.upgrade().expect("client lives");
        client.emit_update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "t1",
            "kind": "execute",
            "status": "completed"
        }));
        client.emit_update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "t2",
            "kind": "edit",
            "status": "failed"
        }));
        let future: BoxFuture<Result<PromptOutcome, PromptError>> =
            Box::pin(async move { Ok(end_turn()) });
        future
    });
    client.set_prompt_impl(Some(hook));
    pool.send(
        "/repo",
        "work",
        SendOptions { role: Some("executor".to_owned()), ..SendOptions::default() },
    )
    .await;

    let runs = lock(&runs);
    assert_eq!(runs[1].role.as_deref(), Some("executor"));
    assert_eq!(runs[1].work, TurnWork { reads: 0, edits: 0, commands: 1 });
}

#[tokio::test(flavor = "multi_thread")]
async fn an_error_turn_records_a_run() {
    let mut h = harness();
    let runs = recorded_runs(&mut h.deps);
    let pool = Pool::new(h.deps);
    pool.send("/repo", "warm up", SendOptions::default()).await;

    let client = lock(&h.clients).first().cloned().expect("one client");
    let hook: PromptHook = Arc::new(|_, _| {
        let future: BoxFuture<Result<PromptOutcome, PromptError>> =
            Box::pin(async move { Err(PromptError::new("boom")) });
        future
    });
    client.set_prompt_impl(Some(hook));
    pool.send("/repo", "fails", SendOptions::default()).await;

    let runs = lock(&runs);
    assert_eq!(runs[1].result.status, TurnStatus::Error);
    assert_eq!(runs[1].result.error.as_deref(), Some("boom"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_throwing_run_recorder_still_resolves_the_turn_and_frees_the_lane() {
    let mut h = harness();
    let recorder: RunRecorder = Arc::new(|_| panic!("telemetry blew up"));
    h.deps.record_run = Some(recorder);
    let pool = Pool::new(h.deps);

    let result = tokio::time::timeout(
        Duration::from_millis(20),
        pool.send("/repo", "hello", SendOptions::default()),
    )
    .await
    .expect("turn is not still pending");

    assert_eq!(result.status, TurnStatus::Done);
    assert_eq!(pool.status("/repo", None, false).state, LaneState::Idle);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_sums_its_per_request_usage_updates_and_skips_subagent_duplicates() {
    let mut h = harness();
    let runs = recorded_runs(&mut h.deps);
    let pool = Pool::new(h.deps);
    pool.send("/repo", "warm up", SendOptions::default()).await;

    let client = lock(&h.clients).first().cloned().expect("one client");
    let weak_client = Arc::downgrade(&client);
    let usage = object_map(json!({
        "totalTokens": 20772,
        "inputTokens": 20758,
        "outputTokens": 14,
        "cachedReadTokens": 20128
    }));
    let hook: PromptHook = Arc::new(move |_, _| {
        let client = weak_client.upgrade().expect("client lives");
        for (used, meta) in [
            (20567, json!({ "cognition.ai/inputTokens": 20129, "cognition.ai/outputTokens": 438 })),
            (20567, json!({
                "cognition.ai/inputTokens": 20129,
                "cognition.ai/outputTokens": 438,
                "cognition.ai/subagent_context": { "parentAgentId": "root" }
            })),
            (20772, json!({
                "cognition.ai/inputTokens": 20758,
                "cognition.ai/outputTokens": 14,
                "cognition.ai/cachedReadTokens": 20128
            })),
            (20772, json!({
                "cognition.ai/inputTokens": 20758,
                "cognition.ai/outputTokens": 14,
                "cognition.ai/cachedReadTokens": 20128,
                "cognition.ai/subagent_context": { "parentAgentId": "root" }
            })),
        ] {
            client.emit_update(json!({
                "sessionUpdate": "usage_update",
                "used": used,
                "size": 262000,
                "_meta": meta
            }));
        }
        let usage = usage.clone();
        let future: BoxFuture<Result<PromptOutcome, PromptError>> = Box::pin(async move {
            Ok(PromptOutcome { usage: Some(usage), ..end_turn() })
        });
        future
    });
    client.set_prompt_impl(Some(hook));
    pool.send("/repo", "work", SendOptions::default()).await;

    let event = {
        let runs = lock(&runs);
        run_event(&runs[1])
    };
    assert_eq!(event.get("tokens"), Some(&json!(41339)));
    let detail = event.get("detail").and_then(Value::as_object).expect("event detail");
    assert_eq!(detail.get("input_tokens"), Some(&json!(40887)));
    assert_eq!(detail.get("output_tokens"), Some(&json!(452)));
    assert_eq!(detail.get("usage_basis"), Some(&json!("per_request_sum")));
    assert_eq!(detail.get("requests"), Some(&json!(2)));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_per_request_sum_counts_only_its_own_turns_updates() {
    let mut h = harness();
    let runs = recorded_runs(&mut h.deps);
    let pool = Pool::new(h.deps);
    pool.send("/repo", "warm up", SendOptions::default()).await;

    let client = lock(&h.clients).first().cloned().expect("one client");
    let weak_client = Arc::downgrade(&client);
    let hook: PromptHook = Arc::new(move |_, _| {
        let client = weak_client.upgrade().expect("client lives");
        client.emit_update(json!({
            "sessionUpdate": "usage_update",
            "used": 110,
            "size": 262000,
            "_meta": { "cognition.ai/inputTokens": 100, "cognition.ai/outputTokens": 10 }
        }));
        let future: BoxFuture<Result<PromptOutcome, PromptError>> =
            Box::pin(async move { Ok(end_turn()) });
        future
    });
    client.set_prompt_impl(Some(hook));
    pool.send("/repo", "first", SendOptions::default()).await;

    let weak_client = Arc::downgrade(&client);
    let hook: PromptHook = Arc::new(move |_, _| {
        let client = weak_client.upgrade().expect("client lives");
        client.emit_update(json!({
            "sessionUpdate": "usage_update",
            "used": 220,
            "size": 262000,
            "_meta": { "cognition.ai/inputTokens": 200, "cognition.ai/outputTokens": 20 }
        }));
        let future: BoxFuture<Result<PromptOutcome, PromptError>> =
            Box::pin(async move { Ok(end_turn()) });
        future
    });
    client.set_prompt_impl(Some(hook));
    pool.send("/repo", "second", SendOptions::default()).await;

    let events = {
        let runs = lock(&runs);
        (run_event(&runs[1]), run_event(&runs[2]))
    };
    let first_detail = events.0.get("detail").and_then(Value::as_object).expect("first detail");
    assert_eq!(first_detail.get("input_tokens"), Some(&json!(100)));
    assert_eq!(first_detail.get("output_tokens"), Some(&json!(10)));
    assert_eq!(first_detail.get("requests"), Some(&json!(1)));
    let second_detail = events.1.get("detail").and_then(Value::as_object).expect("second detail");
    assert_eq!(second_detail.get("input_tokens"), Some(&json!(200)));
    assert_eq!(second_detail.get("output_tokens"), Some(&json!(20)));
    assert_eq!(second_detail.get("requests"), Some(&json!(1)));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_counts_the_distinct_subagents_it_started_and_the_next_turn_starts_at_zero() {
    let mut h = harness();
    let runs = recorded_runs(&mut h.deps);
    let pool = Pool::new(h.deps);
    pool.send("/repo", "warm up", SendOptions::default()).await;

    let client = lock(&h.clients).first().cloned().expect("one client");
    let weak_client = Arc::downgrade(&client);
    let started = json!({ "cognition.ai/subagent_started": { "agentId": "sub" } });
    let hook: PromptHook = Arc::new(move |_, _| {
        let client = weak_client.upgrade().expect("client lives");
        client.emit_update(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "sub-1",
            "_meta": started.clone()
        }));
        client.emit_update(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "sub-1",
            "status": "completed",
            "_meta": started.clone()
        }));
        client.emit_update(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "sub-2",
            "_meta": started.clone()
        }));
        client.emit_update(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "plain",
            "status": "completed"
        }));
        client.emit_update(json!({
            "sessionUpdate": "usage_update",
            "toolCallId": "sub-3",
            "used": 1,
            "size": 2,
            "_meta": started.clone()
        }));
        let future: BoxFuture<Result<PromptOutcome, PromptError>> =
            Box::pin(async move { Ok(end_turn()) });
        future
    });
    client.set_prompt_impl(Some(hook));
    pool.send("/repo", "work", SendOptions::default()).await;
    let hook: PromptHook = Arc::new(|_, _| {
        let future: BoxFuture<Result<PromptOutcome, PromptError>> =
            Box::pin(async move { Ok(end_turn()) });
        future
    });
    client.set_prompt_impl(Some(hook));
    pool.send("/repo", "again", SendOptions::default()).await;

    let (subagents, events) = {
        let runs = lock(&runs);
        (
            runs.iter().map(|run| run.subagents).collect::<Vec<_>>(),
            (run_event(&runs[1]), run_event(&runs[2])),
        )
    };
    assert_eq!(subagents, vec![0, 2, 0]);
    let work_detail = events.0.get("detail").and_then(Value::as_object).expect("work detail");
    assert_eq!(work_detail.get("subagents"), Some(&json!(2)));
    assert_eq!(work_detail.get("tokens_complete"), Some(&json!(false)));
    let again_detail = events.1.get("detail").and_then(Value::as_object).expect("again detail");
    assert_eq!(again_detail.get("subagents"), Some(&json!(0)));
    assert_eq!(again_detail.get("tokens_complete"), Some(&json!(true)));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_error_matching_a_usage_limit_pattern_marks_the_turn_and_its_run() {
    let (h, runs) = limited_harness();
    let pool = Pool::new(h.deps);
    pool.send("/repo", "warm up", SendOptions::default()).await;

    let client = lock(&h.clients).first().cloned().expect("one client");
    let hook: PromptHook = Arc::new(|_, _| {
        let future: BoxFuture<Result<PromptOutcome, PromptError>> =
            Box::pin(async move { Err(PromptError::new("You have hit your usage limit")) });
        future
    });
    client.set_prompt_impl(Some(hook));
    let result = pool.send("/repo", "work", SendOptions::default()).await;

    assert_eq!(result.status, TurnStatus::Error);
    assert_eq!(result.usage_limited, Some(true));
    assert!(lock(&runs)[1].usage_limited);
}

#[tokio::test(flavor = "multi_thread")]
async fn reply_text_that_mentions_a_usage_limit_is_not_a_usage_limit() {
    let (h, runs) = limited_harness();
    let pool = Pool::new(h.deps);
    pool.send("/repo", "warm up", SendOptions::default()).await;

    let client = lock(&h.clients).first().cloned().expect("one client");
    let weak_client = Arc::downgrade(&client);
    let hook: PromptHook = Arc::new(move |_, _| {
        let client = weak_client.upgrade().expect("client lives");
        client.emit_chunk("the usage limit middleware looks fine");
        let future: BoxFuture<Result<PromptOutcome, PromptError>> =
            Box::pin(async move { Ok(end_turn()) });
        future
    });
    client.set_prompt_impl(Some(hook));
    let result = pool.send("/repo", "review", SendOptions::default()).await;

    assert_eq!(result.usage_limited, None);
    assert!(!lock(&runs)[1].usage_limited);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_transport_rate_limited_signal_marks_the_turn_with_no_pattern() {
    let h = harness();
    let pool = Pool::new(h.deps);
    pool.send("/repo", "warm up", SendOptions::default()).await;

    let client = lock(&h.clients).first().cloned().expect("one client");
    let outcome = PromptOutcome { rate_limited: true, ..end_turn() };
    let hook: PromptHook = Arc::new(move |_, _| {
        let outcome = outcome.clone();
        let future: BoxFuture<Result<PromptOutcome, PromptError>> =
            Box::pin(async move { Ok(outcome) });
        future
    });
    client.set_prompt_impl(Some(hook));
    let result = pool.send("/repo", "work", SendOptions::default()).await;

    assert_eq!(result.usage_limited, Some(true));
}

#[tokio::test(flavor = "multi_thread")]
async fn harness_error_text_matching_a_pattern_marks_a_done_turn() {
    let (h, _runs) = limited_harness();
    let pool = Pool::new(h.deps);
    pool.send("/repo", "warm up", SendOptions::default()).await;

    let client = lock(&h.clients).first().cloned().expect("one client");
    let outcome = PromptOutcome {
        stop_reason: "error".to_owned(),
        error_text: Some("Claude AI usage limit reached".to_owned()),
        ..PromptOutcome::default()
    };
    let hook: PromptHook = Arc::new(move |_, _| {
        let outcome = outcome.clone();
        let future: BoxFuture<Result<PromptOutcome, PromptError>> =
            Box::pin(async move { Ok(outcome) });
        future
    });
    client.set_prompt_impl(Some(hook));
    let result = pool.send("/repo", "work", SendOptions::default()).await;

    assert_eq!(result.status, TurnStatus::Done);
    assert_eq!(result.stop_reason.as_deref(), Some("error"));
    assert_eq!(result.usage_limited, Some(true));
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_frees_the_lane_even_when_the_cancel_call_never_returns() {
    let h = harness();
    let pool = Pool::new(h.deps);
    pool.send("/repo", "first", SendOptions::default()).await;
    let _turn = held_turn(&h.clients);
    lock(&h.clients)[0].set_cancel_hangs(true);
    let sending_pool = pool.clone();
    let pending = tokio::spawn(async move {
        sending_pool.send("/repo", "second", SendOptions::default()).await
    });
    sleep(Duration::from_millis(10)).await;

    let outcome = tokio::time::timeout(
        Duration::from_millis(1_000),
        pool.cancel("/repo", None, None),
    )
    .await
    .expect("cancel does not hang");

    assert_eq!(outcome.status, TurnStatus::Done);
    assert_eq!(outcome.stop_reason.as_deref(), Some("cancelled"));
    assert_eq!(
        pending.await.expect("send task finished").stop_reason.as_deref(),
        Some("cancelled")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn updates_that_land_after_a_cancel_drain_gave_up_never_reach_the_next_turn() {
    let h = harness();
    let pool = Pool::new(h.deps);
    pool.send("/repo", "first", SendOptions::default()).await;

    let stale = held_turn(&h.clients);
    let sending_pool = pool.clone();
    let held = tokio::spawn(async move {
        sending_pool.send("/repo", "second", SendOptions::default()).await
    });
    sleep(Duration::from_millis(10)).await;
    assert_eq!(pool.cancel("/repo", None, None).await.stop_reason.as_deref(), Some("cancelled"));
    held.await.expect("held send finished");

    let next = held_turn(&h.clients);
    let sending_pool = pool.clone();
    let third = tokio::spawn(async move {
        sending_pool
            .send(
                "/repo",
                "third",
                SendOptions { timeout_ms: Some(5_000), ..SendOptions::default() },
            )
            .await
    });
    sleep(Duration::from_millis(10)).await;
    let client = lock(&h.clients).first().cloned().expect("one client");
    client.emit_chunk("OLD");
    client.emit_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "old-1",
        "kind": "execute",
        "status": "completed"
    }));
    stale
        .send(PromptOutcome { stop_reason: "cancelled".to_owned(), ..PromptOutcome::default() })
        .expect("stale turn resolves");
    sleep(Duration::from_millis(10)).await;
    client.emit_chunk("NEW");
    next.send(end_turn()).expect("next turn resolves");

    let result = third.await.expect("third send finished");
    assert_eq!(result.summary.as_deref(), Some("NEW"));
    assert_eq!(
        result.health.expect("health").did,
        Some(TurnWork { reads: 0, edits: 0, commands: 0 })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_that_opens_inside_a_cancel_drain_is_marked_drained_and_never_measured() {
    let mut h = harness();
    let runs = recorded_runs(&mut h.deps);
    let pool = Pool::new(h.deps);
    pool.send("/repo", "first", SendOptions::default()).await;

    let _stale = held_turn(&h.clients);
    let sending_pool = pool.clone();
    let held = tokio::spawn(async move {
        sending_pool.send("/repo", "second", SendOptions::default()).await
    });
    sleep(Duration::from_millis(10)).await;
    assert_eq!(pool.cancel("/repo", None, None).await.stop_reason.as_deref(), Some("cancelled"));
    held.await.expect("held send finished");

    let client = lock(&h.clients).first().cloned().expect("one client");
    let weak_client = Arc::downgrade(&client);
    let usage = object_map(json!({ "inputTokens": 40, "outputTokens": 4 }));
    let hook: PromptHook = Arc::new(move |_, _| {
        let client = weak_client.upgrade().expect("client lives");
        client.emit_chunk("dropped inside the drain");
        client.emit_update(json!({
            "sessionUpdate": "usage_update",
            "used": 10,
            "size": 100,
            "_meta": { "cognition.ai/inputTokens": 40, "cognition.ai/outputTokens": 4 }
        }));
        let usage = usage.clone();
        let future: BoxFuture<Result<PromptOutcome, PromptError>> = Box::pin(async move {
            Ok(PromptOutcome { usage: Some(usage), ..end_turn() })
        });
        future
    });
    client.set_prompt_impl(Some(hook));
    let drained = pool.send("/repo", "third", SendOptions::default()).await;

    assert_eq!(drained.status, TurnStatus::Done);
    assert_eq!(drained.drained, Some(true));
    assert_eq!(drained.summary.as_deref(), Some(""));

    let weak_client = Arc::downgrade(&client);
    let hook: PromptHook = Arc::new(move |_, _| {
        let client = weak_client.upgrade().expect("client lives");
        client.emit_chunk("clean turn");
        client.emit_update(json!({
            "sessionUpdate": "usage_update",
            "used": 20,
            "size": 100,
            "_meta": { "cognition.ai/inputTokens": 8, "cognition.ai/outputTokens": 2 }
        }));
        let future: BoxFuture<Result<PromptOutcome, PromptError>> =
            Box::pin(async move { Ok(end_turn()) });
        future
    });
    client.set_prompt_impl(Some(hook));
    let clean = pool.send("/repo", "fourth", SendOptions::default()).await;
    assert_eq!(clean.drained, None);
    assert_eq!(clean.summary.as_deref(), Some("clean turn"));

    let events = {
        let runs = lock(&runs);
        assert_eq!(runs.len(), 4);
        runs.iter().map(run_event).collect::<Vec<_>>()
    };
    for event in events.iter().take(2) {
        let detail = event.get("detail").and_then(Value::as_object).expect("detail");
        assert_eq!(detail.get("drained"), Some(&json!(false)));
    }
    assert_eq!(events[2].get("tokens"), Some(&Value::Null));
    let drained_detail = events[2]
        .get("detail")
        .and_then(Value::as_object)
        .expect("drained detail");
    assert_eq!(drained_detail.get("drained"), Some(&json!(true)));
    assert_eq!(drained_detail.get("input_tokens"), Some(&Value::Null));
    assert_eq!(drained_detail.get("output_tokens"), Some(&Value::Null));
    assert_eq!(drained_detail.get("usage_basis"), Some(&json!("drained")));
    assert_eq!(events[3].get("tokens"), Some(&json!(10)));
    let clean_detail = events[3].get("detail").and_then(Value::as_object).expect("clean detail");
    assert_eq!(clean_detail.get("drained"), Some(&json!(false)));
    assert_eq!(clean_detail.get("input_tokens"), Some(&json!(8)));
    assert_eq!(clean_detail.get("output_tokens"), Some(&json!(2)));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lane_keeps_its_first_briefs_route_on_every_agent_run_a_lane_with_none_logs_null() {
    let mut h = harness();
    let directory = tempfile::tempdir().expect("temporary events directory");
    let events_path = directory.path().join("events.jsonl");
    h.deps.record_run = Some(create_run_recorder(Some(events_path.clone()), None));
    let pool = Pool::new(h.deps);

    pool.send("/repo", "Do X.\nRoute: bounded", lane_options("a")).await;
    pool.send("/repo", "Now Y.\nRoute: audit", lane_options("a")).await;
    pool.send("/repo", "no route line", lane_options("b")).await;

    let events = read_events(&events_path).expect("events read back");
    assert_eq!(events.len(), 3);
    let routes = events
        .iter()
        .map(|event| {
            event
                .get("detail")
                .and_then(Value::as_object)
                .and_then(|detail| detail.get("route"))
                .and_then(Value::as_str)
        })
        .collect::<Vec<_>>();
    assert_eq!(routes, vec![Some("bounded"), Some("bounded"), None]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lane_restored_from_the_lanes_file_keeps_the_route_it_was_opened_with() {
    let (directory, lanes_path) = temp_lanes_path();
    let mut first = harness();
    first.deps.lanes_path = Some(lanes_path.clone());
    let first_pool = Pool::new(first.deps);
    first_pool.send("/repo", "Route: lookup", lane_options("a")).await;

    let mut second = harness();
    second.deps.lanes_path = Some(lanes_path);
    let events_path = directory.path().join("events.jsonl");
    second.deps.record_run = Some(create_run_recorder(Some(events_path.clone()), None));
    let second_pool = Pool::new(second.deps);
    second_pool.send("/repo", "continue", lane_options("a")).await;

    let events = read_events(&events_path).expect("events read back");
    assert_eq!(events.len(), 1);
    let route = events[0]
        .get("detail")
        .and_then(Value::as_object)
        .and_then(|detail| detail.get("route"))
        .and_then(Value::as_str);
    assert_eq!(route, Some("lookup"));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_agent_run_event_carries_detail_brief_sha_for_explicit_and_plain_sends_ref_null() {
    let mut h = harness();
    let directory = tempfile::tempdir().expect("temporary events directory");
    let events_path = directory.path().join("events.jsonl");
    h.deps.record_run = Some(create_run_recorder(Some(events_path.clone()), None));
    let pool = Pool::new(h.deps);

    pool.send("/repo", "plain brief", SendOptions::default()).await;
    pool.send(
        "/repo",
        "explicit brief",
        SendOptions {
            lane: Some("other-lane".to_owned()),
            adapter: Some("other".to_owned()),
            ..SendOptions::default()
        },
    )
    .await;

    let events = read_events(&events_path).expect("events read back");
    assert_eq!(events.len(), 2);
    for (event, prompt) in events.iter().zip(["plain brief", "explicit brief"]) {
        assert_eq!(event.get("kind").and_then(Value::as_str), Some("agent_run"));
        assert_eq!(event.get("ref"), Some(&Value::Null));
        let sha = event
            .get("detail")
            .and_then(Value::as_object)
            .and_then(|detail| detail.get("brief_sha"))
            .and_then(Value::as_str);
        let expected_sha = brief_sha(prompt);
        assert_eq!(sha, Some(expected_sha.as_str()));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_recorded_run_starts_before_its_prompt_reaches_the_agent() {
    let mut h = harness();
    let runs = recorded_runs(&mut h.deps);
    let clients = Arc::clone(&h.clients);
    let pool = Pool::new(h.deps);
    pool.send("/repo", "warm", SendOptions::default()).await;
    let prompted_at = Arc::new(Mutex::new(None));
    let seen = Arc::clone(&prompted_at);
    let hook: PromptHook = Arc::new(move |_, _| {
        *lock(&seen) = Some(SystemTime::now());
        let future: BoxFuture<Result<PromptOutcome, PromptError>> =
            Box::pin(async { Ok(end_turn()) });
        future
    });
    lock(&clients)[0].set_prompt_impl(Some(hook));

    let sent_at = SystemTime::now();
    pool.send("/repo", "work", SendOptions::default()).await;

    let started_at = lock(&runs)[1].started_at;
    let prompted_at = lock(&prompted_at).expect("the prompt reached the agent");
    assert!(
        sent_at <= started_at && started_at <= prompted_at,
        "{sent_at:?} <= {started_at:?} <= {prompted_at:?}"
    );
}
