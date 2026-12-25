//! Present daemon request failures in the person's terms, keeping transport
//! and store vocabulary beneath them.
use super::{Raised, TransientNotice};
use crate::{automations::Request, control::ControlError, terminal_ipc::ProtocolErrorCode};

#[derive(Clone, Copy, Debug)]
pub(super) enum Activity {
    ViewAutomations,
    ChangeAutomations,
    ViewApprovals,
    DecideApproval,
    ViewLifecycle,
    /// Running an automation now, or cancelling its run.
    RunAutomations,
    ViewWork,
    PinWork,
    MergePullRequest,
    ViewCandidates,
    /// Sending feedback, dismissing, promoting, or opening a candidate's
    /// channel.
    ChangeCandidates,
    /// Marking work for the steward queue, moving it there or taking it off.
    ChangeStewardQueue,
    /// Taking over or returning an agent's browser page, or opening its
    /// page's popup beside it.
    ControlBrowser,
    /// Removing the name an agent gave a pane or channel.
    RemoveAgentNames,
    /// Continuing a chat its account stopped on another account.
    MoveChat,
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
            | Request::Propose { .. }
            | Request::SetSessionPrompts { .. } => Self::ChangeAutomations,
            Request::RunNow { .. } | Request::Cancel { .. } => Self::RunAutomations,
        }
    }

    fn verb(self) -> &'static str {
        match self {
            Self::ViewAutomations => "view automations",
            Self::ChangeAutomations => "change automations",
            Self::ViewApprovals => "view automation requests",
            Self::DecideApproval => "approve or decline automation requests",
            Self::ViewLifecycle => "view this automation's history",
            Self::RunAutomations => "run or cancel automations",
            Self::ViewWork => "view Work",
            Self::PinWork => "change Work",
            Self::MergePullRequest => "merge this pull request",
            Self::ViewCandidates => "view candidates",
            Self::ChangeCandidates => "change candidates",
            Self::ChangeStewardQueue => "change the steward queue",
            Self::ControlBrowser => "control agents' browser pages",
            Self::RemoveAgentNames => "remove the agent's name",
            Self::MoveChat => "continue this chat on another account",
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
    /// may not do, and a sentence the daemon or this computer wrote for the
    /// person (see [`curated`]) leads as it is. Everything else, from a lost
    /// connection to a store error the daemon passed on as an invalid
    /// request, says what didn't happen and keeps the raw report beneath it.
    pub(super) fn control(error: ControlError, activity: Activity, scoped: bool) -> Self {
        if let ControlError::ReceiptUnread(cause) = &error {
            return Self {
                message: error.to_string(),
                details: Some(cause.reason()),
            };
        }
        if let Some(refusal) = Self::permission_denied(&error, activity, scoped) {
            return refusal;
        }
        if let Some(sentence) = curated(&error) {
            return Self {
                message: sentence.to_owned(),
                details: None,
            };
        }
        // The daemon's own words, without the transport's framing, which
        // would read as the report's first words beneath the sentence.
        Self::of(activity, error.reason())
    }

    /// `activity` didn't happen, for the reason `cause` gives in its
    /// component's own words, which stay beneath.
    pub(super) fn of(activity: Activity, cause: impl std::fmt::Display) -> Self {
        let notice = TransientNotice::failure(Raised::Background, activity.failure(), cause);
        Self {
            message: notice.message,
            details: notice.details,
        }
    }

    /// What this failure adds beneath a caller's own headline, which
    /// already says what didn't happen: the raw report, or guidance the
    /// daemon wrote, when it keeps one, or else its sentence, which then says
    /// all there is.
    pub(super) fn cause(&self) -> &str {
        self.details.as_deref().unwrap_or(&self.message)
    }

    /// The failure as one block of text, for a surface that holds a single
    /// message: its sentence on the first line and any report on the lines
    /// beneath, which `design::failure` draws as a caption under it.
    pub(super) fn into_text(self) -> String {
        match self.details {
            Some(details) => format!("{}\n{details}", self.message),
            None => self.message,
        }
    }

    pub(super) fn remote(activity: Activity) -> String {
        activity.refusal(true, true)
    }

    pub(super) fn into_notice(self, raised: Raised) -> TransientNotice {
        let notice = TransientNotice::error(raised, self.message);
        match self.details {
            Some(details) => notice.with_details(details),
            None => notice,
        }
    }
}

