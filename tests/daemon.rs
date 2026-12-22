#![cfg(unix)]

#[path = "support/stdio_client.rs"]
mod stdio_client;

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use rmcp::model::CallToolRequestParams;
use rmcp::service::{RoleClient, RunningService};
use serde_json::{json, Value};
use stdio_client::{fake_acp_entry, json_on, sidekick_bin, spawn_client, write_setup, Setup};

type Client = RunningService<RoleClient, ()>;

const LONG_IDLE_MS: u64 = 30_000;

struct Fixture {
    dir: tempfile::TempDir,
    env: Vec<(String, String)>,
}

impl Fixture {
    fn new(idle_exit_ms: u64) -> Self {
        let dir = tempfile::Builder::new().prefix("agent-daemon-").tempdir().expect("temp dir");
        let env = write_setup(
            dir.path(),
            Setup::new(json!([fake_acp_entry("fake", &[], None)])).config(json!({ "idle_exit_ms": idle_exit_ms })),
        );
        Fixture { dir, env }
    }

    async fn client(&self) -> Client {
        spawn_client(self.dir.path(), "connect", &self.env).await
    }

    fn cwd(&self) -> String {
        self.dir.path().to_string_lossy().into_owned()
    }

    fn state_dir(&self) -> PathBuf {
        self.dir.path().join("state")
    }

    fn socket(&self) -> PathBuf {
        self.state_dir().join("sidekick.sock")
    }

    fn config_path(&self) -> PathBuf {
        self.dir.path().join("config.json")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let Ok(output) = sidekick_command(self.dir.path(), &self.env, "status").output() else { return };
        let Ok(report) = String::from_utf8(output.stdout) else { return };
        let Some(pid) = report.lines().find_map(|line| line.strip_prefix("pid: ")?.parse::<u32>().ok()) else { return };
        if is_serve_process(pid, &self.config_path()) {
            unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
        }
    }
}

fn sidekick_command(dir: &Path, env: &[(String, String)], subcommand: &str) -> Command {
    let mut command = Command::new(sidekick_bin());
    command.arg(subcommand).current_dir(dir);
    for (key, value) in env {
        command.env(key, value);
    }
    command
}

fn status_output(dir: &Path, env: &[(String, String)]) -> std::process::Output {
    sidekick_command(dir, env, "status").output().expect("status runs")
}

fn status(dir: &Path, env: &[(String, String)]) -> String {
    String::from_utf8(status_output(dir, env).stdout).expect("status stdout is UTF-8")
}

fn serve_pid(report: &str) -> u32 {
    report
        .lines()
        .find_map(|line| line.strip_prefix("pid: "))
        .unwrap_or_else(|| panic!("status has no pid: {report}"))
        .parse()
        .expect("pid is a number")
}

#[cfg(target_os = "macos")]
const PS_ENV_FLAGS: &str = "axEww";
#[cfg(not(target_os = "macos"))]
const PS_ENV_FLAGS: &str = "axeww";

/// One `ps` line is `<pid> <binary> <args...> <ENV=value...>`: the environment follows the arguments.
fn is_serve_line(line: &str, config_path: &Path) -> bool {
    let mut tokens = line.split_whitespace().skip(1);
    let binary = sidekick_bin().to_string_lossy().into_owned();
    if tokens.next() != Some(binary.as_str()) || tokens.next() != Some("serve") {
        return false;
    }
    let config = format!("AGENT_SIDEKICK_CONFIG={}", config_path.to_string_lossy());
    tokens.any(|entry| entry == config)
}

fn is_serve_process(pid: u32, config_path: &Path) -> bool {
    serve_lines(config_path).iter().any(|(line_pid, _)| *line_pid == pid)
}

fn serve_lines(config_path: &Path) -> Vec<(u32, String)> {
    let output = Command::new("ps").args([PS_ENV_FLAGS, "-o", "pid=,command="]).output().expect("ps runs");
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| is_serve_line(line, config_path))
        .filter_map(|line| Some((line.split_whitespace().next()?.parse().ok()?, line.to_string())))
        .collect()
}

fn serve_count(config_path: &Path) -> usize {
    serve_lines(config_path).len()
}

