//! A conversation that goes on under another chat than the one its pane shows.
//!
//! A change of account can finish after its window stopped waiting for it, so
//! that the conversation runs there with no pane, and the daemon refuses to
//! start it a second time. The pane then takes the chat that runs.

use super::*;
use crate::chat::client::{LeftAlone, WhyLeft};

const STILL_CLOSING: &str = "This chat is still closing. Try again in a moment.";

const RUN_BY_AUTOMATION: &str =
    "An automation is running this chat, so it can’t open here. Try again once it has finished.";

pub(super) const WORKSPACE_LOADING: &str =
    "cagents is still loading your workspace. Try again in a moment.";

/// What a pane says in place of [`WORKSPACE_LOADING`] where the window makes
/// the start again (see `retry_starts_refused_while_loading`).
pub(super) const CONNECTS_ONCE_LOADED: &str =
    "cagents is still loading your workspace. This chat will connect once it has loaded.";

/// What a refused start looks for.
pub(super) struct MovedChat {
    source: chat::Session,
    /// The chats it doesn't take. Those of a channel being deleted count as
    /// closing.
    left: LeftAlone,
}

impl Cagents {
    /// What to look for if `card`'s conversation `source` can't start. Until
    /// the window has read which agents there are, a chat it finds could be an
    /// automation's, so none is taken. Nothing if it can't read them.
    pub(super) fn moved_chat(&self, card: CardId, source: &chat::Session) -> Option<MovedChat> {
        let read = self.workspace_model.identity != crate::workspace_model::NO_REGISTRY;
        if source.launch.session_id.is_none()
            || source.terminal.is_some()
            || !(read || self.shared_registry_connecting())
        {
            return None;
        }
        let saved = self
            .durable
            .cards
            .iter()
            .filter(|card| card.existence.is_open())
            .map(|card| (card.id, &card.kind));
        let shared = self
            .workspace_model
            .views
            .iter()
            .flat_map(|view| &view.panes)
            .map(|pane| (pane.id, &pane.kind));
        let mut closing = self.chats_still_closing().collect::<BTreeSet<_>>();
        // An automation's chat can run with no pane. An ordinary pane of it
        // wouldn't say whose it is, and would end the automation's agent as
        // it closes. Only the agent's own pane may show it.
        let automations = read.then(|| self.automation_chats_beside(card).collect::<BTreeSet<_>>());
        let mut shown = BTreeSet::new();
        let deleting = self
            .durable
            .channels
            .iter()
            .filter(|channel| self.channel_ui.is_deleting(channel.id))
            .flat_map(|channel| &channel.cards)
            .collect::<BTreeSet<_>>();
        for (other, kind) in saved.chain(shared) {
            let CardKind::Chat(session) = kind else {
                continue;
            };
            if other == card
                || closing.contains(&session.id)
                || shown.contains(&session.id)
                || automations
                    .as_ref()
                    .is_some_and(|chats| chats.contains(&session.id))
            {
                continue;
            }
            if deleting.contains(&other) {
                closing.insert(session.id);
                continue;
            }
            // The shared view can list a pane for a while after it closed.
            if !self.closed_here(other) {
                shown.insert(session.id);
            } else if self.gives_up_chat_of(other) {
                closing.insert(session.id);
            }
        }
        Some(MovedChat {
            source: source.clone(),
            left: LeftAlone {
                shown,
                closing,
                automations,
            },
        })
    }

    /// The chats open automation agents run, but for the agent whose own pane
    /// `card` is.
    fn automation_chats_beside(&self, card: CardId) -> impl Iterator<Item = TerminalId> {
        use crate::agent_execution::{HostedSession, Origin};
        self.workspace_model
            .agents
            .iter()
            .chain(self.withdrawn_automation_agents())
            .filter(move |agent| {
                !agent.closed
                    && matches!(agent.origin, Origin::Automation { .. })
                    && CardId::from_uuid(agent.id.as_uuid()) != card
            })
            .filter_map(|agent| match &agent.session {
                Some(HostedSession::Chat(session)) => Some(session.id),
                _ => None,
            })
    }

    /// `found`, which the start of `asked` in `card` came back with, unless an
    /// automation turned out to run it while the start was under way. That
    /// chat is only let go of here, and runs on.
    pub(super) fn unless_an_automation_runs(
        &self,
        card: CardId,
        asked: &chat::Session,
        found: Arc<ClientHandle>,
    ) -> Result<Arc<ClientHandle>, chat::StartFailure> {
        let id = found.session().id;
        if ran_already(&found, asked) && self.automation_chats_beside(card).any(|chat| chat == id) {
            return Err(chat::StartFailure::retry(RUN_BY_AUTOMATION));
        }
        Ok(found)
    }

    /// Makes each start again that was refused only because the workspace was
    /// still loading ([`WORKSPACE_LOADING`]). Once the workspace has loaded, or
    /// can't, a start isn't refused for that.
    pub(in crate::app) fn retry_starts_refused_while_loading(&mut self) -> Task<Message> {
        if self.chat_ui.refused_while_loading.is_empty()
            || self.shared_registry_connecting()
            || self.workspace_write_held()
        {
            return Task::none();
        }
        let refused = std::mem::take(&mut self.chat_ui.refused_while_loading);
        Task::batch(
            refused
                .into_iter()
                .map(|card| self.start_again_once_loaded(card))
                .collect::<Vec<_>>(),
        )
    }

