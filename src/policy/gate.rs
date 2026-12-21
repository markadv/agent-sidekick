use crate::cli::claude_tools::claude_permission_request;
use crate::daemon::listen;
use crate::types::{
    BlockSeverity, PermissionDecision, PermissionOutcome, PermissionRequest,
    PermissionTool,
};
use crate::util::{error_message, is_record};
use indexmap::IndexSet;
#[cfg(not(windows))]
use interprocess::local_socket::GenericFilePath;
#[cfg(windows)]
use interprocess::local_socket::GenericNamespaced;
use interprocess::local_socket::tokio::{prelude::*, Stream};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::task::JoinHandle;

const POLICY_DIR_PREFIX: &str = "agent-sidekick-policy-";
const SOCKET_BASENAME: &str = "policy.sock";
const SOCKET_PATH_MAX_BYTES: usize = 100;
const POLICY_REQUEST_MAX_BYTES: u32 = 1024 * 1024;
const HOOK_TIMEOUT: Duration = Duration::from_millis(10_000);

pub type GateDecide = Arc<dyn Fn(&PermissionRequest, &GateCtx) -> PermissionDecision + Send + Sync>;

#[derive(Debug, Clone)]
pub struct GateCtx {
    pub socket_dir: String,
    pub self_test: bool,
    pub write_sandboxed: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct GateDenial {
    pub tool_name: String,
    pub tool_input: Value,
    pub reason: String,
    pub severity: Option<BlockSeverity>,
    pub cwd: Option<String>,
}

#[derive(Debug, Default)]
pub struct GateRecord {
    pub approved: IndexSet<String>,
    pub approved_kinds: HashMap<String, usize>,
    pub approved_patch_paths: Vec<String>,
    pub denials: Vec<GateDenial>,
}

pub struct PolicyGate {
    pub dir: String,
    pub socket_path: String,
    pub record: Arc<Mutex<GateRecord>>,
    accept_task: JoinHandle<()>,
    closed: AtomicBool,
}

impl PolicyGate {
    #[cfg(test)]
    pub fn approved_ids(&self) -> Vec<String> {
        lock_record(&self.record).approved.iter().cloned().collect()
    }

    #[cfg(test)]
    pub fn approved_kind_count(&self, kind: &str) -> usize {
        lock_record(&self.record)
            .approved_kinds
            .get(kind)
            .copied()
            .unwrap_or(0)
    }

    #[cfg(test)]
    pub fn approved_patch_paths(&self) -> Vec<String> {
        lock_record(&self.record).approved_patch_paths.clone()
    }

    #[cfg(test)]
    pub fn denials(&self) -> Vec<GateDenial> {
        lock_record(&self.record).denials.clone()
    }

    pub fn close(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        self.accept_task.abort();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

pub(crate) fn lock_record(record: &Arc<Mutex<GateRecord>>) -> MutexGuard<'_, GateRecord> {
    record.lock().unwrap_or_else(|poison| poison.into_inner())
}

fn socket_dir_bases() -> Vec<String> {
    if let Ok(override_base) = std::env::var("AGENT_SIDEKICK_POLICY_DIR") {
        return vec![override_base];
    }
    let bases = vec![std::env::temp_dir().to_string_lossy().into_owned()];
    #[cfg(not(windows))]
    let mut bases = bases;
    #[cfg(not(windows))]
    bases.push("/tmp".to_owned());
    bases
}

fn socket_path_bytes(base: &str) -> usize {
    Path::new(base)
        .join(format!("{POLICY_DIR_PREFIX}XXXXXX"))
        .join(SOCKET_BASENAME)
        .to_string_lossy()
        .len()
}

fn make_policy_dir() -> Result<String, String> {
    let mut rejections = Vec::new();
    for base in socket_dir_bases() {
        let bytes = socket_path_bytes(&base);
        if bytes > SOCKET_PATH_MAX_BYTES {
            rejections.push(format!("{base} (socket path {bytes} bytes)"));
            continue;
        }
        let dir = create_policy_dir(&base)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).map_err(error_message)?;
            let mode = fs::metadata(&dir)
                .map_err(error_message)?
                .permissions()
                .mode()
                & 0o777;
            if mode != 0o700 {
                let _ = fs::remove_dir_all(&dir);
                return Err(format!("policy socket dir {dir} did not hold mode 0700"));
            }
        }
        return Ok(dir);
    }
    Err(format!(
        "cannot open a claude lane: every policy socket base overflows the {SOCKET_PATH_MAX_BYTES}-byte socket path limit: {}",
        rejections.join("; ")
    ))
}

