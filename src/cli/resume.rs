use std::collections::{HashMap, HashSet};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::{Map, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStderr, ChildStdout, Command};
use tokio::sync::{oneshot, watch};
use tokio::time::{sleep, timeout};
use uuid::Uuid;

#[cfg(windows)]
use std::ffi::c_void;
#[cfg(windows)]
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
#[cfg(windows)]
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectBasicAccountingInformation,
    QueryInformationJobObject, TerminateJobObject, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
};
#[cfg(windows)]
use windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP;

use crate::agent_client::{
    AgentClient, BoxFuture, OnBlocked, OnExit, OnUpdate, PromptError, PromptOutcome,
};
use crate::cli::claude::ClaudeDialect;
use crate::cli::codex::CodexDialect;
use crate::cli::dialect::{CliDialect, DialectTurn, SessionOrigin, TurnArgsInput};
use crate::cli::TokenUsage;
use crate::config::adapters::{Adapter, Dialect};
use crate::policy::gate::{assert_hook_gate, start_policy_gate, GateCtx, GateDecide, PolicyGate};

const SIGKILL_GRACE: Duration = Duration::from_millis(1_500);
const GROUP_POLL: Duration = Duration::from_millis(20);
#[cfg(unix)]
const TERM_SIGNAL: i32 = libc::SIGTERM;
#[cfg(windows)]
const TERM_SIGNAL: i32 = 15;
#[cfg(unix)]
const KILL_SIGNAL: i32 = libc::SIGKILL;
#[cfg(windows)]
const KILL_SIGNAL: i32 = 9;

pub struct CliResumeOptions {
    pub adapter: Adapter,
    pub cwd: String,
    pub lane_name: String,
    pub model: Option<String>,
    pub decide: GateDecide,
    pub hook_command: String,
    pub on_update: OnUpdate,
    pub on_blocked: OnBlocked,
}

pub struct CliResumeClient {
    adapter: Adapter,
    cwd: String,
    model: Option<String>,
    hook_command: String,
    dialect: Arc<dyn CliDialect>,
    gate: Arc<PolicyGate>,
    state: Arc<Mutex<ResumeState>>,
    on_update: OnUpdate,
    on_blocked: OnBlocked,
}

type ExitCallback = Arc<dyn Fn(Option<i32>) + Send + Sync>;

struct ResumeState {
    resumable: HashSet<String>,
    adopted: HashMap<String, String>,
    pgids: HashSet<u32>,
    live: Option<Arc<TurnShared>>,
    unsettled: Option<Arc<TurnShared>>,
    exit_callbacks: Vec<ExitCallback>,
    #[cfg(windows)]
    jobs: HashMap<u32, Arc<JobHandle>>,
}

#[derive(Clone, Copy)]
struct ExitState {
    exited: bool,
    code: Option<i32>,
}

struct TurnShared {
    id: u64,
    pid: Option<u32>,
    cancelled: AtomicBool,
    exit_rx: watch::Receiver<ExitState>,
    #[cfg(windows)]
    job: Option<Arc<JobHandle>>,
}

#[cfg(windows)]
struct JobHandle(HANDLE);

#[cfg(windows)]
unsafe impl Send for JobHandle {}

#[cfg(windows)]
unsafe impl Sync for JobHandle {}

#[cfg(windows)]
impl Drop for JobHandle {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}

static NEXT_TURN_ID: AtomicU64 = AtomicU64::new(1);

