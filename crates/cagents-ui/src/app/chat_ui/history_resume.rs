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
    session: chat::Session,
    recreate_reader: bool,
    wake: impl Fn(Wake) + Clone + Send + Sync + 'static,
) -> Result<ClientHandle, chat::StartFailure> {
    // A Resume may have installed the writer before losing its answer.
    // Attach the exact owner if one exists. Only the history reader may be
    // recreated by this recovery path, including after a daemon restart.
    let attached = ClientHandle::connect(
        endpoint,
        session.clone(),
        chat::Intent::RestoreExisting,
        None,
        false,
        None,
        wake.clone(),
    );
    if attached.is_ok() || !recreate_reader {
        return attached;
    }
    ClientHandle::connect(
        endpoint,
        session,
        chat::Intent::OpenHistory,
        None,
        false,
        None,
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
                    && runtime.commands.is_idle()
                    && !runtime.choosing_attachments()
                    && runtime.attachment_inserts.count() == 0
                    && runtime.handle().is_some_and(|handle| {
                        let snapshot = handle.snapshot();
                        handle.is_connected()
                            && runtime.is_saved_history_snapshot(&snapshot)
                            && !snapshot.history_loading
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
}
