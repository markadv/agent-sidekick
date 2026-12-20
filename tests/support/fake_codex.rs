use serde_json::{json, Map, Value};
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::thread;

const THREAD: &str = "11111111-2222-3333-4444-555555555555";

struct FakeCodex<'a> {
    thread_id: Option<&'a str>,
    resumed: bool,
    no_rollout: bool,
    hook_command: Option<&'a str>,
    cwd: String,
    tool_seq: u64,
}

pub fn run(args: Vec<String>) -> i32 {
    let (switches, rest): (&[String], &[String]) = match args.iter().position(|arg| arg == "exec") {
        Some(index) => (&args[..index], &args[index + 1..]),
        None => (&args[..args.len().saturating_sub(1)], &args[..]),
    };
    let resumed = rest.first().is_some_and(|arg| arg.as_str() == "resume");
    let thread_id = if resumed { rest.get(1).map(String::as_str) } else { Some(THREAD) };
    let hook_command = match parse_hook_command(rest) {
        Ok(command) => command,
        Err(()) => return 1,
    };

    let argv_json = match serde_json::to_string(&args) {
        Ok(json) => json,
        Err(_) => return 1,
    };
    let mut argv_log = match OpenOptions::new().create(true).append(true).open(".fake-codex-argv.jsonl") {
        Ok(file) => file,
        Err(_) => return 1,
    };
    if writeln!(argv_log, "{argv_json}").is_err() {
        return 1;
    }

    let mut input = Vec::new();
    if std::io::stdin().read_to_end(&mut input).is_err() {
        return 1;
    }
    let stdin_text = String::from_utf8_lossy(&input);
    let mut prompt = js_trim(&stdin_text).to_string();
    if prompt.starts_with("Do not orient:") {
        prompt = strip_leading_block(&prompt);
    }
    if prompt.starts_with("Before writing code, read the") {
        prompt = strip_leading_block(&prompt);
    }

    let cwd = env::current_dir()
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut fake = FakeCodex {
        thread_id,
        resumed,
        no_rollout: switches.iter().any(|arg| arg.as_str() == "--fake-no-rollout"),
        hook_command: hook_command.as_deref(),
        cwd,
        tool_seq: 0,
    };
    fake.dispatch(&prompt)
}

fn js_trim(input: &str) -> &str {
    input.trim_matches(|character: char| character == '\u{feff}' || (character != '\u{85}' && character.is_whitespace()))
}

fn strip_leading_block(prompt: &str) -> String {
    match prompt.find("\n\n") {
        Some(index) => prompt[index + 2..].to_string(),
        None => prompt.chars().skip(1).collect(),
    }
}

fn parse_hook_command(rest: &[String]) -> Result<Option<String>, ()> {
    let configs: Vec<&str> = rest
        .iter()
        .enumerate()
        .filter_map(|(index, arg)| (index > 0 && rest[index - 1].as_str() == "-c").then_some(arg.as_str()))
        .collect();
    let Some(hook_config) = configs.iter().find(|value| value.starts_with("hooks.PreToolUse=")) else {
        return Ok(None);
    };
    let Some(captured) = find_command_string(hook_config) else {
        return Ok(None);
    };
    match serde_json::from_str::<String>(&captured) {
        Ok(command) => Ok(Some(command)),
        Err(_) => Err(()),
    }
}

fn find_command_string(config: &str) -> Option<String> {
    let mut search_start = 0;
    while let Some(relative_index) = config[search_start..].find("command=") {
        let command_index = search_start + relative_index;
        let value_start = command_index + "command=".len();
        if let Some(captured) = scan_quoted_string(config, value_start) {
            return Some(captured);
        }
        search_start = command_index + 1;
    }
    None
}

