//! The lane pool: one agent client per (owner, folder, lane name), one turn at a time per lane.
//! Port of ts/src/sidekick.ts. Each lane sits behind a std Mutex that is never held across an
//! await; a `generation` counter drops callbacks from a client the lane has since replaced.
//! Lock order: pool state first, then a lane.

#[cfg(test)]
pub(crate) mod harness;
mod lane;
mod lifecycle;
mod owner;
mod persist;
pub(crate) mod role_send;
mod send;
mod turn;
#[cfg(test)]
mod tests_adapter;
#[cfg(test)]
mod tests_contract;
#[cfg(test)]
mod tests_health;
#[cfg(test)]
mod tests_idle;
#[cfg(test)]
mod tests_lifecycle;
#[cfg(test)]
mod tests_model;
#[cfg(test)]
mod tests_orphan;
#[cfg(test)]
mod tests_owner;
#[cfg(test)]
mod tests_prompt;
#[cfg(test)]
mod tests_reports;
#[cfg(test)]
mod tests_runs;
#[cfg(test)]
mod tests_spawn;
#[cfg(test)]
mod tests_watch;

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Instant, SystemTime};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{broadcast, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::agent_client::{AgentClient, BoxFuture};
use crate::config::adapters::Adapter;
use crate::run_event::{ModelSource, RequestSum, RunRecorder};
use crate::transports::SpawnRequest;
use crate::types::{LaneHealth, LaneState, ToolCallRecord, TurnResult, TurnWork};
use crate::watch::{app_word, sidebar_name, Feed, WatchMsg, WatchState, WatcherLaunch};

pub const DEFAULT_LANE: &str = "default";
pub const LOCAL_OWNER: &str = "local";
const DEFAULT_UPDATE_BUFFER: usize = 200;
/// Settled runs whose final state a late watcher can still fetch.
const FINISHED_WATCHES_KEPT: usize = 32;
const UPDATES_TAIL: usize = 10;
const TAIL_BUDGET_CHARS: usize = 4000;
// session/cancel is a bare notification; the cancelled prompt's response is the
// only proof the agent saw it. Give up waiting after this and free the lane.
const CANCEL_DRAIN_TIMEOUT_MS: u64 = 2_000;
const BUILD_READS_WARN: u32 = 30;
const DRAINING_ERROR: &str = "restart in progress; no new turns are accepted";
// Session-config frames carry the whole slash-command and settings catalogue; they never enter the ring buffer.
const CONFIG_UPDATES: [&str; 2] = ["available_commands_update", "config_option_update"];

pub type SpawnClient =
    Arc<dyn Fn(SpawnRequest) -> BoxFuture<Result<Arc<dyn AgentClient>, String>> + Send + Sync>;

/// When this server started, when its binary was last built (read at call time), and how its caller reloads it.
#[derive(Clone)]
pub struct ServerFreshness {
    pub started_at: SystemTime,
    pub built_at: Arc<dyn Fn() -> SystemTime + Send + Sync>,
    pub reload: String,
}

#[derive(Clone)]
pub struct PoolDeps {
    pub spawn_client: SpawnClient,
    pub adapters: Vec<Adapter>,
    pub default_timeout_ms: u64,
    pub update_buffer_size: Option<usize>,
    pub cancel_drain_ms: Option<u64>,
    pub lanes_path: Option<String>,
    pub reports_dir: Option<String>,
    pub rules_file: Option<String>,
    pub brief_file: Option<String>,
    pub record_run: Option<RunRecorder>,
    pub freshness: Option<ServerFreshness>,
    /// Starts a Herdr watcher for a run whose caller has a terminal id.
    pub launch_watcher: Option<WatcherLauncher>,
}

pub type WatcherLauncher = Arc<dyn Fn(&WatcherLaunch) + Send + Sync>;

#[derive(Clone, Default)]
pub struct SendOptions {
    pub lane: Option<String>,
    pub timeout_ms: Option<u64>,
    pub model: Option<String>,
    pub adapter: Option<String>,
    pub role: Option<String>,
    /// The caller stopped listening: a result it never saw is not marked delivered.
    pub signal: Option<CancellationToken>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaneUsage {
    pub used: u64,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LaneStatus {
    pub name: String,
    pub state: LaneState,
    pub adapter: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub cwd: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updates_tail: Option<Vec<Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<LaneUsage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocked: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub health: Option<LaneHealth>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unclaimed: Option<TurnResult>,
    /// Absent on a status for a lane that is not loaded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub orphan: Option<bool>,
}

/// One lanes.json entry; `route` is written as null when absent, as the TS server does.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PersistedLane {
    pub session_id: String,
    pub cwd: String,
    pub adapter: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub route: Option<String>,
}

pub(crate) struct SpawnOutcome {
    pub ok: bool,
    pub context_lost: bool,
}

/// One turn. Its result is published once on `result`; every waiter (the send, agent_wait,
/// cancel) awaits that channel. Turns are compared by `Arc::ptr_eq`.
pub(crate) struct PendingTurn {
    pub state: Mutex<TurnState>,
    pub result: watch::Sender<Option<TurnResult>>,
    /// Progress for a Herdr watcher; nobody listening is normal.
    pub feed: Arc<Feed>,
}

pub(crate) struct TurnState {
    pub text: String,
    pub settled: bool,
    /// Callers that received the result and did not give it back; above 0 means delivered.
    pub claims: u32,
    pub context_lost: bool,
    /// Started inside a cancel drain: every update it would have measured was dropped.
    pub drained: bool,
    pub started_at: Instant,
    /// `started_at` by the wall clock, which also counts the time the machine slept.
    pub started_wall: SystemTime,
    pub role: Option<String>,
    pub brief_sha: String,
    pub request_sum: RequestSum,
    pub prompt_usage: Option<Value>,
    pub subagent_ids: HashSet<String>,
    /// Set when a watcher was launched for this turn; settle removes it from the registry.
    pub watch_token: Option<String>,
    /// The watcher was last told `blocked`; the next tool call tells it `working` again.
    pub watch_blocked: bool,
}

pub(crate) type Turn = Arc<PendingTurn>;

impl PendingTurn {
    pub fn new(context_lost: bool, role: Option<String>, drained: bool, brief_sha: String) -> Turn {
        let (result, _) = watch::channel(None);
        Arc::new(PendingTurn {
            state: Mutex::new(TurnState {
                text: String::new(),
                settled: false,
                claims: 0,
                context_lost,
                drained,
                started_at: Instant::now(),
                started_wall: SystemTime::now(),
                role,
                brief_sha,
                request_sum: RequestSum { input: 0.0, output: 0.0, requests: 0 },
                prompt_usage: None,
                subagent_ids: HashSet::new(),
                watch_token: None,
                watch_blocked: false,
            }),
            result,
            feed: Arc::new(Feed::new()),
        })
    }

    pub fn resolve(&self, result: TurnResult) {
        self.result.send_replace(Some(result));
    }

    /// Waits for the result; a turn resolves exactly once.
    pub async fn outcome(&self) -> TurnResult {
        let mut receiver = self.result.subscribe();
        let seen = receiver
            .wait_for(Option::is_some)
            .await
            .expect("the turn owns its sender");
        seen.clone().expect("wait_for saw Some")
    }
}

pub(crate) struct Lane {
    pub key: String,
    pub owner: String,
    /// The owner's connection closed: any sender with the same folder and lane name adopts it.
    pub orphan: bool,
    pub name: String,
    pub cwd: String,
    pub adapter: Adapter,
    pub model: Option<String>,
    pub model_source: ModelSource,
    pub route: Option<String>,
    pub state: LaneState,
    pub client: Option<Arc<dyn AgentClient>>,
    pub session_id: Option<String>,
    pub last_error: Option<String>,
    pub pending_turn: Option<Turn>,
    pub draining_turn: Option<Turn>,
    /// The last settled turn's result, until a wait or the send that started it returns it.
    pub unclaimed: Option<(Turn, TurnResult)>,
    pub updates: VecDeque<Value>,
    pub blocked: Vec<String>,
    pub usage: Option<LaneUsage>,
    pub generation: u64,
    pub did: Option<TurnWork>,
    pub turns: u32,
    pub unproductive: u32,
    pub last_stop_reason: Option<String>,
    pub escalate_now: bool,
    /// Per toolCallId; insertion order is kept for parity with the TS Map.
    pub tool_status: Vec<(String, ToolCallRecord)>,
    pub idle_timer: Option<JoinHandle<()>>,
}

pub(crate) type LaneRef = Arc<Mutex<Lane>>;

pub(crate) struct PoolState {
    /// Insertion-ordered like the TS Map: an adopted lane moves to the end.
    pub lanes: Vec<(String, LaneRef)>,
    pub ever_live: HashSet<String>,
    pub draining: bool,
}

impl PoolState {
    pub fn get(&self, key: &str) -> Option<LaneRef> {
        self.lanes.iter().find(|(k, _)| k == key).map(|(_, lane)| Arc::clone(lane))
    }

    pub fn remove(&mut self, key: &str) -> Option<LaneRef> {
        let index = self.lanes.iter().position(|(k, _)| k == key)?;
        Some(self.lanes.remove(index).1)
    }

    pub fn insert(&mut self, key: String, lane: LaneRef) {
        self.remove(&key);
        self.lanes.push((key, lane));
    }
}

pub(crate) struct PoolInner {
    pub deps: PoolDeps,
    pub update_buffer_size: usize,
    pub state: Mutex<PoolState>,
    /// Owner to the caller's Herdr terminal id, for the life of its connection.
    pub terminals: Mutex<HashMap<String, String>>,
    /// Watch token to the feed of a running turn.
    pub watches: Mutex<Watches>,
    pub next_watch: AtomicU64,
}

/// Cheap to clone; spawned turn tasks and timers hold a clone.
#[derive(Clone)]
pub struct Pool {
    pub(crate) inner: Arc<PoolInner>,
}

/// The pool as one caller sees it: every lane it names is that caller's own.
#[derive(Clone)]
pub struct LanePool {
    pool: Pool,
    owner: String,
}

/// Feeds by token. `finished` lists the settled ones, oldest first, so the map stays bounded.
#[derive(Default)]
pub(crate) struct Watches {
    feeds: HashMap<String, Arc<Feed>>,
    finished: VecDeque<String>,
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(crate) fn lane_key(owner: &str, cwd: &str, name: &str) -> String {
    serde_json::to_string(&(owner, cwd, name)).expect("string tuple serialization is infallible")
}

/// lanes.json key: `JSON.stringify([cwd, name])`, so files written by the TS server load unchanged.
pub(crate) fn persist_key(cwd: &str, name: &str) -> String {
    serde_json::to_string(&(cwd, name)).expect("string tuple serialization is infallible")
}

// The rules file is a copy outside ~/.claude: the bridge denies a shell read under ~/.claude. Unset or empty skips the line.
pub fn rules_pointer(file: Option<&str>) -> Option<String> {
    let file = file.filter(|file| !file.is_empty())?;
    Some(format!(
        "Before writing code, read the \"Tests: no shallow cases\" and \"No extra code\" sections of {file}. They are binding."
    ))
}

// The brief file names the standing executor brief; unset or empty drops its line.
pub fn executor_preamble(brief_file: Option<&str>) -> String {
    let mut lines = vec![
        "Do not orient: do not read AGENTS.md, CLAUDE.md, HANDOFF.md or repo docs, and run no session-start protocol.".to_owned(),
        "Never run git add or git commit and never stage a file; the orchestrator stages and commits.".to_owned(),
    ];
    if let Some(file) = brief_file.filter(|file| !file.is_empty()) {
        lines.push(format!("Standing rules for every brief: {file}. Read it once per session; it is binding."));
    }
    lines.join("\n")
}

pub(crate) fn with_rules_pointer(prompt: &str, rules_file: Option<&str>) -> String {
    match rules_pointer(rules_file) {
        Some(pointer) => format!("{pointer}\n\n{prompt}"),
        None => prompt.to_owned(),
    }
}

impl Pool {
    pub fn new(deps: PoolDeps) -> Self {
        let update_buffer_size = deps.update_buffer_size.unwrap_or(DEFAULT_UPDATE_BUFFER);
        Pool {
            inner: Arc::new(PoolInner {
                deps,
                update_buffer_size,
                state: Mutex::new(PoolState {
                    lanes: Vec::new(),
                    ever_live: HashSet::new(),
                    draining: false,
                }),
                terminals: Mutex::new(HashMap::new()),
                watches: Mutex::new(Watches::default()),
                next_watch: AtomicU64::new(0),
            }),
        }
    }

    pub(crate) fn deps(&self) -> &PoolDeps {
        &self.inner.deps
    }

    pub(crate) fn state(&self) -> MutexGuard<'_, PoolState> {
        lock(&self.inner.state)
    }

    /// The owner's caller runs in this Herdr terminal: its runs get a watcher under it.
    pub fn set_terminal(&self, owner: &str, terminal: &str) {
        lock(&self.inner.terminals).insert(owner.to_owned(), terminal.to_owned());
    }

    pub fn clear_terminal(&self, owner: &str) {
        lock(&self.inner.terminals).remove(owner);
    }

    /// The run's latest state and a receiver for what follows; a settled run answers with its final
    /// state. `None` for a token the pool never issued or has forgotten.
    pub fn watch(&self, token: &str) -> Option<(WatchState, broadcast::Receiver<WatchMsg>)> {
        lock(&self.inner.watches).feeds.get(token).map(|feed| feed.subscribe())
    }

    /// Registers a watch and launches its watcher when the turn's owner has a terminal id and a launcher exists.
    pub(crate) fn launch_watcher_for(
        &self,
        owner: &str,
        turn: &Turn,
        lane: &str,
        account: Option<&str>,
        role: Option<&str>,
        command: &str,
    ) {
        let Some(launcher) = self.deps().launch_watcher.clone() else {
            return;
        };
        let Some(terminal) = lock(&self.inner.terminals).get(owner).cloned() else {
            return;
        };
        let number = self.inner.next_watch.fetch_add(1, Ordering::Relaxed) + 1;
        let token = format!("{}-{number}", std::process::id());
        lock(&self.inner.watches).feeds.insert(token.clone(), Arc::clone(&turn.feed));
        lock(&turn.state).watch_token = Some(token.clone());
        let name = sidebar_name(account, lane, role, number);
        let app = app_word(command);
        launcher(&WatcherLaunch { terminal, token, name, app });
    }

    pub(crate) fn end_watch(&self, turn: &Turn, last: WatchState) {
        turn.feed.set_state(last);
        let token = lock(&turn.state).watch_token.take();
        if let Some(token) = token {
            let mut watches = lock(&self.inner.watches);
            watches.finished.push_back(token);
            while watches.finished.len() > FINISHED_WATCHES_KEPT {
                if let Some(oldest) = watches.finished.pop_front() {
                    watches.feeds.remove(&oldest);
                }
            }
        }
    }

    pub fn set_draining(&self, on: bool) {
        self.state().draining = on;
    }

    #[cfg(test)]
    pub async fn send(&self, cwd: &str, prompt: &str, options: SendOptions) -> TurnResult {
        self.send_as(LOCAL_OWNER, cwd, prompt, options).await
    }

    #[cfg(test)]
    pub async fn wait(
        &self,
        cwd: &str,
        lane: Option<&str>,
        timeout_ms: Option<u64>,
        signal: Option<CancellationToken>,
    ) -> TurnResult {
        self.wait_as(LOCAL_OWNER, cwd, lane, timeout_ms, signal).await
    }

    #[cfg(test)]
    pub async fn cancel(&self, cwd: &str, lane: Option<&str>, signal: Option<CancellationToken>) -> TurnResult {
        self.cancel_as(LOCAL_OWNER, cwd, lane, signal).await
    }

    #[cfg(test)]
    pub fn status(&self, cwd: &str, lane: Option<&str>, verbose: bool) -> LaneStatus {
        self.status_as(LOCAL_OWNER, cwd, lane, verbose)
    }

    #[cfg(test)]
    pub async fn reset(&self, cwd: &str, lane: Option<&str>) {
        self.reset_as(LOCAL_OWNER, cwd, lane).await
    }

    #[cfg(test)]
    pub fn list(&self) -> Vec<LaneStatus> {
        self.list_as(LOCAL_OWNER)
    }

    pub fn for_owner(&self, owner: &str) -> LanePool {
        LanePool { pool: self.clone(), owner: owner.to_owned() }
    }

    /// The owner's connection closed: its lanes keep running and wait for an adopter.
    pub fn release(&self, owner: &str) {
        let state = self.state();
        for (_, lane) in &state.lanes {
            let mut lane = lock(lane);
            if lane.owner == owner {
                lane.orphan = true;
            }
        }
    }

    pub fn busy_lanes(&self) -> Vec<LaneStatus> {
        let state = self.state();
        state
            .lanes
            .iter()
            .filter_map(|(_, lane)| {
                let lane = lock(lane);
                lane.pending_turn.is_some().then(|| lane.to_status(false))
            })
            .collect()
    }

    /// (lanes, orphans)
    pub fn lane_counts(&self) -> (usize, usize) {
        let state = self.state();
        let orphans = state.lanes.iter().filter(|(_, lane)| lock(lane).orphan).count();
        (state.lanes.len(), orphans)
    }
}

impl LanePool {
    pub async fn send(&self, cwd: &str, prompt: &str, options: SendOptions) -> TurnResult {
        self.pool.send_as(&self.owner, cwd, prompt, options).await
    }

    pub async fn wait(
        &self,
        cwd: &str,
        lane: Option<&str>,
        timeout_ms: Option<u64>,
        signal: Option<CancellationToken>,
    ) -> TurnResult {
        self.pool.wait_as(&self.owner, cwd, lane, timeout_ms, signal).await
    }

    pub async fn cancel(&self, cwd: &str, lane: Option<&str>, signal: Option<CancellationToken>) -> TurnResult {
        self.pool.cancel_as(&self.owner, cwd, lane, signal).await
    }

    pub fn status(&self, cwd: &str, lane: Option<&str>, verbose: bool) -> LaneStatus {
        self.pool.status_as(&self.owner, cwd, lane, verbose)
    }

    pub async fn reset(&self, cwd: &str, lane: Option<&str>) {
        self.pool.reset_as(&self.owner, cwd, lane).await
    }

    pub fn list(&self) -> Vec<LaneStatus> {
        self.pool.list_as(&self.owner)
    }
}
