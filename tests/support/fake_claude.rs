use serde_json::{json, Map, Value};
use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

#[cfg(unix)]
use std::os::unix::process::CommandExt;

fn write_stdout(bytes: &[u8]) {
    let mut stdout = io::stdout().lock();
    let _ = stdout.write_all(bytes);
    let _ = stdout.flush();
}

fn append_file(path: &Path, bytes: &[u8]) {
    if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = file.write_all(bytes);
    }
}

fn emit(event: Value, projects_root: Option<&Path>) {
    if let Some(root) = projects_root {
        if let Some(session_id) = event.get("session_id").and_then(|value| value.as_str()) {
            let dir = root.join("proj");
            let _ = fs::create_dir_all(&dir);
            let _ = fs::write(dir.join(format!("{session_id}.jsonl")), "{}\n");
        }
    }
    let mut line = serde_json::to_string(&event).unwrap();
    line.push('\n');
    write_stdout(line.as_bytes());
}

fn emit_text(text: &str, sid: &str, projects_root: Option<&Path>) {
    emit(
        json!({
            "type": "assistant",
            "message": { "role": "assistant", "content": [{ "type": "text", "text": text }] },
            "session_id": sid,
        }),
        projects_root,
    );
}

fn result_event(
    mutate: Option<&str>,
    sid: &str,
    denials: &[Value],
    extra_session_id: Option<&str>,
) -> Value {
    let mut event = Map::new();
    event.insert("type".to_string(), json!("result"));
    event.insert("subtype".to_string(), json!("success"));
    event.insert("is_error".to_string(), json!(false));
    event.insert("num_turns".to_string(), json!(1));
    event.insert("result".to_string(), json!(""));
    let initial_session_id = mutate != Some("no-session-id");
    if initial_session_id {
        event.insert(
            "session_id".to_string(),
            json!(extra_session_id.unwrap_or(sid)),
        );
    }
    event.insert(
        "usage".to_string(),
        json!({
            "input_tokens": 10,
            "cache_read_input_tokens": 200,
            "cache_creation_input_tokens": 30,
            "output_tokens": 5,
        }),
    );
    event.insert("total_cost_usd".to_string(), json!(0.0123));
    event.insert("permission_denials".to_string(), json!(denials));
    if mutate != Some("no-stop-reason") {
        event.insert("stop_reason".to_string(), json!("end_turn"));
    }
    if !initial_session_id {
        if let Some(session_id) = extra_session_id {
            event.insert("session_id".to_string(), json!(session_id));
        }
    }
    Value::Object(event)
}

fn hook_command(settings: &Value) -> Option<String> {
    let entries = settings
        .get("hooks")
        .and_then(|hooks| hooks.get("PreToolUse"))
        .and_then(|entries| entries.as_array())?;
    for entry in entries {
        if let Some(hooks) = entry.get("hooks").and_then(|hooks| hooks.as_array()) {
            for hook in hooks {
                if hook.get("type").and_then(|value| value.as_str()) == Some("command") {
                    return hook
                        .get("command")
                        .and_then(|value| value.as_str())
                        .map(|command| command.to_string());
                }
            }
        }
    }
    None
}

