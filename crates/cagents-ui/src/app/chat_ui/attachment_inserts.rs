use std::collections::HashMap;

use cagents_ui_composer::admission::{self, Admission, Cleanup, InputId, Mutation};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};

use super::pasted_picture::Picture;
use super::*;
use std::borrow::Cow;

use crate::app::device_refusals::{computer_name, elsewhere_notice};
use crate::device::DeviceKey;

pub(super) const SEND_AGAIN: &str = "Your message is kept. Send it again when it is ready.";
const ATTACHMENT_WORKERS_BUSY: &str =
    "Two attachments are already loading. Wait for them before attaching more.";
const PASTED_WITHOUT_IMAGES: &str =
    "Two attachments are already loading. Pasted the text without its images.";
const PASTED_WITHOUT_IMAGES_SEND_AGAIN: &str =
    "Pasted text without its images. Send stopped. Send it again when ready.";
// Attempts that timed out may be what keeps these workers busy, long after
// the composer said so and stopped showing them as loading.
const CHOOSER_WORKERS_BUSY: &str =
    "Earlier file checks haven't finished and may be stuck. Try attaching again in a moment.";
const CLIPBOARD_WORKERS_BUSY: &str =
    "Earlier image pastes haven't finished and may be stuck. Try pasting again in a moment.";
const CLIPBOARD_IMAGE_SKIPPED: &str =
    "Pasted the text without its image. Try pasting the image again once earlier pastes finish.";
const CHOICE_TIMED_OUT: &str =
    "Timed out while loading the selected files. Try attaching them again.";
const DROP_WORKERS_BUSY: &str =
    "Earlier file checks haven't finished and may be stuck. Inserted the dropped paths as text.";
const DEVICE_DROP_WORKERS_BUSY: &str =
    "Earlier files are still being sent. Drop the files again when they finish.";

/// Why a device window's drop leaves files out of a conversation, whose
/// computer can't open them by their paths on this one.
mod unsent {
    pub(super) const NOT_FILES: &str = "folders, empty or unreadable files, and names with unreadable characters can't be sent to the chat's computer.";
    pub(super) const NO_ATTACHMENTS: &str = "this chat can't take attachments right now.";
    pub(super) const BUSY: &str =
        "two attachments are already loading. Drop the files again when they finish.";
    pub(super) const FAILED: &str = "nothing from this drop was sent.";
    /// The draft changed where what a device was being sent was to go.
    pub(super) const MOVED: &str = "You changed the text where this was going.";
    pub(super) const REOPENED: &str = "This chat reopened before it was sent.";
}

/// Why a clipboard image was not attached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageRefusal {
    /// The chat's current model takes no attachments.
    Model,
    /// Both clipboard workers are still saving earlier images.
    Busy,
    /// The conversation is on another computer, where an image staged on
    /// this one can't be read.
    Elsewhere(DeviceKey),
}

impl ImageRefusal {
    fn note(self) -> String {
        match self {
            Self::Model => "The current model cannot accept images.".into(),
            Self::Busy => CLIPBOARD_WORKERS_BUSY.into(),
            Self::Elsewhere(device) => elsewhere_notice(device),
        }
    }

    /// What the composer says when the clipboard's text is pasted in the
    /// image's place, or `None` when the text goes in silently, as it does
    /// when the clipboard offers text beside an image the chat never takes.
    fn with_text(self) -> Option<LeftOut> {
        match self {
            Self::Busy => Some(LeftOut::fixed(
                CLIPBOARD_IMAGE_SKIPPED,
                PASTED_WITHOUT_IMAGES_SEND_AGAIN,
            )),
            Self::Elsewhere(device) => Some(LeftOut::elsewhere("its image", device)),
            Self::Model => None,
        }
    }
}

/// What the composer says of images left out of a paste, and what it says
/// instead once leaving them out also stopped a Send waiting for the paste.
pub(super) struct LeftOut {
    pub(super) notice: Cow<'static, str>,
    send_again: Cow<'static, str>,
}

impl LeftOut {
    const fn fixed(notice: &'static str, send_again: &'static str) -> Self {
        Self {
            notice: Cow::Borrowed(notice),
            send_again: Cow::Borrowed(send_again),
        }
    }

    /// For `images`, left out of text pasted into a pane on `device`, other
    /// than the window's primary: an image is staged on the primary, where
    /// that conversation can't read it.
    pub(super) fn elsewhere(images: &str, device: DeviceKey) -> Self {
        let on = computer_name(device);
        let notice = format!(
            "Pasted the text without {images}: this window can't attach images to a chat on {on} yet."
        );
        Self {
            send_again: format!("{notice} Send stopped. Send it again when ready.").into(),
            notice: notice.into(),
        }
    }
}

enum SkippedImages<'a> {
    Offered(LeftOut),
    Carried(&'a [Attachment], LeftOut),
}

impl SkippedImages<'_> {
    /// What the composer says when the skipped images also stopped a Send
    /// that was waiting for the paste.
    fn send_again(&self) -> &str {
        match self {
            Self::Offered(left_out) | Self::Carried(_, left_out) => &left_out.send_again,
        }
    }

    fn notice(self, held: &[Attachment]) -> Option<Cow<'static, str>> {
        match self {
            Self::Offered(left_out) => Some(left_out.notice),
            Self::Carried(images, left_out) => images
                .iter()
                .any(|image| !held.iter().any(|held| held.reference == image.reference))
                .then_some(left_out.notice),
        }
    }
}

/// Copied images a paste brings from another draft, in paste order. They are
/// already in the image store, which bounds their size; a provider is sent
/// one larger than it takes inline by its path.
#[derive(Clone, Debug, Default)]
pub struct CarriedImages {
    images: Vec<Attachment>,
}

impl CarriedImages {
    pub(super) fn new(images: Vec<Attachment>) -> Self {
        Self { images }
    }

    pub(super) fn into_images(self) -> Vec<Attachment> {
        self.images
    }
}

impl From<Target> for admission::Target {
    fn from(target: Target) -> Self {
        Self {
            card: target.card,
            generation: target.generation,
        }
    }
}

impl From<admission::Target> for Target {
    fn from(target: admission::Target) -> Self {
        Self {
            card: target.card,
            generation: target.generation,
        }
    }
}

/// Cancellation and the exact composer phase a result may advance.
#[derive(Clone, Debug)]
pub struct Work<Phase> {
    pub(super) input: admission::Ticket<Phase>,
    pub(super) worker: attachment_draft::Ticket,
}

impl<Phase> Work<Phase> {
    pub(super) fn target(&self) -> Target {
        self.input.id().target().into()
    }

    pub(super) fn next<Next>(&self, input: admission::Ticket<Next>) -> Work<Next> {
        Work {
            input,
            worker: self.worker.clone(),
        }
    }

    fn admit_staging(
        &mut self,
        lane: StagingLane,
        busy: &str,
    ) -> Result<OwnedSemaphorePermit, clipboard_image::StagingError> {
        let permit = lane.try_acquire(busy)?;
        self.worker.release_admission();
        Ok(permit)
    }
}

pub(super) struct Pending {
    pub(super) admission: Admission<attachment_draft::Lease>,
    pub(super) transfers: AttachmentTransfers,
    /// What each attachment a device window is sending was made from, so
    /// one the device didn't receive can be sent again.
    sources: HashMap<InputId, Source>,
    /// Attachments the device didn't receive, kept until they are sent again
    /// or discarded.
    pub(super) unsent: Option<Unsent>,
    /// The files here that a device received, so that dropping them again
    /// sends only what it is missing.
    arrived: Vec<Arrived>,
}

/// A file on this computer as it was when a device was sent it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Sent {
    file: PathBuf,
    size: u64,
    modified: std::time::SystemTime,
}

impl Sent {
    /// `None` for a file that can't say whether it has changed since.
    fn read(file: &Path) -> Option<Self> {
        let metadata = std::fs::metadata(file).ok()?;
        Some(Self {
            file: file.to_owned(),
            size: metadata.len(),
            modified: metadata.modified().ok()?,
        })
    }
}

/// A file a device received, and the attachment it became there.
#[derive(Clone, Debug)]
struct Arrived {
    sent: Sent,
    attachment: PathBuf,
}

#[cfg(test)]
impl Cagents {
    /// Leaves `card`'s draft a file its device didn't receive, whether or not
    /// its chat has a runtime.
    pub(in crate::app) fn leave_attachment_unsent(&mut self, card: CardId) {
        let unsent = Unsent::one_file_for_test();
        match self.cards.get_mut(&card) {
            Some(CardRuntime::Chat(runtime)) => runtime.attachment_inserts.unsent = Some(unsent),
            _ => {
                self.chat_ui.unsent_attachments.insert(card, unsent);
            }
        }
    }

    /// Leaves `card`'s draft what its device didn't receive, or with
    /// `sending`, what its device is being sent.
    pub(in crate::app) fn owe_device_for_test(
        &mut self,
        card: CardId,
        sources: Vec<Source>,
        sending: bool,
    ) {
        let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) else {
            panic!("the card has no chat");
        };
        if sending {
            Arc::make_mut(&mut runtime.snapshot)
                .capabilities
                .attachments = true;
            for source in sources {
                let id = runtime.begin_attachment_insert().id();
                runtime.attachment_inserts.sources.insert(id, source);
            }
        } else {
            (runtime.attachment_inserts).keep_unsent(sources, "Stopped.".into(), None);
        }
    }

    /// Keeps that file for the closed `card`, as closing its chat does.
    pub(in crate::app) fn keep_undelivered_file(&mut self, card: CardId) {
        let drafts = &mut Arc::make_mut(&mut self.durable).kept_chat_drafts;
        let draft = drafts.entry(card).or_default();
        draft.unsent_attachments = true;
        draft.closed_at_unix_ms = unix_millis();
        self.chat_ui
            .kept_attachments
            .insert(card, Unsent::one_file_for_test());
    }
}

#[cfg(test)]
impl Unsent {
    fn one_file_for_test() -> Self {
        Self {
            sources: vec![Source::Files(vec![PathBuf::from("/fixture/first.txt")])],
            reason: "Stopped.".into(),
            send: None,
            arrived: Vec::new(),
        }
    }
}

/// What an attachment sent to a device was made from.
#[derive(Clone, Debug, PartialEq)]
pub(in crate::app) enum Source {
    Image(Picture),
    Files(Vec<PathBuf>),
}

impl Source {
    fn count(&self) -> usize {
        match self {
            Self::Image(_) => 1,
            Self::Files(paths) => paths.len(),
        }
    }

    fn images(&self) -> bool {
        match self {
            Self::Image(_) => true,
            Self::Files(paths) => paths.iter().all(|path| chat::is_image_path(path)),
        }
    }
}

/// Attachments a device window couldn't send, or stopped sending, and why.
#[derive(Clone, Debug)]
pub(in crate::app) struct Unsent {
    pub(super) sources: Vec<Source>,
    pub(super) reason: String,
    /// How the message waiting for them was to be sent, if one was. Sending
    /// them again sends it too.
    pub(super) send: Option<PromptMode>,
    /// What did arrive, for a pane this goes on in after its own is replaced.
    arrived: Vec<Arrived>,
}

/// What a device hasn't received of one draft, as the draft offers it again
/// once its chat or this window reopens.
pub(in crate::app) struct Owed<'a> {
    pub(in crate::app) sources: Vec<&'a Source>,
    pub(in crate::app) reason: &'a str,
    pub(in crate::app) send: Option<PromptMode>,
}

impl Unsent {
    /// What an earlier process of this window left of `sources`.
    pub(in crate::app) fn left_by_window(
        sources: Vec<Source>,
        reason: String,
        send: Option<PromptMode>,
    ) -> Self {
        Self {
            sources,
            reason: if reason.is_empty() {
                unsent::REOPENED.into()
            } else {
                reason
            },
            send,
            arrived: Vec::new(),
        }
    }

    pub(in crate::app) fn owed(&self) -> Owed<'_> {
        Owed {
            sources: self.sources.iter().collect(),
            reason: &self.reason,
            send: self.send,
        }
    }

    /// The room its images take. Files are only named.
    pub(super) fn byte_len(&self) -> usize {
        self.sources
            .iter()
            .map(|source| match source {
                Source::Image(image) => image.byte_len(),
                Source::Files(_) => 0,
            })
            .sum()
    }

    /// What they are called, as a message lists its attachments.
    pub(super) fn names(&self) -> Vec<String> {
        self.sources
            .iter()
            .flat_map(|source| match source {
                Source::Image(_) => vec!["Image".to_owned()],
                Source::Files(paths) => paths
                    .iter()
                    .map(|path| Attachment::file(path).label())
                    .collect(),
            })
            .collect()
    }

    /// Adds what a later draft of the same pane left. The two drafts are one
    /// now, which was never asked to be sent.
    pub(super) fn append(&mut self, mut later: Self) {
        self.sources.append(&mut later.sources);
        self.arrived.append(&mut later.arrived);
        self.reason = later.reason;
        self.send = None;
    }

    /// What the composer says of them: why, and what didn't happen.
    pub(super) fn caption(&self) -> String {
        let count: usize = self.sources.iter().map(Source::count).sum();
        let images = self.sources.iter().all(Source::images);
        let what = match (count, images) {
            (1, true) => "The image",
            (1, false) => "The file",
            (_, true) => "The images",
            (_, false) => "The attachments",
        };
        let verb = if count == 1 { "wasn't" } else { "weren't" };
        if self.send.is_some() {
            format!(
                "{} {what} {verb} sent, so neither was your message.",
                self.reason
            )
        } else {
            format!("{} {what} {verb} attached.", self.reason)
        }
    }
}

impl Pending {
    pub(super) fn new(target: Target) -> Self {
        Self {
            admission: Admission::new(target.into()),
            transfers: AttachmentTransfers::default(),
            sources: HashMap::new(),
            unsent: None,
            arrived: Vec::new(),
        }
    }

    /// Files a device didn't receive go with a drop that has them, not a
    /// second time. Answers whether a message was waiting for nothing else.
    fn take_over_unsent(&mut self, items: &[file_drop::Item]) -> bool {
        use file_drop::Item;

        let Some(unsent) = &mut self.unsent else {
            return false;
        };
        unsent.sources.retain_mut(|source| {
            let Source::Files(files) = source else {
                return true;
            };
            files.retain(|file| {
                !items
                    .iter()
                    .any(|item| matches!(item, Item::File(path) if path == file))
            });
            !files.is_empty()
        });
        if !unsent.sources.is_empty() {
            return false;
        }
        self.unsent
            .take()
            .is_some_and(|unsent| unsent.send.is_some())
    }

    /// The files a device received that are still among `attachments`.
    fn arrived(&mut self, attachments: &[Attachment]) -> Vec<Sent> {
        if let Some(unsent) = &mut self.unsent {
            self.arrived.append(&mut unsent.arrived);
        }
        self.arrived.retain(|arrived| {
            attachments
                .iter()
                .any(|attachment| attachment.path == arrived.attachment)
        });
        self.arrived
            .iter()
            .map(|arrived| arrived.sent.clone())
            .collect()
    }

    /// Keeps what a device transfer is made from while it runs. A local
    /// window keeps nothing: what it stages reaches no other computer.
    pub(super) fn keep_source(&mut self, id: InputId, source: Source) {
        if crate::device::is_remote() && self.admission.staging_contains(id) {
            self.sources.insert(id, source);
        }
    }

    /// Whether a device is being sent, or didn't receive, something that only
    /// this draft holds.
    pub(super) fn owes_device(&self) -> bool {
        !self.sources.is_empty() || self.unsent.is_some()
    }

    /// Keeps what a device was being sent for inputs `cancelled` by an edit
    /// at the place they were going. Answers whether that was all of them.
    pub(super) fn keep_moved(&mut self, cancelled: &[InputId]) -> bool {
        let sources: Vec<_> = cancelled
            .iter()
            .filter_map(|id| self.sources.remove(id))
            .collect();
        let all = sources.len() == cancelled.len();
        self.keep_unsent(sources, unsent::MOVED.into(), None);
        all
    }

    /// What a device is being sent, in the order it was put in.
    fn going(&self) -> impl Iterator<Item = &Source> {
        let ids = if self.sources.is_empty() {
            Vec::new()
        } else {
            self.admission.staging_ids()
        };
        ids.into_iter().filter_map(move |id| self.sources.get(&id))
    }

    /// What to call each attachment a device hasn't received.
    pub(super) fn left_unsent_labels(&self) -> Vec<String> {
        let sources = self.left_unsent().map(|unsent| unsent.sources);
        sources
            .into_iter()
            .flatten()
            .flat_map(|source| match source {
                Source::Image(_) => vec!["an image".to_owned()],
                Source::Files(paths) => paths
                    .iter()
                    .map(|path| Attachment::file(path).label())
                    .collect(),
            })
            .collect()
    }

    /// What a device hasn't received of a draft whose pane is being replaced,
    /// for the next one to offer. What is still on its way ends with the pane.
    pub(super) fn left_unsent(&self) -> Option<Unsent> {
        let mut unsent = self.unsent.clone();
        if !self.sources.is_empty() {
            let kept = unsent.get_or_insert_with(|| Unsent {
                sources: Vec::new(),
                reason: String::new(),
                send: None,
                arrived: Vec::new(),
            });
            kept.sources.extend(self.going().cloned());
            kept.reason = unsent::REOPENED.into();
        }
        if let Some(unsent) = &mut unsent {
            unsent.arrived.extend(self.arrived.iter().cloned());
        }
        unsent
    }

    /// What the composer says of the attachments that kept a message sent
    /// with them from going.
    pub(super) fn kept_send_caption(&self) -> Option<String> {
        self.unsent
            .as_ref()
            .filter(|unsent| unsent.send.is_some())
            .map(Unsent::caption)
    }

    /// Adds `sources` to what wasn't sent, for `reason`.
    fn keep_unsent(&mut self, sources: Vec<Source>, reason: String, send: Option<PromptMode>) {
        if sources.is_empty() {
            return;
        }
        let unsent = self.unsent.get_or_insert_with(|| Unsent {
            sources: Vec::new(),
            reason: String::new(),
            send: None,
            arrived: Vec::new(),
        });
        unsent.sources.extend(sources);
        unsent.reason = reason;
        unsent.send = unsent.send.or(send);
    }

    /// Leaves an image and a file a device didn't receive.
    #[cfg(test)]
    pub(super) fn leave_unsent_for_test(&mut self, image: clipboard_image::Image, file: PathBuf) {
        self.keep_unsent(
            vec![Source::Image(image.into()), Source::Files(vec![file])],
            "The device stopped responding.".into(),
            None,
        );
    }

    pub(super) fn count(&self) -> usize {
        self.admission.staging_count()
    }

    pub(super) fn has_jobs(&self) -> bool {
        self.admission.chooser_accepts_insertion() || self.count() != 0
    }

    pub(super) fn image_saves(&self) -> usize {
        self.admission.image_saves()
    }

    pub(super) fn forget(&mut self, cleanup: &Cleanup) {
        let pending = self.count();
        for id in &cleanup.cancelled {
            self.sources.remove(id);
            self.transfers.forget(*id, pending);
        }
    }

    pub(super) fn report(&mut self, id: InputId, received: u64, total: u64) {
        if self.admission.staging_contains(id) {
            self.transfers.report(id, received, total);
        }
    }
}

