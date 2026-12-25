//! A conversation that goes on under another chat than the one its pane shows.
//!
//! A change of account can finish after its window stopped waiting for it, so
//! that the conversation runs there with no pane, and the daemon refuses to
//! start it a second time. The pane then takes the chat that runs.

use super::*;

/// What a refused start looks for.
pub(super) struct MovedChat {
    source: chat::Session,
    /// The chats other panes of this window show.
    shown: BTreeSet<TerminalId>,
}

impl Cagents {
    /// What to look for if `card`'s conversation `source` can't start.
    pub(super) fn moved_chat(&self, card: CardId, source: &chat::Session) -> Option<MovedChat> {
        if source.launch.session_id.is_none() || source.terminal.is_some() {
            return None;
        }
        let saved = self
            .durable
            .cards
            .iter()
            .filter(|other| other.existence.is_open())
            .map(|other| (other.id, &other.kind));
        let shared = self
            .workspace_model
            .views
            .iter()
            .flat_map(|view| &view.panes)
            .map(|pane| (pane.id, &pane.kind));
        let shown = saved
            .chain(shared)
            .filter_map(|(other, kind)| match kind {
                CardKind::Chat(session) if other != card => Some(session.id),
                _ => None,
            })
            .collect();
        Some(MovedChat {
            source: source.clone(),
            shown,
        })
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
    /// waited comes back to the composer. The pane says so, and also where it
    /// went when that isn't the account of `asked`. `kept_send` says whether
    /// a message that was being sent already stayed there.
    pub(super) fn keep_waiting_from_moved_chat(
        &mut self,
        target: Target,
        asked: &chat::Session,
        kept_send: bool,
    ) {
        if self.chat_card_runtime_mut(target).is_none() {
            return;
        }
        let held = self.chat_ui.held_for_update.remove(&target.card);
        // The chat that runs has no stopped work to resume.
        self.chat_ui.held_for_start.remove(&target.card);
        self.chat_ui.resuming_on_attach.remove(&target.card);
        let Some(runtime) = self.chat_card_runtime_mut(target) else {
            return;
        };
        if let Some(held) = held {
            runtime.hold_update_prompts(held);
        }
        runtime.followups.retain(|followup| !followup.resumes_work);
        runtime.resume_guards.clear();
        let returned = runtime.return_followups();
        let _ = runtime.present();
        let running = runtime.session.launch.clone();
        if returned {
            self.persist();
        }
        if returned || kept_send {
            self.note_cancelled_account_send(target);
            return;
        }
        if self.chat_account(asked.launch.provider, &asked.launch.recipe)
            != self.chat_account(running.provider, &running.recipe)
        {
            let account = self
                .chat_account_name(running.provider, &running.recipe)
                .unwrap_or("another account")
                .to_owned();
            self.say_in_chat(
                target.card,
                format!("This chat already moved to {account}."),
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
        ClientHandle::attach_where_it_runs(endpoint, &self.source, &self.shown, wake).ok_or(refused)
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{
        KNOWN_THREAD, account_commit_reply, chat_runtime, chat_runtime_attempt, flush_session,
        live_app_for, live_chat, open_session_at,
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
        let (mut app, card, target) = live_app_for(Provider::Claude, Some(KNOWN_THREAD));
        let source = chat_runtime(&app, card).session.clone();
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
        let (mut app, card, target, source) = saved(directory);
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

    /// Closing the pane while it attaches a chat that ran before lets go of
    /// that chat: another pane may show it by then, or an agent run it.
    #[test]
    fn closing_a_pane_as_it_attaches_leaves_the_running_chat() {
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
        let source = chat_runtime(&app, card).session.clone();
        let shown = app.moved_chat(card, &source).unwrap().shown;
        assert!(shown.contains(&chat_runtime(&app, other).session.id));
        assert!(!shown.contains(&source.id));

        let mut unnamed = source;
        unnamed.launch.session_id = None;
        assert!(app.moved_chat(card, &unnamed).is_none());
    }
}