fn run_hook(
    settings: &Value,
    tool_input: Value,
    tool_name: Option<&str>,
    tool_use_id: &str,
    sid: &str,
) -> Option<String> {
    let command = hook_command(settings)?;
    if command.is_empty() {
        return None;
    }
    let mut child = Command::new("sh")
        .arg("-c")
        .arg(command)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;

    let mut payload = Map::new();
    payload.insert("tool_input".to_string(), tool_input);
    payload.insert(
        "permission_mode".to_string(),
        json!("bypassPermissions"),
    );
    payload.insert(
        "cwd".to_string(),
        json!(env::current_dir().unwrap().to_string_lossy().into_owned()),
    );
    payload.insert("session_id".to_string(), json!(sid));
    if let Some(tool_name) = tool_name {
        payload.insert("tool_name".to_string(), json!(tool_name));
    }
    payload.insert("tool_use_id".to_string(), json!(tool_use_id));

    if let Some(mut stdin) = child.stdin.take() {
        let bytes = serde_json::to_string(&Value::Object(payload)).unwrap();
        let _ = stdin.write_all(bytes.as_bytes());
    }
    let output = child.wait_with_output().ok()?;
    match output.status.code() {
        Some(2) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let reason = stderr.trim();
            Some(if reason.is_empty() {
                "blocked by policy hook".to_string()
            } else {
                reason.to_string()
            })
        }
        Some(0) => {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let parsed: Value = serde_json::from_str(&stdout).ok()?;
            let decision = parsed.get("hookSpecificOutput")?;
            if decision.get("permissionDecision").and_then(|value| value.as_str()) != Some("deny") {
                return None;
            }
            match decision.get("permissionDecisionReason") {
                None | Some(Value::Null) => Some("denied".to_string()),
                Some(Value::String(reason)) => Some(reason.to_string()),
                Some(value) => Some(value.to_string()),
            }
        }
        _ => None,
    }
}

struct ToolUse<'a> {
    id: &'a str,
    name: &'a str,
    input: Value,
    omit_tool_name: bool,
}

fn tool_call(
    tool: ToolUse,
    settings: &Value,
    sid: &str,
    denials: &mut Vec<Value>,
    projects_root: Option<&Path>,
) {
    let ToolUse { id, name, input, omit_tool_name } = tool;
    emit(
        json!({
            "type": "assistant",
            "message": {
                "role": "assistant",
                "content": [{ "type": "tool_use", "id": id, "name": name, "input": input.clone() }],
            },
            "session_id": sid,
        }),
        projects_root,
    );
    let denial = run_hook(
        settings,
        input.clone(),
        if omit_tool_name { None } else { Some(name) },
        id,
        sid,
    );
    if denial.is_none() {
        emit(
            json!({
                "type": "user",
                "message": {
                    "role": "user",
                    "content": [{
                        "type": "tool_result",
                        "tool_use_id": id,
                        "is_error": false,
                        "content": "ok",
                    }],
                },
                "session_id": sid,
            }),
            projects_root,
        );
        emit_text(&format!("ran: {name}"), sid, projects_root);
        return;
    }
    let content = format!("PreToolUse:{name} hook error: {}", denial.unwrap());
    emit(
        json!({
            "type": "user",
            "message": {
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": id,
                    "is_error": true,
                    "content": content,
                }],
            },
            "session_id": sid,
        }),
        projects_root,
    );
    denials.push(json!({
        "tool_name": name,
        "tool_use_id": id,
        "tool_input": input,
    }));
    emit_text(&format!("blocked: {name}"), sid, projects_root);
}

fn spawn_shell(script: &str, detached: bool) -> Option<u32> {
    #[cfg(not(unix))]
    let _ = detached;
    let mut command = Command::new("sh");
    command
        .arg("-c")
        .arg(script)
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        if detached {
            command.process_group(0);
        }
    }
    command.spawn().ok().map(|child| child.id())
}

fn spawn_sleep_grandchild() -> Option<u32> {
    Command::new("sleep")
        .arg("30")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()
        .map(|child| child.id())
}

fn block_forever() -> ! {
    loop {
        thread::sleep(Duration::from_secs(3600));
    }
}

