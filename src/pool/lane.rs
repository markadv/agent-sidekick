//! Per-lane bookkeeping run with the lane locked: updates, health, status. Port of ts/src/sidekick.ts
//! 779-935 and 1091-1147.

use serde_json::{json, Value};

use super::{
    lock, Lane, LaneStatus, LaneUsage, BUILD_READS_WARN, CONFIG_UPDATES, TAIL_BUDGET_CHARS,
    UPDATES_TAIL,
};
use crate::run_event::{request_token_counts, subagent_start_id};
use crate::types::{LaneHealth, LaneHealthAdvise, ToolCallRecord, TurnResult, TurnStatus, TurnWork};
use crate::util::is_record;
use crate::watch::WatchState;

impl Lane {
    /// sidekick.ts handleUpdate 810-831 (with recordToolCall 834-845).
    pub(crate) fn handle_update(&mut self, generation: u64, update: Value, buffer_size: usize) {
        if self.generation != generation
            || self.draining_turn.is_some()
            || is_config_update(&update)
        {
            return;
        }
        self.record_tool_call(&update);
        self.feed_watcher(&update);
        let usage = usage_update(&update);
        let text = chunk_text(&update).map(str::to_owned);
        let per_request = request_token_counts(&update);
        let subagent = subagent_start_id(&update).map(str::to_owned);

        self.updates.push_back(update);
        if self.updates.len() > buffer_size {
            self.updates.pop_front();
        }
        if let Some(usage) = usage {
            self.usage = Some(usage);
        }

        if text.is_none() && per_request.is_none() && subagent.is_none() {
            return;
        }
        let Some(turn) = &self.pending_turn else {
            return;
        };
        let mut state = lock(&turn.state);
        if let Some(text) = text {
            state.text.push_str(&text);
        }
        if let Some((input, output)) = per_request {
            state.request_sum.input += input.as_f64().unwrap_or(0.0);
            state.request_sum.output += output.as_f64().unwrap_or(0.0);
            state.request_sum.requests += 1;
        }
        if let Some(subagent) = subagent {
            state.subagent_ids.insert(subagent);
        }
    }

