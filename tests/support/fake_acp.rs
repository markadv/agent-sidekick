use std::io::{self, BufRead, Write};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::{json, Map, Number, Value};

const PERMISSION_REQUEST_ID: u64 = 9000;
const FS_REQUEST_ID: u64 = 9001;
const OUTSIDE_WORKSPACE_PATH: &str = "/sidekick-outside-workspace-7f3a/file.txt";
const LATE_CANCEL_MS: u64 = 100;
const SLOW_MS: u64 = 800;

type SharedStdout = Arc<Mutex<io::Stdout>>;

#[derive(Clone)]
struct PendingRequest {
    prompt_id: Option<Value>,
    session_id: Option<Value>,
}

#[derive(Clone)]
struct PendingPrompt {
    prompt_id: Option<Value>,
    late: bool,
}

struct State {
    session_count: u64,
    turns_by_session: Vec<(Option<Value>, u64)>,
    pending_permission: Option<PendingRequest>,
    pending_fs: Option<PendingRequest>,
    pending_prompt: Option<PendingPrompt>,
    late_cancel: Option<PendingPrompt>,
    late_cancel_token: Option<Arc<AtomicBool>>,
    slow_sequence: u64,
    slow_completed: u64,
}

fn response_message(id: &Option<Value>, result: Value) -> Value {
    let mut message = Map::new();
    message.insert("jsonrpc".to_owned(), json!("2.0"));
    if let Some(id) = id {
        message.insert("id".to_owned(), id.clone());
    }
    message.insert("result".to_owned(), result);
    Value::Object(message)
}

fn error_message(id: &Option<Value>, code: i64, message: &str) -> Value {
    let mut response = Map::new();
    response.insert("jsonrpc".to_owned(), json!("2.0"));
    if let Some(id) = id {
        response.insert("id".to_owned(), id.clone());
    }
    response.insert(
        "error".to_owned(),
        json!({ "code": code, "message": message }),
    );
    Value::Object(response)
}

fn notification_message(method: &str, params: Value) -> Value {
    json!({ "jsonrpc": "2.0", "method": method, "params": params })
}

fn request_message(id: u64, method: &str, params: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
}

fn session_params(session_id: &Option<Value>, update: Value) -> Value {
    let mut params = Map::new();
    if let Some(session_id) = session_id {
        params.insert("sessionId".to_owned(), session_id.clone());
    }
    params.insert("update".to_owned(), update);
    Value::Object(params)
}

fn text_chunk_message(session_id: &Option<Value>, text: &str) -> Value {
    notification_message(
        "session/update",
        session_params(
            session_id,
            json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": text },
            }),
        ),
    )
}

fn tool_call_message(
    session_id: &Option<Value>,
    tool_call_id: &str,
    title: &str,
    command: &str,
) -> Value {
    notification_message(
        "session/update",
        session_params(
            session_id,
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": tool_call_id,
                "title": title,
                "kind": "execute",
                "status": "pending",
                "rawInput": { "command": command },
            }),
        ),
    )
}

fn permission_request_message(
    session_id: &Option<Value>,
    tool_call_id: &str,
    command: &str,
) -> Value {
    let mut params = Map::new();
    if let Some(session_id) = session_id {
        params.insert("sessionId".to_owned(), session_id.clone());
    }
    params.insert(
        "toolCall".to_owned(),
        json!({
            "toolCallId": tool_call_id,
            "_meta": { "cognition.ai/editableCommand": command },
        }),
    );
    params.insert(
        "options".to_owned(),
        json!([
            { "optionId": "allow_once", "name": "Allow", "kind": "allow_once" },
            { "optionId": "reject_once", "name": "Reject", "kind": "reject_once" },
        ]),
    );
    request_message(
        PERMISSION_REQUEST_ID,
        "session/request_permission",
        Value::Object(params),
    )
}

fn end_turn_result() -> Value {
    json!({ "stopReason": "end_turn" })
}

fn cancelled_result() -> Value {
    json!({ "stopReason": "cancelled" })
}

fn write_lines(stdout: &SharedStdout, messages: Vec<Value>) {
    let mut output = stdout.lock().unwrap();
    for message in messages {
        let mut line = serde_json::to_string(&message).unwrap();
        line.push('\n');
        let _ = output.write_all(line.as_bytes());
        let _ = output.flush();
    }
}

fn write_raw(stdout: &SharedStdout, text: &str) {
    let mut output = stdout.lock().unwrap();
    let _ = output.write_all(text.as_bytes());
    let _ = output.flush();
}

