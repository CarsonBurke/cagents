//! Cached shared descriptors can present saved text, but cannot start providers.
use super::*;
use crate::session::ChatRebindError;
use crate::workspace_model::views::{Pane, Scope, View};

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
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(in crate::app) struct DraftOffsets {
    caret: usize,
    anchor: Option<usize>,
    /// Native boundaries a whole-string paste could merge with their neighbors.
    line_splits: Vec<usize>,
}

impl DraftOffsets {
    /// Where the caret of `runtime`'s composition is in `draft`, which can
    /// have other unsent messages on their own lines before it.
    pub(super) fn of(runtime: &Runtime, draft: &str) -> Option<Self> {
        let composer = runtime.unsent_composer();
        let words = editor_text(composer);
        let mut offsets = Self::from_editor(composer, &words)?;
        let joined;
        let text = if composer.quotes().is_empty() {
            words.text()
        } else {
            // The words are part of one text with what they quote, which an
            // editor breaks into lines by itself.
            let (whole, at) = composer.joined();
            offsets.caret += at;
            offsets.anchor = offsets.anchor.map(|anchor| anchor + at);
            offsets.line_splits.clear();
            joined = whole;
            &joined
        };
        let prefix = draft.strip_suffix(text)?;
        if text.is_empty() || (!prefix.is_empty() && !prefix.ends_with('\n')) {
            return None;
        }
        offsets.shift_for_insert(0, prefix.len(), draft);
        Some(offsets)
    }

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

/// Puts the caret at a byte of the text `composer` holds, on the line the
/// editor has it on: a lone carriage return begins one too.
pub(super) fn move_caret_to(composer: &mut text_editor::Content, offset: usize) {
    let position = editor_text(composer).position(offset);
    composer.move_to(text_editor::Cursor {
        position,
        selection: None,
    });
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
    /// The conversation it was made in, unless that was in an earlier window:
    /// the pane still holds that window's draft, whatever has its conversation
    /// by now.
    conversation: Option<(TerminalId, Provider, Option<String>)>,
    text_digest: [u8; 32],
    offsets: DraftOffsets,
}

impl RecoveredDraftSelection {
    fn capture(runtime: &Runtime, canonical: &chat::Session, draft: &str) -> Option<Self> {
        Some(Self {
            conversation: Some((
                canonical.id,
                canonical.launch.provider,
                canonical.launch.session_id.clone(),
            )),
            text_digest: Self::digest(draft),
            offsets: DraftOffsets::of(runtime, draft)?,
        })
    }

    /// `offsets` into `draft`, as an earlier window had them.
    pub(super) fn saved(draft: &str, offsets: DraftOffsets) -> Self {
        Self {
            conversation: None,
            text_digest: Self::digest(draft),
            offsets,
        }
    }

    /// Where it is in `draft`, if that is the text it was made in.
    pub(super) fn offsets_in(&self, draft: &str) -> Option<DraftOffsets> {
        (self.text_digest == Self::digest(draft)).then(|| self.offsets.clone())
    }

    pub(super) fn restore_for_draft(
        self,
        session: &chat::Session,
        draft: &str,
        composer: &mut text_editor::Content,
    ) {
        if self
            .conversation
            .as_ref()
            .is_none_or(|(terminal, provider, conversation)| {
                *terminal == session.id
                    && *provider == session.launch.provider
                    && *conversation == session.launch.session_id
            })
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
        if self
            .conversation
            .as_ref()
            .is_some_and(|(terminal, ..)| *terminal != source)
            || before.is_empty()
            || self.text_digest != Self::digest(before)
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

/// `text` under `heading` in a pane that can't send it, with a control named
/// `copy` and the names of what was `attached`.
fn kept_words<'a>(
    heading: &'static str,
    copy: &'static str,
    text: String,
    attached: Vec<String>,
) -> Vec<Element<'a, Message>> {
    let copy = crate::ui_controls::icon_button(crate::ui_controls::Icon::Copy, copy)
        .on_press_maybe(
            (!text.is_empty()).then(|| Message::ChatUi(Action::CopyLiteral(text.clone()))),
        )
        .disabled_reason("The saved draft has no text to copy");
    let mut children = vec![
        widget::flex_row(vec![design::heading(heading).into(), copy.into()])
            .align_items(Alignment::Center)
            .spacing(space::M as u16)
            .into(),
    ];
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
    children
}

pub(super) struct ReopeningAttachment {
    scope: Scope,
    source: chat::Session,
}

/// Outlives the provisional reader so a committed write can still settle
/// after the connection is revoked.
pub(super) struct ReopeningCheckpoint {
    target: Target,
    source: chat::Session,
    successor: chat::Session,
    write: ReopeningWrite,
}

#[derive(PartialEq, Eq)]
enum ReopeningWrite {
    First,
    Retry,
    Saved,
    Failed,
}

impl ReopeningCheckpoint {
    fn writing(&self) -> bool {
        matches!(self.write, ReopeningWrite::First | ReopeningWrite::Retry)
    }

