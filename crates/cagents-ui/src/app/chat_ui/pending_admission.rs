//! Cached shared descriptors can present saved text, but cannot start providers.
use super::*;

/// Whether `a` and `b` name one conversation: the same chat and provider
/// conversation. The proof, continuity and listener are the daemon's record
/// of what hosts it, which it reissues when it relaunches the conversation,
/// as after a reboot; they don't change whose draft the pane holds.
pub(in crate::app) fn same_conversation(a: &chat::Session, b: &chat::Session) -> bool {
    a.id == b.id
        && a.launch.provider == b.launch.provider
        && a.launch.session_id == b.launch.session_id
}

/// Offsets into the editor's text, including its native line endings.
struct DraftOffsets {
    caret: usize,
    anchor: Option<usize>,
    /// Native boundaries a whole-string paste could merge with their neighbors.
    line_splits: Vec<usize>,
}

impl DraftOffsets {
    fn from_editor(
        composer: &text_editor::Content,
        text: &crate::editor_history::Excerpt,
    ) -> Option<Self> {
        let cursor = composer.selection_span();
        let line_splits = (1..composer.line_count())
            .filter_map(|line| text.offset(text_editor::Position { line, column: 0 }))
            .filter(|&offset| needs_split(text.text(), offset))
            .collect();
        Some(Self {
            caret: text.offset(cursor.position)?,
            anchor: match cursor.selection {
                Some(anchor) => Some(text.offset(anchor)?),
                None => None,
            },
            line_splits,
        })
    }

    fn shift_for_insert(&mut self, at: usize, bytes: usize, draft: &str) {
        if bytes == 0 {
            return;
        }
        // A selection's earlier endpoint stays with the following text. Its
        // later endpoint stays with the preceding text.
        let shift = |point, follows| {
            if point > at || (point == at && follows) {
                point + bytes
            } else {
                point
            }
        };
        let caret = self.caret;
        self.caret = shift(
            caret,
            self.anchor
                .map_or(at < draft.len() - bytes, |anchor| caret < anchor),
        );
        self.anchor = self.anchor.map(|anchor| shift(anchor, anchor < caret));

        for split in &mut self.line_splits {
            if *split >= at {
                *split += bytes;
            }
        }
        // The insertion may also put opposite endings from different chunks
        // next to each other at either of its joins.
        self.line_splits
            .retain(|&offset| needs_split(draft, offset));
        self.line_splits.extend(
            [at, at + bytes]
                .into_iter()
                .filter(|&offset| needs_split(draft, offset)),
        );
    }

    fn cursor(&self, text: &crate::editor_history::Excerpt) -> Option<text_editor::Cursor> {
        let position = |offset| {
            let point = text.position(offset);
            (text.offset(point) == Some(offset) && text.text().is_char_boundary(offset))
                .then_some(point)
        };
        Some(text_editor::Cursor {
            position: position(self.caret)?,
            selection: match self.anchor {
                Some(anchor) => Some(position(anchor)?),
                None => None,
            },
        })
    }

    fn restore(
        mut self,
        composer: &mut text_editor::Content,
        text: &crate::editor_history::Excerpt,
    ) {
        let holds_splits = |text: &crate::editor_history::Excerpt, splits: &[usize]| {
            splits
                .iter()
                .all(|&offset| text.offset(text.position(offset)) == Some(offset))
        };
        if let Some(cursor) = self.cursor(text)
            && holds_splits(text, &self.line_splits)
        {
            attachment_draft::move_to(composer, cursor);
            return;
        }
        let raw = text.text();
        if self.line_splits.is_empty() {
            return;
        }
        self.line_splits.sort_unstable();
        self.line_splits.dedup();
        let mut rebuilt = text_editor::Content::new();
        attachment_draft::paste_chunks(&mut rebuilt, raw, &self.line_splits);
        let rebuilt_text = editor_text(&rebuilt);
        if rebuilt_text.text() == raw
            && holds_splits(&rebuilt_text, &self.line_splits)
            && let Some(cursor) = self.cursor(&rebuilt_text)
        {
            attachment_draft::move_to(&mut rebuilt, cursor);
            *composer = rebuilt;
        }
    }
}

fn needs_split(text: &str, offset: usize) -> bool {
    offset > 0
        && offset < text.len()
        && matches!(&text.as_bytes()[offset - 1..=offset], b"\r\n" | b"\n\r")
}

fn editor_text(composer: &text_editor::Content) -> crate::editor_history::Excerpt {
    attachment_draft::excerpt(composer, 0, composer.line_count().saturating_sub(1))
}

/// Keeps placement on the original draft as an automatic queue receipt adds text.
pub(super) fn keep_selection_after_insert(
    old: &text_editor::Content,
    new: &mut text_editor::Content,
    at: usize,
) {
    let before = editor_text(old);
    let after = editor_text(new);
    let Some(inserted_bytes) = after.text().len().checked_sub(before.text().len()) else {
        return;
    };
    let Some((prefix, suffix)) = before.text().split_at_checked(at) else {
        return;
    };
    if after.text().starts_with(prefix)
        && after.text().get(at + inserted_bytes..) == Some(suffix)
        && let Some(mut offsets) = DraftOffsets::from_editor(old, &before)
    {
        offsets.shift_for_insert(at, inserted_bytes, after.text());
        offsets.restore(new, &after);
    }
}

/// Editor placement that can survive a retry while the conversation has no runtime.
pub(super) struct RecoveredDraftSelection {
    terminal: TerminalId,
    provider: Provider,
    session_id: Option<String>,
    text_digest: [u8; 32],
    offsets: DraftOffsets,
}

impl RecoveredDraftSelection {
    fn capture(runtime: &Runtime, canonical: &chat::Session, draft: &str) -> Option<Self> {
        let composer = runtime.unsent_composer();
        let text = editor_text(composer);
        let prefix = draft.strip_suffix(text.text())?;
        // The stash puts any still-unsent messages on their own lines before
        // the composition. Keep the selection in the reader's original text.
        if text.text().is_empty() || (!prefix.is_empty() && !prefix.ends_with('\n')) {
            return None;
        }
        let mut offsets = DraftOffsets::from_editor(composer, &text)?;
        offsets.shift_for_insert(0, prefix.len(), draft);
        Some(Self {
            terminal: canonical.id,
            provider: canonical.launch.provider,
            session_id: canonical.launch.session_id.clone(),
            text_digest: Self::digest(draft),
            offsets,
        })
    }