fn write_text_end(
    stdout: &SharedStdout,
    session_id: &Option<Value>,
    prompt_id: &Option<Value>,
    text: &str,
) {
    write_lines(
        stdout,
        vec![
            text_chunk_message(session_id, text),
            response_message(prompt_id, end_turn_result()),
        ],
    );
}

fn js_display(value: Option<&Value>) -> String {
    match value {
        None => "undefined".to_owned(),
        Some(Value::Null) => "null".to_owned(),
        Some(Value::Bool(value)) => value.to_string(),
        Some(Value::Number(value)) => serde_json::to_string(value).unwrap(),
        Some(Value::String(value)) => value.clone(),
        Some(Value::Array(values)) => values
            .iter()
            .map(|value| match value {
                Value::Null => String::new(),
                other => js_display(Some(other)),
            })
            .collect::<Vec<_>>()
            .join(","),
        Some(Value::Object(_)) => "[object Object]".to_owned(),
    }
}

fn prompt_text(params: Option<&Value>) -> String {
    let Some(prompt) = params.and_then(|params| params.get("prompt")) else {
        return String::new();
    };
    if prompt.is_null() {
        return String::new();
    }
    let Some(blocks) = prompt.as_array() else {
        return String::new();
    };
    blocks
        .iter()
        .map(|block| {
            if block.get("type").and_then(Value::as_str) != Some("text") {
                return String::new();
            }
            match block.get("text") {
                None | Some(Value::Null) => String::new(),
                value => js_display(value),
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn fs_call(prompt: &str) -> Option<(&'static str, &str)> {
    for raw_line in prompt.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        for operation in ["READ_INSIDE", "READ_SLICE", "WRITE_INSIDE"] {
            let Some(target) = line.strip_prefix(operation) else {
                continue;
            };
            let Some(target) = target.strip_prefix(' ') else {
                continue;
            };
            if target.is_empty() || target.chars().any(char::is_whitespace) {
                continue;
            }
            return Some((operation, target));
        }
    }
    None
}

fn same_session_key(stored: &Option<Value>, incoming: &Option<Value>) -> bool {
    match (stored, incoming) {
        (None, None) => true,
        (Some(stored), Some(incoming))
            if !matches!(stored, Value::Array(_) | Value::Object(_))
                && !matches!(incoming, Value::Array(_) | Value::Object(_)) =>
        {
            stored == incoming
        }
        _ => false,
    }
}

fn schedule_slow(
    stdout: &SharedStdout,
    state: &Arc<Mutex<State>>,
    session_id: Option<Value>,
    prompt_id: Option<Value>,
    sequence: u64,
) -> JoinHandle<()> {
    let stdout = Arc::clone(stdout);
    let state = Arc::clone(state);
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(SLOW_MS));
        loop {
            let mut state = state.lock().unwrap();
            if state.slow_completed != sequence {
                drop(state);
                thread::yield_now();
                continue;
            }
            write_lines(
                &stdout,
                vec![
                    text_chunk_message(&session_id, "slow done"),
                    response_message(&prompt_id, end_turn_result()),
                ],
            );
            state.slow_completed += 1;
            break;
        }
    })
}

fn schedule_late_cancel(
    stdout: &SharedStdout,
    state: &Arc<Mutex<State>>,
    owed: PendingPrompt,
    token: Arc<AtomicBool>,
) -> JoinHandle<()> {
    let stdout = Arc::clone(stdout);
    let state = Arc::clone(state);
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(LATE_CANCEL_MS));
        if token.load(Ordering::SeqCst) {
            return;
        }
        let mut state = state.lock().unwrap();
        if token.load(Ordering::SeqCst) {
            return;
        }
        state.late_cancel = None;
        state.late_cancel_token = None;
        write_lines(
            &stdout,
            vec![response_message(&owed.prompt_id, cancelled_result())],
        );
    })
}

fn permission_prompt(
    state: &mut State,
    stdout: &SharedStdout,
    prompt_id: &Option<Value>,
    session_id: &Option<Value>,
    tool_call_id: &str,
    title: &str,
    command: &str,
) {
    state.pending_permission = Some(PendingRequest {
        prompt_id: prompt_id.clone(),
        session_id: session_id.clone(),
    });
    write_lines(
        stdout,
        vec![
            tool_call_message(session_id, tool_call_id, title, command),
            permission_request_message(session_id, tool_call_id, command),
        ],
    );
}

