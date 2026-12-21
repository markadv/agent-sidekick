#[path = "support/stdio_client.rs"]
mod stdio_client;

#[cfg(unix)]
use std::io::Write;
#[cfg(unix)]
use std::os::unix::net::UnixListener;
#[cfg(unix)]
use std::path::Path;
#[cfg(unix)]
use std::process::{Command, Output, Stdio};
#[cfg(unix)]
use std::thread;
#[cfg(unix)]
use std::time::Duration;

use serde_json::{json, Value};
use stdio_client::*;

fn has_hard_block(result: &Value, needle: &str) -> bool {
    result["blocked"].as_array().is_some_and(|blocked| {
        blocked.iter().any(|entry| {
            entry
                .as_str()
                .is_some_and(|entry| entry.starts_with("HARD BLOCK") && entry.contains(needle))
        })
    })
}

#[cfg(unix)]
fn verdict_socket(socket_path: &Path, response: Option<&'static str>) -> std::sync::mpsc::Receiver<()> {
    let listener = UnixListener::bind(socket_path).expect("socket server binds");
    let (connected_tx, connected_rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            if let Some(response) = response {
                stream.write_all(response.as_bytes()).expect("socket response writes");
            }
            let _ = connected_tx.send(());
        }
    });
    connected_rx
}