    pub(super) fn restore_for_draft(
        self,
        session: &chat::Session,
        draft: &str,
        composer: &mut text_editor::Content,
    ) {
        if self.terminal == session.id
            && self.provider == session.launch.provider
            && self.session_id == session.launch.session_id
            && self.text_digest == Self::digest(draft)
        {
            let text = editor_text(composer);
            if text.text() == draft {
                self.offsets.restore(composer, &text);
            }
        }
    }

    pub(super) fn with_prefix(
        mut self,
        source: TerminalId,
        before: &str,
        after: &str,
    ) -> Option<Self> {
        let prefix = after.strip_suffix(before)?;
        if self.terminal != source || before.is_empty() || self.text_digest != Self::digest(before)
        {
            return None;
        }
        self.offsets.shift_for_insert(0, prefix.len(), after);
        self.text_digest = Self::digest(after);
        Some(self)
    }

    fn digest(draft: &str) -> [u8; 32] {
        use sha2::{Digest, Sha256};
        Sha256::digest(draft.as_bytes()).into()
    }
}

/// Why a saved pane shows only its saved draft.
#[derive(Clone, Copy)]
pub(super) enum PendingPane {
    /// It waits for its view, which `held` says more about when the view
    /// itself is held back.
    Waiting {
        held: Option<&'static str>,
        retry: bool,
    },
    /// Its saved descriptor failed its agent's proof, so it stays as saved
    /// rather than waiting to reconnect.
    Fenced,
    /// A copy of an unsent draft its pane kept when the pane's conversation
    /// changed. It never reconnects.
    Copy,
}

pub(in crate::app) const RETAINED_COPY_TITLE: &str = "A copy of your unsent message";
const RETAINED_COPY_EXPLANATION: &str =
    "Copy any text you still need, then close this copy. Closing it doesn't stop any agent.";

pub(super) struct ReopeningAttachment {
    scope: crate::workspace_model::views::Scope,
    source: chat::Session,
    commit: ReopeningCommit,
}

#[derive(PartialEq, Eq)]
enum ReopeningCommit {
    Waiting,
    Saving,
    Saved,
}

impl ReopeningAttachment {
    pub(super) fn pending_source(&self) -> Option<&chat::Session> {
        (self.commit != ReopeningCommit::Saved).then_some(&self.source)
    }
}

impl Runtime {
    pub(super) fn awaiting_admission(&self) -> bool {
        matches!(self.connection, Connection::AwaitingAdmission)
    }

    pub(super) fn end_reopening_attachment(&mut self) {
        if let Some(attachment) = self.reopening.take() {
            self.connection = Connection::AwaitingAdmission;
            if attachment.commit != ReopeningCommit::Saved {
                self.session = attachment.source;
            }
        }
    }

    /// Whether the unsent draft holds anything worth keeping: text other
    /// than whitespace, or an attachment.
    pub(super) fn has_unsent_words_or_attachments(&self) -> bool {
        !self.unsent_attachments().is_empty() || !self.unsent_text().trim().is_empty()
    }

    pub(super) fn pending_admission_view(
        &self,
        trailing_clearance: f32,
        pending: PendingPane,
    ) -> Element<'_, Message> {
        let fenced = matches!(pending, PendingPane::Fenced);
        let card = self.target.card;
        let text = self.unsent_text();
        // Files and images wait with the text; their names say they were kept.
        let attached = self
            .unsent_attachments()
            .iter()
            .map(Attachment::label)
            .collect::<Vec<_>>();
        let mut children = Vec::new();
        // Why the pane waits leads: an update restore the daemon is still
        // running or holds, when that is the reason, above the draft it kept.
        if let PendingPane::Waiting { held, retry } = pending {
            let (title, explanation) = self.update_wait.admission(held);
            if let Some(title) = title {
                children.push(design::title(title).into());
            }
            children.push(design::body(explanation).into());
            if retry {
                children.push(
                    widget::row::with_children(vec![
                        crate::ui_controls::button::primary("Retry")
                            .id(card_control_id(card, "failed.retry"))
                            .name("Retry Agent")
                            .on_press(Message::RetryCard(card))
                            .into(),
                        crate::ui_controls::button::secondary("Close")
                            .id(card_control_id(card, "failed.close"))
                            .name("Close Agent")
                            .on_press(Message::CloseCard(card))
                            .into(),
                    ])
                    .spacing(space::S)
                    .into(),
                );
            }
        }
        if matches!(pending, PendingPane::Copy) {
            // A copy waits for nothing: it says what it is, and closes.
            children.push(design::title(RETAINED_COPY_TITLE).into());
            children.push(design::body(RETAINED_COPY_EXPLANATION).into());
            children.push(
                crate::ui_controls::button::primary("Close copy")
                    .id(card_control_id(card, "retained-copy.close"))
                    .name("Close copy")
                    .on_press(Message::CloseCard(card))
                    .into(),
            );
        }
        if fenced {
            // The same heading, explanation and Close as a fenced pane with no
            // chat runtime, which is drawn as an unavailable pane.
            children.push(
                widget::row::with_children(vec![
                    crate::ui_controls::passive_icon(Icon::Warning, design::STATUS_ICON_SIZE),
                    design::title("Agent connection unavailable").into(),
                ])
                .align_y(Alignment::Center)
                .spacing(space::S)
                .into(),
            );
            children.push(design::body(super::super::shared_views::FENCED_PANE_EXPLANATION).into());
            children.push(
                crate::ui_controls::button::primary("Close")
                    .id(card_control_id(card, "failed.close"))
                    .name("Close Agent")
                    .on_press(Message::CloseCard(card))
                    .into(),
            );
        }
        // A fenced pane may have nothing unsent; an empty saved draft would
        // only look like something to copy.
        if !fenced || !text.is_empty() || !attached.is_empty() {
            let copy = widget::button::custom(design::body("Copy saved draft"))
                .class(crate::ui_controls::control_style(false, None))
                .padding([space::S as u16, space::M as u16])
                .on_press_maybe(
                    (!text.is_empty()).then(|| Message::ChatUi(Action::CopyLiteral(text.clone()))),
                );
            children.push(
                widget::flex_row(vec![design::heading("Saved draft").into(), copy.into()])
                    .align_items(Alignment::Center)
                    .spacing(space::M as u16)
                    .into(),
            );
            // A long draft scrolls inside its card, so it fades into the card's
            // own fill at the card's edges. The vertical inset scrolls with the
            // text; the side inset keeps the fade clear of the rounded corners.
            // The card hugs a short draft; the space it may grow into is laid
            // out last, so the attachment caption below it keeps its room.
            let card = widget::container(crate::interaction::overflow_fade_y(
                widget::scrollable(
                    widget::container(view::body(text))
                        .width(Length::Fill)
                        .padding(design::with_vertical_rail(iced::Padding::from([
                            space::M,
                            0.0,
                        ]))),
                ),
                design::sunken,
            ))
            .width(Length::Fill)
            .padding([0.0, space::M])
            .class(design::surface(
                Some(design::sunken),
                [design::RADIUS_M; 4],
                false,
            ));
            children.push(
                widget::container(card)
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .into(),
            );
            if !attached.is_empty() {
                children.push(design::caption(format!("Attached: {}", attached.join(", "))).into());
            }
        }
        let content = widget::column::with_children(children)
            .spacing(space::M)
            .width(Length::Fill);
        widget::container(widget::container(content).max_width(design::READABLE_MEASURE))
            .padding(iced::Padding::new(space::L).right(space::L.max(trailing_clearance)))
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    }
}

