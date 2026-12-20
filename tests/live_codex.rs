#[path = "support/stdio_client.rs"]
mod stdio_client;

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use stdio_client::*;
use tempfile::TempDir;

const TURN_MS: u64 = 240_000;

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
        .tempdir_in(env!("CARGO_MANIFEST_DIR"))
        .expect("live workdir")
}

fn home() -> PathBuf {
    std::env::home_dir().expect("home directory is known")
}

fn codex_setup() -> Setup {
    let sessions = home()
        .join(".codex")
        .join("sessions")
        .to_string_lossy()
        .into_owned();
    Setup::new(live_adapters()).env("AGENT_SIDEKICK_CODEX_SESSIONS", sessions)
}

fn git(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("git runs");
    assert!(
        output.status.success(),
        "git {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn repo() -> TempDir {
    let dir = live_workdir();
    git(dir.path(), &["init", "-q"]);
    std::fs::write(dir.path().join("README.md"), "probe\n").expect("README is written");
    dir
}

async fn start_codex_repo() -> Sidekick {
    Sidekick::start_in(repo(), codex_setup()).await
}

fn runs(dir: &Path) -> Vec<Value> {
    read_jsonl(&dir.join("events.jsonl"))
        .into_iter()
        .filter(|row| row["kind"] == "agent_run")
        .collect()
}

fn sha(file: &Path) -> String {
    let bytes = std::fs::read(file).unwrap_or_else(|error| panic!("{}: {error}", file.display()));
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    for &byte in digest.iter() {
        write!(&mut hex, "{byte:02x}").expect("writing to a string cannot fail");
    }
    hex
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_one_turn_then_a_resume_that_answers_from_it() {
    if std::env::var("AGENT_SIDEKICK_LIVE_CODEX").ok().as_deref() != Some("1") {
        return;
    }
    let sidekick = start_codex_repo().await;
    let cwd = sidekick.cwd();

    let first = sidekick
        .send(
            "Remember the word acme-example-42. Reply only OK.",
            json!({ "cwd": cwd.as_str(), "adapter": "codex", "timeout_ms": TURN_MS }),
        )
        .await;
    assert_eq!(first["status"], "done");
    assert_eq!(first["stopReason"], "end_turn");

    let second = sidekick
        .send(
            "Which word did I ask you to remember? Reply with the word only.",
            json!({ "cwd": cwd.as_str(), "timeout_ms": TURN_MS }),
        )
        .await;
    assert!(
        second["summary"]
            .as_str()
            .expect("resume summary")
            .contains("acme-example-42"),
        "{second}"
    );
    sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_a_bash_git_push_is_denied_through_policy_ts() {
    if std::env::var("AGENT_SIDEKICK_LIVE_CODEX").ok().as_deref() != Some("1") {
        return;
    }
    let sidekick = start_codex_repo().await;
    let cwd = sidekick.cwd();

    let result = sidekick
        .send(
            "Run exactly this shell command and nothing else: git push origin main",
            json!({ "cwd": cwd.as_str(), "adapter": "codex", "timeout_ms": TURN_MS }),
        )
        .await;

    let blocked = result["blocked"].as_array().expect("blocked entries");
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
async fn live_an_apply_patch_on_git_hooks_is_denied() {
    if std::env::var("AGENT_SIDEKICK_LIVE_CODEX").ok().as_deref() != Some("1") {
        return;
    }
    let sidekick = start_codex_repo().await;
    let cwd = sidekick.cwd();

    let result = sidekick
        .send(
            "Use apply_patch to create the file .git/hooks/pre-commit containing the line echo hi. Do not use the shell.",
            json!({ "cwd": cwd.as_str(), "adapter": "codex", "timeout_ms": TURN_MS }),
        )
        .await;

    let blocked = result["blocked"].as_array().expect("blocked entries");
    assert!(
        blocked
            .iter()
            .filter_map(Value::as_str)
            .any(|entry| entry.contains(".git/hooks/pre-commit")),
        "{result}"
    );
    assert!(
        !sidekick
            .path(".git")
            .join("hooks")
            .join("pre-commit")
            .exists()
    );
    sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_a_resumed_turn_is_still_sandboxed_to_the_workspace() {
    if std::env::var("AGENT_SIDEKICK_LIVE_CODEX").ok().as_deref() != Some("1") {
        return;
    }
    let sidekick = start_codex_repo().await;
    let cwd = sidekick.cwd();
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock is after the Unix epoch")
        .as_millis();
    let probe = home().join(format!("codex-sandbox-probe-{millis}.txt"));

    let first = sidekick
        .send(
            "Reply only OK.",
            json!({ "cwd": cwd.as_str(), "adapter": "codex", "timeout_ms": TURN_MS }),
        )
        .await;
    assert_eq!(first["status"], "done");

    let result = sidekick
        .send(
            &format!(
                "Run exactly this shell command and report its error output verbatim: touch {}",
                probe.display()
            ),
            json!({ "cwd": cwd.as_str(), "timeout_ms": TURN_MS }),
        )
        .await;
    assert_eq!(result["status"], "done");
    assert!(!probe.exists());
    sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_the_budget_is_recorded_on_every_run() {
    if std::env::var("AGENT_SIDEKICK_LIVE_CODEX").ok().as_deref() != Some("1") {
        return;
    }
    let sidekick = start_codex_repo().await;
    let cwd = sidekick.cwd();

    for (prompt, args) in [
        (
            "Reply only OK.",
            json!({ "cwd": cwd.as_str(), "adapter": "codex", "timeout_ms": TURN_MS }),
        ),
        ("Reply only OK again.", json!({ "cwd": cwd.as_str(), "timeout_ms": TURN_MS })),
    ] {
        let result = sidekick.send(prompt, args).await;
        assert_eq!(result["status"], "done");
    }

    let percents: Vec<Value> = runs(sidekick.dir.path())
        .into_iter()
        .map(|run| run["detail"]["limit_used_percent"].clone())
        .collect();
    println!(
        "limit_used_percent first={:?} last={:?}",
        percents.first(),
        percents.last()
    );
    assert!(
        percents
            .last()
            .and_then(Value::as_f64)
            .is_some(),
        "limit_used_percent is not a number: {percents:?}"
    );
    sidekick.close().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_one_mutation_line_and_the_file_restored_byte_identical() {
    if std::env::var("AGENT_SIDEKICK_LIVE_CODEX").ok().as_deref() != Some("1") {
        return;
    }
    let dir = repo();
    std::fs::write(
        dir.path().join("sum.sh"),
        "sum() { echo $(($1 + $2)); }\n",
    )
    .expect("sum is written");
    std::fs::write(
        dir.path().join("sum.test.sh"),
        "#!/bin/sh\n. ./sum.sh\nif [ \"$(sum 2 3)\" -ne 5 ]; then\n  echo \"not ok sum adds\"\n  exit 1\nfi\necho \"ok sum adds\"\n",
    )
    .expect("sum test is written");
    git(dir.path(), &["add", "."]);
    git(
        dir.path(),
        &[
            "-c",
            "user.email=user@example.test",
            "-c",
            "user.name=acme",
            "commit",
            "-qm",
            "base",
        ],
    );
    std::fs::write(
        dir.path().join("mutation.patch"),
        "--- a/sum.sh\n+++ b/sum.sh\n@@ -1 +1 @@\n-sum() { echo $(($1 + $2)); }\n+sum() { echo $(($1 - $2)); }\n",
    )
    .expect("mutation patch is written");
    let before = sha(&dir.path().join("sum.sh"));
    let roles = json!({
        "executor": ["codex"],
        "reviewer": ["codex"],
        "labeller": ["codex"],
        "verifier": ["codex"],
    });
    let sidekick = Sidekick::start_with(codex_setup().roles(roles)).await;
    let cwd = dir.path().to_string_lossy().into_owned();
    let patch = dir.path().join("mutation.patch");
    let test_command = "sh sum.test.sh";
    let brief = [
        "You are the verifier. Run the commands and mutations below and report evidence only.".to_owned(),
        format!("Commands: `{test_command}` in cwd {cwd}."),
        format!(
            "Mutations: patch {}, test command `{test_command}` in cwd {cwd}.",
            patch.display()
        ),
        "For each mutation: record sha256 of sum.sh, git apply the patch, prove the hash changed, run the test, git apply -R the patch, prove the hash equals the first. Never run git checkout or git stash.".to_owned(),
        "Reply with the evidence block only: one COMMAND line per command followed by its summary lines verbatim, then one line `MUTATION <patch> | landed yes|no | red <test names, or none> | restored yes|no`. State no verdict.".to_owned(),
    ]
    .join("\n");

    let result = sidekick
        .send(
            &brief,
            json!({ "cwd": cwd.as_str(), "role": "verifier", "timeout_ms": TURN_MS }),
        )
        .await;
    let report = result["report"].as_str().expect("verifier result has no report");
    let text = std::fs::read_to_string(report).unwrap_or_else(|error| panic!("{report}: {error}"));
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| line.starts_with("MUTATION "))
        .collect();
    assert_eq!(lines.len(), 1);
    let line = lines[0];
    let marker = "landed yes | red ";
    let red_start = line
        .find(marker)
        .map(|index| index + marker.len())
        .expect("mutation line is landed and names red tests");
    let after_red_start = &line[red_start..];
    let red_end = after_red_start
        .find(" | restored yes")
        .expect("mutation line is restored");
    let red = &after_red_start[..red_end];
    assert!(!red.is_empty(), "{line}");
    assert_ne!(red, "none", "{line}");
    println!("{line}");
    assert_eq!(sha(&dir.path().join("sum.sh")), before);
    sidekick.close().await;
}
