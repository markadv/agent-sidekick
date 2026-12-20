use crate::cli::claude_tools::claude_update_kind;
use crate::cli::TokenUsage;
use crate::util::{is_record, num};
use fancy_regex::Regex;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use indexmap::IndexMap;
use std::sync::LazyLock;

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeDenial {
    pub tool_name: String,
    pub tool_use_id: String,
    pub tool_input: Value,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ClaudeToolCall {
    pub name: String,
    pub input: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeTurnEnd {
    pub stop_reason: String,
    pub is_error: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<TokenUsage>,
    pub denials: Vec<ClaudeDenial>,
}

pub struct ClaudeTurnParser {
    emit: Box<dyn FnMut(Value) + Send>,
    // Insertion order: claude-dialect reports blocked calls in the order the hook denied them.
    hook_errors: IndexMap<String, String>,
    tool_calls: HashMap<String, ClaudeToolCall>,
    init_session_id: Option<String>,
    mcp_violation: Option<String>,
    rate_limited: bool,
    end: Option<ClaudeTurnEnd>,
    saw_text: bool,
}

impl ClaudeTurnParser {
    pub fn new(emit: impl FnMut(Value) + Send + 'static) -> Self {
        Self {
            emit: Box::new(emit),
            hook_errors: IndexMap::new(),
            tool_calls: HashMap::new(),
            init_session_id: None,
            mcp_violation: None,
            rate_limited: false,
            end: None,
            saw_text: false,
        }
    }

    pub fn hook_errors(&self) -> &IndexMap<String, String> {
        &self.hook_errors
    }

    pub fn tool_calls(&self) -> &HashMap<String, ClaudeToolCall> {
        &self.tool_calls
    }

    pub fn init_session_id(&self) -> Option<&str> {
        self.init_session_id.as_deref()
    }

    pub fn mcp_violation(&self) -> Option<&str> {
        self.mcp_violation.as_deref()
    }

    pub fn rate_limited(&self) -> bool {
        self.rate_limited
    }

    pub fn result(&self) -> Option<&ClaudeTurnEnd> {
        self.end.as_ref()
    }

    pub fn feed(&mut self, event: &Value) -> Result<(), String> {
        if !is_record(event) || event.get("type").and_then(Value::as_str).is_none() {
            return Err("claude stream-json emitted an event that is not an object with a type".to_owned());
        }
        let event_type = event.get("type").and_then(Value::as_str).unwrap_or("").to_owned();
        match event_type.as_str() {
            "system" => {
                if event.get("subtype").and_then(Value::as_str) != Some("init") {
                    return Ok(());
                }
                self.assert_no_mcp(event)?;
                if let Some(session_id) = event.get("session_id").and_then(Value::as_str) {
                    self.init_session_id = Some(session_id.to_owned());
                    (self.emit.as_mut())(json!({
                        "sessionUpdate": "session_init",
                        "sessionId": session_id,
                    }));
                }
                Ok(())
            }
            "assistant" => {
                self.feed_assistant(event);
                Ok(())
            }
            "user" => {
                self.feed_user(event);
                Ok(())
            }
            "result" => {
                if !self.saw_text {
                    if let Some(text) = event.get("result").and_then(Value::as_str) {
                        if !text.is_empty() {
                            self.saw_text = true;
                            (self.emit.as_mut())(json!({
                                "sessionUpdate": "agent_message_chunk",
                                "content": { "type": "text", "text": text },
                            }));
                        }
                    }
                }
                self.end = Some(parse_result(event)?);
                Ok(())
            }
            "rate_limit_event" => {
                if event
                    .get("rate_limit_info")
                    .is_some_and(|info| is_record(info) && info.get("status").and_then(Value::as_str) == Some("rejected"))
                {
                    self.rate_limited = true;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn feed_assistant(&mut self, event: &Value) {
        for block in content_blocks(event) {
            if block.get("type").and_then(Value::as_str) == Some("text") {
                if let Some(text) = block.get("text").and_then(Value::as_str) {
                    self.saw_text = true;
                    (self.emit.as_mut())(json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": text },
                    }));
                }
            }
            if block.get("type").and_then(Value::as_str) == Some("tool_use") {
                let Some(id) = block.get("id").and_then(Value::as_str) else {
                    continue;
                };
                let Some(name) = block.get("name").and_then(Value::as_str) else {
                    continue;
                };
                let input = block.get("input").cloned().unwrap_or(Value::Null);
                self.tool_calls.insert(
                    id.to_owned(),
                    ClaudeToolCall {
                        name: name.to_owned(),
                        input: input.clone(),
                    },
                );
                (self.emit.as_mut())(json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": id,
                    "kind": claude_update_kind(name),
                    "status": "in_progress",
                    "title": name,
                    "rawInput": input,
                }));
            }
        }
    }

    fn feed_user(&mut self, event: &Value) {
        for block in content_blocks(event) {
            if block.get("type").and_then(Value::as_str) != Some("tool_result") {
                continue;
            }
            let id = block.get("tool_use_id").and_then(Value::as_str);
            let failed = block.get("is_error") == Some(&Value::Bool(true));
            let status = if failed { "failed" } else { "completed" };
            let update = if let Some(id) = id {
                json!({
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": id,
                    "status": status,
                })
            } else {
                json!({
                    "sessionUpdate": "tool_call_update",
                    "status": status,
                })
            };
            (self.emit.as_mut())(update);
            if !failed {
                continue;
            }
            let Some(id) = id else {
                continue;
            };
            if let Some(reason) = hook_error_reason(block.get("content").unwrap_or(&Value::Null)) {
                self.hook_errors.insert(id.to_owned(), reason);
            }
        }
    }

    fn assert_no_mcp(&mut self, event: &Value) -> Result<(), String> {
        let servers: Vec<String> = event
            .get("mcp_servers")
            .and_then(Value::as_array)
            .map(|servers| {
                servers
                    .iter()
                    .map(|server| {
                        server
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("unnamed")
                            .to_owned()
                    })
                    .collect()
            })
            .unwrap_or_default();
        let tools: Vec<String> = event
            .get("tools")
            .and_then(Value::as_array)
            .map(|tools| {
                tools
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|tool| tool.starts_with("mcp__"))
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let loaded: Vec<String> = servers.into_iter().chain(tools).collect();
        if loaded.is_empty() {
            return Ok(());
        }
        let violation = loaded.join(", ");
        self.mcp_violation = Some(violation.clone());
        Err(format!("claude loaded MCP servers despite --strict-mcp-config: {violation}"))
    }
}

fn parse_result(event: &Value) -> Result<ClaudeTurnEnd, String> {
    let is_error = event.get("is_error") == Some(&Value::Bool(true));
    let stop_reason = event
        .get("stop_reason")
        .and_then(Value::as_str)
        .filter(|reason| !reason.is_empty());
    if stop_reason.is_none() && !is_error {
        return Err("claude result event carried no stop_reason".to_owned());
    }
    let mut end = ClaudeTurnEnd {
        stop_reason: stop_reason.unwrap_or("error").to_owned(),
        is_error,
        error_text: None,
        session_id: None,
        usage: None,
        denials: read_denials(event),
    };
    if is_error {
        if let Some(text) = event.get("result").and_then(Value::as_str) {
            if !text.is_empty() {
                end.error_text = Some(text.to_owned());
            }
        }
    }
    if let Some(session_id) = event.get("session_id").and_then(Value::as_str) {
        end.session_id = Some(session_id.to_owned());
    }
    end.usage = read_usage(event);
    Ok(end)
}

fn read_usage(event: &Value) -> Option<TokenUsage> {
    let usage_value = event.get("usage").filter(|usage| is_record(usage))?;
    let total_cost_usd = event
        .get("total_cost_usd")
        .and_then(Value::as_f64)
        .filter(|cost| cost.is_finite());
    Some(TokenUsage {
        input_tokens: (num(usage_value.get("input_tokens").unwrap_or(&Value::Null))
            + num(usage_value.get("cache_read_input_tokens").unwrap_or(&Value::Null))
            + num(usage_value.get("cache_creation_input_tokens").unwrap_or(&Value::Null)))
            as u64,
        output_tokens: num(usage_value.get("output_tokens").unwrap_or(&Value::Null)) as u64,
        total_cost_usd,
    })
}

fn read_denials(event: &Value) -> Vec<ClaudeDenial> {
    let Some(entries) = event.get("permission_denials").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut denials = Vec::new();
    for entry in entries {
        let Some(tool_use_id) = entry.get("tool_use_id").and_then(Value::as_str) else {
            continue;
        };
        denials.push(ClaudeDenial {
            tool_name: entry
                .get("tool_name")
                .and_then(Value::as_str)
                .unwrap_or("tool")
                .to_owned(),
            tool_use_id: tool_use_id.to_owned(),
            tool_input: entry.get("tool_input").cloned().unwrap_or(Value::Null),
        });
    }
    denials
}

static HOOK_ERROR_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)hook error:\s*([^\n]+)").expect("hook error regex must compile")
});

