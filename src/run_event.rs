use crate::events::{append_event, build_event, events_path, EventFields, SidekickEvent};
use crate::types::{TurnResult, TurnStatus, TurnWork};
use crate::util::{is_record, iso_timestamp, num};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Number, Value};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::SystemTime;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelSource {
    Explicit,
    Persisted,
    Default,
}

#[derive(Debug, Clone)]
pub struct RunRecord {
    pub lane: String,
    pub route: Option<String>,
    pub adapter: String,
    pub model: Option<String>,
    pub model_source: Option<ModelSource>,
    pub role: Option<String>,
    pub brief_sha: Option<String>,
    pub session_id: Option<String>,
    pub result: TurnResult,
    pub usage: Option<Value>,
    pub work: TurnWork,
    pub usage_limited: bool,
    pub subagents: u32,
    /// Wall clock: `latency_ms` leaves out the time the machine slept, so the start cannot be derived from it.
    pub started_at: SystemTime,
    pub latency_ms: u64,
    pub request_sum: Option<RequestSum>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RequestSum {
    pub input: f64,
    pub output: f64,
    pub requests: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TokenCounts {
    pub input_tokens: Option<Number>,
    pub output_tokens: Option<Number>,
    pub cost: Option<Number>,
}

pub type RunRecorder = Arc<dyn Fn(&RunRecord) + Send + Sync>;

fn no_tokens() -> TokenCounts {
    TokenCounts {
        input_tokens: None,
        output_tokens: None,
        cost: None,
    }
}

fn number_from_f64(number: f64) -> Option<Number> {
    if number.fract() == 0.0 {
        if number >= 0.0 && number <= u64::MAX as f64 {
            return Some(Number::from(number as u64));
        }
        if number >= i64::MIN as f64 && number <= i64::MAX as f64 {
            return Some(Number::from(number as i64));
        }
    }
    Number::from_f64(number)
}

fn canonical_number(number: &Number) -> Number {
    if number.is_f64() {
        if let Some(canonical) = number.as_f64().and_then(number_from_f64) {
            return canonical;
        }
    }
    number.clone()
}

fn number_or_null(number: Option<&Number>) -> Value {
    number
        .map(|number| Value::Number(canonical_number(number)))
        .unwrap_or(Value::Null)
}

fn nullable_string(value: Option<&str>) -> Value {
    value
        .map(|value| Value::String(value.to_string()))
        .unwrap_or(Value::Null)
}

// A per-request usage_update carries one model request's counts; the same frame
// re-emitted with a subagent_context key is a duplicate of that request.
pub fn request_token_counts(update: &Value) -> Option<(Number, Number)> {
    if !is_record(update) || update.get("sessionUpdate").and_then(Value::as_str) != Some("usage_update") {
        return None;
    }
    let meta = update.get("_meta").filter(|meta| is_record(meta))?;
    if meta.get("cognition.ai/subagent_context").is_some() {
        return None;
    }
    let input = meta.get("cognition.ai/inputTokens")?.as_number()?;
    let output = meta
        .get("cognition.ai/outputTokens")
        .map(num)
        .unwrap_or(0.0);
    Some((
        canonical_number(input),
        number_from_f64(output).unwrap_or_else(|| Number::from(0)),
    ))
}

// Devin's subagent requests send no usage_update, so a turn that starts one is summed as a lower bound.
pub fn subagent_start_id(update: &Value) -> Option<&str> {
    if !is_record(update)
        || update.get("sessionUpdate").and_then(Value::as_str) != Some("tool_call_update")
    {
        return None;
    }
    let meta = update.get("_meta").filter(|meta| is_record(meta))?;
    meta.get("cognition.ai/subagent_started")?;
    update.get("toolCallId").and_then(Value::as_str)
}

// Claude usage arrives already summed by the stream parser; ACP usage is the last
// request only — its cache terms are inside inputTokens, never added again. A
// per-request sum beats the response when the turn emitted usage_update metas.
pub fn token_counts(usage: Option<&Value>, request_sum: Option<&RequestSum>) -> TokenCounts {
    if let Some(sum) = request_sum.filter(|sum| sum.requests > 0) {
        return TokenCounts {
            input_tokens: number_from_f64(sum.input),
            output_tokens: number_from_f64(sum.output),
            cost: None,
        };
    }
    let Some(usage) = usage else {
        return no_tokens();
    };
    if !is_record(usage) {
        return no_tokens();
    }
    if let Some(input) = usage.get("inputTokens").and_then(Value::as_number) {
        let output = usage
            .get("outputTokens")
            .map(num)
            .unwrap_or(0.0);
        return TokenCounts {
            input_tokens: Some(canonical_number(input)),
            output_tokens: number_from_f64(output),
            cost: None,
        };
    }
    if let Some(input) = usage.get("input_tokens").and_then(Value::as_number) {
        let output = usage
            .get("output_tokens")
            .map(num)
            .unwrap_or(0.0);
        return TokenCounts {
            input_tokens: Some(canonical_number(input)),
            output_tokens: number_from_f64(output),
            cost: usage
                .get("total_cost_usd")
                .and_then(Value::as_number)
                .map(canonical_number),
        };
    }
    no_tokens()
}

pub fn run_event(record: &RunRecord) -> SidekickEvent {
    // A drained turn ran inside a cancel drain: its updates were dropped, so its
    // numbers are void — marked, never measured.
    let drained = record.result.drained == Some(true);
    let counts = if drained {
        no_tokens()
    } else {
        token_counts(record.usage.as_ref(), record.request_sum.as_ref())
    };
    let (basis, requests) = if drained {
        (Some("drained"), None)
    } else {
        usage_basis(record)
    };

    let input_tokens = number_or_null(counts.input_tokens.as_ref());
    let output_tokens = number_or_null(counts.output_tokens.as_ref());
    let tokens = match (&counts.input_tokens, &counts.output_tokens) {
        (Some(input), Some(output)) => number_from_f64(
            input.as_f64().unwrap_or(0.0) + output.as_f64().unwrap_or(0.0),
        )
        .map(Value::Number)
        .unwrap_or(Value::Null),
        _ => Value::Null,
    };
    let latency = (record.latency_ms as f64 / 100.0).round() / 10.0;
    let latency_s = number_from_f64(latency)
        .map(Value::Number)
        .unwrap_or(Value::Null);

    let mut detail = Map::new();
    detail.insert("lane".to_string(), Value::String(record.lane.clone()));
    detail.insert("route".to_string(), nullable_string(record.route.as_deref()));
    detail.insert(
        "started_at".to_string(),
        Value::String(iso_timestamp(record.started_at)),
    );
    detail.insert(
        "brief_sha".to_string(),
        nullable_string(record.brief_sha.as_deref()),
    );
    detail.insert(
        "session_id".to_string(),
        nullable_string(record.session_id.as_deref()),
    );
    detail.insert(
        "model_source".to_string(),
        record
            .model_source
            .map(|source| {
                Value::String(
                    match source {
                        ModelSource::Explicit => "explicit",
                        ModelSource::Persisted => "persisted",
                        ModelSource::Default => "default",
                    }
                    .to_string(),
                )
            })
            .unwrap_or(Value::Null),
    );
    detail.insert(
        "stop_reason".to_string(),
        nullable_string(record.result.stop_reason.as_deref()),
    );
    detail.insert(
        "reads".to_string(),
        Value::Number(Number::from(u64::from(record.work.reads))),
    );
    detail.insert(
        "edits".to_string(),
        Value::Number(Number::from(u64::from(record.work.edits))),
    );
    detail.insert(
        "commands".to_string(),
        Value::Number(Number::from(u64::from(record.work.commands))),
    );
    detail.insert(
        "text_chars".to_string(),
        Value::Number(Number::from(
            record
                .result
                .text
                .as_deref()
                .unwrap_or("")
                .encode_utf16()
                .count() as u64,
        )),
    );
    detail.insert(
        "usage_limited".to_string(),
        Value::Bool(record.usage_limited),
    );
    detail.insert("drained".to_string(), Value::Bool(drained));
    detail.insert(
        "subagents".to_string(),
        Value::Number(Number::from(u64::from(record.subagents))),
    );
    detail.insert(
        "tokens_complete".to_string(),
        Value::Bool(!drained && record.subagents == 0),
    );
    detail.insert("input_tokens".to_string(), input_tokens);
    detail.insert("output_tokens".to_string(), output_tokens);
    detail.insert(
        "usage_basis".to_string(),
        basis
            .map(|basis| Value::String(basis.to_string()))
            .unwrap_or(Value::Null),
    );
    detail.insert(
        "requests".to_string(),
        requests
            .map(|requests| Value::Number(Number::from(u64::from(requests))))
            .unwrap_or(Value::Null),
    );
    detail.insert(
        "limit_used_percent".to_string(),
        budget_field(record.usage.as_ref(), "limit_used_percent"),
    );
    detail.insert(
        "limit_resets_at".to_string(),
        budget_field(record.usage.as_ref(), "limit_resets_at"),
    );
    if record.result.status == TurnStatus::Error {
        let error = record.result.error.as_deref().unwrap_or("");
        let mut collapsed = String::new();
        let mut in_whitespace = false;
        for character in error.chars() {
            if matches!(
                character,
                ' ' | '\t'
                    | '\n'
                    | '\u{b}'
                    | '\u{c}'
                    | '\r'
                    | '\u{a0}'
                    | '\u{1680}'
                    | '\u{2000}'..='\u{200a}'
                    | '\u{2028}'
                    | '\u{2029}'
                    | '\u{202f}'
                    | '\u{2050}'
                    | '\u{3000}'
                    | '\u{feff}'
            ) {
                if !in_whitespace {
                    collapsed.push(' ');
                    in_whitespace = true;
                }
            } else {
                collapsed.push(character);
                in_whitespace = false;
            }
        }
        let mut units = 0;
        let mut end = 0;
        for (index, character) in collapsed.char_indices() {
            let width = character.len_utf16();
            if units + width > 300 {
                break;
            }
            units += width;
            end = index + character.len_utf8();
        }
        collapsed.truncate(end);
        detail.insert("error".to_string(), Value::String(collapsed));
    }

    let outcome = match record.result.status {
        TurnStatus::Done => "done",
        TurnStatus::Running => "running",
        TurnStatus::Error => "error",
    };
    let mut fields = EventFields::new();
    fields.insert("role".to_string(), nullable_string(record.role.as_deref()));
    fields.insert(
        "adapter".to_string(),
        Value::String(record.adapter.clone()),
    );
    fields.insert(
        "model".to_string(),
        nullable_string(record.model.as_deref()),
    );
    fields.insert(
        "outcome".to_string(),
        Value::String(outcome.to_string()),
    );
    fields.insert("tokens".to_string(), tokens);
    fields.insert("cost".to_string(), number_or_null(counts.cost.as_ref()));
    fields.insert("latency_s".to_string(), latency_s);
    fields.insert("detail".to_string(), Value::Object(detail));
    build_event("agent_run", &fields).expect("agent_run event fields are valid")
}

// Where the token numbers came from: the turn's summed per-request updates, the
// prompt response's last request, or the stream parser's whole-turn total.
fn usage_basis(record: &RunRecord) -> (Option<&'static str>, Option<u32>) {
    if let Some(sum) = record.request_sum.filter(|sum| sum.requests > 0) {
        return (Some("per_request_sum"), Some(sum.requests));
    }
    if let Some(usage) = record.usage.as_ref().filter(|usage| is_record(usage)) {
        if usage.get("inputTokens").and_then(Value::as_number).is_some() {
            return (Some("last_request"), None);
        }
        if usage.get("input_tokens").and_then(Value::as_number).is_some() {
            return (Some("turn_total"), None);
        }
    }
    (None, None)
}

pub type RecordedCallback = Box<dyn Fn(&SidekickEvent) + Send + Sync>;

pub fn create_run_recorder(
    path: Option<PathBuf>,
    on_recorded: Option<RecordedCallback>,
) -> RunRecorder {
    Arc::new(move |record: &RunRecord| {
        let event = run_event(record);
        let target = match path.as_ref() {
            Some(path) => path.clone(),
            None => PathBuf::from(events_path()),
        };
        if let Err(error) = append_event(&event, &target) {
            eprintln!("agent-sidekick: could not append an agent_run event: {error}");
            return;
        }
        if let Some(callback) = on_recorded.as_ref() {
            callback(&event);
        }
    })
}

fn budget_field(usage: Option<&Value>, key: &str) -> Value {
    let Some(usage) = usage else {
        return Value::Null;
    };
    if !is_record(usage) {
        return Value::Null;
    }
    usage
        .get(key)
        .and_then(Value::as_number)
        .map(|number| Value::Number(canonical_number(number)))
        .unwrap_or(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::{
        create_run_recorder, request_token_counts, run_event, subagent_start_id, token_counts,
        ModelSource, RunRecord,
    };
    use crate::events::SidekickEvent;
    use crate::types::{TurnResult, TurnStatus, TurnWork};
    use serde_json::{json, Value};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, UNIX_EPOCH};

    fn turn_result() -> TurnResult {
        TurnResult {
            model: None,
            status: TurnStatus::Done,
            stop_reason: Some("end_turn".to_string()),
            summary: None,
            report: None,
            text: Some("chunk onechunk two".to_string()),
            context_lost: None,
            usage_limited: None,
            error: None,
            updates_tail: None,
            blocked: None,
            health: None,
            warning: None,
            drained: None,
        }
    }

    fn record() -> RunRecord {
        RunRecord {
            lane: "work".to_string(),
            route: None,
            adapter: "claude".to_string(),
            model: Some("haiku".to_string()),
            model_source: None,
            role: Some("executor".to_string()),
            brief_sha: None,
            session_id: Some("sess-1".to_string()),
            result: turn_result(),
            usage: Some(json!({
                "input_tokens": 240,
                "output_tokens": 5,
                "total_cost_usd": 0.0123,
            })),
            work: TurnWork {
                reads: 1,
                edits: 2,
                commands: 3,
            },
            usage_limited: false,
            subagents: 0,
            started_at: UNIX_EPOCH + Duration::from_secs(1_767_258_000),
            latency_ms: 1234,
            request_sum: None,
        }
    }

    fn usage_update(meta: Option<Value>) -> Value {
        let mut update = json!({
            "sessionUpdate": "usage_update",
            "used": 20567,
            "size": 262000,
        });
        if let Some(meta) = meta {
            update
                .as_object_mut()
                .unwrap()
                .insert("_meta".to_string(), meta);
        }
        update
    }

    fn started() -> Value {
        json!({ "cognition.ai/subagent_started": { "agentId": "sub" } })
    }

    #[test]
    fn claude_usage_maps_to_input_output_and_cost() {
        let counts = token_counts(
            Some(&json!({
                "input_tokens": 240,
                "output_tokens": 5,
                "total_cost_usd": 0.0123,
            })),
            None,
        );
        assert_eq!(
            counts.input_tokens.as_ref().and_then(|number| number.as_u64()),
            Some(240)
        );
        assert_eq!(
            counts.output_tokens.as_ref().and_then(|number| number.as_u64()),
            Some(5)
        );
        assert_eq!(
            counts.cost.as_ref().and_then(|number| number.as_f64()),
            Some(0.0123)
        );
    }

    #[test]
    fn acp_usage_maps_input_tokens_and_output_tokens_with_no_cost() {
        let counts = token_counts(
            Some(&json!({
                "totalTokens": 10,
                "inputTokens": 8,
                "outputTokens": 2,
            })),
            None,
        );
        assert_eq!(
            counts.input_tokens.as_ref().and_then(|number| number.as_u64()),
            Some(8)
        );
        assert_eq!(
            counts.output_tokens.as_ref().and_then(|number| number.as_u64()),
            Some(2)
        );
        assert!(counts.cost.is_none());
    }

    #[test]
    fn acp_cache_tokens_are_inside_input_tokens_and_are_not_added_again() {
        let mut run = record();
        run.adapter = "devin".to_string();
        run.result.text = None;
        run.usage = Some(json!({
            "totalTokens": 20772,
            "inputTokens": 20758,
            "outputTokens": 14,
            "cachedReadTokens": 20128,
        }));
        let event = run_event(&run);
        assert_eq!(event.get("tokens").and_then(Value::as_u64), Some(20772));
        assert!(event.get("cost").unwrap().is_null());
        let detail = event.get("detail").and_then(Value::as_object).unwrap();
        assert_eq!(
            detail.get("input_tokens").and_then(Value::as_u64),
            Some(20758)
        );
        assert_eq!(
            detail.get("output_tokens").and_then(Value::as_u64),
            Some(14)
        );
        assert_eq!(
            detail.get("usage_basis").and_then(Value::as_str),
            Some("last_request")
        );
        assert!(detail.get("requests").unwrap().is_null());
    }

    #[test]
    fn no_usage_leaves_every_count_null() {
        let missing = token_counts(None, None);
        assert!(missing.input_tokens.is_none());
        assert!(missing.output_tokens.is_none());
        assert!(missing.cost.is_none());
        let unrelated = json!({ "used": 1, "size": 2 });
        let counts = token_counts(Some(&unrelated), None);
        assert!(counts.input_tokens.is_none());
        assert!(counts.output_tokens.is_none());
        assert!(counts.cost.is_none());
    }

    #[test]
    fn error_rows_record_a_short_single_line_message_only() {
        let mut run = record();
        run.result.status = TurnStatus::Error;
        run.result.error = Some(format!("first\nsecond{}", "x".repeat(400)));
        let event = run_event(&run);
        let detail = event.get("detail").and_then(Value::as_object).unwrap();
        let expected: String = format!("first second{}", "x".repeat(400))
            .chars()
            .take(300)
            .collect();
        assert_eq!(detail.get("error").and_then(Value::as_str), Some(expected.as_str()));
        assert!(!run_event(&record())
            .get("detail")
            .and_then(Value::as_object)
            .unwrap()
            .contains_key("error"));
    }

    #[test]
    fn writes_the_agent_run_shape() {
        let event = run_event(&record());
        assert_eq!(event.get("kind").and_then(Value::as_str), Some("agent_run"));
        assert!(event.get("site").unwrap().is_null());
        assert_eq!(event.get("role").and_then(Value::as_str), Some("executor"));
        assert_eq!(event.get("adapter").and_then(Value::as_str), Some("claude"));
        assert_eq!(event.get("model").and_then(Value::as_str), Some("haiku"));
        assert_eq!(event.get("outcome").and_then(Value::as_str), Some("done"));
        assert_eq!(event.get("tokens").and_then(Value::as_u64), Some(245));
        assert_eq!(event.get("cost").and_then(Value::as_f64), Some(0.0123));
        assert_eq!(event.get("latency_s").and_then(Value::as_f64), Some(1.2));
        assert!(event.get("ref").unwrap().is_null());
        let detail = event.get("detail").and_then(Value::as_object).unwrap();
        assert_eq!(
            Value::Object(detail.clone()),
            json!({
                "lane": "work",
                "route": null,
                "started_at": "2026-01-01T09:00:00.000Z",
                "brief_sha": null,
                "session_id": "sess-1",
                "model_source": null,
                "stop_reason": "end_turn",
                "reads": 1,
                "edits": 2,
                "commands": 3,
                "text_chars": 18,
                "usage_limited": false,
                "drained": false,
                "subagents": 0,
                "tokens_complete": true,
                "input_tokens": 240,
                "output_tokens": 5,
                "usage_basis": "turn_total",
                "requests": null,
                "limit_used_percent": null,
                "limit_resets_at": null,
            })
        );
    }

    #[test]
    fn a_run_records_model_source_lands_in_the_event_detail() {
        let mut run = record();
        run.model_source = Some(ModelSource::Explicit);
        let event = run_event(&run);
        let detail = event.get("detail").and_then(Value::as_object).unwrap();
        assert_eq!(
            detail.get("model_source").and_then(Value::as_str),
            Some("explicit")
        );
    }

    #[test]
    fn a_turn_that_started_subagents_keeps_its_root_tokens_and_is_marked_incomplete() {
        let mut run = record();
        run.adapter = "devin".to_string();
        run.subagents = 2;
        run.usage = Some(json!({ "inputTokens": 8, "outputTokens": 2 }));
        let event = run_event(&run);
        assert_eq!(event.get("tokens").and_then(Value::as_u64), Some(10));
        let detail = event.get("detail").and_then(Value::as_object).unwrap();
        assert_eq!(detail.get("subagents").and_then(Value::as_u64), Some(2));
        assert_eq!(detail.get("tokens_complete"), Some(&Value::Bool(false)));
    }

    #[test]
    fn a_drained_turn_is_incomplete_even_with_no_subagents() {
        let mut run = record();
        run.result.drained = Some(true);
        let event = run_event(&run);
        let detail = event.get("detail").and_then(Value::as_object).unwrap();
        assert_eq!(detail.get("subagents").and_then(Value::as_u64), Some(0));
        assert_eq!(detail.get("tokens_complete"), Some(&Value::Bool(false)));
    }

    #[test]
    fn a_run_logs_its_wall_clock_start_even_when_the_machine_slept_or_the_turn_drained() {
        for drained in [None, Some(true)] {
            let mut run = record();
            // Hours before the event is logged, far more than its latency.
            run.started_at = UNIX_EPOCH + Duration::from_secs(1_767_258_000);
            run.latency_ms = 1200;
            run.result.drained = drained;
            let event = run_event(&run);
            assert_eq!(
                event["detail"]["started_at"],
                json!("2026-01-01T09:00:00.000Z"),
                "drained: {drained:?}"
            );
            assert_eq!(event["latency_s"], json!(1.2));
        }
    }

    #[test]
    fn reads_one_requests_input_and_output_counts() {
        let update = usage_update(Some(json!({
            "cognition.ai/inputTokens": 20129,
            "cognition.ai/outputTokens": 438,
        })));
        let (input, output) = request_token_counts(&update).unwrap();
        assert_eq!(input.as_u64(), Some(20129));
        assert_eq!(output.as_u64(), Some(438));
    }

    #[test]
    fn skips_subagent_duplicates_metaless_updates_and_non_usage_updates() {
        let duplicate = usage_update(Some(json!({
            "cognition.ai/inputTokens": 20129,
            "cognition.ai/outputTokens": 438,
            "cognition.ai/subagent_context": { "parentAgentId": "root" },
        })));
        assert!(request_token_counts(&duplicate).is_none());
        assert!(request_token_counts(&usage_update(None)).is_none());
        assert!(request_token_counts(&json!({ "sessionUpdate": "agent_message_chunk" })).is_none());
        assert!(request_token_counts(&usage_update(Some(json!({
            "cognition.ai/outputTokens": 438,
        }))))
        .is_none());
    }

    #[test]
    fn names_the_tool_call_of_a_subagent_start() {
        let update = json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "sub-1",
            "_meta": started(),
        });
        assert_eq!(subagent_start_id(&update), Some("sub-1"));
    }

