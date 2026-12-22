use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agent_client_protocol::v1::schema::{PermissionOption, PermissionOptionKind};
use agent_client_protocol::Error as AcpError;
use serde_json::Value;
use tempfile::TempDir;
use tokio::process::Command;
use tokio::sync::Notify;
use tokio::time::timeout;

use crate::acp::{
    acp_error_text, connect_acp, option_for, AcpClient, AcpDecide, AcpOptions, HookGate,
};
use crate::agent_client::{AgentClient, OnBlocked, OnUpdate, PromptOutcome};
use crate::cli::resume_test_support::bin;
use crate::policy::gate::{hook_command_line, start_policy_gate};
use crate::transports::{hooked_decide, Decide};
use crate::policy::{decide_permission, PolicyContext};
use crate::types::{PermissionDecision, PermissionKind, PermissionOutcome, PermissionRequest};

struct TestConnection {
    client: Arc<AcpClient>,
    updates: Arc<Mutex<Vec<Value>>>,
    #[cfg(unix)]
    child_id: Option<u32>,
}

fn approve() -> PermissionDecision {
    PermissionDecision {
        outcome: PermissionOutcome::Approve,
        reason: "test".to_owned(),
        severity: None,
    }
}

fn spawn_fake_with_gate(args: &[&str], hook_gate: Option<&HookGate>) -> tokio::process::Child {
    let mut command = Command::new(bin("fake-agent"));
    command
        .arg("acp")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    if let Some(hook_gate) = hook_gate {
        command.env("SIDEKICK_POLICY_SOCKET", &hook_gate.gate.socket_path);
        command.env("SIDEKICK_POLICY_HOOK", hook_command_line());
    }
    command.spawn().expect("fake agent spawns")
}

fn spawn_fake(args: &[&str]) -> tokio::process::Child {
    spawn_fake_with_gate(args, None)
}

async fn connect_with(
    args: &[&str],
    decide: Option<AcpDecide>,
    on_blocked: Option<OnBlocked>,
    cwd: &str,
    hook_gate: Option<HookGate>,
) -> TestConnection {
    let updates = Arc::new(Mutex::new(Vec::<Value>::new()));
    let update_sink = Arc::clone(&updates);
    let on_update: OnUpdate = Arc::new(move |update| update_sink.lock().unwrap().push(update));
    let child = spawn_fake_with_gate(args, hook_gate.as_ref());
    #[cfg(unix)]
    let child_id = child.id();
    let decide = decide.unwrap_or_else(|| {
        let decide: AcpDecide = Arc::new(|_| approve());
        decide
    });
    let client = connect_acp(AcpOptions {
        name: "devin".to_owned(),
        child,
        cwd: cwd.to_owned(),
        on_update,
        on_blocked,
        decide,
        hook_gate,
    })
    .await
    .expect("acp connects");
    TestConnection {
        client,
        updates,
        #[cfg(unix)]
        child_id,
    }
}

async fn connect(
    decide: Option<AcpDecide>,
    on_blocked: Option<OnBlocked>,
    cwd: &str,
) -> TestConnection {
    connect_with(&[], decide, on_blocked, cwd, None).await
}

async fn new_session(connection: &TestConnection, cwd: &str) -> String {
    connection.client.new_session(cwd).await.expect("new session")
}

fn recording_decide(
    seen: Arc<Mutex<Vec<PermissionRequest>>>,
    decide: impl Fn(&PermissionRequest) -> PermissionDecision + Send + Sync + 'static,
) -> AcpDecide {
    Arc::new(move |request| {
        seen.lock().unwrap().push(request.clone());
        decide(request)
    })
}

fn update_kinds(updates: &Arc<Mutex<Vec<Value>>>) -> Vec<String> {
    updates
        .lock()
        .unwrap()
        .iter()
        .filter_map(|update| update.get("sessionUpdate").and_then(Value::as_str).map(str::to_owned))
        .collect()
}

