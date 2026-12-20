use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Map};

use super::harness::{harness, held_turn, FakeClient, Harness, PromptHook};
use super::{lock, Pool, SendOptions};
use crate::agent_client::{BoxFuture, PromptError, PromptOutcome};
use crate::types::{LaneHealthAdvise, LaneState, TurnStatus, TurnWork};

fn first_client(clients: &Arc<Mutex<Vec<Arc<FakeClient>>>>) -> Arc<FakeClient> {
    lock(clients)
        .first()
        .cloned()
        .expect("first send spawns a client")
}

fn end_turn() -> PromptOutcome {
    PromptOutcome {
        stop_reason: "end_turn".to_owned(),
        ..PromptOutcome::default()
    }
}

fn prompt_hook(
    client: &Arc<FakeClient>,
    action: impl Fn(&Arc<FakeClient>) -> PromptOutcome + Send + Sync + 'static,
) -> PromptHook {
    let client = Arc::clone(client);
    Arc::new(move |_, _| {
        let outcome = action(&client);
        let future: BoxFuture<Result<PromptOutcome, PromptError>> =
            Box::pin(async move { Ok(outcome) });
        future
    })
}

fn completed_tool_work(client: &FakeClient, reads: u32, edits: u32) -> PromptOutcome {
    for index in 0..reads {
        let tool_call_id = format!("read-{index}");
        client.emit_update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": tool_call_id,
            "kind": "read",
        }));
        client.emit_update(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": tool_call_id,
            "status": "completed",
        }));
    }
    for index in 0..edits {
        let tool_call_id = format!("edit-{index}");
        client.emit_update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": tool_call_id,
            "kind": "edit",
        }));
        client.emit_update(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": tool_call_id,
            "status": "completed",
        }));
    }
    client.emit_chunk("done");
    end_turn()
}

fn build_options(adapter: &str) -> SendOptions {
    SendOptions {
        lane: Some("build".to_owned()),
        adapter: Some(adapter.to_owned()),
        ..SendOptions::default()
    }
}

