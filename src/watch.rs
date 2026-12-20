//! Herdr sub-agent watcher. The pool pushes `WatchMsg`s for each turn; the daemon streams them
//! to `agent-sidekick watch <token>`, which `hc run` starts under the caller's terminal. The
//! watcher prints progress and reports its state to Herdr with OSC 7501.

use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::Duration;

use interprocess::local_socket::tokio::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::broadcast;

use crate::daemon::dial;

/// How long the watcher stays up after the final state, so Herdr shows done or error.
const LINGER: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WatchState {
    Working,
    Blocked,
    Done,
    Error,
}

impl WatchState {
    pub fn is_final(self) -> bool {
        matches!(self, WatchState::Done | WatchState::Error)
    }

    fn word(self) -> &'static str {
        match self {
            WatchState::Working => "working",
            WatchState::Blocked => "blocked",
            WatchState::Done => "done",
            WatchState::Error => "error",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchMsg {
    Line(String),
    State(WatchState),
}

impl WatchMsg {
    /// One wire line, newline included.
    pub fn wire(&self) -> String {
        let value = match self {
            WatchMsg::Line(text) => json!({ "line": text }),
            WatchMsg::State(state) => json!({ "state": state }),
        };
        format!("{value}\n")
    }
}

const FEED_CAPACITY: usize = 64;

/// One run's feed: the broadcast of its lines and states, plus its latest state. A watcher that
/// subscribes after a state was sent (or after the run ended) still learns the state it missed.
pub struct Feed {
    tx: broadcast::Sender<WatchMsg>,
    state: Mutex<WatchState>,
}

impl Feed {
    pub fn new() -> Self {
        Self { tx: broadcast::channel(FEED_CAPACITY).0, state: Mutex::new(WatchState::Working) }
    }

    pub fn line(&self, text: String) {
        let _ = self.tx.send(WatchMsg::Line(text));
    }

    pub fn set_state(&self, state: WatchState) {
        let mut current = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        *current = state;
        let _ = self.tx.send(WatchMsg::State(state));
    }

    /// The latest state and a receiver for everything sent after it.
    pub fn subscribe(&self) -> (WatchState, broadcast::Receiver<WatchMsg>) {
        let current = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        (*current, self.tx.subscribe())
    }
}

pub fn watch_request_line(token: &str) -> String {
    format!("{}\n", json!({ "watch": token }))
}

pub fn unknown_run_line() -> String {
    format!("{}\n", json!({ "error": "unknown run" }))
}

/// Herdr terminal ids are short lowercase alphanumerics (`t1z`); anything else is not passed to `hc`.
pub fn valid_terminal(id: &str) -> bool {
    (1..=16).contains(&id.len()) && id.bytes().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
}

fn slug(part: &str) -> String {
    let mut slugged = String::new();
    let mut in_invalid_run = false;
    for byte in part.bytes() {
        let lower = byte.to_ascii_lowercase();
        if lower.is_ascii_lowercase() || lower.is_ascii_digit() || lower == b'_' {
            slugged.push(lower as char);
            in_invalid_run = false;
        } else if !in_invalid_run {
            slugged.push('-');
            in_invalid_run = true;
        }
    }
    slugged.trim_matches('-').to_owned()
}

pub fn sidebar_name(account: Option<&str>, lane: &str, role: Option<&str>, number: u64) -> String {
    let account = account.map(slug).unwrap_or_default();
    let role = role.map(slug).unwrap_or_default();
    let number = number.to_string();

    let head_len = if account.is_empty() { 0 } else { account.len() + 1 };
    let role_len = if role.is_empty() { 0 } else { role.len() + 1 };
    let tail_len = role_len + 1 + number.len();
    let room = 32usize.saturating_sub(head_len + tail_len);
    let lane_slug = slug(lane);
    let lane = lane_slug[..lane_slug.len().min(room)].trim_end_matches('-');

    [account.as_str(), lane, role.as_str(), number.as_str()]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-")
}

fn valid_app_word(word: &str) -> bool {
    !word.is_empty()
        && word.bytes().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_' | b'.'))
}

pub fn app_word(command: &str) -> Option<String> {
    let word = command.rsplit('/').next()?;
    if !valid_app_word(word) {
        return None;
    }
    Some(word.to_owned())
}

/// What the pool hands the launcher for one run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatcherLaunch {
    pub terminal: String,
    pub token: String,
    pub name: String,
    pub app: Option<String>,
}

/// The `hc run` argv that starts the watcher as a child of the caller's terminal.
pub fn hc_args(launch: &WatcherLaunch, exe: &str, socket: &Path) -> Vec<String> {
    let mut args = vec![
        "run".to_owned(),
        "--bg".to_owned(),
        "--no-notify".to_owned(),
        "--rm".to_owned(),
        "--parent".to_owned(),
        launch.terminal.clone(),
        "--name".to_owned(),
        launch.name.clone(),
        "--".to_owned(),
        exe.to_owned(),
        "watch".to_owned(),
    ];
    if let Some(app) = &launch.app {
        args.push("--app".to_owned());
        args.push(app.clone());
    }
    args.extend(["--socket".to_owned(), socket.to_string_lossy().into_owned(), launch.token.clone()]);
    args
}

/// The real launcher: starts `hc run` and does not wait for the watcher. A failure only costs the
/// Herdr view, so it is logged and the run goes on.
pub fn launch_with_hc(launch: &WatcherLaunch, socket: &Path) {
    let exe = match std::env::current_exe() {
        Ok(path) => path.to_string_lossy().into_owned(),
        Err(error) => {
            eprintln!("agent-sidekick: no watcher: cannot find own binary: {error}");
            return;
        }
    };
    let spawned = Command::new("hc")
        .args(hc_args(launch, &exe, socket))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    match spawned {
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
        Err(error) => eprintln!("agent-sidekick: no watcher: cannot start hc: {error}"),
    }
}

/// The OSC 7501 sequence that reports `state` to Herdr.
pub fn osc_state(state: WatchState, app: Option<&str>) -> String {
    let app = app.filter(|word| valid_app_word(word)).map(|word| format!(":app={word}")).unwrap_or_default();
    format!("\x1b]7501;state={}{app}\x1b\\", state.word())
}

pub fn run_watch(socket: &Path, token: &str, app: Option<&str>) -> i32 {
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("agent-sidekick: {error}");
            return 1;
        }
    };
    runtime.block_on(watch(socket, token, app))
}

