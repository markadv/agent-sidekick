use std::sync::{Arc, Mutex};

use serde_json::{Map, Value};

use crate::cli::claude_tools::claude_permission_request;
use crate::cli::TurnEnd;
use crate::config::adapters::{ClaudeOptions, Dialect};
use crate::policy::gate::GateRecord;
use crate::policy::{severity_of, severity_of_paths};
use crate::types::BlockSeverity;

pub struct TurnArgsInput<'a> {
    pub adapter_args: &'a [String],
    pub session_id: &'a str,
    pub resume: bool,
    pub cwd: &'a str,
    pub model_flag: &'a str,
    pub model: Option<&'a str>,
    pub hook_command: &'a str,
    pub claude: &'a ClaudeOptions,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionOrigin {
    Sidekick,
    Harness,
}

/// One turn of one harness: its stream parser plus the gate check on each completed tool call.
pub trait DialectTurn: Send {
    fn feed(&mut self, event: &Value) -> Result<(), String>;
    fn result(&self) -> Option<TurnEnd>;
    fn seen_session_id(&self) -> Option<String>;
    fn rate_limited(&self) -> bool;
    fn mcp_violation(&self) -> Option<String>;
    /// A description of the call when this update completes a tool call the gate never approved.
    fn ungated(&mut self, update: &Value) -> Option<String>;
    fn report_denials(&self, on_blocked: &mut dyn FnMut(String));
}

pub trait CliDialect: Send + Sync {
    fn name(&self) -> Dialect;
    fn session_origin(&self) -> SessionOrigin;
    /// turn_args puts every turn in an OS sandbox that refuses writes outside the workspace.
    fn write_sandboxed(&self) -> bool;
    fn turn_args(&self, input: &TurnArgsInput) -> Vec<String>;
    fn open_turn(
        &self,
        record: Arc<Mutex<GateRecord>>,
        emit: Box<dyn FnMut(Value) + Send>,
        cwd: &str,
    ) -> Box<dyn DialectTurn>;
    fn session_exists(&self, session_id: &str) -> bool;
    fn budget(&self, session_id: &str) -> Map<String, Value>;
}

/// A recorded gate decision wins over a severity recomputed from the request.
pub fn block_entry(
    tool_name: &str,
    tool_input: &Value,
    reason: Option<&str>,
    severity: Option<BlockSeverity>,
    cwd: Option<&str>,
) -> String {
    let req = claude_permission_request(tool_name, tool_input, cwd);
    let recompute = if req.command.is_none() {
        severity_of_paths
    } else {
        severity_of
    };
    let target = match req.command {
        Some(command) => command,
        None => req.paths.unwrap_or_default().join(", "),
    };
    let subject = if target.is_empty() { tool_name } else { target.as_str() };
    let severity = match severity.unwrap_or_else(|| recompute(subject)) {
        BlockSeverity::Hard => "HARD",
        BlockSeverity::Soft => "SOFT",
    };
    let reason = reason.map(|r| format!(" ({r})")).unwrap_or_default();
    format!(
        "{severity} BLOCK — {} denied by bridge policy{reason}: {subject}",
        req.kind.as_str()
    )
}

#[cfg(test)]
mod tests {
    use super::block_entry;
    use crate::types::BlockSeverity;
    use serde_json::json;

    #[test]
    fn a_recorded_hard_decision_wins_over_a_soft_looking_target() {
        assert_eq!(
            block_entry(
                "Bash",
                &json!({ "command": "make deploy" }),
                Some("matched configured deny pattern deploy"),
                Some(BlockSeverity::Hard),
                None,
            ),
            "HARD BLOCK — execute denied by bridge policy (matched configured deny pattern deploy): make deploy"
        );
    }

    #[test]
    fn with_no_recorded_decision_the_severity_is_recomputed_from_the_target() {
        let entry = block_entry(
            "Bash",
            &json!({ "command": "make deploy" }),
            Some("matched configured deny pattern deploy"),
            None,
            None,
        );
        assert!(entry.starts_with("SOFT BLOCK"), "{entry}");
    }
}
