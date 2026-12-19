//! Browser and mobile replies for daemon command runs.

use cagents_mobile_api::{Error, ErrorCode, ServerLine};

use crate::{commands::RunOutcome, model::TerminalId};

/// Translate a run after the host resolves its conversation. A pending
/// confirmation can be reported immediately. Other outcomes wait for the
/// conversation to bind so a reply always points to the conversation UUID.
pub fn run_reply(
    id: u64,
    outcome: &RunOutcome,
    conversation: Option<TerminalId>,
) -> Option<ServerLine> {
    match outcome {
        RunOutcome::AwaitingConfirmation(_) => Some(ServerLine::Error {
            id: Some(id),
            error: Error {
                code: ErrorCode::ConfirmationRequired,
                message: "Approve this command in cagents to start it.".into(),
                open_url: None,
            },
        }),
        RunOutcome::AlreadyRunning(_) => Some(ServerLine::Error {
            id: Some(id),
            error: Error {
                code: ErrorCode::AlreadyRunning,
                message: "The command is already running.".into(),
                open_url: Some(format!("cagents://conversation/{}", conversation?)),
            },
        }),
        RunOutcome::Started(_) | RunOutcome::Replayed(_) | RunOutcome::ContinuedInBackground(_) => {
            Some(ServerLine::Ok {
                id,
                page: None,
                commands: None,
                session: Some(conversation?.to_string()),
                start: None,
                worktree: None,
                channel: None,
                agent: None,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        agent_execution::{Origin, State},
        commands::{CommandRun, RunSummary, Session},
        model::{AgentId, RunId},
    };
    use serde_json::json;
    use uuid::Uuid;

    #[test]
    fn browser_run_replies_use_the_conversation_and_surface_pending_consent() {
        let summary = RunSummary {
            id: RunId::new(),
            agent: AgentId::new(),
            provenance: CommandRun {
                command: Uuid::new_v4(),
                revision: 1,
                hook: None,
                cause_chain: Default::default(),
            },
            origin: Origin::Browser,
            subject: None,
            input: None,
            project: "/checkout".into(),
            session: Session::Foreground,
            routing: None,
            accepted_ms: 1,
            state: State::Accepted,
        };
        let session = TerminalId::new();
        let pending = RunOutcome::AwaitingConfirmation(summary.clone());
        assert!(matches!(
            run_reply(1, &pending, None),
            Some(ServerLine::Error { id: Some(1), error })
                if error.code == ErrorCode::ConfirmationRequired
        ));
        for outcome in [
            RunOutcome::Started(summary.clone()),
            RunOutcome::Replayed(summary.clone()),
            RunOutcome::ContinuedInBackground(summary.clone()),
        ] {
            assert!(run_reply(2, &outcome, None).is_none());
            let reply = run_reply(2, &outcome, Some(session)).unwrap();
            assert_eq!(
                serde_json::to_value(reply).unwrap(),
                json!({"type":"ok","id":2,"session":session.to_string()})
            );
        }
        let duplicate = RunOutcome::AlreadyRunning(summary);
        assert!(matches!(
            run_reply(3, &duplicate, Some(session)),
            Some(ServerLine::Error { id: Some(3), error })
                if error.code == ErrorCode::AlreadyRunning
                    && error.open_url == Some(format!("cagents://conversation/{session}"))
        ));
    }
}