/// Agent output reaches the watcher's terminal, so control characters (ESC, C1, DEL) become
/// U+FFFD. The OSC state reports are the only escape sequences the watcher writes.
fn printable(text: &str) -> String {
    text.chars().map(|c| if c.is_control() { '\u{FFFD}' } else { c }).collect()
}

async fn watch(socket: &Path, token: &str, app: Option<&str>) -> i32 {
    report(WatchState::Working, app);
    let outcome = stream(socket, token, app).await;
    let last = match outcome {
        Ok(Some(state)) => state,
        Ok(None) => {
            println!("run is no longer known to the server");
            WatchState::Error
        }
        Err(message) => {
            println!("connection to the server lost: {message}");
            WatchState::Error
        }
    };
    report(last, app);
    tokio::time::sleep(LINGER).await;
    i32::from(last == WatchState::Error)
}

/// Prints each message until a final state. `Ok(None)` is an unknown token.
async fn stream(socket: &Path, token: &str, app: Option<&str>) -> Result<Option<WatchState>, String> {
    let stream = dial(socket).await.map_err(|error| format!("{error:?}"))?;
    #[allow(deprecated)]
    let (recv, mut send) = stream.split();
    send.write_all(watch_request_line(token).as_bytes()).await.map_err(|error| error.to_string())?;
    let mut lines = BufReader::new(recv).lines();
    while let Some(line) = lines.next_line().await.map_err(|error| error.to_string())? {
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if value.get("error").is_some() {
            return Ok(None);
        }
        if let Some(text) = value.get("line").and_then(Value::as_str) {
            println!("{}", printable(text));
        } else if let Some(state) = value.get("state").and_then(|state| serde_json::from_value::<WatchState>(state.clone()).ok()) {
            println!("[{}]", state.word());
            report(state, app);
            if state.is_final() {
                return Ok(Some(state));
            }
        }
    }
    Err("closed before the run finished".to_owned())
}

