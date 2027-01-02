use std::{
    io::Read,
    time::{Duration, Instant},
};

use crate::terminal_ipc::{
    ProtocolErrorCode, ServerEnvelope, ServerMessage,
    client_session::{DeadlineReader, DeadlineWriter},
    decoding_from,
    named::{
        Frame, NamedEnvelope, Operation, RecoverTerminal, TerminalRecoveryAttachment, read_response,
    },
    write_frame,
};

use super::{
    ControlClient, ControlError, IO_TIMEOUT, Signer, message_name, reply_error, sign_here,
    unwritten,
};

/// Longer than the daemon spends asking the accounts' CLIs, so its answer
/// about the ones that did list their models arrives.
const ACCOUNT_MODELS_TIMEOUT: Duration = Duration::from_secs(60);

/// The daemon answers this from what it already knows.
const SENT_BACK_TIMEOUT: Duration = Duration::from_secs(15);

/// Longer than the daemon waits for a paused conversation's provider to start.
const RESUME_CHAT_TIMEOUT: Duration = Duration::from_secs(90);

/// How long a conversation may take to go on under another account.
const CONTINUE_TIMEOUT: Duration = Duration::from_secs(3 * 60);
const END_CODEX_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Clone, Copy)]
struct RequestBudget {
    max_write_time: Option<Duration>,
    /// None is for as long as a person takes to approve it.
    reply: Option<Instant>,
}

impl ControlClient {
    #[cfg(feature = "ui")]
    pub fn device_routing_usage(
        &mut self,
        request: crate::terminal_ipc::named::RoutingUsage,
    ) -> Result<Option<String>, ControlError> {
        self.request_named_until(
            request,
            Instant::now() + crate::account::probe::ROUTING_TIMEOUT,
        )
    }

    /// Checks one of the device's accounts; see
    /// [`crate::terminal_ipc::named::AccountCheck`]. `Ok(None)` from a daemon
    /// that predates it.
    pub fn account_check(
        &mut self,
        request: crate::terminal_ipc::named::AccountCheck,
    ) -> Result<Option<crate::terminal_ipc::named::AccountChecked>, ControlError> {
        let deadline = Instant::now() + super::DEVICE_OPERATION_DEADLINE;
        Ok(self
            .request_named_until(request, deadline)?
            .map(|reply| reply.0))
    }

    /// Reads or changes whether a Codex account has settings of its own; see
    /// [`crate::terminal_ipc::named::AccountOwnSettings`]. `Ok(None)` from a
    /// daemon that predates it.
    pub fn account_own_settings(
        &mut self,
        request: crate::terminal_ipc::named::AccountOwnSettings,
    ) -> Result<Option<crate::account::home::OwnSettings>, ControlError> {
        self.request_named_until(request, Instant::now() + super::DEVICE_OPERATION_DEADLINE)
    }

    /// Reviews or deletes one worktree for the person; see
    /// [`crate::worktree_deletion`]. `Ok(None)` from a daemon that predates it.
    pub fn worktree_deletion(
        &mut self,
        request: crate::worktree_deletion::Request,
    ) -> Result<Option<crate::worktree_deletion::Reply>, ControlError> {
        self.request_named_until(request, Instant::now() + crate::worktree_deletion::DEADLINE)
    }

    /// One step of `crate::worktree_creation`, as a window's own requests
    /// carry it. `Ok(None)` from a daemon that predates it.
    pub fn worktree_creation(
        &mut self,
        request: String,
        timeout: Duration,
    ) -> Result<Option<String>, ControlError> {
        self.request_named_until(
            crate::terminal_ipc::named::WorktreeCreation(request),
            Instant::now() + timeout,
        )
    }

    /// Waits for files to change, as a window on another computer does; see
    /// [`crate::file_watch`]. `Ok(None)` from a daemon that predates it.
    #[cfg(any(test, feature = "test-support"))]
    pub fn watch_files(
        &mut self,
        request: String,
        timeout: Duration,
    ) -> Result<Option<String>, ControlError> {
        self.request_named_until(
            crate::terminal_ipc::named::WatchFiles(request),
            Instant::now() + timeout,
        )
    }

    /// Searches files, as a window on another computer does; see
    /// [`crate::file_search`]. `Ok(None)` from a daemon that predates it.
    #[cfg(any(test, feature = "test-support"))]
    pub fn search_files(
        &mut self,
        request: String,
        timeout: Duration,
    ) -> Result<Option<String>, ControlError> {
        self.request_named_until(
            crate::terminal_ipc::named::SearchFiles(request),
            Instant::now() + timeout,
        )
    }

    /// Reads or changes which projects chats on the daemon's computer trust,
    /// as a window on another computer does; see
    /// [`crate::device_service::project_trust`]. `Ok(None)` from a daemon that
    /// predates it.
    #[cfg(any(test, feature = "test-support"))]
    pub fn project_trust(
        &mut self,
        request: crate::device_service::project_trust::Request,
        timeout: Duration,
    ) -> Result<Option<crate::device_service::project_trust::Reply>, ControlError> {
        self.request_named_until(request, Instant::now() + timeout)
    }

    /// Reads or changes automatic finished-worktree deletion on the daemon's
    /// computer; see [`crate::device_service::worktree_cleanup`]. `Ok(None)`
    /// from a daemon that predates it.
    #[cfg(any(test, feature = "test-support"))]
    pub fn worktree_cleanup(
        &mut self,
        request: crate::device_service::worktree_cleanup::Request,
        timeout: Duration,
    ) -> Result<Option<crate::device_service::worktree_cleanup::Reply>, ControlError> {
        self.request_named_until(request, Instant::now() + timeout)
    }

    /// Reads or changes the other settings the daemon goes by, as a window on
    /// another computer does; see [`crate::device_service::daemon_settings`].
    /// `Ok(None)` from a daemon that predates it.
    #[cfg(any(test, feature = "test-support"))]
    pub fn daemon_settings(
        &mut self,
        request: crate::device_service::daemon_settings::Request,
        timeout: Duration,
    ) -> Result<Option<crate::device_service::daemon_settings::Reply>, ControlError> {
        self.request_named_until(request, Instant::now() + timeout)
    }

    /// Whether a landed worktree may be cleared with others. `Ok(None)` from
    /// a daemon that predates it.
    pub fn plan_worktree_clearing(
        &mut self,
        request: crate::work::PlanClearing,
        timeout: Duration,
    ) -> Result<Option<crate::work::ClearingPlan>, ControlError> {
        self.request_named_until(request, Instant::now() + timeout)
    }

    /// Whether a card's worktree is currently blocked from removal by hosted
    /// work or a running process, attributed to this connection's caller.
    /// `Ok(None)` from a daemon that predates it; `Ok(Some(None))` when
    /// nothing blocks removal.
    pub fn removal_blocker(
        &mut self,
        request: crate::work::RemovalBlocker,
        timeout: Duration,
    ) -> Result<Option<Option<String>>, ControlError> {
        self.request_named_until(request, Instant::now() + timeout)
    }

    /// Fetches the remotes of the project `scope` names so work that landed
    /// upstream counts as landed. `Ok(None)` from a daemon that predates it.
    pub fn work_fetch(
        &mut self,
        scope: crate::work::Scope,
        timeout: Duration,
    ) -> Result<Option<()>, ControlError> {
        self.request_named_until(
            crate::terminal_ipc::named::WorkFetch { scope },
            Instant::now() + timeout,
        )
    }

    /// Makes a removed worktree again. `Ok(None)` from a daemon that predates
    /// it.
    pub fn restore_worktree(
        &mut self,
        request: crate::work::Restore,
    ) -> Result<Option<crate::work::Restored>, ControlError> {
        self.request_named_until(request, Instant::now() + crate::worktree_deletion::DEADLINE)
    }

    /// Reads the models each of `accounts` can choose from now; see
    /// [`crate::terminal_ipc::named::AccountModels`]. `Ok(None)` from a
    /// daemon that predates it.
    pub fn account_models(
        &mut self,
        accounts: Vec<crate::account::AccountId>,
    ) -> Result<Option<crate::terminal_ipc::named::ListedModels>, ControlError> {
        self.request_named_until(
            crate::terminal_ipc::named::AccountModels { accounts },
            Instant::now() + ACCOUNT_MODELS_TIMEOUT,
        )?
        .map(|listed| {
            serde_json::from_str(&listed).map_err(|_| ControlError::UnexpectedMessage {
                expected: "account models",
                actual: "a list this version cannot read",
            })
        })
        .transpose()
    }