impl Runtime {
    /// What this chat's device hasn't received, what is on its way there
    /// included, and how the message that waits for it was to be sent.
    pub(in crate::app) fn owed_to_device(&self) -> Option<Owed<'_>> {
        let pending = &self.attachment_inserts;
        if !pending.owes_device() {
            return None;
        }
        let unsent = pending.unsent.as_ref();
        let mut owed = unsent.map_or(
            Owed {
                sources: Vec::new(),
                reason: "",
                send: None,
            },
            Unsent::owed,
        );
        if !pending.sources.is_empty() {
            owed.sources.extend(pending.going());
            owed.reason = unsent::REOPENED;
            owed.send = owed.send.or_else(|| self.attachment_send_mode());
        }
        Some(owed)
    }

    pub(super) fn choosing_attachments(&self) -> bool {
        self.attachment_inserts.admission.chooser_open()
    }

    pub(super) fn reconnect_attachment_refusal(&self) -> Option<&'static str> {
        if self.choosing_attachments() {
            Some("Finish or cancel the file chooser before reconnecting the chat.")
        } else if self.attachment_inserts.count() > 0 {
            Some("Wait for the attachments to finish loading before reconnecting the chat.")
        } else {
            None
        }
    }

    /// The person changed the draft, so a Send that waits, for an attachment
    /// or for the last dictated words, was not for what it holds now.
    pub(super) fn mutate_attachment_draft(&mut self, mutation: Mutation<'_>) {
        self.withdraw_dictated_send();
        self.follow_draft_change(mutation);
    }

    /// Moves what is still loading with a change of the draft: dictation's
    /// own, which its Send waits for, or [`Self::mutate_attachment_draft`]'s.
    pub(super) fn follow_draft_change(&mut self, mutation: Mutation<'_>) {
        let measured_edit = matches!(&mutation, Mutation::Text(_) | Mutation::Inserted(..));
        let replaced = matches!(&mutation, Mutation::Replace(_));
        let side = match &mutation {
            Mutation::Inserted(_, side) => Some(*side),
            _ => None,
        };
        let cleanup =
            self.attachment_inserts
                .admission
                .mutate(mutation, |caret, change| match side {
                    Some(side) => attachment_draft::mapped_beside(caret, change, side),
                    None => attachment_draft::mapped(caret, change),
                });
        let kept = !replaced && self.attachment_inserts.keep_moved(&cleanup.cancelled);
        if measured_edit && !kept && !cleanup.cancelled.is_empty() && cleanup.retry.is_none() {
            self.note_attempt(
                "The image insertion point changed while loading. Attach the image again at the new caret.",
            );
        }
        self.cleanup_attachment_input(cleanup);
    }

    pub(super) fn cleanup_attachment_input(&mut self, cleanup: Cleanup) {
        self.attachment_inserts.forget(&cleanup);
        if !cleanup.cancelled.is_empty() {
            // The message was to go with what no longer loads.
            self.withdraw_dictated_send();
        }
        if cleanup.retry.is_some() {
            self.renew_standing(composer_note::Standing::SendAgain, SEND_AGAIN);
        }
    }
}

/// How far a device window's loading attachments have reached the device,
/// shown as one share of their bytes.
#[derive(Default)]
pub(super) struct AttachmentTransfers {
    /// Bytes the device holds of each, of how many.
    sent: HashMap<InputId, (u64, u64)>,
    /// The share last shown. A transfer that starts while others still run
    /// adds bytes to send; the caption holds its share rather than fall
    /// back, until the bytes sent catch up. A cancelled one leaves it.
    shown: u64,
}

impl AttachmentTransfers {
    pub(super) fn report(&mut self, id: InputId, received: u64, total: u64) {
        // An image that starts after the others arrived begins a new share,
        // rather than add to one already shown whole.
        if !self.sent.contains_key(&id) && self.sent.values().all(|(r, t)| r >= t) {
            self.clear();
        }
        self.sent.insert(id, (received, total));
        self.show();
    }

    /// A sent image counts as whole until every image loading beside it
    /// settles.
    pub(super) fn settle(&mut self, id: InputId, pending: usize) {
        if let Some((received, total)) = self.sent.get_mut(&id) {
            *received = *total;
        }
        self.show();
        self.end_unless(pending);
    }

    /// A cancelled image no longer belongs to what is being sent.
    pub(super) fn forget(&mut self, id: InputId, pending: usize) {
        self.sent.remove(&id);
        self.shown = 0;
        self.show();
        self.end_unless(pending);
    }

    fn clear(&mut self) {
        *self = Self::default();
    }

    #[cfg(test)]
    pub(super) fn is_empty(&self) -> bool {
        self.sent.is_empty()
    }

    fn end_unless(&mut self, pending: usize) {
        if pending == 0 || self.sent.is_empty() {
            self.clear();
        }
    }

    fn show(&mut self) {
        let (received, total) =
            self.sent
                .values()
                .fold((0u64, 0u64), |(r, t), (received, total)| {
                    (
                        r.saturating_add(*received.min(total)),
                        t.saturating_add(*total),
                    )
                });
        let percent = (received.saturating_mul(100))
            .checked_div(total)
            .unwrap_or(0);
        self.shown = self.shown.max(percent);
    }

    pub(super) fn percent(&self) -> Option<u64> {
        (!self.sent.is_empty()).then_some(self.shown)
    }
}

#[cfg(test)]
impl<Phase> Work<Phase> {
    pub(super) fn from_pending(
        (input, lease): (admission::Ticket<Phase>, &attachment_draft::Lease),
    ) -> Self {
        Self {
            input,
            worker: lease.ticket(uuid::Uuid::new_v4()),
        }
    }

    pub(super) fn id(&self) -> InputId {
        self.input.id()
    }

    pub(super) fn active(&self) -> bool {
        self.worker.active()
    }
}

#[cfg(test)]
impl Runtime {
    pub(super) fn begin_attachment_insert(&mut self) -> Work<admission::Files> {
        let (worker, lease) = self
            .acquire_attachment_worker()
            .expect("test attachment worker");
        self.begin_dropped_attachments(worker, lease)
    }

    pub(super) fn begin_text_paste(&mut self) -> Work<admission::Text> {
        let job = self.begin_clipboard_input().expect("test clipboard worker");
        let admission = &mut self.attachment_inserts.admission;
        let admission::ClipboardReply::ReadText(input) =
            admission.clipboard_answered(job.input.clone(), admission::ClipboardContent::ReadText)
        else {
            panic!("test clipboard starts in format-probe stage");
        };
        job.next(input)
    }

    pub(super) fn begin_image_paste(&mut self) -> Work<admission::Image> {
        let job = self.begin_clipboard_input().expect("test clipboard worker");
        let admission = &mut self.attachment_inserts.admission;
        let admission::ClipboardReply::SaveImage(input) =
            admission.clipboard_answered(job.input.clone(), admission::ClipboardContent::SaveImage)
        else {
            panic!("test clipboard starts in format-probe stage");
        };
        job.next(input)
    }

    pub(super) fn finish_attachment_insert(
        &mut self,
        ticket: &Work<admission::Files>,
        text: &str,
        attachments: Vec<crate::chat::Attachment>,
    ) -> bool {
        let was_live = self
            .attachment_inserts
            .admission
            .staging_contains(ticket.id());
        assert!(
            self.settle_attachment_insert(
                admission::Receipt::Files(ticket.input.clone()),
                text,
                attachments,
                CarriedImages::default()
            )
            .is_none()
        );
        was_live
    }
}

/// What an attachment's staging worker reports: bytes the device holds of
/// what it is sent, of how many. Called from the worker's own thread.
type StagingProgress = Box<dyn Fn(u64, u64) + Send + Sync>;

/// Runs the staging `stage` builds around a progress report. Each report
/// reaches the composer as an [`Action::AttachmentProgress`], dropping any it
/// can't keep up with, and the staging's own message follows the last one.
fn staging_task<F>(
    id: draft_input::InputId,
    stage: impl FnOnce(StagingProgress) -> F + Send + 'static,
) -> Task<Message>
where
    F: std::future::Future<Output = Message> + Send + 'static,
{
    use cosmic::iced::futures::SinkExt;
    cosmic::task::stream(cosmic::iced::stream::channel(
        4,
        async move |mut output: cosmic::iced::futures::channel::mpsc::Sender<Message>| {
            let (sender, receiver) = async_channel::bounded(2);
            let work = async {
                let message = stage(Box::new(move |received, total| {
                    let _ = sender.try_send((received, total));
                }))
                .await;
                // A timed-out worker can still hold its sender. Drain the
                // buffered reports and deliver completion anyway.
                receiver.close();
                message
            };
            let mut reports = output.clone();
            let forward = async {
                while let Ok((received, total)) = receiver.recv().await {
                    let _ = reports
                        .send(Message::ChatUi(Action::AttachmentProgress(
                            id, received, total,
                        )))
                        .await;
                }
            };
            let (message, ()) = cosmic::iced::futures::future::join(work, forward).await;
            let _ = output.send(message).await;
        },
    ))
}

/// `result`, refused with the notice for `elsewhere` when that names the
/// device the pane has moved to since its files were read: whatever was
/// staged on this computer isn't attached there.
fn refuse_elsewhere<T>(
    result: Result<T, clipboard_image::StagingError>,
    elsewhere: Option<DeviceKey>,
) -> Result<T, clipboard_image::StagingError> {
    match elsewhere {
        Some(device) if result.is_ok() => Err(clipboard_image::StagingError::Refused(
            elsewhere_notice(device),
        )),
        _ => result,
    }
}

/// What a drop inserts into a draft: a file the drop doesn't attach goes in
/// as its path, unless the conversation runs on another computer, which
/// can't open it there: a device window leaves it out, by name, for the
/// reason `unsent` gives. A pane `elsewhere`, on another device than the
/// window's primary, named as the window calls it, attaches nothing, so its
/// files are left out, by name, and its text and links go in.
fn drop_insertion(
    dropped: &file_drop::Dropped,
    elsewhere: Option<&str>,
    unsent: &str,
) -> file_drop::Insertion {
    use file_drop::Spelling;
    if let Some(on) = elsewhere {
        dropped.insertion_elsewhere(
            Spelling::Plain,
            format!("this window can't attach files to a chat on {on} yet."),
        )
    } else if crate::device::is_remote() {
        dropped.insertion_elsewhere(Spelling::Plain, unsent)
    } else {
        dropped.insertion(Spelling::Plain)
    }
}

/// What a drop that stages files inserts once they are staged: `here`, for
/// a pane still on the window's primary, the entries it didn't attach; and,
/// for a pane that has left it meanwhile, what `dropped` inserts there: its
/// text and links alone, naming every file it left out, staged or not.
#[derive(Debug)]
pub struct DropText {
    here: file_drop::Insertion,
    dropped: file_drop::Dropped,
    /// What sending the files to a device stopped at, and which it left out.
    stopped: Option<Stopped>,
    /// The files a device received.
    arrived: Vec<Arrived>,
}

/// The files of a batch a device didn't receive, and what stopped them.
#[derive(Clone, Debug)]
struct Stopped {
    files: Vec<PathBuf>,
    error: clipboard_image::StagingError,
}

impl Stopped {
    /// What the composer says of files that sending again won't bring.
    fn left_out(&self) -> Option<String> {
        let files = self
            .files
            .iter()
            .cloned()
            .map(file_drop::Item::File)
            .collect();
        file_drop::Dropped::Items(files)
            .insertion_elsewhere(file_drop::Spelling::Plain, sentence(self.error.to_string()))
            .refusal()
    }
}

/// Whether what `error` stopped may arrive if it is sent again as it is.
fn resendable(error: &clipboard_image::StagingError) -> bool {
    use clipboard_image::StagingError::{Failed, Refused, TimedOut};
    match error {
        Failed(_) | TimedOut(_) => true,
        Refused(_) => false,
    }
}

/// Whether a dropped or chosen path can name a file. A trailing slash marks a
/// directory without probing the filesystem; a source may also give a
/// directory without one.
fn names_file(path: &Path) -> bool {
    path.to_str().is_some_and(|name| !name.ends_with('/'))
}

/// A drop that inserts `insertion` wherever its pane is.
#[cfg(test)]
impl From<file_drop::Insertion> for DropText {
    fn from(insertion: file_drop::Insertion) -> Self {
        Self {
            dropped: file_drop::Dropped::Text(insertion.text.clone()),
            here: insertion,
            stopped: None,
            arrived: Vec::new(),
        }
    }
}

/// Whether a device can be sent the file `path`, `size` bytes long, as far as
/// this computer can tell before connecting.
fn sendable(path: &Path, size: u64) -> bool {
    size > 0 && std::fs::File::open(path).is_ok()
}

/// What the composer says of a drop that left entries out or inserted
/// them as text.
fn drop_note(insertion: &file_drop::Insertion, more: Option<String>) -> Option<String> {
    let notes: Vec<String> = insertion.refusal().into_iter().chain(more).collect();
    (!notes.is_empty()).then(|| notes.join(" "))
}

/// `text` without the references to `images` in it, for a draft whose images
/// stand above its text. The space or line break that set each one apart goes
/// with it.
pub(super) fn without_references(text: &str, images: &[Attachment]) -> String {
    let mut text = text.to_owned();
    for token in images
        .iter()
        .filter_map(|image| image.reference.as_ref())
        .map(chat::ImageReference::token)
    {
        while let Some(at) = text.find(&token) {
            let mut named = at..at + token.len();
            if text[named.end..].starts_with([' ', '\n']) {
                named.end += 1;
            } else if text[..named.start].ends_with([' ', '\n']) {
                named.start -= 1;
            }
            text.replace_range(named, "");
        }
    }
    text
}

/// An error's words as a sentence, for another to follow.
fn sentence(mut error: String) -> String {
    if !error.ends_with(['.', '!', '?', '…']) {
        error.push('.');
    }
    error
}

/// Stages `files` into `attachments` in order, stopping at the first that
/// can't be; those before it stay there.
fn stage_files(
    files: Vec<(PathBuf, u64)>,
    provider: Provider,
    progress: StagingProgress,
    worker: &attachment_draft::Ticket,
    activity: &StagingActivity,
    attachments: &mut Vec<Attachment>,
) -> Result<(), clipboard_image::StagingError> {
    // Each file reports its own transfer; show the total over the whole batch.
    let chosen = files
        .iter()
        .map(|(_, size)| *size)
        .fold(0, u64::saturating_add);
    let mut done = 0u64;
    for (path, _) in files {
        activity.file(&path);
        let mut file_total = 0;
        attachments.push(clipboard_image::stage_file_active(
            path,
            provider,
            &mut |received, total| {
                if !crate::device::is_remote() {
                    activity.moved();
                    return;
                }
                activity.progress(received, total);
                file_total = total;
                progress(
                    done.saturating_add(received),
                    chosen.max(done.saturating_add(total)),
                );
            },
            worker,
        )?);
        done = done.saturating_add(file_total);
    }
    Ok(())
}

/// Stages a drop's files. A drop here that can't attach every file goes in as
/// paths instead. A device can't use those, so what reached it before an
/// error stays attached, with what stopped the rest.
fn stage_drop(
    files: Vec<(PathBuf, u64)>,
    remote: bool,
    provider: Provider,
    progress: StagingProgress,
    worker: &attachment_draft::Ticket,
    activity: &StagingActivity,
) -> Result<(Vec<Attachment>, Option<Stopped>), clipboard_image::StagingError> {
    let mut paths: Vec<PathBuf> = files.iter().map(|(path, _)| path.clone()).collect();
    let mut attachments = Vec::with_capacity(files.len());
    let Err(error) = stage_files(
        files,
        provider,
        progress,
        worker,
        activity,
        &mut attachments,
    ) else {
        return Ok((attachments, None));
    };
    worker
        .check()
        .map_err(clipboard_image::StagingError::Refused)?;
    if !remote || (attachments.is_empty() && !resendable(&error)) {
        return Err(error);
    }
    let files = paths.split_off(attachments.len());
    Ok((attachments, Some(Stopped { files, error })))
}

/// Which of the files `sent`, in the order they were, became `attachments`.
fn arrivals(sent: Vec<Option<Sent>>, attachments: &[Attachment]) -> Vec<Arrived> {
    sent.into_iter()
        .zip(attachments)
        .filter_map(|(sent, attachment)| {
            Some(Arrived {
                sent: sent?,
                attachment: attachment.path.clone(),
            })
        })
        .collect()
}

enum StagingLane {
    Paths,
    Clipboard,
}

impl StagingLane {
    /// Chooser/drop work, clipboard staging and previews each get two
    /// workers. Stalled source paths leave clipboard and previews available.
    fn workers(self) -> Arc<Semaphore> {
        match self {
            Self::Paths => application_capacity!(2),
            Self::Clipboard => application_capacity!(2),
        }
    }

    fn try_acquire(
        self,
        busy: &str,
    ) -> Result<OwnedSemaphorePermit, clipboard_image::StagingError> {
        self.workers()
            .try_acquire_owned()
            .map_err(|_| clipboard_image::StagingError::Refused(busy.into()))
    }
}

struct StagingActivity(watch::Sender<StagingStep>);

/// Where a staging worker is, for whoever waits on it.
#[derive(Default)]
struct StagingStep {
    file: Option<PathBuf>,
    /// How much longer than a stalled link the step it is on may take.
    extra: Duration,
}

impl StagingActivity {
    fn file(&self, path: &Path) {
        self.0.send_replace(StagingStep {
            file: Some(path.to_owned()),
            extra: Duration::ZERO,
        });
    }

    /// A file staged on this computer got further. Nothing is sent, so there
    /// is no share to show, and no step may take longer than a stalled one.
    fn moved(&self) {
        self.0.send_modify(|step| step.extra = Duration::ZERO);
    }

    /// The device holds `received` bytes of `total`.
    fn progress(&self, received: u64, total: u64) {
        self.0.send_modify(|step| {
            step.extra = crate::device_service::file_upload::last_part_extra(received, total);
        });
    }
}

pub(super) fn staging_idle_timeout() -> Duration {
    if crate::device::is_remote() {
        // A transfer reports progress before it connects, then after each
        // part the device takes. Connecting takes at most the remote
        // handshake and an I/O budget to authenticate; a part, at most the
        // transfer's stall budget, which `StagingStep::extra` lengthens for a
        // file's last one. The transfer says why it stopped by then, and this
        // is only the backstop for a worker that doesn't return.
        crate::control::REMOTE_HANDSHAKE_TIMEOUT
            + crate::control::io_timeout()
            + crate::device_service::image_upload::TRANSFER_STALL
            + Duration::from_secs(10)
    } else {
        Duration::from_secs(15)
    }
}

async fn run_staging<T: Send + 'static>(
    permit: OwnedSemaphorePermit,
    ticket: &attachment_draft::Ticket,
    idle: Duration,
    timeout_message: &str,
    load: impl FnOnce(
        &attachment_draft::Ticket,
        StagingActivity,
    ) -> Result<T, clipboard_image::StagingError>
    + Send
    + 'static,
) -> Result<T, clipboard_image::StagingError> {
    // Keep the sender alive here too so worker completion is only reported by
    // the reply, even if the worker drops its sender first.
    let (activity, mut updates) = watch::channel(StagingStep::default());
    let worker = ticket.clone();
    let report = StagingActivity(activity.clone());
    let mut task = images::start_file_worker("chat-attachment", permit, move || {
        worker
            .check()
            .map_err(clipboard_image::StagingError::Refused)?;
        load(&worker, report)
    })
    .map_err(|error| {
        clipboard_image::StagingError::Failed(format!(
            "Could not start loading the attachments: {error}"
        ))
    })?;
    loop {
        let idle = idle + updates.borrow().extra;
        tokio::select! {
            biased;
            result = &mut task => {
                return result.map_err(|error| clipboard_image::StagingError::Failed(
                    format!("Could not load the attachments: {error}")
                ))?;
            }
            update = tokio::time::timeout(idle, updates.changed()) => {
                if update.is_err() {
                    ticket.cancel();
                    let step = updates.borrow();
                    let message = step.file.as_ref().map_or_else(
                        || timeout_message.to_owned(),
                        |path| format!("Timed out while attaching {}. Check that the file is reachable and try again.", path.display()),
                    );
                    return Err(clipboard_image::StagingError::TimedOut(message));
                }
            }
        }
    }
}

