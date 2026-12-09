use super::*;
use crate::model::SavedHistoryChat;

pub(super) struct Checkpoint {
    pub(super) target: Target,
    attempt: uuid::Uuid,
    writer: crate::session::WriterIdentity,
    registry: uuid::Uuid,
    source: chat::Session,
    previous: SavedHistoryChat,
}

pub(super) fn attach(
    session: chat::Session,
    may_start_daemon: bool,
    wake: impl Fn(Wake) + Clone + Send + Sync + 'static,
) -> Result<ClientHandle, chat::StartFailure> {
    // A Resume may have installed the writer before losing its answer.
    // Attach the exact owner if one exists. Only the history reader may be
    // recreated by this recovery path, including after a daemon restart,
    // and only where this window may start its daemon unasked.
    let attached = ClientHandle::connect(
        session.clone(),
        chat::Intent::RestoreExisting,
        None,
        false,
        None,
        wake.clone(),
    );
    if attached.is_ok() || !may_start_daemon {
        return attached;
    }
    ClientHandle::connect(session, chat::Intent::OpenHistory, None, false, None, wake)
}

fn start_intent(
    saved: chat::Intent,
    requested: chat::Intent,
    may_start_daemon: bool,
) -> chat::Intent {
    let unattended = matches!(
        requested,
        chat::Intent::Restore | chat::Intent::RestoreExisting
    );
    if saved == chat::Intent::OpenHistory && unattended && !may_start_daemon {
        chat::Intent::RestoreExisting
    } else {
        saved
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

    pub(super) fn saved_history_restore_intent(
        &self,
        card: CardId,
        session: &chat::Session,
    ) -> Option<chat::Intent> {
        self.is_saved_history_reader(card, session).then(|| {
            if self.saved_history_resume_matches(card, session) {
                chat::Intent::RestoreExisting
            } else {
                chat::Intent::OpenHistory
            }
        })
    }

    /// The intent a saved History pane connects with when `requested`.
    /// Restoring the window or reconnecting by itself, unlike a person's
    /// Retry, may not start a daemon this window may not start unasked: then
    /// it only attaches to a reader that is still there.
    pub(super) fn saved_history_start_intent(
        &self,
        card: CardId,
        session: &chat::Session,
        requested: chat::Intent,
    ) -> Option<chat::Intent> {
        self.saved_history_restore_intent(card, session)
            .map(|saved| start_intent(saved, requested, crate::device::unattended_start_allowed()))
    }

    pub(super) fn checkpoint_history_resume(
        &mut self,
        target: Target,
        source: chat::Session,
    ) -> Task<Message> {
        let Some(writer) = &self.session else {
            self.say_in_chat(
                target.card,
                "Session storage is unavailable. The conversation is still open in History.",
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
        if !self.saved_history_resume_matches(target.card, &checkpoint.source) {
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
            return self.start_chat_with_upgrade(
                target.card,
                checkpoint.source,
                chat::Intent::Start,
                None,
                false,
                None,
                None,
                None,
            );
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
        for requested in [Restore, RestoreExisting] {
            assert_eq!(start_intent(OpenHistory, requested, true), OpenHistory);
            assert_eq!(start_intent(OpenHistory, requested, false), RestoreExisting);
            assert_eq!(
                start_intent(RestoreExisting, requested, true),
                RestoreExisting
            );
        }
        // Retry asks for the reader in person.
        assert_eq!(start_intent(OpenHistory, OpenHistory, false), OpenHistory);
    }
}