async fn wait_until(what: &str, timeout: Duration, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    loop {
        if condition() {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn send_prompt(client: &Client, cwd: &str, session: &str, prompt: &str) -> Value {
    json_on(client, "agent_send", json!({ "prompt": prompt, "cwd": cwd, "session": session })).await
}

/// Starts an 800 ms turn and returns while it runs: agent_send blocks until the turn ends or
/// its timeout_ms passes, so a short timeout leaves the turn in flight.
async fn start_slow(client: &Client, cwd: &str) {
    let started = json_on(client, "agent_send", json!({ "prompt": "SLOW", "cwd": cwd, "session": "default", "timeout_ms": 50 })).await;
    assert_eq!(started["status"], "running", "{started}");
}

async fn tool_status(client: &Client, cwd: &str, session: &str) -> Value {
    json_on(client, "agent_status", json!({ "cwd": cwd, "session": session })).await
}

async fn wait_lane(client: &Client, cwd: &str, session: &str, timeout_ms: u64) -> Value {
    json_on(client, "agent_wait", json!({ "cwd": cwd, "session": session, "timeout_ms": timeout_ms })).await
}

fn has_line(report: &str, expected: &str) -> bool {
    report.lines().any(|line| line == expected)
}

#[tokio::test(flavor = "multi_thread")]
async fn two_connects_get_separate_lanes() {
    let fixture = Fixture::new(LONG_IDLE_MS);
    let first = fixture.client().await;
    let second = fixture.client().await;

    send_prompt(&first, &fixture.cwd(), "default", "hello").await;
    let seen = tool_status(&second, &fixture.cwd(), "default").await;

    assert_eq!(seen["state"], "none");
    let report = status(fixture.dir.path(), &fixture.env);
    assert!(has_line(&report, "connections: 2"), "{report}");

    first.cancel().await.expect("first client closes");
    second.cancel().await.expect("second client closes");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_closed_owner_lane_is_adopted_by_the_next() {
    let fixture = Fixture::new(LONG_IDLE_MS);
    let first = fixture.client().await;
    send_prompt(&first, &fixture.cwd(), "default", "hello").await;
    let before = tool_status(&first, &fixture.cwd(), "default").await;
    first.cancel().await.expect("first client closes");

    let second = fixture.client().await;
    let adopted = tool_status(&second, &fixture.cwd(), "default").await;

    assert_eq!(adopted["sessionId"], before["sessionId"]);
    second.cancel().await.expect("second client closes");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_in_flight_survives_its_owner_closing() {
    let fixture = Fixture::new(LONG_IDLE_MS);
    let first = fixture.client().await;
    start_slow(&first, &fixture.cwd()).await;
    first.cancel().await.expect("first client closes");

    let second = fixture.client().await;
    let running = tool_status(&second, &fixture.cwd(), "default").await;
    assert_eq!(running["state"], "running");
    let done = wait_lane(&second, &fixture.cwd(), "default", 5_000).await;
    assert_eq!(done["status"], "done");

    second.cancel().await.expect("second client closes");
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_first_connects_leave_one_serve() {
    let fixture = Fixture::new(LONG_IDLE_MS);
    let (first, second) = tokio::join!(fixture.client(), fixture.client());

    // The serve that lost the lock exits only after its next 100 ms probe finds the winner.
    wait_until("one serve", Duration::from_secs(3), || serve_count(&fixture.config_path()) == 1).await;

    first.cancel().await.expect("first client closes");
    second.cancel().await.expect("second client closes");
}

#[tokio::test(flavor = "multi_thread")]
async fn idle_exit_removes_the_socket() {
    let fixture = Fixture::new(200);
    let client = fixture.client().await;
    client.cancel().await.expect("client closes");

    wait_until("serve to exit", Duration::from_secs(3), || serve_count(&fixture.config_path()) == 0).await;

    assert!(!fixture.socket().exists());
    assert_eq!(serve_count(&fixture.config_path()), 0);
    assert_eq!(status(fixture.dir.path(), &fixture.env).trim(), "not running");
}

#[tokio::test(flavor = "multi_thread")]
async fn idle_exit_waits_for_a_turn_in_flight() {
    let fixture = Fixture::new(200);
    let first = fixture.client().await;
    start_slow(&first, &fixture.cwd()).await;
    let pid_before = serve_pid(&status(fixture.dir.path(), &fixture.env));
    first.cancel().await.expect("first client closes");

    let closed_at = Instant::now();
    while closed_at.elapsed() < Duration::from_millis(500) {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let second = fixture.client().await;
    let report = status(fixture.dir.path(), &fixture.env);
    assert_eq!(serve_pid(&report), pid_before);
    let done = wait_lane(&second, &fixture.cwd(), "default", 5_000).await;
    assert_eq!(done["status"], "done");

    second.cancel().await.expect("second client closes");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_newer_hello_drains_only_after_the_turn() {
    let fixture = Fixture::new(LONG_IDLE_MS);
    let client = fixture.client().await;
    start_slow(&client, &fixture.cwd()).await;
    let pid_before = serve_pid(&status(fixture.dir.path(), &fixture.env));

    let mut stream = UnixStream::connect(fixture.socket()).expect("socket connects");
    stream.write_all(b"{\"hello\":\"999.0.0\"}\n").expect("hello writes");
    drop(stream);

    let report = status(fixture.dir.path(), &fixture.env);
    assert_eq!(serve_pid(&report), pid_before);
    assert!(has_line(&report, "turns in flight: 1"), "{report}");
    let done = wait_lane(&client, &fixture.cwd(), "default", 5_000).await;
    assert_eq!(done["status"], "done");

    wait_until("the drained serve to exit", Duration::from_secs(3), || !is_serve_process(pid_before, &fixture.config_path())).await;
    client.cancel().await.expect("client closes");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stale_socket_file_is_replaced() {
    let fixture = Fixture::new(LONG_IDLE_MS);
    fs::create_dir(fixture.state_dir()).expect("state dir");
    fs::set_permissions(fixture.state_dir(), fs::Permissions::from_mode(0o700)).expect("state dir mode");
    let listener = UnixListener::bind(fixture.socket()).expect("stale socket binds");
    drop(listener);

    let client = fixture.client().await;
    let answer = tool_status(&client, &fixture.cwd(), "default").await;

    assert_eq!(answer["state"], "none");
    client.cancel().await.expect("client closes");
}

#[tokio::test(flavor = "multi_thread")]
async fn status_prints_counts_without_folder_names() {
    let fixture = Fixture::new(LONG_IDLE_MS);
    let secret_dir = fixture.dir.path().join("secret-folder-xyz");
    fs::create_dir(&secret_dir).expect("secret folder");
    let client = fixture.client().await;

    send_prompt(&client, &secret_dir.to_string_lossy(), "secret-lane-xyz", "hello").await;
    let report = status(fixture.dir.path(), &fixture.env);

    assert!(has_line(&report, "lanes: 1 (0 orphaned)"), "{report}");
    assert!(!report.contains("secret-folder-xyz"), "{report}");
    assert!(!report.contains("secret-lane-xyz"), "{report}");
    client.cancel().await.expect("client closes");
}

#[tokio::test(flavor = "multi_thread")]
async fn socket_is_0600_inside_a_0700_dir() {
    let fixture = Fixture::new(LONG_IDLE_MS);
    let client = fixture.client().await;

    let socket_mode = fs::metadata(fixture.socket()).expect("socket metadata").permissions().mode() & 0o777;
    let state_mode = fs::metadata(fixture.state_dir()).expect("state metadata").permissions().mode() & 0o777;

    assert_eq!(socket_mode, 0o600);
    assert_eq!(state_mode, 0o700);
    client.cancel().await.expect("client closes");
}

#[tokio::test(flavor = "multi_thread")]
async fn serve_refuses_a_0755_socket_dir() {
    let fixture = Fixture::new(LONG_IDLE_MS);
    fs::create_dir(fixture.state_dir()).expect("state dir");
    fs::set_permissions(fixture.state_dir(), fs::Permissions::from_mode(0o755)).expect("state dir mode");
    let mut child = sidekick_command(fixture.dir.path(), &fixture.env, "serve")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("serve starts");

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if child.try_wait().expect("serve status").is_some() {
            let output = child.wait_with_output().expect("serve output");
            assert_eq!(output.status.code(), Some(1));
            let stderr = String::from_utf8(output.stderr).expect("serve stderr is UTF-8");
            assert!(stderr.contains("mode 755"), "{stderr}");
            break;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("serve did not exit within 5 s");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn restart_drains_and_a_connected_session_re_dials_the_new_server() {
    let fixture = Fixture::new(LONG_IDLE_MS);
    let client = fixture.client().await;
    let pid_before = serve_pid(&status(fixture.dir.path(), &fixture.env));

    let restart = sidekick_command(fixture.dir.path(), &fixture.env, "restart").output().expect("restart runs");
    assert!(restart.status.success(), "restart failed: {}", String::from_utf8_lossy(&restart.stderr));
    wait_until("a new server", Duration::from_secs(5), || {
        serve_lines(&fixture.config_path()).iter().any(|(pid, _)| *pid != pid_before)
    })
    .await;

    let answer = tool_status(&client, &fixture.cwd(), "default").await;
    assert_eq!(answer["state"], "none");
    assert_ne!(serve_pid(&status(fixture.dir.path(), &fixture.env)), pid_before);
    client.cancel().await.expect("client closes");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_in_flight_when_the_server_crashes_gets_an_error_not_a_hang() {
    let fixture = Fixture::new(LONG_IDLE_MS);
    let client = fixture.client().await;
    start_slow(&client, &fixture.cwd()).await;
    let Value::Object(args) = json!({ "cwd": fixture.cwd(), "session": "default", "timeout_ms": 30_000 }) else { unreachable!() };
    let waiting = client.call_tool(CallToolRequestParams::new("agent_wait".to_owned()).with_arguments(args));

    let pid = serve_pid(&status(fixture.dir.path(), &fixture.env));

    let started = Instant::now();
    let (answer, ()) = tokio::join!(waiting, async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
    });

    let error = answer.expect_err("the dropped call reports an error");
    assert!(error.to_string().contains("agent-sidekick restarted"), "{error}");
    assert!(started.elapsed() < Duration::from_secs(5), "took {:?}", started.elapsed());
    let after = tool_status(&client, &fixture.cwd(), "default").await;
    assert_eq!(after["state"], "none");
    client.cancel().await.expect("client closes");
}

#[tokio::test(flavor = "multi_thread")]
async fn restart_lets_a_turn_in_flight_finish() {
    // idle_exit_ms 400 makes serve check every 100 ms, so the drain starts while the turn runs.
    let fixture = Fixture::new(400);
    let client = fixture.client().await;
    start_slow(&client, &fixture.cwd()).await;
    let pid_before = serve_pid(&status(fixture.dir.path(), &fixture.env));

    let restart = sidekick_command(fixture.dir.path(), &fixture.env, "restart").output().expect("restart runs");
    assert_eq!(String::from_utf8_lossy(&restart.stdout).trim(), "draining: exits after 1 turns in flight finish");

    let done = wait_lane(&client, &fixture.cwd(), "default", 5_000).await;
    assert_eq!(done["status"], "done");
    // The session stays connected through the drain: a call after the turn still answers, from
    // the draining server (idle lane) or, once it exits, the re-dialled one (no lane).
    let after = tool_status(&client, &fixture.cwd(), "default").await;
    assert!(after["state"] == "idle" || after["state"] == "none", "{after}");
    wait_until("the drained serve to exit", Duration::from_secs(3), || !is_serve_process(pid_before, &fixture.config_path())).await;
    let _ = client.cancel().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn status_without_a_server_prints_not_running() {
    let fixture = Fixture::new(LONG_IDLE_MS);

    let output = status_output(fixture.dir.path(), &fixture.env);

    assert_eq!(String::from_utf8(output.stdout).expect("status stdout is UTF-8").trim(), "not running");
    assert_eq!(output.status.code(), Some(1));
}

#[test]
fn pi_extension_prints_the_extension_source() {
    let output = Command::new(sidekick_bin()).arg("pi-extension").output().expect("pi-extension runs");
    assert!(output.status.success(), "{output:?}");
    let source = include_str!("../extensions/pi/agent-sidekick.ts");
    assert_eq!(String::from_utf8(output.stdout).expect("the source is UTF-8"), source);
}
