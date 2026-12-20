use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::{Map, Value};

use crate::cli::claude_stream::ClaudeTurnParser;
use crate::cli::dialect::{block_entry, CliDialect, DialectTurn, SessionOrigin, TurnArgsInput};
use crate::cli::TurnEnd;
use crate::config::adapters::Dialect;
use crate::policy::gate::{hook_settings, lock_record, GateRecord};

pub struct ClaudeDialect;

struct ClaudeTurn {
    parser: ClaudeTurnParser,
    record: Arc<Mutex<GateRecord>>,
}

impl CliDialect for ClaudeDialect {
    fn name(&self) -> Dialect {
        Dialect::Claude
    }

    fn session_origin(&self) -> SessionOrigin {
        SessionOrigin::Sidekick
    }

    fn write_sandboxed(&self) -> bool {
        false
    }

    fn turn_args(&self, input: &TurnArgsInput) -> Vec<String> {
        let mut args = input.adapter_args.to_vec();
        let setting_sources = if input.claude.user_settings { "user" } else { "" };
        let tools = input.claude.tools.join(",");
        args.extend(
            [
                "-p",
                if input.resume { "--resume" } else { "--session-id" },
                input.session_id,
                "--output-format",
                "stream-json",
                "--verbose",
                "--strict-mcp-config",
                // The hook is the only gate; the spike showed its deny still applies in bypass mode.
                "--permission-mode",
                "bypassPermissions",
                // Only user settings or none load beside --settings, never project or local, so the target repo cannot switch the gate off.
                "--setting-sources",
                setting_sources,
                "--tools",
                tools.as_str(),
            ]
            .into_iter()
            .map(str::to_owned),
        );
        if let Some(model) = input.model {
            args.push(input.model_flag.to_owned());
            args.push(model.to_owned());
        }
        args.push("--settings".to_owned());
        args.push(hook_settings(input.hook_command));
        args
    }

    fn open_turn(
        &self,
        record: Arc<Mutex<GateRecord>>,
        emit: Box<dyn FnMut(Value) + Send>,
        _cwd: &str,
    ) -> Box<dyn DialectTurn> {
        Box::new(ClaudeTurn {
            parser: ClaudeTurnParser::new(emit),
            record,
        })
    }

    fn session_exists(&self, session_id: &str) -> bool {
        let root = env::var_os("AGENT_SIDEKICK_CLAUDE_PROJECTS")
            .map(PathBuf::from)
            .or_else(|| env::home_dir().map(|home| home.join(".claude").join("projects")));
        root.as_deref()
            .is_some_and(|root| session_file_exists_in(root, session_id))
    }

    fn budget(&self, _session_id: &str) -> Map<String, Value> {
        Map::new()
    }
}

impl DialectTurn for ClaudeTurn {
    fn feed(&mut self, event: &Value) -> Result<(), String> {
        self.parser.feed(event)
    }

    fn result(&self) -> Option<TurnEnd> {
        self.parser.result().map(|end| TurnEnd {
            stop_reason: end.stop_reason.clone(),
            is_error: end.is_error,
            error_text: end.error_text.clone(),
            session_id: end.session_id.clone(),
            usage: end.usage.clone(),
        })
    }

    fn seen_session_id(&self) -> Option<String> {
        self.parser
            .result()
            .and_then(|end| end.session_id.clone())
            .or_else(|| self.parser.init_session_id().map(str::to_owned))
    }

    fn rate_limited(&self) -> bool {
        self.parser.rate_limited()
    }

    fn mcp_violation(&self) -> Option<String> {
        self.parser.mcp_violation().map(str::to_owned)
    }

    fn ungated(&mut self, update: &Value) -> Option<String> {
        if update.get("sessionUpdate").and_then(Value::as_str) != Some("tool_call_update") {
            return None;
        }
        if update.get("status").and_then(Value::as_str) != Some("completed") {
            return None;
        }
        let id = match update.get("toolCallId").and_then(Value::as_str) {
            Some(id) => id.to_owned(),
            None => return Some("(no toolCallId)".to_owned()),
        };
        if lock_record(&self.record).approved.contains(&id) {
            return None;
        }
        Some(id)
    }

