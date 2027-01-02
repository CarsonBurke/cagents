use super::*;
use crate::model::SavedHistoryChat;

pub(super) struct Checkpoint {
    pub(super) target: Target,
    attempt: uuid::Uuid,
    writer: crate::session::WriterIdentity,
    registry: uuid::Uuid,
    source: chat::Session,
    previous: SavedHistoryChat,
    /// What the person sent to resume it, for once its provider is up.
    pub(super) pending: Option<IdleResumeAction>,
}

pub(super) fn attach(
    endpoint: crate::device::DeviceEndpoint,
    conversation: chat::client::Reconnect,
    recreate_reader: bool,
    wake: impl Fn(Wake) + Clone + Send + Sync + 'static,
) -> Result<ClientHandle, chat::StartFailure> {
    // A Resume may have installed the writer before losing its answer.
    // Attach the exact owner if one exists. Only the history reader may be
    // recreated by this recovery path, including after a daemon restart.
    let attached = ClientHandle::connect(
        endpoint,
        conversation.clone(),
        chat::Intent::RestoreExisting,
        None,
        false,
        wake.clone(),
    );
    if attached.is_ok() || !recreate_reader {
        return attached;
    }
    ClientHandle::connect(
        endpoint,
        conversation.session,
        chat::Intent::OpenHistory,
        None,
        false,
        wake,
    )
}

/// How a saved History pane connects when `requested`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct HistoryConnection {
    pub(super) intent: chat::Intent,
    /// Whether this attempt may recreate the read-only reader, which can
    /// start the daemon. A person may always ask for it; restoring the
    /// window or reconnecting by itself may only where the window may start
    /// its daemon unasked.
    pub(super) recreate_reader: bool,
}

fn history_connection(
    resuming: bool,
    requested: chat::Intent,
    may_start_unasked: bool,
) -> HistoryConnection {
    let asked = !matches!(
        requested,
        chat::Intent::Restore | chat::Intent::RestoreExisting
    );
    let recreate_reader = asked || may_start_unasked;
    HistoryConnection {
        // A lost Resume reply first attaches the writer it may have started.
        intent: if resuming || !recreate_reader {
            chat::Intent::RestoreExisting
        } else {
            chat::Intent::OpenHistory
        },
        recreate_reader,
    }
}

impl Cagents {
    pub(super) fn saved_history_resume_matches(
        &self,
        card: CardId,
        session: &chat::Session,
    ) -> bool {
        self.durable.local_only_cards.contains(&card)
            && matches!(
                self.durable.history_chat_readers.get(&card),
                Some(SavedHistoryChat::Resuming { source }) if source.as_ref() == session
            )
    }

    pub(super) fn saved_history_connection(
        &self,
        card: CardId,
        session: &chat::Session,
        requested: chat::Intent,
    ) -> Option<HistoryConnection> {
        self.is_saved_history_reader(card, session).then(|| {
            history_connection(
                self.saved_history_resume_matches(card, session),
                requested,
                // Only the pane's own device's policy says whether its
                // daemon may start unasked; a device that isn't connected
                // starts nothing.
                self.card_endpoint(card)
                    .is_ok_and(|endpoint| endpoint.unattended_start_allowed()),
            )
        })
    }