    fn covers(&self, kind: &CardKind) -> bool {
        matches!(kind, CardKind::Chat(session)
            if session == &self.source || session == &self.successor)
    }
}

const REOPENING_GRACE: Duration = Duration::from_secs(15);

pub(super) fn reopening_expiry(
    deadline: &Instant,
) -> impl cosmic::iced::futures::Stream<Item = Message> + use<> {
    let deadline = *deadline;
    cosmic::iced::futures::stream::once(async move {
        tokio::time::sleep_until(deadline.into()).await;
        Message::ChatUi(Action::ReopeningExpired(deadline))
    })
}

impl Runtime {
    pub(super) fn awaiting_admission(&self) -> bool {
        matches!(self.connection, Connection::AwaitingAdmission)
    }

    pub(super) fn reopening_save_source(&self) -> Option<&chat::Session> {
        self.reopening.as_ref().map(|attachment| &attachment.source)
    }

    fn reopening_recovery(&self) -> Option<&chat::client::UpgradeRecovery> {
        let attachment = self.reopening.as_ref()?;
        let handle = self.handle()?;
        handle.authenticated_upgrade_recovery().filter(|recovery| {
            handle.is_connected()
                && recovery.source() == &attachment.source
                && recovery.replacement() == &self.session
                && handle.session() == self.session
                && handle.snapshot().session_id == self.session.launch.session_id
        })
    }

    /// Whether the unsent draft holds anything worth keeping: text other
    /// than whitespace, or an attachment.
    pub(super) fn has_unsent_words_or_attachments(&self) -> bool {
        !self.unsent_attachments().is_empty()
            || self.attachment_inserts.owes_device()
            || !self.unsent_text().trim().is_empty()
            || !self.history.set_aside().is_empty()
    }

