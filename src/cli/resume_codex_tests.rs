use std::fs;
use std::path::Path;
use std::time::Duration;

use fancy_regex::Regex;
use serde_json::Value;

use crate::agent_client::AgentClient;
use crate::cli::resume_test_support::{fake_adapter, open_lane, EnvGuard, Lane};
use crate::config::adapters::Dialect;

const THREAD: &str = "11111111-2222-3333-4444-555555555555";
async fn open_codex_lane() -> Lane {
    open_lane(fake_adapter(Dialect::Codex, &[])).await
}

async fn new_session(lane: &Lane) -> String {
    let cwd = lane.cwd();
    lane.client.new_session(&cwd).await.expect("new session")
}

fn codex_argv_log(cwd: &str) -> Vec<Vec<String>> {
    let text = fs::read_to_string(Path::new(cwd).join(".fake-codex-argv.jsonl")).expect("codex argv log");
    text.lines()
        .map(|line| serde_json::from_str::<Vec<String>>(line).expect("codex argv row"))
        .collect()
}

fn configs_of(argv: &[String]) -> Vec<&str> {
    argv.iter()
        .enumerate()
        .filter_map(|(index, arg)| (index > 0 && argv[index - 1] == "-c").then_some(arg.as_str()))
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_first_turn_stores_the_thread_id_and_the_second_resumes_it() {
    let _env = EnvGuard::new();
    let lane = open_codex_lane().await;
    let cwd = lane.cwd();
    let sid = new_session(&lane).await;

    let first = lane.client.prompt(&sid, "hello").await.expect("first turn");
    assert_eq!(first.session_id.as_deref(), Some(THREAD));
    assert_eq!(lane.text(), format!("mode:new sid:{THREAD}"));
    lane.updates.lock().unwrap().clear();

    lane.client.prompt(&sid, "hello").await.expect("second turn");
    assert_eq!(lane.text(), format!("mode:resumed sid:{THREAD}"));

    let rows = codex_argv_log(&cwd);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0][0], "exec");
    assert_eq!(rows[0][1], "--json");
    assert_eq!(rows[0][2], "-C");
    assert_eq!(rows[0][3], cwd);
    assert_eq!(rows[0][4], "-s");
    assert_eq!(rows[0][5], "workspace-write");
    assert_eq!(rows[0][6], "--dangerously-bypass-hook-trust");
    assert_eq!(rows[1][0], "exec");
    assert_eq!(rows[1][1], "resume");
    assert_eq!(rows[1][2], THREAD);
    assert_eq!(rows[1][3], "--json");
    assert_eq!(rows[1].last().map(String::as_str), Some("-"));
    lane.client.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_resumed_turn_carries_the_sandbox_mode_and_the_hook_config() {
    let _env = EnvGuard::new();
    let lane = open_codex_lane().await;
    let cwd = lane.cwd();
    let sid = new_session(&lane).await;

    lane.client.prompt(&sid, "hello").await.expect("first turn");
    lane.client.prompt(&sid, "hello").await.expect("second turn");

    let rows = codex_argv_log(&cwd);
    assert_eq!(rows.len(), 2);
    let configs = configs_of(&rows[1]);
    assert!(configs.contains(&"sandbox_mode=\"workspace-write\""));
    let hook_prefix = "hooks.PreToolUse=[{matcher=\"*\",hooks=[{type=\"command\",command=\"";
    assert_eq!(configs.iter().filter(|value| value.starts_with(hook_prefix)).count(), 1);
    lane.client.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn turn_completed_writes_end_turn_and_the_reported_tokens() {
    let _env = EnvGuard::new();
    let lane = open_codex_lane().await;
    let sid = new_session(&lane).await;

    let outcome = lane.client.prompt(&sid, "hello").await.expect("turn");
    assert_eq!(outcome.stop_reason, "end_turn");
    let usage = outcome.usage.expect("token usage");
    assert_eq!(usage.get("input_tokens").and_then(Value::as_u64), Some(10));
    assert_eq!(usage.get("output_tokens").and_then(Value::as_u64), Some(5));
    lane.client.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stream_with_no_turn_completed_is_not_end_turn() {
    let _env = EnvGuard::new();
    let lane = open_codex_lane().await;
    let sid = new_session(&lane).await;

    lane.client.prompt(&sid, "NO_END").await.expect_err("turn must fail");
    lane.client.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn config_warnings_before_turn_started_do_not_make_an_error() {
    let _env = EnvGuard::new();
    let lane = open_codex_lane().await;
    let sid = new_session(&lane).await;

    let outcome = lane.client.prompt(&sid, "WARN").await.expect("turn");
    assert_eq!(outcome.stop_reason, "end_turn");
    lane.client.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_command_execution_with_no_gate_approval_closes_the_lane() {
    let _env = EnvGuard::new();
    let lane = open_codex_lane().await;
    let sid = new_session(&lane).await;

    let error = lane.client.prompt(&sid, "UNGATED").await.expect_err("turn must fail");
    assert!(
        error.message.contains("item_1 (execute: 1 completed, 0 approved) without a policy decision"),
        "{}",
        error.message
    );
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(lane.is_dead());
    lane.client.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_approved_command_keeps_the_lane() {
    let _env = EnvGuard::new();
    let lane = open_codex_lane().await;
    let sid = new_session(&lane).await;

    let outcome = lane.client.prompt(&sid, "RUN ls").await.expect("turn");
    assert_eq!(outcome.stop_reason, "end_turn");
    assert!(!lane.is_dead());
    lane.client.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn one_apply_patch_with_two_approvals_and_one_file_change_keeps_the_lane() {
    let _env = EnvGuard::new();
    let lane = open_codex_lane().await;
    let sid = new_session(&lane).await;

    let outcome = lane.client.prompt(&sid, "PATCH notes.md").await.expect("turn");
    assert_eq!(outcome.stop_reason, "end_turn");
    assert!(!lane.is_dead());
    lane.client.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_denied_bash_is_reported_from_the_policy_socket() {
    let _env = EnvGuard::new();
    let lane = open_codex_lane().await;
    let sid = new_session(&lane).await;

    lane.client.prompt(&sid, "RUN git push origin main").await.expect("turn");
    assert_eq!(
        lane.blocked.lock().unwrap().clone(),
        vec!["HARD BLOCK — execute denied by bridge policy (command is a git push): git push origin main".to_string()]
    );
    lane.client.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hard_apply_patch_denial_on_a_relative_path_is_reported_as_a_hard_block_naming_the_path() {
    let _env = EnvGuard::new();
    let lane = open_codex_lane().await;
    let sid = new_session(&lane).await;

    let _ = lane.client.prompt(&sid, "PATCH .git/hooks/pre-commit").await;
    let blocked = lane.blocked.lock().unwrap().clone();
    assert_eq!(blocked.len(), 2);
    let pattern = Regex::new("^HARD BLOCK — edit denied by bridge policy \\(.+\\): .+/\\.git/hooks/pre-commit$")
        .expect("valid regex");
    assert!(pattern.is_match(&blocked[0]).expect("regex match"));
    lane.client.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn every_turn_disables_codex_mcp_servers() {
    let _env = EnvGuard::new();
    let lane = open_codex_lane().await;
    let cwd = lane.cwd();
    let sid = new_session(&lane).await;

    lane.client.prompt(&sid, "hello").await.expect("first turn");
    lane.client.prompt(&sid, "hello").await.expect("second turn");

    let rows = codex_argv_log(&cwd);
    assert_eq!(rows.len(), 2);
    for argv in &rows {
        assert!(configs_of(argv).contains(&"mcp_servers={}"));
    }
    lane.client.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_first_turn_that_ends_with_no_result_still_lets_the_next_turn_resume_its_thread() {
    let _env = EnvGuard::new();
    let lane = open_codex_lane().await;
    let sid = new_session(&lane).await;

    lane.client.prompt(&sid, "NO_END").await.expect_err("first turn must fail");
    lane.updates.lock().unwrap().clear();
    lane.client.prompt(&sid, "hello").await.expect("second turn");
    assert_eq!(lane.text(), format!("mode:resumed sid:{THREAD}"));
    lane.client.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn approvals_from_an_earlier_turn_do_not_cover_a_later_ungated_call() {
    let _env = EnvGuard::new();
    let lane = open_codex_lane().await;
    let sid = new_session(&lane).await;

    lane.client.prompt(&sid, "RUN ls").await.expect("first turn");
    lane.client.prompt(&sid, "UNGATED").await.expect_err("second turn must fail");
    lane.client.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unknown_tool_item_closes_the_lane_even_after_approvals() {
    let _env = EnvGuard::new();
    let lane = open_codex_lane().await;
    let sid = new_session(&lane).await;

    let error = lane.client.prompt(&sid, "MCP").await.expect_err("turn must fail");
    assert!(
        error.message.contains("item_5 (other: not approved by id) without a policy decision"),
        "{}",
        error.message
    );
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(lane.is_dead());
    lane.client.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_web_search_the_hook_approved_keeps_the_lane() {
    let _env = EnvGuard::new();
    let lane = open_codex_lane().await;
    let sid = new_session(&lane).await;

    let outcome = lane.client.prompt(&sid, "WEB").await.expect("turn");
    assert_eq!(outcome.stop_reason, "end_turn");
    assert!(!lane.is_dead());
    lane.client.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_codex_lane_may_name_claude_home_and_a_claude_lane_gets_a_soft_block() {
    let _env = EnvGuard::new();
    let command = "sed -n '1,5p' ~/.claude/settings.json";

    let codex = open_codex_lane().await;
    let codex_sid = new_session(&codex).await;
    let codex_prompt = format!("RUN {command}");
    let codex_outcome = codex.client.prompt(&codex_sid, &codex_prompt).await.expect("codex turn");
    assert_eq!(codex_outcome.stop_reason, "end_turn");
    assert!(codex.blocked.lock().unwrap().is_empty());

    let claude = open_lane(fake_adapter(Dialect::Claude, &[])).await;
    let claude_sid = new_session(&claude).await;
    let claude_prompt = format!("RUN {command}");
    let _ = claude.client.prompt(&claude_sid, &claude_prompt).await;
    let blocked = claude.blocked.lock().unwrap().clone();
    assert_eq!(blocked.len(), 1);
    let pattern = Regex::new("^SOFT BLOCK — execute denied by bridge policy \\(names .+\\.claude")
        .expect("valid regex");
    assert!(pattern.is_match(&blocked[0]).expect("regex match"));

    codex.client.close().await;
    claude.client.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_web_search_item_whose_id_no_approval_names_closes_the_lane() {
    let _env = EnvGuard::new();
    let lane = open_codex_lane().await;
    let sid = new_session(&lane).await;

    let error = lane.client.prompt(&sid, "WEB_MISMATCH").await.expect_err("turn must fail");
    assert!(
        error.message.contains("exec-999 (other: not approved by id) without a policy decision"),
        "{}",
        error.message
    );
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(lane.is_dead());
    lane.client.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn turn_failed_with_a_usage_limit_message_is_usage_limited() {
    let _env = EnvGuard::new();
    let adapter = fake_adapter(Dialect::Codex, &[]);
    let usage_limit_patterns = adapter.usage_limit_patterns.clone();
    let lane = open_lane(adapter).await;
    let sid = new_session(&lane).await;

    let error = lane.client.prompt(&sid, "FAILED").await.expect_err("turn must fail");
    assert!(
        usage_limit_patterns
            .iter()
            .any(|pattern| pattern.is_match(&error.message).expect("regex match")),
        "{}",
        error.message
    );
    lane.client.close().await;
}
