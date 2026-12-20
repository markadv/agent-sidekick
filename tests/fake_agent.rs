use serde_json::json;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use tempfile::tempdir;

const DENY2: &str = "cat >/dev/null; exit 2";
const ALLOW: &str = "cat >/dev/null";
const JSONDENY: &str = "cat >/dev/null; printf '{\"hookSpecificOutput\":{\"permissionDecision\":\"deny\",\"permissionDecisionReason\":\"no push\"}}'";
const ACP_INITIALIZE: &str =
    r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}"#;
const ACP_SESSION_NEW: &str =
    r#"{"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":"/fixed","mcpServers":[]}}"#;

struct Case {
    name: &'static str,
    args: Vec<String>,
    stdin: String,
}

fn case(name: &'static str, args: Vec<String>, stdin: impl Into<String>) -> Case {
    Case {
        name,
        args,
        stdin: stdin.into(),
    }
}

fn owned(args: &[&str]) -> Vec<String> {
    args.iter().map(|arg| arg.to_string()).collect()
}

fn run_case(
    case: &Case,
    mode: &str,
    cwd: &Path,
    envs: &[(&str, &str)],
) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_fake-agent"));
    command.arg(mode);

    command
        .args(&case.args)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .env_remove("SIDEKICK_POLICY_SOCKET")
        .env_remove("AGENT_SIDEKICK_CODEX_SESSIONS")
        .env_remove("AGENT_SIDEKICK_CLAUDE_PROJECTS");
    for &(key, value) in envs {
        command.env(key, value);
    }

    let mut child = command
        .spawn()
        .unwrap_or_else(|error| panic!("spawn {} {}: {}", mode, case.name, error));
    let mut stdin = child.stdin.take().expect("stdin pipe");
    stdin
        .write_all(case.stdin.as_bytes())
        .unwrap_or_else(|error| panic!("stdin {} {}: {}", mode, case.name, error));
    drop(stdin);
    child
        .wait_with_output()
        .unwrap_or_else(|error| panic!("wait {} {}: {}", mode, case.name, error))
}

fn run_mode(
    mode: &str,
    cases: Vec<Case>,
    files: &[&str],
    cwd: &Path,
    envs: &[(&str, &str)],
) {
    let mut record = Vec::new();
    for case in &cases {
        let output = run_case(case, mode, cwd, envs);
        record.extend_from_slice(
            format!(
                "### {} exit={}\n",
                case.name,
                output.status.code().expect("exit code")
            )
            .as_bytes(),
        );
        record.extend_from_slice(&output.stdout);
    }
    for &file in files {
        record.extend_from_slice(format!("### file {}\n", file).as_bytes());
        match fs::read(cwd.join(file)) {
            Ok(bytes) => record.extend_from_slice(&bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                record.extend_from_slice(b"<missing>\n")
            }
            Err(error) => panic!("read {} in {}: {}", file, mode, error),
        }
    }

    let fixture_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(format!("fake-{}.out", mode));
    let expected = fs::read(&fixture_path)
        .unwrap_or_else(|error| panic!("read {}: {}", fixture_path.display(), error));
    if expected == record {
        return;
    }

    let expected_lines: Vec<&[u8]> = expected.split_inclusive(|byte| *byte == b'\n').collect();
    let actual_lines: Vec<&[u8]> = record.split_inclusive(|byte| *byte == b'\n').collect();
    for index in 0..expected_lines.len().max(actual_lines.len()) {
        let expected_line = expected_lines.get(index).copied();
        let actual_line = actual_lines.get(index).copied();
        if expected_line == actual_line {
            continue;
        }
        let expected_text = expected_line
            .map(|line| format!("{:?}", String::from_utf8_lossy(line)))
            .unwrap_or_else(|| "<missing>".to_string());
        let actual_text = actual_line
            .map(|line| format!("{:?}", String::from_utf8_lossy(line)))
            .unwrap_or_else(|| "<missing>".to_string());
        panic!(
            "{} mismatch at line {}\nfixture: {}\nactual: {}",
            mode,
            index + 1,
            expected_text,
            actual_text
        );
    }
}

fn codex_hook_args(command_text: &str) -> Vec<String> {
    let command_json = serde_json::to_string(command_text).expect("command json");
    let spec = [
        "hooks.PreToolUse=[{matcher=\"*\",hooks=[{type=\"command\",command=",
        command_json.as_str(),
        "}]}]",
    ]
    .concat();
    vec!["-c".to_string(), spec]
}

fn codex_args(extra: Vec<String>) -> Vec<String> {
    let mut args = owned(&["exec", "--json"]);
    args.extend(extra);
    args.push("-".to_string());
    args
}