    /// Starts `card` as its pane's own button would. Only the daemon starts an
    /// open agent's provider, so that agent's pane just joins it.
    fn start_again_once_loaded(&mut self, card: CardId) -> Task<Message> {
        match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) if runtime.disconnected => {
                let (target, session) = (runtime.target, runtime.session.clone());
                let attaching_files = runtime.reconnect_attachment_refusal().is_some();
                let agents = self.chat_runs_as_open_agent(card, &session);
                if (agents || attaching_files)
                    && let Some(task) = self.reattach_afresh(card, Instant::now())
                {
                    return task;
                }
                if agents {
                    return self.start_chat(
                        card,
                        session,
                        chat::Intent::RestoreExisting,
                        None,
                        false,
                    );
                }
                self.handle_chat_ui(Action::Reconnect(target))
            }
            Some(CardRuntime::Chat(runtime)) if runtime.resume_failed => {
                let target = runtime.target;
                self.handle_chat_ui(Action::Reconnect(target))
            }
            Some(CardRuntime::Failed(_)) => {
                let agents = self.card_state(card).is_some_and(|state| {
                    matches!(&state.kind, CardKind::Chat(session)
                        if self.chat_runs_as_open_agent(card, session))
                });
                self.retry_card_as(card, agents.then_some(chat::Intent::RestoreExisting))
            }
            _ => Task::none(),
        }
    }

    /// Whether what the closed pane `card` leaves running isn't settled yet.
    fn gives_up_chat_of(&self, card: CardId) -> bool {
        self.chat_ui
            .abandoned
            .keys()
            .chain(&self.chat_ui.retiring)
            .any(|target| target.card == card)
    }

    /// The account of the chat that `ready` attached, where it ran before the
    /// start of `target` asked for it.
    pub(super) fn moved_chat_account(&self, target: Target, ready: &Ready) -> Option<String> {
        let attempt = self
            .chat_ui
            .attempt(target.card)
            .filter(|attempt| attempt.target == target)?;
        let handle = ready.attached()?;
        ran_already(&handle, &attempt.session).then(|| {
            let launch = handle.session().launch;
            self.chat_account_name(launch.provider, &launch.recipe)
                .unwrap_or("another account")
                .to_owned()
        })
    }

    /// Nothing written for the chat the pane showed goes by itself to the one
    /// it now shows, on an account the person didn't choose for it: what
    /// waited comes back to the composer, also the app's own message to go on
    /// with stopped work, which it offers only once. The pane says so, and
    /// also where it runs when that isn't the account of `asked`. `kept_send`
    /// says whether a message that was being sent already stayed there, and
    /// `moved` whether the chat runs on another account than the pane's.
    pub(super) fn keep_waiting_from_moved_chat(
        &mut self,
        target: Target,
        asked: &chat::Session,
        kept_send: bool,
        moved: bool,
    ) {
        if self.chat_card_runtime_mut(target).is_none() {
            return;
        }
        let resume = self.chat_ui.held_for_start.remove(&target.card);
        let held = self.chat_ui.held_for_update.remove(&target.card);
        self.chat_ui.resuming_on_attach.remove(&target.card);
        let Some(runtime) = self.chat_card_runtime_mut(target) else {
            return;
        };
        if let Some(resume) = resume {
            runtime.hold_update_resume(resume);
        }
        if let Some(held) = held {
            runtime.hold_update_prompts(held);
        }
        let doubtful = runtime.holds_maybe_sent();
        runtime.resume_guards.clear();
        let returned = runtime.return_followups();
        let _ = runtime.present();
        let running = runtime.session.launch.clone();
        if returned {
            self.persist();
        }
        let another_asked = self.chat_account(asked.launch.provider, &asked.launch.recipe)
            != self.chat_account(running.provider, &running.recipe);
        if !moved {
            // The person can have chosen another account for it meanwhile.
            let ran = if another_asked {
                let account = self
                    .chat_account_name(running.provider, &running.recipe)
                    .unwrap_or("its own account");
                format!("This chat was already running on {account}, so it stays there.")
            } else {
                "This chat was already running.".to_owned()
            };
            if doubtful {
                self.say_in_chat(
                    target.card,
                    format!(
                        "{ran} Some of what’s in the message box may have been sent before. \
                         Check the chat before you send it."
                    ),
                );
            } else if returned || kept_send {
                self.say_in_chat(target.card, format!("Your message wasn’t sent. {ran}"));
            } else if another_asked {
                self.say_in_chat(target.card, ran);
            }
            return;
        }
        if !doubtful && (returned || kept_send) {
            self.note_cancelled_account_send(target);
            return;
        }
        if doubtful || another_asked {
            let account = self
                .chat_account_name(running.provider, &running.recipe)
                .unwrap_or("another account")
                .to_owned();
            self.say_in_chat(
                target.card,
                if doubtful {
                    format!(
                        "This chat already moved to {account}. Some of what’s in the message box \
                         may have been sent before that. Check the chat before you send it."
                    )
                } else {
                    format!("This chat already moved to {account}.")
                },
            );
        }
    }
}

/// Whether `handle` attached a chat that ran before the start of `asked`,
/// which that start found (`MovedChat`) rather than made.
pub(super) fn ran_already(handle: &ClientHandle, asked: &chat::Session) -> bool {
    handle.authenticated_upgrade_recovery().is_none()
        && handle.resumed_from().is_none()
        && chat::runs_elsewhere(asked, &[handle.session()]).is_some()
}

