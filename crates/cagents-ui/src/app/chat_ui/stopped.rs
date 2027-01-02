//! What a card says once its agent is no longer reachable: the provider
//! stopped, or the card lost its daemon connection.
//!
//! Mostly nothing. Whether an agent runs is not the reader's to look after,
//! so a chat that a message brings back looks like any other
//! ([`Runtime::comes_back_on_send`]). The rest say what happened in the
//! reader's terms and name the one action that answers it on a labeled
//! button. A state with no action that would work here says what to do
//! instead, rather than offering a control that would only bring the same
//! state back.

use super::*;

/// What action a chat pane offers beside a missing-CLI notice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app::chat_ui) enum MissingCliAction {
    /// One-click install on this computer (`installing` when its terminal tab
    /// is already open).
    Install { installing: bool },
    /// Open the Accounts pane (for a remote device, or before discovery
    /// confirms absence).
    OpenAccounts,
    /// Accounts now finds the CLI installed (installed since the failure, or
    /// only absent from the daemon's PATH).
    Installed,
}

impl MissingCliAction {
    #[cfg(test)]
    pub(in crate::app::chat_ui) fn for_current_device() -> Self {
        if crate::device::is_remote() {
            Self::OpenAccounts
        } else {
            Self::Install { installing: false }
        }
    }
}

/// A draft composer warning that the selected provider's CLI isn't installed,
/// paired with the action button that resolves it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app::chat_ui) struct ProviderNote {
    pub(in crate::app::chat_ui) text: String,
    pub(in crate::app::chat_ui) action: MissingCliAction,
}

/// Static button label for installing `provider`'s CLI.
pub(in crate::app::chat_ui) fn install_provider_label(provider: Provider) -> &'static str {
    match provider {
        Provider::Claude => "Install Claude Code",
        Provider::Codex => "Install Codex",
        Provider::Omp => "Install Oh My Pi",
        Provider::Antigravity => "Install Antigravity",
        Provider::Muse => "Install Muse",
        Provider::OpenCode => "Install OpenCode",
        Provider::Vibe => "Install Mistral Vibe",
    }
}

/// What Enter or Send says in a conversation closed in another window.
pub(super) const CLOSED_ELSEWHERE_REFUSAL: &str = "This chat was closed in another window, so it can't take messages here. Copy your draft, then send it from another chat.";
/// What Enter or Send says while the pane's button `label` is the way on.
pub(super) fn kept_until(label: &str) -> String {
    format!("Press {label} above, then send. Your message is kept.")
}

/// The recovery a stopped card offers, and the words around it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Stopped {
    pub(super) guidance: String,
    /// The labeled primary action, with whether it can be pressed now.
    pub(super) primary: Option<(&'static str, Press, bool)>,
    /// A second, lesser choice beside it.
    pub(super) secondary: Option<(&'static str, Press, bool)>,
}

impl Stopped {
    /// As it reads while the shared workspace is unavailable: only a way to
    /// close the card stays, as nothing else could work until it is back.
    pub(super) fn waiting_for_workspace(mut self) -> Self {
        if [self.primary, self.secondary]
            .into_iter()
            .flatten()
            .any(|(_, press, _)| press != Press::Close)
        {
            self.guidance = WAITING_FOR_WORKSPACE.into();
            self.primary = self.primary.filter(|(_, press, _)| *press == Press::Close);
            self.secondary = self
                .secondary
                .filter(|(_, press, _)| *press == Press::Close);
        }
        self
    }
}

/// What pressing one of a stopped card's buttons does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Press {
    /// Reconnect, or resume a conversation whose provider stopped here.
    Reconnect,
    /// Bring the conversation back once more, and send again the message
    /// that the failed attempt was made for.
    Retry,
    /// Start a provider on a saved conversation the card is reading.
    ResumeSaved,
    /// Start a new conversation in this card after checked retirement.
    StartFresh,
    /// Send a first message a refusal kept, once that refusal is lifted.
    SendAgain,
    /// Start again a conversation the update stopped.
    Reopen,
    Close,
}

impl Press {
    pub(super) fn message(self, target: Target) -> Message {
        match self {
            Self::Reconnect => action(Action::Reconnect(target)),
            Self::Retry => action(Action::Retry(target)),
            Self::ResumeSaved => action(Action::ResumeSaved(target)),
            Self::StartFresh => action(Action::StartFresh(target.card)),
            Self::SendAgain => action(Action::SendAgain(target)),
            Self::Reopen => action(Action::ReopenStopped(target.card)),
            Self::Close => Message::CloseCard(target.card),
        }
    }
}

/// Whether a card can take a message it is given, as its pane shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Readiness {
    /// Its provider takes it, now or after the running turn.
    Takes,
    /// Its provider has stopped, and this action, its pane's own way back,
    /// brings back one that will.
    Recovers(Press),
    /// Nothing here can bring back a provider to take it now.
    Cannot,
}

/// The folder a conversation needs back before it can continue, when that is
/// what keeps it read-only.
pub(super) fn missing_folder(snapshot: &Snapshot) -> Option<std::path::PathBuf> {
    match chat::ReadOnlyReason::from(snapshot.read_only_reason.as_deref()?) {
        chat::ReadOnlyReason::FolderMissing(folder) => Some(folder),
        chat::ReadOnlyReason::Other(_) => None,
    }
}

impl Cagents {
    /// Asks whether `target`'s chat can start again where it is, once its
    /// provider has stopped by itself. Claude Code's says so as it stops.
    /// `reattached` says that an answer from before came over another
    /// connection.
    pub(super) fn ask_after_stop(&mut self, target: Target, reattached: bool) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        if reattached {
            runtime.after_stop = AfterStop::Unasked;
        }
        let snapshot = &runtime.snapshot;
        let provider = runtime.session.launch.provider;
        if !(provider == Provider::Codex || provider.is_acp())
            || !snapshot.exited
            || snapshot.provider_parked
            || snapshot.read_only_reason.is_some()
            || !runtime.connected()
            || runtime.after_stop != AfterStop::Unasked
        {
            return Task::none();
        }
        let Some(handle) = runtime
            .handle()
            .filter(|handle| handle.tells_resumes_after_stop())
            .cloned()
        else {
            return Task::none();
        };
        runtime.after_stop = AfterStop::Asked;
        cosmic::task::future(async move {
            let resumes = tokio::task::spawn_blocking(move || handle.resumes_after_stop())
                .await
                .ok()
                .flatten();
            Message::ChatUi(Action::AfterStopKnown(target, resumes))
        })
    }

    /// The daemon answered [`Self::ask_after_stop`]. A provider that stopped
    /// by itself leaves what waited for its next turn to the reader, whoever
    /// starts it again.
    pub(super) fn after_stop_known(&mut self, target: Target, resumes: Option<bool>) {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return;
        };
        // A reply already on its way belongs to the old connection. The
        // reader can have sent a fresh message while waiting for the next.
        if !runtime.connected()
            || runtime.after_stop != AfterStop::Asked
            || !runtime.snapshot.exited
        {
            return;
        }
        runtime.after_stop = resumes.map_or(AfterStop::Unasked, AfterStop::Known);
        if runtime.resumes_after_stop() {
            runtime.hold_after_stop();
            // The daemon waits only for what goes by itself.
            let _ = runtime.present();
        }
    }
}