    fn report_denials(&self, on_blocked: &mut dyn FnMut(String)) {
        let mut seen = std::collections::HashSet::new();
        if let Some(result) = self.parser.result() {
            for denial in &result.denials {
                seen.insert(denial.tool_use_id.clone());
                on_blocked(block_entry(
                    &denial.tool_name,
                    &denial.tool_input,
                    self.parser
                        .hook_errors()
                        .get(&denial.tool_use_id)
                        .map(String::as_str),
                    None,
                    None,
                ));
            }
        }
        for (tool_use_id, reason) in self.parser.hook_errors() {
            if seen.contains(tool_use_id) {
                continue;
            }
            match self.parser.tool_calls().get(tool_use_id) {
                Some(call) => on_blocked(block_entry(
                    &call.name,
                    &call.input,
                    Some(reason.as_str()),
                    None,
                    None,
                )),
                None => on_blocked(block_entry(
                    "tool",
                    &Value::Null,
                    Some(reason.as_str()),
                    None,
                    None,
                )),
            }
        }
    }
}

fn session_file_exists_in(root: &Path, session_id: &str) -> bool {
    let Ok(entries) = fs::read_dir(root) else {
        return false;
    };
    entries.filter_map(Result::ok).any(|entry| {
        entry
            .file_type()
            .map(|file_type| file_type.is_dir())
            .unwrap_or(false)
            && entry
                .path()
                .join(format!("{session_id}.jsonl"))
                .exists()
    })
}