    #[test]
    fn ignores_other_updates_metaless_calls_and_a_start_with_no_id() {
        assert!(subagent_start_id(&json!({
            "sessionUpdate": "usage_update",
            "toolCallId": "u",
            "_meta": started(),
        }))
        .is_none());
        assert!(subagent_start_id(&json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "t",
        }))
        .is_none());
        assert!(subagent_start_id(&json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "t",
            "_meta": { "cognition.ai/subagent_context": {} },
        }))
        .is_none());
        assert!(subagent_start_id(&json!({
            "sessionUpdate": "tool_call_update",
            "_meta": started(),
        }))
        .is_none());
    }

    #[test]
    fn appends_one_line_to_the_given_path() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("events.jsonl");
        let recorder = create_run_recorder(Some(file.clone()), None);
        recorder(&record());
        let mut failed = record();
        failed.adapter = "devin".to_string();
        failed.result.status = TurnStatus::Error;
        failed.result.error = Some("boom".to_string());
        failed.usage = None;
        recorder(&failed);
        let contents = std::fs::read_to_string(&file).unwrap();
        let lines: Vec<Value> = contents
            .trim()
            .split('\n')
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].get("adapter").and_then(Value::as_str), Some("claude"));
        assert_eq!(lines[0].get("outcome").and_then(Value::as_str), Some("done"));
        assert_eq!(lines[0].get("tokens").and_then(Value::as_u64), Some(245));
        assert_eq!(lines[1].get("adapter").and_then(Value::as_str), Some("devin"));
        assert_eq!(lines[1].get("outcome").and_then(Value::as_str), Some("error"));
        assert!(lines[1].get("tokens").unwrap().is_null());
    }

    #[test]
    fn on_recorded_gets_the_appended_event_and_nothing_when_the_append_fails() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("events.jsonl");
        let seen = Arc::new(Mutex::new(Vec::<SidekickEvent>::new()));
        let seen_callback = Arc::clone(&seen);
        create_run_recorder(
            Some(file.clone()),
            Some(Box::new(move |event: &SidekickEvent| {
                seen_callback.lock().unwrap().push(event.clone());
            })),
        )(&record());
        let contents = std::fs::read_to_string(&file).unwrap();
        let written: Vec<String> = contents
            .trim()
            .split('\n')
            .map(|line| {
                let event: Value = serde_json::from_str(line).unwrap();
                event
                    .get("row_key")
                    .and_then(Value::as_str)
                    .unwrap()
                    .to_string()
            })
            .collect();
        let seen_keys: Vec<String> = seen
            .lock()
            .unwrap()
            .iter()
            .map(|event| {
                event
                    .get("row_key")
                    .and_then(Value::as_str)
                    .unwrap()
                    .to_string()
            })
            .collect();
        assert_eq!(seen_keys, written);

        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, "x").unwrap();
        let seen_blocked = Arc::new(Mutex::new(Vec::<SidekickEvent>::new()));
        let seen_blocked_callback = Arc::clone(&seen_blocked);
        create_run_recorder(
            Some(blocker.join("events.jsonl")),
            Some(Box::new(move |event: &SidekickEvent| {
                seen_blocked_callback.lock().unwrap().push(event.clone());
            })),
        )(&record());
        assert!(seen_blocked.lock().unwrap().is_empty());
    }

    #[test]
    fn a_recorder_that_cannot_write_does_not_throw() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, "x").unwrap();
        create_run_recorder(Some(blocker.join("events.jsonl")), None)(&record());
    }
}