    pub(super) fn pending_admission_view(
        &self,
        trailing_clearance: f32,
        pending: PendingPane,
    ) -> Element<'_, Message> {
        let fenced = matches!(pending, PendingPane::Fenced);
        let card = self.target.card;
        // What waits in the queue is shown with it, as the next pane sends it.
        let (text, attachments) = self.persistent_draft();
        // Files and images wait with the text; their names say they were kept.
        let attached = attachments
            .iter()
            .map(Attachment::label)
            .chain(self.attachment_inserts.left_unsent_labels())
            .collect::<Vec<_>>();
        let unsent = !text.trim().is_empty() || !attached.is_empty();
        let mut children = Vec::new();
        // What was just tried here, answered where the composer will be read
        // once the pane is open, and so ahead of what the pane says of itself.
        children.extend(self.composer_note_view(None, false));
        // Why the pane waits leads: an update restore the daemon is still
        // running or holds, when that is the reason, above the draft it kept.
        if let PendingPane::Waiting { held, retry } = pending {
            let (title, explanation) = self.update_wait.admission(held, unsent);
            if let Some(title) = title {
                children.push(design::title(title).into());
            }
            children.push(design::body(explanation).into());
            if retry {
                children.push(
                    widget::row::with_children(vec![
                        crate::ui_controls::button::primary(CommonAction::TryAgain.label())
                            .id(card_control_id(card, "failed.retry"))
                            .name("Try again: Agent")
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
        // Messages the conversation may already have are the person's words
        // too, and nothing else in this pane shows them.
        let unconfirmed = self.commands.unconfirmed();
        if !unconfirmed.is_empty() {
            let (texts, attached): (Vec<_>, Vec<_>) = unconfirmed
                .iter()
                .map(|message| {
                    let prompt = &message.outgoing.prompt;
                    (
                        prompt.text(),
                        prompt.attachments.iter().map(Attachment::label),
                    )
                })
                .unzip();
            children.extend(kept_words(
                view::UNCONFIRMED_LABEL,
                "Copy messages not confirmed",
                texts.join("\n\n"),
                attached.into_iter().flatten().collect(),
            ));
            children.push(
                design::caption(
                    "This may have reached the agent. Check the chat before writing it again.",
                )
                .into(),
            );
        }
        // An empty saved draft would only look like something to copy, where
        // the pane may have nothing unsent.
        if unsent {
            children.extend(kept_words(
                "Saved draft",
                "Copy saved draft",
                text,
                attached,
            ));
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
        // The admission's proof is the window's workspace observer's, which
        // watches the primary. Another device's daemon could never match
        // it, so a pane there isn't asked to, and waits for the ordinary
        // admission once the workspace has reopened.
        let endpoint = crate::device::registry().primary();
        if self.card_endpoint(card).ok() != Some(endpoint) {
            return Task::none();
        }
        // This attachment belongs to a new writer hold. A settled receipt
        // from the previous hold must not fence its predecessor.
        self.forget_settled_reopening_checkpoint(card);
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
                upgrade_unsaved: false,
                resume_committed: false,
                shared_attachment: None,
                reopening_admission: Some((scope, proof.clone())),
                behind: None,
            })),
        );
        let sender = self.chat_ui.sender.clone();
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                let socket = endpoint
                    .existing_socket_path()
                    .map_err(|error| chat::StartFailure::retry(error.to_string()))?;
                let mut client = crate::control::ControlClient::connect(&socket)
                    .map_err(|error| chat::StartFailure::retry(error.to_string()))?;
                if client.proof() != &proof {
                    return Err(
                        "The background service changed while your projects were loading".into(),
                    );
                }
                if !matches!(
                    client.workspace_registry_identity(),
                    Err(crate::control::ControlError::Remote {
                        code: crate::terminal_ipc::ProtocolErrorCode::StoreBusy,
                        retryable: true,
                        ..
                    })
                ) {
                    return Err("Your projects are no longer loading".into());
                }
                let resolved = client
                    .resolve_existing_chat(source.clone())
                    .map_err(|error| chat::StartFailure::retry(error.to_string()))?
                    .ok_or("Update this device's background service to rejoin the saved chat.")?;
                if !exact_reopening_successor(&source, &resolved, &proof) {
                    return Err("The running chat no longer matches the saved pane".into());
                }
                // The attachment obtains its own resolution grant for this
                // exact pair. A different daemon or actor cannot use it.
                ClientHandle::connect_upgrade_with_intent(
                    endpoint,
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
        let snapshot = handle.snapshot();
        let (state, background) = handle.take_activity();
        let activity = Activity::new(replacement.launch.provider, state);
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
        let replacement_id = replacement.id;
        runtime.retarget(target);
        runtime.set_session(replacement);
        runtime.reopening = Some(ReopeningAttachment { scope, source });
        runtime.connection = Connection::Live(handle);
        runtime.set_disconnected(false);
        runtime.commands.ask_all_unconfirmed_again();
        runtime.error = None;
        runtime.warm = None;
        runtime.release_transcript_caches();
        runtime.show_attached(visible, activity.state);
        runtime.refresh();
        runtime.settle_opening();
        let stop_target = runtime.take_stop_on_return();
        let should_stop = stop_target.is_some_and(|stop| {
            let check_snapshot = if runtime.snapshot.items.is_empty()
                && runtime.snapshot.generation == snapshot.generation
            {
                &snapshot
            } else {
                &runtime.snapshot
            };
            !runtime.provider_stopped() && stop.matches(&runtime.session, check_snapshot)
        });
        self.trim_warm_chats();
        self.decision_inbox.clear_disconnected(replacement_id);
        self.sync_decision_inbox_summary();
        self.lifecycle.remove(card);
        self.set_residency(card, Residency::Hot);
        self.resolve_notice(NoticeKey::ChatAttach(card));
        self.observe_agent_status_for_card(card, Some(activity), background);
        let stop_returned = if should_stop {
            self.interrupt_live_turn(target)
        } else {
            Task::none()
        };
        Task::batch([stop_returned, self.ask_unconfirmed(target)])
    }

    pub(in crate::app) fn chat_has_reopening_attachment(&self, card: CardId) -> bool {
        matches!(self.cards.get(&card), Some(CardRuntime::Chat(runtime)) if runtime.reopening.is_some())
    }

    pub(super) fn reopening_chats(&self) -> impl Iterator<Item = (CardId, &Runtime)> {
        self.cards
            .iter()
            .filter_map(|(&card, runtime)| match runtime {
                CardRuntime::Chat(runtime) if runtime.reopening.is_some() => {
                    Some((card, runtime.as_ref()))
                }
                _ => None,
            })
    }

    pub(super) fn reopening_completed_queue_target(
        &self,
        target: Target,
        receipt: &CompletedChatQueue,
    ) -> bool {
        if let Some(runtime) = self.chat_runtime(target)
            && let Some(attachment) = runtime.reopening.as_ref()
        {
            return receipt.source == runtime.session
                && self.card_state(target.card).is_some_and(|state| {
                    state.existence.is_open()
                        && matches!(&state.kind, CardKind::Chat(session)
                            if session == &attachment.source || session == &runtime.session)
                });
        }
        if let Some(runtime) = self.chat_runtime(target)
            && runtime.awaiting_admission()
            && runtime.reopening_queue_source.as_ref() == Some(&receipt.source)
        {
            // A final queue can already be in the wake channel when the
            // observer revokes its reader.
            return self.card_state(target.card).is_some_and(|state| {
                state.existence.is_open()
                    && matches!(&state.kind, CardKind::Chat(session) if session == &runtime.session)
            });
        }
        // The client sends queue wakes as soon as its grant-bound connection
        // is authenticated. The queue can reach the reducer before Ready.
        self.chat_ui.attempt(target.card).is_some_and(|attempt| {
            attempt.target == target
                && attempt
                    .reopening_admission
                    .as_ref()
                    .is_some_and(|(scope, proof)| {
                        self.reopening_chat_scope(target.card, &attempt.session) == Some(scope)
                            && exact_reopening_successor(&attempt.session, &receipt.source, proof)
                    })
        })
    }

    fn return_to_shared_chat_admission(&mut self, card: CardId) {
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card)
            && let Some(attachment) = runtime.reopening.take()
        {
            runtime.connection = Connection::AwaitingAdmission;
            let successor = std::mem::replace(&mut runtime.session, attachment.source.clone());
            let projected_successor = CardKind::Chat(successor.clone());
            runtime.reopening_queue_source = Some(successor);
            if self
                .card_state(card)
                .is_some_and(|state| state.kind == projected_successor)
                && let Some(state) = self.card_state_mut(card)
            {
                state.kind = CardKind::Chat(attachment.source);
            }
        }
    }

    pub(super) fn reopening_chat_disconnected(&mut self, card: CardId) -> Task<Message> {
        self.return_to_shared_chat_admission(card);
        if self.workspace_write_held() {
            Task::none()
        } else {
            self.reconcile_shared_views()
        }
    }

    pub(in crate::app) fn forget_reopening_chat_starts(&mut self) {
        self.chat_ui.reopening_deadline = None;
        self.chat_ui.phases.retain(|_, phase| {
            !matches!(phase, Phase::Starting(attempt) if attempt.reopening_admission.is_some())
        });
    }

    pub(in crate::app) fn validate_reopening_chat_proof(
        &mut self,
        proof: Option<&HostSessionProof>,
    ) {
        let invalid = self
            .reopening_chats()
            .filter(|(_, runtime)| proof.is_none() || runtime.session.proof.as_ref() != proof)
            .map(|(card, _)| card)
            .collect::<Vec<_>>();
        for card in invalid {
            self.return_to_shared_chat_admission(card);
        }
    }

    /// An authenticated attachment can outlast the writer hold. Check the
    /// installed canonical rows, before a local overlay can hide a move,
    /// duplicate or removal.
    pub(in crate::app) fn validate_reopening_chat_panes(&mut self) {
        let mut attachments = self
            .reopening_chats()
            .map(|(card, _)| (card, None))
            .collect::<HashMap<_, _>>();
        if attachments.is_empty() {
            return;
        }
        if self.durable.workspace_model_identity == Some(self.workspace_model.identity) {
            for view in &self.workspace_model.views {
                for pane in &view.panes {
                    if let Some(valid) = attachments.get_mut(&pane.id) {
                        *valid = Some(valid.is_none() && self.reopening_chat_matches(view, pane));
                    }
                }
            }
        }
        for (card, valid) in attachments {
            if valid != Some(true) {
                self.return_to_shared_chat_admission(card);
            }
        }
    }

    pub(in crate::app) fn arm_reopening_chat_deadline(&mut self) {
        if self.chat_ui.reopening_deadline.is_none() && self.reopening_chats().next().is_some() {
            self.chat_ui.reopening_deadline = Some(Instant::now() + REOPENING_GRACE);
        }
    }

    #[cfg(test)]
    pub(in crate::app) fn reopening_chat_deadline(&self) -> Option<Instant> {
        self.chat_ui.reopening_deadline
    }

    pub(super) fn expire_reopening_chats(&mut self, deadline: Instant) -> Task<Message> {
        if self.chat_ui.reopening_deadline != Some(deadline) {
            return Task::none();
        }
        self.chat_ui.reopening_deadline = None;
        let expired = self
            .reopening_chats()
            .filter(|(card, _)| !self.chat_ui.reopening_checkpoints.contains_key(card))
            .map(|(card, _)| card)
            .collect::<Vec<_>>();
        for &card in &expired {
            self.return_to_shared_chat_admission(card);
            self.reopening_chat_notice(card, |pane| {
                format!("Reconnecting {pane} is taking longer than expected.")
            });
        }
        if expired.is_empty()
            || self.workspace_write_held()
            || self.shared_views.registry_unavailable
        {
            Task::none()
        } else {
            self.reconcile_shared_views()
        }
    }

    fn reopening_chat_notice(&mut self, card: CardId, message: impl FnOnce(&str) -> String) {
        let pane = self
            .notice_pane_name(card)
            .unwrap_or_else(|| "this chat".to_owned());
        self.report_notice(
            TransientNotice::warning(Raised::Background, message(&pane))
                .with_key(NoticeKey::ChatAttach(card)),
        );
    }

    fn reopening_chat_matches(&self, view: &View, pane: &Pane) -> bool {
        let card = pane.id;
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card) else {
            return false;
        };
        let Some(attachment) = &runtime.reopening else {
            return false;
        };
        attachment.scope == view.scope
            && self.durable.pending_chat_admissions.get(&card) == Some(&attachment.source)
            && !view.retired.contains(&card)
            && !self.shared_views.closed.contains(&card)
            && !self.shared_views.quarantined.contains(&card)
            && !self.durable.local_only_cards.contains(&card)
            && !self.pane_close_owned(card)
            && !self.pane_transfer_pending(card)
            && !self.holds_reopen(card)
            && !self.durable.pending_chat_pane_removals.contains_key(&card)
            && pane.scope.as_ref() == self.durable.card_scopes.get(&card)
            && self.card_state(card).is_some_and(|state| {
                state.existence.is_open()
                    && matches!(&state.kind, CardKind::Chat(session)
                            if session == &attachment.source || session == &runtime.session)
            })
            && matches!(&pane.kind, CardKind::Chat(session)
                if (!self.chat_ui.reopening_checkpoints.contains_key(&card) && session == &attachment.source)
                    || (self.shared_views.reopening.is_none() && session == &runtime.session))
    }