fn scan_quoted_string(text: &str, start: usize) -> Option<String> {
    if !text.get(start..)?.starts_with('"') {
        return None;
    }
    let mut index = start + 1;
    while index < text.len() {
        let character = text[index..].chars().next()?;
        if character == '"' {
            return Some(text[start..=index].to_string());
        }
        if character != '\\' {
            index += character.len_utf8();
            continue;
        }
        let escaped_start = index + character.len_utf8();
        let escaped = text.get(escaped_start..)?.chars().next()?;
        if matches!(escaped, '\n' | '\r' | '\u{2028}' | '\u{2029}') {
            return None;
        }
        index = escaped_start + escaped.len_utf8();
    }
    None
}

fn normalize_posix_path(path: &str) -> String {
    if path.is_empty() {
        return ".".to_string();
    }
    let absolute = path.starts_with('/');
    let trailing_slash = path.ends_with('/');
    let mut parts = Vec::new();
    for part in path.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part != ".." {
            parts.push(part);
            continue;
        }
        if parts.last().is_some_and(|last| *last != "..") {
            parts.pop();
            continue;
        }
        if !absolute {
            parts.push(part);
        }
    }

    let joined = parts.join("/");
    let mut normalized = if absolute {
        format!("/{joined}")
    } else {
        joined
    };
    if normalized.is_empty() {
        normalized = if absolute { "/".to_string() } else { ".".to_string() };
    }
    if trailing_slash && normalized != "/" && !normalized.ends_with('/') {
        normalized.push('/');
    }
    normalized
}

fn node_path_join(base: &str, segment: &str) -> String {
    node_path_join_all(&[base, segment])
}

fn node_path_join_all(segments: &[&str]) -> String {
    let joined = segments
        .iter()
        .filter(|segment| !segment.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join("/");
    if joined.is_empty() {
        return ".".to_string();
    }
    normalize_posix_path(&joined)
}

fn emit(event: Value) {
    let line = serde_json::to_string(&event).unwrap_or_default();
    write_line(&line);
}

fn write_line(line: &str) {
    let mut stdout = std::io::stdout().lock();
    let _ = stdout.write_all(line.as_bytes());
    let _ = stdout.write_all(b"\n");
    let _ = stdout.flush();
}

fn rollout_line(percent: Value) -> String {
    let event = json!({
        "type": "event_msg",
        "payload": {
            "type": "token_count",
            "rate_limits": {
                "primary": {
                    "used_percent": percent,
                    "window_minutes": 43200,
                    "resets_at": 1793609833
                }
            }
        }
    });
    serde_json::to_string(&event).unwrap_or_default()
}

fn command_item(id: &str, command: &str) {
    emit(json!({
        "type": "item.started",
        "item": {
            "id": id,
            "type": "command_execution",
            "command": command,
            "aggregated_output": "",
            "exit_code": null,
            "status": "in_progress"
        }
    }));
    emit(json!({
        "type": "item.completed",
        "item": {
            "id": id,
            "type": "command_execution",
            "command": command,
            "aggregated_output": "ok\n",
            "exit_code": 0,
            "status": "completed"
        }
    }));
}

fn patch_item_raw(id: &str, changes: Value) {
    emit(json!({
        "type": "item.started",
        "item": { "id": id, "type": "file_change", "changes": changes, "status": "in_progress" }
    }));
    emit(json!({
        "type": "item.completed",
        "item": { "id": id, "type": "file_change", "changes": changes, "status": "completed" }
    }));
}

fn run_shell(command: &str, input: &str) -> Option<(Option<i32>, String)> {
    let mut child = Command::new("sh")
        .args(["-c", command])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = thread::spawn(move || {
        let mut output = Vec::new();
        let _ = stdout.read_to_end(&mut output);
        output
    });
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(input.as_bytes());
    }
    let output = reader.join().unwrap_or_default();
    let status = child.wait().ok()?;
    Some((status.code(), String::from_utf8_lossy(&output).into_owned()))
}

