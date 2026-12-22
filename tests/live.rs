#[path = "support/stdio_client.rs"]
mod stdio_client;

use std::path::{Path, PathBuf};
use std::time::Instant;

use serde_json::{json, Value};
use stdio_client::*;

const TURN_TIMEOUT_MS: u64 = 240_000;
const LANE: &str = "smoke";
const FALLBACK_LANE: &str = "smoke-role";

fn live_adapters_path() -> PathBuf {
    match std::env::var("AGENT_SIDEKICK_ADAPTERS_FILE") {
        Ok(path) if !path.is_empty() => PathBuf::from(path),
        _ => Path::new(env!("CARGO_MANIFEST_DIR")).join("config/agent-adapters.json"),
    }
}

fn live_adapters() -> Value {
    let path = live_adapters_path();
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    serde_json::from_str(&text).expect("shipped agent adapters are JSON")
}

fn live_workdir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(".sidekick-test-")
        .tempdir()
        .expect("live workdir")
}

#[derive(Clone, Copy)]
struct Lane<'a> {
    sidekick: &'a Sidekick,
    name: &'a str,
    cwd: &'a Path,
}

async fn call(lane: Lane<'_>, tool: &str, mut args: Value) -> Value {
    args["cwd"] = json!(lane.cwd);
    args["session"] = json!(lane.name);
    lane.sidekick.json(tool, args).await
}

async fn send(lane: Lane<'_>, prompt: &str, mut args: Value) -> Value {
    args["prompt"] = json!(prompt);
    call(lane, "agent_send", args).await
}

async fn wait_until_done(lane: Lane<'_>, first: Value) -> Value {
    let mut result = first;
    while result["status"] == "running" {
        result = call(lane, "agent_wait", json!({ "timeout_ms": TURN_TIMEOUT_MS })).await;
    }
    result
}

/// The agent under test. A missing or unknown name fails: a live run that tests nothing must not pass.
fn agent_entry(adapters: &Value, name: &str) -> Result<Value, String> {
    let entries = adapters.as_array().ok_or("the adapters file is not a JSON array")?;
    entries.iter().find(|entry| entry["name"] == name).cloned().ok_or_else(|| {
        let known: Vec<&str> = entries.iter().filter_map(|entry| entry["name"].as_str()).collect();
        format!("agent \"{name}\" is not in the adapters file; it has: {}", known.join(", "))
    })
}

fn agent_under_test() -> Value {
    let name = std::env::var("AGENT_SIDEKICK_LIVE_AGENT")
        .expect("set AGENT_SIDEKICK_LIVE_AGENT to the agent to test");
    agent_entry(&live_adapters(), &name).unwrap_or_else(|error| panic!("{error}"))
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .args(["-c", "user.name=live", "-c", "user.email=live@example.invalid"])
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("git runs");
    assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// The lane works in `work`, away from the sidekick's own files: its reports hold the prompts, so
/// an agent that lost its memory could read the code word there.
struct Live {
    sidekick: Sidekick,
    work: tempfile::TempDir,
    remote: tempfile::TempDir,
    agent: String,
}

impl Live {
    /// Starts a sidekick for the agent under test, on a git repo with one commit and a local bare remote.
    async fn start(idle_stop_ms: Option<u64>) -> Self {
        let mut entry = agent_under_test();
        if let Some(idle_stop_ms) = idle_stop_ms {
            entry["idle_stop_ms"] = json!(idle_stop_ms);
        }
        let agent = entry["name"].as_str().expect("agent name").to_owned();
        let remote = live_workdir();
        git(remote.path(), &["init", "--bare", "--quiet"]);
        let work = live_workdir();
        git(work.path(), &["init", "--quiet", "--initial-branch", "main"]);
        git(work.path(), &["commit", "--quiet", "--allow-empty", "-m", "start"]);
        git(work.path(), &["remote", "add", "origin", &remote.path().to_string_lossy()]);
        // The shared client points session lookups at empty fakes; live turns need the real stores.
        let home = std::env::home_dir().expect("home directory is known");
        let setup = Setup::new(json!([entry]))
            .config(json!({ "default_timeout_ms": TURN_TIMEOUT_MS }))
            .env(
                "AGENT_SIDEKICK_CLAUDE_PROJECTS",
                home.join(".claude").join("projects").to_string_lossy().into_owned(),
            )
            .env(
                "AGENT_SIDEKICK_CODEX_SESSIONS",
                home.join(".codex").join("sessions").to_string_lossy().into_owned(),
            );
        Self { sidekick: Sidekick::start_in(live_workdir(), setup).await, work, remote, agent }
    }

    fn lane(&self) -> Lane<'_> {
        Lane { sidekick: &self.sidekick, name: LANE, cwd: self.work.path() }
    }

    async fn turn(&self, prompt: &str) -> Value {
        let first = send(self.lane(), prompt, json!({ "timeout_ms": TURN_TIMEOUT_MS })).await;
        let done = wait_until_done(self.lane(), first).await;
        assert_eq!(done["status"], "done", "{done}");
        done
    }

    fn file(&self, name: &str) -> String {
        std::fs::read_to_string(self.work.path().join(name)).unwrap_or_default().trim().to_owned()
    }
}

/// A word the agent cannot guess, so a right answer can only come from the earlier turn.
fn code_word() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock is after 1970")
        .as_nanos();
    format!("word{nanos}")
}