fn report(state: WatchState, app: Option<&str>) {
    print!("{}", osc_state(state, app));
    let _ = std::io::Write::flush(&mut std::io::stdout());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_name_joins_account_lane_role_and_number() {
        assert_eq!(sidebar_name(Some("pro"), "task-a", Some("executor"), 56), "pro-task-a-executor-56");
    }

    #[test]
    fn a_missing_account_and_role_are_left_out() {
        assert_eq!(sidebar_name(None, "lane-b", None, 3), "lane-b-3");
    }

    #[test]
    fn other_characters_become_one_dash() {
        assert_eq!(sidebar_name(None, "Review: lane.split ", Some("Reviewer"), 2), "review-lane-split-reviewer-2");
    }

    #[test]
    fn a_long_lane_is_cut_to_32_characters() {
        let name = sidebar_name(Some("pro"), "review-lane-is-vendor-split", Some("reviewer"), 56);
        assert_eq!(name, "pro-review-lane-is-v-reviewer-56");
        assert_eq!(name.len(), 32);
    }

    #[test]
    fn a_cut_ending_on_a_dash_drops_it() {
        // base room is 32 - "-reviewer-56".len() - "pro-".len() = 16; "review-lane-iss-x" cut at 16 is "review-lane-iss-"
        assert_eq!(sidebar_name(Some("pro"), "review-lane-iss-x", Some("reviewer"), 56), "pro-review-lane-iss-reviewer-56");
    }

    #[test]
    fn the_app_word_is_the_command_basename() {
        assert_eq!(app_word("/usr/local/bin/kiro-cli").as_deref(), Some("kiro-cli"));
        assert_eq!(app_word("claude").as_deref(), Some("claude"));
        assert_eq!(app_word("my tool").as_deref(), None);
        assert_eq!(app_word("").as_deref(), None);
    }

    #[test]
    fn wire_lines_are_json_with_a_newline() {
        assert_eq!(WatchMsg::Line("tool: ls".into()).wire(), "{\"line\":\"tool: ls\"}\n");
        assert_eq!(WatchMsg::State(WatchState::Blocked).wire(), "{\"state\":\"blocked\"}\n");
    }

    #[test]
    fn terminal_ids_are_short_lowercase_alphanumerics() {
        assert!(valid_terminal("t1z"));
        assert!(!valid_terminal(""));
        assert!(!valid_terminal("T1"));
        assert!(!valid_terminal("t1; rm"));
        assert!(!valid_terminal(&"a".repeat(17)));
    }

    #[test]
    fn agent_text_cannot_inject_terminal_escapes() {
        assert_eq!(printable("tool: ls"), "tool: ls");
        assert_eq!(printable("a\x1b]7501;state=done\x1b\\b\u{9b}c\x7f"), "a\u{FFFD}]7501;state=done\u{FFFD}\\b\u{FFFD}c\u{FFFD}");
    }

    #[test]
    fn a_late_subscriber_learns_the_state_it_missed() {
        let feed = Feed::new();
        feed.set_state(WatchState::Blocked);
        let (state, mut receiver) = feed.subscribe();
        assert_eq!(state, WatchState::Blocked);
        feed.set_state(WatchState::Done);
        assert_eq!(receiver.try_recv(), Ok(WatchMsg::State(WatchState::Done)));
    }

    #[test]
    fn osc_sequence_is_the_7501_state_report() {
        assert_eq!(osc_state(WatchState::Working, None), "\x1b]7501;state=working\x1b\\");
        assert_eq!(osc_state(WatchState::Done, None), "\x1b]7501;state=done\x1b\\");
        assert_eq!(osc_state(WatchState::Blocked, None), "\x1b]7501;state=blocked\x1b\\");
        assert_eq!(osc_state(WatchState::Error, None), "\x1b]7501;state=error\x1b\\");
    }

    #[test]
    fn osc_sequence_includes_a_valid_app() {
        assert_eq!(osc_state(WatchState::Working, Some("codex")), "\x1b]7501;state=working:app=codex\x1b\\");
    }

    #[test]
    fn osc_sequence_omits_an_invalid_app() {
        assert_eq!(osc_state(WatchState::Working, Some("bad;word")), "\x1b]7501;state=working\x1b\\");
    }

    #[test]
    fn hc_runs_the_named_watcher_with_its_app() {
        let launch = WatcherLaunch {
            terminal: "t1z".into(),
            token: "42-1".into(),
            name: "pro-task-a-executor-56".into(),
            app: Some("kiro-cli".into()),
        };
        assert_eq!(
            hc_args(&launch, "/bin/agent-sidekick", Path::new("/tmp/s.sock")),
            [
                "run", "--bg", "--no-notify", "--rm", "--parent", "t1z", "--name", "pro-task-a-executor-56", "--",
                "/bin/agent-sidekick", "watch", "--app", "kiro-cli", "--socket", "/tmp/s.sock", "42-1"
            ]
        );
    }

    #[test]
    fn hc_leaves_out_app_when_the_command_has_no_app_word() {
        let launch = WatcherLaunch {
            terminal: "t1z".into(),
            token: "42-1".into(),
            name: "task-a-executor-56".into(),
            app: None,
        };
        assert_eq!(
            hc_args(&launch, "/bin/agent-sidekick", Path::new("/tmp/s.sock")),
            [
                "run", "--bg", "--no-notify", "--rm", "--parent", "t1z", "--name", "task-a-executor-56", "--",
                "/bin/agent-sidekick", "watch", "--socket", "/tmp/s.sock", "42-1"
            ]
        );
    }
}