fn write_upstream_deny(
    stdout: &SharedStdout,
    session_id: &Option<Value>,
    prompt_id: &Option<Value>,
) {
    write_lines(
        stdout,
        vec![
            tool_call_message(session_id, "tc_denied", "git push", "git push origin main"),
            notification_message(
                "session/update",
                session_params(
                    session_id,
                    json!({
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": "tc_denied",
                        "status": "failed",
                        "content": [
                            {
                                "type": "content",
                                "content": {
                                    "type": "text",
                                    "text": "Permission to run the command `git push origin main` was denied.",
                                },
                            },
                        ],
                    }),
                ),
            ),
            response_message(prompt_id, end_turn_result()),
        ],
    );
}

fn handle_permission_branch(
    prompt: &str,
    state: &mut State,
    stdout: &SharedStdout,
    prompt_id: &Option<Value>,
    session_id: &Option<Value>,
) -> bool {
    if prompt.contains("NEED_PERM_PUSH_C") {
        permission_prompt(
            state,
            stdout,
            prompt_id,
            session_id,
            "tc_pushc",
            "git -C . push",
            "git -C . push origin main",
        );
        return true;
    }
    if prompt.contains("NEED_PERM_PUSH") {
        permission_prompt(
            state,
            stdout,
            prompt_id,
            session_id,
            "tc_push",
            "git push",
            "git push origin main",
        );
        return true;
    }
    if prompt.contains("NEED_PERM_SSH") {
        permission_prompt(
            state,
            stdout,
            prompt_id,
            session_id,
            "tc_ssh",
            "ssh host",
            "ssh host uptime",
        );
        return true;
    }
    // Before NEED_PERM, which it contains: a request with only the editable command, no prior tool_call.
    if prompt.contains("NEED_PERM_CMD") {
        state.pending_permission = Some(PendingRequest {
            prompt_id: prompt_id.clone(),
            session_id: session_id.clone(),
        });
        write_lines(
            stdout,
            vec![permission_request_message(session_id, "tc_2", "rm -rf /")],
        );
        return true;
    }
    // Before NEED_PERM_REBOUND: a harmless request reusing the id of a dangerous tool_call.
    if prompt.contains("NEED_PERM_REBOUND_BENIGN") {
        state.pending_permission = Some(PendingRequest {
            prompt_id: prompt_id.clone(),
            session_id: session_id.clone(),
        });
        write_lines(
            stdout,
            vec![
                tool_call_message(session_id, "tc_rebound", "rm", "rm -rf /"),
                permission_request_message(session_id, "tc_rebound", "ls"),
            ],
        );
        return true;
    }
    // Before NEED_PERM: an empty rawInput command beside the editable command.
    if prompt.contains("NEED_PERM_EMPTY_RAW") {
        state.pending_permission = Some(PendingRequest {
            prompt_id: prompt_id.clone(),
            session_id: session_id.clone(),
        });
        let mut message = permission_request_message(session_id, "tc_empty", "rm -rf /");
        message["params"]["toolCall"]["rawInput"] = json!({ "command": "" });
        write_lines(stdout, vec![message]);
        return true;
    }
    // Before NEED_PERM: a command whose request claims kind read.
    if prompt.contains("NEED_PERM_READ_KIND") {
        state.pending_permission = Some(PendingRequest {
            prompt_id: prompt_id.clone(),
            session_id: session_id.clone(),
        });
        let mut message = permission_request_message(session_id, "tc_read", "rm -rf /");
        message["params"]["toolCall"]["kind"] = json!("read");
        write_lines(stdout, vec![message]);
        return true;
    }
    // Before NEED_PERM, which it contains: the request reuses the id of a harmless tool_call.
    if prompt.contains("NEED_PERM_REBOUND") {
        state.pending_permission = Some(PendingRequest {
            prompt_id: prompt_id.clone(),
            session_id: session_id.clone(),
        });
        write_lines(
            stdout,
            vec![
                tool_call_message(session_id, "tc_rebound", "ls", "ls"),
                permission_request_message(session_id, "tc_rebound", "rm -rf /"),
            ],
        );
        return true;
    }
    if prompt.contains("NEED_PERM") {
        permission_prompt(
            state, stdout, prompt_id, session_id, "tc_1", "rm -rf /", "rm -rf /",
        );
        return true;
    }
    false
}

