use std::collections::HashMap;

use cagents_ui_composer::admission::{self, Admission, Cleanup, InputId, Mutation};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};

use super::*;
use std::borrow::Cow;

use crate::app::device_refusals::{computer_name, elsewhere_notice};
use crate::device::DeviceKey;

const SEND_AGAIN: &str = "Your message is kept. Send it again when it is ready.";
const ATTACHMENT_WORKERS_BUSY: &str =
    "Two attachments are already loading. Wait for them before attaching more.";
const PASTED_WITHOUT_IMAGES: &str =
    "Two attachments are already loading. Pasted the text without its images.";
const PASTED_WITHOUT_IMAGES_SEND_AGAIN: &str =
    "Pasted text without its images. Send stopped. Send it again when ready.";
const COPIED_IMAGES_UNAVAILABLE: &str =
    "Pasted the text without its images. The image attachments could not be checked.";
const CHOOSER_WORKERS_BUSY: &str =
    "Earlier file checks are still running. Try attaching again when they finish.";
const CLIPBOARD_WORKERS_BUSY: &str =
    "Earlier image pastes are still loading. Try pasting again when they finish.";
const CLIPBOARD_IMAGE_SKIPPED: &str =
    "Pasted the text without its image. Try pasting the image again once earlier pastes finish.";
const DROP_WORKERS_BUSY: &str =
    "Earlier file checks are still running. Inserted the dropped paths as text.";
const PASTED_WITHOUT_REFUSED_IMAGE: &str =
    "Pasted the text without its image. This provider does not accept images.";
const PASTED_WITHOUT_REFUSED_IMAGE_SEND_AGAIN: &str = "Pasted the text without its image: this provider does not accept images. Send stopped. Send it again when ready.";
const CHOSEN_WITHOUT_IMAGES: &str =
    "Left out the chosen images: this provider does not accept images.";
const IMAGES_REFUSED_WHILE_LOADING: &str =
    "This provider does not accept images. Attach the other files again without them.";
const DROPPED_IMAGES_REFUSED_WHILE_LOADING: &str =
    "This provider does not accept images. Drop the other files again without them.";
const DROPPED_IMAGES_AS_TEXT: &str =
    "This provider does not accept images. Inserted the dropped images' paths as text.";

/// Why a clipboard image was not attached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageRefusal {
    /// The chat's current model takes no attachments.
    Model,
    /// The provider takes files but refuses images.
    Provider,
    /// The chat already holds as many attachments as its provider takes.
    Limit,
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
            Self::Provider => PROVIDER_REFUSES_IMAGES.into(),
            Self::Limit => "This chat has reached its attachment limit.".into(),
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
            Self::Provider => Some(LeftOut::fixed(
                PASTED_WITHOUT_REFUSED_IMAGE,
                PASTED_WITHOUT_REFUSED_IMAGE_SEND_AGAIN,
            )),
            Self::Elsewhere(device) => Some(LeftOut::elsewhere("its image", device)),
            Self::Model | Self::Limit => None,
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
            "Pasted the text without {images}: this window can't attach images to a conversation on {on} yet."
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

/// Copied images and any size their owning backend could attest, in paste
/// order. Unknown sizes are still checked by the provider at send time.
#[derive(Clone, Debug, Default)]
pub struct CarriedImages {
    images: Vec<Attachment>,
    sizes: Vec<Option<u64>>,
}

impl CarriedImages {
    fn read_on_device(images: Vec<Attachment>) -> Result<Self, String> {
        Self::read(
            images,
            crate::device::is_remote(),
            crate::device_service::request,
        )
    }

    pub(super) fn read(
        images: Vec<Attachment>,
        remote: bool,
        request: impl FnOnce(
            crate::device_service::Operation,
        ) -> Result<crate::device_service::Reply, String>,
    ) -> Result<Self, String> {
        use crate::device_service::{Operation, Reply};

        let references: Vec<_> = images
            .iter()
            .filter_map(|image| image.reference.clone())
            .collect();
        let sizes = if references.len() != images.len() {
            Vec::new()
        } else if remote {
            match request(Operation::ImageAssetSizes(references))? {
                Reply::ImageAssetSizes(sizes) if sizes.len() == images.len() => sizes,
                _ => return Err("The device did not return the requested image sizes.".into()),
            }
        } else {
            chat::attachment_assets::sizes(&references)?
        };
        Ok(Self { images, sizes })
    }

