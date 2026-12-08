use super::*;
use cagents::permission_review::{Decision, Request, Response, Status};

pub(super) fn execute(command: PermissionReviewerCommand) -> Result<CommandOutput, AppError> {
    let (name, operation) = match command {
        PermissionReviewerCommand::Status => ("permission_reviewer.status", Request::Status),
        PermissionReviewerCommand::Enable => (
            "permission_reviewer.enable",
            Request::SetEnabled { enabled: true },
        ),
        PermissionReviewerCommand::Disable => (
            "permission_reviewer.disable",
            Request::SetEnabled { enabled: false },
        ),
        PermissionReviewerCommand::Session { session, state } => (
            "permission_reviewer.session",
            Request::SetSession {
                session,
                enabled: state == "on",
            },
        ),
        PermissionReviewerCommand::Configure {
            provider,
            reuse_minutes,
        } => {
            let current = status(request(Request::Status)?)?;
            (
                "permission_reviewer.configure",
                Request::Configure {
                    provider: provider.unwrap_or(current.provider),
                    ttl_ms: reuse_minutes.map_or(current.ttl_ms, |minutes| minutes * 60_000),
                },
            )
        }
        PermissionReviewerCommand::History { session, limit } => {
            let Response::History(decisions) = request(Request::History {
                session,
                limit: limit as usize,
            })?
            else {
                return Err(unexpected());
            };
            let human = if decisions.is_empty() {
                "No decisions yet".into()
            } else {
                decisions
                    .iter()
                    .map(describe)
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            return Ok(CommandOutput {
                command: "permission_reviewer.history",
                data: serde_json::to_value(&decisions).map_err(encoding)?,
                human,
            });
        }
    };
    let status = status(request(operation)?)?;
    Ok(CommandOutput {
        command: name,
        data: serde_json::to_value(&status).map_err(encoding)?,
        human: summary(&status),
    })
}

fn request(operation: Request) -> Result<Response, AppError> {
    control_daemon_client()?
        .permission_reviewer(Authority::from_environment(), operation)
        .map_err(protocol_error)
}

fn status(response: Response) -> Result<Status, AppError> {
    match response {
        Response::Status(status) => Ok(status),
        Response::History(_) => Err(unexpected()),
    }
}

fn unexpected() -> AppError {
    AppError::new("protocol", "Unexpected reply from the daemon")
}

fn encoding(error: serde_json::Error) -> AppError {
    AppError::new("encoding", error)
}

fn summary(status: &Status) -> String {
    let mut lines = vec![format!(
        "Permission reviewer: {} ({}, a reviewer session is reused for {} min after its last decision)",
        if status.enabled { "on" } else { "off" },
        status.provider.label(),
        status.ttl_ms / 60_000,
    )];
    if !status.disabled_sessions.is_empty() {
        lines.push(format!(
            "Off for: {}",
            status
                .disabled_sessions
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if !status.recent.is_empty() {
        lines.push("Latest decisions:".into());
        lines.extend(
            status
                .recent
                .iter()
                .map(|decision| format!("  {}", describe(decision))),
        );
    }
    lines.join("\n")
}

fn describe(decision: &Decision) -> String {
    let mut line = format!(
        "{} {} {}: {}",
        decision.session,
        decision.outcome.label(),
        decision.asked(),
        decision.reason
    );
    if let Some(action) = &decision.action {
        line.push_str(&format!(" [{action}]"));
    }
    line
}