/// Images someone attaches to something other than a chat's message.
#[derive(Debug)]
pub(in crate::app) enum Images {
    Copied(clipboard_image::Image),
    Files(Vec<PathBuf>),
}

/// Keeps `images` where a chat's are kept, as its composer does and with the
/// same workers. Answers those that were kept, and why the first of the others
/// wasn't.
pub(in crate::app) fn keep_images(
    images: Images,
    provider: Provider,
) -> Result<
    impl Future<Output = (Vec<chat::ImageReference>, Option<String>)> + Send + 'static,
    String,
> {
    let (worker, lease) = attachment_draft::admit().ok_or(ATTACHMENT_WORKERS_BUSY)?;
    let permit = match &images {
        Images::Copied(_) => StagingLane::Clipboard.try_acquire(CLIPBOARD_WORKERS_BUSY),
        Images::Files(_) => StagingLane::Paths.try_acquire(CHOOSER_WORKERS_BUSY),
    }
    .map_err(|busy| busy.to_string())?;
    Ok(async move {
        let _lease = lease;
        run_staging(
            permit,
            &worker,
            staging_idle_timeout(),
            "Timed out while attaching the images. Try again.",
            move |worker, activity| Ok(keep_each(images, provider, worker, &activity)),
        )
        .await
        .unwrap_or_else(|error| (Vec::new(), Some(error.to_string())))
    })
}

fn keep_each(
    images: Images,
    provider: Provider,
    worker: &attachment_draft::Ticket,
    activity: &StagingActivity,
) -> (Vec<chat::ImageReference>, Option<String>) {
    let mut moved = |received, total| {
        if crate::device::is_remote() {
            activity.progress(received, total);
        } else {
            activity.moved();
        }
    };
    let limit = chat::attachment_assets::MAX_IMAGE_BYTES;
    let unkept = |what: &str| {
        format!(
            "{what} wasn't attached. Instructions take PNG, JPEG, GIF and WebP images of up to {} MiB.",
            limit / 1024 / 1024
        )
    };
    let mut kept = Vec::new();
    let mut refused = None;
    let mut take =
        |what: &str, staged: Result<Option<Attachment>, clipboard_image::StagingError>| match staged
        {
            Ok(image) => match image.and_then(|image| image.reference) {
                Some(reference) => kept.push(reference),
                None => drop(refused.get_or_insert_with(|| unkept(what))),
            },
            Err(error) => drop(refused.get_or_insert_with(|| error.to_string())),
        };
    match images {
        Images::Copied(image) => {
            let staged = if image.bytes().len() as u64 > limit {
                Ok(None)
            } else {
                clipboard_image::save_active(image, provider, &mut moved, worker).map(Some)
            };
            take("The copied image", staged);
        }
        Images::Files(files) => {
            for path in files {
                activity.file(&path);
                let name = path.file_name().unwrap_or(path.as_os_str());
                let name = crate::hidden_text::shown_line(&name.to_string_lossy()).into_owned();
                take(
                    &name,
                    clipboard_image::stage_image_active(&path, provider, &mut moved, worker),
                );
            }
        }
    }
    (kept, refused)
}

impl Runtime {
    fn acquire_attachment_worker(
        &mut self,
    ) -> Option<(attachment_draft::Ticket, attachment_draft::Lease)> {
        let worker = attachment_draft::admit();
        if worker.is_none() {
            self.note_attempt(ATTACHMENT_WORKERS_BUSY);
        }
        worker
    }

    /// What starts loading after Send belongs to another decision, as an edit
    /// does.
    fn input_started(&mut self, retry: Option<draft_input::RetryReason>) {
        self.withdraw_dictated_send();
        self.cleanup_attachment_input(draft_input::Cleanup {
            cancelled: Vec::new(),
            retry,
        });
    }

    pub(super) fn begin_clipboard_input(&mut self) -> Option<Work<draft_input::Clipboard>> {
        let (worker, lease) = attachment_draft::admit()?;
        let started = self
            .attachment_inserts
            .admission
            .paste(self.composer.selection_span(), lease);
        self.input_started(started.retry);
        Some(Work {
            worker,
            input: started.ticket,
        })
    }

    fn begin_plain_paste(&mut self) -> draft_input::Ticket<draft_input::Text> {
        let started = self
            .attachment_inserts
            .admission
            .paste_text(self.composer.selection_span());
        self.input_started(started.retry);
        started.ticket
    }

    pub(super) fn begin_attachment_choice(&mut self) -> Option<Work<draft_input::Chooser>> {
        let (worker, lease) = self.acquire_attachment_worker()?;
        let started = self
            .attachment_inserts
            .admission
            .open_chooser(self.composer.selection_span(), lease)?;
        self.input_started(started.retry);
        Some(Work {
            worker,
            input: started.ticket,
        })
    }

    fn begin_dropped_attachments(
        &mut self,
        worker: attachment_draft::Ticket,
        lease: attachment_draft::Lease,
    ) -> Work<draft_input::Files> {
        let started = self
            .attachment_inserts
            .admission
            .drop_files(self.composer.selection_span(), lease);
        self.input_started(started.retry);
        Work {
            worker,
            input: started.ticket,
        }
    }

    /// Insert at the captured, measured caret. Keep a user who moved elsewhere
    /// at their own mapped caret; conflicting selection edits refuse insertion.
    fn settle_attachment_insert(
        &mut self,
        receipt: draft_input::Receipt,
        text: &str,
        attachments: Vec<Attachment>,
        carried: CarriedImages,
    ) -> Option<draft_input::Ready> {
        let id = receipt.id();
        let attaches = !attachments.is_empty() || !carried.images.is_empty();
        let applying = self.attachment_inserts.admission.begin_apply(receipt)?;
        // What the drop that started it left out is still true.
        let change = self.completing(id, |runtime| {
            runtime.apply_attachment_insert(applying.caret(), text, attachments, carried)
        });
        let settled = self.attachment_inserts.admission.complete_apply(
            applying,
            Ok(change),
            attachment_draft::mapped,
        );
        let pending = self.attachment_inserts.count();
        self.attachment_inserts.sources.remove(&id);
        self.attachment_inserts.transfers.settle(id, pending);
        match settled {
            draft_input::Settled::Applied { cleanup, ready } => {
                self.attachment_inserts.keep_moved(&cleanup.cancelled);
                self.cleanup_attachment_input(cleanup);
                if attaches {
                    self.end_unattached(id);
                }
                ready
            }
            _ => None,
        }
    }

    pub(super) fn apply_attachment_insert(
        &mut self,
        caret: text_editor::Cursor,
        text: &str,
        attachments: Vec<Attachment>,
        carried: CarriedImages,
    ) -> draft_input::AppliedInput {
        if text.is_empty() && attachments.is_empty() && carried.images.is_empty() {
            return draft_input::AppliedInput::Unchanged;
        }
        let attachment_count = self.attachments.len();
        let mut applied = None;
        let mut restored = false;
        let current = self.composer.selection_span();
        attachment_draft::move_to(&mut self.composer, caret);
        let named = !self.pictures_above;
        let mut insertion = if named {
            text.to_owned()
        } else {
            without_references(text, &carried.images)
        };
        if named
            && !attachments.is_empty()
            && self
                .composer
                .line(caret.position.line)
                .and_then(|line| line.text.get(..caret.position.column).map(str::to_owned))
                .is_some_and(|left| left.chars().next_back().is_some_and(|c| !c.is_whitespace()))
        {
            insertion.push(' ');
        }
        for attachment in attachments.iter().filter(|_| named) {
            if let Some(reference) = &attachment.reference {
                if !insertion.is_empty() && !insertion.ends_with(char::is_whitespace) {
                    insertion.push(' ');
                }
                insertion.push_str(&reference.token());
                insertion.push(' ');
            }
        }
        if !insertion.is_empty() {
            self.dismiss_suggestion();
            let inline = self.inline_references();
            let edited = attachment_draft::edit(
                &mut self.composer,
                text_editor::Edit::Paste(Arc::new(insertion)),
            );
            if let Some(change) = edited {
                self.dictation_joined(&change);
                if current != caret
                    && let Some(mapped) = attachment_draft::mapped(current, &change)
                {
                    attachment_draft::move_to(&mut self.composer, mapped);
                }
                // The insertion is one step: undoing it takes its text and
                // its images back out, and redo brings both.
                self.composer_undo.record(
                    change.clone(),
                    crate::editor_history::EditKind::Other,
                    current,
                    self.composer.cursor(),
                    std::time::Instant::now(),
                );
                applied = Some(change);
            }
            restored = self.reconcile_references(inline, TrayPlace::BesideReferences);
        } else if !named {
            // Nothing was written, so the caret stays where it is.
            attachment_draft::move_to(&mut self.composer, current);
        }
        let first_added = self.attachments.len();
        self.merge_attachments(attachments);
        if !carried.images.is_empty() {
            self.carry_images(carried);
        }
        // A paste that brought an image back placed it beside its reference;
        // the images it adds take their places among the references too,
        // rather than after the image it brought back.
        if restored {
            let added: Vec<_> = self.attachments[first_added..]
                .iter()
                .filter_map(|attachment| attachment.reference.as_ref().map(|r| r.id))
                .collect();
            draft_images::place_restored(
                &self.composer,
                &mut self.attachments,
                &added,
                TrayPlace::BesideReferences,
            );
        }
        self.follow_caret_reference();
        self.revision = self.revision.wrapping_add(1);
        self.completion.restart(true);
        self.adopt_recalled_prompt();
        match applied {
            Some(change) => draft_input::AppliedInput::Text(change),
            None if self.attachments.len() != attachment_count => {
                draft_input::AppliedInput::AttachmentsOnly
            }
            None => draft_input::AppliedInput::Unchanged,
        }
    }

    /// What the composer says while attachments load: in a device window,
    /// how much of the images being sent has reached the device.
    pub(super) fn attachment_loading_caption(&self) -> Option<String> {
        if self.attachment_inserts.count() == 0 {
            return None;
        }
        let sends_after = self.attachment_inserts.admission.has_pending_send();
        let Some(percent) = self.attachment_inserts.transfers.percent() else {
            return Some(if sends_after {
                "Pasting… Your message sends when it's done.".into()
            } else {
                "Pasting…".into()
            });
        };
        let device = crate::device::selected().map_or("the device", |device| device.name.as_str());
        Some(if sends_after {
            format!("Sending to {device}… {percent}%. Your message sends when it's done.")
        } else {
            format!("Sending to {device}… {percent}%")
        })
    }

    pub(super) fn cancel_attachment_insert(
        &mut self,
        id: draft_input::InputId,
        notice: Option<String>,
    ) {
        let cleanup = self.attachment_inserts.admission.cancel(id);
        let cancelled = !cleanup.cancelled.is_empty();
        self.cleanup_attachment_input(cleanup);
        if cancelled && let Some(notice) = notice {
            self.note_attempt(notice);
        }
    }

    fn report_attachment_error(&mut self, error: clipboard_image::StagingError) {
        match error {
            // A successful retry clears the timeout. A Send stopped by it
            // still needs a new, explicit Submit.
            clipboard_image::StagingError::TimedOut(notice)
                if self.update_standing_note(composer_note::Standing::SendAgain, SEND_AGAIN) =>
            {
                self.note_attempt(format!("{notice} Send it again when ready."));
            }
            // It is about the draft, so it is said there rather than as a
            // failure of the conversation, which goes on without it.
            error => {
                let failed = !matches!(error, clipboard_image::StagingError::Refused(_));
                let notice = sentence(error.to_string());
                // An empty draft has nothing to send again, which hides
                // what is said of sending it.
                if self.composer_has_draft()
                    && self.update_standing_note(
                        composer_note::Standing::SendAgain,
                        format!("{notice} Send it again when ready."),
                    )
                {
                    self.drop_attempt_note();
                } else if failed {
                    // Who writes on may not have seen that it is missing.
                    self.drop_attempt_note();
                    let loading = self.attachment_inserts.admission.staging_ids();
                    self.renew_standing(composer_note::Standing::Unattached(loading), notice);
                } else {
                    self.note_attempt(notice);
                }
            }
        }
    }

    fn fail_attachment_insert(
        &mut self,
        receipt: draft_input::Receipt,
        error: clipboard_image::StagingError,
    ) {
        let id = receipt.id();
        let source = self.attachment_inserts.sources.remove(&id);
        let send = self.attachment_send_mode();
        let Some(applying) = self.attachment_inserts.admission.begin_apply(receipt) else {
            return;
        };
        if let draft_input::Settled::Rejected(mut cleanup) = self
            .attachment_inserts
            .admission
            .complete_apply(applying, Err(()), attachment_draft::mapped)
        {
            // A device that couldn't be reached, or stopped taking the
            // transfer, may take it again: keep what it was made from, and
            // say so where the transfer was shown, with a way to retry.
            if let Some(source) = source.filter(|_| resendable(&error)) {
                self.cancel_deferred_dictation_send();
                cleanup.retry = None;
                self.cleanup_attachment_input(cleanup);
                self.drop_attempt_note();
                self.attachment_inserts.keep_unsent(
                    vec![source],
                    sentence(error.to_string()),
                    send,
                );
                let _ = self.present();
                return;
            }
            self.cleanup_attachment_input(cleanup);
            self.report_attachment_error(error);
        }
    }

    /// Says what a drop did, `insert` being the attachments it goes on
    /// loading. A Send waiting for attachments was to carry any files the
    /// drop `left_out`, so it doesn't go without them. The note then lasts as
    /// long as the draft does, unless that has nothing in it, the drop `adds`
    /// nothing and no other attachment is on its way into it.
    fn note_drop(
        &mut self,
        note: String,
        left_out: bool,
        adds: bool,
        insert: Option<draft_input::InputId>,
    ) {
        let kept = format!("{note} {SEND_AGAIN}");
        if left_out && self.keep_draft_after_attachment_failure(kept.clone()) {
            if adds || self.composer_has_draft() {
                self.drop_attempt_note();
                return;
            }
            if self.attachment_inserts.count() > usize::from(insert.is_some()) {
                // Said of the empty draft now, and of what the others put
                // in it once they land.
                self.note_attempt(kept);
                return;
            }
            self.end_standing(&composer_note::Standing::SendAgain);
        }
        match insert {
            Some(insert) => self.note_inserting_attempt(note, insert),
            None => self.note_attempt(note),
        }
    }

    /// How the Send that takes what is loading was asked to go, if one waits:
    /// for the attachments, or for the last dictated words before them.
    fn attachment_send_mode(&self) -> Option<PromptMode> {
        self.attachment_inserts
            .admission
            .pending_send_mode()
            .or_else(|| self.dictated_send_mode())
    }

    /// Keeps everything a device is still being sent for a draft that stays
    /// while the chat it is addressed to reopens, which ends the transfers.
    /// A message waiting for them waits to be sent with them again.
    pub(super) fn keep_reopened_attachments(&mut self) {
        if self.attachment_inserts.sources.is_empty() {
            return;
        }
        let send = self.attachment_send_mode();
        self.cancel_deferred_send();
        let sources = self.attachment_inserts.sources.drain();
        let sources = sources.map(|(_, source)| source).collect();
        self.attachment_inserts
            .keep_unsent(sources, unsent::REOPENED.into(), send);
    }

    /// Stops every attachment still loading, and the Send waiting for them.
    /// The draft stays as it is, and what a device transfer was made from
    /// stays to be sent again.
    pub(super) fn cancel_attachment_transfers(&mut self) {
        let send = self.attachment_send_mode();
        self.cancel_deferred_send();
        let mut sources = Vec::new();
        for id in self.attachment_inserts.admission.staging_ids() {
            let cleanup = self.attachment_inserts.admission.cancel(id);
            if let Some(source) = self.attachment_inserts.sources.remove(&id) {
                sources.push(source);
            }
            self.cleanup_attachment_input(cleanup);
        }
        if sources.is_empty() && send.is_some() {
            // Nothing is left to send again but the message itself.
            self.renew_standing(composer_note::Standing::SendAgain, SEND_AGAIN);
        } else {
            self.end_standing(&composer_note::Standing::SendAgain);
        }
        let device = crate::device::selected().map_or("the device", |device| device.name.as_str());
        self.attachment_inserts
            .keep_unsent(sources, format!("Stopped sending to {device}."), send);
    }

    fn keep_draft_after_attachment_failure(&mut self, note: impl Into<String>) -> bool {
        if !self.attachment_inserts.admission.has_pending_send()
            && !self.has_deferred_dictation_send()
        {
            return false;
        }
        self.cancel_deferred_send();
        let _ = self.present();
        self.renew_standing(composer_note::Standing::SendAgain, note);
        true
    }
}

impl Cagents {
    /// Whether a chat, shown, parked, being replaced or closed, holds
    /// something of this computer that its device hasn't received. A closed
    /// chat offers it again when it reopens.
    pub(in crate::app) fn chats_owe_device(&self) -> bool {
        let shown = self.cards.values().filter_map(|card| match card {
            CardRuntime::Chat(runtime) => Some(runtime),
            _ => None,
        });
        !self.chat_ui.unsent_attachments.is_empty()
            || !self.chat_ui.kept_attachments.is_empty()
            || self.quick_chat.has_unsent_attachments()
            || shown
                .chain(self.chat_ui.parked.values())
                .any(|runtime| runtime.attachment_inserts.owes_device())
    }

    /// What each chat's device hasn't received: of those shown, parked, being
    /// replaced and closed, in this order where a pane has more than one. A
    /// chat that is a terminal now is parked and closed, and says it once. Not
    /// that of the quick chat, which [`Self::quick_chat_owed_to_device`]
    /// reports under its own window facet.
    pub(in crate::app) fn owed_to_devices(&self) -> impl Iterator<Item = (CardId, Owed<'_>)> {
        let shown = self
            .cards
            .iter()
            .filter_map(|(card, runtime)| match runtime {
                CardRuntime::Chat(runtime) => Some((*card, runtime.owed_to_device()?)),
                _ => None,
            });
        let chats = &self.chat_ui;
        let parked = (chats.parked.iter())
            .filter(|(card, _)| !self.kept_attachments_for_terminal(**card))
            .filter_map(|(card, runtime)| Some((*card, runtime.owed_to_device()?)));
        let without_runtime = (chats.unsent_attachments.iter())
            .filter(|(card, _)| !self.kept_attachments_for_terminal(**card))
            .chain(&chats.kept_attachments)
            .map(|(card, unsent)| (*card, unsent.owed()));
        (shown.chain(parked).chain(without_runtime))
            .filter(|(card, _)| self.quick_chat.card(*card).is_none())
    }

