//! Sends a turn by role, falling back down the role's adapter list on a usage-limited turn
//! (sendWithRole in ts/src/roles.ts).

use serde::Serialize;

use super::send::error_result;
use super::{LanePool, SendOptions, DEFAULT_LANE};
use crate::config::roles::{Roles, ROLES};
use crate::types::TurnResult;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RoleTurnResult {
    #[serde(flatten)]
    pub result: TurnResult,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lane: Option<String>,
    #[serde(rename = "fallbackFrom", skip_serializing_if = "Option::is_none")]
    pub fallback_from: Option<Vec<String>>,
}

/// The first adapter runs on the caller's lane with the caller's model; each fallback runs on
/// `<lane>-<adapter>` with the adapter's own default model and the same prompt.
/// `options.adapter` and `options.role` are ignored: the role decides both.
pub async fn send_with_role(
    pool: &LanePool,
    roles: &Roles,
    role: &str,
    cwd: &str,
    prompt: &str,
    options: SendOptions,
) -> RoleTurnResult {
    let Some(role) = ROLES.into_iter().find(|known| known.as_str() == role) else {
        let known: Vec<&str> = ROLES.iter().map(|known| known.as_str()).collect();
        return RoleTurnResult {
            result: error_result(format!("unknown role '{role}'; known: {}", known.join(", "))),
            lane: None,
            fallback_from: None,
        };
    };
    let base = options.lane.clone().unwrap_or_else(|| DEFAULT_LANE.to_owned());
    let mut limited = Vec::new();
    let mut lane = base.clone();
    let mut result = error_result(format!("role '{}' lists no adapter", role.as_str()));
    for (index, adapter) in roles.get(&role).into_iter().flatten().enumerate() {
        lane = if index == 0 { base.clone() } else { format!("{base}-{adapter}") };
        result = pool
            .send(
                cwd,
                prompt,
                SendOptions {
                    lane: Some(lane.clone()),
                    adapter: Some(adapter.clone()),
                    role: Some(role.as_str().to_owned()),
                    model: if index == 0 { options.model.clone() } else { None },
                    ..options.clone()
                },
            )
            .await;
        if result.usage_limited != Some(true) {
            let fallback_from = (!limited.is_empty()).then_some(limited);
            return RoleTurnResult { result, lane: Some(lane), fallback_from };
        }
        limited.push(format!("{lane}@{adapter}"));
    }
    RoleTurnResult { result, lane: Some(lane), fallback_from: Some(limited) }
}
