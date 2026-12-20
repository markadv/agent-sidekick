//! The production pool: real transports, the policy with its audit file, and the run recorder
//! (createRealPool in ts/src/index.ts).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use crate::config::adapters::{load_adapters, Adapter};
use crate::config::roles::{load_roles, Roles};
use crate::config::{load_config, SidekickConfig, DEFAULT_CONFIG_PATH};
use crate::events::SidekickEvent;
use crate::policy::{append_audit, decide_permission, AuditEntry, PolicyContext};
use crate::pool::{Pool, PoolDeps, ServerFreshness, SpawnClient};
use crate::run_event::create_run_recorder;
use crate::tools::Owed;
use crate::transports::{create_transport_client, Decide};
use crate::verdict_owed::VerdictLedger;

pub type OnRecorded = Box<dyn Fn(&SidekickEvent) + Send + Sync>;

/// The real policy with the lane's cwd as workspace root; every decision is appended to the audit file.
pub fn build_decide(config: &SidekickConfig) -> Decide {
    let extra_deny = config.extra_deny.clone();
    let audit_path = config.audit_path.to_string_lossy().into_owned();
    Arc::new(move |req, lane_name, cwd, ctx| {
        let decision = decide_permission(
            req,
            &PolicyContext {
                extra_deny: &extra_deny,
                workspace_root: Some(cwd),
                socket_dir: ctx.map(|ctx| ctx.socket_dir.as_str()),
                write_sandboxed: ctx.is_some_and(|ctx| ctx.write_sandboxed),
            },
        );
        append_audit(
            &audit_path,
            &AuditEntry {
                lane: lane_name.to_owned(),
                request: req.clone(),
                decision: decision.clone(),
                self_test: ctx.filter(|ctx| ctx.self_test).map(|_| true),
                site: None,
                at: None,
            },
        );
        decision
    })
}

/// Called once per server process: its start time is the pool's `started_at`. `reload` tells a
/// caller how to load a rebuilt binary; `on_recorded` sees each agent_run event after it is written.
pub fn create_real_pool(
    config: &SidekickConfig,
    adapters: Vec<Adapter>,
    reload: &str,
    on_recorded: Option<OnRecorded>,
) -> Pool {
    let decide = build_decide(config);
    let spawn_client: SpawnClient = Arc::new(move |request| {
        let decide = Arc::clone(&decide);
        Box::pin(async move { create_transport_client(request, decide).await })
    });
    Pool::new(PoolDeps {
        spawn_client,
        adapters,
        default_timeout_ms: config.default_timeout_ms as u64,
        update_buffer_size: None,
        cancel_drain_ms: None,
        lanes_path: Some(config.lanes_path.to_string_lossy().into_owned()),
        reports_dir: Some(config.reports_dir.to_string_lossy().into_owned()),
        rules_file: config.rules_file.as_ref().map(|path| path.to_string_lossy().into_owned()),
        brief_file: config.brief_file.as_ref().map(|path| path.to_string_lossy().into_owned()),
        record_run: Some(create_run_recorder(config.events_path.clone(), on_recorded)),
        freshness: Some(ServerFreshness {
            started_at: SystemTime::now(),
            built_at: Arc::new(binary_built_at),
            reload: reload.to_owned(),
        }),
        launch_watcher: Some({
            let socket = config.socket_path.clone();
            Arc::new(move |launch| crate::watch::launch_with_hc(launch, &socket))
        }),
    })
}

/// Everything one server process holds: its config, the pool, the roles and the verdict ledger.
pub struct Runtime {
    pub config: SidekickConfig,
    pub pool: Pool,
    pub roles: Arc<Roles>,
    pub owed: Option<Owed>,
}

/// The config named by AGENT_SIDEKICK_CONFIG, else the default path, with the process environment.
pub fn load_sidekick_config() -> Result<SidekickConfig, String> {
    let env: HashMap<String, String> = std::env::vars().collect();
    let config_path = env.get("AGENT_SIDEKICK_CONFIG").map_or(DEFAULT_CONFIG_PATH, String::as_str);
    load_config(&PathBuf::from(config_path), &env)
}

/// Loads the config named by AGENT_SIDEKICK_CONFIG (else the default path), its adapters and
/// roles, and builds the real pool with a verdict ledger fed by every recorded run.
pub fn load_runtime(reload: &str) -> Result<Runtime, String> {
    let config = load_sidekick_config()?;
    let adapters = load_adapters(config.adapters_path.as_deref())?;
    let roles = load_roles(config.roles_path.as_deref(), &adapters)?;
    let (owed, on_recorded) = if config.verdict_ledger {
        let ledger = Arc::new(Mutex::new(VerdictLedger::new(config.events_path.clone())));
        let tracker = Arc::clone(&ledger);
        let on_recorded: OnRecorded = Box::new(move |event| crate::pool::lock(&tracker).track(event));
        let owed: Owed = Arc::new(move || crate::pool::lock(&ledger).owed());
        (Some(owed), Some(on_recorded))
    } else {
        (None, None)
    };
    let pool = create_real_pool(&config, adapters, reload, on_recorded);
    Ok(Runtime { config, pool, roles: Arc::new(roles), owed })
}

/// The running binary's mtime, read at each call so a rebuild shows up.
fn binary_built_at() -> SystemTime {
    std::env::current_exe()
        .and_then(std::fs::metadata)
        .and_then(|meta| meta.modified())
        .unwrap_or(SystemTime::UNIX_EPOCH)
}