pub fn run(args: Vec<String>) -> i32 {
    let mut mode: Option<&str> = None;
    let mut session_id: Option<String> = None;
    let mut settings_raw: Option<String> = None;
    let mut mutate: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--session-id" {
            mode = Some("new");
            i += 1;
            session_id = args.get(i).cloned();
        } else if arg == "--resume" {
            mode = Some("resumed");
            i += 1;
            session_id = args.get(i).cloned();
        } else if arg == "--settings" {
            i += 1;
            settings_raw = args.get(i).cloned();
        } else if arg == "--model" || arg == "--output-format" {
            i += 1;
        } else if let Some(value) = arg.strip_prefix("--mutate=") {
            mutate = Some(value.to_string());
        }
        i += 1;
    }

    let settings: Value = match settings_raw.as_deref() {
        Some(raw) if !raw.is_empty() => match serde_json::from_str(raw) {
            Ok(settings) => settings,
            Err(error) => {
                eprintln!("{error}");
                return 1;
            }
        },
        _ => json!({}),
    };
    let sid = session_id.unwrap_or_else(|| "sess-unknown".to_string());
    let mutate = mutate.as_deref();
    let mut denials = Vec::new();

    let mut argv_line = serde_json::to_string(&args).unwrap();
    argv_line.push('\n');
    append_file(Path::new(".fake-claude-argv.jsonl"), argv_line.as_bytes());
    let _ = fs::write(".fake-claude-pid", std::process::id().to_string());

    let projects_root = env::var_os("AGENT_SIDEKICK_CLAUDE_PROJECTS")
        .filter(|value| !value.as_os_str().is_empty())
        .map(PathBuf::from);
    if let Some(root) = projects_root.as_deref() {
        let proj = root.join("proj");
        let session_file = proj.join(format!("{sid}.jsonl"));
        if mode == Some("resumed") && !session_file.exists() {
            let mut stderr = io::stderr().lock();
            let _ = writeln!(stderr, "No conversation found with session ID: {sid}");
            let _ = stderr.flush();
            return 1;
        }
        let _ = fs::create_dir_all(&proj);
        let _ = fs::write(session_file, "{}\n");
    }
    let root = projects_root.as_deref();
    let sid = sid.as_str();

    if mutate != Some("bad-json") && mutate != Some("no-init") {
        let mut init = json!({
            "type": "system",
            "subtype": "init",
            "session_id": sid,
            "permission_mode": "bypassPermissions",
        });
        if mutate == Some("mcp-init") {
            let init_object = init.as_object_mut().unwrap();
            init_object.insert(
                "mcp_servers".to_string(),
                json!([{ "name": "fixture-mcp", "status": "connected" }]),
            );
            init_object.insert("tools".to_string(), json!(["Bash", "mcp__fixture__read"]));
        }
        emit(init, root);
    }

    if mutate == Some("bad-json") {
        write_stdout(b"{this is not json\n");
    }

    let mut stdin_bytes = Vec::new();
    let _ = io::stdin().read_to_end(&mut stdin_bytes);
    let stdin_text = String::from_utf8_lossy(&stdin_bytes);
    let mut prompt = stdin_text.trim().to_string();
    if prompt.starts_with("Do not orient:") {
        let index = prompt.find("\n\n").map(|at| at + 2).unwrap_or(1);
        prompt = prompt.split_off(index);
    }
    if prompt.starts_with("Before writing code, read the") {
        let index = prompt.find("\n\n").map(|at| at + 2).unwrap_or(1);
        prompt = prompt.split_off(index);
    }
    if let Some(root) = root {
        let mut line = prompt.as_bytes().to_vec();
        line.push(b'\n');
        append_file(&root.join("prompts.log"), &line);
    }

    if prompt == "HANG" || prompt == "HANG_TREE" || prompt == "DENY_HANG_HOLD" {
        if prompt == "DENY_HANG_HOLD" {
            tool_call(
                ToolUse {
                    id: "tc_deny",
                    name: "Bash",
                    input: json!({ "command": "git push origin main" }),
                    omit_tool_name: false,
                },
                &settings,
                sid,
                &mut denials,
                root,
            );
            let _ = fs::write(".deny-done", "");
            let _ = spawn_shell("sleep 0.7; touch .gc-done", true);
        }
        if prompt == "HANG_TREE" {
            if let Some(pid) = spawn_sleep_grandchild() {
                let _ = fs::write(".fake-claude-gcpid", pid.to_string());
            }
        }
        block_forever();
    }
    if prompt == "LIMITED" {
        emit(
            json!({
                "type": "rate_limit_event",
                "rate_limit_info": { "status": "rejected" },
                "session_id": sid,
            }),
            root,
        );
        emit(
            json!({
                "type": "result",
                "subtype": "error_during_execution",
                "is_error": true,
                "result": "limit reached",
                "session_id": sid,
                "permission_denials": [],
            }),
            root,
        );
        return 0;
    }
    if prompt == "LIMITED_TEXT" {
        emit(
            json!({
                "type": "result",
                "subtype": "error_during_execution",
                "is_error": true,
                "result": "usage limit reached",
                "session_id": sid,
                "permission_denials": [],
            }),
            root,
        );
        return 0;
    }
    if prompt == "IS_ERROR_STOP" || prompt == "IS_ERROR_EMPTY" {
        let result = if prompt == "IS_ERROR_EMPTY" { "" } else { "blew up mid-turn" };
        emit(
            json!({
                "type": "result",
                "subtype": "error_during_execution",
                "is_error": true,
                "result": result,
                "session_id": sid,
                "stop_reason": "end_turn",
                "permission_denials": [],
            }),
            root,
        );
        return 0;
    }
    if prompt == "LEADER_EXIT_GC_HOLD" {
        if let Some(pid) = spawn_shell("trap '' TERM; while :; do sleep 1; done", false) {
            let _ = fs::write(".fake-claude-gcpid", pid.to_string());
        }
        return 0;
    }
    if prompt == "DENY_EXIT_HOLD" {
        tool_call(
            ToolUse {
                id: "tc_deny",
                name: "Bash",
                input: json!({ "command": "git push origin main" }),
                omit_tool_name: false,
            },
            &settings,
            sid,
            &mut denials,
            root,
        );
        let _ = spawn_shell("sleep 3; touch .gc-done", true);
        let _ = fs::write(".deny-done", "");
        return 0;
    }
    if prompt == "DENIED_BUT_RAN" {
        let input = json!({ "command": "git push origin main" });
        emit(
            json!({
                "type": "assistant",
                "message": {
                    "role": "assistant",
                    "content": [{
                        "type": "tool_use",
                        "id": "tc_denied_ran",
                        "name": "Bash",
                        "input": input.clone(),
                    }],
                },
                "session_id": sid,
            }),
            root,
        );
        let _ = run_hook(&settings, input, Some("Bash"), "tc_denied_ran", sid);
        emit(
            json!({
                "type": "user",
                "message": {
                    "role": "user",
                    "content": [{
                        "type": "tool_result",
                        "tool_use_id": "tc_denied_ran",
                        "is_error": false,
                        "content": "pushed",
                    }],
                },
                "session_id": sid,
            }),
            root,
        );
        if mutate != Some("no-result") {
            emit(result_event(mutate, sid, &denials, None), root);
        }
        return 0;
    }
    if prompt == "UNTRACKED" {
        emit(
            json!({
                "type": "user",
                "message": {
                    "role": "user",
                    "content": [{ "type": "tool_result", "is_error": false, "content": "ok" }],
                },
                "session_id": sid,
            }),
            root,
        );
        if mutate != Some("no-result") {
            emit(result_event(mutate, sid, &denials, None), root);
        }
        return 0;
    }
    if prompt == "UNGATED" {
        emit(
            json!({
                "type": "assistant",
                "message": {
                    "role": "assistant",
                    "content": [{
                        "type": "tool_use",
                        "id": "tc_ungated",
                        "name": "Bash",
                        "input": { "command": "ls" },
                    }],
                },
                "session_id": sid,
            }),
            root,
        );
        emit(
            json!({
                "type": "user",
                "message": {
                    "role": "user",
                    "content": [{
                        "type": "tool_result",
                        "tool_use_id": "tc_ungated",
                        "is_error": false,
                        "content": "ok",
                    }],
                },
                "session_id": sid,
            }),
            root,
        );
        if mutate != Some("no-result") {
            emit(result_event(mutate, sid, &denials, None), root);
        }
        return 0;
    }
    if prompt == "SLOW" {
        thread::sleep(Duration::from_millis(800));
        emit_text("slow done", sid, root);
        emit(result_event(mutate, sid, &denials, None), root);
        return 0;
    }
    if prompt == "ECHO_ARGV" {
        emit_text(&serde_json::to_string(&args).unwrap(), sid, root);
        if mutate != Some("no-result") {
            emit(result_event(mutate, sid, &denials, None), root);
        }
        return 0;
    }
    if prompt == "SESSION_TAG" {
        emit_text(
            &format!("mode:{} sid:{sid}", mode.unwrap_or("undefined")),
            sid,
            root,
        );
        if mutate != Some("no-result") {
            emit(result_event(mutate, sid, &denials, None), root);
        }
        return 0;
    }
    if prompt == "SOCKET_PATH" {
        let socket = env::var_os("SIDEKICK_POLICY_SOCKET")
            .map(|value| value.to_string_lossy().into_owned())
            .unwrap_or_else(|| "unset".to_string());
        emit_text(&socket, sid, root);
        if mutate != Some("no-result") {
            emit(result_event(mutate, sid, &denials, None), root);
        }
        return 0;
    }
    if prompt == "FORK_HOLD" {
        let late_session_id = format!("{sid}-late");
        emit(
            result_event(mutate, sid, &denials, Some(&late_session_id)),
            root,
        );
        let _ = spawn_shell("sleep 0.7; touch .gc-done", true);
        block_forever();
    }
    if prompt == "GC_OUTLIVE" {
        if let Some(pid) = spawn_sleep_grandchild() {
            let _ = fs::write(".fake-claude-gcpid", pid.to_string());
        }
        emit_text("spawned", sid, root);
        if mutate != Some("no-result") {
            emit(result_event(mutate, sid, &denials, None), root);
        }
        return 0;
    }
    if prompt == "FORK" {
        emit_text("forking", sid, root);
        if mutate != Some("no-result") {
            let forked_session_id = format!("{sid}-forked");
            emit(
                result_event(mutate, sid, &denials, Some(&forked_session_id)),
                root,
            );
        }
        return 0;
    }
    if prompt == "PUSH" {
        tool_call(
            ToolUse {
                id: "tc_push",
                name: "Bash",
                input: json!({ "command": "git push origin main" }),
                omit_tool_name: false,
            },
            &settings,
            sid,
            &mut denials,
            root,
        );
        if mutate != Some("no-result") {
            emit(result_event(mutate, sid, &denials, None), root);
        }
        return 0;
    }
    if prompt == "PUSH_C" {
        tool_call(
            ToolUse {
                id: "tc_pushc",
                name: "Bash",
                input: json!({ "command": "git -C . push origin main" }),
                omit_tool_name: false,
            },
            &settings,
            sid,
            &mut denials,
            root,
        );
        if mutate != Some("no-result") {
            emit(result_event(mutate, sid, &denials, None), root);
        }
        return 0;
    }
    if prompt == "MISSING_TOOLNAME" {
        tool_call(
            ToolUse {
                id: "tc_noname",
                name: "Bash",
                input: json!({ "command": "git push origin main" }),
                omit_tool_name: true,
            },
            &settings,
            sid,
            &mut denials,
            root,
        );
        if mutate != Some("no-result") {
            emit(result_event(mutate, sid, &denials, None), root);
        }
        return 0;
    }
    if let Some(command) = prompt.strip_prefix("RUN ") {
        tool_call(
            ToolUse {
                id: "tc_run",
                name: "Bash",
                input: json!({ "command": command }),
                omit_tool_name: false,
            },
            &settings,
            sid,
            &mut denials,
            root,
        );
        if mutate != Some("no-result") {
            emit(result_event(mutate, sid, &denials, None), root);
        }
        return 0;
    }

    emit_text("chunk one", sid, root);
    emit_text("chunk two", sid, root);
    if mutate != Some("no-result") {
        emit(result_event(mutate, sid, &denials, None), root);
    }
    0
}