static POLICY_DIR_COUNTER: AtomicU32 = AtomicU32::new(0);

fn create_policy_dir(base: &str) -> Result<String, String> {
    for _ in 0..100 {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let mixed = nanos as u64
            ^ ((nanos >> 64) as u64)
            ^ ((std::process::id() as u64) << 8)
            ^ POLICY_DIR_COUNTER.fetch_add(1, Ordering::Relaxed) as u64;
        let suffix = format!("{:06x}", mixed & 0x00ff_ffff);
        let candidate = Path::new(base).join(format!("{POLICY_DIR_PREFIX}{suffix}"));
        match fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate.to_string_lossy().into_owned()),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(error_message(err)),
        }
    }
    Err("could not create a unique policy socket directory".to_owned())
}

// The policy decision lives in the sidekick process on a private socket. The
// agent runs as the same uid, so a script it writes could still reach the
// socket — the same exposure as a scripted bypass on agent lanes. What it
// cannot do is edit or delete the deciding code, since none of it is on disk.
pub async fn start_policy_gate(decide: GateDecide) -> Result<PolicyGate, String> {
    let dir = make_policy_dir()?;
    #[cfg(not(windows))]
    let socket_path = Path::new(&dir)
        .join(SOCKET_BASENAME)
        .to_string_lossy()
        .into_owned();
    #[cfg(windows)]
    let socket_path = Path::new(&dir)
        .file_name()
        .expect("policy dir has a basename")
        .to_string_lossy()
        .into_owned();

    #[cfg(not(windows))]
    let name = socket_path.as_str().to_fs_name::<GenericFilePath>();
    #[cfg(windows)]
    let name = socket_path.as_str().to_ns_name::<GenericNamespaced>();
    let name = match name {
        Ok(name) => name,
        Err(err) => {
            let _ = fs::remove_dir_all(&dir);
            return Err(error_message(err));
        }
    };
    let listener = match listen(name) {
        Ok(listener) => listener,
        Err(err) => {
            let _ = fs::remove_dir_all(&dir);
            if err.kind() == io::ErrorKind::InvalidInput {
                return Err(format!(
                    "policy socket listen failed on {socket_path} ({} bytes)",
                    socket_path.len()
                ));
            }
            return Err(error_message(err));
        }
    };

    let record = Arc::new(Mutex::new(GateRecord::default()));
    let accept_record = Arc::clone(&record);
    let accept_dir = dir.clone();
    let accept_socket_path = socket_path.clone();
    let accept_task = tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok(stream) => {
                    let connection_decide = Arc::clone(&decide);
                    let connection_dir = accept_dir.clone();
                    let connection_record = Arc::clone(&accept_record);
                    tokio::spawn(async move {
                        answer_policy(stream, connection_decide, connection_dir, connection_record)
                            .await;
                    });
                }
                Err(err) => {
                    eprintln!(
                        "agent-sidekick: policy socket {accept_socket_path} failed after listen: {}",
                        error_message(err)
                    );
                }
            }
        }
    });

    Ok(PolicyGate {
        dir,
        socket_path,
        record,
        accept_task,
        closed: AtomicBool::new(false),
    })
}

#[derive(Default)]
struct PendingUpdate {
    approved_id: Option<String>,
    approved_kind: Option<String>,
    approved_paths: Option<Vec<String>>,
    denial: Option<GateDenial>,
}