    /// Reads the non-secret model catalog across configured providers and
    /// accounts; see [`crate::terminal_ipc::named::ModelCatalog`]. `Ok(None)`
    /// from a daemon that predates it.
    pub fn model_catalog(
        &mut self,
        request: crate::terminal_ipc::named::ModelCatalog,
        deadline: Option<Instant>,
    ) -> Result<Option<crate::model_catalog::Report>, ControlError> {
        let timeout = if request.refresh {
            ACCOUNT_MODELS_TIMEOUT
        } else {
            super::IO_TIMEOUT
        };
        let deadline = deadline.unwrap_or_else(|| Instant::now() + timeout);
        Ok(self
            .request_named_until(request, deadline)?
            .map(|reply| reply.0))
    }

    /// Offers a device's daemon this computer's desktop for its notices; see
    /// [`crate::terminal_ipc::named::PresentNotices`]. `Ok(None)` from a
    /// daemon that predates it, which shows them on its own desktop.
    pub fn present_notices(
        &mut self,
        request: crate::terminal_ipc::named::PresentNotices,
    ) -> Result<Option<crate::terminal_ipc::named::PresentNoticesReply>, ControlError> {
        self.request_named_until(request, Instant::now() + super::IO_TIMEOUT)
    }

    /// Asks this computer's daemon to show a device's notices on this desktop;
    /// see [`crate::terminal_ipc::named::ShowDeviceNotices`]. `Ok(None)` from
    /// a daemon that predates it.
    pub fn show_device_notices(
        &mut self,
        request: crate::terminal_ipc::named::ShowDeviceNotices,
    ) -> Result<Option<crate::terminal_ipc::named::ShowDeviceNoticesReply>, ControlError> {
        // The daemon waits as long as a test notification for its desktop.
        self.request_named_until(
            request,
            Instant::now() + crate::notifications::TEST_TIMEOUT + super::IO_TIMEOUT,
        )
    }

    /// Whose windows are in use; see
    /// [`crate::terminal_ipc::named::AttendedSide`]. `None` also from a daemon
    /// that predates it, whose notices no other computer shows. `used` names
    /// the window someone came back to, and when they pressed something there.
    pub fn attended_side(
        &mut self,
        used: Option<(&str, Instant)>,
    ) -> Result<Option<crate::notifications::Side>, ControlError> {
        Ok(self
            .request_named_until(
                crate::terminal_ipc::named::AttendedSide {
                    used: used.map(|(window, at)| crate::terminal_ipc::named::WindowUsed {
                        window: window.into(),
                        ms_ago: u64::try_from(at.elapsed().as_millis()).unwrap_or(u64::MAX),
                    }),
                },
                Instant::now() + super::IO_TIMEOUT,
            )?
            .and_then(|reply| reply.side))
    }

    /// Removes the name an agent gave a pane or channel, as the person; see
    /// [`crate::terminal_ipc::named::RemoveAgentName`]. `Ok(None)` from a
    /// daemon that predates it.
    pub fn remove_agent_name(
        &mut self,
        target: crate::terminal_ipc::named::RemoveAgentName,
    ) -> Result<Option<crate::terminal_ipc::named::RemoveAgentNameReply>, ControlError> {
        self.request_named(target)
    }

    /// Names a project for every window, as the person; see
    /// [`crate::terminal_ipc::named::RenameProject`]. `Ok(None)` from a daemon
    /// that predates it.
    pub fn rename_project(
        &mut self,
        request: crate::terminal_ipc::named::RenameProject,
    ) -> Result<Option<crate::terminal_ipc::named::RenameProjectReply>, ControlError> {
        self.request_named(request)
    }

    /// The channel every window puts the panes it holds outside any channel
    /// into; see [`crate::terminal_ipc::named::CheckoutChannel`]. `Ok(None)`
    /// from a daemon that predates it.
    pub fn checkout_channel(
        &mut self,
        request: crate::terminal_ipc::named::CheckoutChannel,
    ) -> Result<Option<crate::terminal_ipc::named::CheckoutChannelReply>, ControlError> {
        self.request_named(request)
    }

    /// Reads what stopped agents left unfinished, or settles it as the
    /// person; see [`crate::chat::unfinished`]. `Ok(None)` from a daemon that
    /// predates it.
    pub fn chat_unfinished(
        &mut self,
        request: crate::chat::unfinished::Request,
    ) -> Result<Option<crate::chat::unfinished::Reply>, ControlError> {
        // A connection waiting for notifications reads without a deadline.
        self.stream
            .set_read_timeout(Some(super::io_timeout()))
            .map_err(ControlError::Configure)?;
        Ok(self
            .request_named(crate::terminal_ipc::named::ChatUnfinished(request))?
            .map(|reply| reply.0))
    }

    /// Reads what chats were last asked and last said, and when, as far as it
    /// changed; see [`crate::chat::latest`]. `Ok(None)` from a daemon that has
    /// no record of it.
    pub fn chat_latest(
        &mut self,
        request: crate::chat::latest::Request,
    ) -> Result<Option<crate::chat::latest::Reply>, ControlError> {
        // A connection waiting for notifications reads without a deadline.
        self.stream
            .set_read_timeout(Some(super::io_timeout()))
            .map_err(ControlError::Configure)?;
        Ok(self
            .request_named(crate::terminal_ipc::named::ChatLatest(request))?
            .and_then(|reply| reply.0))
    }

    /// Settles what the person saw stopped agents leave, as the person; see
    /// [`crate::chat::unfinished::Seen`]. A daemon that predates that settles
    /// whatever those chats have left by now. `Ok(None)` from one that settles
    /// nothing.
    pub fn settle_chats(
        &mut self,
        seen: Vec<crate::chat::unfinished::Seen>,
    ) -> Result<Option<crate::chat::unfinished::Reply>, ControlError> {
        // A connection waiting for notifications reads without a deadline.
        self.stream
            .set_read_timeout(Some(super::io_timeout()))
            .map_err(ControlError::Configure)?;
        let sessions = seen.iter().map(|seen| seen.session).collect();
        match self.request_named(crate::terminal_ipc::named::ChatSettle(seen))? {
            Some(reply) => Ok(Some(reply.0)),
            None => self.chat_unfinished(crate::chat::unfinished::Request::Settle(sessions)),
        }
    }

    /// What an in-progress daemon shutdown is currently waiting on, if
    /// anything. `Ok(None)` from a daemon that predates it.
    pub fn daemon_shutdown_waiting(&mut self) -> Result<Option<Option<String>>, ControlError> {
        Ok(self
            .request_named(crate::terminal_ipc::named::DaemonShutdownWaiting)?
            .map(|reply| reply.waiting))
    }

    /// Like [`Self::daemon_shutdown_waiting`], bounded by `deadline`.
    pub fn daemon_shutdown_waiting_before(
        &mut self,
        deadline: Instant,
    ) -> Result<Option<Option<String>>, ControlError> {
        Ok(self
            .request_named_until(crate::terminal_ipc::named::DaemonShutdownWaiting, deadline)?
            .map(|reply| reply.waiting))
    }

    /// The commands agents run in the background, which stopping the daemon
    /// would end; see [`crate::chat::running_commands`]. Empty from a daemon
    /// that predates it.
    pub fn chat_running_commands(
        &mut self,
    ) -> Result<Vec<crate::chat::running_commands::Running>, ControlError> {
        Ok(self
            .request_named(crate::terminal_ipc::named::ChatRunningCommands)?
            .map(|reply| reply.0)
            .unwrap_or_default())
    }

    /// What runs in each of `terminals`, by name; see
    /// [`crate::terminal::running`]. Empty from a daemon that predates it.
    pub fn terminals_running(
        &mut self,
        terminals: Vec<crate::model::TerminalId>,
        deadline: Instant,
    ) -> Result<Vec<crate::terminal::running::Running>, ControlError> {
        let asked = crate::terminal_ipc::named::TerminalsRunning { terminals };
        Ok(self
            .request_named_until(asked, deadline)?
            .map(|reply| reply.0)
            .unwrap_or_default())
    }