    /// Projects an already attached chat without restarting its runtime.
    /// The saved descriptor advances only through the authenticated receipt.
    pub(in crate::app) fn project_reopening_chat(
        &mut self,
        view: &View,
        pane: &Pane,
    ) -> Option<Task<Message>> {
        if !self.chat_has_reopening_attachment(pane.id) {
            return None;
        }
        if !self.reopening_chat_matches(view, pane) {
            self.return_to_shared_chat_admission(pane.id);
            return None;
        }
        let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&pane.id) else {
            return None;
        };
        if self.chat_ui.reopening_checkpoints.contains_key(&pane.id)
            || self.shared_views.reopening.is_some()
            || !matches!(&pane.kind, CardKind::Chat(canonical) if canonical == &runtime.session)
            || !self.workspace_model.views.iter().any(|raw| {
                raw.scope == view.scope
                    && raw
                        .panes
                        .iter()
                        .any(|listed| listed.id == pane.id && listed.kind == pane.kind)
            })
        {
            return Some(Task::none());
        }
        let Some(recovery) = runtime.reopening_recovery().cloned() else {
            self.return_to_shared_chat_admission(pane.id);
            return None;
        };
        let target = runtime.target;
        Some(self.write_reopening_checkpoint(target, recovery, ReopeningWrite::First))
    }