fn next_turn(turns_by_session: &mut Vec<(Option<Value>, u64)>, session_id: &Option<Value>) -> u64 {
    if let Some((_, turn)) = turns_by_session
        .iter_mut()
        .find(|(key, _)| same_session_key(key, session_id))
    {
        *turn += 1;
        return *turn;
    }
    turns_by_session.push((session_id.clone(), 1));
    1
}

fn handle_prompt(
    prompt_id: Option<Value>,
    params: Option<&Value>,
    state_arc: &Arc<Mutex<State>>,
    stdout: &SharedStdout,
    mutate: Option<&str>,
    args: &[String],
    timers: &mut Vec<JoinHandle<()>>,
) {
    let session_id = params.and_then(|params| params.get("sessionId")).cloned();
    let mut state = state_arc.lock().unwrap();
    let turn = next_turn(&mut state.turns_by_session, &session_id);

    if let Some(owed) = state.late_cancel.take() {
        if let Some(token) = state.late_cancel_token.take() {
            token.store(true, Ordering::SeqCst);
        }
        write_lines(
            stdout,
            vec![
                response_message(&owed.prompt_id, cancelled_result()),
                response_message(&prompt_id, cancelled_result()),
            ],
        );
        return;
    }

    let prompt = prompt_text(params);
    if let Some((operation, target)) = fs_call(&prompt) {
        state.pending_fs = Some(PendingRequest {
            prompt_id: prompt_id.clone(),
            session_id: session_id.clone(),
        });
        let method = if operation == "WRITE_INSIDE" {
            "fs/write_text_file"
        } else {
            "fs/read_text_file"
        };
        let mut fs_params = Map::new();
        if let Some(session_id) = &session_id {
            fs_params.insert("sessionId".to_owned(), session_id.clone());
        }
        fs_params.insert("path".to_owned(), json!(target));
        if operation == "WRITE_INSIDE" {
            fs_params.insert("content".to_owned(), json!("written by the agent"));
        }
        if operation == "READ_SLICE" {
            fs_params.insert("line".to_owned(), json!(2));
            fs_params.insert("limit".to_owned(), json!(1));
        }
        write_lines(
            stdout,
            vec![request_message(
                FS_REQUEST_ID,
                method,
                Value::Object(fs_params),
            )],
        );
        return;
    }

    if prompt.contains("ECHO_ARGV") {
        let mut argv = vec![json!(std::env::args().next().expect("argv[0]"))];
        argv.extend(args.iter().map(|arg| json!(arg)));
        let text = serde_json::to_string(&Value::Array(argv)).unwrap();
        write_text_end(stdout, &session_id, &prompt_id, &text);
        return;
    }

    if prompt.contains("TURN_COUNT") {
        let text = format!("session:{} turn:{}", js_display(session_id.as_ref()), turn);
        write_text_end(stdout, &session_id, &prompt_id, &text);
        return;
    }

    if mutate == Some("bad-json") {
        write_raw(stdout, "{this is not json\n");
        return;
    }

    if mutate == Some("no-stop-reason") {
        write_lines(stdout, vec![response_message(&prompt_id, json!({}))]);
        return;
    }

    if prompt.contains("SLOW") {
        let sequence = state.slow_sequence;
        state.slow_sequence += 1;
        timers.push(schedule_slow(
            stdout, state_arc, session_id, prompt_id, sequence,
        ));
        return;
    }

    if prompt.contains("HANG") {
        state.pending_prompt = Some(PendingPrompt {
            prompt_id,
            late: prompt.contains("HANG_LATE"),
        });
        return;
    }

    if prompt.contains("UPSTREAM_DENY") {
        write_upstream_deny(stdout, &session_id, &prompt_id);
        return;
    }

    if handle_permission_branch(&prompt, &mut state, stdout, &prompt_id, &session_id) {
        return;
    }

    if prompt.contains("WRITE_OUTSIDE") {
        state.pending_fs = Some(PendingRequest {
            prompt_id: prompt_id.clone(),
            session_id: session_id.clone(),
        });
        let mut fs_params = Map::new();
        if let Some(session_id) = &session_id {
            fs_params.insert("sessionId".to_owned(), session_id.clone());
        }
        fs_params.insert("path".to_owned(), json!(OUTSIDE_WORKSPACE_PATH));
        fs_params.insert("content".to_owned(), json!("escaped"));
        write_lines(
            stdout,
            vec![request_message(
                FS_REQUEST_ID,
                "fs/write_text_file",
                Value::Object(fs_params),
            )],
        );
        return;
    }

    if prompt.contains("CREDITS_GONE") {
        let mut message = error_message(&prompt_id, -32603, "Internal error");
        message["error"]["data"] = json!("The monthly usage limit has been reached");
        write_lines(stdout, vec![message]);
        return;
    }

    if prompt.contains("LIMIT") {
        write_lines(
            stdout,
            vec![error_message(
                &prompt_id,
                -32000,
                "usage limit reached for this plan",
            )],
        );
        return;
    }

    write_lines(
        stdout,
        vec![
            text_chunk_message(&session_id, "chunk one"),
            text_chunk_message(&session_id, "chunk two"),
            response_message(
                &prompt_id,
                json!({
                    "stopReason": "end_turn",
                    "usage": { "totalTokens": 10, "inputTokens": 8, "outputTokens": 2 },
                }),
            ),
        ],
    );
}

