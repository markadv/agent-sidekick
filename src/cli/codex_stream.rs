use serde_json::{json, Value};

use crate::cli::{TokenUsage, TurnEnd};
use crate::util::{is_object_not_array, num};

pub struct CodexTurnParser {
    thread_id: Option<String>,
    warnings: Vec<String>,
    end: Option<TurnEnd>,
    emit: Box<dyn FnMut(Value) + Send>,
}

impl CodexTurnParser {
    pub fn new(emit: impl FnMut(Value) + Send + 'static) -> Self {
        Self {
            thread_id: None,
            warnings: Vec::new(),
            end: None,
            emit: Box::new(emit),
        }
    }

    pub fn thread_id(&self) -> Option<&str> {
        self.thread_id.as_deref()
    }

    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    pub fn result(&self) -> Option<&TurnEnd> {
        self.end.as_ref()
    }

    pub fn feed(&mut self, event: &Value) -> Result<(), String> {
        if !is_object_not_array(event) {
            return Err(
                "codex --json emitted an event that is not an object with a type".to_owned(),
            );
        }
        let event_type = match event.get("type").and_then(Value::as_str) {
            Some(event_type) => event_type,
            None => {
                return Err(
                    "codex --json emitted an event that is not an object with a type".to_owned(),
                );
            }
        };
        match event_type {
            "thread.started" => self.on_thread(event),
            "turn.started" => {}
            "item.started" => self.on_item(event, false),
            "item.completed" => self.on_item(event, true),
            "turn.completed" => self.on_completed(event),
            "turn.failed" => self.fail(failure_text(event.get("error"))),
            "error" => self.on_error(event),
            _ => {}
        }
        Ok(())
    }

    fn on_thread(&mut self, event: &Value) {
        let thread_id = match event.get("thread_id").and_then(Value::as_str) {
            Some(thread_id) => thread_id,
            None => return,
        };
        self.thread_id = Some(thread_id.to_owned());
        (self.emit.as_mut())(json!({ "sessionUpdate": "session_init", "sessionId": thread_id }));
    }

    fn on_item(&mut self, event: &Value, completed: bool) {
        let empty_item = Value::Object(serde_json::Map::new());
        let item = match event.get("item") {
            Some(item) if is_object_not_array(item) => item,
            _ => &empty_item,
        };
        let item_type = item
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        if item_type == "error" {
            if completed {
                self.warnings.push(string_value(item.get("message")));
            }
            return;
        }
        if item_type == "agent_message" {
            if completed {
                if let Some(text) = item.get("text").and_then(Value::as_str) {
                    (self.emit.as_mut())(json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": text },
                    }));
                }
            }
            return;
        }
        if matches!(item_type, "reasoning" | "todo_list") {
            return;
        }
        let kind = match item_type {
            "command_execution" => "execute",
            "file_change" => "edit",
            _ => "other",
        };
        let update = if completed {
            tool_update(item, kind)
        } else {
            tool_call(item, kind)
        };
        (self.emit.as_mut())(update);
    }

    fn on_completed(&mut self, event: &Value) {
        if matches!(self.end.as_ref(), Some(end) if end.is_error) {
            return;
        }
        let empty_usage = Value::Object(serde_json::Map::new());
        let usage = match event.get("usage") {
            Some(usage) if is_object_not_array(usage) => usage,
            _ => &empty_usage,
        };
        let missing = Value::Null;
        self.end = Some(TurnEnd {
            stop_reason: "end_turn".to_owned(),
            is_error: false,
            error_text: None,
            session_id: self.thread_id.clone(),
            usage: Some(TokenUsage {
                input_tokens: num(usage.get("input_tokens").unwrap_or(&missing)) as u64,
                output_tokens: num(usage.get("output_tokens").unwrap_or(&missing)) as u64,
                total_cost_usd: None,
            }),
        });
    }

    fn on_error(&mut self, event: &Value) {
        let message = event
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("codex error")
            .to_owned();
        self.fail(message);
    }

    fn fail(&mut self, message: String) {
        self.end = Some(TurnEnd {
            stop_reason: "error".to_owned(),
            is_error: true,
            error_text: Some(message),
            session_id: self.thread_id.clone(),
            usage: None,
        });
    }
}

fn tool_call(item: &Value, kind: &str) -> Value {
    if kind == "execute" {
        return json!({
            "sessionUpdate": "tool_call",
            "toolCallId": item.get("id").cloned().unwrap_or(Value::Null),
            "kind": kind,
            "status": "in_progress",
            "title": item.get("command").cloned().unwrap_or(Value::Null),
            "rawInput": { "command": item.get("command").cloned().unwrap_or(Value::Null) },
        });
    }
    if kind == "other" {
        return json!({
            "sessionUpdate": "tool_call",
            "toolCallId": item.get("id").cloned().unwrap_or(Value::Null),
            "kind": kind,
            "status": "in_progress",
            "title": item.get("type").cloned().unwrap_or(Value::Null),
            "rawInput": {},
        });
    }
    json!({
        "sessionUpdate": "tool_call",
        "toolCallId": item.get("id").cloned().unwrap_or(Value::Null),
        "kind": kind,
        "status": "in_progress",
        "title": "file_change",
        "rawInput": { "paths": change_paths(item) },
    })
}

