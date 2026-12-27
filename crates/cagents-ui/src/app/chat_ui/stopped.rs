//! What a card offers once its agent is no longer reachable: the provider
//! stopped, or the card lost its daemon connection.
//!
//! Each state says what happened in the reader's terms and names the one
//! action that answers it on a labeled button. A state with no action that
//! would work here says what to do instead, rather than offering a control
//! that would only bring the same state back.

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
    /// Every label the primary action can take while this card stays in its
    /// state, so pressing it does not resize it under the pointer.
    pub(super) primary_labels: &'static [&'static str],
}

impl Stopped {
    /// Whether it offers a button.
    fn acts(&self) -> bool {
        self.primary.is_some() || self.secondary.is_some()
    }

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
        if !matches!(
            runtime.session.launch.provider,
            Provider::Codex | Provider::Antigravity | Provider::Muse
        ) || !snapshot.exited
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
        if runtime.after_stop != AfterStop::Asked || !runtime.snapshot.exited {
            return;
        }
        runtime.after_stop = resumes.map_or(AfterStop::Unasked, AfterStop::Known);
        if runtime.resumes_after_stop() {
            // The turn this names ended with its provider.
            runtime.followups_go = None;
            runtime.followups_stopped = !runtime.followups.is_empty();
            // The daemon waits only for what goes by itself.
            let _ = runtime.present();
        }
    }
}