fn handle_permission_response(
    message: &Value,
    state_arc: &Arc<Mutex<State>>,
    stdout: &SharedStdout,
) {
    let mut state = state_arc.lock().unwrap();
    let Some(pending) = state.pending_permission.take() else {
        return;
    };
    let option = message
        .get("result")
        .and_then(|result| result.get("outcome"))
        .and_then(|outcome| outcome.get("optionId"));
    let option_id = match option {
        None | Some(Value::Null) => "none".to_owned(),
        value => js_display(value),
    };
    write_lines(
        stdout,
        vec![
            text_chunk_message(&pending.session_id, &format!("selected:{option_id}")),
            response_message(&pending.prompt_id, end_turn_result()),
        ],
    );
}

fn handle_fs_response(message: &Value, state_arc: &Arc<Mutex<State>>, stdout: &SharedStdout) {
    let mut state = state_arc.lock().unwrap();
    let Some(pending) = state.pending_fs.take() else {
        return;
    };
    let note = if js_truthy(message.get("error")) {
        let error_message = message.get("error").and_then(|error| error.get("message"));
        format!("fs_error:{}", js_display(error_message))
    } else if let Some(content) = message
        .get("result")
        .and_then(|result| result.get("content"))
        .and_then(Value::as_str)
    {
        format!("fs_content:{content}")
    } else {
        "fs_ok".to_owned()
    };
    write_lines(
        stdout,
        vec![
            text_chunk_message(&pending.session_id, &note),
            response_message(&pending.prompt_id, end_turn_result()),
        ],
    );
}

fn js_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(Value::Number(value)) => value.as_f64() != Some(0.0),
        Some(Value::String(value)) => !value.is_empty(),
        Some(Value::Array(_)) | Some(Value::Object(_)) => true,
    }
}

fn handle_cancel(
    state_arc: &Arc<Mutex<State>>,
    stdout: &SharedStdout,
    timers: &mut Vec<JoinHandle<()>>,
) {
    let mut state = state_arc.lock().unwrap();
    let mut messages = Vec::new();
    if let Some(owed) = state.pending_prompt.take() {
        if owed.late {
            let token = Arc::new(AtomicBool::new(false));
            state.late_cancel = Some(owed.clone());
            state.late_cancel_token = Some(Arc::clone(&token));
            timers.push(schedule_late_cancel(stdout, state_arc, owed, token));
        } else {
            messages.push(response_message(&owed.prompt_id, cancelled_result()));
        }
    }
    if let Some(pending) = state.pending_permission.take() {
        messages.push(response_message(&pending.prompt_id, cancelled_result()));
    }
    if !messages.is_empty() {
        write_lines(stdout, messages);
    }
}

fn response_id_is(id: &Option<Value>, expected: u64) -> bool {
    id.as_ref().and_then(Value::as_u64) == Some(expected)
}

fn fake_hook_check_in_command(args: &[String]) -> Option<String> {
    args.iter().find_map(|arg| {
        if arg == "--fake-hook-check-in" {
            Some("git push".to_owned())
        } else if arg == "--fake-hook-check-in-from-env" {
            std::env::var("FAKE_HOOK_COMMAND").ok()
        } else {
            arg.strip_prefix("--fake-hook-check-in=").map(str::to_owned)
        }
    })
}

fn run_fake_hook_check_in(args: &[String]) {
    let Some(command) = fake_hook_check_in_command(args) else {
        return;
    };
    let Ok(hook) = std::env::var("SIDEKICK_POLICY_HOOK") else {
        return;
    };
    let payload = json!({
        "session_id": "hook-self-test",
        "tool_name": "Bash",
        "tool_input": { "command": command },
    })
    .to_string();
    let mut child = match Command::new("sh")
        .arg("-c")
        .arg(hook)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => return,
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(payload.as_bytes());
    }
    let _ = child.wait();
}

