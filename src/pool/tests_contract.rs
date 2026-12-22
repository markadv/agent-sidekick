//! Pool-level contract cases on the real transports and the fake-agent binary (poolWith in
//! ts/test/helpers/contract-helpers.ts): codex run detail and budget (codex-contract.test.ts,
//! codex-budget.test.ts) and role fallback (contract-runs.test.ts "role fallback").

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use fancy_regex::Regex;
use serde_json::{json, Value};
use tempfile::TempDir;

use super::role_send::send_with_role;
use super::{LanePool, Pool, SendOptions, LOCAL_OWNER};
use crate::cli::resume_test_support::{bin, fake_adapter, EnvGuard};
use crate::config::adapters::{Adapter, ClaudeOptions, Dialect, Transport};
use crate::config::roles::{Role, Roles};
use crate::config::SidekickConfig;
use crate::events::read_events;
use crate::runtime::create_real_pool;
use crate::types::TurnStatus;

const THREAD: &str = "11111111-2222-3333-4444-555555555555";

struct Contract {
    dir: TempDir,
    pool: Pool,
}

impl Contract {
    fn new(adapters: Vec<Adapter>) -> Self {
        let dir = tempfile::Builder::new().prefix("agent-contract-").tempdir().expect("temp dir");
        let at = |name: &str| dir.path().join(name);
        let config = SidekickConfig {
            rules_file: None,
            brief_file: None,
            default_timeout_ms: 5_000.0,
            idle_exit_ms: 900_000,
            extra_deny: Vec::new(),
            audit_path: at("audit.jsonl"),
            lanes_path: at("lanes.json"),
            reports_dir: at("reports"),
            adapters_path: None,
            roles_path: None,
            events_path: Some(at("events.jsonl")),
            socket_path: at("sidekick.sock"),
            verdict_ledger: false,
        };
        let pool = create_real_pool(&config, adapters, "run /mcp and reconnect agent-sidekick", None);
        Contract { dir, pool }
    }

    fn cwd(&self) -> String {
        self.dir.path().to_string_lossy().into_owned()
    }

    fn lanes(&self) -> LanePool {
        self.pool.for_owner(LOCAL_OWNER)
    }

    fn runs(&self) -> Vec<Value> {
        let path = self.dir.path().join("events.jsonl");
        if !path.exists() {
            return Vec::new();
        }
        read_events(path)
            .expect("events file reads")
            .into_iter()
            .filter(|row| row["kind"] == "agent_run")
            .collect()
    }

    fn last_run(&self) -> Value {
        self.runs().pop().expect("an agent_run event")
    }
}

fn codex_options() -> SendOptions {
    SendOptions { adapter: Some("codex".to_owned()), ..SendOptions::default() }
}

/// fakeEntry("devin") with usage_limit_patterns ["usage limit"]: the fake ACP agent.
fn limited_devin() -> Adapter {
    Adapter {
        name: "devin".to_owned(),
        transport: Transport::Acp,
        dialect: None,
        claude: ClaudeOptions::default(),
        command: bin("fake-agent").to_string_lossy().into_owned(),
        args: vec!["acp".to_owned()],
        model_flag: Some("--model".to_owned()),
        default_model: None,
        account: None,
        hook_gate: false,
        env: Default::default(),
        allowed_models: None,
        usage_limit_patterns: vec![Regex::new("usage limit").expect("valid regex")],
        idle_stop_ms: None,
    }
}

fn fallback_roles() -> Roles {
    HashMap::from([
        (Role::Executor, vec!["devin".to_owned(), "claude".to_owned()]),
        (Role::Reviewer, vec!["devin".to_owned()]),
        (Role::Labeller, vec!["devin".to_owned()]),
    ])
}

