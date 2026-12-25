//! Asynchronous composer input and Send admission for a single draft.
//!
//! The shell supplies a cancellation lease from the shared worker pool and
//! runs clipboard, file chooser, and staging tasks. It maps the draft's
//! captured carets with the native editor's existing offset rules. This
//! reducer owns the exact requests, their ordering, and any Send waiting on
//! them. Neither a worker result nor a projection grants permission to send.

use std::marker::PhantomData;

use cagents::chat::PromptMode;
use cagents::model::{CardId, OperationId};
use cagents_ui_kit::editor_history::{Side, TextChange};
use cosmic::widget::text_editor::Cursor;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Target {
    pub card: CardId,
    pub generation: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Draft {
    target: Target,
    incarnation: OperationId,
}

impl Draft {
    fn new(target: Target) -> Self {
        Self {
            target,
            incarnation: OperationId::new(),
        }
    }
}

/// Current editor and input revision. The application can capture this for
/// its first-Send save.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Revision {
    draft: Draft,
    edits: u64,
}

/// Stable identity for the progress indicator or cancellation of one input.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct InputId {
    draft: Draft,
    sequence: u64,
}

impl InputId {
    pub fn target(self) -> Target {
        self.draft.target
    }
}

#[derive(Clone, Debug)]
pub struct Ticket<P> {
    id: InputId,
    phase: PhantomData<fn() -> P>,
}

impl<P> Ticket<P> {
    fn new(id: InputId) -> Self {
        Self {
            id,
            phase: PhantomData,
        }
    }

    pub fn id(&self) -> InputId {
        self.id
    }
}

#[derive(Clone, Debug)]
pub enum Chooser {}
#[derive(Clone, Debug)]
pub enum Clipboard {}
#[derive(Clone, Debug)]
pub enum Text {}
#[derive(Clone, Debug)]
pub enum Image {}
#[derive(Clone, Debug)]
pub enum Files {}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    Clipboard,
    Text,
    Image,
    Files,
}

struct Insertion<Lease> {
    caret: Cursor,
    // Dropping this revokes the application-owned worker lease.
    _lease: Option<Lease>,
}

struct Choosing<Lease> {
    id: InputId,
    /// Editing can revoke insertion without closing the native chooser. Its
    /// exact answer must still release the gate and allow peer adoption.
    insertion: Option<Insertion<Lease>>,
}

