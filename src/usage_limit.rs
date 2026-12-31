use fancy_regex::Regex;
use serde::{Deserialize, Serialize};

use crate::types::{TurnResult, TurnStatus};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LimitSignal {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate_limited: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_text: Option<String>,
}

pub fn is_usage_limited(
    patterns: &[Regex],
    result: &TurnResult,
    signal: Option<&LimitSignal>,
) -> bool {
    if signal.and_then(|limit_signal| limit_signal.rate_limited) == Some(true) {
        return true;
    }

    let result_error = match result.status {
        TurnStatus::Error => result.error.as_deref(),
        _ => None,
    };
    let signal_error = signal.and_then(|limit_signal| limit_signal.error_text.as_deref());

    [result_error, signal_error]
        .into_iter()
        .flatten()
        .any(|text| {
            !text.is_empty()
                && patterns
                    .iter()
                    .any(|pattern| pattern.is_match(text).unwrap_or(false))
        })
}

#[cfg(test)]
mod tests {
    use fancy_regex::Regex;

    use super::{is_usage_limited, LimitSignal};
    use crate::types::{TurnResult, TurnStatus};

    fn turn_result(status: TurnStatus) -> TurnResult {
        TurnResult {
            model: None,
            status,
            stop_reason: None,
            summary: None,
            report: None,
            text: None,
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
    fn rate_limited_signal_wins() {
        let result = turn_result(TurnStatus::Done);
        let signal = LimitSignal {
            rate_limited: Some(true),
            error_text: None,
        };

        assert!(is_usage_limited(&[], &result, Some(&signal)));
    }

    #[test]
    fn error_text_matches_pattern() {
        let patterns = [Regex::new("rate limit").unwrap()];
        let result = turn_result(TurnStatus::Done);
        let signal = LimitSignal {
            rate_limited: None,
            error_text: Some("upstream rate limit hit".to_string()),
        };

        assert!(is_usage_limited(&patterns, &result, Some(&signal)));
    }

    #[test]
    fn done_result_summary_is_ignored() {
        let patterns = [Regex::new("rate limit").unwrap()];
        let mut result = turn_result(TurnStatus::Done);
        result.summary = Some("the reply discusses a rate limit".to_string());

        assert!(!is_usage_limited(&patterns, &result, None));
    }
}