pub async fn create_cli_resume_client(
    opts: CliResumeOptions,
) -> Result<Arc<CliResumeClient>, String> {
    let CliResumeOptions {
        adapter,
        cwd,
        lane_name,
        model,
        decide,
        hook_command,
        on_update,
        on_blocked,
    } = opts;
    let dialect: Arc<dyn CliDialect> = match adapter.dialect {
        Some(Dialect::Claude) => Arc::new(ClaudeDialect),
        Some(Dialect::Codex) => Arc::new(CodexDialect),
        None => {
            return Err(format!(
                "adapter {} has no cli-resume dialect",
                adapter.name
            ))
        }
    };
    let write_sandboxed = dialect.write_sandboxed();
    let wrapped_decide: GateDecide = Arc::new(move |req, ctx: &GateCtx| {
        let mut gated = ctx.clone();
        gated.write_sandboxed = write_sandboxed;
        decide(req, &gated)
    });
    let gate = Arc::new(start_policy_gate(wrapped_decide).await?);
    if let Err(error) = assert_hook_gate(&hook_command, &gate, &cwd, &lane_name).await {
        gate.close();
        return Err(error);
    }
    Ok(Arc::new(CliResumeClient {
        adapter,
        cwd,
        model,
        hook_command,
        dialect,
        gate,
        state: Arc::new(Mutex::new(ResumeState {
            resumable: HashSet::new(),
            adopted: HashMap::new(),
            pgids: HashSet::new(),
            live: None,
            unsettled: None,
            exit_callbacks: Vec::new(),
            #[cfg(windows)]
            jobs: HashMap::new(),
        })),
        on_update,
        on_blocked,
    }))
}

impl CliResumeClient {
    #[cfg(test)]
    #[cfg(unix)]
    pub fn tracked_pgids(&self) -> usize {
        lock_state(&self.state).pgids.len()
    }
}

impl AgentClient for CliResumeClient {
    fn new_session(&self, _cwd: &str) -> BoxFuture<Result<String, PromptError>> {
        let id = Uuid::new_v4().to_string();
        let id = match self.dialect.session_origin() {
            SessionOrigin::Sidekick => id,
            SessionOrigin::Harness => format!("pending-{id}"),
        };
        Box::pin(async move { Ok(id) })
    }

    fn load_session(&self, _cwd: &str, session_id: &str) -> BoxFuture<Result<(), PromptError>> {
        if !self.dialect.session_exists(session_id) {
            let dialect = match self.dialect.name() {
                Dialect::Claude => "claude",
                Dialect::Codex => "codex",
            };
            let message = format!("{dialect} session {session_id} has no session file");
            return Box::pin(async move { Err(PromptError::new(message)) });
        }
        lock_state(&self.state)
            .resumable
            .insert(session_id.to_owned());
        Box::pin(async move { Ok(()) })
    }

    fn prompt(&self, requested: &str, text: &str) -> BoxFuture<Result<PromptOutcome, PromptError>> {
        let (session_id, lost) = {
            let mut state = lock_state(&self.state);
            if state.live.is_some() {
                let message = format!("{} already has a turn in flight", self.adapter.name);
                return Box::pin(async move { Err(PromptError::new(message)) });
            }
            let dead: Vec<u32> = state
                .pgids
                .iter()
                .copied()
                .filter(|pgid| !group_alive_in_state(&state, *pgid))
                .collect();
            for pgid in dead {
                state.pgids.remove(&pgid);
                #[cfg(windows)]
                state.jobs.remove(&pgid);
            }
            let session_id = state
                .adopted
                .get(requested)
                .cloned()
                .unwrap_or_else(|| requested.to_owned());
            let lost =
                state.resumable.contains(&session_id) && !self.dialect.session_exists(&session_id);
            if lost {
                state.resumable.remove(&session_id);
            }
            (session_id, lost)
        };

        let (update_tx, update_rx) = mpsc::channel();
        let turn_state = self.dialect.open_turn(
            Arc::clone(&self.gate.record),
            Box::new(move |update: Value| {
                let _ = update_tx.send(update);
            }),
            &self.cwd,
        );
        let args = self.dialect.turn_args(&TurnArgsInput {
            adapter_args: &self.adapter.args,
            session_id: &session_id,
            resume: lock_state(&self.state).resumable.contains(&session_id),
            cwd: &self.cwd,
            model_flag: self.adapter.model_flag.as_deref().unwrap_or_default(),
            model: self.model.as_deref(),
            hook_command: &self.hook_command,
            claude: &self.adapter.claude,
        });
        let mut command = Command::new(&self.adapter.command);
        command
            .args(args)
            .current_dir(&self.cwd)
            .env("SIDEKICK_POLICY_SOCKET", &self.gate.socket_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        command.process_group(0);
        #[cfg(windows)]
        command.creation_flags(CREATE_NEW_PROCESS_GROUP);
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                let message = error.to_string();
                return Box::pin(async move { Err(PromptError::new(message)) });
            }
        };
        #[cfg(windows)]
        let job = match assign_child_to_job(&mut child) {
            Ok(job) => job,
            Err(message) => {
                let _ = child.start_kill();
                return Box::pin(async move { Err(PromptError::new(message)) });
            }
        };