    /// What became of a message whose answer was lost, instead of sending it
    /// again; see [`crate::chat::sent`]. A daemon that predates the question
    /// cannot say.
    pub fn chat_sent(
        &mut self,
        question: crate::chat::sent::Question,
    ) -> Result<crate::chat::sent::Became, ControlError> {
        Ok(self
            .request_named(crate::terminal_ipc::named::ChatSent(question))?
            .map_or(crate::chat::sent::Became::Unknown, |reply| reply.0))
    }

    /// Arranges a pane, channel or project in every window; see
    /// [`crate::workspace_model::arrange`]. `Ok(None)` from a daemon that
    /// predates it.
    pub fn arrange(
        &mut self,
        arrangement: crate::workspace_model::arrange::Arrangement,
    ) -> Result<Option<crate::workspace_model::arrange::Arranged>, ControlError> {
        self.request_named(arrangement)
    }

    /// Asks what conversations a usage limit stopped wait for, and may change
    /// that; see [`crate::terminal_ipc::named::LimitWaits`]. `Ok(None)` from a
    /// daemon that has none go on by itself.
    pub fn limit_waits(
        &mut self,
        request: crate::terminal_ipc::named::LimitWaits,
    ) -> Result<Option<crate::terminal_ipc::named::LimitWaitsReply>, ControlError> {
        self.request_named(request)
    }

    /// Asks what others gave the agent of a chat that still waits, and may
    /// drop one of it; see [`crate::chat::waiting_work`]. `Ok(None)` from a
    /// daemon that predates the question.
    pub fn chat_waiting_work(
        &mut self,
        request: crate::chat::waiting_work::Request,
    ) -> Result<Option<Vec<crate::chat::waiting_work::Entry>>, ControlError> {
        Ok(self
            .request_named(crate::terminal_ipc::named::ChatWaitingWork(request))?
            .map(|reply| reply.0))
    }

    /// Asks the daemon to choose and reserve the account a native chat about
    /// to start runs on; see [`crate::terminal_ipc::named::ChatAccountRoute`].
    /// `Ok(None)` from a daemon that predates the route, whose caller starts
    /// on the account it would have used without it.
    pub fn chat_account_route(
        &mut self,
        request: crate::terminal_ipc::named::ChatAccountRoute,
    ) -> Result<Option<crate::terminal_ipc::named::ChatAccountRouteReply>, ControlError> {
        // Routing may refresh stale alternate accounts on the daemon before
        // answering, up to `ROUTING_TIMEOUT`; give the reply room beyond that
        // probe budget so the client doesn't time out mid-refresh.
        self.request_named_until(
            request,
            Instant::now() + crate::account::routing::ROUTING_TIMEOUT + super::IO_TIMEOUT,
        )
    }

    /// Continues a conversation its account stopped on another account; see
    /// [`crate::terminal_ipc::named::ChatContinueOn`]. `Ok(None)` from a
    /// daemon that predates it, which a caller reports as one to restart.
    pub fn chat_continue_on(
        &mut self,
        request: crate::terminal_ipc::named::ChatContinueOn,
    ) -> Result<Option<crate::terminal_ipc::named::ChatContinueOnReply>, ControlError> {
        // It may wait for another move, reopen a paused conversation, and
        // then takes as long as a provider does to start.
        self.request_named_until(request, Instant::now() + CONTINUE_TIMEOUT)
    }

    /// Ends the Codex a person runs by hand in a terminal, for its
    /// conversation to go on in chat; see
    /// [`crate::terminal_ipc::named::EndCodexForChat`]. `Ok(None)` from a
    /// daemon that predates it.
    pub fn end_codex_for_chat(
        &mut self,
        terminal: crate::model::TerminalId,
        end_turn: bool,
    ) -> Result<Option<crate::terminal_ipc::named::EndCodexForChatReply>, ControlError> {
        // Its processes are inspected, frozen and stopped, each in bounds.
        self.request_named_until(
            crate::terminal_ipc::named::EndCodexForChat { terminal, end_turn },
            Instant::now() + END_CODEX_TIMEOUT,
        )
    }

    /// Finds a conversation the daemon hosts, also one whose provider it let
    /// go while idle, and resumes that one first where `resume` says so; see
    /// [`crate::terminal_ipc::named::HostedChat`]. `Ok(None)` from a daemon
    /// that predates it.
    pub fn hosted_chat(
        &mut self,
        chat: crate::model::TerminalId,
        resume: bool,
    ) -> Result<Option<crate::chat::Session>, ControlError> {
        let timeout = if resume {
            RESUME_CHAT_TIMEOUT
        } else {
            super::io_timeout()
        };
        self.request_named_until(
            crate::terminal_ipc::named::HostedChat { chat, resume },
            Instant::now() + timeout,
        )
    }

    /// Allows the daemon to start an ended agent for the exact conversation
    /// the person is looking at. Older daemons are sent nothing.
    pub fn restart_hosted_chat(
        &mut self,
        chat: crate::model::TerminalId,
        conversation: &str,
    ) -> Result<Option<crate::terminal_ipc::named::RestartHostedChatReply>, ControlError> {
        self.request_named_until(
            crate::terminal_ipc::named::RestartHostedChat {
                chat,
                conversation: conversation.to_owned(),
            },
            Instant::now() + RESUME_CHAT_TIMEOUT,
        )
    }

    /// Changes the model, reasoning effort or fast mode of an agent the
    /// caller owns; see [`crate::terminal_ipc::named::AgentSettings`].
    /// `Ok(None)` from a daemon that predates the change, which a caller
    /// reports as a daemon to restart.
    pub fn agent_settings(
        &mut self,
        authority: crate::agent_execution::Authority,
        agent: crate::model::AgentId,
        settings: crate::agent_execution::Settings,
    ) -> Result<Option<crate::agent_execution::AppliedSettings>, ControlError> {
        use crate::terminal_ipc::named::AgentSettings;
        if !self.supports(AgentSettings::CAPABILITY) {
            return Ok(None);
        }
        let authority = self.device_authority(authority)?;
        // It may reopen a stopped conversation first, as a prompt does.
        self.request_named_until(
            AgentSettings {
                authority,
                agent,
                settings,
            },
            Instant::now() + super::AGENT_RESUME_TIMEOUT,
        )
    }

    /// Leaves a message once however often it is asked; see
    /// [`crate::terminal_ipc::named::SendOnce`]. `Ok(None)` from a daemon
    /// that predates it, which has left nothing.
    pub fn send_once(
        &mut self,
        authority: crate::agent_execution::Authority,
        id: crate::model::MessageId,
        outgoing: crate::agent_execution::mailbox::Outgoing,
    ) -> Result<Option<crate::agent_execution::mailbox::Handed>, ControlError> {
        use crate::terminal_ipc::named::SendOnce;
        if !self.supports(SendOnce::CAPABILITY) {
            return Ok(None);
        }
        let authority = self.device_authority(authority)?;
        // It may reopen a stopped conversation first, as a prompt does.
        let handed = self.request_named_until(
            SendOnce {
                authority,
                id,
                outgoing,
            },
            Instant::now() + super::AGENT_RESUME_TIMEOUT,
        )?;
        Ok(handed.map(|handed| handed.0))
    }

    /// [`Self::send_once`] that leaves nothing, and says why, where the
    /// message would wake a session at a cost worth asking about; see
    /// [`crate::terminal_ipc::named::SendAsking`]. A daemon that predates it
    /// asks nothing.
    pub fn send_asking(
        &mut self,
        authority: crate::agent_execution::Authority,
        id: crate::model::MessageId,
        outgoing: crate::agent_execution::mailbox::Outgoing,
    ) -> Result<Option<crate::terminal_ipc::named::SendAskingReply>, ControlError> {
        use crate::terminal_ipc::named::{Recorded, SendAsking, SendAskingReply, SendOnce};
        if !self.supports(SendAsking::CAPABILITY) {
            let handed = self.send_once(authority, id, outgoing)?;
            return Ok(handed.map(|handed| SendAskingReply::Handed(Box::new(Recorded(handed)))));
        }
        let authority = self.device_authority(authority)?;
        self.request_named_until(
            SendAsking(SendOnce {
                authority,
                id,
                outgoing,
            }),
            Instant::now() + super::AGENT_RESUME_TIMEOUT,
        )
    }

