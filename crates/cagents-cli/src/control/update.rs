//! `cagents update`.

use super::*;
use cagents::update::{UpdateError, UpdateJob, direct};

impl From<UpdateError> for AppError {
    fn from(error: UpdateError) -> Self {
        Self::new("update", error)
    }
}

pub(super) fn execute(version: Option<String>) -> Result<CommandOutput, AppError> {
    let hosted = std::env::var_os(cagents::agent_execution::AUTHORITY_ENV).is_some();
    let named = version.is_some();
    let finished = direct::run(|| {
        if hosted {
            start_in_service(version)
        } else {
            Ok(direct::start(version.as_deref())?)
        }
    })?;
    Ok(output(finished, named))
}

/// What a chat or terminal runs carries its session's authority, which must
/// not reach an installer. The background service starts the update for it,
/// and refuses an agent whose approvals are limited.
fn start_in_service(version: Option<String>) -> Result<Option<UpdateJob>, AppError> {
    let context = ServiceRequestContext::capture();
    let mut client = context.connect()?;
    if context.scoped() {
        client
            .authenticate(context.authority)
            .map_err(protocol_error)?;
    }
    let answer = client
        .start_update(version)
        .map_err(protocol_error)?
        .ok_or_else(|| {
            AppError::new(
                "unsupported",
                "The running background service is older than this command. Update cagents from its window, or from a terminal outside cagents",
            )
        })?;
    Ok(answer.started()?)
}

fn output(finished: Option<UpdateJob>, named: bool) -> CommandOutput {
    let (version, updated, human) = match finished {
        Some(job) => (job.version, true, job.message),
        None => {
            let version = cagents::version().to_owned();
            let human = if named {
                format!("cagents {version} is already installed")
            } else {
                format!("cagents {version} is the newest version")
            };
            (version, false, human)
        }
    };
    CommandOutput {
        command: "update",
        data: json!({ "version": version, "updated": updated }),
        human,
    }
}
