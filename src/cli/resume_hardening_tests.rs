#[cfg(unix)]
use std::fs;
#[cfg(unix)]
use std::path::Path;
#[cfg(unix)]
use std::sync::Arc;
#[cfg(unix)]
use std::time::{Duration, Instant};

#[cfg(unix)]
use tokio::time::sleep;

#[cfg(unix)]
use crate::agent_client::AgentClient;
#[cfg(unix)]
use crate::cli::resume::{create_cli_resume_client, CliResumeOptions};
#[cfg(unix)]
use crate::cli::resume_test_support::{fake_adapter, open_lane, policy_decide, EnvGuard};
#[cfg(unix)]
use crate::config::adapters::Dialect;

#[cfg(unix)]
fn read_pid(dir: &Path, name: &str) -> i32 {
    fs::read_to_string(dir.join(name))
        .expect("pid file reads")
        .trim()
        .parse()
        .expect("pid file carries a pid")
}

#[cfg(unix)]
async fn wait_for_file(path: &Path, timeout: Duration) {
    let started = Instant::now();
    loop {
        if path.exists() {
            return;
        }
        assert!(
            started.elapsed() < timeout,
            "timed out waiting for {}",
            path.display()
        );
        sleep(Duration::from_millis(20)).await;
    }
}

#[cfg(unix)]
fn process_alive(pid: i32) -> bool {
    unsafe { libc::kill(pid, 0) == 0 }
}

#[cfg(unix)]
async fn wait_for_process_gone(pid: i32, attempts: usize, label: &str) {
    for _ in 0..attempts {
        if !process_alive(pid) {
            return;
        }
        sleep(Duration::from_millis(20)).await;
    }
    panic!("{label} process {pid} never exited");
}

#[cfg(unix)]
async fn new_session(lane: &crate::cli::resume_test_support::Lane) -> String {
    lane.client
        .new_session(&lane.cwd())
        .await
        .expect("new session")
}