fn fake_claude_argv_log(cwd: &Path) -> Vec<Vec<String>> {
    fs::read_to_string(cwd.join(".fake-claude-argv.jsonl"))
        .expect("claude argv log")
        .lines()
        .map(|line| serde_json::from_str(line).expect("claude argv row"))
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_codex_turn_logs_end_turn_its_reported_tokens_as_the_turn_total_and_no_cost() {
    let _env = EnvGuard::new();
    let c = Contract::new(vec![fake_adapter(Dialect::Codex, &[])]);

    c.pool.send(&c.cwd(), "hello", codex_options()).await;

    let run = c.last_run();
    assert_eq!(run["detail"]["stop_reason"], "end_turn");
    assert_eq!(run["detail"]["input_tokens"], 10);
    assert_eq!(run["detail"]["output_tokens"], 5);
    assert_eq!(run["detail"]["usage_basis"], "turn_total");
    assert_eq!(run["cost"], Value::Null);
    c.pool.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_codex_turn_failed_with_a_usage_limit_message_is_usage_limited_on_the_result_and_the_run() {
    let _env = EnvGuard::new();
    let c = Contract::new(vec![fake_adapter(Dialect::Codex, &[])]);

    let result = c.pool.send(&c.cwd(), "FAILED", codex_options()).await;

    assert_eq!(result.status, TurnStatus::Error);
    assert_eq!(result.usage_limited, Some(true));
    assert_eq!(c.last_run()["detail"]["usage_limited"], true);
    c.pool.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_readable_rollout_sets_limit_used_percent_from_its_last_token_count() {
    let _env = EnvGuard::new();
    let c = Contract::new(vec![fake_adapter(Dialect::Codex, &[])]);

    let result = c.pool.send(&c.cwd(), "hello", codex_options()).await;

    assert_eq!(result.status, TurnStatus::Done);
    let detail = &c.last_run()["detail"];
    // JS writes 1.0 as 1; the run event keeps that form.
    assert_eq!(detail["limit_used_percent"], json!(1));
    assert_eq!(detail["limit_resets_at"], 1793609833);
    c.pool.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn no_rollout_file_leaves_both_budget_fields_null_and_the_turn_succeeds() {
    let _env = EnvGuard::new();
    let c = Contract::new(vec![fake_adapter(Dialect::Codex, &["--fake-no-rollout"])]);

    let result = c.pool.send(&c.cwd(), "hello", codex_options()).await;

    assert_eq!(result.status, TurnStatus::Done);
    let detail = &c.last_run()["detail"];
    assert_eq!(detail["limit_used_percent"], Value::Null);
    assert_eq!(detail["limit_resets_at"], Value::Null);
    c.pool.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unreadable_rollout_still_ends_the_turn() {
    let env = EnvGuard::new();
    let rollout: PathBuf = env
        .codex_sessions()
        .join("2026/10/03")
        .join(format!("rollout-2026-10-03T00-00-00-{THREAD}.jsonl"));
    fs::create_dir_all(&rollout).expect("a directory where the rollout file would be");
    let c = Contract::new(vec![fake_adapter(Dialect::Codex, &["--fake-no-rollout"])]);

    let result = c.pool.send(&c.cwd(), "hello", codex_options()).await;

    assert_eq!(result.status, TurnStatus::Done);
    let detail = &c.last_run()["detail"];
    assert_eq!(detail["limit_used_percent"], Value::Null);
    assert_eq!(detail["limit_resets_at"], Value::Null);
    c.pool.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_usage_limited_turn_opens_a_lane_on_the_next_adapter_with_the_same_message_and_logs_both() {
    let env = EnvGuard::new();
    let c = Contract::new(vec![limited_devin(), fake_adapter(Dialect::Claude, &[])]);
    let options = SendOptions { model: Some("m-devin-only".to_owned()), ..SendOptions::default() };

    let result = send_with_role(&c.lanes(), &fallback_roles(), "executor", &c.cwd(), "LIMIT", options).await;

    assert_eq!(result.result.status, TurnStatus::Done);
    assert_eq!(result.result.stop_reason.as_deref(), Some("end_turn"));
    assert_eq!(result.result.summary.as_deref(), Some("chunk onechunk two"));
    assert_eq!(result.lane.as_deref(), Some("default-claude"));
    assert_eq!(result.fallback_from, Some(vec!["default@devin".to_owned()]));
    let rows: Vec<Value> = c
        .runs()
        .iter()
        .map(|run| json!([run["adapter"], run["role"], run["detail"]["lane"], run["detail"]["usage_limited"]]))
        .collect();
    assert_eq!(
        rows,
        vec![json!(["devin", "executor", "default", true]), json!(["claude", "executor", "default-claude", false])]
    );
    let argv = fake_claude_argv_log(c.dir.path());
    assert_eq!(argv.len(), 1);
    assert!(!argv[0].iter().any(|arg| arg == "m-devin-only"));
    let prompts = fs::read_to_string(env.claude_projects().join("prompts.log")).expect("prompts log");
    assert_eq!(prompts.trim().lines().collect::<Vec<_>>(), vec!["LIMIT"]);
    assert_eq!(c.pool.status(&c.cwd(), Some("default"), false).model.as_deref(), Some("m-devin-only"));
    let fallback = c.pool.status(&c.cwd(), Some("default-claude"), false);
    assert_eq!(fallback.adapter, "claude");
    assert_eq!(fallback.model, None);
    c.pool.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_usage_limit_named_only_in_the_error_data_falls_back_to_the_next_adapter() {
    let _env = EnvGuard::new();
    let c = Contract::new(vec![limited_devin(), fake_adapter(Dialect::Claude, &[])]);

    let result =
        send_with_role(&c.lanes(), &fallback_roles(), "executor", &c.cwd(), "CREDITS_GONE", SendOptions::default()).await;

    assert_eq!(result.result.status, TurnStatus::Done);
    assert_eq!(result.lane.as_deref(), Some("default-claude"));
    assert_eq!(result.fallback_from, Some(vec!["default@devin".to_owned()]));
    assert_eq!(c.runs()[0]["detail"]["usage_limited"], json!(true));
    c.pool.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_that_is_not_usage_limited_stays_on_the_first_adapter() {
    let _env = EnvGuard::new();
    let c = Contract::new(vec![limited_devin(), fake_adapter(Dialect::Claude, &[])]);

    let result =
        send_with_role(&c.lanes(), &fallback_roles(), "executor", &c.cwd(), "hello", SendOptions::default()).await;

    assert_eq!(result.lane.as_deref(), Some("default"));
    assert_eq!(result.fallback_from, None);
    let adapters: Vec<Value> = c.runs().iter().map(|run| run["adapter"].clone()).collect();
    assert_eq!(adapters, vec![json!("devin")]);
    c.pool.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn when_every_adapter_is_limited_the_last_result_says_so() {
    let _env = EnvGuard::new();
    let c = Contract::new(vec![limited_devin(), fake_adapter(Dialect::Claude, &[])]);

    let result =
        send_with_role(&c.lanes(), &fallback_roles(), "reviewer", &c.cwd(), "LIMIT", SendOptions::default()).await;

    assert_eq!(result.result.status, TurnStatus::Error);
    assert_eq!(result.result.usage_limited, Some(true));
    assert_eq!(result.fallback_from, Some(vec!["default@devin".to_owned()]));
    c.pool.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unknown_role_is_an_error_and_sends_nothing() {
    let _env = EnvGuard::new();
    let c = Contract::new(vec![limited_devin()]);

    let result =
        send_with_role(&c.lanes(), &fallback_roles(), "janitor", &c.cwd(), "hello", SendOptions::default()).await;

    assert_eq!(
        serde_json::to_value(&result).expect("result serializes"),
        json!({ "status": "error", "error": "unknown role 'janitor'; known: executor, reviewer, labeller, verifier" })
    );
    assert!(c.runs().is_empty());
    c.pool.shutdown().await;
}