fn codex_cases() -> Vec<Case> {
    let deny2_hook = codex_hook_args(DENY2);
    let allow_hook = codex_hook_args(ALLOW);
    let jsondeny_hook = codex_hook_args(JSONDENY);
    vec![
        case("default", codex_args(Vec::new()), "hello"),
        case(
            "prefix",
            codex_args(Vec::new()),
            "Do not orient: read docs\n\nhello",
        ),
        case(
            "resume",
            owned(&["exec", "resume", "abc-123", "--json", "-"]),
            "hello",
        ),
        case("warn", codex_args(Vec::new()), "WARN"),
        case("failed", codex_args(Vec::new()), "FAILED"),
        case("ungated", codex_args(Vec::new()), "UNGATED"),
        case("no-end", codex_args(Vec::new()), "NO_END"),
        case("run-deny", codex_args(deny2_hook), "RUN echo hi"),
        case("run-allow", codex_args(allow_hook.clone()), "RUN echo hi"),
        case("run-jsondeny", codex_args(jsondeny_hook), "RUN echo hi"),
        case("mcp", codex_args(allow_hook.clone()), "MCP"),
        case("web", codex_args(allow_hook.clone()), "WEB"),
        case("web-mismatch", codex_args(allow_hook), "WEB_MISMATCH"),
    ]
}

fn claude_settings(command_text: &str) -> String {
    json!({
        "hooks": {
            "PreToolUse": [{
                "hooks": [{
                    "type": "command",
                    "command": command_text,
                }]
            }]
        }
    })
    .to_string()
}

fn claude_args(extra: Vec<String>) -> Vec<String> {
    let mut args = owned(&["-p", "--output-format", "stream-json", "--verbose"]);
    args.extend(extra);
    args
}

fn claude_cases() -> Vec<Case> {
    let make_args = |fixed: &[&str], settings: Option<&str>| {
        let mut extra = owned(fixed);
        if let Some(command_text) = settings {
            extra.push("--settings".to_string());
            extra.push(claude_settings(command_text));
        }
        claude_args(extra)
    };
    vec![
        case(
            "default",
            make_args(&["--session-id", "sess-1", "--model", "m-1"], None),
            "hello",
        ),
        case(
            "resume-tag",
            make_args(&["--resume", "sess-1"], None),
            "SESSION_TAG",
        ),
        case(
            "resume-missing",
            make_args(&["--resume", "sess-none"], None),
            "hello",
        ),
        case("no-id-tag", make_args(&[], None), "SESSION_TAG"),
        case(
            "prefix",
            make_args(&["--session-id", "sess-2"], None),
            "Before writing code, read the docs\n\nSESSION_TAG",
        ),
        case(
            "run-deny",
            make_args(&["--session-id", "sess-3"], Some(DENY2)),
            "RUN git push origin main",
        ),
        case(
            "run-allow",
            make_args(&["--session-id", "sess-3"], None),
            "RUN ls",
        ),
        case(
            "push-jsondeny",
            make_args(&["--session-id", "sess-4"], Some(JSONDENY)),
            "PUSH",
        ),
        case(
            "missing-toolname",
            make_args(&["--session-id", "sess-4"], Some(DENY2)),
            "MISSING_TOOLNAME",
        ),
        case(
            "denied-but-ran",
            make_args(&["--session-id", "sess-4"], Some(DENY2)),
            "DENIED_BUT_RAN",
        ),
        case(
            "limited",
            make_args(&["--session-id", "sess-5"], None),
            "LIMITED",
        ),
        case(
            "limited-text",
            make_args(&["--session-id", "sess-5"], None),
            "LIMITED_TEXT",
        ),
        case(
            "error-stop",
            make_args(&["--session-id", "sess-5"], None),
            "IS_ERROR_STOP",
        ),
        case(
            "error-empty",
            make_args(&["--session-id", "sess-5"], None),
            "IS_ERROR_EMPTY",
        ),
        case(
            "untracked",
            make_args(&["--session-id", "sess-5"], None),
            "UNTRACKED",
        ),
        case(
            "ungated",
            make_args(&["--session-id", "sess-5"], None),
            "UNGATED",
        ),
        case("fork", make_args(&["--session-id", "sess-6"], None), "FORK"),
        case("slow", make_args(&["--session-id", "sess-6"], None), "SLOW"),
        case(
            "no-stop-reason",
            make_args(&["--session-id", "sess-7", "--mutate=no-stop-reason"], None),
            "hello",
        ),
        case(
            "no-result",
            make_args(&["--session-id", "sess-7", "--mutate=no-result"], None),
            "hello",
        ),
        case(
            "no-session-id",
            make_args(&["--session-id", "sess-7", "--mutate=no-session-id"], None),
            "hello",
        ),
        case(
            "mcp-init",
            make_args(&["--session-id", "sess-7", "--mutate=mcp-init"], None),
            "hello",
        ),
        case(
            "bad-json",
            make_args(&["--session-id", "sess-7", "--mutate=bad-json"], None),
            "hello",
        ),
    ]
}