fn chunk_texts(updates: &Arc<Mutex<Vec<Value>>>) -> Vec<String> {
    updates
        .lock()
        .unwrap()
        .iter()
        .filter_map(|update| update.pointer("/content/text").and_then(Value::as_str).map(str::to_owned))
        .collect()
}

async fn prompt_with_deadline(
    client: &Arc<AcpClient>,
    session_id: &str,
    text: &str,
) -> PromptOutcome {
    timeout(Duration::from_secs(5), client.prompt(session_id, text))
        .await
        .expect("fs request never answered")
        .expect("prompt resolves")
}

fn workspace() -> TempDir {
    let dir = tempfile::Builder::new()
        .prefix("acp-fs-")
        .tempdir()
        .expect("workspace temp dir");
    std::fs::write(dir.path().join("note.txt"), "one\ntwo\nthree").expect("note writes");
    dir
}

fn deny(reason: &str) -> PermissionDecision {
    PermissionDecision {
        outcome: PermissionOutcome::Deny,
        reason: reason.to_owned(),
        severity: None,
    }
}

type HookRequests = Arc<Mutex<Vec<(Option<String>, bool)>>>;

async fn push_denying_hook_gate() -> (HookGate, HookRequests) {
    let check_in = Arc::new(Notify::new());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&requests);
    let decide: Decide = Arc::new(move |request, _, _, ctx| {
        let self_test = ctx.expect("the hook gate passes its context").self_test;
        sink.lock().unwrap().push((request.command.clone(), self_test));
        if request.command.as_deref() == Some("git push") {
            deny("git push denied")
        } else {
            approve()
        }
    });
    let decide = hooked_decide(
        decide,
        "lane-1".to_owned(),
        "/tmp".to_owned(),
        Arc::new(|_| {}),
        Arc::clone(&check_in),
    );
    let gate = start_policy_gate(decide).await.expect("policy gate starts");
    (HookGate { gate, check_in, timeout: Duration::from_millis(500) }, requests)
}

async fn connect_hooked(args: &[&str]) -> (TestConnection, HookRequests) {
    let (hook_gate, requests) = push_denying_hook_gate().await;
    (connect_with(args, None, None, "/tmp", Some(hook_gate)).await, requests)
}

#[cfg(unix)]
fn assert_process_exited(child_id: Option<u32>) {
    let pid = child_id.expect("child pid");
    let result = unsafe { libc::kill(pid as libc::pid_t, 0) };
    assert_eq!(result, -1, "process {pid} is still running");
    assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
}