async fn assert_build_turn_outside_the_warning_rule_does_not_warn(
    reads: u32,
    edits: u32,
    adapter: &str,
) {
    let Harness { deps, clients, .. } = harness();
    let pool = Pool::new(deps);
    let options = build_options(adapter);
    pool.send("/repo", "first", options.clone()).await;
    let client = first_client(&clients);
    client.set_prompt_impl(Some(prompt_hook(&client, move |client| {
        completed_tool_work(client.as_ref(), reads, edits)
    })));

    let result = pool.send("/repo", "second", options).await;

    assert_eq!(result.status, TurnStatus::Done);
    assert_eq!(result.warning, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_productive_turn_advises_continue_and_keeps_the_streak_at_zero() {
    let Harness { deps, .. } = harness();
    let pool = Pool::new(deps);

    let result = pool.send("/repo", "hello", SendOptions::default()).await;

    let health = result.health.as_ref().expect("health is present");
    assert_eq!(health.turns, 1);
    assert_eq!(health.unproductive, 0);
    assert_eq!(health.advise, LaneHealthAdvise::Continue);
    assert_eq!(health.last_stop_reason.as_deref(), Some("end_turn"));
}

#[tokio::test(flavor = "multi_thread")]
async fn two_empty_turns_in_a_row_advise_escalate() {
    let Harness { deps, clients, .. } = harness();
    let pool = Pool::new(deps);
    pool.send("/repo", "first", SendOptions::default()).await;
    let client = first_client(&clients);
    client.set_prompt_impl(Some(prompt_hook(&client, |_| end_turn())));

    let one = pool.send("/repo", "second", SendOptions::default()).await;
    let health = one.health.as_ref().expect("health is present");
    assert_eq!(health.unproductive, 1);
    assert_eq!(health.advise, LaneHealthAdvise::Continue);

    let two = pool.send("/repo", "third", SendOptions::default()).await;
    let health = two.health.as_ref().expect("health is present");
    assert_eq!(health.unproductive, 2);
    assert_eq!(health.advise, LaneHealthAdvise::Escalate);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_short_but_real_answer_is_productive_text_may_be_as_short_as_a_number() {
    let Harness { deps, clients, .. } = harness();
    let pool = Pool::new(deps);
    pool.send("/repo", "first", SendOptions::default()).await;
    let client = first_client(&clients);
    client.set_prompt_impl(Some(prompt_hook(&client, |client| {
        client.emit_chunk("42");
        end_turn()
    })));

    let result = pool.send("/repo", "second", SendOptions::default()).await;

    let health = result.health.as_ref().expect("health is present");
    assert_eq!(health.unproductive, 0);
    assert_eq!(health.advise, LaneHealthAdvise::Continue);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_whose_every_tool_call_failed_is_unproductive_despite_confident_prose() {
    let Harness { deps, clients, .. } = harness();
    let pool = Pool::new(deps);
    pool.send("/repo", "first", SendOptions::default()).await;
    let client = first_client(&clients);
    client.set_prompt_impl(Some(prompt_hook(&client, |client| {
        client.emit_update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "t1",
        }));
        client.emit_update(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "t1",
            "status": "failed",
        }));
        client.emit_chunk("All done, everything works.");
        end_turn()
    })));

    let result = pool.send("/repo", "second", SendOptions::default()).await;

    assert_eq!(
        result.health.as_ref().expect("health is present").unproductive,
        1
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn refusal_and_max_turn_requests_escalate_on_a_single_turn() {
    for stop_reason in ["refusal", "max_turn_requests"] {
        let Harness { deps, clients, .. } = harness();
        let pool = Pool::new(deps);
        pool.send("/repo", "first", SendOptions::default()).await;
        let client = first_client(&clients);
        let reason = stop_reason.to_owned();
        client.set_prompt_impl(Some(prompt_hook(&client, move |_| PromptOutcome {
            stop_reason: reason.clone(),
            ..PromptOutcome::default()
        })));

        let result = pool.send("/repo", "second", SendOptions::default()).await;

        let health = result.health.as_ref().expect("health is present");
        assert_eq!(health.unproductive, 1);
        assert_eq!(health.advise, LaneHealthAdvise::Escalate);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_is_the_leads_own_doing_and_never_counts_as_a_turn() {
    let Harness { deps, clients, .. } = harness();
    let pool = Pool::new(deps);
    pool.send("/repo", "first", SendOptions::default()).await;

    let turn = held_turn(&clients);
    let _ = pool
        .send(
            "/repo",
            "second",
            SendOptions {
                timeout_ms: Some(50),
                ..SendOptions::default()
            },
        )
        .await;
    let cancelled = pool.cancel("/repo", None, None).await;

    let health = cancelled.health.as_ref().expect("health is present");
    assert_eq!(health.turns, 1);
    assert_eq!(health.unproductive, 0);
    assert_eq!(health.advise, LaneHealthAdvise::Continue);
    turn.send(end_turn()).expect("held turn is still pending");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_process_exit_mid_turn_does_not_blame_the_model() {
    let Harness { deps, clients, .. } = harness();
    let pool = Pool::new(deps);
    pool.send("/repo", "first", SendOptions::default()).await;

    let client = first_client(&clients);
    let _turn_sender = held_turn(&clients);
    let sending_pool = pool.clone();
    let pending = tokio::spawn(async move {
        sending_pool
            .send("/repo", "second", SendOptions::default())
            .await
    });
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert_eq!(pool.status("/repo", None, false).state, LaneState::Running);
    client.fire_exit(Some(1));

    let result = pending.await.expect("send task completes");

    assert_eq!(result.status, TurnStatus::Error);
    let health = result.health.as_ref().expect("health is present");
    assert_eq!(health.turns, 1);
    assert_eq!(health.unproductive, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn context_at_or_above_75_percent_advises_escalate_on_its_own() {
    let Harness { deps, clients, .. } = harness();
    let pool = Pool::new(deps);
    pool.send("/repo", "first", SendOptions::default()).await;
    let client = first_client(&clients);
    client.set_prompt_impl(Some(prompt_hook(&client, |client| {
        client.emit_update(json!({
            "sessionUpdate": "usage_update",
            "used": 200_000,
            "size": 262_000,
        }));
        client.emit_chunk("still working");
        end_turn()
    })));

    let result = pool.send("/repo", "second", SendOptions::default()).await;

    let health = result.health.as_ref().expect("health is present");
    assert_eq!(health.context_used.as_deref(), Some("76%"));
    assert_eq!(health.unproductive, 0);
    assert_eq!(health.advise, LaneHealthAdvise::Escalate);
}

#[tokio::test(flavor = "multi_thread")]
async fn usage_from_the_prompt_reply_is_reconciled_when_no_usage_update_arrives() {
    let Harness { deps, clients, .. } = harness();
    let pool = Pool::new(deps);
    pool.send("/repo", "first", SendOptions::default()).await;
    let client = first_client(&clients);
    client.set_prompt_impl(Some(prompt_hook(&client, |client| {
        client.emit_chunk("done");
        let mut usage = Map::new();
        usage.insert("used".to_owned(), json!(26_200));
        usage.insert("size".to_owned(), json!(262_000));
        PromptOutcome {
            stop_reason: "end_turn".to_owned(),
            usage: Some(usage),
            ..PromptOutcome::default()
        }
    })));

    pool.send("/repo", "second", SendOptions::default()).await;

    let health = pool
        .status("/repo", None, false)
        .health
        .expect("health is present");
    assert_eq!(health.context_used.as_deref(), Some("10%"));
}

#[tokio::test(flavor = "multi_thread")]
async fn did_counts_completed_work_by_kind_so_a_read_only_turn_is_visible_as_such() {
    let Harness { deps, clients, .. } = harness();
    let pool = Pool::new(deps);
    pool.send("/repo", "first", SendOptions::default()).await;
    let client = first_client(&clients);
    client.set_prompt_impl(Some(prompt_hook(&client, |client| {
        client.emit_update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "r1",
            "kind": "read",
        }));
        client.emit_update(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "r1",
            "status": "completed",
        }));
        client.emit_update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "r2",
            "kind": "read",
        }));
        client.emit_update(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "r2",
            "status": "completed",
        }));
        client.emit_chunk("paths), and I'll execute the rest.");
        end_turn()
    })));

    let result = pool.send("/repo", "second", SendOptions::default()).await;

    assert_eq!(
        result.health.as_ref().expect("health is present").did,
        Some(TurnWork {
            reads: 2,
            edits: 0,
            commands: 0,
        })
    );
    assert_eq!(result.stop_reason.as_deref(), Some("end_turn"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_devin_build_turn_that_reads_30_files_and_edits_warns() {
    let Harness { deps, clients, .. } = harness();
    let pool = Pool::new(deps);
    let options = build_options("devin");
    pool.send("/repo", "first", options.clone()).await;
    let client = first_client(&clients);
    client.set_prompt_impl(Some(prompt_hook(&client, |client| {
        completed_tool_work(client.as_ref(), 30, 1)
    })));

    let result = pool.send("/repo", "second", options).await;

    assert_eq!(result.status, TurnStatus::Done);
    assert!(result
        .warning
        .as_deref()
        .expect("warning is present")
        .contains("read 30 files"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_build_turn_outside_the_warning_rule_does_not_warn_devin_29_reads_1_edit() {
    assert_build_turn_outside_the_warning_rule_does_not_warn(29, 1, "devin").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_build_turn_outside_the_warning_rule_does_not_warn_devin_40_reads_no_edits() {
    assert_build_turn_outside_the_warning_rule_does_not_warn(40, 0, "devin").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_build_turn_outside_the_warning_rule_does_not_warn_other_30_reads_1_edit() {
    assert_build_turn_outside_the_warning_rule_does_not_warn(30, 1, "other").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_edit_and_a_command_are_counted_and_a_failed_edit_is_not() {
    let Harness { deps, clients, .. } = harness();
    let pool = Pool::new(deps);
    pool.send("/repo", "first", SendOptions::default()).await;
    let client = first_client(&clients);
    client.set_prompt_impl(Some(prompt_hook(&client, |client| {
        client.emit_update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "e1",
            "kind": "edit",
        }));
        client.emit_update(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "e1",
            "status": "completed",
        }));
        client.emit_update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "e2",
            "kind": "edit",
        }));
        client.emit_update(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "e2",
            "status": "failed",
        }));
        client.emit_update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "x1",
            "kind": "execute",
        }));
        client.emit_update(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "x1",
            "status": "completed",
        }));
        client.emit_chunk("done");
        end_turn()
    })));

    let result = pool.send("/repo", "second", SendOptions::default()).await;

    assert_eq!(
        result.health.as_ref().expect("health is present").did,
        Some(TurnWork {
            reads: 0,
            edits: 1,
            commands: 1,
        })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn kind_is_remembered_from_tool_call_when_the_update_frame_omits_it() {
    let Harness { deps, clients, .. } = harness();
    let pool = Pool::new(deps);
    pool.send("/repo", "first", SendOptions::default()).await;
    let client = first_client(&clients);
    client.set_prompt_impl(Some(prompt_hook(&client, |client| {
        client.emit_update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "x9",
            "kind": "execute",
        }));
        client.emit_update(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "x9",
            "status": "completed",
        }));
        client.emit_chunk("ran it");
        end_turn()
    })));

    let result = pool.send("/repo", "second", SendOptions::default()).await;

    assert_eq!(
        result
            .health
            .as_ref()
            .expect("health is present")
            .did
            .expect("work counts are present")
            .commands,
        1
    );
}