        let pid = child.id();
        let (exit_tx, exit_rx) = watch::channel(ExitState {
            exited: false,
            code: None,
        });
        let turn = Arc::new(TurnShared {
            id: NEXT_TURN_ID.fetch_add(1, Ordering::SeqCst),
            pid,
            cancelled: AtomicBool::new(false),
            exit_rx,
            #[cfg(windows)]
            job,
        });
        {
            let mut state = lock_state(&self.state);
            state.live = Some(Arc::clone(&turn));
            state.unsettled = Some(Arc::clone(&turn));
            if let Some(pid) = pid {
                state.pgids.insert(pid);
                #[cfg(windows)]
                if let Some(job) = &turn.job {
                    state.jobs.insert(pid, Arc::clone(job));
                }
            }
        }

        if let Some(mut stdin) = child.stdin.take() {
            let text = text.to_owned();
            tokio::spawn(async move {
                let _ = stdin.write_all(text.as_bytes()).await;
                drop(stdin);
            });
        }

        let stdout = child.stdout.take().expect("stdout was piped");
        let stderr = child.stderr.take().expect("stderr was piped");
        let monitor_turn = Arc::clone(&turn);
        let monitor_state = Arc::clone(&self.state);
        tokio::spawn(async move {
            let status = child.wait().await;
            {
                let mut state = lock_state(&monitor_state);
                if state
                    .live
                    .as_ref()
                    .is_some_and(|live| live.id == monitor_turn.id)
                {
                    state.live = None;
                }
            }
            let _ = exit_tx.send(ExitState {
                exited: true,
                code: status.ok().and_then(|status| status.code()),
            });
        });

        let (result_tx, result_rx) = oneshot::channel();
        tokio::spawn(
            TurnRun {
                state: Arc::clone(&self.state),
                gate: Arc::clone(&self.gate),
                dialect: Arc::clone(&self.dialect),
                adapter_name: self.adapter.name.clone(),
                turn_state,
                update_rx,
                stdout,
                stderr,
                turn,
                requested_session_id: requested.to_owned(),
                session_id,
                lost,
                on_update: Arc::clone(&self.on_update),
                on_blocked: Arc::clone(&self.on_blocked),
                result_tx,
            }
            .run(),
        );

        let adapter_name = self.adapter.name.clone();
        Box::pin(async move {
            result_rx.await.unwrap_or_else(|_| {
                Err(PromptError::new(format!(
                    "{adapter_name} turn task ended without a result"
                )))
            })
        })
    }

    fn cancel(&self, _session_id: &str) -> BoxFuture<()> {
        let turn = {
            let state = lock_state(&self.state);
            state.live.clone().or_else(|| state.unsettled.clone())
        };
        Box::pin(async move {
            let Some(turn) = turn else {
                return;
            };
            turn.cancelled.store(true, Ordering::SeqCst);
            kill_tree(&turn, TERM_SIGNAL);
            if wait_for_group_exit(&turn, SIGKILL_GRACE).await {
                return;
            }
            kill_tree(&turn, KILL_SIGNAL);
            wait_for_group_exit(&turn, SIGKILL_GRACE).await;
        })
    }

    fn on_exit(&self, cb: OnExit) {
        let cb: ExitCallback = Arc::new(move |code: Option<i32>| cb(code));
        lock_state(&self.state).exit_callbacks.push(cb);
    }

    fn close(&self) -> BoxFuture<()> {
        let state = Arc::clone(&self.state);
        let gate = Arc::clone(&self.gate);
        Box::pin(async move {
            close_state(&state, &gate).await;
        })
    }
}