fn hook_error_reason(content: &Value) -> Option<String> {
    let text = result_text(content);
    HOOK_ERROR_PATTERN
        .captures(&text)
        .ok()?
        .and_then(|captures| captures.get(1).map(|capture| capture.as_str().to_owned()))
}

fn result_text(content: &Value) -> String {
    if let Some(text) = content.as_str() {
        return text.to_owned();
    }
    let Some(blocks) = content.as_array() else {
        return String::new();
    };
    blocks
        .iter()
        .filter(|block| {
            is_record(block)
                && block.get("type").and_then(Value::as_str) == Some("text")
                && block.get("text").and_then(Value::as_str).is_some()
        })
        .filter_map(|block| block.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n")
}

fn content_blocks(event: &Value) -> Vec<&Value> {
    event
        .get("message")
        .filter(|message| is_record(message))
        .and_then(|message| message.get("content"))
        .and_then(Value::as_array)
        .map(|content| content.iter().filter(|block| is_record(block)).collect())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::{ClaudeDenial, ClaudeTurnParser};
    use serde_json::{json, Value};
    use std::sync::{Arc, Mutex};

    fn feed(events: &[Value]) -> (ClaudeTurnParser, Arc<Mutex<Vec<Value>>>) {
        let updates = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&updates);
        let mut parser = ClaudeTurnParser::new(move |update| captured.lock().unwrap().push(update));
        for event in events {
            parser.feed(event).unwrap();
        }
        (parser, updates)
    }

    fn result_event(extra: &[(&str, Value)]) -> Value {
        let mut event = json!({
            "type": "result",
            "subtype": "success",
            "is_error": false,
            "session_id": "sess-1",
            "stop_reason": "end_turn",
        });
        let object = event.as_object_mut().unwrap();
        for (key, value) in extra {
            object.insert((*key).to_owned(), value.clone());
        }
        event
    }

    #[test]
    fn maps_the_recorded_usage_fixture_stream_to_the_turn_record() {
        let updates = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&updates);
        let mut parser = ClaudeTurnParser::new(move |update| captured.lock().unwrap().push(update));
        let fixture = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/claude-usage.ndjson"
        ))
        .unwrap();
        for line in fixture.trim().split('\n') {
            let event: Value = serde_json::from_str(line).unwrap();
            parser.feed(&event).unwrap();
        }

        let updates = updates.lock().unwrap();
        let session_updates: Vec<&str> = updates
            .iter()
            .map(|update| update.get("sessionUpdate").and_then(Value::as_str).unwrap())
            .collect();
        assert_eq!(
            session_updates,
            vec![
                "session_init",
                "agent_message_chunk",
                "tool_call",
                "tool_call_update",
                "agent_message_chunk",
            ]
        );
        assert_eq!(updates[2].get("toolCallId"), Some(&json!("toolu_01Read")));
        assert_eq!(updates[2].get("kind"), Some(&json!("read")));
        assert_eq!(updates[2].get("status"), Some(&json!("in_progress")));
        assert_eq!(updates[3].get("toolCallId"), Some(&json!("toolu_01Read")));
        assert_eq!(updates[3].get("status"), Some(&json!("completed")));
        let result = parser.result().unwrap();
        assert_eq!(result.stop_reason, "end_turn");
        assert_eq!(result.session_id.as_deref(), Some("9f1c2a00-1111-4222-8333-444455556666"));
        let usage = result.usage.as_ref().unwrap();
        assert_eq!(usage.input_tokens, 12_423);
        assert_eq!(usage.output_tokens, 17);
        assert_eq!(usage.total_cost_usd, Some(0.00421));
        assert!(result.denials.is_empty());
    }

    #[test]
    fn tool_use_maps_claude_tool_names_to_update_kinds() {
        let (_parser, updates) = feed(&[json!({
            "type": "assistant",
            "message": {
                "role": "assistant",
                "content": [
                    { "type": "tool_use", "id": "t1", "name": "Bash", "input": { "command": "ls" } },
                    { "type": "tool_use", "id": "t2", "name": "Edit", "input": { "file_path": "/a" } },
                    { "type": "tool_use", "id": "t3", "name": "Grep", "input": { "pattern": "x" } },
                    { "type": "tool_use", "id": "t4", "name": "mcp__srv__tool", "input": {} },
                ],
            },
        })]);

        let updates = updates.lock().unwrap();
        let kinds: Vec<&str> = updates
            .iter()
            .map(|update| update.get("kind").and_then(Value::as_str).unwrap())
            .collect();
        assert_eq!(kinds, vec!["execute", "edit", "search", "mcp__srv__tool"]);
    }

    #[test]
    fn a_denied_tool_call_records_the_hook_reason_by_tool_use_id() {
        let (parser, updates) = feed(&[
            json!({
                "type": "assistant",
                "message": {
                    "role": "assistant",
                    "content": [
                        { "type": "tool_use", "id": "tc1", "name": "Bash", "input": { "command": "git push" } },
                    ],
                },
            }),
            json!({
                "type": "user",
                "message": {
                    "role": "user",
                    "content": [
                        {
                            "type": "tool_result",
                            "tool_use_id": "tc1",
                            "is_error": true,
                            "content": "PreToolUse:Bash hook error: command matched deny pattern",
                        },
                    ],
                },
            }),
            result_event(&[(
                "permission_denials",
                json!([{ "tool_name": "Bash", "tool_use_id": "tc1", "tool_input": { "command": "git push" } }]),
            )]),
        ]);

        assert_eq!(updates.lock().unwrap()[1].get("toolCallId"), Some(&json!("tc1")));
        assert_eq!(updates.lock().unwrap()[1].get("status"), Some(&json!("failed")));
        assert_eq!(
            parser.hook_errors().get("tc1").map(String::as_str),
            Some("command matched deny pattern")
        );
        assert_eq!(
            parser.result().unwrap().denials,
            vec![ClaudeDenial {
                tool_name: "Bash".to_owned(),
                tool_use_id: "tc1".to_owned(),
                tool_input: json!({ "command": "git push" }),
            }]
        );
    }

    #[test]
    fn a_result_event_without_a_stop_reason_is_a_protocol_failure() {
        let mut parser = ClaudeTurnParser::new(|_| {});
        let error = parser
            .feed(&json!({ "type": "result", "subtype": "success", "session_id": "x" }))
            .unwrap_err();
        assert_eq!(error, "claude result event carried no stop_reason");
    }

    #[test]
    fn unknown_and_non_claude_event_types_are_ignored() {
        let (_parser, updates) = feed(&[
            json!({ "type": "rate_limit_event" }),
            json!({ "type": "system", "subtype": "hook_started" }),
            json!({ "type": "user", "message": { "content": [{ "type": "text", "text": "echoed prompt" }] } }),
        ]);
        assert!(updates.lock().unwrap().is_empty());
    }

    #[test]
    fn a_non_object_event_is_a_protocol_failure() {
        let mut parser = ClaudeTurnParser::new(|_| {});
        assert_eq!(
            parser.feed(&json!(42)).unwrap_err(),
            "claude stream-json emitted an event that is not an object with a type"
        );
    }

    #[test]
    fn a_rejected_rate_limit_event_marks_the_turn_rate_limited() {
        let (parser, _updates) = feed(&[json!({
            "type": "rate_limit_event",
            "rate_limit_info": { "status": "rejected" },
        })]);
        assert!(parser.rate_limited());
    }

    #[test]
    fn an_allowed_rate_limit_event_seen_on_ordinary_turns_does_not() {
        let (parser, _updates) = feed(&[
            json!({ "type": "rate_limit_event", "rate_limit_info": { "status": "allowed" } }),
            json!({ "type": "rate_limit_event" }),
        ]);
        assert!(!parser.rate_limited());
    }

    #[test]
    fn an_error_result_without_a_stop_reason_ends_the_turn_with_its_text() {
        let (parser, _updates) = feed(&[json!({
            "type": "result",
            "subtype": "error_during_execution",
            "is_error": true,
            "result": "usage limit reached",
            "session_id": "s",
        })]);
        let result = parser.result().unwrap();
        assert_eq!(result.stop_reason, "error");
        assert!(result.is_error);
        assert_eq!(result.error_text.as_deref(), Some("usage limit reached"));
    }

    #[test]
    fn an_init_event_that_loaded_an_mcp_server_is_refused() {
        let mut parser = ClaudeTurnParser::new(|_| {});
        let error = parser
            .feed(&json!({
                "type": "system",
                "subtype": "init",
                "session_id": "s",
                "mcp_servers": [{ "name": "fixture-server", "status": "connected" }],
                "tools": ["Bash"],
            }))
            .unwrap_err();
        assert_eq!(
            error,
            "claude loaded MCP servers despite --strict-mcp-config: fixture-server"
        );
    }

    #[test]
    fn an_init_event_offering_an_mcp_tool_is_refused() {
        let mut parser = ClaudeTurnParser::new(|_| {});
        let error = parser
            .feed(&json!({
                "type": "system",
                "subtype": "init",
                "session_id": "s",
                "mcp_servers": [],
                "tools": ["Bash", "mcp__fixture__read"],
            }))
            .unwrap_err();
        assert_eq!(
            error,
            "claude loaded MCP servers despite --strict-mcp-config: mcp__fixture__read"
        );
    }

    #[test]
    fn an_init_event_with_no_mcp_servers_and_no_mcp_tools_passes() {
        let mut parser = ClaudeTurnParser::new(|_| {});
        parser
            .feed(&json!({
                "type": "system",
                "subtype": "init",
                "session_id": "s",
                "mcp_servers": [],
                "tools": ["Bash", "Read"],
            }))
            .unwrap();
        assert_eq!(parser.init_session_id(), Some("s"));
    }
}