    /// Interrupts an agent the caller owns; see
    /// [`crate::terminal_ipc::named::InterruptAgent`]. `Ok(None)` from a
    /// daemon that predates it, which a caller asks through `Control` instead.
    pub fn interrupt_agent(
        &mut self,
        authority: crate::agent_execution::Authority,
        agent: crate::model::AgentId,
        including_subagents: bool,
    ) -> Result<Option<crate::agent_execution::Interrupted>, ControlError> {
        use crate::terminal_ipc::named::InterruptAgent;
        if !self.supports(InterruptAgent::CAPABILITY) {
            return Ok(None);
        }
        let authority = self.device_authority(authority)?;
        // It withdraws what is queued, then waits for the provider to confirm.
        self.request_named_until(
            InterruptAgent {
                authority,
                agent,
                including_subagents,
            },
            Instant::now() + super::AGENT_SUBMIT_TIMEOUT,
        )
    }

    /// What each open agent the caller may read lost when it stopped, answered by
    /// `deadline`; see [`crate::terminal_ipc::named::AgentsLost`]. `Ok(None)`
    /// from a daemon that predates it.
    pub fn agents_lost(
        &mut self,
        authority: crate::agent_execution::Authority,
        deadline: Instant,
    ) -> Result<Option<Vec<crate::terminal_ipc::named::AgentLost>>, ControlError> {
        use crate::terminal_ipc::named::AgentsLost;
        if !self.supports(AgentsLost::CAPABILITY) {
            return Ok(None);
        }
        let authority = self.device_authority(authority)?;
        self.request_named_until(AgentsLost { authority }, deadline)
            .map(|reply| reply.map(|lost| lost.0))
    }

    /// What each hosted agent is doing, by everything the daemon knows; see
    /// [`crate::terminal_ipc::named::AgentStandings`]. Empty from a daemon
    /// that predates it, and an agent whose standing this build doesn't know
    /// is left out.
    pub fn agent_standings(
        &mut self,
        authority: crate::agent_execution::Authority,
    ) -> Result<
        std::collections::BTreeMap<crate::model::TerminalId, crate::agent::standing::Standing>,
        ControlError,
    > {
        self.agent_standings_before(authority, None)
    }

    /// [`Self::agent_standings`], answered by `deadline` where there is one.
    pub fn agent_standings_before(
        &mut self,
        authority: crate::agent_execution::Authority,
        deadline: Option<Instant>,
    ) -> Result<
        std::collections::BTreeMap<crate::model::TerminalId, crate::agent::standing::Standing>,
        ControlError,
    > {
        use crate::agent::standing::Standing;
        Ok(self
            .agents_doing_before(authority, deadline)?
            .into_iter()
            .filter_map(|agent| Some((agent.session, Standing::named(&agent.standing)?)))
            .collect())
    }

    /// [`Self::agent_standings`] as the daemon sends it, with what each agent
    /// asked to save or schedule that waits for the person.
    pub fn agents_doing(
        &mut self,
        authority: crate::agent_execution::Authority,
    ) -> Result<Vec<crate::terminal_ipc::named::AgentStanding>, ControlError> {
        self.agents_doing_before(authority, None)
    }

    fn agents_doing_before(
        &mut self,
        authority: crate::agent_execution::Authority,
        deadline: Option<Instant>,
    ) -> Result<Vec<crate::terminal_ipc::named::AgentStanding>, ControlError> {
        use crate::terminal_ipc::named::AgentStandings;
        if !self.supports(AgentStandings::CAPABILITY) {
            return Ok(Default::default());
        }
        let authority = self.device_authority_before(authority, deadline)?;
        let request = AgentStandings { authority };
        let reply = match deadline {
            Some(deadline) => self.request_named_until(request, deadline)?,
            None => self.request_named(request)?,
        };
        Ok(reply.unwrap_or_default().0)
    }

    /// How many agent slots are currently held across the daemon, and how many
    /// of those are unacknowledged interrupted runs; see
    /// [`crate::terminal_ipc::named::AgentSlots`]. `None` from a daemon that
    /// predates it.
    pub fn agent_slots(
        &mut self,
        authority: crate::agent_execution::Authority,
    ) -> Result<Option<crate::agent_execution::concurrency::SlotOccupancy>, ControlError> {
        use crate::terminal_ipc::named::AgentSlots;
        if !self.supports(AgentSlots::CAPABILITY) {
            return Ok(None);
        }
        let authority = self.device_authority(authority)?;
        Ok(self
            .request_named(AgentSlots { authority })?
            .map(|reply| reply.0))
    }

    /// Unix milliseconds when each currently pending request was first
    /// observed, keyed by `(chat_id, request_id)`; see
    /// [`crate::terminal_ipc::named::ChatRequestTimes`]. Empty from a daemon
    /// that predates it.
    pub fn chat_request_times(
        &mut self,
        authority: crate::agent_execution::Authority,
    ) -> Result<std::collections::BTreeMap<(crate::model::TerminalId, String), u64>, ControlError>
    {
        use crate::terminal_ipc::named::ChatRequestTimes;
        if !self.supports(ChatRequestTimes::CAPABILITY) {
            return Ok(Default::default());
        }
        let authority = self.device_authority(authority)?;
        let reply = self.request_named(ChatRequestTimes { authority })?;
        Ok(reply
            .unwrap_or_default()
            .0
            .into_iter()
            .map(|entry| ((entry.chat_id, entry.request_id), entry.asked_at_ms))
            .collect())
    }

    /// Starts a new agent on the defaults the person set for new chats
    /// wherever `request` leaves something out, and says what stood in for
    /// one that is gone; see [`crate::terminal_ipc::named::StartAgent`]. A daemon that
    /// predates it starts one on the provider's own defaults, as it always
    /// has, so its caller names the permission mode the person fixed.
    pub fn start_agent(
        &mut self,
        authority: crate::agent_execution::Authority,
        request: crate::agent_execution::Submit,
    ) -> Result<crate::terminal_ipc::named::StartAgentReply, ControlError> {
        use crate::agent_execution::{Operation as Baseline, Reply};
        use crate::terminal_ipc::named::{StartAgent, StartAgentReply};
        let unexpected = ControlError::UnexpectedResponse {
            expected: "a started agent",
            actual: "another agent reply",
        };
        if self.supports(StartAgent::CAPABILITY) {
            let authority = self.device_authority(authority)?;
            let started = self.request_named_until(
                StartAgent { authority, request },
                Instant::now() + super::AGENT_SUBMIT_TIMEOUT,
            )?;
            return started.ok_or(unexpected);
        }
        match self.agent(authority, Baseline::Submit(request))? {
            Reply::Accepted(accepted) => Ok(StartAgentReply {
                accepted,
                replaced: Vec::new(),
            }),
            _ => Err(unexpected),
        }
    }

    /// Whether [`Self::start_attached`] is served.
    pub fn starts_attached(&self) -> bool {
        self.supports(crate::terminal_ipc::named::StartAttached::CAPABILITY)
    }

    /// Starts a new agent whose first message carries `attachments`; see
    /// [`crate::terminal_ipc::named::StartAttached`].
    pub fn start_attached(
        &mut self,
        authority: crate::agent_execution::Authority,
        request: crate::agent_execution::Submit,
        attachments: Vec<crate::chat::Attachment>,
    ) -> Result<crate::agent_execution::Accepted, ControlError> {
        let authority = self.device_authority(authority)?;
        self.request_named_until(
            crate::terminal_ipc::named::StartAttached {
                authority,
                request,
                attachments,
            },
            Instant::now() + super::AGENT_SUBMIT_TIMEOUT,
        )?
        .map(|started| started.accepted)
        .ok_or(ControlError::UnexpectedResponse {
            expected: "a started agent",
            actual: "another agent reply",
        })
    }

    /// The agents the conversation of session or lineage `chat` started
    /// through cagents, open or closed, newest first: at most `limit`, up to
    /// [`crate::agent_execution::children::MAX_LISTED`]. `Ok(None)` from a
    /// daemon that predates this read, which a caller shows as none.
    pub fn chat_children(
        &mut self,
        authority: crate::agent_execution::Authority,
        chat: crate::model::TerminalId,
        limit: u16,
    ) -> Result<Option<crate::agent_execution::children::Children>, ControlError> {
        use crate::terminal_ipc::named::ChatChildren;
        if !self.supports(ChatChildren::CAPABILITY) {
            return Ok(None);
        }
        let authority = self.device_authority(authority)?;
        self.request_named(ChatChildren {
            authority,
            chat,
            limit,
        })
    }