struct TurnRun {
    state: Arc<Mutex<ResumeState>>,
    gate: Arc<PolicyGate>,
    dialect: Arc<dyn CliDialect>,
    adapter_name: String,
    turn_state: Box<dyn DialectTurn>,
    update_rx: mpsc::Receiver<Value>,
    stdout: ChildStdout,
    stderr: ChildStderr,
    turn: Arc<TurnShared>,
    requested_session_id: String,
    session_id: String,
    lost: bool,
    on_update: OnUpdate,
    on_blocked: OnBlocked,
    result_tx: oneshot::Sender<Result<PromptOutcome, PromptError>>,
}

impl TurnRun {
    async fn run(self) {
        let Self {
            state,
            gate,
            dialect,
            adapter_name,
            mut turn_state,
            update_rx,
            stdout,
            mut stderr,
            turn,
            requested_session_id,
            session_id,
            lost,
            on_update,
            on_blocked,
            result_tx,
        } = self;
        let stderr_task = tokio::spawn(async move {
            let mut tail = String::new();
            let mut buffer = [0_u8; 1024];
            loop {
                match stderr.read(&mut buffer).await {
                    Ok(0) => break,
                    Ok(read) => {
                        tail.push_str(&String::from_utf8_lossy(&buffer[..read]));
                        tail = tail_chars(&tail, 4_000);
                    }
                    Err(_) => break,
                }
            }
            tail
        });

        let mut lines = BufReader::new(stdout).lines();
        let mut result_tx = Some(result_tx);
        let mut settled = false;
        loop {
            let line = match lines.next_line().await {
                Ok(Some(line)) => line,
                Ok(None) => break,
                Err(error) => {
                    if !settled {
                        fail_now(&state, &turn, &mut result_tx, error.to_string());
                    }
                    break;
                }
            };
            if settled || line.trim().is_empty() {
                continue;
            }
            let event = match serde_json::from_str::<Value>(&line) {
                Ok(event) => event,
                Err(_) => {
                    let shown: String = line.chars().take(160).collect();
                    settled = true;
                    fail_now(
                        &state,
                        &turn,
                        &mut result_tx,
                        format!("{adapter_name} emitted a non-JSON line: {shown}"),
                    );
                    continue;
                }
            };
            let feed_result = turn_state.feed(&event);
            let mut ungated = None;
            while let Ok(update) = update_rx.try_recv() {
                if let Some(id) = turn_state.ungated(&update) {
                    if ungated.is_none() {
                        ungated = Some(id);
                    }
                } else {
                    (on_update)(update);
                }
            }
            if let Err(message) = feed_result {
                settled = true;
                fail_now(&state, &turn, &mut result_tx, message);
                if turn_state.mcp_violation().is_some() {
                    close_lane_later(Arc::clone(&state), Arc::clone(&gate));
                }
                continue;
            }
            if let Some(id) = ungated {
                settled = true;
                fail_now(
                    &state,
                    &turn,
                    &mut result_tx,
                    format!(
                        "{adapter_name} ran tool call {id} without a policy decision; the lane is closed"
                    ),
                );
                close_lane_later(Arc::clone(&state), Arc::clone(&gate));
                continue;
            }
            remember_session(&state, turn_state.as_ref(), &requested_session_id);
        }

        let stderr_tail = stderr_task.await.unwrap_or_default();
        let exit = wait_until_exited(&turn).await;
        {
            let mut shared = lock_state(&state);
            if shared.live.as_ref().is_some_and(|live| live.id == turn.id) {
                shared.live = None;
            }
            if shared
                .unsettled
                .as_ref()
                .is_some_and(|unsettled| unsettled.id == turn.id)
            {
                shared.unsettled = None;
            }
            if let Some(pid) = turn.pid {
                if !group_alive_in_state(&shared, pid) {
                    shared.pgids.remove(&pid);
                    #[cfg(windows)]
                    shared.jobs.remove(&pid);
                }
            }
        }
        remember_session(&state, turn_state.as_ref(), &requested_session_id);
        let Some(result_tx) = result_tx.take() else {
            return;
        };
        if turn.cancelled.load(Ordering::SeqCst) {
            let _ = result_tx.send(Ok(PromptOutcome {
                stop_reason: "cancelled".to_owned(),
                ..PromptOutcome::default()
            }));
            return;
        }
        let result = turn_state.result();
        let Some(result) = result else {
            turn_state.report_denials(&mut |entry| (on_blocked)(entry));
            let tail = stderr_tail.trim();
            let detail = if tail.is_empty() {
                String::new()
            } else {
                format!(": {}", tail_chars(tail, 300))
            };
            let code = exit
                .code
                .map(|code| code.to_string())
                .unwrap_or_else(|| "null".to_owned());
            let message =
                format!("{adapter_name} exited (code {code}) without a result event{detail}");
            let _ = result_tx.send(Err(PromptError {
                message,
                rate_limited: turn_state.rate_limited(),
                unguarded: false,
            }));
            return;
        };
        turn_state.report_denials(&mut |entry| (on_blocked)(entry));
        if result.is_error {
            let _ = result_tx.send(Err(PromptError {
                message: result
                    .error_text
                    .clone()
                    .unwrap_or_else(|| "claude result is_error".to_owned()),
                rate_limited: turn_state.rate_limited(),
                unguarded: false,
            }));
            return;
        }
        let budget = safe_budget(
            &dialect,
            turn_state
                .seen_session_id()
                .as_deref()
                .unwrap_or(&session_id),
        );
        let _ = result_tx.send(Ok(PromptOutcome {
            stop_reason: result.stop_reason.clone(),
            usage: usage_with_budget(result.usage.as_ref(), budget),
            session_id: result.session_id.clone(),
            rate_limited: turn_state.rate_limited(),
            error_text: result.error_text.clone(),
            context_lost: lost,
        }));
    }
}