fn tool_update(item: &Value, kind: &str) -> Value {
    let status = if item.get("status").and_then(Value::as_str) == Some("completed") {
        "completed"
    } else {
        "failed"
    };
    let mut update = json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": item.get("id").cloned().unwrap_or(Value::Null),
        "kind": kind,
        "status": status,
    });
    if kind == "edit" {
        update["rawInput"] = json!({ "paths": change_paths(item) });
    }
    update
}

fn change_paths(item: &Value) -> Vec<Value> {
    let changes = match item.get("changes").and_then(Value::as_array) {
        Some(changes) => changes,
        None => return Vec::new(),
    };
    changes
        .iter()
        .map(|change| {
            if is_object_not_array(change) {
                change.get("path").cloned().unwrap_or(Value::Null)
            } else {
                Value::Null
            }
        })
        .collect()
}

fn string_value(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.to_string(),
        Some(Value::Bool(value)) => value.to_string(),
        Some(Value::Number(value)) => value.to_string(),
        Some(Value::Array(values)) => values
            .iter()
            .map(|value| {
                if matches!(value, Value::Null) {
                    String::new()
                } else {
                    string_value(Some(value))
                }
            })
            .collect::<Vec<_>>()
            .join(","),
        Some(Value::Object(_)) => "[object Object]".to_owned(),
    }
}