    /// The automations related to the conversation of session or lineage
    /// `chat`; see [`crate::terminal_ipc::named::ChatAutomations`]. `Ok(None)`
    /// from a daemon that predates this read, which a caller shows as none.
    pub fn chat_automations(
        &mut self,
        authority: crate::agent_execution::Authority,
        chat: crate::model::TerminalId,
    ) -> Result<Option<crate::automations::RelatedAutomations>, ControlError> {
        use crate::terminal_ipc::named::ChatAutomations;
        if !self.supports(ChatAutomations::CAPABILITY) {
            return Ok(None);
        }
        let authority = self.device_authority(authority)?;
        self.request_named(ChatAutomations { authority, chat })
    }

    /// The sessions `listed` names, with how many sessions of automations
    /// that answer permission prompts it left out; see
    /// [`crate::terminal_ipc::named::SessionListing`]. `Ok(None)` from a
    /// daemon that predates this read.
    pub fn session_listing(
        &mut self,
        authority: crate::agent_execution::Authority,
        listed: crate::agent_execution::directory::Listed,
        answerers: bool,
    ) -> Result<Option<crate::agent_execution::directory::ListingWithAnswerers>, ControlError> {
        use crate::terminal_ipc::named::{SessionListing, SessionListingV2};
        let background = self.supports(SessionListingV2::CAPABILITY);
        if !background && !self.supports(SessionListing::CAPABILITY) {
            return Ok(None);
        }
        let authority = self.device_authority(authority)?;
        let request = SessionListing {
            authority,
            listed,
            answerers,
        };
        Ok(if background {
            self.request_named(SessionListingV2(request))?
                .map(|reply| reply.0)
        } else {
            self.request_named(request)?.map(|reply| reply.0)
        })
    }

    /// The part of a conversation that `wanted` asks for; see
    /// [`crate::terminal_ipc::named::FindInTranscript`]. `Ok(None)` from a
    /// daemon that predates it, which is sent nothing.
    pub fn find_in_transcript(
        &mut self,
        authority: crate::agent_execution::Authority,
        wanted: crate::agent_execution::transcript::search::Wanted,
    ) -> Result<Option<crate::agent_execution::transcript::search::Found>, ControlError> {
        use crate::terminal_ipc::named::FindInTranscript;
        if !self.supports(FindInTranscript::CAPABILITY) {
            return Ok(None);
        }
        let authority = self.device_authority(authority)?;
        let found = self.request_named_until(
            FindInTranscript { authority, wanted },
            Instant::now() + super::TRANSCRIPT_TIMEOUT,
        )?;
        Ok(found.map(|found| found.0))
    }

    /// The sessions on the devices agents on the daemon's computer may use;
    /// see [`crate::device_trust::Sessions::Elsewhere`]. `Ok(None)` from a
    /// daemon that predates this read, which is sent nothing.
    pub fn elsewhere(
        &mut self,
        authority: crate::agent_execution::Authority,
    ) -> Result<Option<Vec<crate::device_trust::DeviceSessions>>, ControlError> {
        use crate::device_trust::{Sessions, SessionsReply, SessionsV2};
        if !self.supports(Sessions::CAPABILITY) {
            return Ok(None);
        }
        let authority = self.device_authority(authority)?;
        let request = Sessions::Elsewhere { authority };
        let reply = if self.supports(SessionsV2::CAPABILITY) {
            self.request_named(SessionsV2(request))?
                .map(|reply| reply.into_reply(crate::chat::now_ms().unwrap_or_default()))
        } else {
            self.request_named(request)?
        };
        match reply {
            Some(SessionsReply::Elsewhere(sessions)) => Ok(Some(sessions)),
            Some(SessionsReply::News(_)) => Err(ControlError::UnexpectedMessage {
                expected: "the sessions on linked devices",
                actual: "a relay's news",
            }),
            None => Ok(None),
        }
    }

    /// Which session holds each card on the Work board of `scope`; see
    /// [`crate::work::holders`]. `Ok(None)` from a daemon that predates this
    /// read, which a caller tells from nobody holding any.
    pub fn work_holders(
        &mut self,
        scope: crate::work::Scope,
    ) -> Result<Option<crate::work::holders::Holders>, ControlError> {
        let reply = self.request_named(crate::terminal_ipc::named::WorkHolders { scope })?;
        Ok(reply.map(|reply| reply.0))
    }

    /// What became of the problems of the pull requests in `scope`; see
    /// [`crate::work::holders::SentBack`]. `Ok(None)` from a daemon that
    /// predates this read, which is sent nothing.
    pub fn work_sent_back(
        &mut self,
        scope: crate::work::Scope,
    ) -> Result<Option<Vec<crate::work::holders::SentBack>>, ControlError> {
        let reply = self.request_named_until(
            crate::terminal_ipc::named::WorkSentBack { scope },
            Instant::now() + SENT_BACK_TIMEOUT,
        )?;
        Ok(reply.map(|reply| reply.0))
    }

    /// What merging a pull request would do, or the merge itself, for the
    /// person or an agent with Full approvals; see [`crate::github::merging`].
    /// `Ok(None)` from a daemon that can't merge, which is sent nothing.
    pub fn merge_pull_request(
        &mut self,
        request: cagents_repository::github::merging::Request,
    ) -> Result<Option<cagents_repository::github::merging::Reply>, ControlError> {
        let reply = self.request_named_until(
            crate::terminal_ipc::named::MergePullRequest(request),
            Instant::now() + cagents_repository::github::merging::DEADLINE,
        )?;
        Ok(reply.map(|reply| reply.0))
    }

    /// Has the daemon start an update, for the session this connection
    /// authenticated as; see [`crate::update::direct`]. `Ok(None)` from a
    /// daemon that predates it.
    pub fn start_update(
        &mut self,
        request: crate::terminal_ipc::named::StartUpdateRequest,
    ) -> Result<Option<crate::update::direct::Answer>, ControlError> {
        let reply = self.request_named_until(
            crate::terminal_ipc::named::StartUpdate(request),
            Instant::now() + crate::update::direct::START_DEADLINE,
        )?;
        Ok(reply.map(|reply| reply.0))
    }

    /// Where updates stand, once that isn't what `question` already knows; see
    /// [`crate::update::face`]. `Ok(None)` from a daemon that predates it.
    pub fn update_status(
        &mut self,
        question: crate::update::face::Question,
    ) -> Result<Option<crate::update::face::Status>, ControlError> {
        let deadline = Instant::now() + question.hold() + IO_TIMEOUT;
        let reply =
            self.request_named_until(crate::terminal_ipc::named::UpdateStatus(question), deadline)?;
        Ok(reply.map(|reply| reply.0))
    }

    /// One pull request or card and who worked on it, asked for as
    /// `authority`'s session; see [`crate::work::show`]. `Ok(None)` from a
    /// daemon that predates this read. The daemon may first scan the project
    /// and ask GitHub, so this waits up to `timeout`.
    pub fn work_show(
        &mut self,
        authority: crate::agent_execution::Authority,
        asked: crate::work::show::Asked,
        timeout: Duration,
    ) -> Result<Option<crate::work::show::Shown>, ControlError> {
        use crate::terminal_ipc::named::WorkShow;
        if !self.supports(WorkShow::CAPABILITY) {
            return Ok(None);
        }
        let deadline = Instant::now() + timeout;
        let authority = self.device_authority(authority)?;
        let reply = self.request_named_until(WorkShow { authority, asked }, deadline)?;
        Ok(reply.map(|reply| reply.0))
    }

    /// Reads or keeps what the person did with items of the Work board, and
    /// answers with the record of each item `request` names. `Ok(None)` from
    /// a daemon that predates it, which is sent nothing.
    pub fn candidate_items(
        &mut self,
        authority: crate::agent_execution::Authority,
        request: crate::candidates::items::ItemRequest,
    ) -> Result<Option<Vec<crate::candidates::items::ItemRecord>>, ControlError> {
        use crate::terminal_ipc::named::CandidateItems;
        if !self.supports(CandidateItems::CAPABILITY) {
            return Ok(None);
        }
        let authority = self.device_authority(authority)?;
        let reply = self.request_named(CandidateItems { authority, request })?;
        Ok(reply.map(|reply| reply.0))
    }