#[cfg(unix)]
async fn expect_open_error_with_hook(hook_command: String) -> String {
    let dir = tempfile::Builder::new().prefix("agent-contract-").tempdir().expect("temp dir");
    let cwd = dir.path().to_string_lossy().into_owned();
    let result = create_cli_resume_client(CliResumeOptions {
        adapter: fake_adapter(Dialect::Claude, &[]),
        cwd: cwd.clone(),
        lane_name: "test".to_owned(),
        model: None,
        decide: policy_decide(&cwd),
        hook_command,
        on_update: Arc::new(|_: serde_json::Value| {}),
        on_blocked: Arc::new(|_: String| {}),
    })
    .await;
    match result {
        Ok(client) => {
            client.close().await;
            panic!("client opened despite the broken policy hook");
        }
        Err(error) => error,
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_lane_refuses_to_open_when_the_policy_hook_path_is_broken() {
    let dir = tempfile::Builder::new().prefix("agent-contract-").tempdir().expect("temp dir");
    let missing = dir.path().join("no-such-hook").to_string_lossy().into_owned();
    let missing = serde_json::to_string(&missing).expect("missing hook path serializes");

    expect_open_error_with_hook(format!("{missing} policy-hook || exit 2")).await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_hook_that_exits_non_zero_without_a_verdict_refuses_the_lane() {
    let dir = tempfile::Builder::new().prefix("agent-contract-").tempdir().expect("temp dir");
    let bad_hook = dir.path().join("bad-hook");
    fs::write(&bad_hook, "#!/bin/sh\nexit 1\n").expect("bad hook file");
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&bad_hook, std::fs::Permissions::from_mode(0o755)).expect("bad hook executable");
    let bad_hook = serde_json::to_string(&bad_hook.to_string_lossy().into_owned()).expect("bad hook path serializes");

    let error = expect_open_error_with_hook(format!("{bad_hook} policy-hook")).await;

    assert!(error.contains("self-test"), "{error}");
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn close_never_signals_the_process_group_of_a_turn_that_fully_exited() {
    let lane = open_lane(fake_adapter(Dialect::Claude, &[])).await;
    let sid = new_session(&lane).await;
    lane.client
        .prompt(&sid, "hello")
        .await
        .expect("first turn completes");
    let pid = read_pid(lane.dir.path(), ".fake-claude-pid");

    for _ in 0..100 {
        if lane.client.tracked_pgids() == 0 {
            break;
        }
        sleep(Duration::from_millis(20)).await;
    }

    assert_eq!(
        lane.client.tracked_pgids(),
        0,
        "fully exited process group {pid} remained tracked"
    );
    lane.client.close().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn cancel_kills_the_process_group_of_a_turn_whose_leader_already_exited() {
    let lane = open_lane(fake_adapter(Dialect::Claude, &[])).await;
    let sid = new_session(&lane).await;
    let turn = tokio::spawn(lane.client.prompt(&sid, "LEADER_EXIT_GC_HOLD"));
    wait_for_file(
        &lane.dir.path().join(".fake-claude-pid"),
        Duration::from_secs(2),
    )
    .await;
    let leader = read_pid(lane.dir.path(), ".fake-claude-pid");
    wait_for_file(
        &lane.dir.path().join(".fake-claude-gcpid"),
        Duration::from_secs(2),
    )
    .await;
    let grandchild = read_pid(lane.dir.path(), ".fake-claude-gcpid");
    wait_for_process_gone(leader, 100, "leader").await;

    lane.client.cancel(&sid).await;

    let outcome = turn
        .await
        .expect("prompt task joins")
        .expect("cancelled turn resolves");
    assert_eq!(outcome.stop_reason, "cancelled");
    wait_for_process_gone(grandchild, 150, "grandchild").await;
    lane.client.close().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_turn_whose_leader_exited_never_leaks_its_denials_into_the_next_turn() {
    let lane = open_lane(fake_adapter(Dialect::Claude, &[])).await;
    let sid = new_session(&lane).await;
    let first_turn = tokio::spawn(lane.client.prompt(&sid, "DENY_EXIT_HOLD"));
    wait_for_file(&lane.dir.path().join(".deny-done"), Duration::from_secs(2)).await;
    wait_for_file(
        &lane.dir.path().join(".fake-claude-pid"),
        Duration::from_secs(2),
    )
    .await;
    let leader = read_pid(lane.dir.path(), ".fake-claude-pid");
    wait_for_process_gone(leader, 100, "leader").await;
    lane.client.cancel(&sid).await;

    let second = lane
        .client
        .prompt(&sid, "PUSH")
        .await
        .expect("second turn completes");
    assert_eq!(second.stop_reason, "end_turn");
    assert_eq!(lane.blocked.lock().unwrap().len(), 1);

    wait_for_file(&lane.dir.path().join(".gc-done"), Duration::from_secs(6)).await;
    for _ in 0..25 {
        {
            let blocked = lane.blocked.lock().unwrap();
            assert_eq!(blocked.len(), 1, "lane.blocked leaked: {:?}", blocked.as_slice());
        }
        sleep(Duration::from_millis(20)).await;
    }
    let first = first_turn
        .await
        .expect("first prompt task joins")
        .expect("cancelled first turn resolves");
    assert_eq!(first.stop_reason, "cancelled");
    lane.client.close().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_session_file_deleted_mid_lane_starts_a_fresh_session_instead_of_failing_every_turn() {
    let env = EnvGuard::new();
    let lane = open_lane(fake_adapter(Dialect::Claude, &[])).await;
    let projects = env.claude_projects();
    let sid = new_session(&lane).await;

    lane.client
        .prompt(&sid, "SESSION_TAG")
        .await
        .expect("first turn completes");
    assert_eq!(lane.text(), format!("mode:new sid:{sid}"));
    // Only this session's file: fakes spawned by concurrent tests inherit the projects env var
    // and may write their own session files here at any moment.
    fs::remove_file(projects.join("proj").join(format!("{sid}.jsonl"))).expect("session file removes");

    lane.updates.lock().unwrap().clear();
    let second = lane
        .client
        .prompt(&sid, "SESSION_TAG")
        .await
        .expect("second turn completes");
    assert_eq!(lane.text(), format!("mode:new sid:{sid}"));
    assert!(second.context_lost);

    lane.updates.lock().unwrap().clear();
    let third = lane
        .client
        .prompt(&sid, "SESSION_TAG")
        .await
        .expect("third turn completes");
    assert_eq!(lane.text(), format!("mode:resumed sid:{sid}"));
    assert!(!third.context_lost);
    lane.client.close().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_tool_call_the_hook_denied_but_reports_completed_kills_the_lane() {
    let lane = open_lane(fake_adapter(Dialect::Claude, &[])).await;
    let sid = new_session(&lane).await;

    let error = lane
        .client
        .prompt(&sid, "DENIED_BUT_RAN")
        .await
        .expect_err("ungated completion fails");

    assert!(error.message.contains("tc_denied_ran"), "{}", error.message);
    assert!(
        error.message.contains("without a policy decision"),
        "{}",
        error.message
    );
    sleep(Duration::from_millis(20)).await;
    assert!(lane.is_dead());
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_tool_call_the_policy_hook_never_saw_kills_the_lane() {
    let lane = open_lane(fake_adapter(Dialect::Claude, &[])).await;
    let sid = new_session(&lane).await;

    let error = lane
        .client
        .prompt(&sid, "UNGATED")
        .await
        .expect_err("ungated completion fails");

    assert!(
        error
            .message
            .contains("tc_ungated without a policy decision"),
        "{}",
        error.message
    );
    sleep(Duration::from_millis(20)).await;
    assert!(lane.is_dead());
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn an_init_that_loaded_mcp_servers_closes_the_lane_like_an_ungated_call() {
    let lane = open_lane(fake_adapter(Dialect::Claude, &["--mutate=mcp-init"])).await;
    let sid = new_session(&lane).await;

    let error = lane
        .client
        .prompt(&sid, "hello")
        .await
        .expect_err("MCP init fails");

    assert!(
        error.message.contains("loaded MCP servers"),
        "{}",
        error.message
    );
    sleep(Duration::from_millis(20)).await;
    assert!(lane.is_dead());
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_completed_tool_result_with_no_tool_call_id_kills_the_lane() {
    let lane = open_lane(fake_adapter(Dialect::Claude, &[])).await;
    let sid = new_session(&lane).await;

    let error = lane
        .client
        .prompt(&sid, "UNTRACKED")
        .await
        .expect_err("untracked completion fails");

    assert!(
        error.message.contains("without a policy decision"),
        "{}",
        error.message
    );
    sleep(Duration::from_millis(20)).await;
    assert!(lane.is_dead());
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_tool_call_the_hook_decided_keeps_the_lane() {
    let lane = open_lane(fake_adapter(Dialect::Claude, &[])).await;
    let sid = new_session(&lane).await;

    let outcome = lane
        .client
        .prompt(&sid, "RUN ls")
        .await
        .expect("gated tool turn completes");

    assert_eq!(outcome.stop_reason, "end_turn");
    sleep(Duration::from_millis(20)).await;
    assert!(!lane.is_dead());
    lane.client.close().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_whose_leader_exits_while_a_grandchild_holds_stdout_reports_the_late_line() {
    let result_line = r#"{"type":"result","subtype":"success","is_error":false,"num_turns":1,"result":"","session_id":"late-shell-session","usage":{"input_tokens":10,"cache_read_input_tokens":200,"cache_creation_input_tokens":30,"output_tokens":5},"total_cost_usd":0.0123,"permission_denials":[],"stop_reason":"end_turn"}"#;
    let script = format!("(sleep 0.3; printf '%s\\n' '{result_line}') & exit 0");
    let mut adapter = fake_adapter(Dialect::Claude, &[]);
    adapter.command = "sh".to_owned();
    adapter.args = vec!["-c".to_owned(), script];
    let lane = open_lane(adapter).await;
    let sid = new_session(&lane).await;

    let outcome = lane
        .client
        .prompt(&sid, "late output")
        .await
        .expect("late grandchild line completes the turn");

    assert_eq!(outcome.stop_reason, "end_turn");
    lane.client.close().await;
}