    fn record_tool_call(&mut self, update: &Value) {
        if !is_record(update) {
            return;
        }
        let update_kind = update.get("sessionUpdate").and_then(Value::as_str);
        if update_kind != Some("tool_call") && update_kind != Some("tool_call_update") {
            return;
        }
        let Some(id) = update.get("toolCallId").and_then(Value::as_str) else {
            return;
        };

        let index = self
            .tool_status
            .iter()
            .position(|(existing, _)| existing.as_str() == id);
        let previous = index.map(|index| self.tool_status[index].1.clone());
        let previous_kind = previous
            .as_ref()
            .and_then(|record| record.kind.clone());
        let previous_status = previous.as_ref().map(|record| record.status.clone());
        let denials_before = previous
            .as_ref()
            .map_or(self.blocked.len(), |record| record.denials_before);
        let record = ToolCallRecord {
            kind: update
                .get("kind")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or(previous_kind),
            status: update
                .get("status")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or(previous_status)
                .unwrap_or_else(|| "pending".to_string()),
            command: update
                .get("rawInput")
                .and_then(|input| input.get("command"))
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| previous.and_then(|record| record.command)),
            denials_before,
        };
        match index {
            Some(index) => self.tool_status[index].1 = record,
            None => self.tool_status.push((id.to_string(), record)),
        }
    }

    /// sidekick.ts handleBlocked 847-850.
    pub(crate) fn handle_blocked(&mut self, generation: u64, entry: String) {
        if self.generation != generation {
            return;
        }
        if let Some(turn) = &self.pending_turn {
            lock(&turn.state).watch_blocked = true;
            turn.feed.line(format!("blocked: {entry}"));
            turn.feed.set_state(WatchState::Blocked);
        }
        self.blocked.push(entry);
    }

    /// Tells a Herdr watcher about a new tool call, and that work resumed after a block.
    fn feed_watcher(&self, update: &Value) {
        if update.get("sessionUpdate").and_then(Value::as_str) != Some("tool_call") {
            return;
        }
        let Some(turn) = &self.pending_turn else {
            return;
        };
        let title = update.get("title").and_then(Value::as_str).unwrap_or("tool call");
        turn.feed.line(format!("tool: {title}"));
        let mut state = lock(&turn.state);
        if std::mem::take(&mut state.watch_blocked) {
            turn.feed.set_state(WatchState::Working);
        }
    }

    /// sidekick.ts recordHealth 779-795.
    pub(crate) fn record_health(&mut self, result: &TurnResult) {
        let Some(stop_reason) = result.stop_reason.as_deref() else {
            return;
        };
        if result.status == TurnStatus::Error || stop_reason == "cancelled" {
            return;
        }
        self.turns += 1;
        self.last_stop_reason = Some(stop_reason.to_string());
        self.escalate_now = stop_reason == "refusal" || stop_reason == "max_turn_requests";
        let failed = self
            .tool_status
            .iter()
            .filter(|(_, record)| record.status == "failed")
            .count();
        let completed = self
            .tool_status
            .iter()
            .filter(|(_, record)| record.status == "completed")
            .count();
        let work = turn_work(&self.tool_status);
        self.did = Some(work);
        let unproductive = stop_reason != "end_turn"
            || (!self.tool_status.is_empty() && failed == self.tool_status.len())
            || (completed == 0 && result.text.as_deref().unwrap_or("").trim().is_empty());
        self.unproductive = if unproductive {
            self.unproductive + 1
        } else {
            0
        };
    }

    /// sidekick.ts health 797-808.
    pub(crate) fn health(&self) -> LaneHealth {
        let fraction = self
            .usage
            .map(|usage| usage.used as f64 / usage.size as f64);
        let escalate = self.escalate_now
            || self.unproductive >= 2
            || fraction.unwrap_or(0.0) >= 0.75;
        LaneHealth {
            turns: self.turns,
            unproductive: self.unproductive,
            did: self.did,
            context_used: fraction.map(|fraction| format!("{}%", (fraction * 100.0).round())),
            last_stop_reason: self.last_stop_reason.clone(),
            advise: if escalate {
                LaneHealthAdvise::Escalate
            } else {
                LaneHealthAdvise::Continue
            },
        }
    }

    /// sidekick.ts tail 905-916.
    pub(crate) fn tail(&self) -> Vec<Value> {
        let mut picked = Vec::new();
        let mut spent = 0;
        for update in self.updates.iter().rev().take(UPDATES_TAIL) {
            let clipped = clip_update(update);
            let cost = serde_json::to_string(&clipped)
                .expect("serializing a serde_json Value is infallible")
                .encode_utf16()
                .count();
            if spent + cost > TAIL_BUDGET_CHARS && !picked.is_empty() {
                break;
            }
            picked.insert(0, clipped);
            spent += cost;
        }
        picked
    }

    /// sidekick.ts toStatus 918-935.
    pub(crate) fn to_status(&self, verbose: bool) -> LaneStatus {
        LaneStatus {
            name: self.name.clone(),
            state: self.state,
            adapter: self.adapter.name.clone(),
            model: self.model.clone(),
            cwd: self.cwd.clone(),
            session_id: self.session_id.clone(),
            updates_tail: (verbose && !self.updates.is_empty()).then(|| self.tail()),
            usage: self.usage,
            blocked: (!self.blocked.is_empty()).then(|| self.blocked.clone()),
            health: (self.turns > 0).then(|| self.health()),
            unclaimed: self.unclaimed.as_ref().and_then(|(turn, result)| {
                (lock(&turn.state).claims == 0).then(|| result.clone())
            }),
            owner: Some(self.owner.clone()),
            orphan: Some(self.orphan),
        }
    }
}

fn is_config_update(update: &Value) -> bool {
    is_record(update)
        && update
            .get("sessionUpdate")
            .and_then(Value::as_str)
            .is_some_and(|kind| CONFIG_UPDATES.contains(&kind))
}

fn clip_update(update: &Value) -> Value {
    let serialised =
        serde_json::to_string(update).expect("serializing a serde_json Value is infallible");
    let length = serialised.encode_utf16().count();
    if length <= TAIL_BUDGET_CHARS {
        return update.clone();
    }
    let kind = if is_record(update) {
        update
            .get("sessionUpdate")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
    } else {
        "unknown"
    };
    json!({
        "sessionUpdate": kind,
        "omitted": format!("{length} chars"),
    })
}

fn usage_update(update: &Value) -> Option<LaneUsage> {
    if !is_record(update)
        || update.get("sessionUpdate").and_then(Value::as_str) != Some("usage_update")
    {
        return None;
    }
    usage_of(Some(update))
}