    /// What the quick chat's device hasn't received, whether the box has
    /// opened a card for it yet or not.
    pub(in crate::app) fn quick_chat_owed_to_device(&self) -> Option<Owed<'_>> {
        if let Some(target) = self.quick_chat_target() {
            return self.chat_runtime(target)?.owed_to_device();
        }
        self.quick_chat.unsent_attachments_owed()
    }

    /// Whether `card` is a terminal and what its chat's device hasn't received
    /// is kept with the closed chat made for that.
    pub(super) fn kept_attachments_for_terminal(&self, card: CardId) -> bool {
        let Some(CardKind::Terminal(terminal)) = self.card_state(card).map(|state| &state.kind)
        else {
            return false;
        };
        (self.durable.kept_chat_drafts.values())
            .any(|draft| draft.unsent_attachments && draft.returned_terminal == Some(terminal.id))
    }

    /// Why an update must wait for the pane `runtime`. The window it opens
    /// again has what this one carries, while one that a person closes may
    /// never be opened again.
    pub(in crate::app) fn pane_update_blocker(
        &self,
        runtime: &CardRuntime,
    ) -> Option<&'static str> {
        match runtime {
            CardRuntime::Chat(chat) => chat.update_blocker(|owed| self.carried.keeps(owed)),
            other => other.restart_blocker(),
        }
    }

    /// Puts back what an earlier process of this window left of what chats'
    /// devices hadn't received, before any chat opens to take it.
    pub(in crate::app) fn restore_owed_to_devices(&mut self) {
        let found = self.carried.found_attachments();
        self.chat_ui.unsent_attachments.extend(found.open);
        self.chat_ui.kept_attachments.extend(found.closed);
        if let Some(unsent) = found.quick_chat {
            self.restore_quick_chat_owed(unsent);
        }
    }

    fn handle_attachment_drop(
        &mut self,
        target: Target,
        payload: file_drop::Payload,
        attachable: impl FnMut(&Path) -> Option<u64> + Send + 'static,
    ) -> Task<Message> {
        use file_drop::{Dropped, Item};

        // A pane on another device stages nothing here; see `drop_insertion`.
        let on = self.card_elsewhere_device(target.card).map(computer_name);
        let elsewhere = on.is_some();
        let Some(runtime) = self.chat_runtime_mut(target) else {
            // The chat dropped on gave way to another as the drop landed, or
            // its pane is gone.
            self.say_in_chat(
                target.card,
                "That chat closed before the drop landed, so nothing was attached.",
            );
            return Task::none();
        };
        let focus = cosmic::task::message(Message::FocusCard(target.card));
        let mut dropped = payload.decode();
        let mut busy = None;
        let mut reason = unsent::NO_ATTACHMENTS;
        if let Dropped::Items(items) = &mut dropped
            && !elsewhere
            && runtime.accepts_draft_attachments()
        {
            reason = unsent::NOT_FILES;
            let provider = runtime.session.launch.provider;
            // A device window's attachments are paths on the device, where the
            // same path is another file.
            let remote = crate::device::is_remote();
            items.retain(|item| {
                let Item::File(path) = item else { return true };
                remote
                    || !names_file(path)
                    || !runtime
                        .attachments
                        .iter()
                        .any(|attachment| attachment.path == *path)
            });
            if items
                .iter()
                .any(|item| matches!(item, Item::File(path) if names_file(path)))
            {
                if let Some((worker, lease)) = attachment_draft::admit_drop() {
                    let job = runtime.begin_dropped_attachments(worker, lease);
                    let permit = StagingLane::Paths.try_acquire(if remote {
                        DEVICE_DROP_WORKERS_BUSY
                    } else {
                        DROP_WORKERS_BUSY
                    });
                    let staged = self.stage_dropped_files(
                        job,
                        dropped,
                        provider,
                        permit,
                        "Timed out while checking the dropped files. Try attaching them again.",
                        attachable,
                    );
                    return Task::batch([staged, focus]);
                }
                if remote {
                    reason = unsent::BUSY;
                } else {
                    busy = Some(
                        "Two attachments are already loading. This drop was inserted as text.",
                    );
                }
            }
        }

        let insertion = drop_insertion(&dropped, on.as_deref(), reason);
        let note = drop_note(&insertion, busy.map(str::to_owned));
        let left_out = !insertion.kept.is_empty();
        let edited = if insertion.text.is_empty() {
            Task::none()
        } else {
            self.handle_chat_ui(Action::Composer(
                target,
                text_editor::Action::Edit(text_editor::Edit::Paste(Arc::new(insertion.text))),
            ))
        };
        if let Some(note) = note
            && let Some(runtime) = self.chat_runtime_mut(target)
        {
            runtime.note_drop(note, left_out, false, None);
        }
        Task::batch([edited, focus])
    }

    /// Stages the files of `dropped`, and answers what else it inserts. Every
    /// file going to a device goes this way, dropped, chosen or sent again:
    /// one that arrived stays attached whatever becomes of the others.
    fn stage_dropped_files(
        &mut self,
        job: Work<draft_input::Files>,
        dropped: file_drop::Dropped,
        provider: Provider,
        permit: Result<OwnedSemaphorePermit, clipboard_image::StagingError>,
        timed_out: &'static str,
        mut attachable: impl FnMut(&Path) -> Option<u64> + Send + 'static,
    ) -> Task<Message> {
        use file_drop::{Dropped, Item};

        let remote = crate::device::is_remote();
        let id = job.input.id();
        let mut arrived = Vec::new();
        if remote
            && permit.is_ok()
            && let Dropped::Items(items) = &dropped
            && let Some(runtime) = self.chat_runtime_mut(job.target())
        {
            arrived = runtime.attachment_inserts.arrived(&runtime.attachments);
            if runtime.attachment_inserts.take_over_unsent(items) {
                // Its row said that the message waited; it no longer does.
                runtime.renew_standing(composer_note::Standing::SendAgain, SEND_AGAIN);
            }
        }
        let fallback = drop_insertion(&dropped, None, unsent::FAILED);
        // Should the pane leave the primary before the files are staged,
        // none of this computer's paths go in.
        let away = dropped.clone();
        let Dropped::Items(items) = dropped else {
            unreachable!("only URI lists stage dropped files");
        };
        if let Some(runtime) = self.chat_runtime_mut(job.target()) {
            let mut files: Vec<PathBuf> = Vec::new();
            for item in &items {
                if let Item::File(path) = item
                    && !files.contains(path)
                {
                    files.push(path.clone());
                }
            }
            runtime
                .attachment_inserts
                .keep_source(id, Source::Files(files));
        }
        staging_task(id, move |progress| async move {
            let prepared = match permit {
                Ok(permit) => {
                    run_staging(
                        permit,
                        &job.worker,
                        staging_idle_timeout(),
                        timed_out,
                        move |worker, activity| {
                            let mut files = Vec::new();
                            let mut rest = Vec::new();
                            for item in items {
                                worker
                                    .check()
                                    .map_err(clipboard_image::StagingError::Refused)?;
                                if let Item::File(path) = &item
                                    && names_file(path)
                                {
                                    if files.iter().any(|(file, _)| file == path) {
                                        continue;
                                    }
                                    activity.file(path);
                                    if !arrived.is_empty()
                                        && Sent::read(path)
                                            .is_some_and(|file| arrived.contains(&file))
                                    {
                                        continue;
                                    }
                                    if let Some(size) = attachable(path)
                                        && (!remote || sendable(path, size))
                                    {
                                        files.push((path.clone(), size));
                                        continue;
                                    }
                                }
                                rest.push(item);
                            }
                            let insertion =
                                drop_insertion(&Dropped::Items(rest), None, unsent::NOT_FILES);
                            // As they are before they are read: one that
                            // changes meanwhile is sent again.
                            let sent: Vec<_> = files
                                .iter()
                                .map(|(path, _)| remote.then(|| Sent::read(path)).flatten())
                                .collect();
                            let (attachments, stopped) =
                                stage_drop(files, remote, provider, progress, worker, &activity)?;
                            let arrived = arrivals(sent, &attachments);
                            Ok((insertion, stopped, arrived, attachments))
                        },
                    )
                    .await
                }
                Err(error) => Err(error),
            };
            let (here, stopped, arrived, result) = match prepared {
                Ok((insertion, stopped, arrived, attachments)) => {
                    (insertion, stopped, arrived, Ok(attachments))
                }
                Err(error) => (fallback, None, Vec::new(), Err(error)),
            };
            Message::ChatUi(Action::DropPrepared(
                job,
                provider,
                Arc::new(DropText {
                    here,
                    dropped: away,
                    stopped,
                    arrived,
                }),
                result,
            ))
        })
    }

    fn finish_attachment_drop(
        &mut self,
        job: Work<draft_input::Files>,
        provider: Provider,
        text: &DropText,
        result: Result<Vec<Attachment>, clipboard_image::StagingError>,
    ) -> Task<Message> {
        let target = job.target();
        let id = job.input.id();
        let away = self.card_elsewhere_device(target.card).map(|device| {
            drop_insertion(&text.dropped, Some(&computer_name(device)), unsent::FAILED)
        });
        let elsewhere = away.is_some();
        let mut insertion = away.unwrap_or_else(|| text.here.clone());
        if !self
            .chat_runtime_mut(target)
            .is_some_and(|runtime| runtime.attachment_inserts.admission.staging_contains(id))
        {
            return Task::none();
        }
        if !insertion.text.is_empty()
            && let Some(dictation) = self.dictation_listening(target)
        {
            self.dictation_stop(dictation, None);
        }
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        if !runtime.attachment_inserts.admission.staging_contains(id) {
            return Task::none();
        }
        let receipt = draft_input::Receipt::Files(job.input);
        // Staged while the pane was the primary's; it has moved since. As
        // for a drop onto it there, its files are left out by name, so
        // whatever staging made of them is moot.
        let result = if elsewhere { Ok(Vec::new()) } else { result };
        let source = runtime.attachment_inserts.sources.remove(&id);
        let (result, stopped) = match (result, source) {
            // Nothing is known to have arrived, so all of it goes again.
            (Err(error), Some(Source::Files(files))) if resendable(&error) => {
                insertion.kept.clear();
                (Ok(Vec::new()), Some(Stopped { files, error }))
            }
            (result, _) => (result, text.stopped.clone().filter(|_| !elsewhere)),
        };
        let result = result.and_then(|attachments| {
            if attachments.is_empty()
                || (runtime.session.launch.provider == provider
                    && runtime.accepts_draft_attachments())
            {
                Ok(attachments)
            } else {
                Err(clipboard_image::StagingError::Refused(
                    "The model changed while files loaded. Attach them again.".into(),
                ))
            }
        });
        // The error names at most one of the files that went with it.
        let result = result.map_err(|error| {
            use clipboard_image::StagingError::{Failed, Refused, TimedOut};
            if insertion.kept.len() < 2 {
                return error;
            }
            let whole = |message| {
                let message = sentence(message);
                format!("{message} Nothing from this drop was attached.")
            };
            match error {
                Refused(message) => Refused(whole(message)),
                TimedOut(message) => TimedOut(whole(message)),
                Failed(message) => Failed(whole(message)),
            }
        });
        let (attachments, error) = match result {
            Ok(attachments) => (attachments, None),
            Err(error) if insertion.text.is_empty() => {
                runtime.fail_attachment_insert(receipt, error);
                return Task::none();
            }
            Err(error) => {
                // Keep the drop's prose, but do not send a partial message.
                runtime.keep_draft_after_attachment_failure(SEND_AGAIN);
                (Vec::new(), Some(error))
            }
        };
        if !attachments.is_empty() {
            runtime
                .attachment_inserts
                .arrived
                .extend(text.arrived.iter().cloned());
        }
        let (again, refused): (Option<Stopped>, Option<Stopped>) = stopped
            .filter(|_| error.is_none())
            .map_or((None, None), |stopped| {
                if resendable(&stopped.error) {
                    (Some(stopped), None)
                } else {
                    (None, Some(stopped))
                }
            });
        let left_out = elsewhere || !insertion.kept.is_empty() || refused.is_some();
        let refused = refused.as_ref().and_then(Stopped::left_out);
        if let Some(note) = drop_note(&insertion, refused) {
            let adds = !insertion.text.is_empty() || !attachments.is_empty();
            runtime.note_drop(note, left_out, adds, Some(id));
        }
        if let Some(Stopped { files, error }) = again {
            // A Send still waiting goes with these files, once they are sent
            // again. One stopped by what was left out above does not.
            let send = runtime.attachment_send_mode();
            runtime.cancel_deferred_send();
            runtime.attachment_inserts.keep_unsent(
                vec![Source::Files(files)],
                sentence(error.to_string()),
                send,
            );
            let _ = runtime.present();
        }
        let ready = runtime.settle_attachment_insert(
            receipt,
            &insertion.text,
            attachments,
            CarriedImages::default(),
        );
        if let Some(error) = error {
            runtime.report_attachment_error(error);
        }
        Task::batch([
            self.refresh_file_suggestions(target, None),
            self.resume_attachment_send(target, ready),
        ])
    }

    pub(super) fn paste_editor_images(
        &mut self,
        target: Target,
        text: Arc<String>,
        carried: Vec<Attachment>,
    ) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        let Some(job) = runtime.begin_clipboard_input() else {
            let input = runtime.begin_plain_paste();
            return self.finish_plain_paste(input, Some(&text));
        };
        let draft_input::ClipboardReply::ReadText(input) = runtime
            .attachment_inserts
            .admission
            .clipboard_answered(job.input.clone(), draft_input::ClipboardContent::ReadText)
        else {
            unreachable!("a new editor paste is awaiting clipboard text");
        };
        self.finish_text_paste(
            job.next(input).input,
            &text,
            CarriedImages::new(carried),
            None,
        )
    }

    fn finish_text_paste(
        &mut self,
        input: draft_input::Ticket<draft_input::Text>,
        text: &str,
        carried: CarriedImages,
        skipped: Option<SkippedImages<'_>>,
    ) -> Task<Message> {
        let target = input.id().target().into();
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        if !runtime
            .attachment_inserts
            .admission
            .staging_contains(input.id())
        {
            return Task::none();
        }
        let ready = runtime.settle_attachment_insert(
            draft_input::Receipt::Text(input),
            text,
            Vec::new(),
            carried,
        );
        let send_again = skipped
            .as_ref()
            .map_or(PASTED_WITHOUT_IMAGES_SEND_AGAIN, SkippedImages::send_again)
            .to_owned();
        if let Some(notice) = skipped.and_then(|skipped| skipped.notice(&runtime.attachments)) {
            if runtime.keep_draft_after_attachment_failure(send_again.as_str())
                || runtime.update_standing_note(composer_note::Standing::SendAgain, &send_again)
            {
                runtime.drop_attempt_note();
            } else {
                runtime.note_attempt(notice);
            }
        }
        let files = if text.is_empty() {
            Task::none()
        } else {
            self.refresh_file_suggestions(target, None)
        };
        Task::batch([files, self.resume_attachment_send(target, ready)])
    }

    fn finish_plain_paste(
        &mut self,
        input: draft_input::Ticket<draft_input::Text>,
        text: Option<&str>,
    ) -> Task<Message> {
        let Some(text) = text else {
            if let Some(runtime) = self.chat_runtime_mut(input.id().target().into()) {
                runtime.fail_attachment_insert(
                    draft_input::Receipt::Text(input),
                    clipboard_image::StagingError::Refused(ATTACHMENT_WORKERS_BUSY.into()),
                );
            }
            return Task::none();
        };
        let skipped = self
            .chat_ui
            .copied_images
            .as_ref()
            .map_or_else(Vec::new, |copied| copied.carried(text).to_vec());
        let target: Target = input.id().target().into();
        let notice = match self.card_elsewhere_device(target.card) {
            Some(device) => LeftOut::elsewhere("its images", device),
            None => LeftOut::fixed(PASTED_WITHOUT_IMAGES, PASTED_WITHOUT_IMAGES_SEND_AGAIN),
        };
        self.finish_text_paste(
            input,
            text,
            CarriedImages::default(),
            Some(SkippedImages::Carried(&skipped, notice)),
        )
    }

    fn stage_chat_attachments(
        &mut self,
        mut job: Work<draft_input::Files>,
        paths: Vec<PathBuf>,
        provider: Provider,
    ) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(job.target()) else {
            return Task::none();
        };
        let id = job.input.id();
        if !runtime.attachment_inserts.admission.staging_contains(id) {
            return Task::none();
        }
        let permit = match job.admit_staging(StagingLane::Paths, CHOOSER_WORKERS_BUSY) {
            Ok(permit) => permit,
            Err(error) => {
                runtime.fail_attachment_insert(draft_input::Receipt::Files(job.input), error);
                return Task::none();
            }
        };
        if crate::device::is_remote() {
            let chosen = paths.into_iter().map(file_drop::Item::File).collect();
            return self.stage_dropped_files(
                job,
                file_drop::Dropped::Items(chosen),
                provider,
                Ok(permit),
                CHOICE_TIMED_OUT,
                chat::attachable_size,
            );
        }
        staging_task(id, move |progress| async move {
            let result = run_staging(
                permit,
                &job.worker,
                staging_idle_timeout(),
                CHOICE_TIMED_OUT,
                move |worker, activity| {
                    // Sizes only weigh a device transfer's progress.
                    let files = paths.into_iter().map(|path| (path, 0)).collect();
                    let mut attachments = Vec::new();
                    stage_files(
                        files,
                        provider,
                        progress,
                        worker,
                        &activity,
                        &mut attachments,
                    )?;
                    Ok(attachments)
                },
            )
            .await;
            Message::ChatUi(Action::AttachmentsPrepared(job, result))
        })
    }

    /// Saves a pasted image, in a device window by sending it to the
    /// device, keeping it to send again should that fail or this window end.
    fn stage_pasted_image(
        &mut self,
        mut job: Work<draft_input::Image>,
        picture: Picture,
        permit: OwnedSemaphorePermit,
    ) -> Task<Message> {
        let files = (self.carried.files()).filter(|_| crate::device::is_remote());
        let Some(runtime) = self.chat_runtime_mut(job.target()) else {
            return Task::none();
        };
        let provider = runtime.session.launch.provider;
        runtime
            .attachment_inserts
            .keep_source(job.input.id(), Source::Image(picture.clone()));
        job.worker.release_admission();
        staging_task(job.input.id(), move |progress| async move {
            let result = run_staging(
                permit,
                &job.worker,
                staging_idle_timeout(),
                "Timed out while saving the pasted image. Try pasting it again.",
                move |worker, activity| {
                    let image = picture.load()?;
                    if let Some(files) = files {
                        match picture.keep(&files) {
                            // The window carries it once it hears of it, not
                            // only when the first part has arrived.
                            Ok(()) => progress(0, picture.byte_len() as u64),
                            Err(error) => {
                                tracing::warn!(%error, "a pasted picture stays in memory");
                            }
                        }
                    }
                    clipboard_image::save_active(
                        image,
                        provider,
                        &mut |received, total| {
                            if !crate::device::is_remote() {
                                activity.moved();
                                return;
                            }
                            activity.progress(received, total);
                            progress(received, total);
                        },
                        worker,
                    )
                },
            )
            .await;
            Message::ChatUi(Action::ImageSaved(job, result))
        })
    }

    /// Sends again what a device didn't receive, at the caret, and the
    /// message that was waiting for it, as it was to be sent.
    ///
    /// `send` is how a message now being sent goes once they are all in.
    pub(super) fn retry_unsent_attachments(
        &mut self,
        target: Target,
        send: Option<PromptMode>,
    ) -> Task<Message> {
        let refusal = self
            .card_elsewhere_device(target.card)
            .map(elsewhere_notice);
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        let refusal = refusal.or_else(|| {
            (!runtime.accepts_draft_attachments())
                .then(|| "The current model can't accept attachments.".into())
        });
        if let Some(refusal) = refusal {
            runtime.note_attempt(refusal);
            return Task::none();
        }
        let Some(unsent) = runtime.attachment_inserts.unsent.take() else {
            return Task::none();
        };
        runtime.drop_attempt_note();
        runtime.attachment_inserts.arrived.extend(unsent.arrived);
        let provider = runtime.session.launch.provider;
        // Attaching more stops a Send waiting for what is loading already;
        // it goes on waiting, for these too.
        let send = send
            .or(unsent.send)
            .or_else(|| runtime.attachment_inserts.admission.pending_send_mode());
        let mut tasks = Vec::new();
        let mut waiting = Vec::new();
        for source in unsent.sources {
            let Some(runtime) = self.chat_runtime_mut(target) else {
                return Task::none();
            };
            match source {
                Source::Image(picture) => {
                    let permit = StagingLane::Clipboard.workers().try_acquire_owned().ok();
                    let job = permit
                        .as_ref()
                        .and_then(|_| runtime.begin_clipboard_input());
                    let (Some(permit), Some(job)) = (permit, job) else {
                        waiting.push(Source::Image(picture));
                        continue;
                    };
                    let draft_input::ClipboardReply::SaveImage(input) =
                        runtime.attachment_inserts.admission.clipboard_answered(
                            job.input.clone(),
                            draft_input::ClipboardContent::SaveImage,
                        )
                    else {
                        unreachable!("a new paste is awaiting its clipboard");
                    };
                    tasks.push(self.stage_pasted_image(job.next(input), picture, permit));
                }
                Source::Files(paths) => {
                    let permit = StagingLane::Paths.workers().try_acquire_owned().ok();
                    let admitted = permit.as_ref().and_then(|_| attachment_draft::admit_drop());
                    let (Some(permit), Some((worker, lease))) = (permit, admitted) else {
                        waiting.push(Source::Files(paths));
                        continue;
                    };
                    let job = runtime.begin_dropped_attachments(worker, lease);
                    let again = paths.into_iter().map(file_drop::Item::File).collect();
                    tasks.push(self.stage_dropped_files(
                        job,
                        file_drop::Dropped::Items(again),
                        provider,
                        Ok(permit),
                        CHOICE_TIMED_OUT,
                        chat::attachable_size,
                    ));
                }
            }
        }
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::batch(tasks);
        };
        if !waiting.is_empty() {
            // The message goes once all of them can go with it.
            runtime.attachment_inserts.keep_unsent(
                waiting,
                "Earlier attachments are still loading. Try again when they finish.".into(),
                send,
            );
        } else if let Some(mode) = send
            && let Some(mode) = runtime
                .can_submit(mode)
                .then_some(mode)
                .or_else(|| runtime.submit_modes().first().copied())
        {
            tasks.push(self.handle_chat_ui(Action::Submit(target, mode)));
        }
        Task::batch(tasks)
    }

    fn resume_attachment_send(
        &mut self,
        target: Target,
        ready: Option<draft_input::Ready>,
    ) -> Task<Message> {
        let Some(ready) = ready else {
            return self.show_newest_picture(target);
        };
        let Some(mode) = self
            .chat_runtime_mut(target)
            .and_then(|runtime| runtime.attachment_inserts.admission.ready_mode(&ready))
        else {
            return Task::none();
        };
        let message = Message::ChatUi(Action::Submit(target, mode));
        // Settle the input even when its deferred Send now meets a modal or
        // update freeze. Only the Send passes the user-input gate here.
        match self.admit(message) {
            ControlFlow::Break(task) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    let _ = runtime.attachment_inserts.admission.resume_deferred(ready);
                }
                task
            }
            ControlFlow::Continue((Message::ChatUi(action), settled)) => {
                let held_for_update = self.chat_held_for_update(target);
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return settled;
                };
                let steer_turn = runtime
                    .attachment_inserts
                    .admission
                    .ready_steer_turn(&ready);
                let Some(mode) = runtime.attachment_inserts.admission.resume_deferred(ready) else {
                    return settled;
                };
                let latest = runtime.latest_snapshot();
                if latest.exited && !runtime.snapshot.exited {
                    runtime.refresh();
                }
                let resumes = runtime.goes_by_returning();
                if !runtime.composer_submit_available()
                    || (!runtime.is_draft()
                        && !resumes
                        && (latest.exited || latest.read_only_reason.is_some()))
                {
                    let refusal = self.decline_send(
                        target,
                        SendRefusal::ConversationUnavailable,
                        "The chat cannot accept messages right now. Your draft is kept. Send it again when the chat is available.",
                    );
                    return Task::batch([settled, refusal]);
                }
                let queues_locally = runtime.holds_composer_prompt(mode, held_for_update)
                    || (mode == PromptMode::Queue && runtime.sends_by_reconnecting());
                let turn_changed = match mode {
                    PromptMode::Steer => {
                        steer_turn != Some(runtime.snapshot.turn_generation)
                            || steer_turn != Some(latest.turn_generation)
                            || !latest.busy
                            || latest.stopping()
                            || !runtime.submit_modes().contains(&mode)
                    }
                    PromptMode::Send => {
                        !queues_locally && (latest.busy || runtime.turn_under_way())
                    }
                    PromptMode::Queue => {
                        !queues_locally
                            && (!runtime.snapshot.capabilities.queue || !latest.capabilities.queue)
                    }
                };
                if turn_changed {
                    let refusal = self.decline_send(
                        target,
                        SendRefusal::TurnChanged,
                        "The turn changed while the attachment loaded. Your draft is kept. Send it again.",
                    );
                    return Task::batch([settled, refusal]);
                }
                Task::batch([settled, self.handle_chat_ui(action)])
            }
            ControlFlow::Continue((_, settled)) => settled,
        }
    }

    pub(super) fn handle_attachment_action(&mut self, action: Action) -> Task<Message> {
        match action {
            Action::Paste(target) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                let Some(job) = runtime.begin_clipboard_input() else {
                    let input = runtime.begin_plain_paste();
                    return iced::runtime::clipboard::read_result().map(move |text| {
                        cosmic::Action::App(Message::ChatUi(Action::PastedPlainText(
                            input.clone(),
                            text,
                        )))
                    });
                };
                return iced::runtime::clipboard::read_data_result::<clipboard_image::Image>().map(
                    move |image| {
                        cosmic::Action::App(Message::ChatUi(Action::PastedImage(
                            job.clone(),
                            image,
                        )))
                    },
                );
            }
            Action::PastedImage(job, image) => {
                let target = job.target();
                // A pane on another device pastes text alone: a pasted image
                // would be staged on this computer.
                let elsewhere = self.card_elsewhere_device(target.card);
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                let image = match image {
                    Ok(image) => image,
                    Err(_) => {
                        runtime.cancel_attachment_insert(job.input.id(), None);
                        return Task::none();
                    }
                };
                let (refusal, permit) = if image.is_none() {
                    (None, None)
                } else if let Some(device) = elsewhere {
                    (Some(ImageRefusal::Elsewhere(device)), None)
                } else if !runtime.accepts_draft_attachments() {
                    (Some(ImageRefusal::Model), None)
                } else {
                    match StagingLane::Clipboard.workers().try_acquire_owned() {
                        Ok(permit) => (None, Some(permit)),
                        Err(_) => (Some(ImageRefusal::Busy), None),
                    }
                };
                let content = if permit.is_some() {
                    draft_input::ClipboardContent::SaveImage
                } else {
                    draft_input::ClipboardContent::ReadText
                };
                match runtime
                    .attachment_inserts
                    .admission
                    .clipboard_answered(job.input.clone(), content)
                {
                    draft_input::ClipboardReply::Stale => {}
                    draft_input::ClipboardReply::ReadText(input) => {
                        let job = job.next(input);
                        return iced::runtime::clipboard::read_result().map(move |text| {
                            cosmic::Action::App(Message::ChatUi(match (text, refusal) {
                                (Ok(text), Some(refusal)) if refusal.with_text().is_some() => {
                                    Action::PasteRefused(job.clone(), refusal, text)
                                }
                                (Ok(None), Some(refusal)) => {
                                    Action::PasteRefused(job.clone(), refusal, None)
                                }
                                (text, _) => Action::PastedText(job.clone(), text),
                            }))
                        });
                    }
                    draft_input::ClipboardReply::SaveImage(input) => {
                        let job = job.next(input);
                        let (Some(image), Some(permit)) = (image, permit) else {
                            unreachable!("image staging requires an image and a worker permit");
                        };
                        return self.stage_pasted_image(job, image.into(), permit);
                    }
                }
            }
            Action::PastedText(job, text) => {
                let text = match text {
                    Ok(text) => text.unwrap_or_default(),
                    Err(_) => {
                        if let Some(runtime) = self.chat_runtime_mut(job.target()) {
                            runtime.cancel_attachment_insert(job.input.id(), None);
                        }
                        return Task::none();
                    }
                };
                let carried = self
                    .chat_ui
                    .copied_images
                    .as_ref()
                    .map(|copied| copied.carried(&text).to_vec())
                    .unwrap_or_default();
                if !carried.is_empty()
                    && let Some(device) = self.card_elsewhere_device(job.target().card)
                {
                    // Images copied in this window are staged on this
                    // computer, so they stay out of a draft on another.
                    return self.finish_text_paste(
                        job.input,
                        &text,
                        CarriedImages::default(),
                        Some(SkippedImages::Carried(
                            &carried,
                            LeftOut::elsewhere("its images", device),
                        )),
                    );
                }
                return self.finish_text_paste(job.input, &text, CarriedImages::new(carried), None);
            }
            Action::PastedPlainText(input, text) => match text {
                Ok(text) => return self.finish_plain_paste(input, text.as_deref()),
                Err(_) => {
                    let id = input.id();
                    if let Some(runtime) = self.chat_runtime_mut(id.target().into()) {
                        runtime.cancel_attachment_insert(id, None);
                    }
                }
            },
            Action::PasteRefused(job, refusal, text) => {
                if let Some(text) = text.filter(|text| !text.is_empty()) {
                    return self.finish_text_paste(
                        job.input,
                        &text,
                        CarriedImages::default(),
                        refusal.with_text().map(SkippedImages::Offered),
                    );
                }
                let target = job.target();
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.fail_attachment_insert(
                        draft_input::Receipt::Text(job.input),
                        clipboard_image::StagingError::Refused(refusal.note()),
                    );
                }
            }
            Action::ImageSaved(job, result) => {
                let target = job.target();
                // Saved while the pane was the primary's; it has moved since.
                let result = refuse_elsewhere(result, self.card_elsewhere_device(target.card));
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                let receipt = draft_input::Receipt::Image(job.input);
                let ready = match result {
                    Ok(attachment) if runtime.accepts_draft_attachments() => runtime
                        .settle_attachment_insert(
                            receipt,
                            "",
                            vec![attachment],
                            CarriedImages::default(),
                        ),
                    Ok(_) => {
                        runtime.fail_attachment_insert(
                            receipt,
                            clipboard_image::StagingError::Refused(ImageRefusal::Model.note()),
                        );
                        None
                    }
                    Err(error) => {
                        runtime.fail_attachment_insert(receipt, error);
                        None
                    }
                };
                // A staged file may be referenced in another view.
                return self.resume_attachment_send(target, ready);
            }
            Action::CancelAttachmentTransfers(target) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.cancel_attachment_transfers();
                }
            }
            Action::RetryUnsentAttachments(target) => {
                return self.retry_unsent_attachments(target, None);
            }
            Action::DiscardUnsentAttachments(target) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.attachment_inserts.unsent = None;
                    runtime.aim_empty_draft();
                }
                if self.is_boxed_draft(target.card) {
                    return self.save_unsent_text_soon();
                }
            }
            Action::AttachmentProgress(id, received, total) => {
                if let Some(runtime) = self.chat_runtime_mut(id.target().into()) {
                    runtime.attachment_inserts.report(id, received, total);
                }
            }
            Action::AttachmentsPrepared(job, result) => {
                let target = job.target();
                // Staged while the pane was the primary's; it has moved since.
                let result = refuse_elsewhere(result, self.card_elsewhere_device(target.card));
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                let receipt = draft_input::Receipt::Files(job.input);
                let ready = match result {
                    Ok(attachments) if runtime.accepts_draft_attachments() => runtime
                        .settle_attachment_insert(
                            receipt,
                            "",
                            attachments,
                            CarriedImages::default(),
                        ),
                    Ok(_) => {
                        runtime.fail_attachment_insert(
                            receipt,
                            clipboard_image::StagingError::Refused(
                                "The model changed while files loaded. Attach them again.".into(),
                            ),
                        );
                        None
                    }
                    Err(error) => {
                        runtime.fail_attachment_insert(receipt, error);
                        None
                    }
                };
                return self.resume_attachment_send(target, ready);
            }
            Action::Attach(target) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                if !runtime.accepts_draft_attachments() {
                    return Task::none();
                }
                // The chooser can open behind another window.
                if runtime.choosing_attachments() {
                    runtime.note_attempt(
                        "The file chooser is already open. Choose the files there, or cancel it.",
                    );
                    return Task::none();
                }
                if runtime.attachment_inserts.count() >= 2 {
                    runtime.note_attempt(
                        "Two attachments are already loading. Wait for them before attaching more.",
                    );
                    return Task::none();
                }
                // Say so before anyone goes looking for files that can't be
                // taken. The chooser holds no worker while it is open, so
                // what is chosen is still checked for one.
                if let Err(busy) = StagingLane::Paths.try_acquire(CHOOSER_WORKERS_BUSY) {
                    runtime.note_attempt(busy.to_string());
                    return Task::none();
                }
                let Some(id) = runtime.begin_attachment_choice() else {
                    return Task::none();
                };
                // The chooser answers the `+` menu's choice; the menu has
                // nothing left to offer while it is open.
                runtime.close_footer_menus();
                // A device window's conversation works in a folder on the
                // device; the chooser shows this computer, whose files the
                // window sends there.
                let dialog = if crate::device::is_remote() {
                    file_chooser::open::Dialog::new().title("Attach files from this computer")
                } else {
                    file_chooser::open::Dialog::new()
                        .title("Attach files to chat")
                        .directory(runtime.session.launch.recipe.working_directory.clone())
                };
                return cosmic::task::future(async move {
                    let result = match dialog.open_files().await {
                        Ok(response) => Ok(Some(
                            response
                                .urls()
                                .iter()
                                .filter_map(|url| url.to_file_path().ok())
                                .collect(),
                        )),
                        Err(file_chooser::Error::Cancelled) => Ok(None),
                        Err(error) => Err(error.to_string()),
                    };
                    Message::ChatUi(Action::Attached(id, result))
                });
            }
            Action::Attached(job, result) => {
                let target = job.target();
                // Staging follows the provider this draft is about to adopt.
                let provider = self
                    .card_state(target.card)
                    .and_then(|state| match &state.kind {
                        CardKind::Chat(session) => Some(session.launch.provider),
                        _ => None,
                    });
                // Chosen while the pane was the primary's; it has moved since.
                let refusal = self
                    .card_elsewhere_device(target.card)
                    .map(elsewhere_notice);
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                let provider = provider.unwrap_or(runtime.session.launch.provider);
                let choice = runtime
                    .attachment_inserts
                    .admission
                    .chooser_answered(job.input.clone(), matches!(result, Ok(Some(_))));
                let (staged, failure) = match (choice, result) {
                    (draft_input::Choice::Stale, _) => return Task::none(),
                    (draft_input::Choice::Stage(input), Ok(Some(_))) if refusal.is_some() => {
                        runtime.cancel_attachment_insert(input.id(), None);
                        (
                            Task::none(),
                            refusal.map(clipboard_image::StagingError::Refused),
                        )
                    }
                    (draft_input::Choice::Stage(input), Ok(Some(paths))) => (
                        self.stage_chat_attachments(job.next(input), paths, provider),
                        None,
                    ),
                    (draft_input::Choice::Cancelled, Err(error)) => (
                        Task::none(),
                        Some(clipboard_image::StagingError::Failed(error)),
                    ),
                    _ => (Task::none(), None),
                };
                let adopted = self.adopt_stored_draft_session(target.card);
                if let Some(failure) = failure {
                    match self.chat_runtime_mut(target) {
                        Some(runtime) => runtime.report_attachment_error(failure),
                        None => {
                            self.status =
                                Some(TransientNotice::warning(Raised::Asked, failure.to_string()))
                        }
                    }
                }
                return Task::batch([staged, adopted]);
            }
            Action::Dropped(target, payload) => {
                return self.handle_attachment_drop(target, payload, chat::attachable_size);
            }
            Action::DropPrepared(job, provider, insertion, result) => {
                return self.finish_attachment_drop(job, provider, &insertion, result);
            }
            _ => unreachable!("attachment actions are routed by chat"),
        }
        Task::none()
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::dictation::tests::{SESSION, hear, listen_in, stopped};
    use super::super::tests::{
        chat_runtime, draft_chat_for_provider, live_chat_for_provider, publish, write,
    };
    use super::*;
    use cosmic::iced::futures::StreamExt;
    use std::time::Duration;

    /// A sent message has no place for what is still coming, so Up leaves the
    /// draft alone and says what it waits for.
    #[test]
    fn an_earlier_message_waits_for_files_being_chosen_or_loading() {
        let _admission = attachment_draft::test_admission();
        for choosing in [false, true] {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let card = live_chat_for_provider(&mut app, Provider::Claude, Some("recall"));
            let target = chat_runtime(&app, card).target;
            write(&mut app, card, "Draft");
            let runtime = app.chat_runtime_mut(target).unwrap();
            runtime.history.seed_texts(&["Earlier"]);
            let (_paste, _choice) = if choosing {
                (None, Some(runtime.begin_attachment_choice().unwrap()))
            } else {
                (Some(runtime.begin_clipboard_input().unwrap()), None)
            };

            drop(app.update(Message::ChatUi(Action::HistoryOlder(target))));
            let runtime = chat_runtime(&app, card);
            assert_eq!(runtime.composer.text(), "Draft");
            assert_eq!(runtime.choosing_attachments(), choosing);
            assert_eq!(runtime.attachment_inserts.count(), usize::from(!choosing));
            assert_eq!(
                runtime.composer_note(),
                Some(if choosing {
                    "Finish or cancel the file chooser to recall earlier messages."
                } else {
                    "Wait for the attachments to finish loading to recall earlier messages."
                })
            );
        }
    }

    /// Text from the provider is put in beside a picture still loading,
    /// whether the person adds it to a draft or goes back to before it.
    #[test]
    fn a_picture_still_loading_stays_when_the_provider_offers_text() {
        let _admission = attachment_draft::test_admission();
        chat::attachment_assets::with_test_image(|image| {
            let token = image.reference.as_ref().unwrap().token();
            for draft in ["", "Draft"] {
                let mut app = crate::app::tests::context_inspector_test_app(false);
                let card = live_chat_for_provider(&mut app, Provider::Omp, Some("offered"));
                let target = chat_runtime(&app, card).target;
                if !draft.is_empty() {
                    write(&mut app, card, draft);
                }
                let runtime = app.chat_runtime_mut(target).unwrap();
                runtime.show(true);
                let loading = runtime.begin_attachment_insert();
                let mut snapshot = chat::Snapshot::clone(&runtime.snapshot);
                snapshot.composer = Some("Suggested".into());
                if draft.is_empty() {
                    let points = &mut Arc::make_mut(&mut runtime.snapshot).branch_points;
                    points.push(chat::BranchPoint {
                        id: "point".into(),
                        label: "Suggested".into(),
                    });
                    runtime.going_back = runtime.back_to_before("point");
                    snapshot.session_id = Some("before".into());
                }
                show_chat_snapshot_for_test(&mut app, card, snapshot);
                if !draft.is_empty() {
                    drop(app.update(Message::ChatUi(Action::AppendProviderDraft(target))));
                }

                let runtime = app.chat_runtime_mut(target).unwrap();
                assert!(runtime.composer.text().ends_with("Suggested"));
                assert!(runtime.finish_attachment_insert(&loading, "", vec![image.clone()]));
                let text = runtime.composer.text();
                assert!(text.starts_with(draft), "{text}");
                assert!(
                    text.find(&token).unwrap() < text.find("Suggested").unwrap(),
                    "{text}"
                );
                assert_eq!(runtime.attachments, [image.clone()]);
            }
        });
    }

    #[test]
    fn menu_and_keyboard_pastes_keep_text_while_both_attachment_workers_are_busy() {
        let _admission = attachment_draft::test_admission();
        chat::attachment_assets::with_test_image(|image| {
            let token = image.reference.as_ref().unwrap().token();
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let other = draft_chat_for_provider(&mut app, Provider::Codex);
            let other_target = chat_runtime(&app, other).target;
            let busy = app.chat_runtime_mut(other_target).unwrap();
            let first = busy.begin_attachment_insert();
            let second = busy.begin_attachment_insert();
            let card = draft_chat_for_provider(&mut app, Provider::Claude);
            let target = chat_runtime(&app, card).target;
            app.chat_ui.copied_images = draft_images::Copied::of(token.clone(), &[image]);

            drop(app.update(Message::ChatUi(Action::Composer(
                target,
                text_editor::Action::Edit(text_editor::Edit::Paste(Arc::new(token.clone()))),
            ))));
            let runtime = chat_runtime(&app, card);
            assert_eq!(runtime.composer.text(), token);
            assert_eq!(runtime.composer_note(), Some(PASTED_WITHOUT_IMAGES));
            assert!(runtime.attachments.is_empty());

            let executor = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            for (text, waits_to_send, note) in [
                (" ordinary text ", false, None),
                (token.as_str(), false, Some(PASTED_WITHOUT_IMAGES)),
                (token.as_str(), true, Some(PASTED_WITHOUT_IMAGES_SEND_AGAIN)),
            ] {
                let task = app.update(Message::ChatUi(Action::Paste(target)));
                if waits_to_send {
                    drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Send))));
                    assert!(
                        chat_runtime(&app, card)
                            .attachment_inserts
                            .admission
                            .has_pending_send()
                    );
                }
                let message = executor.block_on(async {
                    let mut output = iced::runtime::task::into_stream(task).unwrap();
                    let Some(iced::runtime::Action::Clipboard(
                        iced::runtime::clipboard::Action::Read { channel, .. },
                    )) = output.next().await
                    else {
                        panic!("keyboard paste must read text when the workers are occupied");
                    };
                    channel.send(Ok(Some(text.to_owned()))).unwrap();
                    let Some(iced::runtime::Action::Output(cosmic::Action::App(message))) =
                        output.next().await
                    else {
                        panic!("clipboard read did not produce a paste");
                    };
                    message
                });
                drop(app.update(message));
                let runtime = chat_runtime(&app, card);
                assert!(runtime.attachments.is_empty());
                assert_eq!(runtime.attachment_inserts.count(), 0);
                assert!(!runtime.attachment_inserts.admission.has_pending_send());
                assert!(runtime.queued.is_none());
                assert_eq!(runtime.composer_note(), note);
            }
            let runtime = app.chat_runtime_mut(target).unwrap();
            runtime.dismiss_composer_note();
            assert_eq!(runtime.composer_note(), None);
            assert_eq!(
                chat_runtime(&app, card).composer.text(),
                format!("{token} ordinary text {token}{token}")
            );
            assert!(first.active() && second.active());
            assert_eq!(chat_runtime(&app, other).attachment_inserts.count(), 2);

            let runtime = app.chat_runtime_mut(target).unwrap();
            let waiting = runtime.begin_plain_paste();
            drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Send))));
            let runtime = app.chat_runtime_mut(target).unwrap();
            assert!(runtime.attachment_inserts.admission.has_pending_send());
            let paste = runtime.begin_plain_paste();
            assert_eq!(runtime.composer_note(), Some(SEND_AGAIN));
            drop(app.update(Message::ChatUi(Action::PastedPlainText(
                paste,
                Ok(Some(token)),
            ))));
            let runtime = app.chat_runtime_mut(target).unwrap();
            assert_eq!(
                runtime.composer_note(),
                Some(PASTED_WITHOUT_IMAGES_SEND_AGAIN)
            );
            assert!(!runtime.attachment_inserts.admission.has_pending_send());
            runtime.cancel_attachment_insert(waiting.id(), None);
        });
    }

    /// Images copied in this window and pasted into a pane on another
    /// device stay out of its draft, by every paste route, and each says
    /// why: they are staged on this computer.
    #[test]
    fn copied_images_pasted_off_the_primary_are_left_out_and_said_so() {
        let _admission = attachment_draft::test_admission();
        chat::attachment_assets::with_test_image(|image| {
            let token = image.reference.as_ref().unwrap().token();
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let card = live_chat_for_provider(&mut app, Provider::Claude, Some("copied-elsewhere"));
            let target = chat_runtime(&app, card).target;
            crate::app::device_keys::place_card_on(
                &mut app,
                card,
                crate::app::device_keys::studio(),
            );
            app.chat_ui.copied_images = draft_images::Copied::of(token.clone(), &[image]);
            let settled = |app: &mut Cagents, pasted: usize| {
                let runtime = app.chat_runtime_mut(target).unwrap();
                assert_eq!(runtime.composer.text(), token.repeat(pasted));
                assert!(runtime.attachments.is_empty());
                assert_eq!(runtime.attachment_inserts.count(), 0);
                assert_eq!(
                    runtime.composer_note(),
                    Some(
                        "Pasted the text without its images: this window can't attach images to a chat on studio yet."
                    )
                );
                runtime.drop_attempt_note();
            };

            // The editor's own menu.
            drop(app.update(Message::ChatUi(Action::Composer(
                target,
                text_editor::Action::Edit(text_editor::Edit::Paste(Arc::new(token.clone()))),
            ))));
            settled(&mut app, 1);

            // A keyboard paste whose clipboard holds the copied text alone.
            let job = app
                .chat_runtime_mut(target)
                .unwrap()
                .begin_clipboard_input()
                .unwrap();
            let runtime = app.chat_runtime_mut(target).unwrap();
            let draft_input::ClipboardReply::ReadText(input) = runtime
                .attachment_inserts
                .admission
                .clipboard_answered(job.input.clone(), draft_input::ClipboardContent::ReadText)
            else {
                panic!("the clipboard's text is read");
            };
            drop(app.update(Message::ChatUi(Action::PastedText(
                job.next(input),
                Ok(Some(token.clone())),
            ))));
            settled(&mut app, 2);

            // A paste while every image worker is busy.
            let paste = app.chat_runtime_mut(target).unwrap().begin_plain_paste();
            drop(app.update(Message::ChatUi(Action::PastedPlainText(
                paste,
                Ok(Some(token.clone())),
            ))));
            settled(&mut app, 3);
        });
    }

    #[test]
    fn failed_plain_clipboard_read_keeps_the_draft_and_releases_send() {
        let _admission = attachment_draft::test_admission();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat_for_provider(&mut app, Provider::Claude, Some("plain-paste-failed"));
        let target = chat_runtime(&app, card).target;
        write(&mut app, card, "Keep this draft");
        let input = app.chat_runtime_mut(target).unwrap().begin_plain_paste();
        drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Send))));
        assert!(
            chat_runtime(&app, card)
                .attachment_inserts
                .admission
                .has_pending_send()
        );

        drop(app.update(Message::ChatUi(Action::PastedPlainText(
            input,
            Err(iced::runtime::clipboard::ReadError),
        ))));

        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.composer.text(), "Keep this draft");
        assert_eq!(runtime.attachment_inserts.count(), 0);
        assert!(!runtime.attachment_inserts.admission.has_pending_send());
        assert!(runtime.commands.is_idle());
        assert_ne!(runtime.composer_note(), Some(ATTACHMENT_WORKERS_BUSY));
    }

    pub(in crate::app::chat_ui) async fn file_answer(task: Task<Message>) -> Message {
        file_answer_for(task, "").await
    }

    async fn file_answer_for(task: Task<Message>, case: &str) -> Message {
        let mut output = iced::runtime::task::into_stream(task).unwrap();
        while let Some(event) = output.next().await {
            if let iced::runtime::Action::Output(cosmic::Action::App(
                message @ Message::ChatUi(
                    Action::DropPrepared(..) | Action::AttachmentsPrepared(..),
                ),
            )) = event
            {
                return message;
            }
        }
        panic!("the file worker did not answer {case}");
    }

    /// Files chosen or dropped while a pane was the primary's, which has
    /// left for another device by the time they are answered or staged,
    /// aren't attached: they would be staged on this computer. Nor do a
    /// drop's files go in as this computer's paths, whether staging took
    /// them, found one it couldn't attach or failed. The draft, and a drop's links,
    /// stay, and the composer says why.
    #[test]
    fn files_answered_after_the_pane_left_the_primary_are_not_attached() {
        let _admission = attachment_draft::test_admission();
        let executor = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        for case in [
            "chooser answered",
            "chooser staged",
            "drop staged",
            "drop unattachable",
            "drop staging failed",
        ] {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let card = live_chat_for_provider(&mut app, Provider::Claude, Some("files-moved"));
            let target = chat_runtime(&app, card).target;
            Arc::make_mut(&mut app.chat_runtime_mut(target).unwrap().snapshot)
                .capabilities
                .attachments = true;
            let directory = tempfile::tempdir().unwrap();
            let notes = directory.path().join("notes.txt");
            std::fs::write(&notes, "Meeting notes").unwrap();
            let large = directory.path().join("large.log");
            std::fs::write(&large, "A long log").unwrap();
            write(&mut app, card, "Read these ");
            let away = |app: &mut Cagents| {
                crate::app::device_keys::place_card_on(app, card, crate::app::device_keys::away());
            };
            let answer = match case {
                "chooser answered" => {
                    let chooser = app
                        .chat_runtime_mut(target)
                        .unwrap()
                        .begin_attachment_choice()
                        .unwrap();
                    away(&mut app);
                    Message::ChatUi(Action::Attached(chooser, Ok(Some(vec![notes.clone()]))))
                }
                "chooser staged" => {
                    let chooser = app
                        .chat_runtime_mut(target)
                        .unwrap()
                        .begin_attachment_choice()
                        .unwrap();
                    let task = app.update(Message::ChatUi(Action::Attached(
                        chooser,
                        Ok(Some(vec![notes.clone()])),
                    )));
                    let answer = executor.block_on(file_answer_for(task, case));
                    away(&mut app);
                    answer
                }
                _ => {
                    let failed = case == "drop staging failed";
                    // Both path workers taken: the drop's staging is refused
                    // as busy, and its files fall back to their paths.
                    let _busy = failed.then(|| {
                        [
                            StagingLane::Paths.try_acquire(DROP_WORKERS_BUSY).unwrap(),
                            StagingLane::Paths.try_acquire(DROP_WORKERS_BUSY).unwrap(),
                        ]
                    });
                    let unattachable = (case == "drop unattachable").then(|| large.clone());
                    let task = app.handle_attachment_drop(
                        target,
                        file_drop::Payload::new(
                            "text/uri-list".into(),
                            format!(
                                "{}\n{}\nhttps://example.com/spec\n",
                                Url::from_file_path(&notes).unwrap(),
                                Url::from_file_path(&large).unwrap(),
                            )
                            .into_bytes(),
                        ),
                        move |path| {
                            if unattachable.as_deref() == Some(path) {
                                None
                            } else {
                                chat::attachable_size(path)
                            }
                        },
                    );
                    // A Send waits for the drop's files.
                    drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Send))));
                    assert!(
                        chat_runtime(&app, card)
                            .attachment_inserts
                            .admission
                            .has_pending_send(),
                        "{case}"
                    );
                    let answer = executor.block_on(file_answer_for(task, case));
                    let Message::ChatUi(Action::DropPrepared(.., text, result)) = &answer else {
                        unreachable!("only a drop's answer is awaited");
                    };
                    // On the primary, a file staging didn't take would go in
                    // as its path; elsewhere none does.
                    let large_path = large.to_str().unwrap();
                    assert_eq!(
                        text.here.text.contains(large_path),
                        case != "drop staged",
                        "{case}"
                    );
                    let elsewhere =
                        drop_insertion(&text.dropped, Some("another computer"), unsent::FAILED);
                    assert!(!elsewhere.text.contains(large_path), "{case}");
                    assert_eq!(result.is_err(), failed, "{case}");
                    away(&mut app);
                    answer
                }
            };
            drop(app.update(answer));
            let runtime = chat_runtime(&app, card);
            assert!(runtime.attachments.is_empty(), "{case}");
            assert_eq!(runtime.attachment_inserts.count(), 0, "{case}");
            if case.starts_with("drop") {
                assert_eq!(
                    runtime.composer.text(),
                    "Read these https://example.com/spec ",
                    "{case}"
                );
                // The Send that waited for the files doesn't go without them.
                assert!(runtime.commands.in_flight().is_none(), "{case}");
                assert!(
                    !runtime.attachment_inserts.admission.has_pending_send(),
                    "{case}"
                );
                let note = runtime.composer_note().unwrap();
                assert_eq!(
                    note,
                    format!(
                        "Left out notes.txt and large.log: this window can't attach files to a chat on another computer yet. {SEND_AGAIN}"
                    ),
                    "{case}"
                );
            } else {
                assert_eq!(runtime.composer.text(), "Read these ", "{case}");
                assert_eq!(
                    runtime.composer_note(),
                    Some(
                        crate::app::device_refusals::elsewhere_notice(
                            crate::app::device_keys::away()
                        )
                        .as_str()
                    ),
                    "{case}"
                );
            }
        }
    }

    #[tokio::test]
    async fn staging_progress_renews_the_idle_deadline() {
        let _admission = attachment_draft::test_admission();
        let (ticket, _lease) = attachment_draft::admit().unwrap();
        let permit = StagingLane::Clipboard
            .try_acquire(CLIPBOARD_WORKERS_BUSY)
            .unwrap();
        let (entered, started) = tokio::sync::oneshot::channel();
        let (report, reporting) = std::sync::mpsc::channel();
        let (reported, progress) = tokio::sync::oneshot::channel();
        let (release, resume) = std::sync::mpsc::channel();
        let task = run_staging(
            permit,
            &ticket,
            Duration::from_secs(10),
            "staging fixture timed out",
            move |_, activity| {
                entered.send(()).unwrap();
                reporting.recv_timeout(Duration::from_secs(5)).unwrap();
                activity.progress(0, u64::MAX);
                reported.send(()).unwrap();
                resume.recv_timeout(Duration::from_secs(5)).unwrap();
                Ok(())
            },
        );
        tokio::pin!(task);
        tokio::select! {
            biased;
            _ = &mut task => panic!("staging finished before it started"),
            result = started => result.unwrap(),
        }
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(8)).await;
        tokio::time::resume();
        report.send(()).unwrap();
        tokio::select! {
            biased;
            _ = &mut task => panic!("staging timed out before the first progress report"),
            result = progress => result.unwrap(),
        }
        assert!(iced::futures::poll!(&mut task).is_pending());
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(8)).await;
        assert!(iced::futures::poll!(&mut task).is_pending());
        tokio::time::resume();
        release.send(()).unwrap();
        task.await.unwrap();
    }

    /// The device answers a file's last part once the whole file is on its
    /// disk, which the transfer itself waits longer for.
    #[tokio::test]
    async fn staging_waits_longer_for_a_files_last_part() {
        const IDLE: Duration = Duration::from_secs(10);
        let extra = crate::device_service::file_upload::last_part_extra(0, 1);
        assert!(extra > IDLE);
        let _admission = attachment_draft::test_admission();
        let (mut ticket, _lease) = attachment_draft::admit().unwrap();
        // The timed-out worker outlives the fixture's admission.
        ticket.release_admission();
        let permit = StagingLane::Clipboard
            .try_acquire(CLIPBOARD_WORKERS_BUSY)
            .unwrap();
        let (reported, progress) = tokio::sync::oneshot::channel();
        let (release, resume) = std::sync::mpsc::channel::<()>();
        let task = run_staging(
            permit,
            &ticket,
            IDLE,
            "staging fixture timed out",
            move |_, activity| {
                activity.progress(0, 1);
                reported.send(()).unwrap();
                let _ = resume.recv();
                Ok(())
            },
        );
        tokio::pin!(task);
        tokio::select! {
            biased;
            _ = &mut task => panic!("staging finished before it started"),
            result = progress => result.unwrap(),
        }
        assert!(iced::futures::poll!(&mut task).is_pending());
        tokio::time::pause();
        tokio::time::advance(extra).await;
        assert!(iced::futures::poll!(&mut task).is_pending());
        tokio::time::advance(IDLE + Duration::from_secs(1)).await;
        assert!(matches!(
            task.await,
            Err(clipboard_image::StagingError::TimedOut(_))
        ));
        drop(release);
    }

    #[test]
    fn a_stalled_attachment_worker_keeps_its_permit_without_holding_the_executor_open() {
        let capacity = Arc::new(Semaphore::new(1));
        let permit = Arc::clone(&capacity).try_acquire_owned().unwrap();
        let (release, resume) = std::sync::mpsc::channel();
        let (exited, shutdown) = std::sync::mpsc::channel();
        let executor = std::thread::spawn(move || {
            let _admission = attachment_draft::test_admission();
            let (mut ticket, _lease) = attachment_draft::admit().unwrap();
            // Staging owns the worker permit after dropping draft admission,
            // as a real paste does before its filesystem work starts.
            ticket.release_admission();
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
                .unwrap();
            runtime.block_on(async {
                let (entered, started) = tokio::sync::oneshot::channel();
                let work = run_staging(
                    permit,
                    &ticket,
                    Duration::from_secs(15),
                    "staging fixture timed out",
                    move |_, _| {
                        entered.send(()).unwrap();
                        resume.recv().unwrap();
                        Ok(())
                    },
                );
                tokio::pin!(work);
                tokio::select! {
                    _ = &mut work => panic!("staging returned before shutdown"),
                    result = started => result.unwrap(),
                }
            });
            drop(runtime);
            let _ = exited.send(());
        });
        let result = shutdown.recv_timeout(Duration::from_secs(5));
        let available = capacity.available_permits();
        let _ = release.send(());
        executor.join().unwrap();
        result.expect("the UI executor must be able to shut down while the read is blocked");
        assert_eq!(available, 0);
    }

    #[test]
    fn blocked_chooser_times_out_or_cancels_without_taking_clipboard_capacity() {
        let _admission = attachment_draft::test_admission();
        for cancel in [false, true] {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let card = live_chat_for_provider(&mut app, Provider::Claude, Some("blocked-chooser"));
            let target = chat_runtime(&app, card).target;
            write(&mut app, card, "Keep this draft");
            let runtime = app.chat_runtime_mut(target).unwrap();
            Arc::make_mut(&mut runtime.snapshot)
                .capabilities
                .attachments = true;
            let choice = runtime.begin_attachment_choice().unwrap();
            let admission::Choice::Stage(input) = runtime
                .attachment_inserts
                .admission
                .chooser_answered(choice.input.clone(), true)
            else {
                panic!("the fixture chooser must be live");
            };
            let mut job = choice.next(input);
            drop(choice);
            let permit = job
                .admit_staging(StagingLane::Paths, CHOOSER_WORKERS_BUSY)
                .unwrap();
            let other_worker = StagingLane::Paths
                .try_acquire(CHOOSER_WORKERS_BUSY)
                .unwrap();
            let id = job.id();
            let (entered, started) = tokio::sync::oneshot::channel();
            let (release, resume) = std::sync::mpsc::channel();
            let staged = staging_task(id, move |progress| async move {
                let result = run_staging(
                    permit,
                    &job.worker,
                    Duration::from_secs(15),
                    "unknown fixture path",
                    move |worker, activity| {
                        activity.file(Path::new("/fixture/unreachable.png"));
                        progress(1, 2);
                        entered.send(()).unwrap();
                        let _ = resume.recv_timeout(Duration::from_secs(5));
                        worker
                            .check()
                            .map_err(clipboard_image::StagingError::Refused)?;
                        Ok(vec![Attachment::file("/fixture/unreachable.png")])
                    },
                )
                .await;
                Message::ChatUi(Action::AttachmentsPrepared(job, result))
            });
            let executor = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
                .unwrap();
            executor.block_on(async {
                let mut output = iced::runtime::task::into_stream(staged).unwrap();
                // Drive tasks on this thread so their app-scoped admission
                // pools and the fixture share the same two slots.
                let progress = tokio::time::timeout(Duration::from_secs(5), output.next())
                    .await
                    .unwrap()
                    .unwrap();
                assert!(matches!(
                    progress,
                    iced::runtime::Action::Output(cosmic::Action::App(Message::ChatUi(
                        Action::AttachmentProgress(..)
                    )))
                ));
                started.await.unwrap();

                if cancel {
                    app.chat_runtime_mut(target)
                        .unwrap()
                        .cancel_attachment_insert(id, None);
                    let first = attachment_draft::admit().unwrap();
                    let second = attachment_draft::admit().unwrap();
                    drop((first, second));
                } else {
                    drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Send))));
                    assert!(
                        chat_runtime(&app, card)
                            .attachment_inserts
                            .admission
                            .has_pending_send()
                    );
                }

                let completion = output.next();
                tokio::pin!(completion);
                tokio::select! {
                    biased;
                    _ = &mut completion => panic!("the attachment finished before its deadline"),
                    _ = tokio::task::yield_now() => {}
                }
                tokio::time::pause();
                tokio::time::advance(Duration::from_secs(16)).await;
                let Some(iced::runtime::Action::Output(cosmic::Action::App(message))) =
                    tokio::time::timeout(Duration::from_secs(2), completion)
                        .await
                        .unwrap()
                else {
                    panic!("a blocked progress reporter must not hold up the timeout");
                };
                drop(app.update(message));
                let runtime = chat_runtime(&app, card);
                assert_eq!(runtime.attachment_inserts.count(), 0);
                assert!(runtime.attachments.is_empty());
                assert!(!runtime.attachment_inserts.admission.has_pending_send());
                if cancel {
                    assert!(
                        runtime.composer_note().is_none(),
                        "the late timeout belongs to a cancelled draft"
                    );
                } else {
                    assert_eq!(runtime.composer.text(), "Keep this draft");
                    assert!(runtime.error.is_none());
                    assert!(
                        runtime
                            .composer_note()
                            .unwrap()
                            .contains("/fixture/unreachable.png")
                    );
                }

                let runtime = app.chat_runtime_mut(target).unwrap();
                let choice = runtime.begin_attachment_choice().unwrap();
                let task = app.handle_chat_ui(Action::Attached(
                    choice,
                    Ok(Some(vec!["/fixture/next.png".into()])),
                ));
                assert_eq!(
                    task.units(),
                    0,
                    "a third path check must refuse immediately"
                );
                assert!(
                    chat_runtime(&app, card)
                        .composer_note()
                        .unwrap()
                        .starts_with(CHOOSER_WORKERS_BUSY)
                );
                let paste = app
                    .chat_runtime_mut(target)
                    .unwrap()
                    .begin_clipboard_input()
                    .unwrap();
                let image =
                    clipboard_image::Image::try_from((b"fixture".to_vec(), "image/png".into()))
                        .unwrap();
                let task = app.handle_chat_ui(Action::PastedImage(paste, Ok(Some(image))));
                let mut output = iced::runtime::task::into_stream(task).unwrap();
                let Some(iced::runtime::Action::Output(cosmic::Action::App(
                    message @ Message::ChatUi(Action::ImageSaved(..)),
                ))) = output.next().await
                else {
                    panic!("a paste must reach image validation while both path workers are held");
                };
                drop(app.update(message));
                assert_eq!(chat_runtime(&app, card).attachment_inserts.count(), 0);
                release.send(()).unwrap();
            });
            drop(other_worker);
        }
    }

    /// With both path workers held, by checks that may have timed out, the
    /// chooser doesn't open for files that couldn't be taken.
    #[test]
    fn the_chooser_stays_closed_while_no_path_worker_is_free() {
        let _admission = attachment_draft::test_admission();
        let held = [CHOOSER_WORKERS_BUSY; 2].map(|busy| StagingLane::Paths.try_acquire(busy));
        assert!(held.iter().all(Result::is_ok));
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat_for_provider(&mut app, Provider::Claude, Some("held-chooser"));
        let target = chat_runtime(&app, card).target;
        Arc::make_mut(&mut app.chat_runtime_mut(target).unwrap().snapshot)
            .capabilities
            .attachments = true;

        let task = app.handle_chat_ui(Action::Attach(target));
        assert_eq!(task.units(), 0);
        let runtime = chat_runtime(&app, card);
        assert!(!runtime.choosing_attachments());
        assert_eq!(runtime.composer_note(), Some(CHOOSER_WORKERS_BUSY));

        drop(held);
        drop(app.handle_chat_ui(Action::Attach(target)));
        assert!(chat_runtime(&app, card).choosing_attachments());
    }

    /// An image read on this computer tells whoever waits for it that it goes
    /// on, and shows no share, since nothing is sent.
    #[test]
    fn staging_an_image_here_goes_on_without_a_share_to_show() {
        let _admission = attachment_draft::test_admission();
        chat::attachment_assets::with_test_image(|image| {
            let (worker, _lease) = attachment_draft::admit().unwrap();
            let (steps, mut updates) = watch::channel(StagingStep::default());
            let activity = StagingActivity(steps);
            activity.progress(0, 1);
            assert!(updates.borrow_and_update().extra > Duration::ZERO);
            activity.moved();
            assert!(updates.has_changed().unwrap());
            assert_eq!(updates.borrow_and_update().extra, Duration::ZERO);

            let mut attachments = Vec::new();
            stage_files(
                vec![(image.path.clone(), 0)],
                Provider::Claude,
                Box::new(|_, _| panic!("nothing is sent from this computer's window")),
                &worker,
                &activity,
                &mut attachments,
            )
            .unwrap();
            assert_eq!(attachments.len(), 1);
            assert_eq!(updates.borrow().extra, Duration::ZERO);
        });
    }

    #[test]
    fn busy_clipboard_workers_fall_back_to_the_native_text_read() {
        let _admission = attachment_draft::test_admission();
        let _workers = [
            StagingLane::Clipboard
                .try_acquire(CLIPBOARD_WORKERS_BUSY)
                .unwrap(),
            StagingLane::Clipboard
                .try_acquire(CLIPBOARD_WORKERS_BUSY)
                .unwrap(),
        ];
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat_for_provider(&mut app, Provider::Claude, Some("busy-clipboard"));
        let target = chat_runtime(&app, card).target;
        let runtime = app.chat_runtime_mut(target).unwrap();
        Arc::make_mut(&mut runtime.snapshot)
            .capabilities
            .attachments = true;
        let job = runtime.begin_clipboard_input().unwrap();
        drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Send))));
        assert!(
            chat_runtime(&app, card)
                .attachment_inserts
                .admission
                .has_pending_send()
        );
        let image =
            clipboard_image::Image::try_from((b"fixture".to_vec(), "image/png".into())).unwrap();
        let task = app.handle_chat_ui(Action::PastedImage(job, Ok(Some(image))));
        let message = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(async {
                let mut output = iced::runtime::task::into_stream(task).unwrap();
                let Some(iced::runtime::Action::Clipboard(
                    iced::runtime::clipboard::Action::Read { channel, .. },
                )) = output.next().await
                else {
                    panic!("paste must read text when image workers are occupied");
                };
                channel.send(Ok(Some("clipboard text".into()))).unwrap();
                let Some(iced::runtime::Action::Output(cosmic::Action::App(message))) =
                    output.next().await
                else {
                    panic!("the text callback must settle the paste");
                };
                message
            });
        drop(app.update(message));
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.composer.text(), "clipboard text");
        assert_eq!(runtime.attachment_inserts.count(), 0);
        assert!(runtime.attachments.is_empty());
        assert!(!runtime.attachment_inserts.admission.has_pending_send());
        assert!(runtime.commands.is_idle());
        assert_eq!(
            runtime.composer_note(),
            Some(PASTED_WITHOUT_IMAGES_SEND_AGAIN)
        );
    }

    /// What reached a device before an error stays attached, and the rest is
    /// kept with what stopped it. A drop here fails whole, since its
    /// files can all go in as paths.
    #[test]
    fn a_device_drop_keeps_the_files_sent_before_an_error() {
        let _admission = attachment_draft::test_admission();
        let directory = tempfile::tempdir().unwrap();
        let sent = directory.path().join("sent.txt");
        std::fs::write(&sent, "fixture").unwrap();
        let files: Vec<_> = [
            sent.clone(),
            directory.path().join("missing.png"),
            directory.path().join("later.txt"),
        ]
        .map(|path| (path, 7))
        .into();
        let (worker, _lease) = attachment_draft::admit().unwrap();
        let stage = |remote| {
            stage_drop(
                files.clone(),
                remote,
                Provider::Claude,
                Box::new(|_, _| {}),
                &worker,
                &StagingActivity(watch::channel(StagingStep::default()).0),
            )
        };
        let (attachments, stopped) = stage(true).unwrap();
        assert_eq!(attachments, [Attachment::file(&sent)]);
        let stopped = stopped.unwrap();
        assert_eq!(
            stopped.files,
            [
                directory.path().join("missing.png"),
                directory.path().join("later.txt"),
            ]
        );
        let left_out = stopped.left_out().unwrap();
        assert!(
            left_out.starts_with("Left out missing.png and later.txt: Cannot open image")
                && left_out.ends_with('.'),
            "{left_out}"
        );
        assert!(stage(false).is_err());
    }

    /// Files that may arrive if they are sent again wait beside the draft
    /// with the Send, also with one that waits for the last dictated words.
    /// Ones the device refused are named instead.
    #[test]
    fn a_waiting_send_does_not_go_without_the_files_a_drop_stopped_at() {
        use clipboard_image::StagingError::{Failed, Refused};
        for (case, error) in [
            Failed("The connection to fixture ended while the file was sent.".into()),
            Refused("fixture has no room for the file.".into()),
        ]
        .into_iter()
        .enumerate()
        {
            for dictated in [false, true] {
                a_drop_stopped_at(case, error.clone(), dictated);
            }
        }
    }

    fn a_drop_stopped_at(case: usize, error: clipboard_image::StagingError, dictated: bool) {
        let _admission = attachment_draft::test_admission();
        let directory = tempfile::tempdir().unwrap();
        let sent = directory.path().join("sent.txt");
        std::fs::write(&sent, "fixture").unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat_for_provider(
            &mut app,
            Provider::Claude,
            Some(&format!("drop-partly-sent-{case}")),
        );
        let target = chat_runtime(&app, card).target;
        Arc::make_mut(&mut app.chat_runtime_mut(target).unwrap().snapshot)
            .capabilities
            .attachments = true;
        if dictated {
            listen_in(&mut app, card, SESSION, "Read these", 10);
        } else {
            write(&mut app, card, "Read these");
        }
        let task = app.handle_attachment_drop(
            target,
            file_drop::Payload::new(
                "text/uri-list".into(),
                format!("{}\n", Url::from_file_path(&sent).unwrap()).into_bytes(),
            ),
            chat::attachable_size,
        );
        drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Send))));
        assert_eq!(
            chat_runtime(&app, card).has_deferred_dictation_send(),
            dictated
        );
        let answer = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(file_answer(task));
        let Message::ChatUi(Action::DropPrepared(job, provider, text, Ok(attachments))) = answer
        else {
            panic!("the file is staged");
        };
        let text = DropText {
            here: file_drop::Dropped::Items(Vec::new()).insertion(file_drop::Spelling::Plain),
            dropped: text.dropped.clone(),
            stopped: Some(Stopped {
                files: vec![directory.path().join("later.txt")],
                error: error.clone(),
            }),
            arrived: Vec::new(),
        };
        drop(app.update(Message::ChatUi(Action::DropPrepared(
            job,
            provider,
            Arc::new(text),
            Ok(attachments),
        ))));
        if dictated {
            hear(&mut app, stopped(SESSION));
        }
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.attachments, [Attachment::file(&sent)]);
        assert_eq!(runtime.composer.text(), "Read these ");
        assert!(!runtime.attachment_inserts.admission.has_pending_send());
        assert!(runtime.commands.is_idle());
        let unsent = runtime.attachment_inserts.unsent.as_ref();
        if resendable(&error) {
            let unsent = unsent.unwrap();
            assert_eq!(unsent.send, Some(PromptMode::Send));
            assert_eq!(
                unsent.caption(),
                format!("{error} The file wasn't sent, so neither was your message.")
            );
            assert_eq!(runtime.composer_note(), None, "the row says it once");
        } else {
            assert!(unsent.is_none());
            assert_eq!(
                runtime.composer_note(),
                Some(format!("Left out later.txt: {error} {SEND_AGAIN}").as_str())
            );
        }
    }

    /// Dropping a whole set again after part of it arrived sends the rest,
    /// and a file that has changed since.
    #[test]
    fn a_set_dropped_again_sends_a_device_only_what_it_is_missing() {
        let directory = tempfile::tempdir().unwrap();
        let [first, second] = ["first.txt", "second.txt"].map(|name| {
            let path = directory.path().join(name);
            std::fs::write(&path, name).unwrap();
            path
        });
        let on_device = [Attachment::file("/device/first.txt")];
        let _admission = attachment_draft::test_admission();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat_for_provider(&mut app, Provider::Claude, Some("dropped-again"));
        let target = chat_runtime(&app, card).target;
        let pending = &mut app.chat_runtime_mut(target).unwrap().attachment_inserts;
        pending.arrived = arrivals(vec![Sent::read(&first), Sent::read(&second)], &on_device);
        assert_eq!(pending.arrived.len(), 1, "the second file never arrived");
        let missing = |pending: &mut Pending, send| {
            pending.keep_unsent(
                vec![Source::Files(vec![second.clone()])],
                "Stopped.".into(),
                send,
            );
        };
        missing(pending, Some(PromptMode::Send));

        // The pane is replaced, and its draft goes on in another.
        let left = pending.left_unsent();
        pending.arrived.clear();
        pending.unsent = left;
        let has_first =
            |arrived: &[Sent]| Sent::read(&first).is_some_and(|file| arrived.contains(&file));
        assert!(has_first(&pending.arrived(&on_device)));

        let item = |path: &PathBuf| file_drop::Item::File(path.clone());
        assert!(!pending.take_over_unsent(&[item(&first)]));
        assert!(pending.unsent.is_some(), "the drop was without the second");
        assert!(
            pending.take_over_unsent(&[item(&first), item(&second)]),
            "a message waited for it"
        );
        assert!(pending.unsent.is_none(), "the second goes with this drop");
        missing(pending, None);
        assert!(!pending.take_over_unsent(&[item(&second)]));

        std::fs::write(&first, "changed since").unwrap();
        assert!(!has_first(&pending.arrived(&on_device)));
        assert!(pending.arrived(&[]).is_empty(), "taken off the message");
        assert!(pending.arrived.is_empty());
    }

    /// Text edited where an attachment was going gives up its place, not
    /// what was being sent.
    #[test]
    fn an_edit_at_the_insertion_point_keeps_what_was_being_sent() {
        let _admission = attachment_draft::test_admission();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat_for_provider(&mut app, Provider::Claude, Some("moved-insertion"));
        let target = chat_runtime(&app, card).target;
        let runtime = app.chat_runtime_mut(target).unwrap();
        let job = runtime.begin_attachment_insert();
        let id = job.id();
        let files = vec![PathBuf::from("/fixture/first.txt")];
        let pending = &mut runtime.attachment_inserts;
        pending.sources.insert(id, Source::Files(files));
        assert!(pending.keep_moved(&[id]));
        assert!(pending.sources.is_empty());
        assert_eq!(
            pending.unsent.as_ref().unwrap().caption(),
            format!("{} The file wasn't attached.", unsent::MOVED)
        );
    }

    /// A channel whose deletion fails leaves its chats as they were. Once the
    /// file a device didn't receive is discarded, or sent by a retry, nothing
    /// of it keeps the window from closing.
    #[test]
    fn a_failed_channel_deletion_leaves_one_copy_of_what_was_not_sent() {
        let _admission = attachment_draft::test_admission();
        let executor = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("notes.txt");
        std::fs::write(&file, "notes").unwrap();
        for retry in [false, true] {
            let (mut app, doomed, _survivor, card) =
                crate::app::channel_ui::tests::channel_with_a_conversation();
            let Some(CardKind::Chat(session)) = app.card_state(card).map(|state| &state.kind)
            else {
                panic!("the channel holds a chat");
            };
            let session = session.clone();
            let target = app.chat_ui.next_target(card);
            app.open_unconnected_chat(target, session);
            let runtime = app.chat_runtime_mut(target).unwrap();
            assert!(runtime.handle().is_none());
            Arc::make_mut(&mut runtime.snapshot)
                .capabilities
                .attachments = true;
            runtime.attachment_inserts.keep_unsent(
                vec![Source::Files(vec![file.clone()])],
                "Stopped.".into(),
                None,
            );

            drop(app.delete_channel(doomed));
            let operation = app.channel_ui.close_operation(doomed);
            drop(app.update(Message::ChannelUi(
                crate::app::channel_ui::Action::SessionsClosed(
                    doomed,
                    operation,
                    Err("The daemon did not answer".into()),
                ),
            )));
            assert!(app.window_close_transient_blocker().is_some());

            if retry {
                let sent = app.update(Message::ChatUi(Action::RetryUnsentAttachments(target)));
                let answer = executor.block_on(file_answer(sent));
                drop(app.update(answer));
                assert_eq!(chat_runtime(&app, card).attachments.len(), 1);
            } else {
                drop(app.update(Message::ChatUi(Action::DiscardUnsentAttachments(target))));
            }
            assert!(!chat_runtime(&app, card).attachment_inserts.owes_device());
            assert_eq!(app.window_close_transient_blocker(), None, "retry {retry}");
        }
    }

    /// A pane replaced while a device was being sent a file leaves the file for
    /// the next one to offer, as it leaves the text.
    #[test]
    fn a_replaced_pane_leaves_what_was_being_sent() {
        let _admission = attachment_draft::test_admission();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat_for_provider(&mut app, Provider::Claude, Some("replaced-pane"));
        let target = chat_runtime(&app, card).target;
        let runtime = app.chat_runtime_mut(target).unwrap();
        let id = runtime.begin_attachment_insert().id();
        let files = vec![PathBuf::from("/fixture/first.txt")];
        let pending = &mut runtime.attachment_inserts;
        pending.sources.insert(id, Source::Files(files));
        app.stash_unsent_chat(card);
        assert_eq!(
            app.chat_ui.unsent_attachments[&card].caption(),
            format!("{} The file wasn't attached.", unsent::REOPENED)
        );
    }

    /// A chat that reconnects gets a new target with its draft in place. What a
    /// device was being sent for it can't arrive any more, and is offered again.
    #[test]
    fn a_reconnected_chat_keeps_what_was_being_sent() {
        let _admission = attachment_draft::test_admission();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat_for_provider(&mut app, Provider::Claude, Some("reconnected"));
        let old = chat_runtime(&app, card).target;
        let target = Target {
            generation: old.generation.wrapping_add(1),
            ..old
        };
        let runtime = app.chat_runtime_mut(old).unwrap();
        let id = runtime.begin_attachment_insert().id();
        let files = vec![PathBuf::from("/fixture/first.txt")];
        let pending = &mut runtime.attachment_inserts;
        pending.sources.insert(id, Source::Files(files));
        assert!(
            runtime.has_unsent_words_or_attachments(),
            "what is on its way is part of the draft"
        );
        runtime.retarget(target);
        let pending = &runtime.attachment_inserts;
        assert_eq!(pending.count(), 0);
        assert!(pending.sources.is_empty());
        assert_eq!(
            pending.unsent.as_ref().unwrap().caption(),
            format!("{} The file wasn't attached.", unsent::REOPENED)
        );
    }

    /// A Send that still waited for the last dictated words as the chat
    /// reconnected goes with what a device is sent again.
    #[test]
    fn a_reconnected_chat_keeps_a_dictated_send_with_what_was_being_sent() {
        let _admission = attachment_draft::test_admission();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat_for_provider(&mut app, Provider::Claude, Some("reconnected"));
        let old = listen_in(&mut app, card, SESSION, "Read this", 9);
        let runtime = app.chat_runtime_mut(old).unwrap();
        let id = runtime.begin_attachment_insert().id();
        let files = vec![PathBuf::from("/fixture/first.txt")];
        let pending = &mut runtime.attachment_inserts;
        pending.sources.insert(id, Source::Files(files));
        drop(app.update(Message::ChatUi(Action::Submit(old, PromptMode::Send))));
        assert!(chat_runtime(&app, card).has_deferred_dictation_send());

        let target = app.chat_ui.next_target(card);
        app.chat_runtime_mut(old).unwrap().retarget(target);
        hear(&mut app, stopped(SESSION));
        let runtime = chat_runtime(&app, card);
        assert!(runtime.commands.is_idle(), "nothing goes without the file");
        assert_eq!(runtime.composer.text(), "Read this");
        assert_eq!(runtime.composer_note(), None, "the row says it once");
        let unsent = runtime.attachment_inserts.unsent.as_ref().unwrap();
        assert_eq!(unsent.send, Some(PromptMode::Send));
        assert_eq!(
            unsent.caption(),
            format!(
                "{} The file wasn't sent, so neither was your message.",
                unsent::REOPENED
            )
        );
    }

    /// Nothing in the composer is there to send again yet, but what is on its
    /// way will be.
    #[test]
    fn a_send_stopped_before_its_attachments_land_is_told_of_until_they_have() {
        let _admission = attachment_draft::test_admission();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat_for_provider(&mut app, Provider::Claude, Some("drop-refused"));
        let target = chat_runtime(&app, card).target;
        let (worker, lease) = attachment_draft::admit_drop().unwrap();
        let runtime = app.chat_runtime_mut(target).unwrap();
        Arc::make_mut(&mut runtime.snapshot)
            .capabilities
            .attachments = true;
        let loading = runtime.begin_dropped_attachments(worker, lease);
        drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Send))));
        let runtime = app.chat_runtime_mut(target).unwrap();
        assert!(runtime.attachment_inserts.admission.has_pending_send());

        runtime.note_drop("Left out third.txt.".into(), true, false, None);
        runtime.settle_composer_note();
        let note = format!("Left out third.txt. {SEND_AGAIN}");
        assert_eq!(runtime.composer_note(), Some(note.as_str()));
        assert!(!runtime.attachment_inserts.admission.has_pending_send());

        let _ = runtime.settle_attachment_insert(
            draft_input::Receipt::Files(loading.input),
            "",
            vec![Attachment::file("/fixture/first.txt")],
            CarriedImages::default(),
        );
        assert_eq!(runtime.attachments.len(), 1);
        assert_eq!(runtime.composer_note(), Some(note.as_str()));
    }

    /// Sent again while the first files are still on their way, the message
    /// waits for them once more, so nothing goes on asking for that.
    #[test]
    fn sending_again_before_the_attachments_land_ends_the_request_to() {
        let _admission = attachment_draft::test_admission();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat_for_provider(&mut app, Provider::Claude, Some("sent-again"));
        let target = chat_runtime(&app, card).target;
        let (worker, lease) = attachment_draft::admit_drop().unwrap();
        let runtime = app.chat_runtime_mut(target).unwrap();
        Arc::make_mut(&mut runtime.snapshot)
            .capabilities
            .attachments = true;
        let _loading = runtime.begin_dropped_attachments(worker, lease);
        drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Send))));
        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.note_drop("Left out third.txt.".into(), true, false, None);
        runtime.settle_composer_note();
        let note = format!("Left out third.txt. {SEND_AGAIN}");
        assert_eq!(runtime.composer_note(), Some(note.as_str()));
        assert!(!runtime.attachment_inserts.admission.has_pending_send());

        drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Send))));
        let runtime = chat_runtime(&app, card);
        assert!(runtime.attachment_inserts.admission.has_pending_send());
        assert_eq!(runtime.composer_note(), None);
    }

    #[test]
    fn a_failed_drop_worker_keeps_paths_and_urls_in_the_draft() {
        let _admission = attachment_draft::test_admission();
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join("missing.png");
        for (panic, error) in [
            (true, "Could not load the attachments"),
            (false, "Cannot open image"),
        ] {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let card =
                live_chat_for_provider(&mut app, Provider::Claude, Some("drop-worker-failed"));
            let target = chat_runtime(&app, card).target;
            Arc::make_mut(&mut app.chat_runtime_mut(target).unwrap().snapshot)
                .capabilities
                .attachments = true;
            write(&mut app, card, "read ");
            let task = app.handle_attachment_drop(
                target,
                file_drop::Payload::new(
                    "text/uri-list".into(),
                    format!(
                        "{}\nhttps://example.invalid/source\n",
                        Url::from_file_path(&missing).unwrap()
                    )
                    .into_bytes(),
                ),
                move |_| {
                    assert!(!panic, "fixture staging worker failed");
                    Some(1)
                },
            );
            drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Send))));
            assert!(
                chat_runtime(&app, card)
                    .attachment_inserts
                    .admission
                    .has_pending_send()
            );
            let message = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
                .unwrap()
                .block_on(file_answer(task));
            drop(app.update(message));
            let runtime = chat_runtime(&app, card);
            assert_eq!(
                runtime.composer.text(),
                format!("read {} https://example.invalid/source ", missing.display())
            );
            assert_eq!(runtime.error, None);
            assert!(runtime.attachments.is_empty());
            assert!(runtime.commands.is_idle());
            assert!(!runtime.attachment_inserts.admission.has_pending_send());
            let note = runtime.composer_note().unwrap();
            assert!(note.contains(error), "{note}");
            assert!(note.ends_with(" Send it again when ready."), "{note}");
        }
    }

    /// Neither the agent beginning its next turn nor writing on takes away why
    /// a picture isn't in the draft, whether or not a message waited for it.
    #[test]
    fn why_a_picture_was_not_saved_outlasts_the_turn_and_writing_on() {
        let _admission = attachment_draft::test_admission();
        for sent in [true, false] {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let card = live_chat_for_provider(&mut app, Provider::Claude, Some("picture-failed"));
            let target = chat_runtime(&app, card).target;
            let handle = chat_runtime(&app, card).handle().unwrap().clone();
            publish(&mut app, target, &handle, |snapshot| {
                snapshot.busy = true;
                snapshot.capabilities.attachments = true;
            });
            write(&mut app, card, "Look at this");
            let job = app.chat_runtime_mut(target).unwrap().begin_image_paste();
            if sent {
                drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Send))));
            }
            assert_eq!(
                chat_runtime(&app, card)
                    .attachment_inserts
                    .admission
                    .has_pending_send(),
                sent
            );
            drop(app.update(Message::ChatUi(Action::ImageSaved(
                job,
                Err(clipboard_image::StagingError::Failed(
                    "Cannot save the pasted image".into(),
                )),
            ))));
            let note = if sent {
                "Cannot save the pasted image. Send it again when ready."
            } else {
                "Cannot save the pasted image."
            };
            assert_eq!(chat_runtime(&app, card).composer_note(), Some(note));

            publish(&mut app, target, &handle, |snapshot| {
                snapshot.turn_generation += 1;
            });
            let runtime = chat_runtime(&app, card);
            assert_eq!(runtime.composer_note(), Some(note));
            assert_eq!(runtime.error, None);
            assert_eq!(runtime.composer.text().trim_end(), "Look at this");

            write(&mut app, card, " and the logs");
            assert_eq!(chat_runtime(&app, card).composer_note(), Some(note));
            drop(app.update(Message::ChatUi(Action::DismissComposerNote(target))));
            assert_eq!(chat_runtime(&app, card).composer_note(), None);
        }
    }

    /// Pasting again answers a picture that couldn't be saved, or took too
    /// long. One that was already loading beside it doesn't.
    #[test]
    fn a_later_paste_that_lands_ends_what_was_said_of_a_failed_one() {
        use clipboard_image::StagingError::{Failed, TimedOut};
        for (error, note) in [
            (
                Failed("Cannot save the pasted image.".into()),
                "Cannot save the pasted image.",
            ),
            (
                TimedOut("Timed out while saving the pasted image. Try pasting it again.".into()),
                "Timed out while saving the pasted image. Try pasting it again.",
            ),
        ] {
            a_later_paste_that_lands_ends(error, note);
        }
    }

    fn a_later_paste_that_lands_ends(error: clipboard_image::StagingError, note: &str) {
        let _admission = attachment_draft::test_admission();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat_for_provider(&mut app, Provider::Claude, Some("picture-again"));
        let target = chat_runtime(&app, card).target;
        let handle = chat_runtime(&app, card).handle().unwrap().clone();
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.capabilities.attachments = true;
        });
        let paste = |app: &mut Cagents| app.chat_runtime_mut(target).unwrap().begin_image_paste();
        let saved = |app: &mut Cagents, job, result| {
            drop(app.update(Message::ChatUi(Action::ImageSaved(job, result))));
        };
        let beside = paste(&mut app);
        let failed = paste(&mut app);
        saved(&mut app, failed, Err(error));
        let note = Some(note);
        assert_eq!(chat_runtime(&app, card).composer_note(), note);

        saved(
            &mut app,
            beside,
            Ok(Attachment::file("/fixture/beside.png")),
        );
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.attachments.len(), 1);
        assert_eq!(runtime.composer_note(), note);

        let again = paste(&mut app);
        assert_eq!(chat_runtime(&app, card).composer_note(), note);
        saved(&mut app, again, Ok(Attachment::file("/fixture/again.png")));
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.attachments.len(), 2);
        assert_eq!(runtime.composer_note(), None);
    }

    #[test]
    fn a_stalled_drop_keeps_paths_and_releases_the_draft_before_the_worker_returns() {
        let _admission = attachment_draft::test_admission();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat_for_provider(&mut app, Provider::Claude, Some("drop-timeout"));
        let target = chat_runtime(&app, card).target;
        Arc::make_mut(&mut app.chat_runtime_mut(target).unwrap().snapshot)
            .capabilities
            .attachments = true;
        write(&mut app, card, "read ");
        let (entered, started) = tokio::sync::oneshot::channel();
        let (release, resume) = std::sync::mpsc::channel();
        let mut entered = Some(entered);
        let task = app.handle_attachment_drop(
            target,
            file_drop::Payload::new(
                "text/uri-list".into(),
                b"file:///fixture/stalled.png\nhttps://example.invalid/source\n".to_vec(),
            ),
            move |_| {
                entered.take().unwrap().send(()).unwrap();
                let _ = resume.recv_timeout(Duration::from_secs(5));
                Some(1)
            },
        );
        let other_worker = StagingLane::Paths
            .try_acquire(CHOOSER_WORKERS_BUSY)
            .unwrap();
        drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Send))));
        assert!(
            chat_runtime(&app, card)
                .attachment_inserts
                .admission
                .has_pending_send()
        );

        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(async {
                let completion = file_answer(task);
                tokio::pin!(completion);
                tokio::select! {
                    biased;
                    _ = &mut completion => panic!("the drop finished before its deadline"),
                    result = started => result.unwrap(),
                }
                tokio::select! {
                    biased;
                    _ = &mut completion => panic!("the drop finished while metadata was blocked"),
                    _ = tokio::task::yield_now() => {}
                }
                tokio::time::pause();
                tokio::time::advance(staging_idle_timeout() + Duration::from_secs(1)).await;
                let message = tokio::time::timeout(Duration::from_secs(2), completion)
                    .await
                    .unwrap();
                drop(app.update(message));

                let runtime = chat_runtime(&app, card);
                assert_eq!(
                    runtime.composer.text(),
                    "read /fixture/stalled.png https://example.invalid/source "
                );
                assert!(runtime.attachments.is_empty());
                assert_eq!(runtime.attachment_inserts.count(), 0);
                assert!(!runtime.attachment_inserts.admission.has_pending_send());
                assert!(runtime.commands.is_idle());
                assert!(runtime.error.is_none());
                assert!(
                    runtime
                        .composer_note()
                        .unwrap()
                        .contains("/fixture/stalled.png")
                );
                assert!(
                    StagingLane::Paths
                        .try_acquire(CHOOSER_WORKERS_BUSY)
                        .is_err()
                );
                assert!(
                    app.chat_runtime_mut(target)
                        .unwrap()
                        .begin_clipboard_input()
                        .is_some()
                );
                write(&mut app, card, "keep editing");
                assert_eq!(chat_runtime(&app, card).composer_note(), Some(SEND_AGAIN));
                release.send(()).unwrap();
            });
        drop(other_worker);
    }

    #[test]
    fn a_directory_uri_is_text_with_or_without_an_available_attachment_worker() {
        let _admission = attachment_draft::test_admission();
        // A directory can even have an image extension.
        let folder = "file:///fixture/folder.png/";
        for busy in [false, true] {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let card = draft_chat_for_provider(&mut app, Provider::Claude);
            let target = chat_runtime(&app, card).target;
            if busy {
                let runtime = app.chat_runtime_mut(target).unwrap();
                runtime.begin_attachment_insert();
                runtime.begin_attachment_insert();
            }
            drop(app.handle_attachment_drop(
                target,
                file_drop::Payload::new("text/uri-list".into(), folder.as_bytes().to_vec()),
                |_| panic!("a directory URI needs no metadata"),
            ));
            let runtime = chat_runtime(&app, card);
            assert_eq!(runtime.composer.text(), "/fixture/folder.png/ ");
            assert_eq!(runtime.attachment_inserts.count(), if busy { 2 } else { 0 });
            assert_eq!(runtime.composer_note(), None);
            assert!(runtime.attachments.is_empty());
        }
    }

    #[test]
    fn delayed_drop_metadata_leaves_the_composer_responsive_and_preserves_send_or_cancel() {
        let _admission = attachment_draft::test_admission();
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("notes.txt");
        std::fs::write(&file, "fixture notes").unwrap();
        let folder = temp.path().join("folder");
        std::fs::create_dir(&folder).unwrap();
        let url = "https://example.invalid/source";
        let payload = format!(
            "{}\n{}\n{url}\n",
            Url::from_file_path(&file).unwrap(),
            Url::from_file_path(&folder).unwrap(),
        );

        let executor = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        for cancel in [false, true] {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let card = live_chat_for_provider(&mut app, Provider::Claude, Some("drop-metadata"));
            let target = chat_runtime(&app, card).target;
            Arc::make_mut(&mut app.chat_runtime_mut(target).unwrap().snapshot)
                .capabilities
                .attachments = true;
            write(&mut app, card, "read these notes ");

            let (entered, metadata_entered) = tokio::sync::oneshot::channel();
            let (release, metadata_release) = std::sync::mpsc::channel();
            let reducer = std::thread::current().id();
            let mut entered = Some(entered);
            let task = app.handle_attachment_drop(
                target,
                file_drop::Payload::new("text/uri-list".into(), payload.as_bytes().to_vec()),
                move |path| {
                    assert_ne!(
                        std::thread::current().id(),
                        reducer,
                        "metadata ran in the window update"
                    );
                    if let Some(entered) = entered.take() {
                        entered.send(()).unwrap();
                        metadata_release
                            .recv_timeout(Duration::from_secs(5))
                            .unwrap();
                    }
                    chat::attachable_size(path)
                },
            );
            assert_eq!(chat_runtime(&app, card).attachment_inserts.count(), 1);

            executor.block_on(async {
                let prepared = file_answer(task);
                tokio::pin!(prepared);
                tokio::select! {
                    result = tokio::time::timeout(Duration::from_secs(5), metadata_entered) => {
                        result.unwrap().unwrap();
                    }
                    _ = &mut prepared => panic!("the drop finished before metadata was released"),
                }
                assert_eq!(
                    chat_runtime(&app, card).composer.text(),
                    "read these notes "
                );
                drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Send))));
                let runtime = app.chat_runtime_mut(target).unwrap();
                assert!(runtime.attachment_inserts.admission.has_pending_send());
                assert!(runtime.commands.is_idle());
                if cancel {
                    runtime.replace_draft(text_editor::Content::with_text("replacement"));
                }
                release.send(()).unwrap();
                let message = tokio::time::timeout(Duration::from_secs(5), prepared)
                    .await
                    .unwrap();
                let duplicate = match &message {
                    Message::ChatUi(action) => action.clone(),
                    _ => unreachable!(),
                };
                drop(app.update(message));
                drop(app.update(Message::ChatUi(duplicate)));
            });
            let runtime = chat_runtime(&app, card);
            assert_eq!(runtime.attachment_inserts.count(), 0);
            assert!(!runtime.attachment_inserts.admission.has_pending_send());
            if cancel {
                assert!(runtime.commands.is_idle());
                assert!(runtime.attachments.is_empty());
                assert_eq!(runtime.composer.text(), "replacement");
                assert_eq!(runtime.composer_note(), Some(SEND_AGAIN));
            } else {
                let pending = runtime.commands.in_flight().expect("Send resumed");
                let prompt = &pending.outgoing.as_ref().unwrap().prompt;
                assert_eq!(prompt.attachments, [Attachment::file(&file)]);
                assert_eq!(
                    prompt.text(),
                    format!("read these notes {} {url}", folder.display())
                );
                assert!(runtime.followups.is_empty());
            }
        }
    }

    #[test]
    fn two_blocked_drops_leave_preview_workers_free_and_release_draft_slots_on_cancel() {
        let _admission = attachment_draft::test_admission();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat_for_provider(&mut app, Provider::Claude, Some("blocked-drop"));
        let target = chat_runtime(&app, card).target;
        Arc::make_mut(&mut app.chat_runtime_mut(target).unwrap().snapshot)
            .capabilities
            .attachments = true;
        let payload = |path: &str| {
            file_drop::Payload::new(
                "text/uri-list".into(),
                format!("file://{path}\n").into_bytes(),
            )
        };
        let blocked = |app: &mut Cagents, path| {
            let (entered, started) = tokio::sync::oneshot::channel();
            let (release, resume) = std::sync::mpsc::channel();
            let mut entered = Some(entered);
            let task = app.handle_attachment_drop(target, payload(path), move |_| {
                entered.take().unwrap().send(()).unwrap();
                resume.recv_timeout(Duration::from_secs(10)).unwrap();
                None
            });
            (task, started, release)
        };
        let (first, first_started, release_first) = blocked(&mut app, "/fixture/first.png");
        let (second, second_started, release_second) = blocked(&mut app, "/fixture/second.png");

        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(async {
                tokio::time::timeout(Duration::from_secs(5), async {
                    let first = file_answer(first);
                    let second = file_answer(second);
                    tokio::pin!(first, second);
                    tokio::select! {
                        _ = async { first_started.await.unwrap(); second_started.await.unwrap(); } => {}
                        _ = &mut first => panic!("the first drop finished while blocked"),
                        _ = &mut second => panic!("the second drop finished while blocked"),
                    }

                    assert!(images::run_worker(|| true).await.unwrap());
                    let runtime = app.chat_runtime_mut(target).unwrap();
                    runtime.replace_draft(text_editor::Content::with_text("replacement "));
                    runtime.composer.perform(text_editor::Action::Move(
                        text_editor::Motion::DocumentEnd,
                    ));
                    assert_eq!(runtime.attachment_inserts.count(), 0);
                    let first_permit = attachment_draft::admit().unwrap();
                    let second_permit = attachment_draft::admit().unwrap();
                    drop((first_permit, second_permit));

                    // Cancel frees draft admission but can't interrupt a blocking
                    // syscall. Preserve the new drop as text if both checks remain stuck.
                    let next = app.handle_attachment_drop(
                        target,
                        payload("/fixture/next.png"),
                        |_| panic!("a third file check exceeded the worker limit"),
                    );
                    drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Send))));
                    drop(app.update(file_answer(next).await));
                    assert_eq!(
                        chat_runtime(&app, card).composer_note(),
                        Some("Earlier file checks haven't finished and may be stuck. Inserted the dropped paths as text. Send it again when ready.")
                    );

                    release_first.send(()).unwrap();
                    release_second.send(()).unwrap();
                    drop(app.update(first.await));
                    drop(app.update(second.await));
                    let runtime = chat_runtime(&app, card);
                    assert_eq!(runtime.composer.text(), "replacement /fixture/next.png ");
                    assert!(runtime.attachments.is_empty());
                })
                .await
                .expect("blocked drop checks must leave preview work and cancellation responsive");
            });
    }
}