    fn write_reopening_checkpoint(
        &mut self,
        target: Target,
        recovery: chat::client::UpgradeRecovery,
        write: ReopeningWrite,
    ) -> Task<Message> {
        self.chat_ui.reopening_checkpoints.insert(
            target.card,
            ReopeningCheckpoint {
                target,
                source: recovery.source().clone(),
                successor: recovery.replacement().clone(),
                write,
            },
        );
        let receipt = self
            .session
            .as_ref()
            .ok_or_else(|| ChatRebindError::Failed("cagents can't save right now".into()))
            .and_then(|writer| writer.rebind_authenticated_chat_upgrade(target.card, recovery));
        cosmic::task::future(async move {
            Message::ChatUi(Action::ReopeningCommitted(
                target,
                rebind_receipt(receipt).await,
            ))
        })
    }

    /// Keep ordinary admission from starting another write while the first
    /// one's result is still in flight. A committed successor also outranks
    /// a view that still lists the exact predecessor.
    pub(in crate::app) fn defer_reopening_admission(&mut self, pane: &Pane) -> Option<bool> {
        if self.chat_has_reopening_attachment(pane.id) {
            return None;
        }
        let checkpoint = self.chat_ui.reopening_checkpoints.get(&pane.id)?;
        if self
            .card_state(pane.id)
            .is_none_or(|state| !checkpoint.covers(&state.kind))
            || !checkpoint.covers(&pane.kind)
            || checkpoint.write == ReopeningWrite::Saved
                && matches!(&pane.kind, CardKind::Chat(session) if session == &checkpoint.successor)
        {
            if !checkpoint.writing() {
                self.chat_ui.reopening_checkpoints.remove(&pane.id);
            }
            return None;
        }
        Some(
            checkpoint.write == ReopeningWrite::Failed
                || matches!(&pane.kind, CardKind::Chat(session) if session == &checkpoint.source),
        )
    }

    /// Publish the view's descriptor while a saved successor waits for this
    /// window to observe its canonical row.
    pub(in crate::app) fn held_reopening_kind(
        &self,
        scope: &Scope,
        card: CardId,
    ) -> Option<&CardKind> {
        let checkpoint = self.chat_ui.reopening_checkpoints.get(&card)?;
        if checkpoint.writing()
            || !self
                .card_state(card)
                .is_some_and(|state| checkpoint.covers(&state.kind))
        {
            return None;
        }
        self.workspace_model.views.iter().find(|view| &view.scope == scope)?
            .panes.iter().find(|pane| pane.id == card && if checkpoint.write == ReopeningWrite::Failed {
                checkpoint.covers(&pane.kind)
            } else {
                matches!(&pane.kind, CardKind::Chat(session) if session == &checkpoint.source)
            })
            .map(|pane| &pane.kind)
    }

    pub(super) fn forget_settled_reopening_checkpoint(&mut self, card: CardId) {
        if self
            .chat_ui
            .reopening_checkpoints
            .get(&card)
            .is_some_and(|checkpoint| !checkpoint.writing())
        {
            self.chat_ui.reopening_checkpoints.remove(&card);
        }
    }

    fn reopening_write_failed(&self, card: CardId) -> bool {
        !self.workspace_write_held()
            && self
                .chat_ui
                .reopening_checkpoints
                .get(&card)
                .is_some_and(|checkpoint| checkpoint.write == ReopeningWrite::Failed)
    }

    pub(in crate::app) fn retry_failed_reopening_chat(
        &mut self,
        card: CardId,
    ) -> Option<Task<Message>> {
        if !self.reopening_write_failed(card) {
            return None;
        }
        self.chat_ui.reopening_checkpoints.remove(&card);
        Some(self.reconcile_shared_views())
    }

    pub(super) fn reopening_write_sources(&self) -> impl Iterator<Item = (CardId, &chat::Session)> {
        self.chat_ui.reopening_checkpoints.iter().filter_map(|(&card, checkpoint)| {
            (checkpoint.writing()
                && self.card_state(card).is_some_and(|state| state.existence.is_open()
                    && matches!(&state.kind, CardKind::Chat(session) if session == &checkpoint.successor)))
                .then_some((card, &checkpoint.source))
        })
    }