/// Said of a chat this window asked to join and was refused.
pub(super) const JOIN_REFUSED: &str =
    "This window couldn't join the chat. It may still be running.";

impl Runtime {
    /// The turn these messages waited for ended with its provider. Even a
    /// follow-up waiting for a connection now waits for the reader.
    pub(super) fn hold_after_stop(&mut self) {
        self.followups_go = None;
        self.followups_stopped = !self.followups.is_empty();
        for followup in &mut self.followups {
            followup.until_connected = false;
        }
    }

    /// Whether the provider stopped by itself and its daemon can start it
    /// again in this chat.
    pub(super) fn resumes_after_stop(&self) -> bool {
        self.snapshot.exited && self.after_stop == AfterStop::Known(true)
    }

    /// Whether this card can take a message, and what must bring its
    /// provider back first. A stopped card answers as its pane does: with
    /// the action on its primary button, when that can be pressed now and
    /// leads back to a conversation.
    pub(super) fn readiness(&self, transitioning: bool, fresh_available: bool) -> Readiness {
        if self.closed_elsewhere || self.is_draft() || self.terminal_handoff_stopped {
            return Readiness::Cannot;
        }
        let idle = !transitioning
            && self.commands.is_idle()
            && !self.choosing_attachments()
            && self.attachment_inserts.count() == 0;
        if self.capacity_refused() {
            return if idle {
                Readiness::Recovers(Press::Reconnect)
            } else {
                Readiness::Cannot
            };
        }
        if self.missing_cli_failed() {
            return Readiness::Cannot;
        }
        // Its Resume works only once the person has put the folder back.
        if !self.disconnected && missing_folder(&self.snapshot).is_some() {
            return Readiness::Cannot;
        }
        let stopped = self.disconnected || self.provider_stopped();
        if let Some((press, enabled)) = self.unspoken_way_back(transitioning, fresh_available) {
            return if enabled {
                Readiness::Recovers(press)
            } else {
                Readiness::Cannot
            };
        }
        if self.start_blocked.is_some() || (stopped && self.auth_error().is_none()) {
            return match self
                .stopped_with_offer(transitioning, false, fresh_available)
                .primary
            {
                Some((
                    _,
                    press @ (Press::Reconnect | Press::ResumeSaved | Press::Reopen),
                    true,
                )) => Readiness::Recovers(press),
                // What the reader wrote isn't sent along with another's.
                Some((_, Press::Retry, true)) => Readiness::Recovers(Press::Reconnect),
                _ => Readiness::Cannot,
            };
        }
        // Signing in again is the person's to do, and read-only history
        // with a live reader takes no messages.
        if stopped || self.snapshot.read_only_reason.is_some() {
            return Readiness::Cannot;
        }
        Readiness::Takes
    }

    #[cfg(test)]
    pub(super) fn stopped(&self, transitioning: bool, resuming: bool) -> Stopped {
        self.stopped_with_offer(transitioning, resuming, self.offers_fresh_conversation())
    }

    /// Whether a stopped card's buttons can be pressed now.
    fn offer_enabled(&self, transitioning: bool) -> bool {
        !transitioning
            && self.commands.is_idle()
            && !self.choosing_attachments()
            && self.attachment_inserts.count() == 0
    }

    /// Whether Reconnect or resuming a saved chat can be pressed now:
    /// also while more of its saved conversation loads.
    fn reconnect_enabled(&self, transitioning: bool) -> bool {
        !transitioning
            && self.commands.only_reads_history()
            && !self.choosing_attachments()
            && self.attachment_inserts.count() == 0
    }

    fn reopen_wait(&self, live_only: bool) -> Option<(u64, &'static str)> {
        let pending = if live_only {
            self.commands.live_pending_change()?
        } else {
            self.commands.pending_change()?
        };
        let why = if pending.sent.is_some() || !pending.sent_attachments.is_empty() {
            "Wait for confirmation that your message went through, then try again."
        } else if pending.choice.is_some() {
            "Wait for confirmation of your settings change, then try again."
        } else {
            "Wait for the previous action to finish, then try again."
        };
        Some((pending.id, why))
    }

