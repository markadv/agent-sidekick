pub mod claude_stream;
pub mod claude_tools;
pub mod claude;
pub mod codex;
pub mod codex_stream;
pub mod dialect;
pub mod resume;
#[cfg(test)]
mod resume_codex_tests;
#[cfg(test)]
mod resume_hardening_tests;
#[cfg(test)]
pub(crate) mod resume_test_support;

use serde::Serialize;

/// Token counts of one turn. Codex reports no cost, so `total_cost_usd` is claude-only.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_cost_usd: Option<f64>,
}

/// The terminal record of one CLI turn.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnEnd {
    pub stop_reason: String,
    pub is_error: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<TokenUsage>,
}