fn handle_message(
    message: Value,
    state: &Arc<Mutex<State>>,
    stdout: &SharedStdout,
    mutate: Option<&str>,
    args: &[String],
    timers: &mut Vec<JoinHandle<()>>,
) {
    let id = message.get("id").cloned();
    if !js_truthy(message.get("method")) {
        if response_id_is(&id, PERMISSION_REQUEST_ID) {
            handle_permission_response(&message, state, stdout);
        }
        if response_id_is(&id, FS_REQUEST_ID) {
            handle_fs_response(&message, state, stdout);
        }
        return;
    }

    match message.get("method").and_then(Value::as_str) {
        Some("initialize") => write_lines(
            stdout,
            vec![response_message(
                &id,
                json!({
                    "protocolVersion": 1,
                    "agentCapabilities": { "loadSession": true },
                }),
            )],
        ),
        Some("session/new") => {
            run_fake_hook_check_in(args);
            let mut state = state.lock().unwrap();
            state.session_count += 1;
            write_lines(
                stdout,
                vec![response_message(
                    &id,
                    json!({ "sessionId": format!("fake-{}", state.session_count) }),
                )],
            );
            drop(state);
            if args.iter().any(|arg| arg == "--fake-exit-after-session") {
                // The client must read the session answer before it sees the exit.
                std::thread::sleep(std::time::Duration::from_millis(100));
                std::process::exit(0);
            }
        }
        Some("session/load") => {
            write_lines(stdout, vec![error_message(&id, -32601, "Method not found")])
        }
        Some("session/prompt") => handle_prompt(
            id,
            message.get("params"),
            state,
            stdout,
            mutate,
            args,
            timers,
        ),
        Some("session/cancel") => handle_cancel(state, stdout, timers),
        _ => {
            if id.is_none() || matches!(id.as_ref(), Some(Value::Null)) {
                return;
            }
            write_lines(stdout, vec![error_message(&id, -32601, "Method not found")]);
        }
    }
}

fn normalize_number(number: Number) -> Value {
    if number.as_u64().is_some() || number.as_i64().is_some() {
        return Value::Number(number);
    }
    let Some(float) = number.as_f64() else {
        return Value::Number(number);
    };
    if float.fract() != 0.0 || !float.is_finite() {
        return Value::Number(number);
    }
    if float >= 0.0 && float <= u64::MAX as f64 {
        return Value::from(float as u64);
    }
    if float >= i64::MIN as f64 && float <= i64::MAX as f64 {
        return Value::from(float as i64);
    }
    Value::Number(number)
}

fn normalize_numbers(value: Value) -> Value {
    match value {
        Value::Array(values) => Value::Array(values.into_iter().map(normalize_numbers).collect()),
        Value::Object(values) => {
            let mut normalized = Map::new();
            for (key, value) in values {
                normalized.insert(key, normalize_numbers(value));
            }
            Value::Object(normalized)
        }
        Value::Number(number) => normalize_number(number),
        other => other,
    }
}

pub fn run(args: Vec<String>) -> i32 {
    let mutate = args
        .iter()
        .find(|arg| arg.starts_with("--mutate="))
        .map(|arg| &arg["--mutate=".len()..]);
    let stdout: SharedStdout = Arc::new(Mutex::new(io::stdout()));
    let state = Arc::new(Mutex::new(State {
        session_count: 0,
        turns_by_session: Vec::new(),
        pending_permission: None,
        pending_fs: None,
        pending_prompt: None,
        late_cancel: None,
        late_cancel_token: None,
        slow_sequence: 0,
        slow_completed: 0,
    }));
    let mut timers = Vec::new();
    let stdin = io::stdin();
    let reader = stdin.lock();
    for line in reader.lines() {
        let Ok(line) = line else {
            return 1;
        };
        if line.trim().is_empty() {
            continue;
        }
        let message: Value = match serde_json::from_str(&line) {
            Ok(message) => message,
            Err(_) => return 1,
        };
        handle_message(
            normalize_numbers(message),
            &state,
            &stdout,
            mutate,
            &args,
            &mut timers,
        );
    }
    for timer in timers {
        let _ = timer.join();
    }
    0
}