async fn assert_missing_check_in_is_refused(
    args: &[&str],
    expected_requests: Vec<(Option<String>, bool)>,
) {
    let (connection, requests) = connect_hooked(args).await;
    let error = timeout(Duration::from_secs(2), connection.client.new_session("/tmp"))
        .await
        .expect("new session answers within 2s")
        .expect_err("new session fails closed");
    assert!(error.message.contains("did not check in"), "{}", error.message);
    assert!(error.unguarded);
    assert_eq!(*requests.lock().unwrap(), expected_requests);
    #[cfg(unix)]
    assert_process_exited(connection.child_id);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hook_gated_agent_that_never_checks_in_is_refused_and_killed() {
    assert_missing_check_in_is_refused(&[], Vec::new()).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_denied_hook_self_test_opens_a_hook_gated_session() {
    let (connection, requests) = connect_hooked(&["--fake-hook-check-in"]).await;
    connection.client.new_session("/tmp").await.expect("new session opens");
    assert_eq!(*requests.lock().unwrap(), vec![(Some("git push".to_owned()), true)]);
    connection.client.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_approved_hook_self_test_does_not_open_a_hook_gated_session() {
    assert_missing_check_in_is_refused(
        &["--fake-hook-check-in=ls"],
        vec![(Some("ls".to_owned()), true)],
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hook_gated_agent_exiting_during_check_in_returns_the_exit_error() {
    let (connection, _) = connect_hooked(&["--fake-exit-after-session"]).await;
    let started = Instant::now();
    let error = timeout(Duration::from_secs(10), connection.client.new_session("/tmp"))
        .await
        .expect("new session answers within 10s")
        .expect_err("new session fails closed");
    let elapsed = started.elapsed();
    assert_eq!(error.message, "devin exited (code 0)");
    assert!(error.unguarded);
    assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
    #[cfg(unix)]
    assert_process_exited(connection.child_id);
}

#[test]
fn an_acp_error_shows_its_data_after_its_message() {
    let error = AcpError::new(-32603, "Internal error")
        .data(serde_json::json!("The monthly usage limit has been reached"));
    assert_eq!(acp_error_text(&error), "Internal error: The monthly usage limit has been reached");
}

#[test]
fn an_acp_error_without_data_shows_its_message_unchanged() {
    assert_eq!(acp_error_text(&AcpError::new(-32603, "Internal error")), "Internal error");
    let null = AcpError::new(-32603, "Internal error").data(serde_json::Value::Null);
    assert_eq!(acp_error_text(&null), "Internal error");
}

#[test]
fn structured_error_data_is_shown_as_json() {
    let error = AcpError::new(-32603, "Internal error").data(serde_json::json!({ "code": "quota" }));
    assert_eq!(acp_error_text(&error), r#"Internal error: {"code":"quota"}"#);
}

#[tokio::test(flavor = "multi_thread")]
async fn handshake_and_new_session_returns_fake_1() {
    let connection = connect(None, None, "/tmp").await;
    let session_id = new_session(&connection, "/tmp").await;
    assert_eq!(session_id, "fake-1");
    connection.client.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn prompt_resolves_end_turn_and_on_update_receives_both_chunks_in_order() {
    let connection = connect(None, None, "/tmp").await;
    let session_id = new_session(&connection, "/tmp").await;
    let result = connection
        .client
        .prompt(&session_id, "hello")
        .await
        .expect("prompt resolves");
    assert_eq!(result.stop_reason, "end_turn");
    let usage = result.usage.expect("usage");
    assert_eq!(usage.get("totalTokens").and_then(Value::as_u64), Some(10));
    assert_eq!(
        update_kinds(&connection.updates),
        vec!["agent_message_chunk", "agent_message_chunk"]
    );
    assert_eq!(chunk_texts(&connection.updates), vec!["chunk one", "chunk two"]);
    connection.client.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn permission_request_correlates_tool_call_deny_selects_reject_once() {
    let seen = Arc::new(Mutex::new(Vec::<PermissionRequest>::new()));
    let decide = recording_decide(Arc::clone(&seen), |_| deny("test deny"));
    let connection = connect(Some(decide), None, "/tmp").await;
    let session_id = new_session(&connection, "/tmp").await;
    let result = connection
        .client
        .prompt(&session_id, "NEED_PERM")
        .await
        .expect("prompt resolves");
    assert_eq!(result.stop_reason, "end_turn");
    {
        let requests = seen.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].kind, PermissionKind::Execute);
        assert_eq!(requests[0].command.as_deref(), Some("rm -rf /"));
    }
    assert!(chunk_texts(&connection.updates).iter().any(|text| text == "selected:reject_once"));
    connection.client.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn permission_request_with_only_an_editable_command_is_decided_as_execute_by_policy() {
    let seen = Arc::new(Mutex::new(Vec::<PermissionRequest>::new()));
    let decide = recording_decide(Arc::clone(&seen), |request| {
        decide_permission(
            request,
            &PolicyContext {
                extra_deny: &[],
                workspace_root: None,
                socket_dir: None,
                write_sandboxed: false,
            },
        )
    });
    let connection = connect(Some(decide), None, "/tmp").await;
    let session_id = new_session(&connection, "/tmp").await;
    let result = connection
        .client
        .prompt(&session_id, "NEED_PERM_CMD")
        .await
        .expect("prompt resolves");
    assert_eq!(result.stop_reason, "end_turn");
    {
        let requests = seen.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].kind, PermissionKind::Execute);
        assert_eq!(requests[0].command.as_deref(), Some("rm -rf /"));
    }
    assert!(chunk_texts(&connection.updates).iter().any(|text| text == "selected:reject_once"));
    connection.client.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn permission_request_carries_the_acp_session_id_and_tool_call_id() {
    let seen = Arc::new(Mutex::new(Vec::<PermissionRequest>::new()));
    let decide = recording_decide(Arc::clone(&seen), |_| approve());
    let connection = connect(Some(decide), None, "/tmp").await;
    let session_id = new_session(&connection, "/tmp").await;
    let result = connection
        .client
        .prompt(&session_id, "NEED_PERM_SSH")
        .await
        .expect("prompt resolves");
    assert_eq!(result.stop_reason, "end_turn");
    {
        let requests = seen.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].kind, PermissionKind::Execute);
        assert_eq!(requests[0].command.as_deref(), Some("ssh host uptime"));
        assert_eq!(requests[0].session_id.as_deref(), Some(session_id.as_str()));
        assert_eq!(requests[0].tool_call_id.as_deref(), Some("tc_ssh"));
    }
    connection.client.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn fs_write_text_file_outside_the_workspace_is_rejected_and_writes_nothing() {
    let target = "/sidekick-outside-workspace-7f3a/file.txt";
    let connection = connect(None, None, "/tmp").await;
    let session_id = new_session(&connection, "/tmp").await;
    let result = connection
        .client
        .prompt(&session_id, "WRITE_OUTSIDE")
        .await
        .expect("prompt resolves");
    assert_eq!(result.stop_reason, "end_turn");
    let chunks = chunk_texts(&connection.updates);
    assert_eq!(chunks.len(), 1);
    assert!(chunks[0].contains("fs_error:"), "{}", chunks[0]);
    assert!(chunks[0].contains("outside the workspace"), "{}", chunks[0]);
    assert!(!std::path::Path::new(target).exists());
    connection.client.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn fs_read_text_file_inside_the_workspace_is_answered_with_the_file() {
    let dir = workspace();
    let cwd = dir.path().to_string_lossy().into_owned();
    let connection = connect(None, None, &cwd).await;
    let session_id = new_session(&connection, &cwd).await;
    let note = dir.path().join("note.txt").to_string_lossy().into_owned();
    let prompt = format!("READ_INSIDE {note}");
    let result = prompt_with_deadline(&connection.client, &session_id, &prompt).await;
    assert_eq!(result.stop_reason, "end_turn");
    assert_eq!(chunk_texts(&connection.updates), vec!["fs_content:one\ntwo\nthree"]);
    connection.client.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn fs_read_text_file_honours_line_and_limit() {
    let dir = workspace();
    let cwd = dir.path().to_string_lossy().into_owned();
    let connection = connect(None, None, &cwd).await;
    let session_id = new_session(&connection, &cwd).await;
    let note = dir.path().join("note.txt").to_string_lossy().into_owned();
    let prompt = format!("READ_SLICE {note}");
    prompt_with_deadline(&connection.client, &session_id, &prompt).await;
    assert_eq!(chunk_texts(&connection.updates), vec!["fs_content:two"]);
    connection.client.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn fs_read_text_file_outside_the_workspace_is_answered_with_an_error() {
    let dir = workspace();
    let cwd = dir.path().to_string_lossy().into_owned();
    let connection = connect(None, None, &cwd).await;
    let session_id = new_session(&connection, &cwd).await;
    prompt_with_deadline(&connection.client, &session_id, "READ_INSIDE /etc/hosts").await;
    let chunks = chunk_texts(&connection.updates);
    assert_eq!(chunks.len(), 1);
    assert!(chunks[0].contains("outside the workspace"), "{}", chunks[0]);
    connection.client.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn fs_write_text_file_inside_the_workspace_writes_the_file() {
    let dir = workspace();
    let cwd = dir.path().to_string_lossy().into_owned();
    let connection = connect(None, None, &cwd).await;
    let session_id = new_session(&connection, &cwd).await;
    let out = dir.path().join("out.txt");
    let prompt = format!("WRITE_INSIDE {}", out.to_string_lossy());
    prompt_with_deadline(&connection.client, &session_id, &prompt).await;
    assert_eq!(chunk_texts(&connection.updates), vec!["fs_ok"]);
    assert_eq!(std::fs::read_to_string(out).expect("out file reads"), "written by the agent");
    connection.client.close().await;
}

fn bridge_policy(request: &PermissionRequest) -> PermissionDecision {
    decide_permission(
        request,
        &PolicyContext {
            extra_deny: &[],
            workspace_root: None,
            socket_dir: None,
            write_sandboxed: false,
        },
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn permission_request_reusing_a_tool_call_id_is_judged_by_its_own_payload() {
    let seen = Arc::new(Mutex::new(Vec::<PermissionRequest>::new()));
    let decide = recording_decide(Arc::clone(&seen), bridge_policy);
    let connection = connect(Some(decide), None, "/tmp").await;
    let session_id = new_session(&connection, "/tmp").await;
    prompt_with_deadline(&connection.client, &session_id, "NEED_PERM_REBOUND").await;
    {
        let requests = seen.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].command.as_deref(), Some("rm -rf /"));
    }
    assert!(chunk_texts(&connection.updates).iter().any(|text| text == "selected:reject_once"));
    connection.client.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn permission_request_reusing_a_dangerous_tool_call_id_is_denied_on_the_remembered_call() {
    let seen = Arc::new(Mutex::new(Vec::<PermissionRequest>::new()));
    let decide = recording_decide(Arc::clone(&seen), bridge_policy);
    let connection = connect(Some(decide), None, "/tmp").await;
    let session_id = new_session(&connection, "/tmp").await;
    prompt_with_deadline(&connection.client, &session_id, "NEED_PERM_REBOUND_BENIGN").await;
    let commands: Vec<Option<String>> =
        seen.lock().unwrap().iter().map(|request| request.command.clone()).collect();
    assert_eq!(commands, vec![Some("ls".to_owned()), Some("rm -rf /".to_owned())]);
    assert!(chunk_texts(&connection.updates).iter().any(|text| text == "selected:reject_once"));
    connection.client.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_empty_raw_input_command_does_not_hide_the_editable_command() {
    let seen = Arc::new(Mutex::new(Vec::<PermissionRequest>::new()));
    let decide = recording_decide(Arc::clone(&seen), bridge_policy);
    let connection = connect(Some(decide), None, "/tmp").await;
    let session_id = new_session(&connection, "/tmp").await;
    prompt_with_deadline(&connection.client, &session_id, "NEED_PERM_EMPTY_RAW").await;
    let commands: Vec<Option<String>> =
        seen.lock().unwrap().iter().map(|request| request.command.clone()).collect();
    assert_eq!(commands, vec![Some("rm -rf /".to_owned())]);
    assert!(chunk_texts(&connection.updates).iter().any(|text| text == "selected:reject_once"));
    connection.client.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn permission_request_with_a_command_is_judged_as_execute_whatever_kind_it_claims() {
    let seen = Arc::new(Mutex::new(Vec::<PermissionRequest>::new()));
    let decide = recording_decide(Arc::clone(&seen), bridge_policy);
    let connection = connect(Some(decide), None, "/tmp").await;
    let session_id = new_session(&connection, "/tmp").await;
    prompt_with_deadline(&connection.client, &session_id, "NEED_PERM_READ_KIND").await;
    {
        let requests = seen.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].kind, PermissionKind::Execute);
    }
    assert!(chunk_texts(&connection.updates).iter().any(|text| text == "selected:reject_once"));
    connection.client.close().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn fs_read_through_a_symlink_out_of_the_workspace_is_answered_with_an_error() {
    let dir = workspace();
    let outside = workspace();
    std::os::unix::fs::symlink(outside.path(), dir.path().join("escape")).expect("link writes");
    let cwd = dir.path().to_string_lossy().into_owned();
    let connection = connect(None, None, &cwd).await;
    let session_id = new_session(&connection, &cwd).await;
    let target = dir.path().join("escape/note.txt").to_string_lossy().into_owned();
    prompt_with_deadline(&connection.client, &session_id, &format!("READ_INSIDE {target}")).await;
    let chunks = chunk_texts(&connection.updates);
    assert_eq!(chunks.len(), 1);
    assert!(chunks[0].contains("outside the workspace"), "{}", chunks[0]);
    connection.client.close().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn fs_write_through_a_symlink_out_of_the_workspace_is_rejected_and_writes_nothing() {
    let dir = workspace();
    let outside = workspace();
    std::os::unix::fs::symlink(outside.path(), dir.path().join("escape")).expect("link writes");
    let cwd = dir.path().to_string_lossy().into_owned();
    let connection = connect(None, None, &cwd).await;
    let session_id = new_session(&connection, &cwd).await;
    let target = dir.path().join("escape/out.txt").to_string_lossy().into_owned();
    prompt_with_deadline(&connection.client, &session_id, &format!("WRITE_INSIDE {target}")).await;
    let chunks = chunk_texts(&connection.updates);
    assert_eq!(chunks.len(), 1);
    assert!(chunks[0].contains("outside the workspace"), "{}", chunks[0]);
    assert!(!outside.path().join("out.txt").exists());
    connection.client.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn fs_write_to_git_hooks_inside_the_workspace_is_denied_by_policy_and_reported() {
    let dir = workspace();
    std::fs::create_dir_all(dir.path().join(".git/hooks")).expect("hooks dir");
    let cwd = dir.path().to_string_lossy().into_owned();
    let blocked = Arc::new(Mutex::new(Vec::<String>::new()));
    let blocked_sink = Arc::clone(&blocked);
    let on_blocked: OnBlocked = Arc::new(move |entry| blocked_sink.lock().unwrap().push(entry));
    let decide: AcpDecide = Arc::new(bridge_policy);
    let connection = connect(Some(decide), Some(on_blocked), &cwd).await;
    let session_id = new_session(&connection, &cwd).await;
    let hook = dir.path().join(".git/hooks/pre-commit");
    let prompt = format!("WRITE_INSIDE {}", hook.to_string_lossy());
    prompt_with_deadline(&connection.client, &session_id, &prompt).await;
    let chunks = chunk_texts(&connection.updates);
    assert_eq!(chunks.len(), 1);
    assert!(chunks[0].contains("write denied by bridge policy"), "{}", chunks[0]);
    assert!(!hook.exists());
    {
        let blocked = blocked.lock().unwrap();
        assert_eq!(blocked.len(), 1);
        assert!(blocked[0].starts_with("HARD BLOCK — edit denied"), "{}", blocked[0]);
    }
    connection.client.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn on_exit_fires_when_the_child_exits() {
    let connection = connect(None, None, "/tmp").await;
    let calls = Arc::new(AtomicUsize::new(0));
    let call_count = Arc::clone(&calls);
    connection.client.on_exit(Box::new(move |_| {
        call_count.fetch_add(1, Ordering::SeqCst);
    }));
    connection.client.close().await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn prompt_rejects_when_the_child_exits_mid_request() {
    let connection = connect(None, None, "/tmp").await;
    let session_id = new_session(&connection, "/tmp").await;
    let pending = tokio::spawn(connection.client.prompt(&session_id, "HANG"));
    tokio::task::yield_now().await;
    let pid = connection.child_id.expect("child pid");
    let killed = unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
    assert_eq!(killed, 0);
    let error = pending
        .await
        .expect("prompt task joins")
        .expect_err("prompt rejects");
    assert!(error.message.contains("exited"), "{}", error.message);
    connection.client.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn load_session_surfaces_the_agent_error() {
    let connection = connect(None, None, "/tmp").await;
    let error = connection
        .client
        .load_session("/tmp", "fake-1")
        .await
        .expect_err("load session rejects");
    assert!(error.message.contains("Method not found"), "{}", error.message);
    connection.client.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_resolves_a_held_prompt_with_stop_reason_cancelled() {
    let connection = connect(None, None, "/tmp").await;
    let session_id = new_session(&connection, "/tmp").await;
    let pending = tokio::spawn(connection.client.prompt(&session_id, "HANG"));
    tokio::task::yield_now().await;
    connection.client.cancel(&session_id).await;
    let result = pending
        .await
        .expect("prompt task joins")
        .expect("prompt resolves");
    assert_eq!(result.stop_reason, "cancelled");
    connection.client.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bridge_policy_deny_is_surfaced_via_on_blocked() {
    let blocked = Arc::new(Mutex::new(Vec::<String>::new()));
    let blocked_sink = Arc::clone(&blocked);
    let on_blocked: OnBlocked = Arc::new(move |entry| blocked_sink.lock().unwrap().push(entry));
    let decide: AcpDecide = Arc::new(|_| deny("test deny"));
    let connection = connect(Some(decide), Some(on_blocked), "/tmp").await;
    let session_id = new_session(&connection, "/tmp").await;
    let result = connection
        .client
        .prompt(&session_id, "NEED_PERM")
        .await
        .expect("prompt resolves");
    assert_eq!(result.stop_reason, "end_turn");
    assert_eq!(
        blocked.lock().unwrap().clone(),
        vec!["SOFT BLOCK — execute denied by bridge policy (test deny): rm -rf /".to_owned()]
    );
    connection.client.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_upstream_denied_tool_call_update_is_surfaced_via_on_blocked() {
    let blocked = Arc::new(Mutex::new(Vec::<String>::new()));
    let blocked_sink = Arc::clone(&blocked);
    let on_blocked: OnBlocked = Arc::new(move |entry| blocked_sink.lock().unwrap().push(entry));
    let connection = connect(None, Some(on_blocked), "/tmp").await;
    let session_id = new_session(&connection, "/tmp").await;
    let result = connection
        .client
        .prompt(&session_id, "UPSTREAM_DENY")
        .await
        .expect("prompt resolves");
    assert_eq!(result.stop_reason, "end_turn");
    assert_eq!(
        blocked.lock().unwrap().clone(),
        vec!["HARD BLOCK — execute denied by devin config: git push origin main".to_owned()]
    );
    connection.client.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_prompt_response_without_a_stop_reason_rejects() {
    let child = spawn_fake(&["--mutate=no-stop-reason"]);
    let on_update: OnUpdate = Arc::new(|_| {});
    let decide: AcpDecide = Arc::new(|_| approve());
    let client = connect_acp(AcpOptions {
        name: "devin".to_owned(),
        child,
        cwd: "/tmp".to_owned(),
        on_update,
        on_blocked: None,
        decide,
        hook_gate: None,
    })
    .await
    .expect("acp connects");
    let session_id = client.new_session("/tmp").await.expect("new session");
    let error = client
        .prompt(&session_id, "hello")
        .await
        .expect_err("prompt rejects");
    assert_eq!(error.message, "devin sent a prompt response with no stopReason");
    client.close().await;
}

fn permission_option(id: &str, kind: PermissionOptionKind) -> PermissionOption {
    PermissionOption::new(id.to_owned(), id.to_owned(), kind)
}

#[test]
fn a_permission_answer_is_chosen_by_kind_not_by_id() {
    let options = [
        permission_option("always", PermissionOptionKind::AllowAlways),
        permission_option("once", PermissionOptionKind::AllowOnce),
        permission_option("reject", PermissionOptionKind::RejectOnce),
    ];
    assert_eq!(option_for(&options, PermissionOutcome::Approve).as_deref(), Some("once"));
    assert_eq!(option_for(&options, PermissionOutcome::Deny).as_deref(), Some("reject"));
}

#[test]
fn a_permanent_approval_is_never_chosen() {
    let options = [permission_option("allow_once", PermissionOptionKind::AllowAlways)];
    assert_eq!(option_for(&options, PermissionOutcome::Approve), None);
}