/// [`Failure::control`] for a surface that holds a single message, as
/// [`Failure::into_text`] tells it: the failure's sentence first, and beneath
/// it the raw report, or guidance the daemon wrote for the person in a reply
/// that can't be told from a store error. A permission refusal says all the
/// person needs, so it stands alone.
pub(super) fn message(error: ControlError, activity: Activity, scoped: bool) -> String {
    match Failure::permission_denied(&error, activity, scoped) {
        Some(refusal) => refusal.message,
        None => Failure::control(error, activity, scoped).into_text(),
    }
}

/// The sentence `error` carries that was written for the person, if it
/// carries one: a refusal before the daemon did anything, the concurrency
/// limit, a busy store, an update under way, or this computer's or the
/// device's reason for refusing access. The daemon also passes store, I/O and
/// parse errors—and agent-voiced browser refusals—on as invalid requests, so
/// other remote messages stay beneath the failure's sentence.
fn curated(error: &ControlError) -> Option<&str> {
    match error {
        ControlError::Remote {
            code,
            message,
            retryable,
        } => (crate::control::written_for_a_person(*code, message, *retryable)
            || *code == ProtocolErrorCode::StoreBusy
            || message.starts_with(UPDATE_IN_PROGRESS))
        .then_some(message.as_str()),
        ControlError::DeviceAccess(reason) => Some(reason),
        _ => None,
    }
}

/// How the daemon begins its refusal of a request an update holds back.
const UPDATE_IN_PROGRESS: &str = "An update is in progress.";

impl std::fmt::Display for Failure {
    /// The failure's sentence: the raw report is never part of its text.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl From<&str> for Failure {
    fn from(message: &str) -> Self {
        message.to_owned().into()
    }
}