#[cfg(test)]
mod tests {
    use super::{session_file_exists_in, ClaudeDialect};
    use crate::cli::dialect::{CliDialect, DialectTurn};
    use crate::config::adapters::ClaudeOptions;
    use crate::policy::gate::{lock_record, GateRecord};
    use serde_json::{json, Value};
    use std::fs;
    use std::sync::{Arc, Mutex};
    use tempfile::tempdir;

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    fn hook_settings_json() -> &'static str {
        "{\"disableAllHooks\":false,\"outputStyle\":\"default\",\"hooks\":{\"PreToolUse\":[{\"matcher\":\"*\",\"hooks\":[{\"type\":\"command\",\"command\":\"hook cmd\",\"timeout\":15}]}]}}"
    }

    fn open_turn(record: &Arc<Mutex<GateRecord>>) -> Box<dyn DialectTurn> {
        ClaudeDialect.open_turn(Arc::clone(record), Box::new(|_: Value| {}), "/tmp")
    }

    #[test]
    fn turn_args_for_a_new_session_with_a_model_match_the_claude_order() {
        let adapter_args = strings(&["--adapter"]);
        let input = crate::cli::dialect::TurnArgsInput {
            adapter_args: &adapter_args,
            session_id: "sess-1",
            resume: false,
            cwd: "/tmp/work",
            model_flag: "--model",
            model: Some("sonnet"),
            hook_command: "hook cmd",
            claude: &ClaudeOptions::default(),
        };

        assert_eq!(
            ClaudeDialect.turn_args(&input),
            strings(&[
                "--adapter",
                "-p",
                "--session-id",
                "sess-1",
                "--output-format",
                "stream-json",
                "--verbose",
                "--strict-mcp-config",
                "--permission-mode",
                "bypassPermissions",
                "--setting-sources",
                "user",
                "--tools",
                "Bash,Read,Edit,Write,Glob,Grep",
                "--model",
                "sonnet",
                "--settings",
                hook_settings_json(),
            ])
        );
    }

    #[test]
    fn turn_args_for_a_resume_without_a_model_use_resume_and_no_model_flag() {
        let adapter_args = strings(&["--adapter"]);
        let input = crate::cli::dialect::TurnArgsInput {
            adapter_args: &adapter_args,
            session_id: "sess-1",
            resume: true,
            cwd: "/tmp/work",
            model_flag: "--model",
            model: None,
            hook_command: "hook cmd",
            claude: &ClaudeOptions::default(),
        };

        assert_eq!(
            ClaudeDialect.turn_args(&input),
            strings(&[
                "--adapter",
                "-p",
                "--resume",
                "sess-1",
                "--output-format",
                "stream-json",
                "--verbose",
                "--strict-mcp-config",
                "--permission-mode",
                "bypassPermissions",
                "--setting-sources",
                "user",
                "--tools",
                "Bash,Read,Edit,Write,Glob,Grep",
                "--settings",
                hook_settings_json(),
            ])
        );
    }

    #[test]
    fn turn_args_for_a_lookup_lane_pass_its_tools_and_an_empty_setting_sources_value() {
        let adapter_args = strings(&["--adapter"]);
        let claude = ClaudeOptions {
            tools: strings(&["Bash", "Read", "Glob", "Grep"]),
            user_settings: false,
        };
        let input = crate::cli::dialect::TurnArgsInput {
            adapter_args: &adapter_args,
            session_id: "sess-1",
            resume: false,
            cwd: "/tmp/work",
            model_flag: "--model",
            model: None,
            hook_command: "hook cmd",
            claude: &claude,
        };

        assert_eq!(
            ClaudeDialect.turn_args(&input),
            strings(&[
                "--adapter",
                "-p",
                "--session-id",
                "sess-1",
                "--output-format",
                "stream-json",
                "--verbose",
                "--strict-mcp-config",
                "--permission-mode",
                "bypassPermissions",
                "--setting-sources",
                "",
                "--tools",
                "Bash,Read,Glob,Grep",
                "--settings",
                hook_settings_json(),
            ])
        );
    }

    #[test]
    fn an_unapproved_completed_tool_call_is_reported_ungated() {
        let record = Arc::new(Mutex::new(GateRecord::default()));
        let mut turn = open_turn(&record);

        assert_eq!(
            turn.ungated(&json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "toolu_1",
                "status": "completed",
            })),
            Some("toolu_1".to_owned())
        );
    }

    #[test]
    fn an_approved_completed_tool_call_is_not_reported_ungated() {
        let record = Arc::new(Mutex::new(GateRecord::default()));
        lock_record(&record).approved.insert("toolu_1".to_owned());
        let mut turn = open_turn(&record);

        assert_eq!(
            turn.ungated(&json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "toolu_1",
                "status": "completed",
            })),
            None
        );
    }

    #[test]
    fn a_failed_tool_call_update_is_not_reported_ungated() {
        let record = Arc::new(Mutex::new(GateRecord::default()));
        let mut turn = open_turn(&record);

        assert_eq!(
            turn.ungated(&json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "toolu_1",
                "status": "failed",
            })),
            None
        );
    }

    #[test]
    fn a_completed_tool_call_update_without_a_tool_call_id_is_not_treated_as_approved() {
        let record = Arc::new(Mutex::new(GateRecord::default()));
        let mut turn = open_turn(&record);

        assert_eq!(
            turn.ungated(&json!({
                "sessionUpdate": "tool_call_update",
                "status": "completed",
            })),
            Some("(no toolCallId)".to_owned())
        );
    }

    #[test]
    fn report_denials_puts_result_denials_before_unmatched_hook_errors() {
        let record = Arc::new(Mutex::new(GateRecord::default()));
        let mut turn = open_turn(&record);
        turn.feed(&json!({
            "type": "assistant",
            "message": {
                "role": "assistant",
                "content": [
                    { "type": "tool_use", "id": "tc2", "name": "Bash", "input": { "command": "cat notes" } },
                ],
            },
        }))
        .unwrap();
        turn.feed(&json!({
            "type": "user",
            "message": {
                "role": "user",
                "content": [
                    {
                        "type": "tool_result",
                        "tool_use_id": "tc2",
                        "is_error": true,
                        "content": "PreToolUse:Bash hook error: denied by test hook",
                    },
                ],
            },
        }))
        .unwrap();
        turn.feed(&json!({
            "type": "result",
            "subtype": "success",
            "is_error": false,
            "session_id": "sess-1",
            "stop_reason": "end_turn",
            "permission_denials": [
                { "tool_name": "Bash", "tool_use_id": "tc1", "tool_input": { "command": "ls" } },
            ],
        }))
        .unwrap();

        let mut entries = Vec::new();
        turn.report_denials(&mut |entry| entries.push(entry));

        assert_eq!(
            entries,
            strings(&[
                "SOFT BLOCK — execute denied by bridge policy: ls",
                "SOFT BLOCK — execute denied by bridge policy (denied by test hook): cat notes",
            ])
        );
    }

    #[test]
    fn session_file_exists_finds_a_transcript_inside_a_project_dir() {
        let root = tempdir().unwrap();
        let project = root.path().join("project-slug");
        fs::create_dir(&project).unwrap();
        fs::write(project.join("sess-1.jsonl"), "{}\n").unwrap();

        assert!(session_file_exists_in(root.path(), "sess-1"));
    }

    #[test]
    fn session_file_exists_is_false_for_a_missing_session_id() {
        let root = tempdir().unwrap();
        let project = root.path().join("project-slug");
        fs::create_dir(&project).unwrap();
        fs::write(project.join("other-session.jsonl"), "{}\n").unwrap();

        assert!(!session_file_exists_in(root.path(), "sess-1"));
    }

    #[test]
    fn session_file_exists_is_false_for_a_missing_projects_root() {
        let root = tempdir().unwrap();
        let missing = root.path().join("missing");

        assert!(!session_file_exists_in(&missing, "sess-1"));
    }
}
