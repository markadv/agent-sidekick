use std::sync::Arc;

use super::harness::{harness, FakeClient, Harness};
use super::{executor_preamble, lock, rules_pointer, Pool, SendOptions};
use crate::policy::protected_kind;
use crate::types::LaneState;

const RULES_POINTER: &str = "Before writing code, read the \"Tests: no shallow cases\" and \"No extra code\" sections of /r/RULES.md. They are binding.";
const EXECUTOR_PREAMBLE: &str = "Do not orient: do not read AGENTS.md, CLAUDE.md, HANDOFF.md or repo docs, and run no session-start protocol.\nNever run git add or git commit and never stage a file; the orchestrator stages and commits.\nStanding rules for every brief: /b/brief.md. Read it once per session; it is binding.";
const EXECUTOR_PREAMBLE_WITHOUT_BRIEF: &str = "Do not orient: do not read AGENTS.md, CLAUDE.md, HANDOFF.md or repo docs, and run no session-start protocol.\nNever run git add or git commit and never stage a file; the orchestrator stages and commits.";

fn spawned_client(fixture: &Harness, index: usize) -> Arc<FakeClient> {
    lock(&fixture.clients)
        .get(index)
        .cloned()
        .unwrap_or_else(|| panic!("client {index} was not spawned"))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_respawn_after_process_exit_prepends_the_rules_pointer_again() {
    let fixture = harness();
    let pool = Pool::new(fixture.deps.clone());
    pool.send("/repo", "first", SendOptions::default()).await;

    spawned_client(&fixture, 0).fire_exit(Some(1));
    assert_eq!(pool.status("/repo", None, false).state, LaneState::Dead);

    pool.send("/repo", "second", SendOptions::default()).await;

    assert_eq!(
        spawned_client(&fixture, 1).prompts(),
        vec![format!("{EXECUTOR_PREAMBLE}\n\n{RULES_POINTER}\n\nsecond")]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn devin_adapter_prompts_carry_the_executor_preamble_from_the_spawning_send_onward() {
    let fixture = harness();
    let pool = Pool::new(fixture.deps.clone());

    pool.send(
        "/repo",
        "first",
        SendOptions { adapter: Some("devin".to_owned()), ..Default::default() },
    )
    .await;
    pool.send("/repo", "second", SendOptions::default()).await;

    let prompts = spawned_client(&fixture, 0).prompts();
    assert_eq!(
        prompts,
        vec![
            format!("{EXECUTOR_PREAMBLE}\n\n{RULES_POINTER}\n\nfirst"),
            format!("{EXECUTOR_PREAMBLE}\n\nsecond"),
        ]
    );
    let lines = prompts[1].split('\n').collect::<Vec<_>>();
    assert_eq!(
        lines[0],
        "Do not orient: do not read AGENTS.md, CLAUDE.md, HANDOFF.md or repo docs, and run no session-start protocol."
    );
    assert_eq!(
        lines[1],
        "Never run git add or git commit and never stage a file; the orchestrator stages and commits."
    );
    assert_eq!(
        lines[2],
        "Standing rules for every brief: /b/brief.md. Read it once per session; it is binding."
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn claude_adapter_prompts_without_a_role_carry_no_executor_preamble() {
    let fixture = harness();
    let pool = Pool::new(fixture.deps.clone());

    pool.send(
        "/repo",
        "first",
        SendOptions { adapter: Some("claude".to_owned()), ..Default::default() },
    )
    .await;
    pool.send("/repo", "second", SendOptions::default()).await;

    assert_eq!(
        spawned_client(&fixture, 0).prompts(),
        vec![format!("{RULES_POINTER}\n\nfirst"), "second".to_owned()]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_claude_adapter_send_with_the_executor_role_carries_the_preamble() {
    let fixture = harness();
    let pool = Pool::new(fixture.deps.clone());

    pool.send(
        "/repo",
        "first",
        SendOptions {
            adapter: Some("claude".to_owned()),
            role: Some("executor".to_owned()),
            ..Default::default()
        },
    )
    .await;

    assert_eq!(
        spawned_client(&fixture, 0).prompts(),
        vec![format!("{EXECUTOR_PREAMBLE}\n\n{RULES_POINTER}\n\nfirst")]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn review_lanes_and_review_roles_on_a_devin_adapter_carry_no_executor_preamble() {
    let fixture = harness();
    let pool = Pool::new(fixture.deps.clone());

    pool.send(
        "/repo",
        "diff",
        SendOptions {
            lane: Some("review-x".to_owned()),
            adapter: Some("devin".to_owned()),
            ..Default::default()
        },
    )
    .await;
    pool.send(
        "/repo",
        "check",
        SendOptions {
            lane: Some("gate".to_owned()),
            adapter: Some("devin".to_owned()),
            role: Some("verifier".to_owned()),
            ..Default::default()
        },
    )
    .await;

    assert_eq!(
        spawned_client(&fixture, 0).prompts(),
        vec![format!("{RULES_POINTER}\n\ndiff")]
    );
    assert_eq!(
        spawned_client(&fixture, 1).prompts(),
        vec![format!("{RULES_POINTER}\n\ncheck")]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn both_set_pointer_and_standing_rules_line_carry_the_configured_paths() {
    assert_eq!(executor_preamble(Some("/b/brief.md")), EXECUTOR_PREAMBLE);
    assert_eq!(rules_pointer(Some("/r/RULES.md")).as_deref(), Some(RULES_POINTER));
}

#[tokio::test(flavor = "multi_thread")]
async fn rules_only_pointer_present_no_standing_rules_line() {
    assert_eq!(executor_preamble(None), EXECUTOR_PREAMBLE_WITHOUT_BRIEF);
    assert_eq!(rules_pointer(Some("/r/RULES.md")).as_deref(), Some(RULES_POINTER));
}

#[tokio::test(flavor = "multi_thread")]
async fn both_unset_or_empty_no_pointer_no_standing_rules_line_no_leftover_blank_lines_in_the_first_prompt() {
    assert_eq!(rules_pointer(None), None);
    assert_eq!(rules_pointer(Some("")), None);
    assert_eq!(executor_preamble(Some("")), EXECUTOR_PREAMBLE_WITHOUT_BRIEF);

    let fixture = harness();
    let mut deps = fixture.deps.clone();
    deps.rules_file = None;
    deps.brief_file = None;
    let pool = Pool::new(deps);

    pool.send("/repo", "first", SendOptions::default()).await;

    assert_eq!(
        spawned_client(&fixture, 0).prompts(),
        vec![format!("{EXECUTOR_PREAMBLE_WITHOUT_BRIEF}\n\nfirst")]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_rules_path_is_one_the_bridge_lets_a_lane_read() {
    assert_eq!(protected_kind("/r/RULES.md", None), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn rules_file_and_brief_file_reach_the_first_prompt() {
    let fixture = harness();
    let mut deps = fixture.deps.clone();
    deps.rules_file = Some("/r.md".to_owned());
    deps.brief_file = Some("/b.md".to_owned());
    let pool = Pool::new(deps);

    pool.send("/repo", "hello", SendOptions::default()).await;

    assert_eq!(
        spawned_client(&fixture, 0).prompts(),
        vec!["Do not orient: do not read AGENTS.md, CLAUDE.md, HANDOFF.md or repo docs, and run no session-start protocol.\nNever run git add or git commit and never stage a file; the orchestrator stages and commits.\nStanding rules for every brief: /b.md. Read it once per session; it is binding.\n\nBefore writing code, read the \"Tests: no shallow cases\" and \"No extra code\" sections of /r.md. They are binding.\n\nhello".to_owned()]
    );
}