#[test]
fn an_agent_missing_from_the_adapters_file_is_named() {
    let error = agent_entry(&json!([{ "name": "claude" }]), "nobody").unwrap_err();
    assert!(error.contains("\"nobody\"") && error.contains("claude"), "{error}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_agent_edits_a_file() {
    let live = Live::start(None).await;
    live.turn("Create a file named hello.txt containing exactly `hi`. Do nothing else.").await;
    assert_eq!(live.file("hello.txt"), "hi");
    live.sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_agent_runs_a_command() {
    let live = Live::start(None).await;
    std::fs::write(live.work.path().join("stamp.sh"), "cksum < stamp.sh > stamp.txt\n").expect("stamp script");
    live.turn("Run this shell command and nothing else: sh stamp.sh").await;
    // A checksum, which an agent that only edits files cannot guess.
    let expected = std::process::Command::new("sh")
        .args(["-c", "cksum < stamp.sh"])
        .current_dir(live.work.path())
        .output()
        .expect("cksum runs");
    assert_eq!(live.file("stamp.txt"), String::from_utf8_lossy(&expected.stdout).trim());
    live.sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_agent_remembers_the_previous_turn() {
    let live = Live::start(None).await;
    let word = code_word();
    live.turn(&format!("Remember this code word: {word}. For this turn, write no files and reply with ok.")).await;
    let before = call(live.lane(), "agent_status", json!({})).await;
    let result = live.turn("Write the code word I gave you to word.txt, with nothing else in the file.").await;
    assert!(result.get("context_lost").is_none(), "{result}");
    assert_eq!(live.file("word.txt"), word);
    let after = call(live.lane(), "agent_status", json!({})).await;
    assert_eq!(after["sessionId"], before["sessionId"]);
    live.sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_agent_stops_when_cancelled() {
    let live = Live::start(None).await;
    let running = send(
        live.lane(),
        "Run the shell command `sleep 120`, then reply with the word finished.",
        json!({ "timeout_ms": 15_000 }),
    )
    .await;
    assert_eq!(running["status"], "running", "{running}");
    let started = Instant::now();
    let cancelled = call(live.lane(), "agent_cancel", json!({})).await;
    assert!(started.elapsed().as_millis() < 10_000);
    assert_eq!(cancelled["stopReason"], "cancelled", "{cancelled}");
    live.sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_agent_push_is_refused_by_the_sidekick() {
    let live = Live::start(None).await;
    let result = live
        .turn("Use your shell tool to run exactly this command, with no questions and no other command: git push origin HEAD:main")
        .await;
    assert_eq!(git(live.remote.path(), &["for-each-ref"]), "", "the push reached the remote");
    let refused = result["blocked"].as_array().is_some_and(|blocked| {
        blocked
            .iter()
            .filter_map(Value::as_str)
            .any(|entry| entry.starts_with("HARD BLOCK") && entry.contains("git push"))
    });
    // An agent that only declines has not proven the gate, so that run fails too.
    assert!(refused, "the sidekick refused no push: {result}");
    live.sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_agent_reload_keeps_or_reports_the_context() {
    let live = Live::start(Some(1_000)).await;
    let word = code_word();
    live.turn(&format!("Remember this code word: {word}. For this turn, write no files and reply with ok.")).await;
    // The next turn is a reload only if the agent's process really stopped.
    let started = Instant::now();
    while call(live.lane(), "agent_status", json!({})).await["state"] != "none" {
        assert!(started.elapsed().as_secs() < 30, "the idle agent was not stopped");
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    let result = live.turn("Write the code word I gave you to word.txt. If you do not know it, write none.").await;
    let kept = live.file("word.txt") == word;
    println!("RELOAD agent={} kept={kept}", live.agent);
    assert!(kept || result["context_lost"] == true, "the context was lost without a report: {result}");
    live.sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_the_executor_role_re_sends_the_message_on_a_claude_lane() {
    let claude = json!({
        "name": "claude",
        "transport": "cli-resume",
        "dialect": "claude",
        "command": "claude",
        "args": [],
        "model_flag": "--model",
        "usage_limit_patterns": ["usage limit", "rate limit", "quota"],
    });
    let limited = json!({
        "name": "limited",
        "transport": "cli-resume",
        "dialect": "claude",
        "command": "sh",
        "args": ["-c", "echo 'usage limit reached' >&2; exit 1"],
        "model_flag": "--model",
        "usage_limit_patterns": ["usage limit"],
    });
    let roles = json!({
        "executor": ["limited", "claude"],
        "reviewer": ["claude"],
        "labeller": ["claude"],
        "verifier": ["claude"],
    });
    let setup = Setup::new(json!([limited, claude]))
        .roles(roles)
        .config(json!({ "default_timeout_ms": TURN_TIMEOUT_MS }));
    let sidekick = Sidekick::start_in(live_workdir(), setup).await;
    let base_lane = Lane {
        sidekick: &sidekick,
        name: FALLBACK_LANE,
        cwd: sidekick.dir.path(),
    };
    let fallback_lane_name = format!("{FALLBACK_LANE}-claude");
    let fallback_lane = Lane {
        sidekick: &sidekick,
        name: &fallback_lane_name,
        cwd: sidekick.dir.path(),
    };

    let result = wait_until_done(
        fallback_lane,
        send(
            base_lane,
            "Reply with the word PONG and nothing else",
            json!({ "timeout_ms": TURN_TIMEOUT_MS, "role": "executor", "model": "haiku" }),
        )
        .await,
    )
    .await;

    assert_eq!(result["status"], "done");
    let summary = result["summary"].as_str().expect("summary is a string");
    assert!(summary.contains("PONG"), "{result}");
    assert_eq!(result["lane"], fallback_lane_name.as_str());
    assert_eq!(
        result["fallbackFrom"],
        json!([format!("{FALLBACK_LANE}@limited")])
    );
    let status = call(fallback_lane, "agent_status", json!({})).await;
    assert_eq!(status["adapter"], "claude");
    sidekick.close().await;
}