    pub(super) fn checkpoint_history_resume(
        &mut self,
        target: Target,
        source: chat::Session,
    ) -> Task<Message> {
        let Some(writer) = &self.session else {
            self.say_in_chat(
                target.card,
                "cagents can't save right now. The chat is still open in History.",
            );
            return Task::none();
        };
        if self.workspace_write_held()
            || !self.card_state(target.card).is_some_and(|card| {
                card.existence.is_open()
                    && matches!(&card.kind, CardKind::Chat(saved) if *saved == source)
            })
        {
            return Task::none();
        }
        let Some(previous) = self.durable.history_chat_readers.get(&target.card).cloned() else {
            return Task::none();
        };
        let attempt = uuid::Uuid::new_v4();
        let checkpoint = Checkpoint {
            target,
            attempt,
            writer: writer.writer_identity(),
            registry: self.workspace_model.identity,
            previous,
            source: source.clone(),
            pending: None,
        };
        Arc::make_mut(&mut self.durable)
            .history_chat_readers
            .insert(
                target.card,
                SavedHistoryChat::Resuming {
                    source: Box::new(source),
                },
            );
        self.chat_ui.phases.insert(
            target.card,
            Phase::SavingHistoryResume(Box::new(checkpoint)),
        );
        let snapshot = self.persistent_workspace();
        let offer = self.snapshot_offer(snapshot, true);
        let writer = self.session.as_ref().expect("history resume writer");
        let receipt = writer.offer_conversion(offer).and_then(|()| {
            writer
                .request_pane_flush(target.card)
                .map_err(|error| error.to_string())
        });
        self.snapshot_offer_answered(receipt.is_ok());
        cosmic::task::future(async move {
            let result = match receipt {
                Ok(receipt) => tokio::task::spawn_blocking(move || {
                    receipt
                        .recv_timeout(Duration::from_secs(30))
                        .map_err(|error| error.to_string())?
                        .map_err(|error| error.to_string())
                })
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result),
                Err(error) => Err(error),
            };
            Message::ChatUi(Action::HistoryResumeCheckpointed(target, attempt, result))
        })
    }

    pub(super) fn history_resume_checkpointed(
        &mut self,
        target: Target,
        attempt: uuid::Uuid,
        result: Result<(), String>,
    ) -> Task<Message> {
        if !matches!(self.chat_ui.phases.get(&target.card),
            Some(Phase::SavingHistoryResume(checkpoint))
                if checkpoint.target == target && checkpoint.attempt == attempt)
        {
            return Task::none();
        }
        let Some(Phase::SavingHistoryResume(checkpoint)) = self.chat_ui.phases.remove(&target.card)
        else {
            unreachable!("the matching History resume checkpoint")
        };
        let pending = checkpoint.pending;
        if !self.saved_history_resume_matches(target.card, &checkpoint.source) {
            if let Some(pending) = &pending {
                self.say_wake_refused(target, pending);
            }
            return Task::none();
        }
        let still_current = self
            .session
            .as_ref()
            .is_some_and(|writer| writer.owns_writer(&checkpoint.writer))
            && self.workspace_model.identity == checkpoint.registry
            && !self.workspace_write_held()
            && !self.shared_views.quarantined.contains(&target.card)
            && !self.chat_awaiting_admission(target.card)
            && !self.holds_reopen(target.card)
            && self.card_state(target.card).is_some_and(|card| {
                card.existence.is_open()
                    && matches!(&card.kind, CardKind::Chat(saved) if *saved == checkpoint.source)
            })
            && self.chat_card_runtime_mut(target).is_some_and(|runtime| {
                runtime.session == checkpoint.source
                    && !runtime.disconnected
                    && runtime.commands.only_reads_history()
                    && !runtime.choosing_attachments()
                    && runtime.attachment_inserts.count() == 0
                    && runtime.handle().is_some_and(|handle| {
                        let snapshot = handle.snapshot();
                        handle.is_connected() && runtime.is_saved_history_snapshot(&snapshot)
                    })
            });
        if let Err(error) = result {
            self.say_in_chat(
                target.card,
                format!("Could not save Resume in this pane: {error}"),
            );
        } else if still_current {
            let start = self.start_chat_with_admission(
                target.card,
                checkpoint.source,
                chat::Intent::Start,
                None,
                false,
                None,
                None,
                None,
                false,
            );
            if let Some(pending) = pending {
                self.run_once_started(target, pending, true);
            }
            return start;
        }
        if let Some(pending) = &pending {
            self.say_wake_refused(target, pending);
        }
        self.end_idle_resume(target);
        Arc::make_mut(&mut self.durable)
            .history_chat_readers
            .insert(target.card, checkpoint.previous);
        self.persist();
        Task::none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::chat_ui::tests::{
        answer_start, chat_runtime, chat_runtime_mut, live_app_for, publish, sent, write,
    };

    struct LocalSavedReader {
        _root: tempfile::TempDir,
        app: Cagents,
        card: CardId,
        target: Target,
        source: chat::Session,
        handle: Arc<ClientHandle>,
    }

    fn local_saved_history_reader() -> LocalSavedReader {
        let (mut app, card, _) = live_app_for(Provider::Claude, Some("saved-claude-find"));
        let root = tempfile::tempdir().unwrap();
        let (writer, _) = crate::session::SessionRuntime::open(
            root.path().join("state.sqlite3"),
            crate::model::BootId::new("history-resume-loading"),
        )
        .unwrap();
        app.session = Some(writer);
        let mut source = chat_runtime(&app, card).session.clone();
        source.native_continuity = chat::NativeContinuity::ReconnectOnly;
        source.terminal = None;
        app.replace_chat_conversation(card, source.clone());
        app.retain_local_pane(card);
        Arc::make_mut(&mut app.durable)
            .history_chat_readers
            .insert(card, SavedHistoryChat::Reading(source.id));
        let target = chat_runtime(&app, card).target;
        let snapshot = Snapshot {
            session_id: source.launch.session_id.clone(),
            exited: true,
            has_earlier: true,
            read_only_reason: Some(chat::ReadOnlyReason::NOT_STARTED.into()),
            ..Default::default()
        };
        let handle = Arc::new(ClientHandle::fixture(source.clone(), snapshot.clone()));
        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.session = source.clone();
        runtime.connection = Connection::Live(handle.clone());
        runtime.snapshot = Arc::new(snapshot);
        LocalSavedReader {
            _root: root,
            app,
            card,
            target,
            source,
            handle,
        }
    }

    #[test]
    fn only_a_person_can_recreate_a_reader_where_the_daemon_may_not_start_unasked() {
        use chat::Intent::{OpenHistory, Restore, RestoreExisting};
        let connect = |intent, recreate_reader| HistoryConnection {
            intent,
            recreate_reader,
        };
        for unasked in [Restore, RestoreExisting] {
            assert_eq!(
                history_connection(false, unasked, true),
                connect(OpenHistory, true)
            );
            assert_eq!(
                history_connection(false, unasked, false),
                connect(RestoreExisting, false)
            );
            assert_eq!(
                history_connection(true, unasked, true),
                connect(RestoreExisting, true)
            );
            assert_eq!(
                history_connection(true, unasked, false),
                connect(RestoreExisting, false)
            );
        }
        // Retry and Resume ask for the reader in person.
        for may_start_unasked in [true, false] {
            assert_eq!(
                history_connection(false, OpenHistory, may_start_unasked),
                connect(OpenHistory, true)
            );
            assert_eq!(
                history_connection(true, OpenHistory, may_start_unasked),
                connect(RestoreExisting, true)
            );
        }
    }

    #[test]
    fn checkpointed_history_resume_proceeds_while_earlier_history_loads() {
        // Explicit Resume while LoadEarlier is in flight and history_loading is true.
        let mut reader = local_saved_history_reader();
        drop(
            reader
                .app
                .chat_send(reader.target, Command::LoadEarlier, false),
        );
        publish(&mut reader.app, reader.target, &reader.handle, |snapshot| {
            snapshot.history_loading = true;
        });
        assert!(!chat_runtime(&reader.app, reader.card).commands.is_idle());
        let save = reader
            .app
            .handle_chat_ui(Action::ResumeSaved(reader.target));
        assert!(matches!(
            reader.app.chat_ui.phases.get(&reader.card),
            Some(Phase::SavingHistoryResume(_))
        ));
        let checkpoint = crate::app::tests::task_app_message(save);
        drop(reader.app.dispatch(checkpoint));
        let attempt = reader
            .app
            .chat_ui
            .attempt(reader.card)
            .expect("resume starts despite earlier-history read");
        assert_eq!(attempt.intent, chat::Intent::Start);
        assert_eq!(attempt.session, reader.source);

        // Sending a message while history_loading flips true during the checkpoint save.
        let mut reader = local_saved_history_reader();
        write(&mut reader.app, reader.card, "Carry on now");
        let save = reader
            .app
            .handle_chat_ui(Action::Submit(reader.target, PromptMode::Send));
        assert!(matches!(
            reader.app.chat_ui.phases.get(&reader.card),
            Some(Phase::SavingHistoryResume(_))
        ));
        publish(&mut reader.app, reader.target, &reader.handle, |snapshot| {
            snapshot.history_loading = true;
        });
        let checkpoint = crate::app::tests::task_app_message(save);
        drop(reader.app.dispatch(checkpoint));
        let attempt = reader
            .app
            .chat_ui
            .attempt(reader.card)
            .expect("send-to-resume starts even if history_loading flips true mid-save");
        assert_eq!(attempt.intent, chat::Intent::Start);
        let started = attempt.target;
        answer_start(
            &mut reader.app,
            started,
            Ok(Arc::new(ClientHandle::fixture(
                reader.source.clone(),
                Snapshot {
                    ready: true,
                    session_id: reader.source.launch.session_id.clone(),
                    ..Default::default()
                },
            ))),
        );
        assert_eq!(
            sent(&reader.app, reader.card).as_deref(),
            Some("Carry on now")
        );
    }

    #[test]
    fn checkpointed_history_resume_rolls_back_when_file_chooser_opens_mid_save() {
        let _admission = attachment_draft::test_admission();
        let mut reader = local_saved_history_reader();
        let save = reader
            .app
            .handle_chat_ui(Action::ResumeSaved(reader.target));
        assert!(matches!(
            reader.app.chat_ui.phases.get(&reader.card),
            Some(Phase::SavingHistoryResume(_))
        ));
        let ticket = chat_runtime_mut(&mut reader.app, reader.card)
            .begin_attachment_choice()
            .unwrap();
        let checkpoint = crate::app::tests::task_app_message(save);
        drop(reader.app.dispatch(checkpoint));
        assert!(reader.app.chat_ui.attempt(reader.card).is_none());
        assert_eq!(
            reader.app.durable.history_chat_readers.get(&reader.card),
            Some(&SavedHistoryChat::Reading(reader.source.id))
        );
        drop(
            reader
                .app
                .update(Message::ChatUi(Action::Attached(ticket, Ok(None)))),
        );
    }
}