    pub(super) fn finish_reopening_chat_checkpoint(
        &mut self,
        target: Target,
        result: Result<(), ChatRebindError>,
    ) -> Task<Message> {
        if self
            .chat_ui
            .reopening_checkpoints
            .get(&target.card)
            .is_none_or(|checkpoint| checkpoint.target != target || !checkpoint.writing())
        {
            return Task::none();
        }
        self.validate_reopening_chat_panes();
        let mut checkpoint = self
            .chat_ui
            .reopening_checkpoints
            .remove(&target.card)
            .unwrap();
        let recovery = self
            .chat_runtime(target)
            .and_then(Runtime::reopening_recovery);
        let card = target.card;
        let current = !self.shared_views.closed.contains(&card)
            && !self.pane_close_owned(card)
            && self
                .card_state(card)
                .is_some_and(|state| state.existence.is_open() && checkpoint.covers(&state.kind));
        if let Err(error) = result {
            if current
                && checkpoint.write == ReopeningWrite::First
                && matches!(error, ChatRebindError::Busy(_))
                && let Some(recovery) = recovery.cloned()
            {
                return self.write_reopening_checkpoint(target, recovery, ReopeningWrite::Retry);
            }
            tracing::warn!(%card, %error, "could not save a retained chat's workspace handoff");
            if current {
                self.return_to_shared_chat_admission(card);
                checkpoint.write = ReopeningWrite::Failed;
                self.chat_ui.reopening_checkpoints.insert(card, checkpoint);
                self.reopening_chat_notice(card, |pane| {
                    format!("Couldn’t reconnect {pane}. Choose Try again in the pane.")
                });
            }
            return Task::none();
        }
        // A close or an unrelated replacement still wins. A disconnected
        // reader does not undo a successful write for this exact pane.
        if !current {
            return Task::none();
        }
        let keep_reader = recovery.is_some();
        self.restore_reopening_saved_queue(card, &checkpoint.source, &checkpoint.successor);
        if !keep_reader {
            self.return_to_shared_chat_admission(card);
            let successor = checkpoint.successor.clone();
            self.install_chat_session(card, successor.clone());
            if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card)
                && (runtime.session == checkpoint.source || runtime.session == successor)
            {
                runtime.set_session(successor.clone());
                runtime.connection = Connection::AwaitingAdmission;
            } else {
                self.await_shared_chat_admission(card, successor.clone());
            }
            Arc::make_mut(&mut self.durable)
                .pending_chat_admissions
                .insert(card, successor);
            checkpoint.write = ReopeningWrite::Saved;
            self.chat_ui.reopening_checkpoints.insert(card, checkpoint);
            let _ = self.save_workspace_with_view_publication(|_| {});
            return if self.workspace_write_held() || self.shared_views.registry_unavailable {
                Task::none()
            } else {
                self.reconcile_shared_views()
            };
        }
        self.chat_runtime_mut(target).unwrap().reopening = None;
        let session = checkpoint.successor;
        self.startup_gate
            .initial_panes
            .settled(target.card, session.id);
        Arc::make_mut(&mut self.durable)
            .pending_chat_admissions
            .remove(&target.card);
        self.install_chat_session(target.card, session);
        self.persist();
        // An idle conversation reports no change that would send its queue.
        self.dispatch_queued(target)
    }

    fn restore_reopening_saved_queue(
        &mut self,
        card: CardId,
        source: &chat::Session,
        successor: &chat::Session,
    ) {
        let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) else {
            return;
        };
        if &runtime.session != source && &runtime.session != successor {
            return;
        }
        let mut saved = self.chat_ui.waiting.remove(&card).unwrap_or_default();
        if runtime.complete_exit_queue {
            // What its last queue named is in the draft by now.
            saved.settle(|id| runtime.queue_taken_back(id));
        }
        if saved.stopped || saved.host == source.proof {
            // The live reader can already have taken a queued message
            // back while the window still held the predecessor's save.
            saved
                .messages
                .retain(|message| !runtime.queue_taken_back(&message.id));
            let snapshot = runtime.latest_snapshot();
            let waiting = unaccounted(&snapshot, saved.messages);
            if saved.stopped {
                runtime.restore_confirmed_queue(
                    &snapshot,
                    &[QueueForDraft::of(source, &waiting)],
                    RecoveredDelivery::Uncertain,
                    &mut self.chat_ui.returned_queue_messages,
                );
            } else {
                runtime.restore_waiting(waiting, &mut self.chat_ui.returned_queue_messages);
            }
        }
        runtime.restore_exited_queue(&mut self.chat_ui.returned_queue_messages);
    }

    pub(in crate::app) fn chat_awaiting_admission(&self, card: CardId) -> bool {
        matches!(self.cards.get(&card), Some(CardRuntime::Chat(runtime)) if runtime.awaiting_admission())
    }

    /// Whether `card` waits to be admitted to a view that lists it with the
    /// conversation it holds, as while projects load or the service has just
    /// been replaced. That conversation may be at work, and closing the pane
    /// takes it out of every window, unlike saved text no view lists.
    pub(in crate::app) fn chat_awaits_its_view(&self, card: CardId) -> bool {
        self.chat_awaiting_admission(card)
            && !self.is_retained_chat_copy(card)
            && !self.shared_views.quarantined.contains(&card)
            && !self.shared_views.closed.contains(&card)
            && self.card_state(card).is_some_and(|state| {
                let CardKind::Chat(held) = &state.kind else {
                    return false;
                };
                !held.is_unstarted()
                    && self
                        .workspace_model
                        .views
                        .iter()
                        .filter(|view| !view.retired.contains(&card))
                        .flat_map(|view| &view.panes)
                        .any(|pane| {
                            pane.id == card
                                && matches!(&pane.kind, CardKind::Chat(listed)
                                    if listed.id == held.id)
                        })
            })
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
                retry: self.reopening_chat_retry(card).is_some()
                    || self.reopening_write_failed(card),
            }
        }
    }

    /// Whether the chat `card`, which awaits admission, is on its way: not a
    /// copy, not fenced, and not waiting for the reader to try again.
    pub(in crate::app) fn chat_opens_by_itself(&self, card: CardId) -> bool {
        matches!(
            self.pending_pane(card),
            PendingPane::Waiting { retry: false, .. }
        )
    }

    /// Has the answers stashed from the chat `card` follow its conversation to
    /// `session`, which goes on with it.
    pub(in crate::app) fn carry_unsent_answers(&mut self, card: CardId, session: &chat::Session) {
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card) {
            for answer in &mut self.chat_ui.unsent_answers {
                if answer.chat == runtime.session.id {
                    answer.chat = session.id;
                }
            }
        }
    }

    /// Stashes what the chat `card` shows and takes away its runtime, so the
    /// pane reopens as `session` with the same draft, attachments, queued
    /// prompts and model, and with its caret and selection where they were.
    pub(in crate::app) fn stash_for_reopen(&mut self, card: CardId, session: &chat::Session) {
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card)
            && !session.is_unstarted()
        {
            let held = runtime.take_held_prompts();
            if !held.is_empty() {
                self.chat_ui
                    .held_for_update
                    .entry(card)
                    .or_default()
                    .extend(held);
            }
        }
        self.stash_for_successor(card);
        self.carry_unsent_answers(card, session);
        if let Some(CardRuntime::Chat(runtime)) = self.cards.remove(&card)
            && let Some(draft) = self.chat_ui.drafts.get(&card)
            && let Some(selection) = RecoveredDraftSelection::capture(&runtime, session, draft)
        {
            self.chat_ui
                .recovered_draft_selections
                .insert(card, selection);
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
            self.settings.syntax_theme(),
        );
        // What waited in its queue waits on, for the conversation to open. A
        // copy kept here never opens it, and has only a composer.
        if self.durable.local_only_cards.contains(&card) {
            self.draft_saved_queue(card);
        }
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
                        .map_err(|error| format!("Saving stopped: {error}"))?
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
        let Some(previous) = self
            .chat_ui
            .attempt(card)
            .and_then(|attempt| attempt.shared_attachment.as_ref())
            .map(|attachment| attachment.session().clone())
        else {
            return (Task::none(), None);
        };
        self.chat_ui.phases.remove(&card);
        self.retain_shared_upgrade_source(card, &previous)
    }

    pub(in crate::app) fn retain_shared_upgrade_source(
        &mut self,
        card: CardId,
        previous: &chat::Session,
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
        let source = runtime.session.clone();
        // A snapshot can still list a pane another client has closed, so a
        // closed or retired pane doesn't count.
        let listed = self
            .workspace_model
            .views
            .iter()
            .filter(|view| !view.retired.contains(&card))
            .flat_map(|view| &view.panes)
            .find(|listed| listed.id == card && !self.shared_views.closed.contains(&card))
            .cloned();
        if let Some(listed) = listed
            && let CardKind::Chat(canonical) = &listed.kind
        {
            // A pending removal belongs to ordinary admission, which releases
            // or honors it before reusing the pane.
            let attaches = !self.durable.pending_chat_pane_removals.contains_key(&card)
                && self.shared_chat_close(card, canonical).is_none()
                && self.workspace_write_admission().is_some()
                && !self.shared_views.quarantined.contains(&card);
            // Without a confirmed thread, only the daemon's exact upgrade
            // grant can establish that the actor owns this draft.
            if attaches
                && canonical
                    .launch
                    .session_id
                    .as_deref()
                    .is_some_and(|id| !id.is_empty())
                && let Some(proof) = canonical.proof.as_ref().filter(|proof| proof.is_complete())
                && previous
                    .proof
                    .as_ref()
                    .is_some_and(HostSessionProof::is_complete)
                && source
                    .proof
                    .as_ref()
                    .is_some_and(HostSessionProof::is_complete)
                && exact_reopening_successor(previous, canonical, proof)
                && exact_reopening_successor(&source, canonical, proof)
            {
                // Only the daemon proof changed, including relative to the
                // draft's source. Follow the exact published descriptor with
                // an attach-only request and keep the same editor while it runs.
                if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) {
                    runtime.connection = Connection::Connecting;
                }
                if let Some(state) = self.card_state_mut(card) {
                    state.kind = listed.kind.clone();
                }
                let task = self.start_shared_chat_attachment(
                    card,
                    source,
                    SharedChatAttachment::Reissued(canonical.clone()),
                );
                return (task, None);
            }
            // A service that takes a chat over publishes it under its own
            // proof first, and moments later with the name the provider gave
            // the conversation, while this window still asks about the first.
            // The grant then has to be asked for again, for what the view
            // lists now. Not while storage may already be recording the
            // first: it would no longer hold the source the second succeeds.
            if attaches
                && canonical != previous
                && chat::client::UpgradeRecovery::is_candidate(&source, canonical)
                && !self
                    .chat_ui
                    .rebinding
                    .iter()
                    .any(|target| target.card == card)
            {
                return self.admit_shared_chat_inner(&listed, true, true);
            }
            // The same conversation keeps the draft on the pane that lists it.
            if same_conversation(canonical, &source) {
                self.adopt_shared_chat_identity(card, &source, canonical);
                return self.admit_shared_chat_inner(&listed, false, true);
            }
        }
        // Otherwise the card's own pane may already be retired or replaced,
        // so its Content can't be assumed to belong there: it is kept as a
        // copy.
        if let CardKind::Chat(canonical) = &pane.kind {
            self.adopt_shared_chat_identity(card, &source, canonical);
        }
        self.admit_shared_chat_inner(&pane, false, false)
    }

    pub(in crate::app) fn shared_upgrade_target_changed(
        &self,
        pane: &crate::workspace_model::views::Pane,
    ) -> bool {
        self.chat_ui
            .attempt(pane.id)
            .and_then(|attempt| attempt.shared_attachment.as_ref())
            .is_some_and(
                |attachment| !matches!(&pane.kind, CardKind::Chat(session) if session == attachment.session()),
            )
    }

    /// Whether the start `attempted` gave way to an attachment to the same
    /// chat where its view lists it now, as when the daemon publishes the chat
    /// it reopened before it answers. What waited for that start waits on.
    pub(super) fn start_superseded(&self, attempted: Target) -> bool {
        self.chat_ui.attempt(attempted.card).is_some_and(|attempt| {
            attempt.target != attempted && attempt.shared_attachment.is_some()
        })
    }

    /// Whether the chat of the start `attempted` is attached by another one,
    /// though its provider may not be ready yet. What that connection reports
    /// next settles what waited for the start.
    pub(super) fn chat_came_back_otherwise(&self, attempted: Target) -> bool {
        matches!(
            self.cards.get(&attempted.card),
            Some(CardRuntime::Chat(runtime))
                if runtime.target != attempted
                    && runtime.connected()
                    && !runtime.provider_stopped()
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
                        && attempt.shared_attachment.is_none())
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
        if !resolve_upgrade {
            // Only an explicit retry reconnects it. A message that waited for
            // it is the reader's draft again rather than sent by that retry.
            runtime.return_unconnected_followups();
        }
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
                    self.start_shared_chat_attachment(
                        pane.id,
                        source,
                        SharedChatAttachment::Upgrade(canonical.clone()),
                    ),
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
        // What waited for the old conversation's turn must not go to another.
        // What is already on its way is kept as unconfirmed instead.
        if !same_source && !same_conversation {
            if !runtime.followups_sending() {
                runtime.return_followups();
            }
            // The other conversation doesn't ask this one's questions.
            runtime.return_answers();
        }
        // The copy can only be read and copied, so only text and attachments
        // earn one, and messages the old conversation may have. A model choice alone stays bound to its own draft and is
        // not offered to the replacement, and whitespace is not text.
        if !same_source
            && !same_conversation
            && (runtime.has_unsent_words_or_attachments()
                || !runtime.followups.is_empty()
                || !runtime.commands.unconfirmed().is_empty())
        {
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
                let card = WorkspaceCard::from_saved(
                    retained,
                    &local_card.title,
                    local_card.width_fraction,
                );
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
            if let CardKind::Chat(canonical) = &pane.kind {
                self.stash_for_reopen(pane.id, canonical);
            } else {
                self.stash_unsent_chat(pane.id);
                self.cards.remove(&pane.id);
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
                || self.chat_ui.draft_attachments.contains_key(&pane.id)
                || self.chat_ui.held_for_update.contains_key(&pane.id);
            let notice = if saved_copy.is_some() {
                "Could not reconnect this chat. Your draft is in the pane beside it. Try again to reconnect."
            } else if kept_here {
                "Could not reconnect this chat. Try again to reconnect; your unsent draft comes back with it."
            } else {
                "Could not reconnect this chat. Try again to reconnect."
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

    /// The chat's last queue can come before its place is saved. It settles
    /// what was saved, but for a message asked back that it doesn't name.
    #[test]
    fn a_saved_place_returns_what_was_asked_back_after_the_last_queue() {
        use super::super::tests::{KNOWN_THREAD, chat_runtime, live_app_for};
        let (mut app, card, _) = live_app_for(Provider::Claude, Some(KNOWN_THREAD));
        let source = chat_runtime(&app, card).session.clone();
        let messages = ["settled", "asked back", "named"]
            .map(|text| chat::QueuedMessage::new(text.into(), text.into()));
        let named = messages[2].clone();
        app.chat_ui.waiting.insert(
            card,
            SavedQueue {
                returning: vec!["asked back".into(), "named".into()],
                messages: messages.to_vec(),
                stopped: true,
                ..SavedQueue::default()
            },
        );
        let receipt = CompletedChatQueue::new(source.clone(), vec![named], true).unwrap();
        drop(app.restore_completed_chat_queues(card, vec![receipt], true));
        app.restore_reopening_saved_queue(card, &source, &source);
        assert_eq!(
            chat_runtime(&app, card).composer.text().trim(),
            "named\nasked back"
        );
        assert!(!app.chat_ui.waiting.contains_key(&card));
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