fn fail_now(
    state: &Arc<Mutex<ResumeState>>,
    turn: &Arc<TurnShared>,
    result_tx: &mut Option<oneshot::Sender<Result<PromptOutcome, PromptError>>>,
    message: String,
) {
    {
        let mut shared = lock_state(state);
        if shared.live.as_ref().is_some_and(|live| live.id == turn.id) {
            shared.live = None;
        }
    }
    kill_tree(turn, KILL_SIGNAL);
    if let Some(result_tx) = result_tx.take() {
        let _ = result_tx.send(Err(PromptError::new(message)));
    }
}

fn lock_state(state: &Arc<Mutex<ResumeState>>) -> MutexGuard<'_, ResumeState> {
    state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn remember_session(
    state: &Arc<Mutex<ResumeState>>,
    turn_state: &dyn DialectTurn,
    requested: &str,
) {
    let Some(seen) = turn_state.seen_session_id() else {
        return;
    };
    let mut state = lock_state(state);
    state.resumable.insert(seen.clone());
    if seen != requested {
        state.adopted.insert(requested.to_owned(), seen);
    }
}

fn close_lane_later(state: Arc<Mutex<ResumeState>>, gate: Arc<PolicyGate>) {
    tokio::spawn(async move {
        tokio::task::yield_now().await;
        let callbacks = lock_state(&state).exit_callbacks.clone();
        for cb in callbacks {
            cb(None);
        }
        close_state(&state, &gate).await;
    });
}

async fn close_state(state: &Arc<Mutex<ResumeState>>, gate: &Arc<PolicyGate>) {
    let turn = lock_state(state).live.clone();
    if let Some(turn) = turn {
        kill_tree(&turn, KILL_SIGNAL);
        wait_for_exit(&turn, SIGKILL_GRACE).await;
    }
    #[cfg(unix)]
    {
        let pgids: Vec<u32> = lock_state(state).pgids.iter().copied().collect();
        for pgid in pgids {
            if !group_alive(pgid) {
                continue;
            }
            unsafe {
                libc::kill(-(pgid as i32), libc::SIGKILL);
            }
        }
    }
    #[cfg(windows)]
    {
        let jobs: Vec<Arc<JobHandle>> = lock_state(state).jobs.values().cloned().collect();
        for job in jobs {
            if job_alive(&job) {
                unsafe {
                    TerminateJobObject(job.0, 1);
                }
            }
        }
    }
    {
        let mut state = lock_state(state);
        state.pgids.clear();
        #[cfg(windows)]
        state.jobs.clear();
    }
    gate.close();
}