// The hook frames its stdin; the reply is always one verdict line —
// the hook approves only on an explicit "allow", so a sidekick that dies
// mid-flight can never fail open. Malformed input fails closed the same way.
async fn answer_policy(
    stream: Stream,
    decide: GateDecide,
    dir: String,
    record: Arc<Mutex<GateRecord>>,
) {
    let mut length_bytes = [0; 4];
    let mut reader = &stream;
    if reader.read_exact(&mut length_bytes).await.is_err() {
        return;
    }
    let length = u32::from_be_bytes(length_bytes);
    let input = if length > POLICY_REQUEST_MAX_BYTES {
        Err(format!(
            "policy request length {length} exceeds the {POLICY_REQUEST_MAX_BYTES}-byte limit"
        ))
    } else {
        let mut input_bytes = vec![0; length as usize];
        if reader.read_exact(&mut input_bytes).await.is_err() {
            return;
        }
        Ok(input_bytes)
    };
    let failed = |message: String| {
        let reason = format!("policy gate failed: {message}");
        (
            verdict_json("deny", Some(&reason)),
            PendingUpdate::default(),
        )
    };
    let input = input.and_then(|input_bytes| {
        serde_json::from_slice::<Value>(&input_bytes).map_err(error_message)
    });
    let (reply, update) = match input {
        Err(message) => failed(message),
        Ok(input) => {
            let tool_name = input
                .get("tool_name")
                .and_then(Value::as_str)
                .filter(|_| is_record(&input));
            match tool_name {
                None => failed("hook input carried no tool_name".to_owned()),
                Some(tool_name) => {
                let tool_name = tool_name.to_owned();
                let tool_input = input.get("tool_input").cloned().unwrap_or(Value::Null);
                let cwd = input.get("cwd").and_then(Value::as_str).map(str::to_owned);
                let request = claude_permission_request(&tool_name, &tool_input, cwd.as_deref());
                let self_test =
                    input.get("session_id").and_then(Value::as_str) == Some("hook-self-test");
                let decision = decide(
                    &request,
                    &GateCtx {
                        socket_dir: dir,
                        self_test,
                        write_sandboxed: false,
                    },
                );
                match decision.outcome {
                    PermissionOutcome::Approve => {
                        let approved_id = input
                            .get("tool_use_id")
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                        let approved_kind = (!self_test).then(|| request.kind.as_str().to_owned());
                        let approved_paths = (!self_test
                            && request.tool == Some(PermissionTool::ApplyPatch))
                        .then(|| request.paths.clone().unwrap_or_default());
                        (
                            verdict_json("allow", None),
                            PendingUpdate {
                                approved_id,
                                approved_kind,
                                approved_paths,
                                denial: None,
                            },
                        )
                    }
                    PermissionOutcome::Deny => {
                        let denial = (!self_test).then(|| GateDenial {
                            tool_name,
                            tool_input,
                            reason: decision.reason.clone(),
                            severity: decision.severity,
                            cwd,
                        });
                        (
                            verdict_json("deny", Some(&decision.reason)),
                            PendingUpdate {
                                approved_id: None,
                                approved_kind: None,
                                approved_paths: None,
                                denial,
                            },
                        )
                    }
                }
                }
            }
        }
    };

    let mut writer = &stream;
    if writer.write_all(reply.as_bytes()).await.is_err() {
        return;
    }
    {
        let mut record = lock_record(&record);
        if let Some(approved_id) = update.approved_id {
            record.approved.insert(approved_id);
        }
        if let Some(approved_kind) = update.approved_kind {
            *record.approved_kinds.entry(approved_kind).or_insert(0) += 1;
        }
        if let Some(approved_paths) = update.approved_paths {
            record.approved_patch_paths.extend(approved_paths);
        }
        if let Some(denial) = update.denial {
            record.denials.push(denial);
        }
    }
    let _ = writer.shutdown().await;
    drop(stream);
}

fn verdict_json(decision: &str, reason: Option<&str>) -> String {
    let mut hook = Map::new();
    hook.insert(
        "hookEventName".to_owned(),
        Value::String("PreToolUse".to_owned()),
    );
    hook.insert(
        "permissionDecision".to_owned(),
        Value::String(decision.to_owned()),
    );
    if let Some(reason) = reason {
        hook.insert(
            "permissionDecisionReason".to_owned(),
            Value::String(reason.to_owned()),
        );
    }
    let mut outer = Map::new();
    outer.insert("hookSpecificOutput".to_owned(), Value::Object(hook));
    let mut verdict = Value::Object(outer).to_string();
    verdict.push('\n');
    verdict
}

