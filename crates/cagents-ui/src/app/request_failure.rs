//! Present permission refusals without exposing transport vocabulary.
use super::TransientNotice;
use crate::{automations::Request, control::ControlError, terminal_ipc::ProtocolErrorCode};

#[derive(Clone, Copy, Debug)]
pub(super) enum Activity {
    ViewAutomations,
    ChangeAutomations,
    ViewApprovals,
    DecideApproval,
    ViewLifecycle,
    ViewWork,
    PinWork,
    ViewCandidates,
    /// Sending feedback, dismissing, promoting, or opening a candidate's
    /// channel.
    ChangeCandidates,
    /// Taking over or returning an agent's browser page, or opening its
    /// page's popup beside it.
    ControlBrowser,
    /// Removing the name an agent gave a pane or channel.
    RemoveAgentNames,
    ViewCommands,
    ChangeCommands,
    RunCommands,
}

impl Activity {
    pub(super) fn command(request: &crate::commands::Request) -> Self {
        use crate::commands::Request;
        match request {
            Request::Run(_) | Request::ConfirmRun { .. } => Self::RunCommands,
            Request::Create { .. }
            | Request::Edit { .. }
            | Request::Remove { .. }
            | Request::ResolveProposal { .. } => Self::ChangeCommands,
            Request::List { .. }
            | Request::Show { .. }
            | Request::History { .. }
            | Request::Proposals { .. }
            | Request::Proposal { .. }
            | Request::ShowRun { .. }
            | Request::Find { .. }
            | Request::PendingRunConfirmations { .. } => Self::ViewCommands,
        }
    }

    pub(super) fn automation(request: &Request) -> Self {
        match request {
            Request::List { .. }
            | Request::Show { .. }
            | Request::History { .. }
            | Request::ShowFiring { .. }
            | Request::ShowRun { .. }
            | Request::PromptAnswering
            | Request::PromptDecisions { .. } => Self::ViewAutomations,
            Request::Proposal { .. } | Request::PendingProposals { .. } => Self::ViewApprovals,
            Request::ResolveProposal { .. } => Self::DecideApproval,
            Request::Audit { .. } => Self::ViewLifecycle,
            Request::Create { .. }
            | Request::Edit { .. }
            | Request::SetEnabled { .. }
            | Request::Remove { .. }
            | Request::RunNow { .. }
            | Request::Cancel { .. }
            | Request::Propose { .. }
            | Request::SetSessionPrompts { .. } => Self::ChangeAutomations,
        }
    }

