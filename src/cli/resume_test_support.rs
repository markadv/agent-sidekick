//! Shared by the cli-resume test files: real binaries, fake adapters and a client
//! wired to the real policy, as ts/test/helpers/contract-helpers.ts poolWith does.

use std::env;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use fancy_regex::Regex;
use serde_json::Value;
use tempfile::TempDir;

use crate::agent_client::AgentClient;
use crate::cli::resume::{create_cli_resume_client, CliResumeClient, CliResumeOptions};
use crate::config::adapters::{Adapter, ClaudeOptions, Dialect, Transport};
use crate::policy::gate::{hook_command_line, GateDecide};
use crate::policy::{decide_permission, PolicyContext};

/// Tests that set AGENT_SIDEKICK_CLAUDE_PROJECTS or AGENT_SIDEKICK_CODEX_SESSIONS hold this.
static ENV_LOCK: Mutex<()> = Mutex::new(());

/// target/<profile>/<name>, found by walking up from the test binary: it runs from
/// target/<profile>/deps on older cargo and target/<profile>/build/<pkg>/<hash> on newer.
pub fn bin(name: &str) -> PathBuf {
    let file = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    let exe = std::env::current_exe().expect("test binary path");
    exe.ancestors()
        .skip(1)
        .map(|dir| dir.join(&file))
        .find(|path| path.is_file())
        .unwrap_or_else(|| {
            panic!("{file} is missing above {}: run `cargo build --bins` before these tests", exe.display())
        })
}

/// fakeClaudeEntry and fakeCodexEntry: the fake-agent binary in claude or codex mode.
pub fn fake_adapter(dialect: Dialect, extra_args: &[&str]) -> Adapter {
    let (mode, model_flag, limits) = match dialect {
        Dialect::Claude => ("claude", "--model", vec![]),
        Dialect::Codex => ("codex", "-m", vec![Regex::new("usage limit").expect("valid regex")]),
    };
    let mut args = vec![mode.to_owned()];
    args.extend(extra_args.iter().map(|arg| (*arg).to_owned()));
    Adapter {
        name: mode.to_owned(),
        transport: Transport::CliResume,
        dialect: Some(dialect),
        claude: ClaudeOptions::default(),
        command: bin("fake-agent").to_string_lossy().into_owned(),
        args,
        model_flag: Some(model_flag.to_owned()),
        default_model: None,
        account: None,
        hook_gate: false,
        env: Default::default(),
        allowed_models: None,
        usage_limit_patterns: limits,
        idle_stop_ms: None,
    }
}

/// buildDecide in ts/src/index.ts without the audit file: the real policy, workspace root = cwd.
pub fn policy_decide(cwd: &str) -> GateDecide {
    let cwd = cwd.to_owned();
    Arc::new(move |req, ctx| {
        decide_permission(
            req,
            &PolicyContext {
                extra_deny: &[],
                workspace_root: Some(&cwd),
                socket_dir: Some(&ctx.socket_dir),
                write_sandboxed: ctx.write_sandboxed,
            },
        )
    })
}

pub struct Lane {
    pub dir: TempDir,
    pub client: Arc<CliResumeClient>,
    pub updates: Arc<Mutex<Vec<Value>>>,
    pub blocked: Arc<Mutex<Vec<String>>>,
    /// Set when the client closed itself (the pool marks such a lane dead).
    pub dead: Arc<AtomicBool>,
}

impl Lane {
    pub fn cwd(&self) -> String {
        self.dir.path().to_string_lossy().into_owned()
    }

    pub fn is_dead(&self) -> bool {
        self.dead.load(Ordering::SeqCst)
    }

    /// The text of every agent message update so far, joined: the pool's summary.
    pub fn text(&self) -> String {
        self.updates
            .lock()
            .unwrap()
            .iter()
            .filter(|update| update.get("sessionUpdate").and_then(Value::as_str) == Some("agent_message_chunk"))
            .filter_map(|update| update.pointer("/content/text").and_then(Value::as_str))
            .collect()
    }
}

pub async fn open_lane(adapter: Adapter) -> Lane {
    let dir = tempfile::Builder::new().prefix("agent-contract-").tempdir().expect("temp dir");
    let cwd = dir.path().to_string_lossy().into_owned();
    let updates = Arc::new(Mutex::new(Vec::new()));
    let blocked = Arc::new(Mutex::new(Vec::new()));
    let dead = Arc::new(AtomicBool::new(false));
    let (u, b) = (Arc::clone(&updates), Arc::clone(&blocked));
    let client = create_cli_resume_client(CliResumeOptions {
        adapter,
        cwd: cwd.clone(),
        lane_name: "test".to_owned(),
        model: None,
        decide: policy_decide(&cwd),
        hook_command: hook_command_line(),
        on_update: Arc::new(move |update| u.lock().unwrap().push(update)),
        on_blocked: Arc::new(move |entry| b.lock().unwrap().push(entry)),
    })
    .await
    .expect("client opens");
    let flag = Arc::clone(&dead);
    client.on_exit(Box::new(move |_| flag.store(true, Ordering::SeqCst)));
    Lane { dir, client, updates, blocked, dead }
}

const CODEX_SESSIONS: &str = "AGENT_SIDEKICK_CODEX_SESSIONS";
const CLAUDE_PROJECTS: &str = "AGENT_SIDEKICK_CLAUDE_PROJECTS";

/// Points both fake-agent state roots at a fresh temp dir, under ENV_LOCK, and restores them on drop.
pub struct EnvGuard {
    _lock: MutexGuard<'static, ()>,
    dir: TempDir,
    codex_sessions: Option<OsString>,
    claude_projects: Option<OsString>,
}

impl EnvGuard {
    pub fn new() -> Self {
        let lock = ENV_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = tempfile::Builder::new()
            .prefix("agent-contract-env-")
            .tempdir()
            .expect("env temp dir");
        let codex_sessions = env::var_os(CODEX_SESSIONS);
        let claude_projects = env::var_os(CLAUDE_PROJECTS);
        env::set_var(CODEX_SESSIONS, dir.path().join("codex-sessions"));
        env::set_var(CLAUDE_PROJECTS, dir.path().join("claude-projects"));
        Self {
            _lock: lock,
            dir,
            codex_sessions,
            claude_projects,
        }
    }

    pub fn codex_sessions(&self) -> PathBuf {
        self.dir.path().join("codex-sessions")
    }

    pub fn claude_projects(&self) -> PathBuf {
        self.dir.path().join("claude-projects")
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        restore_env(CODEX_SESSIONS, &self.codex_sessions);
        restore_env(CLAUDE_PROJECTS, &self.claude_projects);
    }
}

fn restore_env(key: &str, value: &Option<OsString>) {
    match value {
        Some(value) => env::set_var(key, value),
        None => env::remove_var(key),
    }
}