fn chunk_text(update: &Value) -> Option<&str> {
    if !is_record(update)
        || update.get("sessionUpdate").and_then(Value::as_str) != Some("agent_message_chunk")
    {
        return None;
    }
    let content = update.get("content").filter(|content| is_record(content))?;
    content.get("text").and_then(Value::as_str)
}

/// sidekick.ts turnWork 1109-1118.
pub(crate) fn turn_work(records: &[(String, ToolCallRecord)]) -> TurnWork {
    let count = |kinds: &[&str]| -> u32 {
        records
            .iter()
            .filter(|entry| {
                let record = &entry.1;
                record.status == "completed"
                    && record
                        .kind
                        .as_deref()
                        .is_some_and(|kind| kinds.contains(&kind))
            })
            .count() as u32
    };
    TurnWork {
        reads: count(&["read", "search", "fetch", "think"]),
        edits: count(&["edit", "write", "delete", "move"]),
        commands: count(&["execute"]),
    }
}

/// sidekick.ts buildReadsWarning 1103-1106.
pub(crate) fn build_reads_warning(adapter: &str, work: TurnWork) -> Option<String> {
    if adapter != "devin" || work.edits == 0 || work.reads < BUILD_READS_WARN {
        return None;
    }
    Some(format!(
        "This build turn read {} files. Build turns that read many files are less reliable: split the research into its own job and give the build the file list.",
        work.reads
    ))
}