struct InFlight<Lease> {
    id: InputId,
    stage: Stage,
    insertion: Insertion<Lease>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RetryReason {
    DraftEdited,
    DraftReplaced,
    OpenedChooser,
    InsertionMoved,
    AttachmentRejected,
}

/// Cancelled progress rows and any Send that needs a new decision.
#[must_use]
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Cleanup {
    pub cancelled: Vec<InputId>,
    pub retry: Option<RetryReason>,
}

pub enum Mutation<'a> {
    Text(&'a TextChange),
    /// Text put in the draft from elsewhere, such as a message that waited.
    /// The rest of the draft stays around it. An input waiting at that place
    /// goes to the given side of it.
    Inserted(&'a TextChange, Side),
    Attachments,
    /// Replace the whole editor, including entering or leaving recall and
    /// adopting a peer draft. A still-open chooser in this pane stays open.
    Replace(Target),
}

/// One intent to resolve during this reducer update through current shell
/// admission checks.
#[must_use]
#[derive(Debug, PartialEq, Eq)]
pub struct Ready {
    dispatch: Dispatch,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Dispatch {
    id: OperationId,
    revision: Revision,
}

#[derive(Clone, Copy)]
struct Requested {
    mode: PromptMode,
    steer_turn: Option<u64>,
}

enum PendingSend {
    Waiting(Requested),
    Ready(Dispatch, Requested),
}

#[must_use]
pub struct Started<P> {
    pub ticket: Ticket<P>,
    pub retry: Option<RetryReason>,
}

#[must_use]
pub enum Choice {
    Stale,
    Revoked,
    Cancelled,
    Stage(Ticket<Files>),
}

pub enum ClipboardContent {
    ReadText,
    SaveImage,
}

#[must_use]
pub enum ClipboardReply {
    Stale,
    ReadText(Ticket<Text>),
    SaveImage(Ticket<Image>),
}

pub enum Receipt {
    Text(Ticket<Text>),
    Image(Ticket<Image>),
    Files(Ticket<Files>),
}

impl Receipt {
    pub fn id(&self) -> InputId {
        match self {
            Self::Text(ticket) => ticket.id,
            Self::Image(ticket) => ticket.id,
            Self::Files(ticket) => ticket.id,
        }
    }

    fn stage(&self) -> Stage {
        match self {
            Self::Text(_) => Stage::Text,
            Self::Image(_) => Stage::Image,
            Self::Files(_) => Stage::Files,
        }
    }
}

pub enum AppliedInput {
    Unchanged,
    AttachmentsOnly,
    Text(TextChange),
}

#[must_use]
#[derive(Debug, PartialEq, Eq)]
pub enum Settled {
    Stale,
    Rejected(Cleanup),
    Applied {
        cleanup: Cleanup,
        ready: Option<Ready>,
    },
}

/// The matched receipt's insertion slot during one editor update.
#[must_use]
pub struct Applying<Lease> {
    input: InFlight<Lease>,
    revision: Revision,
}

impl<Lease> Applying<Lease> {
    pub fn caret(&self) -> Cursor {
        self.input.insertion.caret
    }
}

pub struct Admission<Lease> {
    revision: Revision,
    next_input: u64,
    chooser: Option<Choosing<Lease>>,
    // Only live inserts are retained. An aborted task owes no reply here.
    staging: Vec<InFlight<Lease>>,
    send: Option<PendingSend>,
}

impl<Lease> Admission<Lease> {
    pub fn new(target: Target) -> Self {
        Self {
            revision: Revision {
                draft: Draft::new(target),
                edits: 0,
            },
            next_input: 0,
            chooser: None,
            staging: Vec::new(),
            send: None,
        }
    }

    pub fn chooser_open(&self) -> bool {
        self.chooser.is_some()
    }

    pub fn staging_count(&self) -> usize {
        self.staging.len()
    }

    pub fn chooser_accepts_insertion(&self) -> bool {
        self.chooser
            .as_ref()
            .is_some_and(|chooser| chooser.insertion.is_some())
    }

    pub fn image_saves(&self) -> usize {
        self.staging
            .iter()
            .filter(|input| input.stage == Stage::Image)
            .count()
    }

    pub fn has_pending_send(&self) -> bool {
        self.send.is_some()
    }

    pub fn cancel_send(&mut self) {
        self.send = None;
    }

    /// How the Send waiting for input was asked to go, if one is.
    pub fn pending_send_mode(&self) -> Option<PromptMode> {
        match self.send {
            Some(PendingSend::Waiting(request) | PendingSend::Ready(_, request)) => {
                Some(request.mode)
            }
            None => None,
        }
    }

    /// Every input still loading, oldest first.
    pub fn staging_ids(&self) -> Vec<InputId> {
        self.staging.iter().map(|input| input.id).collect()
    }

    /// An asynchronous progress update cannot bring back a cancelled input.
    pub fn staging_contains(&self, input: InputId) -> bool {
        self.staging.iter().any(|job| job.id == input)
    }

    /// Record the latest explicit Send while input is still loading.
    pub fn defer_send(&mut self, mode: PromptMode, turn: u64) -> bool {
        if self.chooser_open()
            || self.staging.is_empty()
            || matches!(self.send, Some(PendingSend::Ready(..)))
        {
            return false;
        }
        self.send = Some(PendingSend::Waiting(Requested {
            mode,
            steer_turn: (mode == PromptMode::Steer).then_some(turn),
        }));
        true
    }

    pub fn ready_mode(&self, ready: &Ready) -> Option<PromptMode> {
        self.ready_request(ready).map(|request| request.mode)
    }

    pub fn ready_steer_turn(&self, ready: &Ready) -> Option<u64> {
        self.ready_request(ready)
            .and_then(|request| request.steer_turn)
    }

    fn ready_request(&self, ready: &Ready) -> Option<Requested> {
        match self.send {
            Some(PendingSend::Ready(dispatch, request))
                if dispatch == ready.dispatch && dispatch.revision == self.revision =>
            {
                Some(request)
            }
            _ => None,
        }
    }

    /// Consume a deferred intent immediately before the shell's existing
    /// synchronous Send handler. That handler still owns command acceptance,
    /// retry, and the editor mutation that follows a successful Send.
    pub fn resume_deferred(&mut self, ready: Ready) -> Option<PromptMode> {
        let mode = self.ready_mode(&ready)?;
        self.send = None;
        Some(mode)
    }

    pub fn open_chooser(&mut self, caret: Cursor, lease: Lease) -> Option<Started<Chooser>> {
        if self.chooser_open() {
            return None;
        }
        let id = self.next_id();
        self.chooser = Some(Choosing {
            id,
            insertion: Some(Insertion {
                caret,
                _lease: Some(lease),
            }),
        });
        Some(Started {
            ticket: Ticket::new(id),
            retry: self.retry(RetryReason::OpenedChooser),
        })
    }

    /// Settle the matching portal gate even after that editor was replaced.
    /// The shell should then reconsider peer adoption. It supplies the
    /// provider it is about to adopt to the attachment staging task.
    pub fn chooser_answered(&mut self, ticket: Ticket<Chooser>, selected: bool) -> Choice {
        if self
            .chooser
            .as_ref()
            .is_none_or(|choosing| choosing.id != ticket.id)
        {
            return Choice::Stale;
        }
        let choosing = self.chooser.take().expect("matching chooser");
        let Some(insertion) = choosing.insertion else {
            return Choice::Revoked;
        };
        if !selected {
            return Choice::Cancelled;
        }
        self.staging.push(InFlight {
            id: ticket.id,
            stage: Stage::Files,
            insertion,
        });
        Choice::Stage(Ticket::new(ticket.id))
    }

    pub fn paste(&mut self, caret: Cursor, lease: Lease) -> Started<Clipboard> {
        self.start(caret, Some(lease), Stage::Clipboard)
    }

    /// Text can keep its insertion point even while all image workers are busy.
    pub fn paste_text(&mut self, caret: Cursor) -> Started<Text> {
        self.start(caret, None, Stage::Text)
    }

    pub fn drop_files(&mut self, caret: Cursor, lease: Lease) -> Started<Files> {
        self.start(caret, Some(lease), Stage::Files)
    }

    fn start<P>(&mut self, caret: Cursor, lease: Option<Lease>, stage: Stage) -> Started<P> {
        let id = self.next_id();
        self.staging.push(InFlight {
            id,
            stage,
            insertion: Insertion {
                caret,
                _lease: lease,
            },
        });
        Started {
            ticket: Ticket::new(id),
            retry: self.retry(RetryReason::DraftEdited),
        }
    }

    pub fn clipboard_answered(
        &mut self,
        ticket: Ticket<Clipboard>,
        content: ClipboardContent,
    ) -> ClipboardReply {
        let Some(index) = self.stage_index(ticket.id, Stage::Clipboard) else {
            return ClipboardReply::Stale;
        };
        match content {
            ClipboardContent::ReadText => {
                self.staging[index].stage = Stage::Text;
                ClipboardReply::ReadText(Ticket::new(ticket.id))
            }
            ClipboardContent::SaveImage => {
                self.staging[index].stage = Stage::Image;
                ClipboardReply::SaveImage(Ticket::new(ticket.id))
            }
        }
    }

    /// Apply an exact live receipt. The callback performs the synchronous
    /// text/attachment/history mutation and reports its measured edit, if
    /// any. A refusal may provide its detailed notice through the shell.
    #[cfg(test)]
    pub(crate) fn finish(
        &mut self,
        receipt: Receipt,
        apply: impl FnOnce(Cursor) -> Result<AppliedInput, ()>,
        remap: impl Fn(Cursor, &TextChange) -> Option<Cursor>,
    ) -> Settled {
        let Some(input) = self.begin_apply(receipt) else {
            return Settled::Stale;
        };
        let applied = apply(input.caret());
        self.complete_apply(input, applied, remap)
    }

    /// Remove the exact receipt before changing the editor, freeing its
    /// image quota before the editor reconciles the remaining references.
    pub fn begin_apply(&mut self, receipt: Receipt) -> Option<Applying<Lease>> {
        let index = self.stage_index(receipt.id(), receipt.stage())?;
        Some(Applying {
            input: self.staging.remove(index),
            revision: self.revision,
        })
    }

    /// Settle a matched receipt in the update that applied its editor change.
    pub fn complete_apply(
        &mut self,
        input: Applying<Lease>,
        applied: Result<AppliedInput, ()>,
        remap: impl Fn(Cursor, &TextChange) -> Option<Cursor>,
    ) -> Settled {
        let id = input.input.id;
        if input.revision != self.revision {
            return Settled::Stale;
        }
        let Ok(change) = applied else {
            return Settled::Rejected(Cleanup {
                cancelled: vec![id],
                retry: self.retry(RetryReason::AttachmentRejected),
            });
        };
        let cancelled = match change {
            AppliedInput::Unchanged => Vec::new(),
            AppliedInput::AttachmentsOnly => {
                self.advance_revision();
                Vec::new()
            }
            AppliedInput::Text(change) => {
                self.advance_revision();
                self.remap_inputs(&change, Some(id), remap)
            }
        };
        let retry = if cancelled.is_empty() {
            None
        } else {
            self.retry(RetryReason::InsertionMoved)
        };
        let ready = match self.send {
            Some(PendingSend::Waiting(request)) if self.staging.is_empty() => {
                Some(self.issue_ready(request))
            }
            _ => None,
        };
        Settled::Applied {
            cleanup: Cleanup { cancelled, retry },
            ready,
        }
    }

    /// Clear one active input from an explicit cancellation or an abandoned
    /// staging effect. A chooser still waits for its exact portal answer.
    pub fn cancel(&mut self, id: InputId) -> Cleanup {
        let cancelled = if let Some(index) = self.staging.iter().position(|input| input.id == id) {
            self.staging.remove(index);
            true
        } else if let Some(chooser) = &mut self.chooser
            && chooser.id == id
        {
            chooser.insertion.take().is_some()
        } else {
            false
        };
        if !cancelled {
            return Cleanup::default();
        }
        Cleanup {
            cancelled: vec![id],
            retry: self.retry(RetryReason::AttachmentRejected),
        }
    }

    /// User edits are distinct from completion of an input already in the
    /// waiting Send's draft. Any edit after Send requires another decision.
    pub fn mutate(
        &mut self,
        mutation: Mutation<'_>,
        remap: impl Fn(Cursor, &TextChange) -> Option<Cursor>,
    ) -> Cleanup {
        let target = self.revision.draft.target;
        let (cancelled, reason) = match mutation {
            Mutation::Text(change) | Mutation::Inserted(change, _) => {
                self.advance_revision();
                let cancelled = self.remap_inputs(change, None, remap);
                let reason = if cancelled.is_empty() {
                    RetryReason::DraftEdited
                } else {
                    RetryReason::InsertionMoved
                };
                (cancelled, reason)
            }
            Mutation::Attachments => {
                self.advance_revision();
                (Vec::new(), RetryReason::DraftEdited)
            }
            Mutation::Replace(replacement) => {
                let cancelled = self.revoke_inputs(replacement == target);
                self.revision = Revision {
                    draft: Draft::new(replacement),
                    edits: 0,
                };
                self.next_input = 0;
                (cancelled, RetryReason::DraftReplaced)
            }
        };
        let retry = self.retry(reason);
        Cleanup { cancelled, retry }
    }

    fn stage_index(&self, id: InputId, stage: Stage) -> Option<usize> {
        self.staging
            .iter()
            .position(|input| input.id == id && input.stage == stage)
    }

    fn next_id(&mut self) -> InputId {
        // A previously issued Send cannot survive a new chooser or paste
        // even when that input is cancelled without changing the text.
        self.advance_revision();
        self.next_input = self
            .next_input
            .checked_add(1)
            .expect("composer input sequence");
        InputId {
            draft: self.revision.draft,
            sequence: self.next_input,
        }
    }

    fn advance_revision(&mut self) {
        self.revision.edits = self
            .revision
            .edits
            .checked_add(1)
            .expect("composer revision");
    }

    fn issue_ready(&mut self, request: Requested) -> Ready {
        let dispatch = Dispatch {
            id: OperationId::new(),
            revision: self.revision,
        };
        self.send = Some(PendingSend::Ready(dispatch, request));
        Ready { dispatch }
    }

    fn retry(&mut self, reason: RetryReason) -> Option<RetryReason> {
        self.send.take().map(|_| reason)
    }

    fn revoke_inputs(&mut self, keep_chooser: bool) -> Vec<InputId> {
        let mut cancelled: Vec<_> = self.staging.drain(..).map(|input| input.id).collect();
        if let Some(chooser) = &mut self.chooser
            && chooser.insertion.take().is_some()
        {
            cancelled.push(chooser.id);
        }
        if !keep_chooser {
            self.chooser = None;
        }
        cancelled
    }

    fn remap_inputs(
        &mut self,
        change: &TextChange,
        inserted: Option<InputId>,
        remap: impl Fn(Cursor, &TextChange) -> Option<Cursor>,
    ) -> Vec<InputId> {
        let move_caret = |id: InputId, insertion: &mut Insertion<Lease>| {
            let old = insertion.caret;
            let Some(mut caret) = remap(old, change) else {
                return false;
            };
            // Equal collapsed anchors follow initiation order even when a
            // later worker answers before an earlier one.
            if inserted.is_some_and(|earlier| earlier.sequence < id.sequence)
                && old.selection.is_none()
                && old.position == change.start
            {
                caret.position = change.inserted_end();
            }
            insertion.caret = caret;
            true
        };
        let mut cancelled = Vec::new();
        self.staging.retain_mut(|input| {
            if move_caret(input.id, &mut input.insertion) {
                return true;
            }
            cancelled.push(input.id);
            false
        });
        if let Some(chooser) = &mut self.chooser
            && chooser
                .insertion
                .as_mut()
                .is_some_and(|insertion| !move_caret(chooser.id, insertion))
        {
            chooser.insertion = None;
            cancelled.push(chooser.id);
        }
        cancelled
    }
}

#[cfg(feature = "test-support")]
impl<Lease> Admission<Lease> {
    pub fn insertion_caret(&self, id: InputId) -> Option<Cursor> {
        if let Some(chooser) = &self.chooser
            && chooser.id == id
        {
            return chooser.insertion.as_ref().map(|insertion| insertion.caret);
        }
        self.staging
            .iter()
            .find(|input| input.id == id)
            .map(|input| input.insertion.caret)
    }

    pub fn pending_chooser(&self) -> Option<(Ticket<Chooser>, &Lease)> {
        let chooser = self.chooser.as_ref()?;
        Some((
            Ticket::new(chooser.id),
            chooser.insertion.as_ref()?._lease.as_ref()?,
        ))
    }

    pub fn pending_files(&self) -> Option<(Ticket<Files>, &Lease)> {
        self.pending_stage(Stage::Files)
    }

    pub fn pending_text(&self) -> Option<(Ticket<Text>, &Lease)> {
        self.pending_stage(Stage::Text)
    }

    pub fn pending_clipboard(&self) -> Option<(Ticket<Clipboard>, &Lease)> {
        self.pending_stage(Stage::Clipboard)
    }

    fn pending_stage<P>(&self, stage: Stage) -> Option<(Ticket<P>, &Lease)> {
        let input = self
            .staging
            .iter()
            .rev()
            .find(|input| input.stage == stage)?;
        Some((Ticket::new(input.id), input.insertion._lease.as_ref()?))
    }
}