    /// Even when the button is already disabled, show what will unlock it.
    pub(super) fn reopen_wait_note(&self, fresh_available: bool) -> Option<&'static str> {
        let elsewhere = self.files_elsewhere.is_some() || crate::device::selected().is_some();
        self.start_blocked
            .filter(|reopen| reopen.reopens_from(elsewhere))?;
        if self.closed_elsewhere
            || self.is_draft()
            || self.agent_may_still_run()
            || self.comes_back_on_send(fresh_available)
            || self.after_stop == AfterStop::Asked
            || self.view_refused.is_some()
            || self.capacity_refused()
            || self.identity_refused()
            || self.missing_cli_provider().is_some()
        {
            return None;
        }
        self.reopen_wait(false).map(|(_, why)| why)
    }

    /// A press can race the redraw that disables the button, or the pane
    /// can acquire work while its new identity is being published.
    pub(super) fn command_holds_reopen(&mut self, fresh_available: bool, live_only: bool) -> bool {
        let Some((id, why)) = self.reopen_wait(live_only) else {
            return false;
        };
        // A blocked pane already explains the wait, independently of any
        // dismissible note. A deferred resume or hidden control can lack that
        // caption, so give it its own transient explanation.
        if self.reopen_wait_note(fresh_available).is_none() {
            self.note_while(composer_note::Cause::Reopening(id), why);
        }
        true
    }

    /// Whether nothing is said of this chat's agent not being here: it is on
    /// its way back, or a message brings it back. The chat then looks as it
    /// does while its agent runs. `fresh_available`: the card offers Start a
    /// new conversation, as this one can't go on.
    pub(super) fn comes_back_on_send(&self, fresh_available: bool) -> bool {
        if self.reconnects_quietly() {
            return true;
        }
        // Why it couldn't be joined has to be read, also by who sends.
        if fresh_available || self.agent_may_still_run() || self.join_was_refused() {
            return false;
        }
        if self.disconnected {
            self.reconnects_on_send()
                && self.connect != saved_view::Connect::Failed
                && !self.lost_at_work()
                // It is asked for again because it may be running.
                && !(self.never_attached() && self.rejoin.is_refused())
        } else {
            (self.resumes_on_send() && !self.resume_failed) || self.resumes_saved_on_send()
        }
    }

    /// Whether the connection was lost in the middle of a turn, which may go
    /// on unseen, and nothing was tried here since the window's own attempts.
    fn lost_at_work(&self) -> bool {
        self.handle().is_some()
            && self.snapshot.busy
            && !self.snapshot.exited
            && matches!(
                self.connect,
                saved_view::Connect::Unasked | saved_view::Connect::Restoring
            )
    }

    /// What brings a chat back that says nothing of its agent, and whether it
    /// can now. `None` where its pane speaks, or it is on its way back.
    fn unspoken_way_back(
        &self,
        transitioning: bool,
        fresh_available: bool,
    ) -> Option<(Press, bool)> {
        let gone = self.disconnected || self.provider_stopped();
        if !gone || self.reconnects_quietly() || !self.comes_back_on_send(fresh_available) {
            return None;
        }
        let press = if self.start_blocked.is_some() {
            Press::Reopen
        } else if !self.disconnected && self.has_connected_saved_history(&self.snapshot) {
            Press::ResumeSaved
        } else {
            Press::Reconnect
        };
        Some((press, self.reconnect_enabled(transitioning)))
    }

    fn stopped_with_offer(
        &self,
        transitioning: bool,
        resuming: bool,
        fresh_available: bool,
    ) -> Stopped {
        let snapshot = &self.snapshot;
        let provider = self.session.launch.provider.label();
        let kept = if self.has_unsent_words_or_attachments() {
            "The chat and your draft are kept."
        } else {
            "The chat is kept."
        };
        let unresumable = fresh_available;
        let saved_history = self.has_connected_saved_history(snapshot);
        let enabled = self.offer_enabled(transitioning);
        if let Some(reopen) = self.start_blocked {
            let guidance = if self.agent_may_still_run() {
                let again =
                    (reopen == blocked_recovery::Reopen::RecheckOwner).then_some("Send again");
                blocked_recovery::unproven_guidance(again, unresumable, &self.computer())
            } else {
                reopen.guidance(
                    unresumable,
                    self.is_draft(),
                    self.update_wait,
                    &self.computer(),
                )
            };
            if reopen == blocked_recovery::Reopen::UpdateRecovery {
                // The pane reopens, or gets its Send back, by itself once the
                // daemon says its recovery finished. Until it says so, trying
                // again is offered only when it could not be asked.
                let retry = (!self.update_wait.holds()).then(|| {
                    if self.is_draft() {
                        ("Send again", Press::SendAgain, enabled)
                    } else {
                        (CommonAction::TryAgain.label(), Press::Reconnect, enabled)
                    }
                });
                return Stopped {
                    guidance,
                    primary: retry,
                    secondary: Some(("Close", Press::Close, !transitioning)),
                };
            }
            if self.agent_may_still_run() {
                return Stopped {
                    guidance,
                    primary: unresumable.then_some((
                        "Start a new chat",
                        Press::StartFresh,
                        enabled,
                    )),
                    secondary: None,
                };
            }
            if reopen
                .reopens_from(self.files_elsewhere.is_some() || crate::device::selected().is_some())
                && !self.is_draft()
            {
                return Stopped {
                    guidance,
                    primary: Some((
                        reopen.reopen_label(),
                        Press::Reopen,
                        self.reconnect_enabled(transitioning),
                    )),
                    secondary: Some(("Close", Press::Close, !transitioning)),
                };
            }
            return Stopped {
                guidance,
                primary: Some(if unresumable {
                    ("Start a new chat", Press::StartFresh, enabled)
                } else {
                    ("Close", Press::Close, !transitioning)
                }),
                secondary: unresumable.then_some(("Close", Press::Close, !transitioning)),
            };
        }
        if saved_history && self.reads_unrecorded_chat() {
            let reason = snapshot.read_only_reason.as_deref().unwrap_or_default();
            let close = ("Close", Press::Close, !transitioning);
            return Stopped {
                guidance: if fresh_available {
                    format!("{reason} {}", blocked_recovery::UNRECORDED_FRESH_TRADEOFF)
                } else {
                    reason.to_owned()
                },
                primary: Some(if fresh_available {
                    ("Start a new chat", Press::StartFresh, enabled)
                } else {
                    close
                }),
                secondary: fresh_available.then_some(close),
            };
        }
        if saved_history {
            return Stopped {
                guidance: match snapshot.read_only_reason.as_deref() {
                    Some(chat::ReadOnlyReason::NOT_STARTED) | None => {
                        format!("{provider} stopped. {kept}")
                    }
                    Some(reason) => chat::ReadOnlyReason::from(reason).into(),
                },
                primary: Some((
                    CommonAction::TryAgain.label(),
                    Press::ResumeSaved,
                    self.reconnect_enabled(transitioning),
                )),
                secondary: None,
            };
        }
        if let Some(reason) = &snapshot.read_only_reason
            && self.connected()
        {
            return Stopped {
                guidance: chat::ReadOnlyReason::from(reason.as_str()).to_string(),
                primary: None,
                secondary: None,
            };
        }
        if self.resumes_in_place() {
            // The provider's own report, if it left one, already stands above
            // this line; this says what is kept and what resuming does.
            return Stopped {
                guidance: if resuming {
                    format!("Starting {provider} again on this chat…")
                } else if unresumable {
                    format!(
                        "{provider} stopped before the saved chat loaded. {}",
                        blocked_recovery::RETRY_OR_FRESH
                    )
                } else if self.resume_failed {
                    format!("{provider} didn't start again. {kept}")
                } else {
                    format!("{provider} stopped. {kept}")
                },
                primary: Some((CommonAction::TryAgain.label(), Press::Retry, enabled)),
                secondary: (unresumable && !resuming).then_some((
                    "Start a new chat",
                    Press::StartFresh,
                    enabled,
                )),
            };
        }
        if unresumable {
            return Stopped {
                guidance: if snapshot.items.is_empty() {
                    format!(
                        "The saved chat did not load. {}",
                        blocked_recovery::RETRY_OR_FRESH
                    )
                } else {
                    format!(
                        "{provider} couldn't continue this chat. {}",
                        blocked_recovery::RETRY_OR_FRESH
                    )
                },
                primary: Some((CommonAction::TryAgain.label(), Press::Reconnect, enabled)),
                secondary: Some(("Start a new chat", Press::StartFresh, enabled)),
            };
        }
        if self.disconnected || !self.connected() {
            let rejoin = if self.disconnected {
                self.rejoin
            } else {
                reattach::Rejoin::Left
            };
            return self.disconnected_offer(rejoin, self.reconnect_enabled(transitioning));
        }
        if self.session.owns_codex_listener() {
            // The notice above says how it ended, where that is known.
            let ended = snapshot
                .error
                .as_deref()
                .is_some_and(failure::says_agent_ended);
            return Stopped {
                guidance: if ended {
                    format!("{provider} stopped. {kept}")
                } else {
                    let place = if self.session.terminal.is_some() {
                        " in its terminal"
                    } else {
                        ""
                    };
                    format!(
                        "This chat lost its link to the {provider} session, which may still be running{place}. Your draft is kept."
                    )
                },
                primary: Some((CommonAction::TryAgain.label(), Press::Reconnect, enabled)),
                secondary: None,
            };
        }
        // Attaching again would only bring back this same stopped actor, and
        // nothing here can start its provider on the conversation yet.
        Stopped {
            guidance: if self.return_session().launch.session_id.is_some() {
                format!(
                    "{provider} stopped, and this tab can't start it again. To continue, close this tab, then reopen the chat with Resume chat in the new tab (+) menu. Anything unsent comes back with it."
                )
            } else {
                format!(
                    "{provider} stopped before this chat was saved, so it can't be started again. To continue, copy anything you need from here and open a new chat."
                )
            },
            primary: None,
            secondary: None,
        }
    }

    /// What a card whose connection is lost offers while the window brings
    /// it back as `rejoin` says. `enabled`: its button can be pressed now.
    fn disconnected_offer(&self, rejoin: reattach::Rejoin, enabled: bool) -> Stopped {
        let provider = self.session.launch.provider.label();
        let device = crate::device::selected().map(|device| device.name.clone());
        let (guidance, primary) = match rejoin {
            // The window's banner says once what cannot be reached, and
            // pressing anything here could only fail the same way. The
            // pane rejoins by itself once it is back.
            reattach::Rejoin::OutOfReach => (
                device.map_or_else(
                    || "This chat is back once cagents answers again.".to_owned(),
                    |device| {
                        format!(
                            "This chat is back once {device} is. {provider} may still be working there."
                        )
                    },
                ),
                None,
            ),
            // Attaching again would find no daemon either; the press is the
            // reader's go-ahead to start one there.
            reattach::Rejoin::DaemonStopped => (
                format!(
                    "cagents isn't running on {}.",
                    device.as_deref().unwrap_or("this chat's computer")
                ),
                Some(("Start cagents", Press::Reconnect, enabled)),
            ),
            reattach::Rejoin::Quiet
            | reattach::Rejoin::Lingering
            | reattach::Rejoin::Settled
            | reattach::Rejoin::Left => (
                // One this window never reached lost nothing here.
                if self.handle().is_some() {
                    format!("Lost the connection to this chat. {provider} may still be working.")
                } else {
                    format!("This chat couldn't be reached. {provider} may still be working.")
                },
                Some((CommonAction::TryAgain.label(), Press::Retry, enabled)),
            ),
        };
        Stopped {
            guidance,
            primary,
            secondary: None,
        }
    }

    /// Why the composer can't send what it holds now, or `None` when it
    /// can. Enter and Send say it at the composer, and Send's tooltip before
    /// it is pressed, so it reads both ways. The draft stays as written, and
    /// the words point at the pane's own way on above the composer, as the
    /// pane shows it. `fresh_available`: the card offers Start a new
    /// conversation.
    pub(super) fn send_refusal(&self, fresh_available: bool) -> Option<(SendRefusal, String)> {
        let provider = self.session.launch.provider.label();
        if self.closed_elsewhere {
            return Some((SendRefusal::PaneClosed, CLOSED_ELSEWHERE_REFUSAL.into()));
        }
        if let Some(queued) = &self.queued {
            return Some((
                SendRefusal::FirstMessagePending,
                match &queued.admission {
                    Some(hold) => hold.refusal().into(),
                    None => FIRST_MESSAGE_PENDING.into(),
                },
            ));
        }
        if let Some(reopen) = self
            .start_blocked
            .filter(|reopen| self.is_draft() || !self.reopens_on_send(*reopen))
        {
            // Send is the pane's Send again once the update restore lets go
            // (see `Cagents::handle_chat_action`). Otherwise as the empty
            // box says it.
            if self.update_restore_released() {
                return None;
            }
            return Some((
                SendRefusal::ConversationUnavailable,
                format!(
                    "{}. Your message is kept.",
                    reopen.unsendable(fresh_available).placeholder
                ),
            ));
        }
        if self.is_draft() {
            return self.scope_refusal();
        }
        // The window is bringing it back, and nothing here can hurry it.
        if self.disconnected
            && match self.rejoin {
                reattach::Rejoin::Quiet => !self.sends_by_reconnecting(),
                reattach::Rejoin::OutOfReach => true,
                _ => false,
            }
        {
            return Some((
                SendRefusal::Reconnecting,
                "This chat is reconnecting by itself. Send once it's back; your message is kept."
                    .into(),
            ));
        }
        if fresh_available && self.disconnected && !self.agent_may_still_run() {
            return Some((
                SendRefusal::ConversationUnavailable,
                if self.snapshot.items.is_empty() {
                    "The saved chat did not load, so it can't take messages. Start a new chat above to take your message along."
                        .into()
                } else {
                    format!(
                        "{} couldn't continue this chat, so it can't take messages. Start a new chat above to take your message along.",
                        self.session.launch.provider.label()
                    )
                },
            ));
        }
        if self.goes_by_returning() {
            return None;
        }
        if self.snapshot.read_only_reason.is_some()
            && self.connected()
            && !self.has_connected_saved_history(&self.snapshot)
        {
            return Some((
                SendRefusal::ConversationUnavailable,
                "This chat is read-only here, so it can't take messages. Your message is kept."
                    .into(),
            ));
        }
        let stopped = self.disconnected || self.provider_stopped();
        if stopped || self.capacity_refused() || self.missing_cli_failed() {
            let note = match self.way_back("send", fresh_available) {
                Some(step) => format!("{step} Your message is kept."),
                None => format!(
                    "{provider} stopped, and this tab can't start it again; the steps above say how to go on. Your message is kept."
                ),
            };
            return Some((SendRefusal::ConversationUnavailable, note));
        }
        if self.snapshot.read_only_reason.is_some() {
            return Some((
                SendRefusal::ConversationUnavailable,
                "This chat is read-only here, so it can't take messages. Your message is kept."
                    .into(),
            ));
        }
        self.provider_coming_up().then(|| {
            (
                SendRefusal::Starting,
                format!(
                    "{provider} is still starting. Try sending in a moment; your message is kept."
                ),
            )
        })
    }

    /// Whether something asked here goes once the chat is back, which asking
    /// brings about.
    pub(super) fn goes_by_returning(&self) -> bool {
        self.can_send_after_idle_resume()
            || self.sends_by_reconnecting()
            || self.sends_by_resuming_saved()
    }

    /// Whether a message brings this chat back, whatever is under way at the
    /// moment.
    pub(super) fn returns_on_send(&self) -> bool {
        self.silently_parked()
            || self.resumes_on_send()
            || self.reconnects_on_send()
            || self.resumes_saved_on_send()
            || self.reconnects_quietly()
    }

    /// Whether sending in this chat connects it first, and delivers the
    /// message once it is back, after those that wait here already.
    pub(super) fn sends_by_reconnecting(&self) -> bool {
        self.reconnects_on_send()
            && self.queued.is_none()
            // Reading further back in the saved conversation holds up nothing.
            && self.commands.only_reads_history()
    }

    /// [`Self::sends_by_reconnecting`], whatever is under way at the moment.
    fn reconnects_on_send(&self) -> bool {
        self.only_misses_its_connection()
            && (self.rejoin.is_for_the_reader() || self.rejoin == reattach::Rejoin::Quiet)
            && !self.terminal_handoff_stopped
            && missing_folder(&self.snapshot).is_none()
            && self.session.launch.session_id.is_some()
    }

    /// Whether sending starts this saved chat's provider first, and delivers
    /// the message once it is up.
    pub(super) fn sends_by_resuming_saved(&self) -> bool {
        self.resumes_saved_on_send()
            && self.queued.is_none()
            // Reading further back in the saved conversation holds up nothing.
            && self.commands.only_reads_history()
    }

    /// [`Self::sends_by_resuming_saved`], whatever is under way at the moment.
    fn resumes_saved_on_send(&self) -> bool {
        self.has_connected_saved_history(&self.snapshot)
            && self.session.launch.session_id.is_some()
            && missing_folder(&self.snapshot).is_none()
            && !self.terminal_handoff_stopped
            && !self.closed_elsewhere
            && !self.is_draft()
            && !self.start_refused()
            && !self.capacity_refused()
            && !self.missing_cli_failed()
            && self.auth_error().is_none()
    }

    fn reopens_on_send(&self, reopen: blocked_recovery::Reopen) -> bool {
        reopen.reopens_on_send_from(
            self.files_elsewhere.is_some() || crate::device::selected().is_some(),
        )
    }

    /// Whether this chat's start was refused for a reason that sending can't
    /// answer.
    pub(super) fn start_refused(&self) -> bool {
        self.start_blocked
            .is_some_and(|reopen| !self.reopens_on_send(reopen))
    }

    /// Whether this chat wasn't started again because its last agent may still
    /// run, which its card at the message box says. Sending looks again.
    pub(super) fn agent_may_still_run(&self) -> bool {
        self.start_blocked
            .is_some_and(blocked_recovery::Reopen::agent_may_still_run)
            && !self.is_draft()
    }

    /// What an empty message box says stands in a message's way, where this
    /// chat wasn't started and sending wouldn't start it.
    pub(super) fn blocked_until(
        &self,
        fresh_available: bool,
    ) -> Option<blocked_recovery::Unsendable> {
        self.start_blocked
            .filter(|&reopen| {
                !self.comes_back_on_send(fresh_available)
                    && !(self.agent_may_still_run() && self.reopens_on_send(reopen))
            })
            .map(|reopen| reopen.unsendable(fresh_available))
    }

    /// Whether the pane's own controls at the message box say why this chat
    /// isn't connected.
    pub(super) fn pane_speaks_for_connection(&self) -> bool {
        self.connection_offer_stands() || self.agent_may_still_run()
    }

    /// Whether this chat isn't connected and the way back is the reader's.
    /// Its pane speaks for the reason, or a message answers it, so the
    /// transcript doesn't repeat it.
    pub(super) fn connection_offer_stands(&self) -> bool {
        self.only_misses_its_connection() && self.rejoin.is_for_the_reader()
    }

    /// Whether this chat has lost its connection, and nothing else stands
    /// between it and going on.
    fn only_misses_its_connection(&self) -> bool {
        self.disconnected
            && !self.closed_elsewhere
            && !self.is_draft()
            && !self.start_refused()
            && !self.capacity_refused()
            && !self.missing_cli_failed()
            && self.auth_error().is_none()
    }

    /// Whether the daemon wouldn't let this window join the chat, which it
    /// gives its own reason for under Details.
    fn join_was_refused(&self) -> bool {
        self.start_blocked == Some(blocked_recovery::Reopen::NotAttached)
    }

    /// Whether that line says instead that the attempt the reader asked for
    /// failed, and nothing of the window's own attempts.
    fn shows_failed_connection(&self) -> bool {
        self.connection_offer_stands() && self.connect == saved_view::Connect::Failed
    }

    /// Whether the pane's own controls above the composer speak for the
    /// conversation's error (connection loss or missing CLI), so the
    /// transcript leaves it out.
    pub(super) fn pane_discloses_error(&self) -> bool {
        self.own_error().is_some()
            && (self.pane_speaks_for_connection() || self.missing_cli_failed())
    }

    /// Why this chat isn't connected, where the pane's line speaks for it.
    pub(super) fn connection_failure(&self) -> Option<&failure::Incident> {
        self.pane_speaks_for_connection()
            .then(|| {
                self.failure_ui
                    .incidents
                    .iter()
                    .find(|incident| incident.active_recovery && !incident.limits())
            })
            .flatten()
    }

    /// The step the pane above shows as the way back to a provider that
    /// can take `then` (a message, a side question), in the order it shows
    /// them: Retry after a provider limit, then the sign-in steps, then the
    /// stopped pane's first button. `None` when the pane offers no step.
    pub(super) fn way_back(&self, then: &str, fresh_available: bool) -> Option<String> {
        if self.capacity_refused() {
            return Some(format!("Press Try again above, then {then}."));
        }
        if self.auth_error().is_some() {
            return Some(format!("Follow the sign-in steps above, then {then}."));
        }
        if let Some(provider) = self.missing_cli_provider() {
            return Some(format!(
                "Install {}, press Try again above, then {then}.",
                provider.label()
            ));
        }
        if self.unspoken_way_back(false, fresh_available).is_some() {
            return Some(match self.offer_waits_for(true) {
                Some(first) if first.starts_with("Once") => format!("{first}, {then}."),
                Some(first) => format!("{first}, then {then}."),
                None => format!("Send a message to bring this chat back, then {then}."),
            });
        }
        let (label, press, enabled) = self
            .stopped_with_offer(false, false, fresh_available)
            .primary
            .filter(|(_, press, _)| *press != Press::Close)?;
        if press == Press::ResumeSaved && missing_folder(&self.snapshot).is_some() {
            return Some(format!(
                "Restore the folder this chat ran in, press {label} above, then {then}."
            ));
        }
        Some(match self.offer_waits_for(true) {
            _ if enabled => format!("Press {label} above, then {then}."),
            Some(first) => format!("{first}, press {label} above, then {then}."),
            None => format!("When {label} above becomes available, press it, then {then}."),
        })
    }

    /// What the stopped pane's buttons wait for, as the first step of the way
    /// back to its provider.
    fn offer_waits_for(&self, waits_for_history: bool) -> Option<&'static str> {
        if self.choosing_attachments() {
            Some("Finish or cancel the file chooser")
        } else if self.attachment_inserts.count() > 0 {
            Some("Once the attachments have loaded")
        } else if !self.commands.only_reads_history() {
            Some("Once the last thing you asked for has finished")
        } else if waits_for_history && !self.commands.is_idle() {
            Some("Once the saved chat has loaded")
        } else {
            None
        }
    }

    /// Why Resume, pressed on a saved chat, can't start it yet.
    pub(super) fn resume_saved_refusal(&self) -> Option<String> {
        let first = self.offer_waits_for(false)?;
        Some(if self.choosing_attachments() {
            format!("{first}, then try again.")
        } else {
            format!("{first}, try again.")
        })
    }

    /// Whether the first recovery button is styled as the next step. Not
    /// while waiting is the way back: every button gives that up.
    pub(super) fn emphasizes_recovery(&self) -> bool {
        !self
            .start_blocked
            .is_some_and(blocked_recovery::Reopen::waits)
    }

    pub(super) fn stopped_controls(
        &self,
        transitioning: bool,
        resuming: bool,
        fresh_available: bool,
        waiting_for_workspace: bool,
    ) -> Element<'_, Message> {
        let stopped = self.stopped_with_offer(transitioning, resuming, fresh_available);
        let shown = |stopped: Stopped| {
            if waiting_for_workspace {
                stopped.waiting_for_workspace()
            } else {
                stopped
            }
        };
        if self.agent_may_still_run() {
            return self.still_running_card(shown(stopped));
        }
        if self.disconnected && (self.shows_failed_connection() || self.join_was_refused()) {
            return self.connection_failed_card(shown(stopped));
        }
        self.stopped_notice(shown(stopped))
    }

    /// Why this chat isn't connected, in the reader's words.
    fn connection_cause(&self) -> String {
        chat::failure::connection_cause(
            self.session.launch.provider,
            self.error.as_deref().unwrap_or_default(),
        )
        .into_owned()
    }

    /// The card for a chat its reader asked to connect, and that didn't.
    fn connection_failed_card(&self, stopped: Stopped) -> Element<'static, Message> {
        let mut said = self.connection_cause();
        if said.is_empty() && self.join_was_refused() {
            said = JOIN_REFUSED.to_owned();
        }
        if self.composer_has_draft() {
            if !said.is_empty() {
                said.push(' ');
            }
            said.push_str("Your message is kept.");
        }
        let body = (!said.is_empty()).then(|| failure::card_text(said));
        let again = stopped.primary.map(|(_, pressed, enabled)| {
            crate::ui_controls::button::primary(CommonAction::TryAgain.label())
                .description(if pressed == Press::Retry {
                    "Connects this chat again, and sends what couldn't be sent"
                } else {
                    "Connects this chat again"
                })
                .on_press_maybe(enabled.then(|| pressed.message(self.target)))
                .into()
        });
        self.connection_card(
            format!("{} didn't connect", self.session.launch.provider.label()),
            body,
            again,
        )
    }

    /// The card for a chat whose last agent may still run, which nothing was
    /// started beside.
    fn still_running_card(&self, stopped: Stopped) -> Element<'static, Message> {
        let fresh = stopped.primary.map(|(label, pressed, enabled)| {
            crate::ui_controls::button::primary(label)
                .on_press_maybe(enabled.then(|| pressed.message(self.target)))
                .into()
        });
        self.connection_card(
            blocked_recovery::unproven_headline(
                self.session.launch.provider,
                self.unsent_by_start.is_some() && self.composer_has_draft(),
            ),
            Some(failure::card_text(stopped.guidance)),
            fresh,
        )
    }

    /// A card at the message box that says why this chat isn't connected, with
    /// the Details of it.
    fn connection_card(
        &self,
        heading: String,
        body: Option<Element<'static, Message>>,
        control: Option<Element<'static, Message>>,
    ) -> Element<'static, Message> {
        let failure = self.connection_failure();
        let card = self.failure_card(
            crate::ui_controls::passive_icon(Icon::Warning, design::LEADING_ICON_SIZE),
            heading,
            body.into_iter().collect(),
            control.into_iter().collect(),
            failure,
        );
        match failure {
            Some(incident) => widget::container(card)
                .id(self.find_anchor(&format!("failure:{}", incident.key)))
                .into(),
            None => card,
        }
    }

    /// Controls shown above the composer when starting this chat failed
    /// because its agent CLI wasn't found: never claims the chat "isn't
    /// connected" or offers a looping Reconnect.
    ///
    /// While `waiting_for_account_home` is true, account recovery above the
    /// pane stays the primary action and `Retry` is withheld so the error
    /// and install/accounts action remain visible without offering a blocked
    /// retry. While `waiting_for_workspace` is true, `Retry` yields to
    /// [`WAITING_FOR_WORKSPACE`] while keeping the error and install/accounts
    /// action visible.
    pub(super) fn missing_cli_controls(
        &self,
        provider: Provider,
        transitioning: bool,
        install_action: MissingCliAction,
        waiting_for_account_home: bool,
        waiting_for_workspace: bool,
    ) -> Element<'_, Message> {
        fn action_button(
            label: &'static str,
            primary: bool,
        ) -> crate::ui_controls::button::Button<'static, Message> {
            if primary {
                crate::ui_controls::button::primary(label)
            } else {
                crate::ui_controls::button::secondary(label)
            }
        }

        let guidance = self.error.clone().unwrap_or_else(|| {
            super::lifecycle::format_missing_provider_note(
                provider.label(),
                crate::device::selected().map(|device| device.name.as_str()),
                None,
                true,
            )
        });
        let target = self.target;
        let retry_control = |primary: bool| -> Option<Element<'static, Message>> {
            if waiting_for_workspace {
                return Some(design::caption(WAITING_FOR_WORKSPACE).into());
            }
            if waiting_for_account_home {
                return None;
            }
            let retry_enabled = if self.is_draft() {
                !transitioning
                    && self.commands.is_idle()
                    && !self.choosing_attachments()
                    && self.attachment_inserts.count() == 0
                    && (!self.composer.text().trim().is_empty() || !self.attachments.is_empty())
            } else {
                self.reconnect_enabled(transitioning)
            };
            let retry_message = retry_enabled.then(|| {
                action(if self.is_draft() {
                    self.submit_action(PromptMode::Send, false)
                } else {
                    Action::Reconnect(target)
                })
            });
            Some(
                action_button(CommonAction::TryAgain.label(), primary)
                    .on_press_maybe(retry_message)
                    .into(),
            )
        };
        let action_enabled = !transitioning;
        let primary_action = !waiting_for_account_home;
        let mut controls: Vec<Element<'static, Message>> = Vec::new();
        match install_action {
            MissingCliAction::Install { installing } => {
                let button = action_button(install_provider_label(provider), primary_action)
                    .instead("Installing…", installing)
                    .id(card_control_id(target.card, "chat-missing-cli-action"))
                    .on_press_maybe(action_enabled.then(|| {
                        Message::AccountUi(crate::app::account_ui::Action::Install(provider))
                    }));
                controls.push(if installing {
                    crate::interaction::tooltip(button, "Show its tab")
                } else {
                    crate::interaction::tooltip(
                        button,
                        format!("Runs {}", crate::account::install::command(provider)),
                    )
                });
                controls.extend(retry_control(false));
            }
            MissingCliAction::OpenAccounts => {
                controls.push(
                    action_button("Open Accounts", primary_action)
                        .id(card_control_id(target.card, "chat-missing-cli-action"))
                        .on_press_maybe(
                            action_enabled.then(|| {
                                Message::AccountUi(crate::app::account_ui::Action::OpenPane)
                            }),
                        )
                        .into(),
                );
                controls.extend(retry_control(false));
            }
            MissingCliAction::Installed => {
                controls.extend(retry_control(true));
                controls.push(
                    crate::ui_controls::button::secondary("Open Accounts")
                        .id(card_control_id(target.card, "chat-missing-cli-action"))
                        .on_press_maybe(
                            action_enabled.then(|| {
                                Message::AccountUi(crate::app::account_ui::Action::OpenPane)
                            }),
                        )
                        .into(),
                );
            }
        }
        widget::column::with_children(vec![
            design::caption(guidance).width(Length::Fill).into(),
            widget::flex_row(controls)
                .spacing(step::GAP_S as u16)
                .into(),
        ])
        .spacing(space::S)
        .into()
    }

    /// How `stopped` reads above the composer: its guidance, then its
    /// buttons.
    pub(super) fn stopped_notice(&self, stopped: Stopped) -> Element<'_, Message> {
        let Stopped {
            guidance,
            primary,
            secondary,
        } = stopped;
        let mut controls = Vec::new();
        let emphasize = self.emphasizes_recovery();
        if let Some((label, pressed, enabled)) = primary {
            controls.push(
                if emphasize {
                    crate::ui_controls::button::primary(label)
                } else {
                    crate::ui_controls::button::secondary(label)
                }
                .on_press_maybe(enabled.then(|| pressed.message(self.target)))
                .into(),
            );
        }
        if let Some((label, pressed, enabled)) = secondary {
            controls.push(
                crate::ui_controls::button::secondary(label)
                    .on_press_maybe(enabled.then(|| pressed.message(self.target)))
                    .into(),
            );
        }
        let mut rows = Vec::new();
        if !guidance.is_empty() {
            rows.push(design::caption(guidance).width(Length::Fill).into());
        }
        if !controls.is_empty() {
            rows.push(
                widget::flex_row(controls)
                    .spacing(step::GAP_S as u16)
                    .into(),
            );
        }
        widget::column::with_children(rows).spacing(space::S).into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::Provider;
    use crate::app::chat_ui::tests::{chat_runtime, chat_runtime_mut, live_chat_for_provider};
    use crate::chat::Snapshot;

    fn attach_owned_codex_listener(runtime: &mut Runtime, root: &std::path::Path) {
        runtime.session.launch.recipe.arguments = vec!["--remote".into(), "unix://".into()];
        let thread = runtime.session.launch.session_id.take();
        let proof = runtime
            .session
            .proof
            .clone()
            .expect("fixture session proof");
        assert!(runtime.session.claim_owned_codex_listener(root, &proof));
        runtime.session.launch.session_id = thread;
        assert!(runtime.session.owns_codex_listener());
    }

    #[test]
    fn finished_codex_automation_run_can_be_answered() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat_for_provider(&mut app, Provider::Codex, Some("codex-auto-run"));
        {
            let Some(CardRuntime::Chat(runtime)) = app.cards.get_mut(&card) else {
                unreachable!()
            };
            attach_owned_codex_listener(runtime, dir.path());
            let snapshot = Snapshot {
                session_id: runtime.session.launch.session_id.clone(),
                exited: true,
                read_only_reason: Some("This automation run has finished.".into()),
                ..Default::default()
            };
            runtime.connection = Connection::Live(Arc::new(ClientHandle::fixture(
                runtime.session.clone(),
                snapshot.clone(),
            )));
            runtime.snapshot = Arc::new(snapshot);
        }
        let runtime = chat_runtime(&app, card);
        assert!(runtime.session.owns_codex_listener());
        assert!(runtime.has_connected_saved_history(&runtime.snapshot));

        let stopped = runtime.stopped(false, false);
        assert_eq!(stopped.guidance, "This automation run has finished.");
        assert_eq!(
            stopped.primary,
            Some(("Try again", Press::ResumeSaved, true))
        );
        assert_eq!(stopped.secondary, None);
        assert!(runtime.sends_by_resuming_saved());
        assert!(runtime.send_refusal(false).is_none());
    }

    #[test]
    fn exited_live_codex_listener_without_read_only_reason_still_offers_retry() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat_for_provider(&mut app, Provider::Codex, Some("codex-live"));
        {
            let Some(CardRuntime::Chat(runtime)) = app.cards.get_mut(&card) else {
                unreachable!()
            };
            attach_owned_codex_listener(runtime, dir.path());
            let snapshot = Snapshot {
                session_id: runtime.session.launch.session_id.clone(),
                exited: true,
                read_only_reason: None,
                ..Default::default()
            };
            runtime.connection = Connection::Live(Arc::new(ClientHandle::fixture(
                runtime.session.clone(),
                snapshot.clone(),
            )));
            runtime.snapshot = Arc::new(snapshot);
        }
        let runtime = chat_runtime(&app, card);
        let stopped = runtime.stopped(false, false);
        assert!(
            stopped.guidance.contains("lost its link"),
            "{}",
            stopped.guidance
        );
        assert_eq!(stopped.primary, Some(("Try again", Press::Reconnect, true)));

        // Once it is known to have quit, nothing says it may still be running.
        for error in [
            format!("{}exit status: 3", chat::failure::PROVIDER_EXITED),
            format!(
                "{} systemd-oomd ended it.",
                chat::failure::PROVIDER_OUT_OF_MEMORY
            ),
        ] {
            let runtime = chat_runtime_mut(&mut app, card);
            Arc::make_mut(&mut runtime.snapshot).error = Some(error);
            let stopped = runtime.stopped(false, false);
            assert_eq!(stopped.guidance, "Codex stopped. The chat is kept.");
            assert_eq!(stopped.primary, Some(("Try again", Press::Reconnect, true)));
        }
    }

    #[test]
    fn saved_history_offers_resume_and_send_while_earlier_history_loads() {
        let _admission = attachment_draft::test_admission();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat_for_provider(&mut app, Provider::Claude, Some("saved-claude-find"));
        let target = chat_runtime(&app, card).target;
        let handle = {
            let runtime = chat_runtime_mut(&mut app, card);
            runtime.session.native_continuity = chat::NativeContinuity::ReconnectOnly;
            runtime.session.terminal = None;
            let snapshot = Snapshot {
                session_id: runtime.session.launch.session_id.clone(),
                exited: true,
                has_earlier: true,
                read_only_reason: Some(chat::ReadOnlyReason::NOT_STARTED.into()),
                ..Default::default()
            };
            let session = runtime.session.clone();
            let handle = Arc::new(ClientHandle::fixture(session, snapshot.clone()));
            runtime.connection = Connection::Live(handle.clone());
            runtime.snapshot = Arc::new(snapshot);
            handle
        };

        // Reading earlier pages (as Find or Load earlier does) must not hold up Resume or Send.
        crate::app::chat_ui::tests::publish(&mut app, target, &handle, |snapshot| {
            snapshot.history_loading = true;
        });
        let runtime = chat_runtime(&app, card);
        assert!(runtime.has_connected_saved_history(&runtime.snapshot));
        let stopped = runtime.stopped(false, false);
        assert_eq!(stopped.guidance, "Claude Code stopped. The chat is kept.");
        // The pane doesn't draw that: a message is all it needs.
        assert!(runtime.comes_back_on_send(false));
        assert_eq!(
            stopped.primary,
            Some(("Try again", Press::ResumeSaved, true))
        );
        assert!(runtime.sends_by_resuming_saved());
        assert_eq!(runtime.send_refusal(false), None);
        assert_eq!(runtime.resume_saved_refusal(), None);
        assert_eq!(
            runtime.readiness(false, false),
            Readiness::Recovers(Press::ResumeSaved)
        );

        // An in-flight LoadEarlier command alongside history_loading also holds up nothing.
        crate::app::chat_ui::tests::publish(&mut app, target, &handle, |snapshot| {
            snapshot.history_loading = false;
        });
        drop(app.chat_send(target, Command::LoadEarlier, false));
        crate::app::chat_ui::tests::publish(&mut app, target, &handle, |snapshot| {
            snapshot.history_loading = true;
        });
        let runtime = chat_runtime(&app, card);
        assert!(!runtime.commands.is_idle());
        assert!(runtime.commands.only_reads_history());
        assert_eq!(
            runtime.stopped(false, false).primary,
            Some(("Try again", Press::ResumeSaved, true))
        );
        assert!(runtime.sends_by_resuming_saved());
        assert_eq!(runtime.send_refusal(false), None);
        assert_eq!(runtime.resume_saved_refusal(), None);
        assert_eq!(
            runtime.readiness(false, false),
            Readiness::Recovers(Press::ResumeSaved)
        );

        // An open file chooser still blocks Resume.
        let ticket = chat_runtime_mut(&mut app, card)
            .begin_attachment_choice()
            .unwrap();
        let runtime = chat_runtime(&app, card);
        assert_eq!(
            runtime.stopped(false, false).primary,
            Some(("Try again", Press::ResumeSaved, false))
        );
        assert_eq!(
            runtime.resume_saved_refusal().as_deref(),
            Some("Finish or cancel the file chooser, then try again.")
        );
        assert_eq!(runtime.readiness(false, false), Readiness::Cannot);
        drop(app.update(Message::ChatUi(Action::Attached(ticket, Ok(None)))));

        // A non-history command in flight still blocks Resume and Send.
        drop(app.chat_send(
            target,
            Command::SetModel {
                model: "other".into(),
                reasoning: None,
            },
            false,
        ));
        let runtime = chat_runtime(&app, card);
        assert!(!runtime.commands.only_reads_history());
        assert_eq!(
            runtime.stopped(false, false).primary,
            Some(("Try again", Press::ResumeSaved, false))
        );
        assert!(!runtime.sends_by_resuming_saved());
        assert_eq!(
            runtime.resume_saved_refusal().as_deref(),
            Some("Once the last thing you asked for has finished, try again.")
        );
        assert_eq!(runtime.readiness(false, false), Readiness::Cannot);
    }
}
