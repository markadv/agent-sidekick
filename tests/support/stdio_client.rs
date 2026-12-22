//! Drives `agent-sidekick stdio` with an rmcp client, the Rust side of poolWith in
//! ts/test/helpers/contract-helpers.ts. Each server runs in its own temp folder with its own
//! config, adapters, roles, lanes, reports, audit and events files; the folder is also the
//! default cwd of the tools.
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use rmcp::model::{CallToolRequestParams, CallToolResult, ContentBlock};
use rmcp::service::{RoleClient, RunningService};
use rmcp::transport::TokioChildProcess;
use rmcp::ServiceExt;
use serde_json::{json, Value};
use tempfile::TempDir;

/// TS SHORT_MS.
pub const SHORT_MS: u64 = 300;
const ROLE_NAMES: [&str; 4] = ["executor", "reviewer", "labeller", "verifier"];

pub fn sidekick_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_agent-sidekick"))
}

pub fn fake_agent_bin() -> String {
    env!("CARGO_BIN_EXE_fake-agent").to_owned()
}

fn entry(name: &str, mode: &str, extra_args: &[&str], fields: Value) -> Value {
    let mut args = vec![mode.to_owned()];
    args.extend(extra_args.iter().map(|arg| (*arg).to_owned()));
    let mut entry = json!({ "name": name, "command": fake_agent_bin(), "args": args });
    for (key, value) in fields.as_object().expect("entry fields are an object") {
        entry[key] = value.clone();
    }
    entry
}

/// fakeEntry: the fake ACP agent.
pub fn fake_acp_entry(name: &str, extra_args: &[&str], default_model: Option<&str>) -> Value {
    let mut fields = json!({ "transport": "acp", "model_flag": "--model", "usage_limit_patterns": [] });
    if let Some(model) = default_model {
        fields["default_model"] = json!(model);
    }
    entry(name, "acp", extra_args, fields)
}

/// fakeClaudeEntry: the fake claude CLI over cli-resume.
pub fn fake_claude_entry(name: &str, extra_args: &[&str], default_model: Option<&str>) -> Value {
    let mut fields = json!({
        "transport": "cli-resume", "dialect": "claude", "model_flag": "--model", "usage_limit_patterns": []
    });
    if let Some(model) = default_model {
        fields["default_model"] = json!(model);
    }
    entry(name, "claude", extra_args, fields)
}

/// fakeCodexEntry: the fake codex CLI over cli-resume.
pub fn fake_codex_entry(name: &str, extra_args: &[&str]) -> Value {
    entry(
        name,
        "codex",
        extra_args,
        json!({ "transport": "cli-resume", "dialect": "codex", "model_flag": "-m", "usage_limit_patterns": ["usage limit"] }),
    )
}

/// What a server is started with. `roles` defaults to every role naming the first adapter;
/// `config` keys are merged over the defaults; `env` is added to the child's environment.
pub struct Setup {
    pub adapters: Value,
    pub roles: Option<Value>,
    pub config: Value,
    pub env: Vec<(String, String)>,
}

impl Setup {
    pub fn new(adapters: Value) -> Self {
        Setup { adapters, roles: None, config: json!({}), env: Vec::new() }
    }

    pub fn roles(mut self, roles: Value) -> Self {
        self.roles = Some(roles);
        self
    }

    pub fn config(mut self, config: Value) -> Self {
        self.config = config;
        self
    }

    pub fn env(mut self, key: &str, value: impl Into<String>) -> Self {
        self.env.push((key.to_owned(), value.into()));
        self
    }
}

pub struct Sidekick {
    pub dir: TempDir,
    client: RunningService<RoleClient, ()>,
}

impl Sidekick {
    pub async fn start(adapters: Value) -> Self {
        Self::start_with(Setup::new(adapters)).await
    }

    pub async fn start_with(setup: Setup) -> Self {
        let dir = tempfile::Builder::new().prefix("agent-contract-").tempdir().expect("temp dir");
        Self::start_in(dir, setup).await
    }

    /// Starts a server in an existing folder: a restart keeps the lanes and unclaimed files.
    pub async fn start_in(dir: TempDir, setup: Setup) -> Self {
        let env = write_setup(dir.path(), setup);
        let client = spawn_client(dir.path(), "stdio", &env).await;
        Sidekick { dir, client }
    }