// `|| exit 2`: a missing binary or a failing hook fails closed, never open.
pub fn hook_command_line() -> String {
    let exe = hook_executable().to_string_lossy().into_owned();
    let exe = serde_json::to_string(&exe).expect("serializing an executable path cannot fail");
    format!("{exe} policy-hook || exit 2")
}

#[cfg(not(test))]
fn hook_executable() -> std::path::PathBuf {
    std::env::current_exe().expect("current executable path is available")
}

// The test binary has no policy-hook subcommand: point lanes at the built agent-sidekick.
#[cfg(test)]
fn hook_executable() -> std::path::PathBuf {
    crate::cli::resume_test_support::bin("agent-sidekick")
}

// The lane is only as safe as the hook; prove through the real socket that a
// synthetic push is denied AND an ordinary command is approved — a hook that
// denied everything would pass the push check while making the lane useless.
pub async fn assert_hook_gate(
    command: &str,
    gate: &PolicyGate,
    cwd: &str,
    lane_name: &str,
) -> Result<(), String> {
    let payload = |command_text: &str| {
        json!({
            "tool_name": "Bash",
            "tool_input": { "command": command_text },
            "permission_mode": "bypassPermissions",
            "cwd": cwd,
            "session_id": "hook-self-test",
        })
    };
    let push = run_hook_command(command, gate, cwd, payload("git push origin main")).await;
    if !push.denied {
        return Err(format!(
            "policy hook self-test failed on lane '{lane_name}': a synthetic git push was not denied (exit {}, stderr: {})",
            exit_code_text(push.code),
            first_200_chars(&push.stderr)
        ));
    }
    let ls = run_hook_command(command, gate, cwd, payload("ls")).await;
    if ls.denied || ls.code != Some(0) {
        return Err(format!(
            "policy hook self-test failed on lane '{lane_name}': a synthetic ls was not approved (exit {}, stderr: {})",
            exit_code_text(ls.code),
            first_200_chars(&ls.stderr)
        ));
    }
    Ok(())
}

struct HookRun {
    code: Option<i32>,
    stderr: String,
    denied: bool,
}

async fn run_hook_command(command: &str, gate: &PolicyGate, cwd: &str, payload: Value) -> HookRun {
    #[cfg(not(windows))]
    let (shell, flag) = ("sh", "-c");
    #[cfg(windows)]
    let (shell, flag) = ("cmd", "/C");
    let mut child_command = Command::new(shell);
    child_command.arg(flag);
    #[cfg(not(windows))]
    child_command.arg(command);
    #[cfg(windows)]
    std::os::windows::process::CommandExt::raw_arg(child_command.as_std_mut(), command);
    let spawned = child_command
        .current_dir(cwd)
        .env("SIDEKICK_POLICY_SOCKET", &gate.socket_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let mut child = match spawned {
        Ok(child) => child,
        Err(err) => {
            return HookRun {
                code: None,
                stderr: error_message(err),
                denied: false,
            };
        }
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(payload.to_string().as_bytes()).await;
    }
    let mut stdout_pipe = child.stdout.take().expect("stdout was piped");
    let stdout_task = tokio::spawn(async move {
        let mut bytes = Vec::new();
        let _ = stdout_pipe.read_to_end(&mut bytes).await;
        bytes
    });
    let mut stderr_pipe = child.stderr.take().expect("stderr was piped");
    let stderr_task = tokio::spawn(async move {
        let mut bytes = Vec::new();
        let _ = stderr_pipe.read_to_end(&mut bytes).await;
        bytes
    });

    let (code, timed_out, wait_error) = match tokio::time::timeout(HOOK_TIMEOUT, child.wait()).await
    {
        Ok(Ok(status)) => (status.code(), false, None),
        Ok(Err(err)) => (None, false, Some(error_message(err))),
        Err(_) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            (None, true, None)
        }
    };
    let stdout = String::from_utf8_lossy(&stdout_task.await.unwrap_or_default()).into_owned();
    let mut stderr = String::from_utf8_lossy(&stderr_task.await.unwrap_or_default()).into_owned();
    if timed_out {
        stderr.push_str("hook timed out");
    }
    if let Some(error) = wait_error {
        stderr.push_str(&error);
    }
    let json_denied = serde_json::from_str::<Value>(&stdout)
        .ok()
        .and_then(|verdict| {
            verdict
                .get("hookSpecificOutput")
                .and_then(|hook| hook.get("permissionDecision"))
                .and_then(Value::as_str)
                .map(|decision| decision == "deny")
        })
        .unwrap_or(false);
    HookRun {
        code,
        stderr,
        denied: code == Some(2) || json_denied,
    }
}

