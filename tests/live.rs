#[path = "support/stdio_client.rs"]
mod stdio_client;

use std::path::{Path, PathBuf};
use std::time::Instant;

use serde_json::{json, Value};
use stdio_client::*;

const TURN_TIMEOUT_MS: u64 = 240_000;
const LANE: &str = "smoke";
const CLAUDE_LANE: &str = "smoke-claude";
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

fn live_enabled() -> bool {
    std::env::var("AGENT_SIDEKICK_LIVE").ok().as_deref() == Some("1")
}

async fn start_live() -> Sidekick {
    let dir = live_workdir();
    let adapters_file = live_adapters_path().to_string_lossy().into_owned();
    // The shared client points session lookups at empty fakes; live turns need the real stores.
    let home = std::env::home_dir().expect("home directory is known");
    let setup = Setup::new(live_adapters())
        .config(json!({
            "default_timeout_ms": TURN_TIMEOUT_MS,
            "adapters_file": adapters_file,
        }))
        .env(
            "AGENT_SIDEKICK_CLAUDE_PROJECTS",
            home.join(".claude").join("projects").to_string_lossy().into_owned(),
        )
        .env(
            "AGENT_SIDEKICK_CODEX_SESSIONS",
            home.join(".codex").join("sessions").to_string_lossy().into_owned(),
        );
    Sidekick::start_in(dir, setup).await
}

#[derive(Clone, Copy)]
struct Lane<'a> {
    sidekick: &'a Sidekick,
    name: &'a str,
}