impl MovedChat {
    /// Attaches the conversation where it already runs, or gives back why it
    /// was `refused`. Another try or another account can't bring back one that
    /// runs elsewhere, so only the refusals that offer those look.
    pub(super) fn instead_of(
        self,
        refused: chat::StartFailure,
        endpoint: super::super::device_keys::PaneEndpoint,
        wake: impl Fn(Wake) + Send + Sync + 'static,
    ) -> Result<ClientHandle, chat::StartFailure> {
        if !matches!(
            refused.recovery,
            chat::Recovery::Retry | chat::Recovery::Blocked | chat::Recovery::Account(_)
        ) {
            return Err(refused);
        }
        let Ok(endpoint) = endpoint else {
            return Err(refused);
        };
        match ClientHandle::attach_where_it_runs(endpoint, &self.source, &self.left, wake) {
            Some(Ok(handle)) => Ok(handle),
            Some(Err(why)) => Err(chat::StartFailure::retry(said_of(why))),
            None => Err(refused),
        }
    }
}

/// What the pane says of the chat it found and left where it runs.
fn said_of(why: WhyLeft) -> &'static str {
    match why {
        WhyLeft::Closing => STILL_CLOSING,
        WhyLeft::Automation => RUN_BY_AUTOMATION,
        WhyLeft::AgentsUnread => WORKSPACE_LOADING,
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{
        KNOWN_THREAD, account_commit_reply, answer_start, chat_runtime, chat_runtime_attempt,
        flush_session, in_isolated_child, live_app_for, live_chat, open_session_at, visible_text,
    };
    use super::*;

    /// `source`'s conversation as it runs on another account.
    fn running_elsewhere(source: &chat::Session, home: &str) -> chat::Session {
        let mut moved = source.account_successor();
        moved
            .launch
            .recipe
            .environment
            .insert("CLAUDE_CONFIG_DIR".into(), home.into());
        moved.proof = source.proof.clone();
        assert!(chat::is_account_recovery(source, &moved));
        moved
    }

    fn attached(session: &chat::Session) -> Arc<ClientHandle> {
        Arc::new(ClientHandle::fixture(
            session.clone(),
            Snapshot {
                session_id: session.launch.session_id.clone(),
                ready: true,
                ..Snapshot::default()
            },
        ))
    }

    /// A saved chat with something typed.
    fn saved(directory: &std::path::Path) -> (Cagents, CardId, Target, chat::Session) {
        saved_as(directory, |_| {})
    }

    fn saved_as(
        directory: &std::path::Path,
        change: impl FnOnce(&mut chat::Session),
    ) -> (Cagents, CardId, Target, chat::Session) {
        let (mut app, card, target) = live_app_for(Provider::Claude, Some(KNOWN_THREAD));
        let runtime = app.chat_runtime_mut(target).unwrap();
        change(&mut runtime.session);
        let source = runtime.session.clone();
        app.install_chat_session(card, source.clone());
        app.chat_runtime_mut(target)
            .unwrap()
            .replace_draft(text_editor::Content::with_text("Keep this message"));
        open_session_at(&mut app, directory.join("state.sqlite3"), "moved-chat");
        app.persist();
        flush_session(&app);
        (app, card, target, source)
    }

    /// A saved chat whose person sent something, which is resuming it, with
    /// another message queued behind that.
    fn resuming(directory: &std::path::Path) -> (Cagents, CardId, chat::Session) {
        resuming_as(directory, |_| {})
    }

    fn resuming_as(
        directory: &std::path::Path,
        change: impl FnOnce(&mut chat::Session),
    ) -> (Cagents, CardId, chat::Session) {
        let (mut app, card, target, source) = saved_as(directory, change);
        app.chat_runtime_mut(target)
            .unwrap()
            .hold_followup("And then this".into());
        drop(app.start_chat_with_admission(
            card,
            source.clone(),
            chat::Intent::Resume,
            None,
            false,
            None,
            None,
            None,
            false,
        ));
        let revision = chat_runtime(&app, card).revision;
        app.run_once_started(
            target,
            IdleResumeAction::Submit {
                revision,
                mode: PromptMode::Send,
            },
            true,
        );
        assert!(chat_runtime(&app, card).idle_resume.is_some());
        (app, card, source)
    }

    /// `card`'s start found `moved`, and the pane was saved with it.
    fn take_over(app: &mut Cagents, card: CardId, moved: &chat::Session) {
        let target = chat_runtime_attempt(app, card);
        let reply = account_commit_reply(app.update(Message::ChatUi(Action::Ready(
            target,
            Ready(Arc::new(Mutex::new(Some(Ok(attached(moved)))))),
        ))));
        drop(app.update(reply));
        assert_eq!(
            app.card_state(card).unwrap().kind,
            CardKind::Chat(moved.clone())
        );
    }

    /// The app offers to go on with stopped work only once, so its message
    /// comes to the composer with the rest: the chat may stand idle.
    #[test]
    fn the_message_to_resume_stopped_work_comes_to_the_composer() {
        for before_attach in [true, false] {
            let directory = tempfile::tempdir().unwrap();
            let (mut app, card, source) = resuming(directory.path());
            let resume = HeldUpdateResume {
                text: "Continue where you stopped.".into(),
                point: None,
            };
            if before_attach {
                app.chat_ui.held_for_start.insert(card, resume);
            } else {
                let target = chat_runtime(&app, card).target;
                app.chat_runtime_mut(target)
                    .unwrap()
                    .hold_update_resume(resume);
            }
            take_over(
                &mut app,
                card,
                &running_elsewhere(&source, "/other-account"),
            );

            assert!(!app.chat_ui.held_for_start.contains_key(&card));
            let runtime = chat_runtime(&app, card);
            assert!(runtime.commands.is_idle(), "it was sent by itself");
            assert!(runtime.followups.is_empty());
            let kept = runtime.composer.text();
            for text in [
                "Continue where you stopped.",
                "And then this",
                "Keep this message",
            ] {
                assert!(kept.contains(text), "{kept}");
            }
        }
    }

    /// What an earlier window may have sent isn't said to be unsent.
    #[test]
    fn a_message_the_moved_chat_may_have_is_to_be_checked_first() {
        use crate::model::{HeldFor, UpdateHeldPrompt};
        for (held_for, unsent, doubtful) in [
            (HeldFor::Check, false, true),
            (HeldFor::Turn, false, true),
            (HeldFor::Turn, true, false),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let (mut app, card, source) = resuming(directory.path());
            app.chat_ui.held_for_update.insert(
                card,
                vec![UpdateHeldPrompt {
                    text: "Saved by an earlier window".into(),
                    held_for,
                    unsent,
                    ..Default::default()
                }],
            );
            take_over(
                &mut app,
                card,
                &running_elsewhere(&source, "/other-account"),
            );

            let runtime = chat_runtime(&app, card);
            assert!(runtime.commands.is_idle(), "it was sent by itself");
            let kept = runtime.composer.text();
            assert!(kept.contains("Saved by an earlier window"), "{kept}");
            let note = runtime.composer_note().unwrap_or_default();
            assert_eq!(note.contains("may have been sent"), doubtful, "{note}");
            assert_eq!(note.contains("wasn’t sent"), !doubtful, "{note}");
        }
    }

    /// The pane shows the chat that runs, saved as after any change of
    /// account, and what the person typed waits for them.
    #[test]
    fn a_resume_takes_over_the_chat_that_runs_without_sending() {
        let directory = tempfile::tempdir().unwrap();
        let (mut app, card, source) = resuming(directory.path());
        let moved = running_elsewhere(&source, "/other-account");
        let handle = attached(&moved);
        let target = chat_runtime_attempt(&app, card);
        let reply = account_commit_reply(app.update(Message::ChatUi(Action::Ready(
            target,
            Ready(Arc::new(Mutex::new(Some(Ok(Arc::clone(&handle)))))),
        ))));
        assert!(matches!(
            &reply,
            Message::ChatUi(Action::AccountCommitted(_, _, Ok(())))
        ));
        drop(app.update(reply));

        assert_eq!(app.card_state(card).unwrap().kind, CardKind::Chat(moved));
        assert!(!app.chat_start_pending(card));
        assert!(app.chat_ui.retiring.is_empty());
        let runtime = chat_runtime(&app, card);
        assert!(Arc::ptr_eq(runtime.handle().unwrap(), &handle));
        assert!(runtime.followups.is_empty());
        let kept = runtime.composer.text();
        assert!(
            kept.contains("Keep this message") && kept.contains("And then this"),
            "{kept}"
        );
        assert!(runtime.commands.is_idle(), "the message was sent by itself");
        assert!(runtime.idle_resume.is_none());
        let note = runtime.composer_note().unwrap_or_default();
        assert!(note.starts_with("Your message wasn’t sent."), "{note}");
    }

    /// The history of a chat that changed accounts is listed on both. The pane
    /// opened from the account it runs on now shows the chat that runs, with
    /// that chat's own launch options, and doesn't say it moved.
    #[test]
    fn a_resume_on_the_account_the_chat_runs_on_takes_it_over() {
        use crate::model::{HeldFor, UpdateHeldPrompt};
        for doubtful in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let mut proof = None;
            let (mut app, card, source) = resuming_as(directory.path(), |session| {
                proof = session.proof.take();
                let environment = &mut session.launch.recipe.environment;
                environment.insert("HOME".into(), "/home/fixture".into());
                environment.insert("CLAUDE_CONFIG_DIR".into(), "/other-account".into());
            });
            if doubtful {
                app.chat_ui.held_for_update.insert(
                    card,
                    vec![UpdateHeldPrompt {
                        text: "Saved by an earlier window".into(),
                        held_for: HeldFor::Check,
                        ..Default::default()
                    }],
                );
            }
            let mut running = source.account_successor();
            running
                .launch
                .recipe
                .arguments
                .extend(["--model".into(), "opus".into()]);
            running.proof = proof;
            assert!(!chat::is_account_recovery(&source, &running));
            take_over(&mut app, card, &running);

            let runtime = chat_runtime(&app, card);
            assert_eq!(runtime.session.id, running.id);
            assert!(runtime.commands.is_idle(), "it was sent by itself");
            assert!(runtime.composer.text().contains("And then this"));
            let note = runtime.composer_note().unwrap_or_default();
            assert!(note.contains("already running"), "{note}");
            assert!(!note.contains("moved"), "{note}");
            assert_eq!(note.contains("may have been sent"), doubtful, "{note}");
        }
    }

    /// Choosing an account can find the chat on yet another. The pane shows it
    /// there and says so, and what waited to go isn't sent there either.
    #[test]
    fn a_choice_of_account_says_where_the_chat_already_went() {
        for waiting in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let (mut app, card, target, source) = saved(directory.path());
            if waiting {
                app.chat_runtime_mut(target)
                    .unwrap()
                    .hold_followup("And then this".into());
            }
            let chosen = app.account_ui.add_managed_fixture(Provider::Claude, 105);
            let other = app.account_ui.add_managed_fixture(Provider::Claude, 106);
            let mut moved = source.account_successor();
            bind_chat_account(
                &mut moved.launch.recipe,
                &app.known_account(&other).unwrap(),
            )
            .unwrap();
            account::routing::Hold::Pinned.record(&mut moved.launch.recipe);
            moved.proof = source.proof.clone();
            let name = app
                .chat_account_name(Provider::Claude, &moved.launch.recipe)
                .expect("a known account")
                .to_owned();

            app.chat_ui.removed_accounts.insert(card);
            drop(app.update(Message::ChatUi(Action::RecoverAccount(card, chosen))));
            let target = chat_runtime_attempt(&app, card);
            let reply = account_commit_reply(app.update(Message::ChatUi(Action::Ready(
                target,
                Ready(Arc::new(Mutex::new(Some(Ok(attached(&moved)))))),
            ))));
            drop(app.update(reply));

            assert_eq!(app.card_state(card).unwrap().kind, CardKind::Chat(moved));
            let runtime = chat_runtime(&app, card);
            assert!(runtime.commands.is_idle(), "a message was sent by itself");
            assert!(runtime.followups.is_empty());
            assert_eq!(runtime.composer.text().contains("And then this"), waiting);
            let told = format!("This chat already moved to {name}.");
            let note = runtime.composer_note().unwrap_or_default();
            assert!(note.ends_with(&told), "{note}");
            assert_eq!(note.starts_with("Your message wasn’t sent."), waiting);
        }
    }

    /// Choosing another account for a reopened chat can find it running on
    /// its own. The pane says that it stays there.
    #[test]
    fn a_choice_of_account_says_that_the_chat_stays_where_it_runs() {
        for waiting in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let mut proof = None;
            let (mut app, card, target, _) = saved_as(directory.path(), |session| {
                proof = session.proof.take();
                let environment = &mut session.launch.recipe.environment;
                environment.insert("HOME".into(), "/home/fixture".into());
            });
            if waiting {
                app.chat_runtime_mut(target)
                    .unwrap()
                    .hold_followup("And then this".into());
            }
            let own = app.account_ui.add_managed_fixture(Provider::Claude, 107);
            let chosen = app.account_ui.add_managed_fixture(Provider::Claude, 108);
            let mut source = chat_runtime(&app, card).session.clone();
            bind_chat_account(&mut source.launch.recipe, &app.known_account(&own).unwrap())
                .unwrap();
            app.chat_runtime_mut(target).unwrap().session = source.clone();
            app.install_chat_session(card, source.clone());
            app.persist();
            flush_session(&app);
            let name = app
                .chat_account_name(Provider::Claude, &source.launch.recipe)
                .expect("a known account")
                .to_owned();
            let mut running = source.account_successor();
            running
                .launch
                .recipe
                .arguments
                .extend(["--model".into(), "opus".into()]);
            running.proof = proof;
            assert!(!chat::is_account_recovery(&source, &running));

            app.chat_ui.removed_accounts.insert(card);
            drop(app.update(Message::ChatUi(Action::RecoverAccount(card, chosen))));
            take_over(&mut app, card, &running);

            let runtime = chat_runtime(&app, card);
            assert!(runtime.commands.is_idle(), "a message was sent by itself");
            let told = format!("This chat was already running on {name}, so it stays there.");
            let note = runtime.composer_note().unwrap_or_default();
            assert!(note.ends_with(&told), "{note}");
            assert_eq!(note.starts_with("Your message wasn’t sent."), waiting);
        }
    }

    /// Closing the pane while it attaches a chat that ran before leaves that
    /// chat running: the pane may already be open again and attaching it, or
    /// an agent this window hasn't heard of may work in it. One the pane
    /// started itself ends with it.
    #[test]
    fn closing_a_pane_as_it_attaches_ends_only_a_chat_it_started() {
        for found in [true, false] {
            let directory = tempfile::tempdir().unwrap();
            let (mut app, card, source) = resuming(directory.path());
            let target = chat_runtime_attempt(&app, card);
            app.chat_abandon_start(card);
            assert!(app.chat_ui.abandoned.contains_key(&target));
            let started = if found {
                running_elsewhere(&source, "/other-account")
            } else {
                source
            };
            drop(app.update(Message::ChatUi(Action::Ready(
                target,
                Ready(Arc::new(Mutex::new(Some(Ok(attached(&started)))))),
            ))));
            assert!(app.chat_ui.abandoned.is_empty());
            assert_eq!(app.chat_ui.retiring.is_empty(), found);
        }
    }

    /// Closing the pane while it is saved with the chat it found can be why
    /// that fails. It then leaves that chat running as before the save, and
    /// the original, which never ran again, has nothing to close.
    #[test]
    fn closing_a_pane_as_it_is_saved_leaves_the_chat_running() {
        let directory = tempfile::tempdir().unwrap();
        let (mut app, card, source) = resuming(directory.path());
        let moved = running_elsewhere(&source, "/other-account");
        let target = chat_runtime_attempt(&app, card);
        let reply = account_commit_reply(app.update(Message::ChatUi(Action::Ready(
            target,
            Ready(Arc::new(Mutex::new(Some(Ok(attached(&moved)))))),
        ))));
        let Message::ChatUi(Action::AccountCommitted(_, ready, _)) = reply else {
            panic!("the pane wasn't being saved");
        };
        app.chat_abandon_start(card);
        assert!(app.chat_ui.abandoned.contains_key(&target));
        drop(app.update(Message::ChatUi(Action::AccountCommitted(
            target,
            ready,
            Err("The pane is closed".into()),
        ))));
        assert!(app.chat_ui.abandoned.is_empty());
        assert!(app.chat_ui.retiring.is_empty());
    }

    /// The chat ran before the pane asked for it. A pane that can't take it
    /// leaves it running, and doesn't call its own account gone.
    #[test]
    fn a_pane_that_cannot_take_the_running_chat_leaves_it_alone() {
        for shows_another in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let (mut app, card, source) = resuming(directory.path());
            let handle = attached(&running_elsewhere(&source, "/other-account"));
            let target = chat_runtime_attempt(&app, card);
            let third = running_elsewhere(&source, "/third-account");
            let ready = Action::Ready(target, Ready(Arc::new(Mutex::new(Some(Ok(handle))))));
            if shows_another {
                app.card_state_mut(card).unwrap().kind = CardKind::Chat(third.clone());
                drop(app.update(Message::ChatUi(ready)));
                assert_eq!(app.card_state(card).unwrap().kind, CardKind::Chat(third));
            } else {
                // Another window saved the pane first.
                let store = app.session.as_ref().unwrap().operation_store();
                store.rebind_chat_account(card, &source, &third).unwrap();
                let reply = account_commit_reply(app.update(Message::ChatUi(ready)));
                assert!(matches!(
                    &reply,
                    Message::ChatUi(Action::AccountCommitted(_, _, Err(_)))
                ));
                drop(app.update(reply));
                assert_eq!(app.card_state(card).unwrap().kind, CardKind::Chat(source));
                let error = chat_runtime(&app, card).error.clone().unwrap_or_default();
                assert!(
                    error.starts_with("This chat runs on another account now, but its pane"),
                    "{error}"
                );
            }
            assert!(app.chat_ui.retiring.is_empty(), "{shows_another}");
            assert!(!app.chat_ui.removed_accounts.contains(&card));
        }
    }

    /// A chat another pane shows is that pane's.
    #[test]
    fn a_chat_open_in_another_pane_is_not_looked_for() {
        let (mut app, card, _) = live_app_for(Provider::Claude, Some(KNOWN_THREAD));
        let other = live_chat(&mut app, Some("another-conversation"));
        app.workspace_model.identity = uuid::Uuid::new_v4();
        let source = chat_runtime(&app, card).session.clone();
        let shown = app.moved_chat(card, &source).unwrap().left.shown;
        assert!(shown.contains(&chat_runtime(&app, other).session.id));
        assert!(!shown.contains(&source.id));

        // It closed here, and only the shared view lists it still.
        let id = chat_runtime(&app, other).session.id;
        let pane =
            crate::workspace_model::views::Pane::from_card(app.card_state(other).unwrap(), None)
                .unwrap();
        let mut view = crate::workspace_model::views::View::empty(
            crate::workspace_model::views::Scope::Worktree {
                repository: "/repo/.git".into(),
                path: "/repo".into(),
            },
        );
        view.panes.push(pane);
        app.workspace_model.views.push(view);
        app.card_state_mut(other).unwrap().existence = crate::model::Existence::Closed {
            tombstone: crate::model::Tombstone {
                operation_id: None,
                closed_at_unix_ms: 1,
                reason: None,
            },
        };
        let left = app.moved_chat(card, &source).unwrap().left;
        assert!(!left.shown.contains(&id) && !left.closing.contains(&id));
        // What its pane started or attached isn't settled.
        let target = app.chat_ui.next_target(other);
        app.chat_ui.retiring.insert(target);
        let ending = app.moved_chat(card, &source).unwrap().left;
        assert!(!ending.shown.contains(&id) && ending.closing.contains(&id));

        let mut unnamed = source;
        unnamed.launch.session_id = None;
        assert!(app.moved_chat(card, &unnamed).is_none());
    }

    /// An automation's chat runs with no pane. A row of its conversation is
    /// refused, and says that an automation runs it, rather than shown in a
    /// pane that doesn't say whose it is. Only the agent's own pane, or
    /// anyone's once a person took the agent over, may show it.
    #[test]
    fn a_chat_an_automation_runs_is_not_looked_for() {
        use crate::agent_execution::{HostedSession, Origin};
        let (mut app, card, _) = live_app_for(Provider::Claude, Some(KNOWN_THREAD));
        let source = chat_runtime(&app, card).session.clone();
        let running = source.account_successor();
        let agent = crate::app::channel_ui::close_tests::agent(&running);
        assert_eq!(agent.session, Some(HostedSession::Chat(running.clone())));
        app.workspace_model.identity = uuid::Uuid::new_v4();
        app.workspace_model.agents.push(agent);
        let automation = |app: &Cagents| {
            let left = app.moved_chat(card, &source).unwrap().left;
            assert!(!left.closing.contains(&running.id));
            assert!(!left.shown.contains(&running.id));
            left.automations.unwrap().contains(&running.id)
        };
        assert!(automation(&app), "it isn't this pane's");
        assert_eq!(said_of(WhyLeft::Automation), RUN_BY_AUTOMATION);

        let own = crate::model::AgentId::from_uuid(card.as_uuid());
        let other = std::mem::replace(&mut app.workspace_model.agents[0].id, own);
        assert!(!automation(&app), "the agent's own pane");
        app.workspace_model.agents[0].id = other;

        app.workspace_model.agents[0].closed = true;
        assert!(!automation(&app), "it ended");
        app.workspace_model.agents[0].closed = false;
        app.workspace_model.agents[0].origin = Origin::User;
        assert!(!automation(&app), "a person took it over");
    }

    /// Before the window has read the shared workspace it knows of no agents,
    /// so it can't tell whose a chat is, takes none, and says that it is still
    /// loading. One that can't read the workspace doesn't say so for ever.
    #[test]
    fn no_chat_is_taken_before_the_agents_are_known() {
        let (mut app, card, _) = live_app_for(Provider::Claude, Some(KNOWN_THREAD));
        let source = chat_runtime(&app, card).session.clone();
        app.workspace_model.identity = crate::workspace_model::NO_REGISTRY;
        app.shared_views.registry_unavailable = false;
        let found = app.moved_chat(card, &source).unwrap();
        assert_eq!(found.left.automations, None);
        assert_eq!(said_of(WhyLeft::AgentsUnread), WORKSPACE_LOADING);
        app.shared_views.registry_unavailable = true;
        assert!(app.moved_chat(card, &source).is_none());
        app.workspace_model.identity = uuid::Uuid::new_v4();
        let found = app.moved_chat(card, &source).unwrap();
        assert_eq!(found.left.automations, Some(BTreeSet::new()));
    }

    /// Answers one request each from `peers` windows for the chats that run.
    fn lists_running(running: chat::Session, peers: usize) -> std::thread::JoinHandle<()> {
        use crate::terminal_ipc::{
            ClientEnvelope, ClientRequest, PROTOCOL_VERSION, ServerEnvelope, ServerMessage,
            ServerResponse, read_frame, write_frame,
        };
        let socket = crate::device::DeviceEndpoint::LOCAL
            .existing_socket_path()
            .unwrap();
        std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        std::thread::spawn(move || {
            let proof = running.proof.clone().unwrap();
            for _ in 0..peers {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                for listing in [false, true] {
                    let request = read_frame::<ClientEnvelope>(&mut stream).unwrap().unwrap();
                    let response = if listing {
                        assert_eq!(request.request, ClientRequest::ChatList);
                        ServerResponse::ChatListed {
                            sessions: vec![running.clone()],
                        }
                    } else {
                        assert!(matches!(request.request, ClientRequest::Connect { .. }));
                        ServerResponse::Connected {
                            proof: proof.clone(),
                            resumed: Vec::new(),
                        }
                    };
                    write_frame(
                        &mut stream,
                        &ServerEnvelope {
                            version: PROTOCOL_VERSION,
                            request_id: Some(request.request_id),
                            proof: proof.clone(),
                            message: ServerMessage::Response { response },
                        },
                    )
                    .unwrap();
                }
            }
        })
    }

    /// The pane a person tried to connect says why the chat it found isn't
    /// opened there, in place of what the background service answered.
    #[test]
    fn a_refused_start_says_in_its_pane_why_the_running_chat_stays_away() {
        if in_isolated_child(
            "app::chat_ui::moved_chat::tests::a_refused_start_says_in_its_pane_why_the_running_chat_stays_away",
        ) {
            return;
        }
        const REFUSED: &str =
            "This exact conversation already owns work; attach to its existing chat";
        let (mut app, card, target) = live_app_for(Provider::Claude, Some(KNOWN_THREAD));
        let source = chat_runtime(&app, card).session.clone();
        let running = running_elsewhere(&source, "/other-account");
        app.workspace_model
            .agents
            .push(crate::app::channel_ui::close_tests::agent(&running));
        app.shared_views.registry_unavailable = false;
        let service = lists_running(running, 2);
        app.chat_runtime_mut(target).unwrap().set_disconnected(true);
        for (identity, says) in [
            (crate::workspace_model::NO_REGISTRY, CONNECTS_ONCE_LOADED),
            (uuid::Uuid::new_v4(), RUN_BY_AUTOMATION),
        ] {
            app.workspace_model.identity = identity;
            let target = chat_runtime(&app, card).target;
            drop(app.update(Message::ChatUi(Action::Reconnect(target))));
            let attempt = chat_runtime_attempt(&app, card);
            let answer = app
                .moved_chat(card, &source)
                .unwrap()
                .instead_of(
                    chat::StartFailure::retry(REFUSED),
                    Ok(crate::device::DeviceEndpoint::LOCAL),
                    |_| {},
                )
                .map(Arc::new);
            assert!(answer.is_err(), "the chat was attached");
            answer_start(&mut app, attempt, answer);

            assert!(!app.chat_start_pending(card));
            let shown = visible_text(&app, card).join("\n");
            assert!(shown.contains(says), "{shown}");
            assert!(!shown.contains("already owns work"), "{shown}");
        }
        service.join().unwrap();
    }

    /// A start refused only because the workspace was loading is made again
    /// once, when that ends, also if it ended before the refusal came or the
    /// workspace can't be read at all.
    #[test]
    fn a_start_refused_while_the_workspace_loaded_is_made_again_once() {
        for (loads, before_the_answer) in [(true, false), (true, true), (false, false)] {
            let (mut app, card, _) = live_app_for(Provider::Claude, Some(KNOWN_THREAD));
            let source = chat_runtime(&app, card).session.clone();
            app.workspace_model.identity = crate::workspace_model::NO_REGISTRY;
            app.shared_views.registry_unavailable = false;
            let end_loading = |app: &mut Cagents| {
                if loads {
                    app.workspace_model.identity = uuid::Uuid::new_v4();
                } else {
                    app.shared_views.registry_unavailable = true;
                }
            };
            let refuse = |app: &mut Cagents, message: &str| {
                let attempt = chat_runtime_attempt(app, card);
                answer_start(app, attempt, Err(chat::StartFailure::retry(message)));
            };
            drop(app.start_chat_with_admission(
                card,
                source,
                chat::Intent::Restore,
                None,
                false,
                None,
                None,
                None,
                false,
            ));
            if before_the_answer {
                end_loading(&mut app);
                refuse(&mut app, WORKSPACE_LOADING);
            } else {
                refuse(&mut app, WORKSPACE_LOADING);
                assert_eq!(
                    chat_runtime(&app, card).error.as_deref(),
                    Some(CONNECTS_ONCE_LOADED)
                );
                drop(app.release_held_terminals());
                assert!(!app.chat_start_pending(card), "it still loads");
                end_loading(&mut app);
                drop(app.release_held_terminals());
            }
            assert!(app.chat_start_pending(card), "nobody has to press anything");

            refuse(&mut app, RUN_BY_AUTOMATION);
            drop(app.release_held_terminals());
            assert!(!app.chat_start_pending(card), "that refusal stands");
        }
    }

    /// Only the daemon starts an open agent's provider. Which panes are
    /// agents' is known once the workspace has loaded, and one of them then
    /// joins what runs, by the window's own reconnecting.
    #[test]
    fn an_agents_pane_refused_while_the_workspace_loaded_only_joins() {
        let (mut app, card, _) = live_app_for(Provider::Claude, Some(KNOWN_THREAD));
        let source = chat_runtime(&app, card).session.clone();
        app.workspace_model.identity = crate::workspace_model::NO_REGISTRY;
        app.shared_views.registry_unavailable = false;
        drop(app.start_chat(card, source.clone(), chat::Intent::Restore, None, false));
        let attempt = chat_runtime_attempt(&app, card);
        answer_start(
            &mut app,
            attempt,
            Err(chat::StartFailure::retry(WORKSPACE_LOADING)),
        );

        app.workspace_model.identity = uuid::Uuid::new_v4();
        app.workspace_model
            .agents
            .push(crate::app::channel_ui::close_tests::agent(&source));
        drop(app.release_held_terminals());

        let attempt = app.chat_ui.attempt(card).expect("the pane joins its agent");
        assert_eq!(attempt.intent, chat::Intent::RestoreExisting);
        assert!(app.chat_ui.reattach.attaching(attempt.target));
    }

    /// The window can't repeat a choice of another account, so the pane
    /// doesn't say that it will.
    #[test]
    fn a_choice_of_account_refused_while_the_workspace_loaded_is_left_to_the_person() {
        let (mut app, card, _) = live_app_for(Provider::Claude, Some(KNOWN_THREAD));
        let source = chat_runtime(&app, card).session.clone();
        app.workspace_model.identity = crate::workspace_model::NO_REGISTRY;
        app.shared_views.registry_unavailable = false;
        let chosen = running_elsewhere(&source, "/other-account");
        drop(app.start_chat(card, chosen, chat::Intent::Restore, None, false));
        let Some(Phase::Starting(attempt)) = app.chat_ui.phases.get_mut(&card) else {
            panic!("the chosen account starts");
        };
        attempt.recovery = Some(AccountRecovery {
            source,
            committed: false,
            submit: None,
        });
        let attempt = attempt.target;
        answer_start(
            &mut app,
            attempt,
            Err(chat::StartFailure::retry(WORKSPACE_LOADING)),
        );
        assert_eq!(
            chat_runtime(&app, card).error.as_deref(),
            Some(WORKSPACE_LOADING)
        );

        app.workspace_model.identity = uuid::Uuid::new_v4();
        drop(app.release_held_terminals());
        assert!(!app.chat_start_pending(card));
    }

    /// An automation can turn out to run the chat while the pane looks for
    /// it. The pane then says so and doesn't take it, and the chat runs on.
    #[test]
    fn a_chat_an_automation_took_meanwhile_is_not_taken_over() {
        let directory = tempfile::tempdir().unwrap();
        let (mut app, card, source) = resuming(directory.path());
        let running = running_elsewhere(&source, "/other-account");
        app.workspace_model
            .agents
            .push(crate::app::channel_ui::close_tests::agent(&running));
        let target = chat_runtime_attempt(&app, card);
        drop(app.update(Message::ChatUi(Action::Ready(
            target,
            Ready(Arc::new(Mutex::new(Some(Ok(attached(&running)))))),
        ))));

        assert_eq!(app.card_state(card).unwrap().kind, CardKind::Chat(source));
        assert!(!app.chat_start_pending(card));
        assert!(app.chat_ui.retiring.is_empty(), "the chat was closed");
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.error.as_deref(), Some(RUN_BY_AUTOMATION));
        assert!(runtime.commands.is_idle(), "a message was sent by itself");
    }

    /// The chats of a channel being deleted are about to end.
    #[test]
    fn a_chat_deleted_with_its_channel_counts_as_closing() {
        let (mut app, card, _) = live_app_for(Provider::Claude, Some(KNOWN_THREAD));
        let other = live_chat(&mut app, Some("another-conversation"));
        crate::app::device_keys::place_card_on(&mut app, other, crate::device::DeviceKey::Primary);
        app.workspace_model.identity = uuid::Uuid::new_v4();
        let source = chat_runtime(&app, card).session.clone();
        let id = chat_runtime(&app, other).session.id;
        let channel = app
            .durable
            .channels
            .iter()
            .find(|channel| channel.cards.contains(&other))
            .unwrap()
            .id;
        let left = app.moved_chat(card, &source).unwrap().left;
        assert!(left.shown.contains(&id));
        app.channel_ui.delete_for_test(channel);
        let ending = app.moved_chat(card, &source).unwrap().left;
        assert!(!ending.shown.contains(&id) && ending.closing.contains(&id));
    }
}