impl Cagents {
    pub(in crate::app) fn attach_reopening_chat(
        &mut self,
        card: CardId,
        source: chat::Session,
        scope: crate::workspace_model::views::Scope,
        proof: HostSessionProof,
    ) -> Task<Message> {
        if self.holds_reopen(card)
            || self.shared_chat_close(card, &source).is_some()
            || self.durable.pending_chat_pane_removals.contains_key(&card)
            || !self.chat_awaiting_admission(card)
            || self.chat_ui.phases.contains_key(&card)
        {
            return Task::none();
        }
        let target = self.chat_ui.next_target(card);
        self.chat_ui.phases.insert(
            card,
            Phase::Starting(Box::new(Attempt {
                target,
                intent: chat::Intent::RestoreExisting,
                session: source.clone(),
                recovery: None,
                disconnect: None,
                upgrade_committed: false,
                resume_committed: false,
                upgrade_admission: None,
                reopening_admission: Some((scope, proof.clone())),
            })),
        );
        let sender = self.chat_ui.sender.clone();
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                let socket = crate::terminal::existing_daemon_socket_path()
                    .map_err(|error| chat::StartFailure::retry(error.to_string()))?;
                let mut client = crate::control::ControlClient::connect(&socket)
                    .map_err(|error| chat::StartFailure::retry(error.to_string()))?;
                if client.proof() != &proof {
                    return Err("The workspace observer's daemon changed".into());
                }
                if !matches!(
                    client.workspace_registry_identity(),
                    Err(crate::control::ControlError::Remote {
                        code: crate::terminal_ipc::ProtocolErrorCode::StoreBusy,
                        retryable: true,
                        ..
                    })
                ) {
                    return Err("The workspace is no longer reopening".into());
                }
                let resolved = client
                    .resolve_upgrade_chat(source.clone())
                    .map_err(|error| chat::StartFailure::retry(error.to_string()))?;
                if !exact_reopening_successor(&source, &resolved, &proof) {
                    return Err("The retained actor no longer matches the saved pane".into());
                }
                // The attachment obtains its own resolution grant for this
                // exact pair. A different daemon or actor cannot use it.
                ClientHandle::connect_upgrade_with_intent(
                    source,
                    resolved,
                    chat::Intent::RestoreExisting,
                    move |wake| {
                        let _ = sender.try_send((target, wake));
                    },
                )
                .map(Arc::new)
            })
            .await
            .map_err(|error| chat::StartFailure::retry(error.to_string()))
            .and_then(|result| result);
            Message::ChatUi(Action::ReopeningReady(
                target,
                Ready(Arc::new(Mutex::new(Some(result)))),
            ))
        })
    }

    pub(super) fn finish_reopening_chat(
        &mut self,
        target: Target,
        result: Result<Arc<ClientHandle>, chat::StartFailure>,
    ) -> Task<Message> {
        let Some(Phase::Starting(attempt)) = self
            .chat_ui
            .finish(target, |phase| matches!(phase, Phase::Starting(_)))
        else {
            return Task::none();
        };
        let (Some((scope, proof)), Ok(handle)) = (attempt.reopening_admission, result) else {
            return Task::none();
        };
        let card = target.card;
        let source = attempt.session;
        if self.reopening_chat_scope(card, &source) != Some(&scope)
            || self
                .shared_views
                .reopening
                .as_ref()
                .and_then(|state| state.proof())
                != Some(&proof)
            || self.holds_reopen(card)
            || self.durable.pending_chat_pane_removals.contains_key(&card)
            || self.shared_chat_close(card, &source).is_some()
            || !handle.is_connected()
            || handle.snapshot().exited
        {
            return Task::none();
        }
        let Some(recovery) = handle.authenticated_upgrade_recovery().filter(|recovery| {
            recovery.source() == &source
                && exact_reopening_successor(&source, recovery.replacement(), &proof)
                && handle.session() == *recovery.replacement()
        }) else {
            return Task::none();
        };
        let replacement = recovery.replacement().clone();
        let activity = Activity {
            provider: replacement.launch.provider,
            state: handle.take_activity(),
        };
        let visible = self.workspace.visibility(card) == Some(VisibilityClass::Visible);
        let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) else {
            return Task::none();
        };
        if !runtime.awaiting_admission() {
            return Task::none();
        }
        // Let this window use the retained actor while its saved predecessor
        // and pending admission still match the committed workspace. Normal
        // shared admission owns the durable rebind after the writer returns.
        runtime.retarget(target);
        runtime.session = replacement;
        runtime.reopening = Some(ReopeningAttachment {
            scope,
            source,
            commit: ReopeningCommit::Waiting,
        });
        runtime.connection = Connection::Live(handle);
        runtime.disconnected = false;
        runtime.error = None;
        runtime.warm = None;
        runtime.release_transcript_caches();
        runtime.show(visible);
        runtime.refresh();
        self.lifecycle.remove(card);
        self.set_residency(card, Residency::Hot);
        self.resolve_notice(NoticeKey::ChatAttach(card));
        self.observe_agent_activity_for_card(card, Some(activity));
        Task::none()
    }

    pub(in crate::app) fn chat_has_reopening_attachment(&self, card: CardId) -> bool {
        matches!(self.cards.get(&card), Some(CardRuntime::Chat(runtime)) if runtime.reopening.is_some())
    }

    /// A writable view can commit the existing attachment while its composer
    /// and transcript keep the same handle. Ordinary admission handles a
    /// pane whose identity, placement or operating daemon no longer matches.
    pub(in crate::app) fn admit_reopening_attachment(
        &mut self,
        scope: &crate::workspace_model::views::Scope,
        pane: &crate::workspace_model::views::Pane,
    ) -> Option<Task<Message>> {
        let card = pane.id;
        if !self.reopening_attachment_matches(card, scope) {
            self.detach_reopening_chat_attachment(card);
            return None;
        }
        let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) else {
            unreachable!("the validated reopening attachment is present");
        };
        let attachment = runtime.reopening.as_mut().expect("validated attachment");
        if !matches!(&pane.kind, CardKind::Chat(session)
            if session == &attachment.source || session == &runtime.session)
        {
            self.detach_reopening_chat_attachment(card);
            return None;
        }
        let target = runtime.target;
        if attachment.commit == ReopeningCommit::Saved {
            if matches!(&pane.kind, CardKind::Chat(session) if session == &runtime.session)
                && !reopening_pane_matches(
                    &self.workspace_model,
                    card,
                    attachment,
                    self.durable.card_scopes.get(&card),
                    None,
                )
            {
                runtime.reopening = None;
            }
            return Some(Task::none());
        }
        let recovery = if attachment.commit == ReopeningCommit::Saving {
            None
        } else {
            attachment.commit = ReopeningCommit::Saving;
            runtime
                .handle()
                .and_then(|handle| handle.authenticated_upgrade_recovery())
                .cloned()
        };
        // Shared projection follows the admitted pane. A window save still
        // uses the predecessor until the authenticated checkpoint lands.
        if self
            .card_state(card)
            .is_some_and(|state| state.kind != pane.kind)
        {
            self.card_state_mut(card).expect("validated pane").kind = pane.kind.clone();
        }
        let Some(recovery) = recovery else {
            return Some(Task::none());
        };
        let receipt = self
            .session
            .as_ref()
            .ok_or_else(|| "Session storage is unavailable".to_owned())
            .and_then(|writer| writer.rebind_authenticated_chat_upgrade(card, recovery));
        Some(cosmic::task::future(async move {
            Message::ChatUi(Action::ReopeningCommitted(
                target,
                rebind_receipt(receipt).await,
            ))
        }))
    }

    pub(super) fn finish_reopening_chat_commit(
        &mut self,
        target: Target,
        result: Result<(), String>,
    ) {
        let card = target.card;
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card) else {
            return;
        };
        let Some(attachment) = runtime.reopening.as_ref() else {
            return;
        };
        if runtime.target != target || attachment.commit != ReopeningCommit::Saving {
            return;
        }
        let workspace_held = self.workspace_write_held();
        let matches = self.reopening_attachment_matches(card, &attachment.scope);
        let awaits_canonical = reopening_pane_matches(
            &self.workspace_model,
            card,
            attachment,
            self.durable.card_scopes.get(&card),
            None,
        );
        let runtime = self
            .chat_runtime_mut(target)
            .expect("same attachment target");
        runtime.reopening.as_mut().expect("same attachment").commit = ReopeningCommit::Waiting;
        if !matches {
            if !workspace_held {
                self.detach_reopening_chat_attachment(card);
            }
            return;
        }
        if let Err(error) = result {
            self.status = Some(TransientNotice::warning(format!(
                "Could not save the restored conversation: {error}"
            )));
            return;
        }
        if awaits_canonical {
            // The saved successor can now publish its proof. Until that view
            // answers, its predecessor is not a new upgrade target.
            runtime.reopening.as_mut().expect("same attachment").commit = ReopeningCommit::Saved;
        } else {
            runtime.reopening = None;
        }
        let session = runtime.session.clone();
        self.startup_gate.initial_panes.settled(card, session.id);
        Arc::make_mut(&mut self.durable)
            .pending_chat_admissions
            .remove(&card);
        self.install_chat_session(card, session);
        self.persist();
    }

    fn reopening_attachment_matches(
        &self,
        card: CardId,
        scope: &crate::workspace_model::views::Scope,
    ) -> bool {
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card) else {
            return false;
        };
        let Some(attachment) = runtime.reopening.as_ref() else {
            return false;
        };
        !self.workspace_write_held()
            && self.durable.workspace_model_identity == Some(self.workspace_model.identity)
            && &attachment.scope == scope
            && self.shared_views.attached.contains(&card)
            && !self.durable.local_only_cards.contains(&card)
            && self.durable.pending_chat_admissions.get(&card) == attachment.pending_source()
            && self.card_state(card).is_some_and(|state| {
                state.existence.is_open()
                    && matches!(&state.kind, CardKind::Chat(saved)
                        if saved == &attachment.source || saved == &runtime.session)
            })
            && !self.shared_views.closed.contains(&card)
            && !self.shared_views.quarantined.contains(&card)
            && !self.pane_close_owned(card)
            && !self.pane_transfer_pending(card)
            && !self.durable.pending_chat_pane_removals.contains_key(&card)
            && self.shared_chat_close(card, &runtime.session).is_none()
            && reopening_pane_matches(
                &self.workspace_model,
                card,
                attachment,
                self.durable.card_scopes.get(&card),
                Some(&runtime.session),
            )
            && runtime.handle().is_some_and(|handle| {
                handle.is_connected()
                    && !handle.snapshot().exited
                    && handle
                        .authenticated_upgrade_recovery()
                        .is_some_and(|recovery| {
                            recovery.source() == &attachment.source
                                && recovery.replacement() == &runtime.session
                        })
            })
    }

    pub(in crate::app) fn revalidate_writable_reopening_attachments(&mut self) {
        if self.workspace_write_held() {
            return;
        }
        let invalid = self
            .cards
            .iter()
            .filter_map(|(&card, runtime)| {
                let CardRuntime::Chat(runtime) = runtime else {
                    return None;
                };
                let attachment = runtime.reopening.as_ref()?;
                (!self.reopening_attachment_matches(card, &attachment.scope)).then_some(card)
            })
            .collect::<Vec<_>>();
        for card in invalid {
            self.detach_reopening_chat_attachment(card);
        }
    }

    pub(super) fn detach_reopening_chat_attachment(&mut self, card: CardId) {
        let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) else {
            return;
        };
        let Some(attachment) = runtime.reopening.as_ref() else {
            return;
        };
        let successor = runtime.session.clone();
        let saved_source = attachment.pending_source().unwrap_or(&successor).clone();
        runtime.end_reopening_attachment();
        // A pane kept for its unsent draft still owns an exact saved source.
        // Its admission marker must match that source when the window reopens.
        if let Some(state) = self.card_state_mut(card)
            && matches!(&state.kind, CardKind::Chat(saved)
                if saved == &successor || saved == &saved_source)
        {
            state.kind = CardKind::Chat(saved_source.clone());
            Arc::make_mut(&mut self.durable)
                .pending_chat_admissions
                .insert(card, saved_source);
        }
    }

    pub(in crate::app) fn detach_reopening_chat_attachments(&mut self) {
        let attached = self
            .cards
            .keys()
            .copied()
            .filter(|&card| self.chat_has_reopening_attachment(card))
            .collect::<Vec<_>>();
        for card in attached {
            self.detach_reopening_chat_attachment(card);
        }
    }

    pub(in crate::app) fn forget_reopening_chat_starts(&mut self) {
        self.chat_ui.phases.retain(|_, phase| {
            !matches!(phase, Phase::Starting(attempt) if attempt.reopening_admission.is_some())
        });
    }

    pub(in crate::app) fn validate_reopening_chat_attachments(
        &mut self,
        model: &crate::workspace_model::WorkspaceModel,
        closed: &[CardId],
        proof: Option<&HostSessionProof>,
    ) {
        let read_only = self.shared_views.reopening.is_some();
        let invalid = self
            .cards
            .iter()
            .filter_map(|(&card, runtime)| {
                let CardRuntime::Chat(runtime) = runtime else {
                    return None;
                };
                let attachment = runtime.reopening.as_ref()?;
                let valid = self.durable.workspace_model_identity == Some(model.identity)
                    && proof.is_some()
                    && runtime.session.proof.as_ref() == proof
                    && !closed.contains(&card)
                    && reopening_pane_matches(
                        model,
                        card,
                        attachment,
                        self.durable.card_scopes.get(&card),
                        (!read_only).then_some(&runtime.session),
                    );
                (!valid).then_some(card)
            })
            .collect::<Vec<_>>();
        for card in invalid {
            self.detach_reopening_chat_attachment(card);
        }
    }

    pub(in crate::app) fn chat_awaiting_admission(&self, card: CardId) -> bool {
        matches!(self.cards.get(&card), Some(CardRuntime::Chat(runtime)) if runtime.awaiting_admission())
    }

    /// A local-only pane holding its exact saved source is an inert draft.
    /// Its custody survives the pane that originally held the conversation.
    pub(in crate::app) fn is_retained_chat_copy(&self, card: CardId) -> bool {
        self.durable.local_only_cards.contains(&card)
            && self
                .durable
                .pending_chat_admissions
                .get(&card)
                .is_some_and(|source| {
                    self.card_state(card).is_some_and(|state| {
                        state.existence.is_open()
                            && matches!(&state.kind, CardKind::Chat(session) if session == source)
                    })
                })
    }

    /// Whether a shared pane other than `card` holds chat `chat`.
    fn shared_pane_holds_chat(&self, card: CardId, chat: TerminalId) -> bool {
        self.durable.cards.iter().any(|other| {
            other.id != card
                && other.existence.is_open()
                && !self.durable.local_only_cards.contains(&other.id)
                && matches!(&other.kind, CardKind::Chat(session) if session.id == chat)
        })
    }

    pub(super) fn pending_pane(&self, card: CardId) -> PendingPane {
        if self.is_retained_chat_copy(card) {
            PendingPane::Copy
        } else if self.shared_views.quarantined.contains(&card) {
            let duplicate = matches!(
                self.card_state(card).map(|state| &state.kind),
                Some(CardKind::Chat(session)) if self.shared_pane_holds_chat(card, session.id)
            );
            // A fenced alias of a pane that holds its conversation is a copy
            // of it in all but name.
            if duplicate {
                PendingPane::Copy
            } else {
                PendingPane::Fenced
            }
        } else {
            PendingPane::Waiting {
                held: self.channel_pane_view_hold(card),
                retry: self.reopening_chat_retry(card).is_some(),
            }
        }
    }

    pub(in crate::app) fn await_shared_chat_admission(
        &mut self,
        card: CardId,
        session: chat::Session,
    ) {
        Arc::make_mut(&mut self.durable)
            .pending_chat_admissions
            .insert(card, session.clone());
        let target = self.chat_ui.next_target(card);
        let visible = self.workspace.visibility(card) == Some(VisibilityClass::Visible);
        let mut runtime = Runtime::new(
            target,
            session,
            Connection::AwaitingAdmission,
            visible,
            self.settings.editor_syntax_theme,
        );
        self.restore_saved_draft(card, &mut runtime);
        runtime.update_wait = self.chat_ui.update_recovery.wait;
        // Deliberately no provider connection, draft skill discovery, retirement,
        // or lifecycle job: this is only a local view of saved bytes.
        self.cards
            .insert(card, CardRuntime::Chat(Box::new(runtime)));
    }

    fn checkpoint_retained_chat_copy(&self, source_card: CardId, copy: CardId) -> Task<Message> {
        let Some(writer) = &self.session else {
            return Task::none();
        };
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&copy) else {
            return Task::none();
        };
        // Exactly what the workspace snapshot saves for this card later.
        let (draft, attachments) = runtime.persistent_draft();
        let payload = crate::persistence::RetainedChatCopy {
            workspace: self.durable.id,
            source_card,
            source: runtime.session.clone(),
            copy: self.card_state(copy).expect("retained card exists").clone(),
            draft,
            attachments,
            draft_model: runtime.draft_model().or_else(|| {
                self.chat_ui
                    .draft_models
                    .get(&copy)
                    .filter(|model| model.applies_to(&runtime.session))
                    .cloned()
            }),
            scope: self.durable.card_scopes.get(&copy).cloned(),
            channel: self
                .durable
                .channels
                .iter()
                .find(|channel| channel.cards.contains(&copy))
                .map(|channel| channel.id),
        };
        let receipt = writer.preserve_chat_copy(payload);
        cosmic::task::future(async move {
            let result = match receipt {
                Ok(receipt) => tokio::task::spawn_blocking(move || {
                    receipt
                        .recv()
                        .map_err(|error| format!("Session writer disconnected: {error}"))?
                })
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result),
                Err(error) => Err(error),
            };
            Message::ChatUi(Action::RetainedCopyCommitted(copy, result))
        })
    }

    /// A newer projection cannot reinterpret an in-flight source's Content.
    /// Strict upgrade connections only attach, so forgetting their generation
    /// detaches a late handle rather than retiring a daemon-owned actor.
    pub(in crate::app) fn preserve_pending_shared_upgrade(
        &mut self,
        card: CardId,
    ) -> (Task<Message>, Option<CardId>) {
        if self
            .chat_ui
            .attempt(card)
            .is_none_or(|attempt| attempt.upgrade_admission.is_none())
        {
            return (Task::none(), None);
        }
        self.chat_ui.phases.remove(&card);
        self.retain_shared_upgrade_source(card)
    }

    pub(in crate::app) fn retain_shared_upgrade_source(
        &mut self,
        card: CardId,
    ) -> (Task<Message>, Option<CardId>) {
        let Some(pane) = self
            .card_state(card)
            .filter(|state| state.existence.is_open())
            .and_then(|state| {
                crate::workspace_model::views::Pane::from_card(
                    state,
                    self.durable.card_scopes.get(&card).cloned(),
                )
            })
        else {
            return (Task::none(), None);
        };
        let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) else {
            return (Task::none(), None);
        };
        runtime.connection = Connection::AwaitingAdmission;
        // A view that still lists the card with the same conversation, as
        // when only the daemon's proof changed again, keeps the draft there.
        // A snapshot can still list a pane another client has closed, so a
        // closed or retired pane doesn't count.
        let source = runtime.session.clone();
        if !self.shared_views.closed.contains(&card)
            && let Some(listed) = self
            .workspace_model
            .views
            .iter()
            .filter(|view| !view.retired.contains(&card))
            .find_map(|view| {
                view.panes.iter().find(|listed| {
                    listed.id == card
                        && matches!(&listed.kind, CardKind::Chat(session) if same_conversation(session, &source))
                })
            })
        {
            let listed = listed.clone();
            return self.admit_shared_chat_inner(&listed, false, true);
        }
        // Otherwise the card's own pane may already be retired or replaced,
        // so its Content can't be assumed to belong there: it is kept as a
        // copy.
        self.admit_shared_chat_inner(&pane, false, false)
    }

    pub(in crate::app) fn shared_upgrade_target_changed(
        &self,
        pane: &crate::workspace_model::views::Pane,
    ) -> bool {
        self.chat_ui
            .attempt(pane.id)
            .and_then(|attempt| attempt.upgrade_admission.as_ref())
            .is_some_and(
                |canonical| !matches!(&pane.kind, CardKind::Chat(session) if session == canonical),
            )
    }

    /// An authoritative upgrade can arrive before or during an ordinary
    /// reconnect. Keep the live Content owner, but admit the canonical target
    /// through the same exact lineage and durable checkpoint as a cached pane.
    pub(in crate::app) fn prepare_shared_chat_upgrade(
        &mut self,
        pane: &crate::workspace_model::views::Pane,
    ) {
        let CardKind::Chat(canonical) = &pane.kind else {
            return;
        };
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&pane.id) else {
            return;
        };
        if runtime.awaiting_admission()
            || !chat::client::UpgradeRecovery::is_candidate(&runtime.session, canonical)
            || self.chat_ui.phases.get(&pane.id).is_some_and(|phase| {
                !matches!(phase, Phase::Starting(attempt)
                    if attempt.session == runtime.session
                        && attempt.recovery.is_none()
                        && attempt.upgrade_admission.is_none())
            })
        {
            return;
        }
        let source = runtime.session.clone();
        // This only supersedes an ordinary attachment to this exact source.
        // Its late Ready detaches; it must not retire the shared actor or send
        // the unsent Content. Returning/closing/account recovery keep ownership.
        self.chat_ui.phases.remove(&pane.id);
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&pane.id) {
            runtime.connection = Connection::AwaitingAdmission;
        }
        Arc::make_mut(&mut self.durable)
            .pending_chat_admissions
            .insert(pane.id, source);
    }

    pub(in crate::app) fn admit_shared_chat(
        &mut self,
        pane: &crate::workspace_model::views::Pane,
    ) -> (Task<Message>, Option<CardId>) {
        self.admit_shared_chat_inner(pane, true, true)
    }

    /// Keeps the unproved source of a pane its view still lists, without
    /// attaching it.
    pub(in crate::app) fn retain_unresolved_shared_upgrade(
        &mut self,
        pane: &crate::workspace_model::views::Pane,
    ) -> (Task<Message>, Option<CardId>) {
        self.admit_shared_chat_inner(pane, false, true)
    }

    /// `listed`: `pane` is what its view lists now, so a draft of the same
    /// conversation stays on it rather than in a copy.
    fn admit_shared_chat_inner(
        &mut self,
        pane: &crate::workspace_model::views::Pane,
        resolve_upgrade: bool,
        listed: bool,
    ) -> (Task<Message>, Option<CardId>) {
        let Some(CardRuntime::Chat(mut runtime)) = self.cards.remove(&pane.id) else {
            return (Task::none(), None);
        };
        assert!(runtime.awaiting_admission());
        // The canonical pane may already belong to a close. Admit it
        // through that lifecycle before considering any upgrade attachment.
        let close = match &pane.kind {
            CardKind::Chat(canonical) if listed => self.shared_chat_close(pane.id, canonical),
            _ => None,
        };
        let mut presentation = if listed
            && let Some(source) = self.durable.pending_chat_pane_removals.get(&pane.id)
            && !matches!(&pane.kind, CardKind::Chat(canonical)
                if background_close::returned_pane_source_matches(source, canonical))
        {
            self.release_reused_pane_removal(pane.id)
        } else {
            Task::none()
        };
        if resolve_upgrade
            && close.is_none()
            && let CardKind::Chat(canonical) = &pane.kind
            && chat::client::UpgradeRecovery::is_candidate(&runtime.session, canonical)
        {
            // Similar descriptors are only candidates. Resolve the old source
            // on the authenticated connection and attach this exact target;
            // the existing Ready path waits for the durable upgrade receipt.
            let source = runtime.session.clone();
            runtime.connection = Connection::Connecting;
            self.cards.insert(pane.id, CardRuntime::Chat(runtime));
            if let Some(card) = self.card_state_mut(pane.id) {
                card.kind = pane.kind.clone();
            }
            return (
                Task::batch([
                    presentation,
                    self.start_shared_chat_upgrade(pane.id, source, canonical.clone()),
                ]),
                None,
            );
        }
        Arc::make_mut(&mut self.durable)
            .pending_chat_admissions
            .remove(&pane.id);
        let mut saved_copy = None;
        // Card IDs are presentation identity, not proof that a replacement
        // conversation owns the old draft. Keep an incompatible source beside
        // the current pane, with its original descriptor and content intact.
        let same_source =
            matches!(&pane.kind, CardKind::Chat(session) if session == &runtime.session);
        // A descriptor the daemon reissued for the same conversation, as
        // when it relaunched it after a reboot, still owns this draft.
        let same_conversation = listed
            && !same_source
            && matches!(&pane.kind, CardKind::Chat(session) if same_conversation(session, &runtime.session)
                || self.workspace_model.chat_pane_keeps_draft(pane.id, &runtime.session, session));
        // The copy can only be read and copied, so only text and attachments
        // earn one. A model choice alone stays bound to its own draft and is
        // not offered to the replacement, and whitespace is not text.
        if !same_source && !same_conversation && runtime.has_unsent_words_or_attachments() {
            let retained = CardId::new();
            let mut state = self
                .card_state(pane.id)
                .expect("cached pane exists")
                .clone();
            state.id = retained;
            // The shared descriptor may already have advanced while a
            // strict upgrade attachment was in flight. The copy still owns
            // the runtime's original source, never that newer descriptor.
            state.kind = CardKind::Chat(runtime.session.clone());
            let local_card = state.clone();
            runtime.retarget(self.chat_ui.next_target(retained));
            if let Some(model) = self.chat_ui.draft_models.remove(&pane.id) {
                self.chat_ui.draft_models.insert(retained, model);
            }
            let durable = Arc::make_mut(&mut self.durable);
            if let Some(scope) = durable.card_scopes.get(&pane.id).cloned() {
                durable.card_scopes.insert(retained, scope);
            }
            for channel in &mut durable.channels {
                if let Some(index) = channel.cards.iter().position(|id| *id == pane.id) {
                    channel.cards.insert(index + 1, retained);
                }
            }
            durable
                .pending_chat_admissions
                .insert(retained, runtime.session.clone());
            durable.cards.push(state);
            self.set_presence(retained, self.exposure(pane.id), Residency::Hot);
            self.retain_local_pane(retained);
            self.cards.insert(retained, CardRuntime::Chat(runtime));
            presentation = Task::batch([
                presentation,
                self.checkpoint_retained_chat_copy(pane.id, retained),
            ]);
            saved_copy = Some(retained);
            let position = self.workspace.order().position(|id| id == pane.id);
            if let Some(index) = position {
                let card = WorkspaceCard::new(
                    retained,
                    local_card.title,
                    CardWidth::Fraction(local_card.width_fraction),
                )
                .expect("saved pane is valid");
                let update = self
                    .workspace
                    .add_card(card, index + 1, false)
                    .expect("saved draft has a fresh card identity");
                presentation = Task::batch([
                    presentation,
                    self.apply_viewport(update, false, DurableChange::None),
                ]);
            }
        } else if same_source {
            // Keep the Content object (including cursor/selection) through the
            // actual Ready handler, which replaces only the connection.
            runtime.connection = Connection::Connecting;
            self.cards.insert(pane.id, CardRuntime::Chat(runtime));
        } else if same_conversation {
            // The new runtime restores the draft and its selection. Nothing
            // the old runtime held in flight is replayed.
            self.cards.insert(pane.id, CardRuntime::Chat(runtime));
            self.stash_unsent_chat(pane.id);
            if let Some(CardRuntime::Chat(runtime)) = self.cards.remove(&pane.id)
                && let (CardKind::Chat(canonical), Some(draft)) =
                    (&pane.kind, self.chat_ui.drafts.get(&pane.id))
                && let Some(selection) =
                    RecoveredDraftSelection::capture(&runtime, canonical, draft)
            {
                self.chat_ui
                    .recovered_draft_selections
                    .insert(pane.id, selection);
            }
        }
        if let (Some(CardKind::Chat(saved)), CardKind::Chat(canonical)) = (
            self.card_state(pane.id).map(|card| card.kind.clone()),
            &pane.kind,
        ) {
            self.adopt_shared_chat_identity(pane.id, &saved, canonical);
        }
        if let Some(card) = self.card_state_mut(pane.id) {
            card.kind = pane.kind.clone();
        }
        if !resolve_upgrade
            && !matches!(
                close,
                Some(background_close::SharedChatClose::RemoveReturned)
            )
        {
            // Failed exact lineage is not permission to restart either actor.
            // Keep the source copy inert and leave the canonical pane's retry
            // explicit. A returned pane already due to close can still go.
            let kept_here = self
                .chat_ui
                .drafts
                .get(&pane.id)
                .is_some_and(|draft| !draft.trim().is_empty())
                || self.chat_ui.draft_attachments.contains_key(&pane.id);
            let notice = if saved_copy.is_some() {
                "Could not reconnect this conversation. Your draft is in the pane beside it. Retry to reconnect."
            } else if kept_here {
                "Could not reconnect this conversation. Retry to reconnect; your unsent draft comes back with it."
            } else {
                "Could not reconnect this conversation. Retry to reconnect."
            };
            self.cards
                .insert(pane.id, CardRuntime::Failed(notice.into()));
            return (presentation, saved_copy);
        }
        let task = match &pane.kind {
            CardKind::Chat(session) if session.is_unstarted() => {
                self.stash_unsent_chat(pane.id);
                self.cards.remove(&pane.id);
                self.open_chat(pane.id, session.clone(), chat::Intent::Restore)
            }
            CardKind::Chat(session) => {
                self.cards.entry(pane.id).or_insert(CardRuntime::Loading);
                // A conversation still stopping after its pane closed, or
                // whose stop was refused, attaches as any pane a view shows
                // it on does: after the stop, or to what still runs.
                self.attach_shared_chat_with_close(pane.id, session.clone(), close)
            }
            _ => Task::none(),
        };
        (Task::batch([task, presentation]), saved_copy)
    }
}

