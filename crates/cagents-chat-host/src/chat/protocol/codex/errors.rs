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
    match error_code(&error["codexErrorInfo"]) {
        Some(code) if !text.starts_with(NOT_INCLUDED) => codex_error_report(code, text),
        _ => text,
    }
}

/// What `codexErrorInfo` says for certain. A rate limit passes by itself
/// within the minute, unlike an account's, and a lost connection has no one
/// cause, so neither is told by its code.
fn error_code(info: &Value) -> Option<CodexErrorCode> {
    let Some(name) = info.as_str() else {
        return [
            "httpConnectionFailed",
            "responseStreamConnectionFailed",
            "responseStreamDisconnected",
            "responseTooManyFailedAttempts",
        ]
        .into_iter()
        .any(|failure| info[failure]["httpStatusCode"] == 401)
        .then_some(CodexErrorCode::RequestUnauthorized);
    };
    match name {
        "usageLimitExceeded"
        | "apiKeySpendLimitExceeded"
        | "projectSpendLimitExceeded"
        | "organizationSpendLimitExceeded" => Some(CodexErrorCode::UsageLimit),
        "serverOverloaded" | "flexUnavailable" | "policyCapacityUnavailable" => {
            Some(CodexErrorCode::Overloaded)
        }
        "unauthorized" => Some(CodexErrorCode::Unauthorized),
        _ => None,
    }
}