impl From<String> for Failure {
    /// A failure already told, such as a connection's refusal: a sentence,
    /// with any report beneath it as [`Failure::into_text`] keeps one.
    fn from(text: String) -> Self {
        match crate::design::failure_parts(&text) {
            (_, None) => Self {
                message: text,
                details: None,
            },
            (message, Some(details)) => Self {
                message: message.to_owned(),
                details: Some(details.to_owned()),
            },
        }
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
            // Written for the person: the update ends, and the retry works.
            error @ crate::terminal::HostedTerminalStartError::UpdateInProgress(_) => {
                error.to_string()
            }
            error => Failure::of(activity, error).into_text(),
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
            assert_eq!(message(refused(), activity, true), expected);
            let failure = Failure::control(refused(), activity, true);
            assert_eq!(failure.message, expected);
            assert!(!failure.message.contains("PermissionDenied"));
            assert!(!failure.message.contains("Invalid agent session authority"));
            let notice = failure.into_notice(Raised::Asked);
            assert_eq!(notice.message, expected);
            assert!(
                notice
                    .details
                    .unwrap()
                    .contains("Invalid agent session authority")
            );
        }
    }

    /// Only the read of its receipt was refused, not the decision.
    #[test]
    fn a_decision_that_was_saved_is_not_said_to_have_failed() {
        let error = ControlError::ReceiptUnread(Box::new(refused()));
        assert_eq!(
            message(error, Activity::DecideApproval, true),
            "Your decision was saved, but its receipt couldn't be read.\n\
             Invalid agent session authority"
        );
    }

    #[test]
    fn user_windows_do_not_claim_an_agent_session() {
        let ordinary = Failure::control(refused(), Activity::PinWork, false);
        assert_eq!(
            ordinary.message,
            "Couldn't pin this card: this window isn't allowed to change Work."
        );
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
            // The daemon's words, not the transport's "daemon rejected the
            // request (…)" framing around them.
            let raw = internal().reason();
            let failure = Failure::control(internal(), activity, false);
            assert_eq!(failure.message, expected);
            assert_eq!(failure.details.as_deref(), Some(raw.as_str()));
            // Beneath a caller's headline only the report adds anything; a
            // surface holding one message keeps it beneath the sentence.
            assert_eq!(failure.cause(), raw);
            assert_eq!(
                message(internal(), activity, false),
                format!("{expected}\n{raw}")
            );

            let closed = Failure::control(ControlError::ConnectionClosed, activity, false);
            assert_eq!(closed.message, expected);
            let details = closed.details.unwrap();
            // The advice the ui-kit drops where a surface retries itself.
            assert!(details.starts_with(&format!("{}\n", crate::design::RECONNECT_ADVICE)));
            assert!(details.ends_with(&ControlError::ConnectionClosed.to_string()));
        }
    }

    #[test]
    fn sentences_written_for_the_person_lead_for_every_activity() {
        let store_busy = "This candidate is opening a channel or delivering feedback. Try again.";
        for activity in [
            Activity::ViewWork,
            Activity::PinWork,
            Activity::ViewApprovals,
            Activity::ChangeCandidates,
        ] {
            for (error, expected) in [
                (
                    ControlError::Remote {
                        code: ProtocolErrorCode::DaemonBusy,
                        message: crate::terminal_ipc::DAEMON_BUSY.into(),
                        retryable: true,
                    },
                    crate::terminal_ipc::DAEMON_BUSY,
                ),
                (
                    ControlError::Remote {
                        code: ProtocolErrorCode::StoreBusy,
                        message: store_busy.into(),
                        retryable: true,
                    },
                    store_busy,
                ),
                (
                    ControlError::DeviceAccess("The device has not approved this computer.".into()),
                    "The device has not approved this computer.",
                ),
            ] {
                let failure = Failure::control(error, activity, false);
                assert_eq!(failure.message, expected);
                assert!(failure.details.is_none());
                assert_eq!(failure.cause(), expected);
            }
        }
    }

    /// The daemon passes store, I/O and parse errors on as invalid requests,
    /// so an invalid request's text is a report, not a headline.
    #[test]
    fn a_store_error_passed_on_as_an_invalid_request_stays_beneath() {
        let store = "database is locked: SQLITE_BUSY (code 5)";
        let error = || ControlError::Remote {
            code: ProtocolErrorCode::InvalidRequest,
            message: store.into(),
            retryable: false,
        };
        let failure = Failure::control(error(), Activity::ChangeAutomations, true);
        assert_eq!(failure.message, "Couldn't change automations.");
        assert!(failure.details.as_deref().unwrap().contains(store));
        assert_eq!(failure.to_string(), "Couldn't change automations.");
        let text = message(error(), Activity::ViewCandidates, false);
        assert_eq!(
            crate::design::failure_parts(&text),
            ("Couldn't view candidates.", Some(store))
        );
    }

    /// The daemon also refuses automation changes as invalid requests in
    /// sentences written for the person. They can't lead, since a store error
    /// arrives the same way, but a one-message surface still shows them.
    #[test]
    fn guidance_the_daemon_wrote_stays_visible_beneath_the_sentence() {
        let guidance = crate::automations::CONFIRM_ENABLING;
        let text = message(
            ControlError::Remote {
                code: ProtocolErrorCode::InvalidRequest,
                message: guidance.into(),
                retryable: false,
            },
            Activity::ChangeAutomations,
            false,
        );
        let (sentence, report) = crate::design::failure_parts(&text);
        assert_eq!(sentence, "Couldn't change automations.");
        assert_eq!(report, Some(guidance));
        assert!(crate::design::failure_cause(&text).contains(guidance));
    }

    /// Agent-browser refusals are written for an agent (or translated by
    /// `blocked_popup_notice` from `failure.cause()`), so they never become a
    /// person-facing headline for any activity.
    #[test]
    fn agent_browser_refusals_do_not_lead_as_person_headlines() {
        use crate::browser_agent::refusals;

        let samples = [
            format!(
                "{}{}",
                refusals::LIMIT,
                "this session already has 8 browser panes open"
            ),
            refusals::SESSION_CLOSED.to_owned(),
            format!(
                "{}, so a browser pane has nowhere to open beside it",
                refusals::NO_SESSION_PANE
            ),
            format!("{}123: it closed", refusals::UNKNOWN),
            format!("{}123; it is no longer open", refusals::CLOSED_BY_PERSON),
        ];
        for (activity, expected) in [
            (Activity::ViewWork, "Couldn't view Work."),
            (Activity::ChangeAutomations, "Couldn't change automations."),
            (Activity::ViewCandidates, "Couldn't view candidates."),
            (
                Activity::ControlBrowser,
                "Couldn't control agents' browser pages.",
            ),
        ] {
            for refusal in &samples {
                let failure = Failure::control(
                    ControlError::Remote {
                        code: ProtocolErrorCode::InvalidRequest,
                        message: refusal.clone(),
                        retryable: false,
                    },
                    activity,
                    false,
                );
                assert_eq!(failure.message, expected);
                assert_eq!(failure.details.as_deref(), Some(refusal.as_str()));
                assert_eq!(failure.cause(), refusal.as_str());
            }
        }
    }
}