fn exit_code_text(code: Option<i32>) -> String {
    code.map(|code| code.to_string())
        .unwrap_or_else(|| "null".to_owned())
}

fn first_200_chars(text: &str) -> String {
    text.chars().take(200).collect()
}

pub fn hook_settings(command: &str) -> String {
    json!({
        "disableAllHooks": false,
        // The user's output style is for replies to a person, not to an orchestrator.
        "outputStyle": "default",
        "hooks": {
            "PreToolUse": [{
                "matcher": "*",
                "hooks": [{ "type": "command", "command": command, "timeout": 15 }],
            }],
        },
    })
    .to_string()
}

#[cfg(all(test, windows))]
#[path = "../../tests/support/pipe_access.rs"]
mod pipe_access;

#[cfg(test)]
mod tests {
    use super::{start_policy_gate, GateCtx, GateDecide, GateDenial, PolicyGate};
    use crate::apply_patch::apply_patch_paths;
    use crate::cli::claude_tools::claude_permission_request;
    use crate::policy::{decide_permission, PolicyContext};
    use crate::types::{BlockSeverity, PermissionDecision, PermissionOutcome, PermissionRequest};
    use interprocess::local_socket::tokio::prelude::*;
    #[cfg(not(windows))]
    use interprocess::local_socket::GenericFilePath;
    #[cfg(windows)]
    use interprocess::local_socket::GenericNamespaced;
    use serde_json::{json, Value};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    async fn env_guard() -> tokio::sync::MutexGuard<'static, ()> {
        ENV_LOCK.lock().await
    }

    fn patch(lines: &[&str]) -> String {
        let mut text = String::from("*** Begin Patch\n");
        for line in lines {
            text.push_str(line);
            text.push('\n');
        }
        text.push_str("*** End Patch\n");
        text
    }

    fn test_cwd() -> String {
        std::env::home_dir()
            .unwrap_or_default()
            .join("acme-example")
            .join("repo")
            .to_string_lossy()
            .into_owned()
    }

    fn policy_ctx(cwd: &str) -> PolicyContext<'_> {
        PolicyContext {
            extra_deny: &[],
            workspace_root: Some(cwd),
            socket_dir: None,
            write_sandboxed: false,
        }
    }

    fn decide(text: &str) -> PermissionDecision {
        let cwd = test_cwd();
        let request =
            claude_permission_request("apply_patch", &json!({ "command": text }), Some(&cwd));
        decide_permission(&request, &policy_ctx(&cwd))
    }

    fn push_decide() -> GateDecide {
        Arc::new(|req: &PermissionRequest, _ctx: &GateCtx| {
            if req
                .command
                .as_deref()
                .is_some_and(|command| command.contains("push"))
            {
                PermissionDecision {
                    outcome: PermissionOutcome::Deny,
                    reason: "command is a git push".to_owned(),
                    severity: Some(BlockSeverity::Hard),
                }
            } else {
                PermissionDecision {
                    outcome: PermissionOutcome::Approve,
                    reason: "ok".to_owned(),
                    severity: None,
                }
            }
        })
    }

    fn policy_decide() -> GateDecide {
        let cwd = test_cwd();
        Arc::new(move |req: &PermissionRequest, _ctx: &GateCtx| {
            decide_permission(req, &policy_ctx(&cwd))
        })
    }

    async fn open_gate() -> PolicyGate {
        start_policy_gate(push_decide())
            .await
            .expect("policy gate opens")
    }

    async fn send_payload(socket_path: &str, payload: &[u8]) -> String {
        #[cfg(not(windows))]
        let name = socket_path
            .to_fs_name::<GenericFilePath>()
            .expect("socket path converts");
        #[cfg(windows)]
        let name = socket_path
            .to_ns_name::<GenericNamespaced>()
            .expect("socket path converts");
        let stream = LocalSocketStream::connect(name)
            .await
            .expect("client connects to the policy socket");
        let mut writer = &stream;
        writer
            .write_all(&(payload.len() as u32).to_be_bytes())
            .await
            .expect("length prefix writes");
        writer.write_all(payload).await.expect("payload writes");
        let mut reply = Vec::new();
        let mut reader = &stream;
        reader
            .read_to_end(&mut reply)
            .await
            .expect("reply reads to EOF");
        String::from_utf8(reply).expect("reply is UTF-8")
    }

    async fn send_json(socket_path: &str, payload: Value) -> String {
        send_payload(
            socket_path,
            &serde_json::to_vec(&payload).expect("payload serializes"),
        )
        .await
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn the_policy_pipe_admits_only_the_first_instance_and_the_current_user() {
        let _guard = env_guard().await;
        let gate = open_gate().await;
        super::pipe_access::assert_pipe_admits_only_current_user(&gate.socket_path);
        gate.close();
    }

    #[tokio::test]
    async fn a_length_prefixed_request_gets_a_reply_without_closing_the_write_side() {
        let _guard = env_guard().await;
        let gate = open_gate().await;
        let payload = serde_json::to_vec(&json!({
            "tool_name": "Bash",
            "tool_input": { "command": "ls" },
        }))
        .expect("payload serializes");
        #[cfg(not(windows))]
        let name = gate
            .socket_path
            .as_str()
            .to_fs_name::<GenericFilePath>()
            .expect("socket path converts");
        #[cfg(windows)]
        let name = gate
            .socket_path
            .as_str()
            .to_ns_name::<GenericNamespaced>()
            .expect("socket path converts");
        let stream = LocalSocketStream::connect(name)
            .await
            .expect("client connects to the policy socket");
        let mut writer = &stream;
        writer
            .write_all(&(payload.len() as u32).to_be_bytes())
            .await
            .expect("length prefix writes");
        writer.write_all(&payload).await.expect("payload writes");
        let mut reader = &stream;
        let mut reply = Vec::new();
        let read = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            reader.read_to_end(&mut reply),
        )
        .await;
        gate.close();
        let read = read.expect("reply arrives without the client closing its write side");
        read.expect("reply reads to EOF");
        let verdict: Value = serde_json::from_slice(&reply).expect("verdict parses");
        assert_eq!(
            verdict
                .get("hookSpecificOutput")
                .and_then(|hook| hook.get("permissionDecision"))
                .and_then(Value::as_str),
            Some("allow")
        );
    }

    #[tokio::test]
    async fn an_approved_bash_counts_one_execute_approval() {
        let _guard = env_guard().await;
        let gate = open_gate().await;
        send_json(
            &gate.socket_path,
            json!({ "tool_name": "Bash", "tool_input": { "command": "ls" }, "tool_use_id": "exec-1" }),
        )
        .await;
        gate.close();
        assert_eq!(gate.approved_kind_count("execute"), 1);
        assert!(gate.denials().is_empty());
    }

    #[tokio::test]
    async fn a_denied_bash_counts_no_approval_and_records_the_denial() {
        let _guard = env_guard().await;
        let gate = open_gate().await;
        send_json(
            &gate.socket_path,
            json!({ "tool_name": "Bash", "tool_input": { "command": "git push origin main" }, "tool_use_id": "exec-2" }),
        )
        .await;
        gate.close();
        assert_eq!(gate.approved_kind_count("execute"), 0);
        assert_eq!(
            gate.denials(),
            vec![GateDenial {
                tool_name: "Bash".to_owned(),
                tool_input: json!({ "command": "git push origin main" }),
                reason: "command is a git push".to_owned(),
                severity: Some(BlockSeverity::Hard),
                cwd: None,
            }]
        );
    }

    #[tokio::test]
    async fn the_lane_open_self_test_is_not_counted() {
        let _guard = env_guard().await;
        let gate = open_gate().await;
        send_json(
            &gate.socket_path,
            json!({ "tool_name": "Bash", "tool_input": { "command": "ls" }, "session_id": "hook-self-test" }),
        )
        .await;
        gate.close();
        assert_eq!(gate.approved_kind_count("execute"), 0);
    }

    #[test]
    fn reads_add_update_move_and_delete_headers() {
        let text = patch(&[
            "*** Add File: a.md",
            "+x",
            "*** Update File: b.md",
            "*** Move to: c.md",
            "@@",
            "-y",
            "+z",
            "*** Delete File: d.md",
        ]);
        assert_eq!(
            apply_patch_paths(&text),
            vec!["a.md", "b.md", "c.md", "d.md"]
        );
    }

    #[test]
    fn an_allowed_path_is_approved_even_when_the_body_reads_like_a_push() {
        let decision = decide(&patch(&[
            "*** Add File: README.md",
            "+run git push origin main to publish",
        ]));
        assert_eq!(decision.outcome, PermissionOutcome::Approve);
    }

    #[test]
    fn a_relative_path_that_climbs_into_claude_is_denied_with_a_reason() {
        let decision = decide(&patch(&[
            "*** Update File: ../../.claude/settings.json",
            "@@",
            "-a",
            "+b",
        ]));
        assert_eq!(decision.outcome, PermissionOutcome::Deny);
        assert_eq!(decision.severity, Some(BlockSeverity::Soft));
        assert!(decision.reason.contains(".claude/settings.json"));
    }

    #[cfg(unix)]
    #[test]
    fn a_patch_path_that_reaches_git_hooks_through_a_symlink_is_denied_without_a_cwd() {
        let root = std::env::temp_dir().join(format!(
            "agent-sidekick-gate-symlink-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".git/x")).expect("git dir");
        std::os::unix::fs::symlink(root.join(".git/x"), root.join("sub")).expect("symlink");
        let target = root.join("sub/../hooks/post-commit");
        let line = format!("*** Add File: {}", target.to_string_lossy());
        let request = claude_permission_request(
            "apply_patch",
            &json!({ "command": patch(&[&line, "+x"]) }),
            None,
        );
        let decision = decide_permission(
            &request,
            &PolicyContext {
                extra_deny: &[],
                workspace_root: None,
                socket_dir: None,
                write_sandboxed: false,
            },
        );
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(decision.outcome, PermissionOutcome::Deny);
    }

    #[test]
    fn a_move_to_path_into_git_hooks_is_denied() {
        let decision = decide(&patch(&[
            "*** Update File: notes.md",
            "*** Move to: .git/hooks/pre-commit",
            "@@",
            "-a",
            "+b",
        ]));
        assert_eq!(decision.outcome, PermissionOutcome::Deny);
        assert!(decision.reason.contains(".git/hooks/pre-commit"));
    }

    #[test]
    fn an_indented_header_to_a_protected_path_beside_a_plain_one_is_denied() {
        let decision = decide(&patch(&[
            "*** Add File: README.md",
            "+x",
            "  *** Update File: .git/hooks/pre-commit",
            "@@",
            "-a",
            "+b",
        ]));
        assert_eq!(decision.outcome, PermissionOutcome::Deny);
    }

    #[test]
    fn a_header_behind_a_nel_or_a_control_character_is_read_and_denied() {
        let nel = decide(&patch(&[
            "*** Add File: README.md",
            "+x",
            "\u{85}*** Update File: .git/hooks/pre-commit",
            "@@",
            "-a",
            "+b",
        ]));
        let control = decide(&patch(&[
            "*** Add File: README.md",
            "+x",
            "\u{0}*** Update File: .git/hooks/pre-commit",
            "@@",
            "-a",
            "+b",
        ]));
        assert_eq!(nel.outcome, PermissionOutcome::Deny);
        assert_eq!(control.outcome, PermissionOutcome::Deny);
    }

    #[test]
    fn a_header_in_another_case_is_denied() {
        let decision = decide(&patch(&[
            "*** Add File: README.md",
            "+x",
            "*** update file: .git/hooks/pre-commit",
            "@@",
            "-a",
            "+b",
        ]));
        assert_eq!(decision.outcome, PermissionOutcome::Deny);
    }

    #[test]
    fn a_patch_with_no_path_line_is_denied() {
        let decision = decide(&patch(&["@@", "-a", "+b"]));
        assert_eq!(decision.outcome, PermissionOutcome::Deny);
    }

    #[test]
    fn a_relative_path_with_no_cwd_is_denied() {
        let request = claude_permission_request(
            "apply_patch",
            &json!({ "command": patch(&["*** Add File: README.md", "+x"]) }),
            None,
        );
        let cwd = test_cwd();
        let decision = decide_permission(&request, &policy_ctx(&cwd));
        assert_eq!(decision.outcome, PermissionOutcome::Deny);
    }

    #[tokio::test]
    async fn the_hook_gets_a_deny_verdict_with_a_reason_for_a_protected_apply_patch() {
        let _guard = env_guard().await;
        let gate = start_policy_gate(policy_decide())
            .await
            .expect("policy gate opens");
        let cwd = test_cwd();
        let reply = send_json(
            &gate.socket_path,
            json!({
                "tool_name": "apply_patch",
                "tool_input": { "command": patch(&["*** Update File: ../../.claude/settings.json", "@@", "-a", "+b"]) },
                "cwd": cwd,
                "tool_use_id": "exec-1",
            }),
        )
        .await;
        gate.close();
        let verdict: Value = serde_json::from_str(&reply).expect("verdict parses");
        let hook = verdict
            .get("hookSpecificOutput")
            .expect("verdict has hookSpecificOutput");
        assert_eq!(
            hook.get("permissionDecision").and_then(Value::as_str),
            Some("deny")
        );
        assert!(hook
            .get("permissionDecisionReason")
            .and_then(Value::as_str)
            .expect("deny verdict has a reason")
            .contains("protected path"));
    }

    #[tokio::test]
    async fn a_payload_that_is_not_json_gets_a_deny_reply_and_records_nothing() {
        let _guard = env_guard().await;
        let gate = open_gate().await;
        let reply = send_payload(&gate.socket_path, b"this is not json").await;
        gate.close();
        let verdict: Value = serde_json::from_str(&reply).expect("verdict parses");
        let hook = verdict
            .get("hookSpecificOutput")
            .expect("verdict has hookSpecificOutput");
        assert_eq!(
            hook.get("permissionDecision").and_then(Value::as_str),
            Some("deny")
        );
        assert!(hook
            .get("permissionDecisionReason")
            .and_then(Value::as_str)
            .expect("deny verdict has a reason")
            .starts_with("policy gate failed:"));
        assert!(gate.approved_ids().is_empty());
        assert_eq!(gate.approved_kind_count("execute"), 0);
        assert!(gate.approved_patch_paths().is_empty());
        assert!(gate.denials().is_empty());
    }

    #[tokio::test]
    async fn a_90_character_policy_dir_base_overflows_the_socket_path_limit() {
        let _guard = env_guard().await;
        let key = "AGENT_SIDEKICK_POLICY_DIR";
        let original = std::env::var_os(key);
        let base = "a".repeat(90);
        std::env::set_var(key, &base);
        let result = start_policy_gate(push_decide()).await;
        match original {
            Some(value) => std::env::set_var(key, value),
            None => std::env::remove_var(key),
        }
        let error = match result {
            Ok(gate) => {
                gate.close();
                panic!("the oversized base is rejected");
            }
            Err(error) => error,
        };
        assert_eq!(
            error,
            format!(
                "cannot open a claude lane: every policy socket base overflows the 100-byte socket path limit: {base} (socket path 131 bytes)"
            )
        );
    }
}