    /// The temp folder as the server sees it: its launch cwd and the lanes' default cwd. The
    /// server reads the cwd from the OS, so symlinks (macOS `/var` -> `/private/var`) are resolved.
    pub fn cwd(&self) -> String {
        std::fs::canonicalize(self.dir.path()).expect("temp dir resolves").to_string_lossy().into_owned()
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    pub fn client(&self) -> &RunningService<RoleClient, ()> {
        &self.client
    }

    /// The raw tool result, `isError` included.
    pub async fn call(&self, tool: &str, args: Value) -> CallToolResult {
        call_on(&self.client, tool, args).await
    }

    /// A successful result's JSON; panics when `isError` is set.
    pub async fn json(&self, tool: &str, args: Value) -> Value {
        json_on(&self.client, tool, args).await
    }

    pub async fn send(&self, prompt: &str, args: Value) -> Value {
        let mut args = args;
        args["prompt"] = json!(prompt);
        self.json("agent_send", args).await
    }

    pub async fn wait(&self, args: Value) -> Value {
        self.json("agent_wait", args).await
    }

    /// Starts the call, then drops it after `after_ms`: the client sends notifications/cancelled,
    /// the MCP form of an aborted signal. Returns the result if the call finished first.
    pub async fn abandon(&self, tool: &str, args: Value, after_ms: u64) -> Option<Value> {
        tokio::time::timeout(Duration::from_millis(after_ms), self.json(tool, args)).await.ok()
    }

    /// Closes stdin, waits for the server to shut its lanes down, and returns the folder for a restart.
    pub async fn close(self) -> TempDir {
        self.client.cancel().await.expect("client closes");
        self.dir
    }
}

/// Writes config, adapters and roles into `dir` and returns the environment a server or
/// `connect` there needs (AGENT_SIDEKICK_CONFIG, the session folders, and `setup.env`).
pub fn write_setup(dir: &Path, setup: Setup) -> Vec<(String, String)> {
    let at = |name: &str| dir.join(name).to_string_lossy().into_owned();
    std::fs::write(dir.join("adapters.json"), setup.adapters.to_string()).expect("adapters file");
    let first = setup.adapters[0]["name"].as_str().expect("at least one adapter").to_owned();
    let roles = setup.roles.unwrap_or_else(|| {
        Value::Object(ROLE_NAMES.iter().map(|role| ((*role).to_owned(), json!([first.clone()]))).collect())
    });
    std::fs::write(dir.join("roles.json"), roles.to_string()).expect("roles file");
    let mut config = json!({
        "state_dir": at("state"),
        "default_timeout_ms": 5_000,
        "audit_log": at("audit.jsonl"),
        "lanes_file": at("lanes.json"),
        "reports_dir": at("reports"),
        "adapters_file": at("adapters.json"),
        "roles_file": at("roles.json"),
        "events_log": at("events.jsonl"),
    });
    for (key, value) in setup.config.as_object().expect("config overrides are an object") {
        config[key] = value.clone();
    }
    std::fs::write(dir.join("config.json"), config.to_string()).expect("config file");
    let mut env = vec![
        ("AGENT_SIDEKICK_CONFIG".to_owned(), at("config.json")),
        // Set in the caller's shell, these would beat the config file written above. Empty counts as unset.
        ("AGENT_SIDEKICK_ADAPTERS_FILE".to_owned(), String::new()),
        ("AGENT_SIDEKICK_ROLES_FILE".to_owned(), String::new()),
        ("AGENT_SIDEKICK_EVENTS_LOG".to_owned(), String::new()),
        ("AGENT_SIDEKICK_SOCKET".to_owned(), String::new()),
        ("AGENT_SIDEKICK_CLAUDE_PROJECTS".to_owned(), at("claude-projects")),
        ("AGENT_SIDEKICK_CODEX_SESSIONS".to_owned(), at("codex-sessions")),
    ];
    env.extend(setup.env);
    env
}

/// An rmcp client over `agent-sidekick <subcommand>` (stdio or connect) run in `cwd`.
pub async fn spawn_client(cwd: &Path, subcommand: &str, env: &[(String, String)]) -> RunningService<RoleClient, ()> {
    let mut command = tokio::process::Command::new(sidekick_bin());
    command.arg(subcommand).current_dir(cwd);
    for (key, value) in env {
        command.env(key, value);
    }
    let transport = TokioChildProcess::new(command).unwrap_or_else(|error| panic!("agent-sidekick {subcommand} starts: {error}"));
    ().serve(transport).await.expect("MCP initialize succeeds")
}

/// The raw tool result, `isError` included.
pub async fn call_on(client: &RunningService<RoleClient, ()>, tool: &str, args: Value) -> CallToolResult {
    let Value::Object(args) = args else { panic!("tool arguments must be a JSON object") };
    client
        .call_tool(CallToolRequestParams::new(tool.to_owned()).with_arguments(args))
        .await
        .unwrap_or_else(|error| panic!("{tool} call failed: {error}"))
}

/// A successful result's JSON; panics when `isError` is set.
pub async fn json_on(client: &RunningService<RoleClient, ()>, tool: &str, args: Value) -> Value {
    let result = call_on(client, tool, args).await;
    assert_eq!(result.is_error, None, "{tool} returned isError: {}", text(&result));
    serde_json::from_str(&text(&result)).unwrap_or_else(|error| panic!("{tool} text is not JSON ({error}): {}", text(&result)))
}

pub fn text(result: &CallToolResult) -> String {
    match result.content.as_slice() {
        [ContentBlock::Text(content)] => content.text.clone(),
        other => panic!("expected one text block, got {other:?}"),
    }
}

/// Polls for a file the fake agent writes, as waitForFile does.
pub async fn wait_for_file(path: &Path, timeout_ms: u64) {
    for _ in 0..timeout_ms / 20 {
        if path.exists() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("{} never appeared", path.display());
}

pub fn read_jsonl(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("{}: {error}", path.display()))
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("a JSON line"))
        .collect()
}