fn reopening_pane_matches(
    model: &crate::workspace_model::WorkspaceModel,
    card: CardId,
    attachment: &ReopeningAttachment,
    card_scope: Option<&PathBuf>,
    successor: Option<&chat::Session>,
) -> bool {
    let mut panes = model.views.iter().flat_map(|view| {
        view.panes
            .iter()
            .filter(move |pane| pane.id == card)
            .map(move |pane| (view, pane))
    });
    panes.next().is_some_and(|(view, pane)| {
        view.scope == attachment.scope
            && !view.retired.contains(&card)
            && pane.scope.as_ref() == card_scope
            && matches!(&pane.kind, CardKind::Chat(session)
                if session == &attachment.source || Some(session) == successor)
    }) && panes.next().is_none()
}

fn exact_reopening_successor(
    source: &chat::Session,
    successor: &chat::Session,
    proof: &HostSessionProof,
) -> bool {
    // Even a reset on the same holder must wait for ordinary admission. The
    // excepted actor has the exact saved configuration and conversation.
    successor.proof.as_ref() == Some(proof)
        && source
            .proof
            .as_ref()
            .is_some_and(|old| old != proof && old.boot_id == proof.boot_id)
        && source.id == successor.id
        && source.launch == successor.launch
        && source.native_continuity == successor.native_continuity
        && source.terminal == successor.terminal
        && source.owned_codex_listener == successor.owned_codex_listener
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restoring_native_selection_preserves_both_line_breaks_inside_it() {
        let mut original = text_editor::Content::new();
        for piece in ["a", "\r", "\n", "z"] {
            original.perform(text_editor::Action::Edit(text_editor::Edit::Paste(
                Arc::new(piece.to_owned()),
            )));
        }
        let cursor = text_editor::Cursor {
            position: text_editor::Position { line: 2, column: 0 },
            selection: Some(text_editor::Position { line: 0, column: 1 }),
        };
        attachment_draft::move_to(&mut original, cursor);
        assert_eq!(original.selection().as_deref(), Some("\n\n"));

        let original_text = editor_text(&original);
        let offsets = DraftOffsets::from_editor(&original, &original_text).unwrap();
        let mut rebuilt = text_editor::Content::with_text(original_text.text());
        let rebuilt_text = editor_text(&rebuilt);
        assert!(offsets.cursor(&rebuilt_text).is_some());
        offsets.restore(&mut rebuilt, &rebuilt_text);
        assert_eq!(rebuilt.cursor(), cursor);
        assert_eq!(rebuilt.selection(), original.selection());
        assert_eq!(editor_text(&rebuilt).text(), original_text.text());

        let queued = format!("returned\n{}", original_text.text());
        let mut combined = text_editor::Content::with_text(&queued);
        keep_selection_after_insert(&original, &mut combined, 0);
        assert_eq!(combined.selection(), original.selection());
        assert_eq!(combined.cursor().position.line, 3);
        assert_eq!(editor_text(&combined).text(), queued);
    }

    #[test]
    fn restoring_one_native_line_break_keeps_both_selection_endpoints() {
        let draft = "a\n\r\nz";
        let mut composer = text_editor::Content::with_text(draft);
        let text = editor_text(&composer);
        let offsets = DraftOffsets {
            caret: 3,
            anchor: Some(2),
            line_splits: vec![2, 3],
        };
        assert!(offsets.cursor(&text).is_none());
        offsets.restore(&mut composer, &text);
        assert_eq!(editor_text(&composer).text(), draft);
        assert_eq!(composer.selection().as_deref(), Some("\n"));
        assert_eq!(
            composer.cursor(),
            text_editor::Cursor {
                position: text_editor::Position { line: 2, column: 0 },
                selection: Some(text_editor::Position { line: 1, column: 0 }),
            }
        );
    }

    #[test]
    fn admission_keeps_image_only_draft_and_rehomes_its_exact_source_metadata() {
        chat::attachment_assets::with_test_image(|image| {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            drop(app.new_native_chat(Provider::Claude, Some("/project".into())));
            let card = app.workspace.focused().unwrap();
            let mut source = match app.cards.get(&card).unwrap() {
                CardRuntime::Chat(runtime) => runtime.session.clone(),
                _ => panic!("native draft expected"),
            };
            source.launch.session_id = Some("old-image-thread".into());
            app.card_state_mut(card).unwrap().kind = CardKind::Chat(source.clone());
            app.chat_ui
                .draft_attachments
                .insert(card, vec![image.clone()]);
            app.await_shared_chat_admission(card, source.clone());
            let CardRuntime::Chat(runtime) = app.cards.get(&card).unwrap() else {
                panic!("saved draft expected")
            };
            assert!(runtime.awaiting_admission());
            assert!(runtime.unsent_text().is_empty());
            assert_eq!(runtime.unsent_attachments(), [image.clone()]);
            assert!(!app.chat_ui.draft_attachments.contains_key(&card));

            let mut replacement = app.card_state(card).unwrap().clone();
            let mut canonical = source.clone();
            canonical.id = TerminalId::new();
            canonical.launch.session_id = Some("different-thread".into());
            replacement.kind = CardKind::Chat(canonical);
            let pane = crate::workspace_model::views::Pane::from_card(
                &replacement,
                Some("/project".into()),
            )
            .unwrap();
            let (task, retained) = app.retain_unresolved_shared_upgrade(&pane);
            drop(task);
            let retained = retained.expect("image-only draft must receive an inert source copy");
            let CardRuntime::Chat(runtime) = app.cards.get(&retained).unwrap() else {
                panic!("retained source expected")
            };
            assert_eq!(runtime.session, source);
            assert_eq!(runtime.unsent_attachments(), [image.clone()]);
            let saved = app.persistent_workspace();
            assert_eq!(saved.chat_draft_attachments[&retained], [image]);
            assert!(saved.pending_chat_admissions.contains_key(&retained));
            assert!(
                matches!(app.cards.get(&card), Some(CardRuntime::Failed(_))),
                "review-only admission must not start the replacement provider"
            );
        });
    }

    /// The file a person chose stays with the draft another window's start
    /// set aside, and in the inert copy kept beside the replacement (#2202).
    #[test]
    fn admission_keeps_an_unsent_file_beside_the_draft_images() {
        chat::attachment_assets::with_test_image(|image| {
            let file = chat::Attachment::file("/project/notes.txt");
            let mut app = crate::app::tests::context_inspector_test_app(false);
            drop(app.new_native_chat(Provider::Claude, Some("/project".into())));
            let card = app.workspace.focused().unwrap();
            let mut source = match app.cards.get(&card).unwrap() {
                CardRuntime::Chat(runtime) => runtime.session.clone(),
                _ => panic!("native draft expected"),
            };
            source.launch.session_id = Some("old-file-thread".into());
            app.card_state_mut(card).unwrap().kind = CardKind::Chat(source.clone());
            app.chat_ui
                .draft_attachments
                .insert(card, vec![image.clone(), file.clone()]);
            app.await_shared_chat_admission(card, source.clone());
            let CardRuntime::Chat(runtime) = app.cards.get(&card).unwrap() else {
                panic!("saved draft expected")
            };
            assert_eq!(runtime.unsent_attachments(), [image.clone(), file.clone()]);

            let mut replacement = app.card_state(card).unwrap().clone();
            let mut canonical = source.clone();
            canonical.id = TerminalId::new();
            canonical.launch.session_id = Some("different-thread".into());
            replacement.kind = CardKind::Chat(canonical);
            let pane = crate::workspace_model::views::Pane::from_card(
                &replacement,
                Some("/project".into()),
            )
            .unwrap();
            let (task, retained) = app.retain_unresolved_shared_upgrade(&pane);
            drop(task);
            let retained = retained.expect("a file-carrying draft receives an inert source copy");
            let saved = app.persistent_workspace();
            assert_eq!(saved.chat_draft_attachments[&retained], [image, file]);
        });
    }
}