    /// Reads or changes the steward queue, and answers with all of it.
    /// `Ok(None)` from a daemon that predates it, which is sent nothing.
    pub fn steward_queue(
        &mut self,
        authority: crate::agent_execution::Authority,
        request: crate::candidates::steward::Request,
    ) -> Result<Option<crate::candidates::steward::Queue>, ControlError> {
        use crate::terminal_ipc::named::StewardQueue;
        if !self.supports(StewardQueue::CAPABILITY) {
            return Ok(None);
        }
        let authority = self.device_authority(authority)?;
        let reply = self.request_named(StewardQueue { authority, request })?;
        Ok(reply.map(|reply| reply.0))
    }

    /// Reads what every conversation the computer has records of used.
    /// `Ok(None)` from a daemon that predates it, which is sent nothing.
    pub fn usage_report(
        &mut self,
        authority: crate::agent_execution::Authority,
        query: crate::usage::Query,
    ) -> Result<Option<crate::usage::Report>, ControlError> {
        use crate::terminal_ipc::named::UsageReport;
        if !self.supports(UsageReport::CAPABILITY) {
            return Ok(None);
        }
        let authority = self.device_authority(authority)?;
        let reply = self.request_named(UsageReport { authority, query })?;
        Ok(reply.map(|reply| reply.0))
    }

    /// Reads account usage with why each usage reset can't be used, archived
    /// accounts included when `archived`.
    /// `Ok(None)` from a daemon that predates it, which is sent nothing.
    pub fn account_report(
        &mut self,
        authority: crate::agent_execution::Authority,
        query: crate::account::info::Query,
        archived: bool,
        deadline: Option<Instant>,
    ) -> Result<Option<crate::account::info::Report>, ControlError> {
        use crate::terminal_ipc::named::AccountReport;
        if !self.supports(AccountReport::CAPABILITY) {
            return Ok(None);
        }
        let authority = self.device_authority(authority)?;
        let request = AccountReport {
            authority,
            query,
            archived,
        };
        let reply = match deadline {
            Some(deadline) => self.request_named_until(request, deadline)?,
            None => self.request_named(request)?,
        };
        Ok(reply.map(|reply| reply.0.with_resets_explained()))
    }

    /// `authority` as the selected device knows it: a hosted session's
    /// capability there, proved as an agent request's is.
    pub(super) fn device_authority(
        &mut self,
        authority: crate::agent_execution::Authority,
    ) -> Result<crate::agent_execution::Authority, ControlError> {
        self.device_authority_before(authority, None)
    }

    fn device_authority_before(
        &mut self,
        authority: crate::agent_execution::Authority,
        deadline: Option<Instant>,
    ) -> Result<crate::agent_execution::Authority, ControlError> {
        let request = self.for_device_with(
            crate::terminal_ipc::ClientRequest::Agent {
                authority,
                operation: crate::agent_execution::Operation::List,
            },
            sign_here,
            deadline,
        )?;
        let crate::terminal_ipc::ClientRequest::Agent { authority, .. } = request else {
            unreachable!("device authority preserves an agent request")
        };
        Ok(authority)
    }

    pub fn recover_terminal_on_device(
        &mut self,
        recovery: RecoverTerminal,
    ) -> Result<Option<Box<TerminalRecoveryAttachment>>, ControlError> {
        let now = Instant::now();
        let reply = self.request_named_at(
            recovery,
            sign_here,
            Some(RequestBudget {
                max_write_time: Some(super::io_timeout()),
                reply: Some(now + super::TERMINAL_SPAWN_REPLY_TIMEOUT),
            }),
        );
        self.restore_request_timeouts(reply)?
            .ok_or_else(|| ControlError::Remote {
                code: ProtocolErrorCode::InvalidRequest,
                message: "Update cagents on the selected device to recover this saved terminal"
                    .into(),
                retryable: false,
            })
    }

    pub(super) fn request_named<R: Operation>(
        &mut self,
        request: R,
    ) -> Result<Option<R::Reply>, ControlError> {
        self.request_named_with(request, sign_here)
    }

    pub(super) fn request_named_with<R: Operation>(
        &mut self,
        request: R,
        sign: Signer,
    ) -> Result<Option<R::Reply>, ControlError> {
        self.request_named_at(request, sign, None)
    }

    pub(crate) fn request_named_until<R: Operation>(
        &mut self,
        request: R,
        deadline: Instant,
    ) -> Result<Option<R::Reply>, ControlError> {
        let result = self.request_named_at(
            request,
            sign_here,
            Some(RequestBudget {
                max_write_time: None,
                reply: Some(deadline),
            }),
        );
        self.restore_request_timeouts(result)
    }

    /// [`Self::request_named`], waiting without the short read timeout while a
    /// sandboxed session asks the person to approve it.
    pub(super) fn request_named_awaiting_approval<R: Operation>(
        &mut self,
        request: R,
    ) -> Result<Option<R::Reply>, ControlError> {
        let result = self.request_named_at(
            request,
            sign_here,
            Some(RequestBudget {
                max_write_time: Some(super::io_timeout()),
                reply: None,
            }),
        );
        self.restore_request_timeouts(result)
    }

    /// [`Self::request_named_until`] for an answer the caller may stop
    /// wanting: cancelling closes this connection, which ends the wait here
    /// and tells the daemon that nobody waits any more.
    #[cfg(feature = "ui")]
    pub(crate) fn request_named_unless<R: Operation>(
        &mut self,
        request: R,
        deadline: Instant,
        cancel: &crate::process::CancellationToken,
    ) -> Result<Option<R::Reply>, ControlError> {
        let _hang_up = self.hang_up_on(cancel)?;
        self.request_named_until(request, deadline)
    }

    fn request_named_at<R: Operation>(
        &mut self,
        request: R,
        sign: Signer,
        budget: Option<RequestBudget>,
    ) -> Result<Option<R::Reply>, ControlError> {
        // The request carries what the device gave this connection for the
        // calling session, which another connection has to prove again.
        if self.device_peer.is_some() {
            return self.request_named_on_connection(&request, sign, budget);
        }
        let end = budget.and_then(|budget| budget.reply);
        self.ask_as(request.asked(), end, |client| {
            client.request_named_on_connection(&request, sign, budget)
        })
    }

    fn request_named_on_connection<R: Operation>(
        &mut self,
        request: &R,
        sign: Signer,
        budget: Option<RequestBudget>,
    ) -> Result<Option<R::Reply>, ControlError> {
        let capability = R::CAPABILITY;
        if !self.supports(capability) {
            return Ok(None);
        }
        let deadline = budget.and_then(|budget| budget.reply);
        self.renew_device_peer(sign, deadline)?;
        let request_id = self.take_request_id();
        let request = NamedEnvelope::new(
            self.protocol,
            request_id,
            self.run.proof.clone(),
            capability,
            request,
        )
        .map_err(|error| unwritten(self.protocol, error))?;
        if budget.is_some_and(|budget| budget.reply.is_none()) {
            self.stream
                .set_read_timeout(None)
                .map_err(ControlError::Configure)?;
        }
        let timeout = deadline
            .map(|deadline| deadline.saturating_duration_since(Instant::now()))
            .or_else(|| self.stream.read_timeout().ok().flatten());
        let write_deadline = budget.and_then(|budget| {
            let written = budget.max_write_time.map(|time| Instant::now() + time);
            written.into_iter().chain(budget.reply).min()
        });
        if let Some(write_deadline) = write_deadline {
            write_frame(
                &mut DeadlineWriter::new(&mut self.stream, write_deadline),
                &request.wire(),
            )?;
        } else {
            write_frame(&mut self.stream, &request.wire())?;
        }
        self.requests_written += 1;
        loop {
            let (frame, frame_bytes) = decoding_from(self.protocol, || {
                if let Some(deadline) = deadline {
                    read_counted(DeadlineReader::new(&mut self.stream, deadline))
                } else {
                    read_counted(&mut self.stream)
                }
            })
            .map_err(|error| reply_error(error, timeout))?;
            let frame = frame.ok_or(ControlError::ConnectionClosed)?;

            let actual = match &frame {
                Frame::Named(reply) => {
                    self.validate_pinned_peer(reply.version, &reply.proof)?;
                    Some(reply.request_id)
                }
                Frame::Baseline(envelope) => {
                    self.validate_pinned_envelope(envelope)?;
                    envelope.request_id
                }
            };
            if let Some(actual) = actual
                && actual != request_id
            {
                return Err(ControlError::RequestIdMismatch {
                    expected: request_id,
                    actual: Some(actual),
                });
            }

            match frame {
                Frame::Named(reply) if reply.capability() == Some(capability) => {
                    return Ok(Some(reply.decode_payload()?));
                }
                Frame::Named(_) => {
                    return Err(ControlError::UnexpectedMessage {
                        expected: "the requested named reply",
                        actual: "a different named reply",
                    });
                }
                Frame::Baseline(envelope) if actual.is_none() => {
                    self.absorb_for_reply(envelope.message, frame_bytes, None)?;
                }
                Frame::Baseline(envelope) => match envelope.message {
                    ServerMessage::Error(mut error) => {
                        error.adapt_legacy_refusal(self.protocol);
                        return Err(ControlError::Remote {
                            code: error.code,
                            message: error.message,
                            retryable: error.retryable,
                        });
                    }
                    message => {
                        return Err(ControlError::UnexpectedMessage {
                            expected: "the requested named reply",
                            actual: message_name(&message),
                        });
                    }
                },
            }
        }
    }
}