impl<'a> FakeCodex<'a> {
    fn dispatch(&mut self, prompt: &str) -> i32 {
        self.emit_thread_started();
        if !self.write_rollout() {
            return 1;
        }
        if prompt == "WARN" {
            emit(json!({
                "type": "item.completed",
                "item": {
                    "id": "item_0",
                    "type": "error",
                    "message": "unknown configuration key `tui.example`"
                }
            }));
        }
        emit(json!({ "type": "turn.started" }));
        if prompt == "FAILED" {
            emit(json!({
                "type": "turn.failed",
                "error": { "message": "You've hit your usage limit." }
            }));
            return 0;
        }
        if prompt == "UNGATED" {
            command_item("item_1", "ls");
        }
        if let Some(command) = prompt.strip_prefix("RUN ") {
            if self.run_hook("Bash", json!({ "command": command })) {
                command_item("item_1", command);
            }
        }
        if let Some(file) = prompt.strip_prefix("PATCH ") {
            let patch = format!("*** Begin Patch\n*** Add File: {file}\n+hello\n*** End Patch\n");
            let first = self.run_hook("apply_patch", json!({ "command": patch.as_str() }));
            let second = self.run_hook("apply_patch", json!({ "command": patch.as_str() }));
            if first && second {
                let path = node_path_join(&self.cwd, file);
                patch_item_raw("item_2", json!([{ "path": path, "kind": "add" }]));
            }
        }
        if let Some(targets) = prompt.strip_prefix("DRIFT ") {
            let mut parts = targets.split(' ');
            let approved = parts.next().unwrap_or("undefined");
            let changed = parts.next();
            let patch = format!("*** Begin Patch\n*** Add File: {approved}\n+hello\n*** End Patch\n");
            let first = self.run_hook("apply_patch", json!({ "command": patch.as_str() }));
            let second = self.run_hook("apply_patch", json!({ "command": patch.as_str() }));
            if first && second {
                let Some(changed) = changed else {
                    return 1;
                };
                let path = node_path_join(&self.cwd, changed);
                patch_item_raw("item_2", json!([{ "path": path, "kind": "add" }]));
            }
        }
        if let Some(file) = prompt.strip_prefix("RELPATCH ") {
            let absolute = node_path_join(&self.cwd, file);
            let patch = format!("*** Begin Patch\n*** Add File: {absolute}\n+hello\n*** End Patch\n");
            let first = self.run_hook("apply_patch", json!({ "command": patch.as_str() }));
            let second = self.run_hook("apply_patch", json!({ "command": patch.as_str() }));
            if first && second {
                patch_item_raw(
                    "item_2",
                    json!([
                        { "path": file, "kind": "add" },
                        { "path": absolute, "kind": "add" }
                    ]),
                );
            }
        }
        if (prompt == "WEB" || prompt == "WEB_MISMATCH")
            && self.run_hook("webrun", json!({ "search_query": [{ "q": "x" }] })) {
                let id = if prompt == "WEB" { format!("exec-{}", self.tool_seq) } else { "exec-999".to_string() };
                let started = [
                    "{\"type\":\"item.started\",\"item\":{\"id\":\"item_4\",\"type\":\"web_search\",\"id\":\"",
                    id.as_str(),
                    "\",\"query\":\"\",\"action\":{\"type\":\"other\"}}}",
                ]
                .concat();
                let completed = [
                    "{\"type\":\"item.completed\",\"item\":{\"id\":\"item_4\",\"type\":\"web_search\",\"id\":\"",
                    id.as_str(),
                    "\",\"query\":\"x\",\"action\":{\"type\":\"search\",\"query\":\"x\"}}}",
                ]
                .concat();
                write_line(&started);
                write_line(&completed);
            }
        if prompt == "MCP" {
            self.run_hook("Bash", json!({ "command": "ls" }));
            self.run_hook("mcp__fake__lookup", json!({}));
            self.run_hook("web_search", json!({ "query": "x" }));
            emit(json!({
                "type": "item.started",
                "item": { "id": "item_5", "type": "mcp_tool_call", "server": "fake", "tool": "lookup", "status": "in_progress" }
            }));
            emit(json!({
                "type": "item.completed",
                "item": { "id": "item_5", "type": "mcp_tool_call", "server": "fake", "tool": "lookup", "status": "completed" }
            }));
        }

        let mode = if self.resumed { "resumed" } else { "new" };
        let session_id = self.thread_id.unwrap_or("undefined");
        emit(json!({
            "type": "item.completed",
            "item": {
                "id": "item_3",
                "type": "agent_message",
                "text": format!("mode:{mode} sid:{session_id}")
            }
        }));
        if prompt == "NO_END" {
            return 0;
        }
        emit(json!({
            "type": "turn.completed",
            "usage": {
                "input_tokens": 10,
                "cached_input_tokens": 200,
                "cache_write_input_tokens": 0,
                "output_tokens": 5,
                "reasoning_output_tokens": 0
            }
        }));
        0
    }