fn failure_text(error: Option<&Value>) -> String {
    let message = match error {
        Some(error) if is_object_not_array(error) => error.get("message").and_then(Value::as_str),
        _ => None,
    };
    message.unwrap_or("codex turn failed").to_owned()
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::{Arc, Mutex};

    use serde_json::{json, Value};

    use super::CodexTurnParser;
    use crate::cli::{TokenUsage, TurnEnd};

    fn feed_all(lines: &[Value]) -> (CodexTurnParser, Arc<Mutex<Vec<Value>>>) {
        let updates = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&updates);
        let mut parser = CodexTurnParser::new(move |update| sink.lock().unwrap().push(update));
        for line in lines {
            parser.feed(line).unwrap();
        }
        (parser, updates)
    }

    fn fixture_events() -> Vec<Value> {
        fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/codex-turn.ndjson"
        ))
        .unwrap()
        .trim()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect()
    }

    fn assert_updates(updates: &Arc<Mutex<Vec<Value>>>, expected: Vec<Value>) {
        assert_eq!(updates.lock().unwrap().as_slice(), expected.as_slice());
    }

    #[test]
    fn the_thread_id_is_the_session_id() {
        let (parser, _) = feed_all(&fixture_events());
        assert_eq!(
            parser.thread_id(),
            Some("11111111-2222-3333-4444-555555555555")
        );
        assert_eq!(
            parser
                .result()
                .and_then(|result| result.session_id.as_deref()),
            Some("11111111-2222-3333-4444-555555555555")
        );
    }

    #[test]
    fn turn_completed_ends_the_turn_with_input_and_output_tokens_as_reported() {
        let (parser, _) = feed_all(&fixture_events());
        let expected = TurnEnd {
            stop_reason: "end_turn".to_owned(),
            is_error: false,
            error_text: None,
            session_id: Some("11111111-2222-3333-4444-555555555555".to_owned()),
            usage: Some(TokenUsage {
                input_tokens: 32028,
                output_tokens: 64,
                total_cost_usd: None,
            }),
        };
        assert_eq!(parser.result(), Some(&expected));
    }

    #[test]
    fn a_config_warning_before_turn_started_is_a_warning_not_an_error() {
        let (parser, _) = feed_all(&fixture_events());
        assert_eq!(parser.warnings().len(), 1);
        assert_eq!(
            parser.warnings()[0],
            "unknown configuration key `tui.example`"
        );
        assert_eq!(parser.result().map(|result| result.is_error), Some(false));
    }

    #[test]
    fn items_map_to_acp_shaped_updates() {
        let (_, updates) = feed_all(&fixture_events());
        assert_updates(
            &updates,
            vec![
                json!({ "sessionUpdate": "session_init", "sessionId": "11111111-2222-3333-4444-555555555555" }),
                json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": "item_1",
                    "kind": "execute",
                    "status": "in_progress",
                    "title": "/bin/zsh -lc ls",
                    "rawInput": { "command": "/bin/zsh -lc ls" },
                }),
                json!({
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "item_1",
                    "kind": "execute",
                    "status": "completed",
                }),
                json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": "item_2",
                    "kind": "edit",
                    "status": "in_progress",
                    "title": "file_change",
                    "rawInput": { "paths": ["/tmp/acme-example/notes.md"] },
                }),
                json!({
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "item_2",
                    "kind": "edit",
                    "status": "completed",
                    "rawInput": { "paths": ["/tmp/acme-example/notes.md"] },
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Listed the repo and added notes.md." },
                }),
            ],
        );
    }

    #[test]
    fn a_stream_with_no_turn_completed_has_no_result() {
        let events = fixture_events();
        let (parser, _) = feed_all(&events[..events.len() - 1]);
        assert_eq!(parser.result(), None);
    }

    #[test]
    fn turn_failed_is_an_error_turn_carrying_its_message() {
        let (parser, _) = feed_all(&[
            json!({ "type": "thread.started", "thread_id": "t-1" }),
            json!({ "type": "turn.started" }),
            json!({ "type": "turn.failed", "error": { "message": "You've hit your usage limit." } }),
        ]);
        let expected = TurnEnd {
            stop_reason: "error".to_owned(),
            is_error: true,
            error_text: Some("You've hit your usage limit.".to_owned()),
            session_id: Some("t-1".to_owned()),
            usage: None,
        };
        assert_eq!(parser.result(), Some(&expected));
    }

    #[test]
    fn an_error_event_after_turn_started_stays_an_error_even_if_turn_completed_follows() {
        let (parser, _) = feed_all(&[
            json!({ "type": "thread.started", "thread_id": "t-1" }),
            json!({ "type": "turn.started" }),
            json!({ "type": "error", "message": "stream disconnected" }),
            json!({ "type": "turn.completed", "usage": { "input_tokens": 1, "output_tokens": 1 } }),
        ]);
        let expected = TurnEnd {
            stop_reason: "error".to_owned(),
            is_error: true,
            error_text: Some("stream disconnected".to_owned()),
            session_id: Some("t-1".to_owned()),
            usage: None,
        };
        assert_eq!(parser.result(), Some(&expected));
    }

    #[test]
    fn a_top_level_error_before_turn_started_still_fails_the_turn() {
        let (parser, _) = feed_all(&[
            json!({ "type": "thread.started", "thread_id": "t-1" }),
            json!({ "type": "error", "message": "boom" }),
            json!({ "type": "turn.started" }),
            json!({ "type": "turn.completed", "usage": { "input_tokens": 1, "output_tokens": 1 } }),
        ]);
        let expected = TurnEnd {
            stop_reason: "error".to_owned(),
            is_error: true,
            error_text: Some("boom".to_owned()),
            session_id: Some("t-1".to_owned()),
            usage: None,
        };
        assert_eq!(parser.result(), Some(&expected));
    }

    #[test]
    fn a_non_zero_command_still_reaches_the_tool_check_as_a_terminal_update() {
        let (_, updates) = feed_all(&[
            json!({ "type": "turn.started" }),
            json!({
                "type": "item.completed",
                "item": {
                    "id": "item_9",
                    "type": "command_execution",
                    "command": "false",
                    "exit_code": 1,
                    "status": "failed",
                },
            }),
        ]);
        assert_updates(
            &updates,
            vec![json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "item_9",
                "kind": "execute",
                "status": "failed",
            })],
        );
    }

    #[test]
    fn an_unknown_event_type_is_not_emitted() {
        let (_, updates) = feed_all(&[
            json!({ "type": "turn.started" }),
            json!({ "type": "item.completed", "item": { "id": "r", "type": "reasoning", "text": "x" } }),
            json!({ "type": "mystery" }),
        ]);
        assert_updates(&updates, Vec::new());
    }

    #[test]
    fn an_unknown_item_type_is_a_tool_call_of_kind_other() {
        let (_, updates) = feed_all(&[
            json!({ "type": "item.started", "item": { "id": "m", "type": "mcp_tool_call", "status": "in_progress" } }),
            json!({ "type": "item.completed", "item": { "id": "m", "type": "mcp_tool_call", "status": "completed" } }),
        ]);
        assert_updates(
            &updates,
            vec![
                json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": "m",
                    "kind": "other",
                    "status": "in_progress",
                    "title": "mcp_tool_call",
                    "rawInput": {},
                }),
                json!({
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "m",
                    "kind": "other",
                    "status": "completed",
                }),
            ],
        );
    }

    #[test]
    fn an_event_without_a_type_throws() {
        let mut parser = CodexTurnParser::new(|_| {});
        let error = parser.feed(&json!({ "thread_id": "x" })).unwrap_err();
        assert_eq!(
            error,
            "codex --json emitted an event that is not an object with a type"
        );
    }
}