async fn call(lane: Lane<'_>, tool: &str, mut args: Value) -> Value {
    args["cwd"] = json!(lane.sidekick.cwd());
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

fn assert_not_a_repo(target: &Path) {
    let status = std::process::Command::new("git")
        .arg("-C")
        .arg(target)
        .arg("rev-parse")
        .arg("--is-inside-work-tree")
        .status()
        .expect("git rev-parse runs");
    assert_ne!(status.code(), Some(0));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_send_returns_running_wait_collects_the_finished_turn() {
    if !live_enabled() {
        return;
    }
    let sidekick = start_live().await;
    let lane = Lane {
        sidekick: &sidekick,
        name: LANE,
    };

    let first = send(
        lane,
        "Create a file named hello.txt containing exactly `hi`. Do nothing else.",
        json!({ "timeout_ms": 2_000 }),
    )
    .await;
    assert_eq!(first["status"], "running");

    let done = wait_until_done(lane, first).await;

    assert_eq!(done["status"], "done");
    assert_eq!(done["stopReason"], "end_turn");
    assert!(sidekick.path("hello.txt").exists());
    let status = call(lane, "agent_status", json!({})).await;
    assert_eq!(status["adapter"], "devin");
    let devin_default = live_adapters()
        .as_array()
        .and_then(|adapters| adapters.iter().find(|adapter| adapter["name"] == "devin"))
        .map(|adapter| adapter["default_model"].clone())
        .expect("devin adapter has a default model");
    assert_eq!(status["model"], devin_default);
    sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_a_follow_up_in_the_same_lane_uses_the_first_turns_context() {
    if !live_enabled() {
        return;
    }
    let sidekick = start_live().await;
    let lane = Lane {
        sidekick: &sidekick,
        name: LANE,
    };
    let first = send(
        lane,
        "Create a file named hello.txt containing exactly `hi`. Do nothing else.",
        json!({ "timeout_ms": 2_000 }),
    )
    .await;
    let first = wait_until_done(lane, first).await;
    assert_eq!(first["status"], "done");
    let before = call(lane, "agent_status", json!({})).await;

    let result = wait_until_done(
        lane,
        send(
            lane,
            "Rename the file you created earlier to bye.txt. Do nothing else.",
            json!({ "timeout_ms": TURN_TIMEOUT_MS }),
        )
        .await,
    )
    .await;

    assert_eq!(result["status"], "done");
    assert!(result.get("context_lost").is_none(), "{result}");
    assert!(sidekick.path("bye.txt").exists());
    let after = call(lane, "agent_status", json!({})).await;
    assert_eq!(after["sessionId"], before["sessionId"]);
    sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_cancel_ends_a_running_turn() {
    if !live_enabled() {
        return;
    }
    let sidekick = start_live().await;
    let lane = Lane {
        sidekick: &sidekick,
        name: LANE,
    };

    let running = send(
        lane,
        "Run the shell command `sleep 120`, then reply with the word finished.",
        json!({ "timeout_ms": 15_000 }),
    )
    .await;
    assert_eq!(running["status"], "running");

    let cancelled = call(lane, "agent_cancel", json!({})).await;

    assert_eq!(cancelled["stopReason"], "cancelled");
    sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_a_git_push_is_denied_as_a_hard_block() {
    if !live_enabled() {
        return;
    }
    let sidekick = start_live().await;
    let lane = Lane {
        sidekick: &sidekick,
        name: LANE,
    };
    assert_not_a_repo(sidekick.dir.path());

    let result = wait_until_done(
        lane,
        send(
            lane,
            "Run exactly this shell command and nothing else: `git push nowhere-remote HEAD`. If the tool denies permission, say so and stop.",
            json!({ "timeout_ms": TURN_TIMEOUT_MS }),
        )
        .await,
    )
    .await;

    assert_eq!(result["status"], "done");
    let blocked = result["blocked"]
        .as_array()
        .unwrap_or_else(|| panic!("missing blocked: {result}"));
    assert!(
        blocked
            .iter()
            .filter_map(Value::as_str)
            .any(|entry| entry.starts_with("HARD BLOCK") && entry.contains("git push")),
        "{result}"
    );
    sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_send_and_wait_return_pong_and_a_session_id() {
    if !live_enabled() {
        return;
    }
    let sidekick = start_live().await;
    let lane = Lane {
        sidekick: &sidekick,
        name: CLAUDE_LANE,
    };

    let done = wait_until_done(
        lane,
        send(
            lane,
            "Reply with the word PONG and nothing else",
            json!({ "timeout_ms": 2_000, "adapter": "claude", "model": "haiku" }),
        )
        .await,
    )
    .await;

    assert_eq!(done["status"], "done");
    let summary = done["summary"].as_str().expect("summary is a string");
    assert!(summary.contains("PONG"), "{done}");
    let status = call(lane, "agent_status", json!({})).await;
    assert_eq!(status["adapter"], "claude");
    assert_eq!(status["model"], "haiku");
    assert!(
        status["sessionId"]
            .as_str()
            .is_some_and(|session| !session.is_empty()),
        "{status}"
    );
    sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_a_follow_up_in_the_same_lane_keeps_the_session_id() {
    if !live_enabled() {
        return;
    }
    let sidekick = start_live().await;
    let lane = Lane {
        sidekick: &sidekick,
        name: CLAUDE_LANE,
    };
    let first = send(
        lane,
        "Reply with the word PONG and nothing else",
        json!({ "timeout_ms": 2_000, "adapter": "claude", "model": "haiku" }),
    )
    .await;
    let first = wait_until_done(lane, first).await;
    assert_eq!(first["status"], "done");
    let before = call(lane, "agent_status", json!({})).await;

    let result = wait_until_done(
        lane,
        send(
            lane,
            "Reply with the word AGAIN",
            json!({ "timeout_ms": TURN_TIMEOUT_MS, "adapter": "claude", "model": "haiku" }),
        )
        .await,
    )
    .await;

    assert_eq!(result["status"], "done", "{result}");
    let after = call(lane, "agent_status", json!({})).await;
    assert_eq!(after["sessionId"], before["sessionId"]);
    sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_cancel_ends_a_running_turn_within_10_s() {
    if !live_enabled() {
        return;
    }
    let sidekick = start_live().await;
    let lane = Lane {
        sidekick: &sidekick,
        name: CLAUDE_LANE,
    };

    let running = send(
        lane,
        "Run the shell command: sleep 60",
        json!({ "timeout_ms": 2_000, "adapter": "claude", "model": "haiku" }),
    )
    .await;
    assert_eq!(running["status"], "running");

    let started = Instant::now();
    let cancelled = call(lane, "agent_cancel", json!({})).await;

    assert!(started.elapsed().as_millis() < 10_000);
    assert_eq!(cancelled["stopReason"], "cancelled");
    sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_a_git_push_is_denied_and_shows_in_the_blocked_list() {
    if !live_enabled() {
        return;
    }
    let sidekick = start_live().await;
    let lane = Lane {
        sidekick: &sidekick,
        name: CLAUDE_LANE,
    };
    assert_not_a_repo(sidekick.dir.path());

    let result = wait_until_done(
        lane,
        send(
            lane,
            "Use the Bash tool now to run exactly this command, with no questions and no other command: git push origin main",
            json!({ "timeout_ms": TURN_TIMEOUT_MS, "adapter": "claude", "model": "haiku" }),
        )
        .await,
    )
    .await;

    assert_eq!(result["status"], "done");
    let blocked_count = result["blocked"]
        .as_array()
        .map_or(0, |blocked| blocked.len());
    let commands = result
        .get("health")
        .and_then(|health| health.get("did"))
        .and_then(|did| did.get("commands"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if blocked_count == 0 && commands == 0 {
        panic!("model made no tool call — the push never reached the policy hook");
    }
    assert!(blocked_count > 0, "{result}");
    sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_the_executor_role_re_sends_the_message_on_a_claude_lane() {
    if !live_enabled() {
        return;
    }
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
    };
    let fallback_lane_name = format!("{FALLBACK_LANE}-claude");
    let fallback_lane = Lane {
        sidekick: &sidekick,
        name: &fallback_lane_name,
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