fn prompt_line(id: u64, text: &str) -> String {
    let mut line = String::from("{\"jsonrpc\":\"2.0\",\"id\":");
    line.push_str(&id.to_string());
    line.push_str(",\"method\":\"session/prompt\",\"params\":{\"sessionId\":\"fake-1\",\"prompt\":[{\"type\":\"text\",\"text\":");
    line.push_str(&serde_json::to_string(text).expect("prompt text json"));
    line.push_str("}]}}");
    line
}

fn acp_stdin(lines: &[String]) -> String {
    let mut stdin = String::new();
    for line in lines {
        stdin.push_str(line);
        stdin.push('\n');
    }
    stdin
}

fn acp_cases() -> Vec<Case> {
    let script_lines = vec![
        ACP_INITIALIZE.to_string(),
        ACP_SESSION_NEW.to_string(),
        prompt_line(3, "TURN_COUNT"),
        prompt_line(4, "TURN_COUNT"),
        prompt_line(5, "NEED_PERM_PUSH"),
        r#"{"jsonrpc":"2.0","id":9000,"result":{"outcome":{"outcome":"selected","optionId":"allow_once"}}}"#.to_string(),
        prompt_line(6, "NEED_PERM"),
        r#"{"jsonrpc":"2.0","id":9000,"result":{"outcome":{"outcome":"cancelled"}}}"#.to_string(),
        prompt_line(7, "READ_SLICE /fixed/a.txt"),
        r#"{"jsonrpc":"2.0","id":9001,"result":{"content":"alpha\nbeta"}}"#.to_string(),
        prompt_line(8, "WRITE_INSIDE /fixed/b.txt"),
        r#"{"jsonrpc":"2.0","id":9001,"result":{}}"#.to_string(),
        prompt_line(9, "READ_INSIDE /fixed/c.txt"),
        r#"{"jsonrpc":"2.0","id":9001,"error":{"code":-32002,"message":"not found"}}"#.to_string(),
        prompt_line(10, "UPSTREAM_DENY"),
        prompt_line(11, "LIMIT"),
        r#"{"jsonrpc":"2.0","id":12,"method":"session/load","params":{"sessionId":"x","cwd":"/fixed","mcpServers":[]}}"#.to_string(),
        r#"{"jsonrpc":"2.0","id":13,"method":"foo/bar","params":{}}"#.to_string(),
        prompt_line(14, "HANG"),
        r#"{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"fake-1"}}"#.to_string(),
        prompt_line(15, "hello"),
        prompt_line(16, "SLOW"),
    ];
    let mutation_lines = vec![
        ACP_INITIALIZE.to_string(),
        ACP_SESSION_NEW.to_string(),
        prompt_line(3, "hello"),
    ];
    let mutation_stdin = acp_stdin(&mutation_lines);
    vec![
        case("script", Vec::new(), acp_stdin(&script_lines)),
        case(
            "no-stop-reason",
            owned(&["--mutate=no-stop-reason"]),
            mutation_stdin.clone(),
        ),
        case("bad-json", owned(&["--mutate=bad-json"]), mutation_stdin),
    ]
}

#[test]
fn codex_matches_node() {
    let dir = tempdir().expect("temp dir");
    let sessions = dir.path().join("sessions").to_string_lossy().into_owned();
    run_mode(
        "codex",
        codex_cases(),
        &[
            ".fake-codex-argv.jsonl",
            "sessions/2026/10/04/rollout-2026-10-04T00-00-00-11111111-2222-3333-4444-555555555555.jsonl",
        ],
        dir.path(),
        &[("AGENT_SIDEKICK_CODEX_SESSIONS", sessions.as_str())],
    );
}

#[test]
fn claude_matches_node() {
    let dir = tempdir().expect("temp dir");
    let projects = dir.path().join("projects").to_string_lossy().into_owned();
    run_mode(
        "claude",
        claude_cases(),
        &[
            ".fake-claude-argv.jsonl",
            "projects/prompts.log",
            "projects/proj/sess-1.jsonl",
            "projects/proj/sess-4.jsonl",
        ],
        dir.path(),
        &[("AGENT_SIDEKICK_CLAUDE_PROJECTS", projects.as_str())],
    );
}

#[test]
fn acp_matches_node() {
    let dir = tempdir().expect("temp dir");
    run_mode(
        "acp",
        acp_cases(),
        &[],
        dir.path(),
        &[],
    );
}