fn read_counted(
    reader: impl Read,
) -> Result<(Option<Frame<ServerEnvelope>>, usize), crate::terminal_ipc::FrameError> {
    let mut reader = reader.take(u64::MAX);
    let frame = read_response(&mut reader)?;
    Ok((frame, (u64::MAX - reader.limit()) as usize))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::HostSessionProof,
        terminal_ipc::{
            ClientEnvelope, ClientRequest, FrameCodec, MAX_FRAME_BYTES, PROTOCOL_VERSION,
            ServerResponse,
            capabilities::Capabilities,
            named::{WorkspaceSequence, WorkspaceSequenceReply},
            read_frame,
        },
        workspace_model::metadata,
    };
    use std::{os::unix::net::UnixStream, thread};

    #[test]
    fn named_deadlines_restore_socket_timeouts_after_success_and_refusal() {
        use crate::terminal_ipc::{ProtocolError, ProtocolErrorCode};
        use std::time::Duration;

        let (stream, mut daemon) = UnixStream::pair().unwrap();
        daemon
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let peer = thread::spawn(move || {
            let proof = HostSessionProof {
                host_session_id: "session".into(),
                boot_id: "boot".into(),
                host_incarnation: "incarnation".into(),
            };
            let connect: ClientEnvelope = read_frame(&mut daemon).unwrap().unwrap();
            let welcome = ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(connect.request_id),
                proof: proof.clone(),
                message: ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof: proof.clone(),
                        resumed: Vec::new(),
                    },
                },
            };
            write_frame(&mut daemon, &Capabilities::supported().with_frame(welcome)).unwrap();

            let mut codec = FrameCodec::new(MAX_FRAME_BYTES);
            for success in [true, false] {
                let Frame::Named(request) = codec
                    .read_decoding(&mut daemon, Frame::<ClientEnvelope>::decode)
                    .unwrap()
                    .unwrap()
                else {
                    panic!("the peer negotiated the named request");
                };
                assert_eq!(request.capability(), Some(WorkspaceSequence::CAPABILITY));
                if success {
                    let reply = NamedEnvelope::new(
                        PROTOCOL_VERSION,
                        request.request_id,
                        proof.clone(),
                        WorkspaceSequence::CAPABILITY,
                        WorkspaceSequenceReply {
                            identity: uuid::Uuid::nil(),
                            sequence: 19,
                        },
                    )
                    .unwrap();
                    write_frame(&mut daemon, &reply.wire()).unwrap();
                } else {
                    write_frame(
                        &mut daemon,
                        &ServerEnvelope {
                            version: PROTOCOL_VERSION,
                            request_id: Some(request.request_id),
                            proof: proof.clone(),
                            message: ServerMessage::Error(ProtocolError::new(
                                ProtocolErrorCode::DaemonShutdownCommitted,
                                "the daemon refused before admission",
                                false,
                            )),
                        },
                    )
                    .unwrap();
                }
            }
        });
        let mut client = ControlClient::from_stream(stream).unwrap();
        let timeouts = |client: &ControlClient| {
            (
                client.stream.read_timeout().unwrap(),
                client.stream.write_timeout().unwrap(),
            )
        };
        let initial = timeouts(&client);
        let confirmed =
            client.request_named_until(WorkspaceSequence, Instant::now() + Duration::from_secs(1));
        assert_eq!(confirmed.unwrap().unwrap().sequence, 19);
        assert_eq!(timeouts(&client), initial);
        let refused =
            client.request_named_until(WorkspaceSequence, Instant::now() + Duration::from_secs(1));
        assert!(matches!(
            refused,
            Err(ControlError::Remote {
                code: ProtocolErrorCode::DaemonShutdownCommitted,
                ..
            })
        ));
        assert_eq!(timeouts(&client), initial);
        peer.join().unwrap();
    }

    /// The interrupt says which prompts it withdrew, which a caller that gave
    /// up on it would never learn.
    #[test]
    fn an_interrupt_waits_for_a_provider_slow_to_confirm_it() {
        use crate::{
            agent_execution::{Authority, Interrupted},
            control::ordinary_budget,
            model::{AgentId, RunId},
            terminal_ipc::named::InterruptAgent,
        };

        let _budget = ordinary_budget::quick();
        let (stream, mut daemon) = UnixStream::pair().unwrap();
        let interrupted = Interrupted {
            withdrawn: vec![RunId::new()],
            next: None,
        };
        let answer = interrupted.clone();
        let peer = thread::spawn(move || {
            let proof = HostSessionProof {
                host_session_id: "session".into(),
                boot_id: "boot".into(),
                host_incarnation: "incarnation".into(),
            };
            let connect: ClientEnvelope = read_frame(&mut daemon).unwrap().unwrap();
            let welcome = ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(connect.request_id),
                proof: proof.clone(),
                message: ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof: proof.clone(),
                        resumed: Vec::new(),
                    },
                },
            };
            write_frame(&mut daemon, &Capabilities::supported().with_frame(welcome)).unwrap();
            let Frame::Named(request) = FrameCodec::new(MAX_FRAME_BYTES)
                .read_decoding(&mut daemon, Frame::<ClientEnvelope>::decode)
                .unwrap()
                .unwrap()
            else {
                panic!("the peer negotiated the named request");
            };
            assert_eq!(request.capability(), Some(InterruptAgent::CAPABILITY));
            thread::sleep(ordinary_budget::QUICK + Duration::from_millis(100));
            let reply = NamedEnvelope::new(
                PROTOCOL_VERSION,
                request.request_id,
                proof,
                InterruptAgent::CAPABILITY,
                answer,
            )
            .unwrap();
            // A client that gave up reads nothing more.
            let _ = write_frame(&mut daemon, &reply.wire());
        });
        let mut client = ControlClient::from_stream(stream).unwrap();
        let reply = client.interrupt_agent(Authority::default(), AgentId::new(), false);
        drop(client);
        peer.join().unwrap();
        assert_eq!(reply.unwrap(), Some(interrupted));
    }

    /// A daemon from before it answers what it always did.
    #[test]
    fn a_worktree_that_may_be_on_a_disconnected_disk_is_offered_to_be_read() {
        use crate::{
            terminal_ipc::capabilities::{Capability, Hello, read_hello},
            worktree_deletion::{Content, Reply, Request, Review},
        };

        let all = Capabilities::supported();
        let (branch, token) = (Some("feature".to_owned()), "token".to_owned());
        for (daemon_has, content) in [
            (
                all,
                Content::Disconnected {
                    branch: branch.clone(),
                    token: token.clone(),
                },
            ),
            (
                all.without(Capability::WorktreeDisconnected),
                Content::Missing { branch, token },
            ),
        ] {
            let review = Review {
                content,
                merged_pull_request: None,
                unpushed: None,
                sessions: Vec::new(),
            };
            let answer = Reply::Reviewed(Box::new(review));
            let expected = answer.clone();
            let (stream, mut daemon) = UnixStream::pair().unwrap();
            daemon
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let peer = thread::spawn(move || {
                let proof = HostSessionProof {
                    host_session_id: "session".into(),
                    boot_id: "boot".into(),
                    host_incarnation: "incarnation".into(),
                };
                let hello: Hello<ClientEnvelope> =
                    read_hello(&mut daemon, MAX_FRAME_BYTES).unwrap().unwrap();
                let offered = hello.capabilities.unwrap().unwrap();
                assert!(offered.contains(Capability::WorktreeDisconnected));
                let welcome = ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(hello.envelope.request_id),
                    proof: proof.clone(),
                    message: ServerMessage::Response {
                        response: ServerResponse::Connected {
                            proof: proof.clone(),
                            resumed: Vec::new(),
                        },
                    },
                };
                let agreed = daemon_has.intersect(offered);
                write_frame(&mut daemon, &agreed.with_frame(welcome)).unwrap();
                let Some(Frame::Named(request)) = FrameCodec::new(MAX_FRAME_BYTES)
                    .read_decoding(&mut daemon, Frame::<ClientEnvelope>::decode)
                    .unwrap()
                else {
                    panic!("the peer negotiated the named request");
                };
                let reply = NamedEnvelope::new(
                    PROTOCOL_VERSION,
                    request.request_id,
                    proof,
                    Request::CAPABILITY,
                    answer,
                )
                .unwrap();
                write_frame(&mut daemon, &reply.wire()).unwrap();
            });
            let mut client = ControlClient::from_stream(stream).unwrap();
            let request = Request::Review {
                repository: "/project".into(),
                path: "/project/.worktrees/feature".into(),
            };
            assert_eq!(client.worktree_deletion(request).unwrap(), Some(expected));
            peer.join().unwrap();
        }
    }

    #[test]
    fn a_legacy_hello_never_receives_a_request_it_does_not_know() {
        use crate::device_service::editor::Request;

        let (stream, mut daemon) = UnixStream::pair().unwrap();
        daemon
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        let peer = thread::spawn(move || {
            let proof = HostSessionProof {
                host_session_id: "session".into(),
                boot_id: "boot".into(),
                host_incarnation: "incarnation".into(),
            };
            let connect: ClientEnvelope = read_frame(&mut daemon).unwrap().unwrap();
            assert_eq!(connect.version, PROTOCOL_VERSION);
            write_frame(
                &mut daemon,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(connect.request_id),
                    proof: proof.clone(),
                    message: ServerMessage::Response {
                        response: ServerResponse::Connected {
                            proof,
                            resumed: Vec::new(),
                        },
                    },
                },
            )
            .unwrap();
            assert_eq!(daemon.read_to_end(&mut Vec::new()).unwrap(), 0);
        });
        let mut client = ControlClient::from_stream(stream).unwrap();
        let revision = serde_json::from_value(serde_json::json!({
            "device": 3, "inode": 4, "changed_seconds": 7, "changed_nanoseconds": 9,
        }))
        .unwrap();
        assert!(
            client
                .device_editor_operation(Request::Write {
                    root: "/project".into(),
                    path: "note.txt".into(),
                    expected: "A".into(),
                    revision,
                    content: "B".into(),
                })
                .unwrap()
                .is_none()
        );
        assert_eq!(client.device_accounts_history().unwrap(), None);
        // A daemon without a conversation's activity reads has none to show.
        let chat = crate::model::TerminalId::new();
        assert_eq!(
            client.chat_children(Default::default(), chat, 50).unwrap(),
            None
        );
        assert_eq!(
            client.chat_automations(Default::default(), chat).unwrap(),
            None
        );
        // Nor does it keep what the person does with the board's items.
        let request = crate::candidates::items::ItemRequest::Read { items: Vec::new() };
        assert_eq!(
            client.candidate_items(Default::default(), request).unwrap(),
            None
        );
        assert!(
            client
                .request_named(crate::terminal_ipc::named::RoutingUsage {
                    id: "codex/system".parse().unwrap(),
                    home: None,
                })
                .unwrap()
                .is_none()
        );
        assert_eq!(
            client
                .account_models(vec!["codex/system".parse().unwrap()])
                .unwrap(),
            None
        );
        assert_eq!(
            client
                .account_check(crate::terminal_ipc::named::AccountCheck {
                    id: "claude/system".parse().unwrap(),
                    home: None,
                    force: true,
                    sign_in: crate::terminal_ipc::named::SignIn::Finished,
                })
                .unwrap(),
            None
        );
        // Nor can it say whether a worktree removal is currently blocked.
        assert_eq!(
            client
                .removal_blocker(
                    crate::work::RemovalBlocker {
                        scope: crate::work::Scope::All,
                        item: "feature".into(),
                    },
                    Duration::from_secs(5),
                )
                .unwrap(),
            None
        );
        // Nor can it say or change which projects its chats trust.
        for request in [
            crate::device_service::project_trust::Request::Read,
            crate::device_service::project_trust::Request::SetAutomatic(false),
        ] {
            assert_eq!(
                client
                    .project_trust(request, Duration::from_secs(5))
                    .unwrap(),
                None
            );
        }
        drop(client);
        peer.join().unwrap();
    }

    #[test]
    fn workspace_sequence_falls_back_to_the_baseline_daemon() {
        let (client, mut daemon) = UnixStream::pair().unwrap();
        let peer = thread::spawn(move || {
            let proof = HostSessionProof {
                host_session_id: "session".into(),
                boot_id: "boot".into(),
                host_incarnation: "incarnation".into(),
            };
            let connect: ClientEnvelope = read_frame(&mut daemon).unwrap().unwrap();
            let welcome = ServerEnvelope {
                version: connect.version,
                request_id: Some(connect.request_id),
                proof: proof.clone(),
                message: ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof: proof.clone(),
                        resumed: Vec::new(),
                    },
                },
            };
            write_frame(&mut daemon, &welcome).unwrap();

            let query: ClientEnvelope = read_frame(&mut daemon).unwrap().unwrap();
            assert_eq!(query.proof, Some(proof.clone()));
            assert!(matches!(
                query.request,
                ClientRequest::ReadWorkspaceMetadata {
                    query: metadata::Query::Sequence
                }
            ));
            let response = ServerEnvelope {
                request_id: Some(query.request_id),
                message: ServerMessage::Response {
                    response: ServerResponse::WorkspaceMetadata(metadata::Reply::Sequence {
                        identity: uuid::Uuid::nil(),
                        sequence: 12,
                    }),
                },
                ..welcome
            };
            write_frame(&mut daemon, &response).unwrap();
        });
        let mut client = ControlClient::from_stream(client).unwrap();
        assert_eq!(
            client.read_workspace_sequence().unwrap(),
            Some((uuid::Uuid::nil(), 12))
        );
        peer.join().unwrap();
    }

    #[test]
    fn a_named_reply_still_requires_the_pinned_daemon_proof() {
        let (client, mut daemon) = UnixStream::pair().unwrap();
        let peer = thread::spawn(move || {
            let proof = HostSessionProof {
                host_session_id: "session".into(),
                boot_id: "boot".into(),
                host_incarnation: "incarnation".into(),
            };
            let connect: ClientEnvelope = read_frame(&mut daemon).unwrap().unwrap();
            let welcome = ServerEnvelope {
                version: connect.version,
                request_id: Some(connect.request_id),
                proof: proof.clone(),
                message: ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof: proof.clone(),
                        resumed: Vec::new(),
                    },
                },
            };
            write_frame(&mut daemon, &Capabilities::supported().with_frame(welcome)).unwrap();

            let Frame::Named(request) = FrameCodec::new(MAX_FRAME_BYTES)
                .read_decoding(&mut daemon, Frame::<ClientEnvelope>::decode)
                .unwrap()
                .unwrap()
            else {
                panic!("expected a named request");
            };
            let answer = NamedEnvelope::new(
                PROTOCOL_VERSION,
                request.request_id,
                HostSessionProof {
                    host_incarnation: "replacement".into(),
                    ..proof
                },
                WorkspaceSequence::CAPABILITY,
                WorkspaceSequenceReply {
                    identity: uuid::Uuid::nil(),
                    sequence: 12,
                },
            )
            .unwrap();
            write_frame(&mut daemon, &answer.wire()).unwrap();
        });
        let mut client = ControlClient::from_stream(client).unwrap();
        assert!(matches!(
            client.read_workspace_sequence(),
            Err(ControlError::ProofMismatch)
        ));
        peer.join().unwrap();
    }
}