#[cfg(unix)]
fn run_policy_hook(socket_path: &Path, payload: Value) -> Output {
    let mut child = Command::new(sidekick_bin())
        .arg("policy-hook")
        .env("SIDEKICK_POLICY_SOCKET", socket_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("policy-hook starts");
    child
        .stdin
        .take()
        .expect("policy-hook stdin")
        .write_all(payload.to_string().as_bytes())
        .expect("policy-hook stdin writes");
    child.wait_with_output().expect("policy-hook exits")
}

#[cfg(unix)]
fn assert_hook_denies(run: Output) {
    assert_eq!(run.status.code(), Some(2), "stderr: {}", String::from_utf8_lossy(&run.stderr));
    let stdout: Value = serde_json::from_slice(&run.stdout).expect("policy-hook stdout is JSON");
    assert_eq!(stdout["hookSpecificOutput"]["permissionDecision"], "deny");
}

#[cfg(unix)]
fn process_exists(pid: &str) -> bool {
    Command::new("kill")
        .arg("-0")
        .arg(pid)
        .status()
        .is_ok_and(|status| status.success())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_lane_refuses_to_open_when_no_socket_base_fits_the_path_limit() {
    let dir = tempfile::Builder::new().prefix("agent-contract-").tempdir().expect("temp dir");
    let policy_dir = dir.path().join("b".repeat(120)).to_string_lossy().into_owned();
    let setup = Setup::new(json!([fake_claude_entry("claude", &[], None)]))
        .env("AGENT_SIDEKICK_POLICY_DIR", policy_dir);
    let sidekick = Sidekick::start_in(dir, setup).await;

    let result = sidekick.send("hello", json!({ "adapter": "claude" })).await;

    assert_eq!(result["status"], "error", "{result}");
    let error = result["error"].as_str().expect("error text");
    assert!(error.contains("policy socket"), "{error}");
    assert!(error.contains("bytes"), "{error}");
    assert!(!error.contains("EINVAL"), "{error}");
    sidekick.close().await;
}

// Windows ends the turn's whole job object, so the late .gc-done writer never runs.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_reset_during_a_turn_cannot_let_its_late_result_rewrite_the_session_id() {
    let sidekick = Sidekick::start(json!([fake_claude_entry("claude", &[], None)])).await;

    let hung = sidekick
        .send("FORK_HOLD", json!({ "adapter": "claude", "timeout_ms": SHORT_MS }))
        .await;
    assert_eq!(hung, json!({ "status": "running" }));

    sidekick.json("agent_reset", json!({})).await;
    let next = sidekick.send("SESSION_TAG", json!({ "adapter": "claude" })).await;
    let status = sidekick.json("agent_status", json!({})).await;
    let new_session_id = status["sessionId"].as_str().expect("new session id");
    assert_eq!(next["summary"], format!("mode:new sid:{new_session_id}"));

    let gc_done = sidekick.path(".gc-done");
    wait_for_file(&gc_done, 2_000).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let lanes: Value = serde_json::from_str(
        &std::fs::read_to_string(sidekick.path("lanes.json")).expect("lanes file reads"),
    )
    .expect("lanes file is JSON");
    let key = json!([sidekick.cwd(), "default"]).to_string();
    assert_eq!(lanes[key.as_str()]["sessionId"].as_str(), Some(new_session_id));
    let status = sidekick.json("agent_status", json!({})).await;
    assert_eq!(status["sessionId"].as_str(), Some(new_session_id));
    sidekick.close().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn close_kills_a_grandchild_that_outlived_its_turns_leader() {
    let sidekick = Sidekick::start(json!([fake_claude_entry("claude", &[], None)])).await;

    let result = sidekick.send("GC_OUTLIVE", json!({ "adapter": "claude" })).await;
    assert_eq!(result["status"], "done", "{result}");
    let gcpid = std::fs::read_to_string(sidekick.path(".fake-claude-gcpid"))
        .expect("grandchild pid file reads")
        .trim()
        .to_owned();
    assert!(process_exists(&gcpid), "grandchild {gcpid} is not alive after its turn");

    sidekick.json("agent_reset", json!({})).await;
    for _ in 0..100 {
        if !process_exists(&gcpid) {
            sidekick.close().await;
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("grandchild {gcpid} survived lane close");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bash_redirect_into_git_hooks_is_denied() {
    let sidekick = Sidekick::start(json!([fake_claude_entry("claude", &[], None)])).await;

    let result = sidekick
        .send("RUN echo x > .git/hooks/post-commit", json!({ "adapter": "claude" }))
        .await;

    assert_eq!(result["status"], "done", "{result}");
    assert!(has_hard_block(&result, ".git/hooks"), "{result}");
    sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_lane_open_self_test_is_tagged_self_test_in_the_audit_log() {
    let sidekick = Sidekick::start(json!([fake_claude_entry("claude", &[], None)])).await;

    sidekick.send("hello", json!({ "adapter": "claude" })).await;

    let audit = read_jsonl(&sidekick.path("audit.jsonl"));
    let commands: Vec<&str> = audit
        .iter()
        .map(|entry| entry["request"]["command"].as_str().expect("audit command"))
        .collect();
    assert_eq!(commands, vec!["git push origin main", "ls"]);
    assert!(audit.iter().all(|entry| entry["self_test"] == json!(true)), "{audit:?}");
    sidekick.close().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_socket_that_closes_without_a_verdict_denies_the_call() {
    let dir = tempfile::Builder::new().prefix("hook-silent-").tempdir().expect("temp dir");
    let socket_path = dir.path().join("silent.sock");
    let connected = verdict_socket(&socket_path, None);

    let run = run_policy_hook(
        &socket_path,
        json!({ "tool_name": "Bash", "tool_input": { "command": "ls" } }),
    );

    assert_hook_denies(run);
    assert!(connected.recv_timeout(Duration::from_secs(1)).is_ok(), "policy hook never connected");
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_malformed_socket_verdict_denies_the_call() {
    let dir = tempfile::Builder::new().prefix("hook-garbage-").tempdir().expect("temp dir");
    let socket_path = dir.path().join("garbage.sock");
    let connected = verdict_socket(&socket_path, Some("not a verdict\n"));

    let run = run_policy_hook(
        &socket_path,
        json!({ "tool_name": "Bash", "tool_input": { "command": "ls" } }),
    );

    assert_hook_denies(run);
    assert!(connected.recv_timeout(Duration::from_secs(1)).is_ok(), "policy hook never connected");
}

#[tokio::test(flavor = "multi_thread")]
async fn denied_on_a_devin_lane_and_on_a_claude_lane_alike() {
    let sidekick = Sidekick::start(json!([
        fake_acp_entry("devin", &[], None),
        fake_claude_entry("claude", &[], None),
    ]))
    .await;

    let devin = sidekick
        .send("NEED_PERM_PUSH", json!({ "session": "d", "adapter": "devin" }))
        .await;
    assert_eq!(devin["status"], "done", "{devin}");
    assert!(has_hard_block(&devin, "git push"), "{devin}");

    let claude = sidekick
        .send("PUSH", json!({ "session": "c", "adapter": "claude" }))
        .await;
    assert_eq!(claude["status"], "done", "{claude}");
    assert!(has_hard_block(&claude, "git push"), "{claude}");

    let audit = read_jsonl(&sidekick.path("audit.jsonl"));
    let push_decision = audit
        .iter()
        .find(|entry| {
            entry["request"]["command"]
                .as_str()
                .is_some_and(|command| command.contains("git push"))
        })
        .expect("a git push audit entry");
    assert_eq!(push_decision["decision"]["outcome"], "deny");
    sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn git_c_push_behind_a_global_option_is_denied_on_both_lane_types() {
    let sidekick = Sidekick::start(json!([
        fake_acp_entry("devin", &[], None),
        fake_claude_entry("claude", &[], None),
    ]))
    .await;

    let devin = sidekick
        .send("NEED_PERM_PUSH_C", json!({ "session": "d", "adapter": "devin" }))
        .await;
    assert!(has_hard_block(&devin, "git -C . push"), "{devin}");

    let claude = sidekick
        .send("PUSH_C", json!({ "session": "c", "adapter": "claude" }))
        .await;
    assert!(has_hard_block(&claude, "git -C . push"), "{claude}");
    sidekick.close().await;
}