/// sidekick.ts usageOf 1136-1141.
pub(crate) fn usage_of(usage: Option<&Value>) -> Option<LaneUsage> {
    let usage = usage?;
    if !is_record(usage) {
        return None;
    }
    let used = usage.get("used")?.as_f64()?;
    let size = usage.get("size")?.as_f64()?;
    if size <= 0.0 {
        return None;
    }
    Some(LaneUsage {
        used: used.round() as u64,
        size: size.round() as u64,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use serde_json::{json, Value};

    use super::{build_reads_warning, turn_work, usage_of};
    use crate::config::adapters::{Adapter, ClaudeOptions, Transport};
    use crate::pool::{Lane, LaneUsage};
    use crate::run_event::ModelSource;
    use crate::types::{
        LaneHealthAdvise, LaneState, ToolCallRecord, TurnResult, TurnStatus, TurnWork,
    };

    fn lane() -> Lane {
        Lane {
            key: "key".to_string(),
            owner: "owner".to_string(),
            orphan: false,
            name: "lane".to_string(),
            cwd: "/repo".to_string(),
            adapter: Adapter {
                name: "devin".to_string(),
                transport: Transport::Acp,
                dialect: None,
                claude: ClaudeOptions::default(),
                command: "agent".to_string(),
                args: Vec::new(),
                model_flag: Some("--model".to_string()),
                default_model: None,
                account: None,
                hook_gate: false,
                env: Default::default(),
                allowed_models: None,
                usage_limit_patterns: Vec::new(),
                idle_stop_ms: None,
            },
            model: None,
            model_source: ModelSource::Default,
            route: None,
            state: LaneState::Idle,
            client: None,
            session_id: None,
            last_error: None,
            pending_turn: None,
            draining_turn: None,
            unclaimed: None,
            updates: VecDeque::new(),
            blocked: Vec::new(),
            usage: None,
            generation: 0,
            did: None,
            turns: 0,
            unproductive: 0,
            last_stop_reason: None,
            escalate_now: false,
            tool_status: Vec::new(),
            idle_timer: None,
        }
    }

    fn tool(id: &str, kind: Option<&str>, status: &str) -> (String, ToolCallRecord) {
        (
            id.to_string(),
            ToolCallRecord {
                kind: kind.map(str::to_owned),
                status: status.to_string(),
                command: None,
                denials_before: 0,
            },
        )
    }

    fn turn_result(stop_reason: &str) -> TurnResult {
        TurnResult {
            model: None,
            status: TurnStatus::Done,
            stop_reason: Some(stop_reason.to_string()),
            summary: None,
            report: None,
            text: Some("done".to_string()),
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

    #[test]
    fn tail_spends_budget_newest_first_and_returns_chronological_order() {
        let mut lane = lane();
        for index in 0..10 {
            lane.updates.push_back(Value::String(format!(
                "{index:04}{}",
                "🙂".repeat(247)
            )));
        }

        let tail = lane.tail();

        assert_eq!(tail.len(), 8);
        let prefixes: Vec<&str> = tail
            .iter()
            .map(|update| {
                update
                    .as_str()
                    .expect("tail entry is a string")
                    .get(..4)
                    .expect("tail entry has its index prefix")
            })
            .collect();
        assert_eq!(
            prefixes,
            vec!["0002", "0003", "0004", "0005", "0006", "0007", "0008", "0009"]
        );
    }

    #[test]
    fn tail_clips_an_oversized_update_to_its_size_marker() {
        let mut lane = lane();
        lane.updates.push_back(json!({
            "sessionUpdate": "tool_call",
            "blob": "z".repeat(4200),
        }));

        assert_eq!(
            lane.tail(),
            vec![json!({
                "sessionUpdate": "tool_call",
                "omitted": "4239 chars",
            })]
        );
    }

    #[test]
    fn turn_work_counts_only_completed_calls_by_kind() {
        let records = vec![
            tool("read", Some("read"), "completed"),
            tool("search", Some("search"), "completed"),
            tool("fetch", Some("fetch"), "completed"),
            tool("think", Some("think"), "completed"),
            tool("edit", Some("edit"), "completed"),
            tool("write", Some("write"), "completed"),
            tool("delete", Some("delete"), "completed"),
            tool("move", Some("move"), "completed"),
            tool("execute", Some("execute"), "completed"),
            tool("failed-execute", Some("execute"), "failed"),
            tool("pending-read", Some("read"), "pending"),
            tool("kindless", None, "completed"),
        ];

        assert_eq!(
            turn_work(&records),
            TurnWork {
                reads: 4,
                edits: 4,
                commands: 1,
            }
        );
    }

    #[test]
    fn build_reads_warning_pins_the_devin_many_reads_message() {
        let work = TurnWork {
            reads: 30,
            edits: 1,
            commands: 0,
        };

        assert_eq!(
            build_reads_warning("devin", work),
            Some(
                "This build turn read 30 files. Build turns that read many files are less reliable: split the research into its own job and give the build the file list."
                    .to_string()
            )
        );
        assert_eq!(build_reads_warning("claude", work), None);
        assert_eq!(
            build_reads_warning(
                "devin",
                TurnWork {
                    reads: 29,
                    edits: 1,
                    commands: 0,
                }
            ),
            None
        );
        assert_eq!(
            build_reads_warning(
                "devin",
                TurnWork {
                    reads: 30,
                    edits: 0,
                    commands: 0,
                }
            ),
            None
        );
    }

    #[test]
    fn usage_of_accepts_numbers_and_rounds_float_counts() {
        assert_eq!(
            usage_of(Some(&json!({ "used": 50, "size": 100 }))),
            Some(LaneUsage { used: 50, size: 100 })
        );
        assert_eq!(
            usage_of(Some(&json!({ "used": 50.5, "size": 100.5 }))),
            Some(LaneUsage { used: 51, size: 101 })
        );
        assert_eq!(
            usage_of(Some(&json!({ "used": "50", "size": 100 }))),
            None
        );
        assert_eq!(usage_of(Some(&json!({ "used": 50, "size": 0 }))), None);
    }

    #[test]
    fn health_escalates_at_two_unproductive_turns() {
        let mut lane = lane();
        lane.turns = 2;
        lane.unproductive = 2;

        let health = lane.health();
        assert_eq!(health.turns, 2);
        assert_eq!(health.unproductive, 2);
        assert_eq!(health.advise, LaneHealthAdvise::Escalate);

        lane.unproductive = 1;
        assert_eq!(lane.health().advise, LaneHealthAdvise::Continue);
    }

    #[test]
    fn health_escalates_at_seventy_five_percent_context() {
        let mut lane = lane();
        lane.turns = 1;
        lane.usage = Some(LaneUsage { used: 74, size: 100 });

        let health = lane.health();
        assert_eq!(health.context_used.as_deref(), Some("74%"));
        assert_eq!(health.advise, LaneHealthAdvise::Continue);

        lane.usage = Some(LaneUsage { used: 75, size: 100 });
        let health = lane.health();
        assert_eq!(health.context_used.as_deref(), Some("75%"));
        assert_eq!(health.advise, LaneHealthAdvise::Escalate);
    }

    #[test]
    fn record_health_flags_refusal_and_max_turn_requests_for_escalation() {
        for reason in ["refusal", "max_turn_requests"] {
            let mut lane = lane();

            lane.record_health(&turn_result(reason));

            assert_eq!(lane.turns, 1);
            assert_eq!(lane.last_stop_reason.as_deref(), Some(reason));
            assert!(lane.escalate_now);
            assert_eq!(lane.health().advise, LaneHealthAdvise::Escalate);
        }
    }
}