fn kill_tree(turn: &Arc<TurnShared>, signal: i32) {
    #[cfg(unix)]
    {
        if let Some(pid) = turn.pid {
            let pid = pid as i32;
            unsafe {
                if libc::kill(-pid, signal) == 0 {
                    return;
                }
                libc::kill(pid, signal);
            }
        }
    }
    #[cfg(windows)]
    {
        let _ = signal;
        if let Some(job) = &turn.job {
            unsafe {
                TerminateJobObject(job.0, 1);
            }
        }
    }
}

#[cfg(unix)]
fn group_alive(pgid: u32) -> bool {
    unsafe { libc::kill(-(pgid as i32), 0) == 0 }
}

fn group_alive_in_state(state: &ResumeState, pgid: u32) -> bool {
    #[cfg(unix)]
    {
        let _ = state;
        group_alive(pgid)
    }
    #[cfg(windows)]
    {
        state.jobs.get(&pgid).is_some_and(|job| job_alive(job))
    }
}

fn turn_group_alive(turn: &Arc<TurnShared>) -> bool {
    let Some(pid) = turn.pid else {
        return false;
    };
    #[cfg(unix)]
    {
        group_alive(pid)
    }
    #[cfg(windows)]
    {
        let _ = pid;
        turn.job.as_ref().is_some_and(|job| job_alive(job))
    }
}

async fn wait_until_exited(turn: &Arc<TurnShared>) -> ExitState {
    let mut rx = turn.exit_rx.clone();
    loop {
        let state = *rx.borrow();
        if state.exited {
            return state;
        }
        if rx.changed().await.is_err() {
            return ExitState {
                exited: true,
                code: None,
            };
        }
    }
}

async fn wait_for_exit(turn: &Arc<TurnShared>, timeout_duration: Duration) -> bool {
    if turn.exit_rx.borrow().exited {
        return true;
    }
    timeout(timeout_duration, wait_until_exited(turn))
        .await
        .is_ok()
}

async fn wait_for_group_exit(turn: &Arc<TurnShared>, timeout_duration: Duration) -> bool {
    let deadline = Instant::now() + timeout_duration;
    if !wait_for_exit(turn, timeout_duration).await {
        return false;
    }
    while turn_group_alive(turn) {
        if Instant::now() >= deadline {
            return false;
        }
        sleep(GROUP_POLL).await;
    }
    true
}

#[cfg(windows)]
fn assign_child_to_job(
    child: &mut tokio::process::Child,
) -> Result<Option<Arc<JobHandle>>, String> {
    let Some(raw_handle) = child.raw_handle() else {
        return Ok(None);
    };
    let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if job.is_null() {
        return Err("CreateJobObjectW failed".to_owned());
    }
    if unsafe { AssignProcessToJobObject(job, raw_handle as HANDLE) } == 0 {
        unsafe {
            CloseHandle(job);
        }
        return Err("AssignProcessToJobObject failed".to_owned());
    }
    Ok(Some(Arc::new(JobHandle(job))))
}

#[cfg(windows)]
fn job_alive(job: &JobHandle) -> bool {
    let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
    let ok = unsafe {
        QueryInformationJobObject(
            job.0,
            JobObjectBasicAccountingInformation,
            &mut info as *mut _ as *mut c_void,
            std::mem::size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
            std::ptr::null_mut(),
        )
    };
    ok != 0 && info.ActiveProcesses > 0
}

fn safe_budget(dialect: &Arc<dyn CliDialect>, session_id: &str) -> Map<String, Value> {
    catch_unwind(AssertUnwindSafe(|| dialect.budget(session_id))).unwrap_or_default()
}

fn usage_with_budget(
    usage: Option<&TokenUsage>,
    budget: Map<String, Value>,
) -> Option<Map<String, Value>> {
    if usage.is_none() && budget.is_empty() {
        return None;
    }
    let mut merged = usage
        .and_then(|usage| serde_json::to_value(usage).ok())
        .and_then(|usage| usage.as_object().cloned())
        .unwrap_or_default();
    for (key, value) in budget {
        merged.insert(key, value);
    }
    Some(merged)
}

fn tail_chars(text: &str, count: usize) -> String {
    let length = text.chars().count();
    text.chars().skip(length.saturating_sub(count)).collect()
}