impl Runtime {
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
            let guidance = reopen.guidance(
                unresumable,
                self.is_draft(),
                self.update_wait,
                &self.computer(),
            );
            if reopen == blocked_recovery::Reopen::UpdateRecovery {
                // The pane reopens, or gets its Send back, by itself once the
                // daemon says its recovery finished. Until it says so, trying
                // again is offered only when it could not be asked.
                let retry = (!self.update_wait.holds()).then(|| {
                    if self.is_draft() {
                        ("Send again", Press::SendAgain, enabled)
                    } else {
                        ("Try again", Press::Reconnect, enabled)
                    }
                });
                return Stopped {
                    guidance,
                    primary: retry,
                    secondary: Some(("Close", Press::Close, !transitioning)),
                    primary_labels: &[],
                };
            }
            if reopen.reopens() && !self.is_draft() {
                return Stopped {
                    guidance,
                    primary: Some((reopen.reopen_label(), Press::Reopen, enabled)),
                    secondary: Some(("Close", Press::Close, !transitioning)),
                    primary_labels: &[],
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
                primary_labels: &[],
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
                primary_labels: &[],
            };
        }
        if saved_history {
            return Stopped {
                guidance: match snapshot.read_only_reason.as_deref() {
                    _ if resuming || (transitioning && self.idle_resume.is_some()) => {
                        format!("Starting {provider} again on this chat…")
                    }
                    // Only that nothing runs it, which sending answers.
                    Some(chat::ReadOnlyReason::NOT_STARTED) | None
                        if self.sends_by_resuming_saved() =>
                    {
                        format!("{provider} stopped. Send a message to continue.")
                    }
                    Some(chat::ReadOnlyReason::NOT_STARTED) | None => {
                        format!("{provider} stopped. {kept}")
                    }
                    Some(reason) => chat::ReadOnlyReason::from(reason).into(),
                },
                primary: Some((
                    "Resume chat",
                    Press::ResumeSaved,
                    self.reconnect_enabled(transitioning),
                )),
                secondary: None,
                primary_labels: &[],
            };
        }
        if let Some(reason) = &snapshot.read_only_reason
            && self.connected()
        {
            return Stopped {
                guidance: chat::ReadOnlyReason::from(reason.as_str()).to_string(),
                primary: None,
                secondary: None,
                primary_labels: &[],
            };
        }
        if self.resumes_in_place() {
            // The provider's own report, if it left one, already stands above
            // this line; this says what is kept and what resuming does.
            return Stopped {
                guidance: if resuming {
                    format!("Starting {provider} again on this chat…")
                } else if self.resume_failed && !unresumable {
                    format!("{provider} did not start again. {kept}")
                } else if unresumable {
                    format!(
                        "{provider} stopped before the saved chat loaded. {}",
                        blocked_recovery::RETRY_OR_FRESH
                    )
                } else if snapshot.provider_parked {
                    format!("{provider} paused while idle. Send a message to resume.")
                } else if self.can_send_after_idle_resume() {
                    format!("{provider} stopped. Send a message to continue.")
                } else if self.restarted_after_stop && self.resumes_after_stop() {
                    format!("{provider} stopped again. {kept}")
                } else {
                    format!("{provider} stopped. {kept}")
                },
                primary: Some((
                    if resuming {
                        "Resuming…"
                    } else if unresumable || self.resume_failed {
                        "Try again"
                    } else {
                        "Resume chat"
                    },
                    Press::Reconnect,
                    enabled,
                )),
                secondary: (unresumable && !resuming).then_some((
                    "Start a new chat",
                    Press::StartFresh,
                    enabled,
                )),
                primary_labels: &["Resume chat", "Resuming…", "Try again"],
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
                primary: Some(("Try again", Press::Reconnect, enabled)),
                secondary: Some(("Start a new chat", Press::StartFresh, enabled)),
                primary_labels: &[],
            };
        }
        if self.disconnected || !self.connected() {
            // The window is trying the connection again by itself (see
            // `reattach`); the button only saves the wait.
            let rejoin = if self.disconnected {
                self.rejoin
            } else {
                reattach::Rejoin::Left
            };
            return self.disconnected_offer(rejoin, self.reconnect_enabled(transitioning));
        }
        if self.session.owns_codex_listener() {
            // The notice above says how it ended, where that is known.
            let ended = snapshot.error.as_deref().is_some_and(|error| {
                error.starts_with(chat::failure::PROVIDER_EXITED)
                    || error.starts_with(chat::failure::PROVIDER_OUT_OF_MEMORY)
            });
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
                primary: Some(("Reconnect", Press::Reconnect, enabled)),
                secondary: None,
                primary_labels: &[],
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
            primary_labels: &[],
        }
    }

    /// Whether the notice over the composer says that the window is bringing
    /// this chat back, so its connecting isn't said again above it. There is
    /// no notice while it comes back quietly.
    pub(super) fn says_reconnecting(&self) -> bool {
        self.disconnected
            && self.rejoin.follows()
            && !self.reconnects_quietly()
            && self.start_blocked.is_none()
            && !self.resumes_in_place()
            && !self.shows_failed_connection()
            && !self.closed_elsewhere
            && self.view_refused.is_none()
            && !self.capacity_refused()
            && !self.missing_cli_failed()
            && !self.identity_refused()
            && self.auth_error().is_none()
    }

    /// What a card whose connection is lost offers while the window brings
    /// it back as `rejoin` says. `enabled`: its button can be pressed now.
    fn disconnected_offer(&self, rejoin: reattach::Rejoin, enabled: bool) -> Stopped {
        let provider = self.session.launch.provider.label();
        let has_draft = self.composer_has_draft();
        let and_draft = if has_draft {
            ", and your draft is kept"
        } else {
            ""
        };
        let semi_draft = if has_draft {
            "; your draft is kept"
        } else {
            ""
        };
        let sentence_draft = if has_draft {
            " Your draft is kept."
        } else {
            ""
        };
        match rejoin {
            // The window's banner says once what cannot be reached, and
            // pressing anything here could only fail the same way. The
            // pane rejoins by itself once it is back.
            reattach::Rejoin::OutOfReach => {
                return Stopped {
                    guidance: match crate::device::selected() {
                        Some(device) => format!(
                            "This chat reconnects once {} is back. {provider} may still be working there{and_draft}.",
                            device.name
                        ),
                        None => format!(
                            "This chat reconnects once cagents answers again.{sentence_draft}"
                        ),
                    },
                    primary: None,
                    secondary: None,
                    primary_labels: &[],
                };
            }
            // What it waited for answers again, and its attempt is
            // already on its way: a press would only make the same one. So it
            // is in the moment before anything is said of the loss.
            reattach::Rejoin::Quiet | reattach::Rejoin::Rejoining => {
                return Stopped {
                    guidance: format!(
                        "Reconnecting to this chat. {provider} may still be working{and_draft}."
                    ),
                    primary: None,
                    secondary: None,
                    primary_labels: &[],
                };
            }
            // Attaching again would find no daemon either; Reconnect is
            // the reader's go-ahead to start one there.
            reattach::Rejoin::DaemonStopped => {
                let device = crate::device::selected()
                    .map_or_else(|| "The device".to_owned(), |device| device.name.clone());
                return Stopped {
                    guidance: format!(
                        "{device} is back, but cagents isn't running there, so this chat couldn't rejoin. Reconnect starts cagents on {device} and opens this chat again{semi_draft}."
                    ),
                    primary: Some(("Reconnect", Press::Reconnect, enabled)),
                    secondary: None,
                    primary_labels: &["Reconnect", "Reconnect now"],
                };
            }
            reattach::Rejoin::Following | reattach::Rejoin::Lingering | reattach::Rejoin::Left => {}
        }
        let reattaching = rejoin.follows();
        // One this window never reached lost nothing here.
        let lost = self.handle().is_some();
        let guidance = if reattaching && !lost {
            format!(
                "This chat isn't connected yet. Reconnecting; {provider} may already be working{and_draft}."
            )
        } else if reattaching {
            format!(
                "Lost the connection to this chat. Reconnecting; {provider} may still be working{and_draft}."
            )
        } else {
            match (lost, self.sends_by_reconnecting_for(rejoin)) {
                (false, true) => {
                    format!("{provider} isn't connected. Send a message to continue.")
                }
                (false, false) => {
                    format!("{provider} isn't connected. Reconnect to continue{semi_draft}.")
                }
                (true, true) => format!(
                    "Lost the connection to this chat. {provider} may still be working. Send a message to continue."
                ),
                (true, false) => format!(
                    "Lost the connection to this chat. {provider} may still be working{semi_draft}."
                ),
            }
        };
        Stopped {
            guidance,
            primary: Some((
                if reattaching {
                    "Reconnect now"
                } else {
                    "Reconnect"
                },
                Press::Reconnect,
                enabled,
            )),
            secondary: None,
            primary_labels: &["Reconnect", "Reconnect now"],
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
        if let Some(reopen) = self.start_blocked {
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
                reattach::Rejoin::Rejoining | reattach::Rejoin::OutOfReach => true,
                _ => false,
            }
        {
            return Some((
                SendRefusal::Reconnecting,
                "This chat is reconnecting by itself. Send once it's back; your message is kept."
                    .into(),
            ));
        }
        if fresh_available && self.disconnected {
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
        if self.can_send_after_idle_resume()
            || self.sends_by_reconnecting()
            || self.sends_by_resuming_saved()
        {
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

    /// Whether sending in this chat connects it first, and delivers the
    /// message once it is back. Only where Reconnect alone would do: a chat
    /// that needs an answer of the reader's, or still holds a message whose
    /// connection was lost with it, asks for that first.
    pub(super) fn sends_by_reconnecting(&self) -> bool {
        self.sends_by_reconnecting_for(self.rejoin)
    }

    fn sends_by_reconnecting_for(&self, rejoin: reattach::Rejoin) -> bool {
        self.only_misses_its_connection()
            && matches!(
                rejoin,
                reattach::Rejoin::Left | reattach::Rejoin::Lingering | reattach::Rejoin::Quiet
            )
            && !self.provider_stopped()
            && self.snapshot.read_only_reason.is_none()
            && self.session.launch.session_id.is_some()
            && self.queued.is_none()
            // Those written while it connects go with the next one.
            && self
                .followups
                .iter()
                .all(|followup| followup.until_connected)
            // Reading further back in the saved conversation holds up nothing.
            && self.commands.only_reads_history()
    }

    /// Whether sending resumes this saved chat first, as its Resume chat does,
    /// and delivers the message once its provider is up.
    pub(super) fn sends_by_resuming_saved(&self) -> bool {
        self.has_connected_saved_history(&self.snapshot)
            && self.session.launch.session_id.is_some()
            && missing_folder(&self.snapshot).is_none()
            && !self.terminal_handoff_stopped
            && !self.closed_elsewhere
            && !self.is_draft()
            && self.start_blocked.is_none()
            && !self.capacity_refused()
            && !self.missing_cli_failed()
            && self.auth_error().is_none()
            && self.queued.is_none()
            && self.followups.is_empty()
            // Reading further back in the saved conversation holds up nothing.
            && self.commands.only_reads_history()
    }

    /// Whether the pane's own line above the composer says this chat isn't
    /// connected and leaves the way back to the reader. It then discloses why
    /// under Details, which the transcript would only repeat.
    pub(super) fn connection_offer_stands(&self) -> bool {
        self.only_misses_its_connection()
            && matches!(
                self.rejoin,
                reattach::Rejoin::Left | reattach::Rejoin::Lingering
            )
    }

    /// Whether this chat has lost its connection, and nothing else stands
    /// between it and going on.
    fn only_misses_its_connection(&self) -> bool {
        self.disconnected
            && !self.closed_elsewhere
            && !self.is_draft()
            && self.start_blocked.is_none()
            && !self.capacity_refused()
            && !self.missing_cli_failed()
            && self.auth_error().is_none()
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
        self.own_error().is_some() && (self.connection_offer_stands() || self.missing_cli_failed())
    }

    /// Why this chat isn't connected, where the pane's line speaks for it.
    pub(super) fn connection_failure(&self) -> Option<&failure::Incident> {
        self.connection_offer_stands()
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
            return Some(format!("Press Retry above, then {then}."));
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
    /// while a restart is the way back: every button gives that up.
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
        // While its connection is lost, the notice follows the window's
        // attempts from one wording to the next. Among the states that read
        // alike it keeps the footprint of the largest, so the transcript
        // above it doesn't move as the words change. It moves only when what
        // the reader can do changes: a button comes or goes, or Reconnect
        // comes to mean starting cagents on a device that is back without it.
        // The notice stays against the composer it is about. A disconnected
        // card reads no live saved history.
        if self.disconnected {
            if self.shows_failed_connection() {
                return self.connection_failed_card(shown(stopped));
            }
            let enabled = self.reconnect_enabled(transitioning);
            let outage = reattach::Rejoin::ALL
                .map(|rejoin| (rejoin, self.disconnected_offer(rejoin, enabled)));
            if outage.iter().any(|(_, state)| *state == stopped) {
                let alike = |rejoin, state: &Stopped| {
                    (state.acts(), rejoin == reattach::Rejoin::DaemonStopped)
                };
                let current = shown(stopped);
                let group = alike(self.rejoin, &current);
                // Sending connects it too, or the window does by itself, so
                // the button is no more than another way.
                let quiet = !group.1 && (self.rejoin.follows() || self.sends_by_reconnecting());
                let notice = |state, details| {
                    if quiet {
                        self.quiet_notice(state, details)
                    } else {
                        self.stopped_notice(state, details)
                    }
                };
                let mut states: Vec<Stopped> = Vec::with_capacity(outage.len());
                // One this window never reached has no attempts to follow.
                if self.handle().is_some() {
                    for (rejoin, state) in outage {
                        let state = shown(state);
                        if alike(rejoin, &state) == group && !states.contains(&state) {
                            states.push(state);
                        }
                    }
                }
                let failure = self.connection_failure();
                let line = crate::ui_controls::reserving(
                    notice(
                        current,
                        failure.map(|incident| self.diagnostics_toggle(incident)),
                    ),
                    // Details comes only once the attempts have a reason.
                    states.into_iter().map(|state| {
                        let details = state.acts().then(failure::diagnostics_room);
                        notice(state, details)
                    }),
                    cosmic::iced::alignment::Vertical::Bottom,
                );
                let Some((incident, details)) = failure.and_then(|incident| {
                    Some((incident, self.opened_diagnostics(incident, design::sunken)?))
                }) else {
                    return line;
                };
                return widget::container(
                    widget::column::with_children(vec![
                        line,
                        failure::notice_card(vec![
                            failure::card_text(self.connection_cause()),
                            details,
                        ]),
                    ])
                    .spacing(space::S),
                )
                .id(self.find_anchor(&format!("failure:{}", incident.key)))
                .into();
            }
        }
        self.stopped_notice(shown(stopped), None)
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
        if self.composer_has_draft() {
            said.push_str(" Nothing was sent. What you wrote is kept below.");
        }
        let again = stopped.primary.map(|(_, pressed, enabled)| {
            crate::ui_controls::button::primary("Reconnect")
                .description("Connects this chat again")
                .on_press_maybe(enabled.then(|| pressed.message(self.target)))
                .into()
        });
        let failure = self.connection_failure();
        let card = self.failure_card(
            crate::ui_controls::passive_icon(Icon::Warning, design::LEADING_ICON_SIZE),
            format!("{} didn't connect", self.session.launch.provider.label()),
            vec![failure::card_text(said)],
            again.into_iter().collect(),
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
    /// pane stays the primary action and `Try again` is withheld so the error
    /// and install/accounts action remain visible without offering a blocked
    /// retry. While `waiting_for_workspace` is true, `Try again` yields to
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
            format!(
                "{} isn't installed. Install it, then try again.",
                provider.label()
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
                action_button("Try again", primary)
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

    /// How `stopped` reads where nothing has to be pressed: one row while the
    /// guidance text keeps a legible measure beside the buttons, or the
    /// buttons stacked cleanly beneath it when the pane is narrow.
    pub(super) fn quiet_notice(
        &self,
        stopped: Stopped,
        details: Option<Element<'static, Message>>,
    ) -> Element<'_, Message> {
        /// Minimum width reserved for guidance text beside quiet action buttons
        /// before the buttons stack beneath the text.
        const MIN_TEXT_WIDTH: f32 = 160.0;

        let has_primary = stopped.primary.is_some();
        let mut controls: Vec<Element<'_, Message>> = stopped
            .primary
            .into_iter()
            .map(|(label, pressed, enabled)| {
                crate::ui_controls::button::secondary(label)
                    .keep_room_for(stopped.primary_labels.iter().copied())
                    .on_press_maybe(enabled.then(|| pressed.message(self.target)))
                    .into()
            })
            .collect();
        controls.extend(details);
        crate::ui_controls::labeled_controls(
            design::caption(stopped.guidance).width(Length::Fill),
            controls,
        )
        .min_label(MIN_TEXT_WIDTH)
        .spacing(space::S)
        .label_gap(space::S)
        .stacked_gap(space::XS)
        .stacked_align(cosmic::iced::alignment::Horizontal::Left)
        // Outdent only when the first stacked button is a transparent quiet
        // button (e.g. Details alone); a filled secondary button aligns flush.
        .stacked_outdent(if has_primary { 0.0 } else { space::M })
        .stack_if_shorter()
        .into()
    }

    /// How `stopped` reads above the composer: its guidance, then its
    /// buttons, with the `details` of the failure behind it last.
    pub(super) fn stopped_notice(
        &self,
        stopped: Stopped,
        details: Option<Element<'static, Message>>,
    ) -> Element<'_, Message> {
        let Stopped {
            guidance,
            primary,
            secondary,
            primary_labels,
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
                .keep_room_for(primary_labels.iter().copied())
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
        controls.extend(details);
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
            Some(("Resume chat", Press::ResumeSaved, true))
        );
        assert_eq!(stopped.secondary, None);
        assert!(runtime.sends_by_resuming_saved());
        assert!(runtime.send_refusal(false).is_none());
    }

    #[test]
    fn exited_live_codex_listener_without_read_only_reason_still_offers_reconnect() {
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
        assert_eq!(stopped.primary, Some(("Reconnect", Press::Reconnect, true)));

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
            assert_eq!(stopped.primary, Some(("Reconnect", Press::Reconnect, true)));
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
        assert_eq!(
            stopped.guidance,
            "Claude Code stopped. Send a message to continue."
        );
        assert_eq!(
            stopped.primary,
            Some(("Resume chat", Press::ResumeSaved, true))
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
            Some(("Resume chat", Press::ResumeSaved, true))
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
            Some(("Resume chat", Press::ResumeSaved, false))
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
            Some(("Resume chat", Press::ResumeSaved, false))
        );
        assert!(!runtime.sends_by_resuming_saved());
        assert_eq!(
            runtime.resume_saved_refusal().as_deref(),
            Some("Once the last thing you asked for has finished, try again.")
        );
        assert_eq!(runtime.readiness(false, false), Readiness::Cannot);
    }

    #[test]
    fn disconnected_offer_mentions_kept_draft_only_when_composer_has_one() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat_for_provider(&mut app, Provider::Codex, Some("codex-draft-gate"));
        {
            let runtime = chat_runtime_mut(&mut app, card);
            runtime.disconnected = true;
            runtime.rejoin = reattach::Rejoin::Following;
        }
        let runtime = chat_runtime(&app, card);
        let empty = runtime.disconnected_offer(reattach::Rejoin::Following, true);
        assert!(
            !empty.guidance.contains("draft is kept"),
            "empty composer must not claim a draft is kept: {}",
            empty.guidance
        );
        let out_of_reach = runtime.disconnected_offer(reattach::Rejoin::OutOfReach, false);
        assert!(
            !out_of_reach.guidance.contains("background service")
                && !out_of_reach.guidance.contains("draft is kept"),
            "{}",
            out_of_reach.guidance
        );

        chat_runtime_mut(&mut app, card).replace_draft(
            cosmic::widget::text_editor::Content::with_text("Follow-up note"),
        );
        let with_draft =
            chat_runtime(&app, card).disconnected_offer(reattach::Rejoin::Following, true);
        assert!(
            with_draft.guidance.contains("your draft is kept"),
            "non-empty draft should reassure the reader: {}",
            with_draft.guidance
        );
    }
}