    pub(super) fn partition(
        self,
        max_bytes: u64,
        include: impl Fn(&Attachment) -> bool,
    ) -> (Vec<Attachment>, Vec<Attachment>) {
        let (fits, too_large): (Vec<_>, Vec<_>) = self
            .images
            .into_iter()
            .zip(self.sizes.into_iter().chain(std::iter::repeat(None)))
            .filter(|(image, _)| include(image))
            .partition(|(_, size)| size.is_none_or(|bytes| bytes <= max_bytes));
        let attachments = |images: Vec<_>| images.into_iter().map(|(image, _)| image).collect();
        (attachments(fits), attachments(too_large))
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
}

impl Pending {
    pub(super) fn new(target: Target) -> Self {
        Self {
            admission: Admission::new(target.into()),
            transfers: AttachmentTransfers::default(),
        }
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

    pub(super) fn mutate_attachment_draft(&mut self, mutation: Mutation<'_>) {
        let measured_edit = matches!(&mutation, Mutation::Text(_));
        let cleanup = self
            .attachment_inserts
            .admission
            .mutate(mutation, attachment_draft::mapped);
        if measured_edit && !cleanup.cancelled.is_empty() && cleanup.retry.is_none() {
            self.note_attempt(
                "The image insertion point changed while loading. Attach the image again at the new caret.",
            );
        }
        self.cleanup_attachment_input(cleanup);
    }

    pub(super) fn cleanup_attachment_input(&mut self, cleanup: Cleanup) {
        self.attachment_inserts.forget(&cleanup);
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
/// can't open it there. A pane `elsewhere`, on another device than the
/// window's primary, named as the window calls it, attaches nothing, so its
/// files are left out, by name, and its text and links go in.
fn drop_insertion(dropped: &file_drop::Dropped, elsewhere: Option<&str>) -> file_drop::Insertion {
    use file_drop::Spelling;
    if let Some(on) = elsewhere {
        dropped.insertion_elsewhere(
            Spelling::Plain,
            format!("this window can't attach files to a conversation on {on} yet."),
        )
    } else if crate::device::is_remote() {
        dropped.insertion_elsewhere(
            Spelling::Plain,
            "this conversation runs on another computer, so only files it can attach reach it.",
        )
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
}

/// A drop that inserts `insertion` wherever its pane is.
#[cfg(test)]
impl From<file_drop::Insertion> for DropText {
    fn from(insertion: file_drop::Insertion) -> Self {
        Self {
            dropped: file_drop::Dropped::Text(insertion.text.clone()),
            here: insertion,
        }
    }
}

/// What the composer says of a drop that left entries out or inserted
/// them as text.
fn drop_note(
    insertion: &file_drop::Insertion,
    images_refused: bool,
    busy: Option<&str>,
) -> Option<String> {
    let images = images_refused.then(|| {
        // A device window leaves this computer's paths out; the insertion
        // says so.
        if crate::device::is_remote() {
            PROVIDER_REFUSES_IMAGES
        } else {
            DROPPED_IMAGES_AS_TEXT
        }
    });
    let notes: Vec<String> = [
        insertion.refusal(),
        images.map(str::to_owned),
        busy.map(str::to_owned),
    ]
    .into_iter()
    .flatten()
    .collect();
    (!notes.is_empty()).then(|| notes.join(" "))
}

fn stage_files(
    files: Vec<(PathBuf, u64)>,
    provider: Provider,
    progress: StagingProgress,
    worker: &attachment_draft::Ticket,
    activity: &StagingActivity,
) -> Result<Vec<Attachment>, clipboard_image::StagingError> {
    // Each file reports its own transfer; show the total over the whole batch.
    let chosen = files
        .iter()
        .map(|(_, size)| *size)
        .fold(0, u64::saturating_add);
    let max_bytes = chat::AttachmentRules::for_provider(provider).max_image_bytes;
    let mut done = 0u64;
    files
        .into_iter()
        .map(|(path, _)| {
            activity.file(&path);
            let mut file_total = 0;
            let attachment = clipboard_image::stage_file_active(
                path,
                max_bytes,
                provider,
                &mut |received, total| {
                    activity.progress();
                    file_total = total;
                    progress(
                        done.saturating_add(received),
                        chosen.max(done.saturating_add(total)),
                    );
                },
                worker,
            )?;
            done = done.saturating_add(file_total);
            Ok(attachment)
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

struct StagingActivity(watch::Sender<Option<PathBuf>>);

impl StagingActivity {
    fn file(&self, path: &Path) {
        self.0.send_replace(Some(path.to_owned()));
    }

    fn progress(&self) {
        self.0.send_modify(|_| {});
    }
}

fn staging_idle_timeout() -> Duration {
    if crate::device::is_remote() {
        // The first request can spend 30 seconds on the SSH handshake and
        // another I/O budget authenticating before its own deadline starts.
        crate::control::DEVICE_OPERATION_DEADLINE
            + Duration::from_secs(35)
            + crate::control::io_timeout()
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
    let (activity, mut updates) = watch::channel(None);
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
                    let path = updates.borrow();
                    let message = path.as_ref().map_or_else(
                        || timeout_message.to_owned(),
                        |path| format!("Timed out while attaching {}. Check that the file is reachable and try again.", path.display()),
                    );
                    return Err(clipboard_image::StagingError::TimedOut(message));
                }
            }
        }
    }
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

    pub(super) fn begin_clipboard_input(&mut self) -> Option<Work<draft_input::Clipboard>> {
        let (worker, lease) = attachment_draft::admit()?;
        let started = self
            .attachment_inserts
            .admission
            .paste(self.composer.selection_span(), lease);
        self.cleanup_attachment_input(draft_input::Cleanup {
            cancelled: Vec::new(),
            retry: started.retry,
        });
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
        self.cleanup_attachment_input(draft_input::Cleanup {
            cancelled: Vec::new(),
            retry: started.retry,
        });
        started.ticket
    }

    pub(super) fn begin_attachment_choice(&mut self) -> Option<Work<draft_input::Chooser>> {
        let (worker, lease) = self.acquire_attachment_worker()?;
        let started = self
            .attachment_inserts
            .admission
            .open_chooser(self.composer.selection_span(), lease)?;
        self.cleanup_attachment_input(draft_input::Cleanup {
            cancelled: Vec::new(),
            retry: started.retry,
        });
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
        self.cleanup_attachment_input(draft_input::Cleanup {
            cancelled: Vec::new(),
            retry: started.retry,
        });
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
        self.attachment_inserts.transfers.settle(id, pending);
        match settled {
            draft_input::Settled::Applied { cleanup, ready } => {
                self.cleanup_attachment_input(cleanup);
                ready
            }
            _ => None,
        }
    }

    fn apply_attachment_insert(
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
        let mut insertion = text.to_owned();
        if !attachments.is_empty()
            && self
                .composer
                .line(caret.position.line)
                .and_then(|line| line.text.get(..caret.position.column).map(str::to_owned))
                .is_some_and(|left| left.chars().next_back().is_some_and(|c| !c.is_whitespace()))
        {
            insertion.push(' ');
        }
        for attachment in &attachments {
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
                self.dictation_edited(&change);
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
        self.end_history_walk();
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
        let Some(percent) = self.attachment_inserts.transfers.percent() else {
            return Some("Pasting…".into());
        };
        let device = crate::device::selected().map_or("the device", |device| device.name.as_str());
        Some(if self.attachment_inserts.admission.has_pending_send() {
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
            clipboard_image::StagingError::TimedOut(notice) => {
                // A successful retry clears the timeout. A Send stopped by
                // it still needs a new, explicit Submit.
                let note =
                    if self.update_standing_note(composer_note::Standing::SendAgain, SEND_AGAIN) {
                        format!("{notice} Send it again when ready.")
                    } else {
                        notice
                    };
                self.note_attempt(note);
            }
            clipboard_image::StagingError::Refused(notice) => {
                if self.update_standing_note(
                    composer_note::Standing::SendAgain,
                    format!("{notice} Send it again when ready."),
                ) {
                    self.drop_attempt_note();
                } else {
                    self.note_attempt(notice);
                }
            }
            clipboard_image::StagingError::Failed(error) => {
                // The failure card now says what went wrong; an earlier
                // refusal would read as a second, unrelated problem.
                self.drop_attempt_note();
                self.error = Some(error);
            }
        }
    }

    fn fail_attachment_insert(
        &mut self,
        receipt: draft_input::Receipt,
        error: clipboard_image::StagingError,
    ) {
        let Some(applying) = self.attachment_inserts.admission.begin_apply(receipt) else {
            return;
        };
        if let draft_input::Settled::Rejected(cleanup) = self
            .attachment_inserts
            .admission
            .complete_apply(applying, Err(()), attachment_draft::mapped)
        {
            self.cleanup_attachment_input(cleanup);
            self.report_attachment_error(error);
        }
    }

    fn keep_draft_after_attachment_failure(&mut self, note: impl Into<String>) -> bool {
        let admission = &mut self.attachment_inserts.admission;
        if !admission.has_pending_send() {
            return false;
        }
        admission.cancel_send();
        self.renew_standing(composer_note::Standing::SendAgain, note);
        true
    }
}

impl Cagents {
    fn handle_attachment_drop(
        &mut self,
        target: Target,
        payload: file_drop::Payload,
        mut accepted_size: impl FnMut(&chat::AttachmentRules, &Path) -> Option<u64> + Send + 'static,
    ) -> Task<Message> {
        use file_drop::{Dropped, Item};

        // A pane on another device stages nothing here; see `drop_insertion`.
        let on = self.card_elsewhere_device(target.card).map(computer_name);
        let elsewhere = on.is_some();
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        let focus = cosmic::task::message(Message::FocusCard(target.card));
        let mut dropped = payload.decode();
        let mut busy = None;
        // Images the provider refuses go in as their paths, which the agent
        // can still read with its own tools.
        let mut images_refused = false;
        if let Dropped::Items(items) = &mut dropped
            && !elsewhere
            && runtime.accepts_draft_attachments()
        {
            let provider = runtime.session.launch.provider;
            let rules = chat::AttachmentRules::for_provider(provider);
            let refuses_images = runtime.provider_refuses_images();
            let room = runtime
                .attachment_capacity()
                .saturating_sub(runtime.attachments.len());
            let candidate = move |path: &Path| {
                // A trailing slash identifies a directory without probing the
                // filesystem. A source may also give us a slashless path.
                path.to_str().is_some_and(|name| !name.ends_with('/'))
                    && (!rules.images_only || chat::is_image_path(path))
                    && !(refuses_images && chat::is_image_path(path))
            };
            images_refused = refuses_images
                && items
                    .iter()
                    .any(|item| matches!(item, Item::File(path) if chat::is_image_path(path)));
            items.retain(|item| {
                let Item::File(path) = item else { return true };
                !candidate(path)
                    || !runtime
                        .attachments
                        .iter()
                        .any(|attachment| attachment.path == *path)
            });
            if room > 0
                && items
                    .iter()
                    .any(|item| matches!(item, Item::File(path) if candidate(path)))
            {
                if let Some((worker, lease)) = attachment_draft::admit_drop() {
                    let job = runtime.begin_dropped_attachments(worker, lease);
                    let fallback = drop_insertion(&dropped, None);
                    // Should the pane leave the primary before the files
                    // are staged, none of this computer's paths go in.
                    let away = dropped.clone();
                    let Dropped::Items(items) = dropped else {
                        unreachable!("only URI lists stage dropped files");
                    };
                    let permit = StagingLane::Paths.try_acquire(DROP_WORKERS_BUSY);
                    let staged = staging_task(job.input.id(), move |progress| async move {
                        let prepared = match permit {
                            Ok(permit) => run_staging(
                                permit,
                                &job.worker,
                                staging_idle_timeout(),
                                "Timed out while checking the dropped files. Try attaching them again.",
                                move |worker, activity| {
                                    let mut files = Vec::new();
                                    let mut rest = Vec::new();
                                    for item in items {
                                        worker.check().map_err(clipboard_image::StagingError::Refused)?;
                                        if let Item::File(path) = &item
                                            && candidate(path)
                                        {
                                            if files.iter().any(|(file, _)| file == path) {
                                                continue;
                                            }
                                            if files.len() < room {
                                                activity.file(path);
                                                if let Some(size) = accepted_size(&rules, path) {
                                                    files.push((path.clone(), size));
                                                    continue;
                                                }
                                            }
                                        }
                                        rest.push(item);
                                    }
                                    let insertion = drop_insertion(&Dropped::Items(rest), None);
                                    stage_files(files, provider, progress, worker, &activity)
                                        .map(|attachments| (insertion, attachments))
                                },
                            ).await,
                            Err(error) => Err(error),
                        };
                        let (here, result) = match prepared {
                            Ok((insertion, attachments)) => (insertion, Ok(attachments)),
                            Err(error) => (fallback, Err(error)),
                        };
                        Message::ChatUi(Action::DropPrepared(
                            job,
                            provider,
                            Arc::new(DropText {
                                here,
                                dropped: away,
                            }),
                            images_refused,
                            result,
                        ))
                    });
                    return Task::batch([staged, focus]);
                }
                busy = Some("Two attachments are already loading. This drop was inserted as text.");
            }
        }

        let insertion = drop_insertion(&dropped, on.as_deref());
        let note = drop_note(&insertion, images_refused, busy);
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
            runtime.note_attempt(note);
        }
        Task::batch([edited, focus])
    }

    fn finish_attachment_drop(
        &mut self,
        job: Work<draft_input::Files>,
        provider: Provider,
        text: &DropText,
        images_refused: bool,
        result: Result<Vec<Attachment>, clipboard_image::StagingError>,
    ) -> Task<Message> {
        let target = job.target();
        let id = job.input.id();
        let away = self
            .card_elsewhere_device(target.card)
            .map(|device| drop_insertion(&text.dropped, Some(&computer_name(device))));
        let elsewhere = away.is_some();
        let insertion = away.as_ref().unwrap_or(&text.here);
        if !self
            .chat_runtime_mut(target)
            .is_some_and(|runtime| runtime.attachment_inserts.admission.staging_contains(id))
        {
            return Task::none();
        }
        let stop = if !insertion.text.is_empty()
            && let Some(dictation) = self.dictation_listening(target)
        {
            self.dictation_stop(target, dictation, None)
        } else {
            Task::none()
        };
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return stop;
        };
        if !runtime.attachment_inserts.admission.staging_contains(id) {
            return stop;
        }
        let receipt = draft_input::Receipt::Files(job.input);
        // Staged while the pane was the primary's; it has moved since. As
        // for a drop onto it there, its files are left out by name, so
        // whatever staging made of them is moot.
        let result = if elsewhere { Ok(Vec::new()) } else { result };
        let result = result.and_then(|attachments| {
            if attachments.is_empty()
                || (runtime.session.launch.provider == provider
                    && runtime.accepts_draft_attachments()
                    && (runtime.accepts_draft_images()
                        || !attachments.iter().any(view::is_image_attachment))
                    && runtime.attachments.len() + attachments.len()
                        <= runtime.attachment_capacity())
            {
                Ok(attachments)
            } else if runtime.session.launch.provider == provider
                && runtime.provider_refuses_images()
                && attachments.iter().any(view::is_image_attachment)
            {
                Err(clipboard_image::StagingError::Refused(
                    DROPPED_IMAGES_REFUSED_WHILE_LOADING.into(),
                ))
            } else {
                Err(clipboard_image::StagingError::Refused(
                    "The model or attachment limit changed while files loaded. Attach them again."
                        .into(),
                ))
            }
        });
        let (attachments, error) = match result {
            Ok(attachments) => (attachments, None),
            Err(error) if insertion.text.is_empty() => {
                runtime.fail_attachment_insert(receipt, error);
                return stop;
            }
            Err(error) => {
                // Keep the drop's prose, but do not send a partial message.
                runtime.keep_draft_after_attachment_failure(SEND_AGAIN);
                (Vec::new(), Some(error))
            }
        };
        // What the provider refuses matters only to files that can go in.
        let images_refused = images_refused && !elsewhere;
        if let Some(note) = drop_note(insertion, images_refused, None) {
            // A Send waiting for the drop waited for its files too, which
            // were left out; it doesn't go without them.
            if (images_refused || elsewhere)
                && runtime.keep_draft_after_attachment_failure(format!("{note} {SEND_AGAIN}"))
            {
                runtime.drop_attempt_note();
            } else {
                runtime.note_inserting_attempt(note, id);
            }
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
            stop,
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
        self.prepare_carried_paste(
            job.next(input),
            text,
            carried,
            CarriedImages::read_on_device,
        )
    }

    fn prepare_carried_paste(
        &mut self,
        mut job: Work<draft_input::Text>,
        text: Arc<String>,
        carried: Vec<Attachment>,
        read: impl FnOnce(Vec<Attachment>) -> Result<CarriedImages, String> + Send + 'static,
    ) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(job.target()) else {
            return Task::none();
        };
        if !runtime
            .attachment_inserts
            .admission
            .staging_contains(job.input.id())
        {
            return Task::none();
        }
        let rules = chat::AttachmentRules::for_provider(runtime.session.launch.provider);
        // Images the provider refuses stay text whatever their size.
        if carried.is_empty()
            || rules.max_image_bytes == u64::MAX
            || runtime.provider_refuses_images()
        {
            return self.finish_text_paste(
                job.input,
                &text,
                CarriedImages {
                    images: carried,
                    sizes: Vec::new(),
                },
                None,
            );
        }
        let Ok(permit) = job.admit_staging(StagingLane::Clipboard, CLIPBOARD_WORKERS_BUSY) else {
            return self.finish_text_paste(
                job.input,
                &text,
                CarriedImages::default(),
                Some(SkippedImages::Carried(
                    &carried,
                    LeftOut::fixed(COPIED_IMAGES_UNAVAILABLE, PASTED_WITHOUT_IMAGES_SEND_AGAIN),
                )),
            );
        };
        cosmic::task::future(async move {
            let images = carried.clone();
            let carried = run_staging(
                permit,
                &job.worker,
                staging_idle_timeout(),
                "Timed out while checking the pasted image attachments.",
                move |_, _| read(images).map_err(clipboard_image::StagingError::Failed),
            )
            .await
            .map_err(|_| carried);
            Message::ChatUi(Action::CarriedPastePrepared(job, text, carried))
        })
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
        images_refused: bool,
    ) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(job.target()) else {
            return Task::none();
        };
        let id = job.input.id();
        if !runtime.attachment_inserts.admission.staging_contains(id) {
            return Task::none();
        }
        let rules = chat::AttachmentRules::for_provider(provider);
        if rules
            .max_count
            .is_some_and(|limit| runtime.attachments.len() + paths.len() > limit)
        {
            runtime.cancel_attachment_insert(
                id,
                Some("This chat has reached its attachment limit.".into()),
            );
            return Task::none();
        }
        let permit = match job.admit_staging(StagingLane::Paths, CHOOSER_WORKERS_BUSY) {
            Ok(permit) => permit,
            Err(error) => {
                runtime.fail_attachment_insert(draft_input::Receipt::Files(job.input), error);
                return Task::none();
            }
        };
        staging_task(id, move |progress| async move {
            let result = run_staging(
                permit,
                &job.worker,
                staging_idle_timeout(),
                "Timed out while loading the selected files. Try attaching them again.",
                move |worker, activity| {
                    let remote = crate::device::is_remote();
                    let files = paths
                        .into_iter()
                        .map(|path| {
                            let size = if remote && worker.active() {
                                activity.file(&path);
                                std::fs::metadata(&path).map_or(0, |metadata| metadata.len())
                            } else {
                                0
                            };
                            (path, size)
                        })
                        .collect();
                    stage_files(files, provider, progress, worker, &activity)
                },
            )
            .await;
            Message::ChatUi(Action::AttachmentsPrepared(job, images_refused, result))
        })
    }

    fn resume_attachment_send(
        &mut self,
        target: Target,
        ready: Option<draft_input::Ready>,
    ) -> Task<Message> {
        let Some(ready) = ready else {
            return Task::none();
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
                if !runtime.composer_submit_available()
                    || (!runtime.is_draft() && (latest.exited || latest.read_only_reason.is_some()))
                {
                    let refusal = self.decline_send(
                        target,
                        SendRefusal::ConversationUnavailable,
                        "The conversation cannot accept messages right now. Your draft is kept. Send it again when the conversation is available.",
                    );
                    return Task::batch([settled, refusal]);
                }
                let queues_locally = runtime.holds_composer_prompt(mode, held_for_update);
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
                let provider = runtime.session.launch.provider;
                let rules = chat::AttachmentRules::for_provider(provider);
                let (refusal, permit) = if image.is_none() {
                    (None, None)
                } else if let Some(device) = elsewhere {
                    (Some(ImageRefusal::Elsewhere(device)), None)
                } else if !runtime.accepts_draft_attachments() {
                    (Some(ImageRefusal::Model), None)
                } else if runtime.provider_refuses_images() {
                    (Some(ImageRefusal::Provider), None)
                } else if rules.max_count.is_some_and(|limit| {
                    runtime.attachments.len() + runtime.attachment_inserts.image_saves() >= limit
                }) {
                    (Some(ImageRefusal::Limit), None)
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
                        let mut job = job.next(input);
                        let (Some(image), Some(permit)) = (image, permit) else {
                            unreachable!("image staging requires an image and a worker permit");
                        };
                        job.worker.release_admission();
                        return staging_task(job.input.id(), move |progress| async move {
                            let result = run_staging(
                                permit,
                                &job.worker,
                                staging_idle_timeout(),
                                "Timed out while saving the pasted image. Try pasting it again.",
                                move |worker, activity| {
                                    clipboard_image::save_active(
                                        image,
                                        rules.max_image_bytes,
                                        provider,
                                        &mut |received, total| {
                                            activity.progress();
                                            progress(received, total);
                                        },
                                        worker,
                                    )
                                },
                            )
                            .await;
                            Message::ChatUi(Action::ImageSaved(job, result))
                        });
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
                return self.prepare_carried_paste(
                    job,
                    Arc::new(text),
                    carried,
                    CarriedImages::read_on_device,
                );
            }
            Action::CarriedPastePrepared(job, text, carried) => {
                // Read while the pane was the primary's; it has moved since.
                let elsewhere = self.card_elsewhere_device(job.target().card);
                return match (carried, elsewhere) {
                    (Ok(carried), Some(device)) => self.finish_text_paste(
                        job.input,
                        &text,
                        CarriedImages::default(),
                        Some(SkippedImages::Carried(
                            &carried.images,
                            LeftOut::elsewhere("its images", device),
                        )),
                    ),
                    (Ok(carried), None) => self.finish_text_paste(job.input, &text, carried, None),
                    (Err(skipped), _) => self.finish_text_paste(
                        job.input,
                        &text,
                        CarriedImages::default(),
                        Some(SkippedImages::Carried(
                            &skipped,
                            LeftOut::fixed(
                                COPIED_IMAGES_UNAVAILABLE,
                                PASTED_WITHOUT_IMAGES_SEND_AGAIN,
                            ),
                        )),
                    ),
                };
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
                let rules = chat::AttachmentRules::for_provider(runtime.session.launch.provider);
                let receipt = draft_input::Receipt::Image(job.input);
                let ready = match result {
                    Ok(attachment)
                        if runtime.accepts_draft_images()
                            && rules.max_count.is_none_or(|limit| {
                                runtime.attachments.len()
                                    + runtime.attachment_inserts.image_saves().saturating_sub(1)
                                    < limit
                            }) =>
                    {
                        runtime.settle_attachment_insert(
                            receipt,
                            "",
                            vec![attachment],
                            CarriedImages::default(),
                        )
                    }
                    Ok(_) => {
                        let refusal = if !runtime.accepts_draft_attachments() {
                            ImageRefusal::Model
                        } else if runtime.provider_refuses_images() {
                            ImageRefusal::Provider
                        } else {
                            ImageRefusal::Limit
                        }
                        .note();
                        runtime.fail_attachment_insert(
                            receipt,
                            clipboard_image::StagingError::Refused(refusal),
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
            Action::AttachmentProgress(id, received, total) => {
                if let Some(runtime) = self.chat_runtime_mut(id.target().into()) {
                    runtime.attachment_inserts.report(id, received, total);
                }
            }
            Action::AttachmentsPrepared(job, images_refused, result) => {
                let target = job.target();
                // Staged while the pane was the primary's; it has moved since.
                let result = refuse_elsewhere(result, self.card_elsewhere_device(target.card));
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                let receipt = draft_input::Receipt::Files(job.input);
                let ready = match result {
                    Ok(attachments)
                        if runtime.accepts_draft_attachments()
                            && runtime.attachments.len() + attachments.len()
                                <= runtime.attachment_capacity() =>
                    {
                        if runtime.provider_refuses_images()
                            && attachments.iter().any(view::is_image_attachment)
                        {
                            runtime.fail_attachment_insert(
                                receipt,
                                clipboard_image::StagingError::Refused(
                                    IMAGES_REFUSED_WHILE_LOADING.into(),
                                ),
                            );
                            None
                        } else {
                            if images_refused
                                && runtime
                                    .attachment_inserts
                                    .admission
                                    .staging_contains(receipt.id())
                                && runtime.keep_draft_after_attachment_failure(format!(
                                    "{CHOSEN_WITHOUT_IMAGES} {SEND_AGAIN}"
                                ))
                            {
                                runtime.drop_attempt_note();
                            }
                            runtime.settle_attachment_insert(
                                receipt,
                                "",
                                attachments,
                                CarriedImages::default(),
                            )
                        }
                    }
                    Ok(_) => {
                        runtime.fail_attachment_insert(receipt, clipboard_image::StagingError::Refused("The model or attachment limit changed while files loaded. Attach them again.".into()));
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
                // Rules follow the provider this draft is about to adopt.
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
                    (draft_input::Choice::Stage(input), Ok(Some(mut paths))) => {
                        let files = job.next(input);
                        let rules = chat::AttachmentRules::for_provider(provider);
                        // The provider's refusal holds only for the provider
                        // it was reported by.
                        let images_refused = provider == runtime.session.launch.provider
                            && runtime.provider_refuses_images()
                            && paths.iter().any(|path| chat::is_image_path(path));
                        if images_refused {
                            paths.retain(|path| !chat::is_image_path(path));
                        }
                        if images_refused && paths.is_empty() {
                            runtime.cancel_attachment_insert(files.input.id(), None);
                            (
                                Task::none(),
                                Some(clipboard_image::StagingError::Refused(
                                    PROVIDER_REFUSES_IMAGES.into(),
                                )),
                            )
                        } else if rules.images_only
                            && paths.iter().any(|path| !chat::is_image_path(path))
                        {
                            runtime.cancel_attachment_insert(files.input.id(), None);
                            (Task::none(), Some(clipboard_image::StagingError::Refused(
                                "This chat can attach only images (PNG, JPEG, GIF or WebP). Paste the contents of other files into your message instead.".into(),
                            )))
                        } else {
                            if images_refused {
                                runtime.note_inserting_attempt(
                                    CHOSEN_WITHOUT_IMAGES,
                                    files.input.id(),
                                );
                            }
                            (
                                self.stage_chat_attachments(files, paths, provider, images_refused),
                                None,
                            )
                        }
                    }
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
                        None => self.status = Some(TransientNotice::warning(failure.to_string())),
                    }
                }
                return Task::batch([staged, adopted]);
            }
            Action::Dropped(target, payload) => {
                return self.handle_attachment_drop(
                    target,
                    payload,
                    chat::AttachmentRules::accepted_size,
                );
            }
            Action::DropPrepared(job, provider, insertion, images_refused, result) => {
                return self.finish_attachment_drop(
                    job,
                    provider,
                    &insertion,
                    images_refused,
                    result,
                );
            }
            _ => unreachable!("attachment actions are routed by chat"),
        }
        Task::none()
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{
        chat_runtime, draft_chat_for_provider, live_chat_for_provider, write,
    };
    use super::*;
    use cosmic::iced::futures::StreamExt;
    use std::time::Duration;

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
                        "Pasted the text without its images: this window can't attach images to a conversation on studio yet."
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

    async fn file_answer(task: Task<Message>) -> Message {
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

    fn refused_image_keeps_mixed_file_input_for_an_explicit_send(use_chooser: bool) {
        let _admission = attachment_draft::test_admission();
        let (mut app, card, target) = super::super::tests::image_refusing_app();
        let directory = tempfile::tempdir().unwrap();
        let image = directory.path().join("chart.png");
        let notes = directory.path().join("notes.txt");
        std::fs::write(&notes, "Meeting notes").unwrap();
        write(&mut app, card, "Read these notes ");

        let (task, expected_text) = if use_chooser {
            let chooser = app
                .chat_runtime_mut(target)
                .unwrap()
                .begin_attachment_choice()
                .unwrap();
            (
                app.update(Message::ChatUi(Action::Attached(
                    chooser,
                    Ok(Some(vec![image, notes.clone()])),
                ))),
                "Read these notes ".to_owned(),
            )
        } else {
            let paths = format!(
                "{}\n{}\n",
                Url::from_file_path(&image).unwrap(),
                Url::from_file_path(&notes).unwrap(),
            );
            (
                app.update(Message::ChatUi(Action::Dropped(
                    target,
                    file_drop::Payload::new("text/uri-list".into(), paths.into_bytes()),
                ))),
                format!("Read these notes {} ", image.display()),
            )
        };
        drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Send))));
        let runtime = chat_runtime(&app, card);
        assert!(runtime.attachment_inserts.admission.has_pending_send());
        assert!(runtime.commands.is_idle());

        let receipt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(file_answer(task));
        drop(app.update(receipt));
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.attachment_inserts.count(), 0);
        assert!(!runtime.attachment_inserts.admission.has_pending_send());
        assert!(runtime.commands.is_idle(), "the deferred Send ran");
        assert_eq!(runtime.composer.text(), expected_text);
        let expected_files = [Attachment::file(&notes)];
        assert_eq!(runtime.attachments, expected_files);
        let note = runtime
            .composer_note()
            .expect("the stopped Send is explained");
        assert!(
            note.contains("this provider does not accept images")
                || note.contains(PROVIDER_REFUSES_IMAGES)
        );
        assert!(note.ends_with(SEND_AGAIN));

        drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Send))));
        let pending = chat_runtime(&app, card)
            .commands
            .in_flight()
            .expect("an explicit retry sends the kept draft");
        let prompt = &pending.outgoing.as_ref().unwrap().prompt;
        assert_eq!(prompt.text(), expected_text.trim_end());
        assert_eq!(prompt.attachments, expected_files);
    }