    fn verb(self) -> &'static str {
        match self {
            Self::ViewAutomations => "view automations",
            Self::ChangeAutomations => "change automations",
            Self::ViewApprovals => "view automation requests",
            Self::DecideApproval => "approve or decline automation requests",
            Self::ViewLifecycle => "view this automation's history",
            Self::ViewWork => "view Work",
            Self::PinWork => "change Work",
            Self::ViewCandidates => "view candidates",
            Self::ChangeCandidates => "change candidates",
            Self::ControlBrowser => "hand over browser pages",
            Self::RemoveAgentNames => "remove names agents gave",
            Self::ViewCommands => "view saved commands",
            Self::ChangeCommands => "change saved commands",
            Self::RunCommands => "run saved commands",
        }
    }

    /// What didn't happen, for a failure other than a refusal.
    fn failure(self) -> String {
        match self {
            Self::PinWork => "Couldn't pin this card.".to_owned(),
            _ => format!("Couldn't {}.", self.verb()),
        }
    }

    fn refusal(self, scoped: bool, remote: bool) -> String {
        let subject = if scoped {
            "this window's agent session"
        } else {
            "this window"
        };
        let reason = if remote {
            format!("{subject} can't {} on another device", self.verb())
        } else {
            format!("{subject} isn't allowed to {}", self.verb())
        };
        match self {
            Self::PinWork => format!("Couldn't pin this card: {reason}."),
            _ => {
                let mut message = reason;
                message.replace_range(..1, "T");
                message.push('.');
                message
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    pub(super) message: String,
    pub(super) details: Option<String>,
}

impl Failure {
    pub(super) fn permission_denied(
        error: &ControlError,
        activity: Activity,
        scoped: bool,
    ) -> Option<Self> {
        matches!(
            error,
            ControlError::Remote {
                code: ProtocolErrorCode::PermissionDenied,
                ..
            }
        )
        .then(|| Self {
            message: activity.refusal(scoped, false),
            details: Some(error.to_string()),
        })
    }

    /// A failure of `activity`. A permission refusal says what this window
    /// may not do; any other answer the daemon gave in its own words leads
    /// as it is, since the daemon writes those for the person. Everything
    /// else, from a lost connection to an internal error, says what didn't
    /// happen and keeps the raw report beneath it.
    pub(super) fn control(error: ControlError, activity: Activity, scoped: bool) -> Self {
        if let Some(refusal) = Self::permission_denied(&error, activity, scoped) {
            return refusal;
        }
        match error {
            ControlError::Remote { code, .. } if code != ProtocolErrorCode::Internal => Self {
                message: error.reason(),
                details: None,
            },
            error => {
                let notice = TransientNotice::failure(activity.failure(), error);
                Self {
                    message: notice.message,
                    details: notice.details,
                }
            }
        }
    }

    pub(super) fn remote(activity: Activity) -> String {
        activity.refusal(true, true)
    }

    pub(super) fn into_notice(self) -> TransientNotice {
        let notice = TransientNotice::error(self.message);
        match self.details {
            Some(details) => notice.with_details(details),
            None => notice,
        }
    }
}

/// [`Failure::control`] for a surface that shows one block of text: the
/// failure's own sentence first, its raw report on the line beneath. A
/// permission refusal says all the person needs, so it stands alone.
pub(super) fn message(error: ControlError, activity: Activity, scoped: bool) -> String {
    if let Some(refusal) = Failure::permission_denied(&error, activity, scoped) {
        return refusal.message;
    }
    let failure = Failure::control(error, activity, scoped);
    match failure.details {
        Some(details) => format!("{}\n{details}", failure.message),
        None => failure.message,
    }
}

/// A User connection to the daemon, started if need be, on the connection
/// whose handshake proved it ready. Only a remote device's daemon, which
/// readiness doesn't prove, is reached by a connection that fails in the
/// words of `activity`.
pub(super) fn connect_ready(activity: Activity) -> Result<crate::control::ControlClient, String> {
    crate::terminal::connect_ready_daemon()
        .map(|ready| ready.client)
        .map_err(|error| match error {
            crate::terminal::HostedTerminalStartError::Connect(error) => {
                message(error, activity, false)
            }
            error => error.to_string(),
        })
}

/// Readiness hands its connection to the request (#3127), so on the wire a
/// readiness handshake and a direct connection look alike. Authority
/// fixtures tell them apart with the daemon gone while this fence is held:
/// only readiness would start a daemon, and the fence refuses that start
/// with [`update_refusal`] before any daemon binary is looked for.
#[cfg(test)]
pub(super) fn hold_launch_fence() -> crate::instance::UiUpdateGuard {
    crate::instance::UiUpdateGuard::acquire().unwrap()
}

/// What a task that tried to start an absent daemon under
/// [`hold_launch_fence`] reports.
#[cfg(test)]
pub(super) fn update_refusal() -> String {
    crate::terminal::HostedTerminalStartError::UpdateInProgress(crate::instance::UpdateInProgress)
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused() -> ControlError {
        ControlError::Remote {
            code: ProtocolErrorCode::PermissionDenied,
            message: "Invalid agent session authority".into(),
            retryable: false,
        }
    }

    #[test]
    fn permission_refusals_explain_each_task_and_keep_raw_diagnostics_in_details() {
        for (activity, expected) in [
            (
                Activity::ViewAutomations,
                "This window's agent session isn't allowed to view automations.",
            ),
            (
                Activity::ChangeAutomations,
                "This window's agent session isn't allowed to change automations.",
            ),
            (
                Activity::ViewApprovals,
                "This window's agent session isn't allowed to view automation requests.",
            ),
            (
                Activity::DecideApproval,
                "This window's agent session isn't allowed to approve or decline automation requests.",
            ),
            (
                Activity::ViewLifecycle,
                "This window's agent session isn't allowed to view this automation's history.",
            ),
            (
                Activity::PinWork,
                "Couldn't pin this card: this window's agent session isn't allowed to change Work.",
            ),
        ] {
            let failure = Failure::control(refused(), activity, true);
            assert_eq!(failure.message, expected);
            assert!(!failure.message.contains("PermissionDenied"));
            assert!(!failure.message.contains("Invalid agent session authority"));
            let notice = failure.into_notice();
            assert_eq!(notice.message, expected);
            assert!(
                notice
                    .details
                    .unwrap()
                    .contains("Invalid agent session authority")
            );
        }
    }

    #[test]
    fn other_failures_keep_their_format_and_user_windows_do_not_claim_an_agent_session() {
        let ordinary = Failure::control(refused(), Activity::PinWork, false);
        assert_eq!(
            ordinary.message,
            "Couldn't pin this card: this window isn't allowed to change Work."
        );
        let failure = Failure::control(
            ControlError::Remote {
                code: ProtocolErrorCode::InvalidRequest,
                message: "The definition changed; refresh before saving".into(),
                retryable: false,
            },
            Activity::ChangeAutomations,
            true,
        );
        assert_eq!(
            failure.message,
            "The definition changed; refresh before saving"
        );
        assert!(failure.details.is_none());
        let history = Failure::control(
            ControlError::Remote {
                code: ProtocolErrorCode::InvalidRequest,
                message: "This automation is no longer available".into(),
                retryable: false,
            },
            Activity::ViewLifecycle,
            true,
        );
        assert_eq!(history.message, "This automation is no longer available");
        assert!(history.details.is_none());
    }

    #[test]
    fn other_failures_say_what_did_not_happen_and_keep_the_raw_report_beneath() {
        for (activity, expected) in [
            (Activity::ViewWork, "Couldn't view Work."),
            (Activity::PinWork, "Couldn't pin this card."),
            (
                Activity::ViewApprovals,
                "Couldn't view automation requests.",
            ),
            (
                Activity::DecideApproval,
                "Couldn't approve or decline automation requests.",
            ),
            (Activity::ViewAutomations, "Couldn't view automations."),
        ] {
            let internal = || ControlError::Remote {
                code: ProtocolErrorCode::Internal,
                message: "store read failed: EIO".into(),
                retryable: false,
            };
            let raw = internal().to_string();
            let failure = Failure::control(internal(), activity, false);
            assert_eq!(failure.message, expected);
            assert_eq!(failure.details.as_deref(), Some(raw.as_str()));
            assert_eq!(
                message(internal(), activity, false),
                format!("{expected}\n{raw}")
            );

            let closed = Failure::control(ControlError::ConnectionClosed, activity, false);
            assert_eq!(closed.message, expected);
            let details = closed.details.unwrap();
            assert!(details.starts_with("Try again once cagents reconnects.\n"));
            assert!(details.ends_with(&ControlError::ConnectionClosed.to_string()));
        }
    }

    #[test]
    fn the_daemons_own_sentence_leads_for_every_activity() {
        for activity in [
            Activity::ViewWork,
            Activity::PinWork,
            Activity::ViewApprovals,
        ] {
            let failure = Failure::control(
                ControlError::Remote {
                    code: ProtocolErrorCode::InvalidRequest,
                    message: "No card on the board is named Parser".into(),
                    retryable: false,
                },
                activity,
                false,
            );
            assert_eq!(failure.message, "No card on the board is named Parser");
            assert!(failure.details.is_none());
        }
    }
}
