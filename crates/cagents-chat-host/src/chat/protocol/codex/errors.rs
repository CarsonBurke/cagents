//! What a Codex error says, and what its code adds where the words leave open
//! what kind of failure it is.
use super::*;
use crate::chat::failure::{CodexErrorCode, codex_error_report};

/// The words of a login whose plan leaves Codex out, which Codex gives the
/// code of a spent limit. Neither a reset nor waiting ends that.
const NOT_INCLUDED: &str = "To use Codex with your ChatGPT plan";

/// The words of an `error` notification's or a failed turn's `error`.
pub(super) fn error_message(error: &Value) -> String {
    error["message"]
        .as_str()
        .map_or_else(|| error.to_string(), str::to_owned)
}

/// `error` as the conversation keeps it: its words and further details, under
/// its code where that alone says what kind of failure it is.
pub(super) fn error_report(error: &Value) -> String {
    let mut text = error_message(error);
    if let Some(details) = error["additionalDetails"].as_str().map(str::trim)
        && !details.is_empty()
        && !text.contains(details)
    {
        text.push_str("\n\n");
        text.push_str(details);
    }
    // A turn's record names its fields and codes in snake case.
    let info = error
        .get("codexErrorInfo")
        .unwrap_or(&error["codex_error_info"]);
    match error_code(info) {
        Some(code) if !text.starts_with(NOT_INCLUDED) => codex_error_report(code, text),
        _ => text,
    }
}

/// The blocking failure kind of a main-turn error report that should hold the
/// local queue instead of auto-advancing the next queued prompt.
pub(super) fn blocking_turn_failure(report: &str) -> Option<chat::failure::FailureKind> {
    if chat::requires_sign_in(crate::agent::Provider::Codex, report) {
        return Some(chat::failure::FailureKind::Authentication);
    }
    chat::failure::Failure::parse(crate::agent::Provider::Codex, report)
        .map(|failure| failure.kind)
        .filter(|kind| {
            matches!(
                kind,
                chat::failure::FailureKind::Authentication
                    | chat::failure::FailureKind::AccountLimit
                    | chat::failure::FailureKind::NoAllowance
            )
        })
}

/// What `codexErrorInfo`, or a record's `codex_error_info`, says for certain
/// about the account and its model. A run can move to another account on it,
/// so what another account may not mend keeps only its words: a rate limit
/// passes within the minute, a budget set for an API key, project or
/// organization has no reset, and the server that answers 401 may have been
/// given another provider's key.
fn error_code(info: &Value) -> Option<CodexErrorCode> {
    match info.as_str()? {
        "usageLimitExceeded" | "usage_limit_exceeded" => Some(CodexErrorCode::UsageLimit),
        "serverOverloaded"
        | "server_overloaded"
        | "flexUnavailable"
        | "flex_unavailable"
        | "policyCapacityUnavailable"
        | "policy_capacity_unavailable" => Some(CodexErrorCode::Overloaded),
        "unauthorized" => Some(CodexErrorCode::Unauthorized),
        _ => None,
    }
}