    fn emit_thread_started(&self) {
        let mut event = Map::new();
        event.insert("type".to_string(), json!("thread.started"));
        if let Some(thread_id) = self.thread_id {
            event.insert("thread_id".to_string(), json!(thread_id));
        }
        emit(Value::Object(event));
    }

    fn write_rollout(&self) -> bool {
        let Some(root) = env::var_os("AGENT_SIDEKICK_CODEX_SESSIONS") else {
            return true;
        };
        let root = root.as_os_str().to_string_lossy().into_owned();
        if root.is_empty() || self.no_rollout {
            return true;
        }
        let directory = node_path_join_all(&[root.as_str(), "2026", "10", "04"]);
        if fs::create_dir_all(directory.as_str()).is_err() {
            return false;
        }
        let thread_id = self.thread_id.unwrap_or("undefined");
        let filename = format!("rollout-2026-10-04T00-00-00-{thread_id}.jsonl");
        let path = node_path_join(directory.as_str(), filename.as_str());
        let mut content = rollout_line(json!(0.9));
        content.push_str("\n{\"type\":\"turn_context\"}\n");
        content.push_str(&rollout_line(json!(1)));
        content.push('\n');
        fs::write(path.as_str(), content.as_bytes()).is_ok()
    }

    fn run_hook(&mut self, tool_name: &str, tool_input: Value) -> bool {
        let Some(command) = self.hook_command else {
            return true;
        };
        if command.is_empty() {
            return true;
        }
        self.tool_seq += 1;
        let payload = self.hook_payload(tool_name, tool_input);
        let Some((code, output)) = run_shell(command, &payload) else {
            return true;
        };
        if code == Some(2) {
            return false;
        }
        let Ok(parsed) = serde_json::from_str::<Value>(&output) else {
            return true;
        };
        let denied = parsed
            .get("hookSpecificOutput")
            .and_then(|specific| specific.get("permissionDecision"))
            .and_then(|decision| decision.as_str())
            == Some("deny");
        !denied
    }

    fn hook_payload(&self, tool_name: &str, tool_input: Value) -> String {
        let mut payload = Map::new();
        if let Some(thread_id) = self.thread_id {
            payload.insert("session_id".to_string(), json!(thread_id));
        }
        payload.insert("turn_id".to_string(), json!("turn-1"));
        payload.insert("transcript_path".to_string(), Value::Null);
        payload.insert("cwd".to_string(), json!(self.cwd.as_str()));
        payload.insert("hook_event_name".to_string(), json!("PreToolUse"));
        payload.insert("model".to_string(), json!("fake"));
        payload.insert("permission_mode".to_string(), json!("default"));
        payload.insert("tool_name".to_string(), json!(tool_name));
        payload.insert("tool_input".to_string(), tool_input);
        payload.insert("tool_use_id".to_string(), json!(format!("exec-{}", self.tool_seq)));
        serde_json::to_string(&Value::Object(payload)).unwrap_or_default()
    }
}