    /// Files chosen or dropped while a pane was the primary's, which has
    /// left for another device by the time they are answered or staged,
    /// aren't attached: they would be staged on this computer. Nor do a
    /// drop's files go in as this computer's paths, whether staging took
    /// them, found one too large or failed. The draft, and a drop's links,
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
            "drop over the limit",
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
                    let too_large = (case == "drop over the limit").then(|| large.clone());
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
                        move |rules, path| {
                            if too_large.as_deref() == Some(path) {
                                None
                            } else {
                                rules.accepted_size(path)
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
                    let Message::ChatUi(Action::DropPrepared(.., text, _, result)) = &answer else {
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
                    let elsewhere = drop_insertion(&text.dropped, Some("another computer"));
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
                        "Left out notes.txt and large.log: this window can't attach files to a \
                         conversation on another computer yet. {SEND_AGAIN}"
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

    #[test]
    fn refused_image_in_mixed_chooser_selection_cancels_deferred_send() {
        refused_image_keeps_mixed_file_input_for_an_explicit_send(true);
    }

    #[test]
    fn refused_image_in_mixed_drop_cancels_deferred_send() {
        refused_image_keeps_mixed_file_input_for_an_explicit_send(false);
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
                activity.progress();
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
                Message::ChatUi(Action::AttachmentsPrepared(job, false, result))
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

    #[test]
    fn failed_carried_image_check_keeps_text_and_stops_deferred_send() {
        let _admission = attachment_draft::test_admission();
        chat::attachment_assets::with_test_image(|image| {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let card = live_chat_for_provider(&mut app, Provider::Claude, Some("carried-timeout"));
            let target = chat_runtime(&app, card).target;
            let job = app.chat_runtime_mut(target).unwrap().begin_text_paste();
            drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Send))));
            assert!(
                chat_runtime(&app, card)
                    .attachment_inserts
                    .admission
                    .has_pending_send()
            );
            let text = Arc::new(format!(
                "Compare {}",
                image.reference.as_ref().unwrap().token()
            ));
            let task = app.prepare_carried_paste(job, text.clone(), vec![image], |images| {
                CarriedImages::read(images, true, |_| Err("fixture request failed".into()))
            });
            let message = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
                .unwrap()
                .block_on(async {
                    let mut output = iced::runtime::task::into_stream(task).unwrap();
                    let Some(iced::runtime::Action::Output(cosmic::Action::App(message))) =
                        output.next().await
                    else {
                        panic!("the carried image check did not answer");
                    };
                    message
                });
            drop(app.update(message));
            let runtime = chat_runtime(&app, card);
            assert_eq!(runtime.composer.text(), *text);
            assert!(runtime.attachments.is_empty());
            assert_eq!(runtime.attachment_inserts.count(), 0);
            assert!(!runtime.attachment_inserts.admission.has_pending_send());
            assert!(runtime.commands.is_idle());
            assert_eq!(
                runtime.composer_note(),
                Some(PASTED_WITHOUT_IMAGES_SEND_AGAIN)
            );
        });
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
                move |_, _| {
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
            assert!(runtime.error.as_deref().unwrap().contains(error));
            assert!(runtime.attachments.is_empty());
            assert!(runtime.commands.is_idle());
            assert!(!runtime.attachment_inserts.admission.has_pending_send());
            assert_eq!(runtime.composer_note(), Some(SEND_AGAIN));
        }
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
            move |_, _| {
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
                |_, _| panic!("a directory URI needs no metadata"),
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
                move |rules, path| {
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
                    rules.accepted_size(path)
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
            let task = app.handle_attachment_drop(target, payload(path), move |_, _| {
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
                        |_, _| panic!("a third file check exceeded the worker limit"),
                    );
                    drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Send))));
                    drop(app.update(file_answer(next).await));
                    assert_eq!(
                        chat_runtime(&app, card).composer_note(),
                        Some("Earlier file checks are still running. Inserted the dropped paths as text. Send it again when ready.")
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

    #[test]
    fn copied_device_image_admission_uses_owner_size_despite_a_local_path_collision() {
        let _admission = attachment_draft::test_admission();
        chat::attachment_assets::with_test_image(|backend| {
            use crate::device_service::{Operation, Reply};

            let small = std::fs::metadata(&backend.path).unwrap().len();
            let temp = tempfile::tempdir().unwrap();
            let path = temp.path().join(backend.path.file_name().unwrap());
            let limit = chat::AttachmentRules::for_provider(Provider::Claude).max_image_bytes;
            let image = Attachment { path, ..backend };
            let reference = image.reference.as_ref().unwrap();
            for (local_size, owner_size) in [(limit + 1, small), (small, limit + 1)] {
                std::fs::File::create(&image.path)
                    .unwrap()
                    .set_len(local_size)
                    .unwrap();
                let carried = CarriedImages::read(vec![image.clone()], true, |operation| {
                    assert_eq!(
                        operation,
                        Operation::ImageAssetSizes(vec![reference.clone()])
                    );
                    Ok(Reply::ImageAssetSizes(vec![Some(owner_size)]))
                })
                .unwrap();

                let mut app = crate::app::tests::context_inspector_test_app(false);
                let card = draft_chat_for_provider(&mut app, Provider::Claude);
                let target = chat_runtime(&app, card).target;
                let runtime = app.chat_runtime_mut(target).unwrap();
                let job = runtime.begin_text_paste();
                let next = runtime.begin_text_paste();
                let later = " following text";
                drop(app.update(Message::ChatUi(Action::PastedText(
                    next,
                    Ok(Some(later.into())),
                ))));
                let token = reference.token();
                drop(app.update(Message::ChatUi(Action::CarriedPastePrepared(
                    job,
                    Arc::new(token.clone()),
                    Ok(carried),
                ))));
                let runtime = chat_runtime(&app, card);
                assert_eq!(runtime.composer.text(), format!("{token}{later}"));
                if owner_size <= limit {
                    assert_eq!(runtime.attachments, [image.clone()]);
                    assert_eq!(runtime.composer_note(), None);
                } else {
                    assert!(runtime.attachments.is_empty());
                    assert!(runtime.composer_note().unwrap().contains("too large"));
                }
            }
        });
    }
}
