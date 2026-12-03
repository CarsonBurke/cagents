use std::collections::HashMap;

use cagents_ui_composer::admission::{self, Admission, Cleanup, InputId, Mutation};

use super::*;

const SEND_AGAIN: &str = "Your message is kept. Send it again when it is ready.";

fn is_image_attachment(attachment: &Attachment) -> bool {
    attachment.reference.is_some() || chat::is_image_path(&attachment.path)
}

#[derive(Clone, Default)]
pub struct ImageOmissions {
    pub(super) refused: bool,
    /// Dropped paths the staging worker found to be aliases for images.
    pub(super) dropped_paths: Vec<PathBuf>,
}

#[derive(Clone, Copy)]
enum FileOrigin {
    Chooser,
    Drop { omitted_images: bool },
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

/// A worker's permit and the exact composer phase its result may advance.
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

    pub(super) fn mutate_attachment_draft(&mut self, mutation: Mutation<'_>) {
        let measured_edit = matches!(&mutation, Mutation::Text(_));
        let cleanup = self
            .attachment_inserts
            .admission
            .mutate(mutation, attachment_draft::mapped);
        if measured_edit && !cleanup.cancelled.is_empty() && cleanup.retry.is_none() {
            self.composer_note = Some(
                "The image insertion point changed while loading. Attach the image again at the new caret.".into(),
            );
        }
        self.cleanup_attachment_input(cleanup);
    }

    pub(super) fn cleanup_attachment_input(&mut self, cleanup: Cleanup) {
        self.attachment_inserts.forget(&cleanup);
        if cleanup.retry.is_some() {
            self.composer_note = Some(SEND_AGAIN.into());
        }
    }

    pub(super) fn has_attachment_send_retry_note(&self) -> bool {
        self.composer_note.as_deref() == Some(SEND_AGAIN)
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
                &[],
                None,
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
            let work = stage(Box::new(move |received, total| {
                let _ = sender.try_send((received, total));
            }));
            let mut reports = output.clone();
            // The worker's report ends with the worker, which ends this.
            let forward = async move {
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

impl Runtime {
    fn acquire_attachment_worker(
        &mut self,
    ) -> Option<(attachment_draft::Ticket, attachment_draft::Lease)> {
        let worker = attachment_draft::admit();
        if worker.is_none() {
            self.composer_note = Some(
                "Two attachments are already loading. Wait for them before attaching more.".into(),
            );
        }
        worker
    }

    pub(super) fn begin_clipboard_input(&mut self) -> Option<Work<draft_input::Clipboard>> {
        let (worker, lease) = self.acquire_attachment_worker()?;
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
        carried: &[Attachment],
        refused: Option<&'static str>,
    ) -> Option<draft_input::Ready> {
        let id = receipt.id();
        let applying = self.attachment_inserts.admission.begin_apply(receipt)?;
        if refused.is_some() {
            self.attachment_inserts.admission.cancel_send();
        }
        let change = self.apply_attachment_insert(applying.caret(), text, attachments, carried);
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
                if let Some(refused) = refused {
                    self.composer_note = Some(refused.into());
                }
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
        carried: &[Attachment],
    ) -> draft_input::AppliedInput {
        if text.is_empty() && attachments.is_empty() && carried.is_empty() {
            return draft_input::AppliedInput::Unchanged;
        }
        let attachment_count = self.attachments.len();
        let mut applied = None;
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
            self.reconcile_references(inline);
        }
        if !attachments.is_empty() && !self.has_attachment_send_retry_note() {
            self.composer_note = None;
        }
        self.merge_attachments(attachments);
        if !carried.is_empty() {
            self.carry_images(carried);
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
            self.composer_note = Some(notice);
        }
    }

    fn report_attachment_error(&mut self, error: clipboard_image::StagingError) {
        match error {
            clipboard_image::StagingError::Refused(notice) => self.composer_note = Some(notice),
            clipboard_image::StagingError::Failed(error) => {
                // The failure card now says what went wrong; an earlier
                // refusal would read as a second, unrelated problem.
                self.composer_note = None;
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
}

impl Cagents {
    fn stage_chat_attachments(
        &mut self,
        job: Work<draft_input::Files>,
        mut paths: Vec<PathBuf>,
        provider: Provider,
        origin: FileOrigin,
    ) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(job.target()) else {
            return Task::none();
        };
        let id = job.input.id();
        if !runtime.attachment_inserts.admission.staging_contains(id) {
            return Task::none();
        }
        let refuses_images =
            provider == runtime.session.launch.provider && runtime.provider_refuses_images();
        let mut omissions = ImageOmissions {
            refused: matches!(
                origin,
                FileOrigin::Drop {
                    omitted_images: true
                }
            ),
            ..ImageOmissions::default()
        };
        if refuses_images {
            let chosen = paths.len();
            paths.retain(|path| !chat::is_image_path(path));
            omissions.refused |= chosen != paths.len();
        }
        if omissions.refused {
            if paths.is_empty() {
                runtime.cancel_attachment_insert(id, Some(PROVIDER_REFUSES_IMAGES.into()));
                return Task::none();
            }
            runtime.composer_note = Some(PROVIDER_REFUSES_IMAGES.into());
        }
        // A device can't read this computer's files: only images go to it.
        if crate::device::is_remote()
            && let Some(file) = paths.iter().find(|path| !chat::is_image_path(path))
        {
            let refusal = clipboard_image::remote_file_refusal(file);
            runtime.cancel_attachment_insert(id, Some(refusal));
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
        staging_task(id, move |progress| {
            let worker_ticket = job.worker.clone();
            async move {
                let result = images::run_staging(move || {
                    worker_ticket
                        .check()
                        .map_err(clipboard_image::StagingError::Refused)?;
                    // Each file reports its own transfer; together they read
                    // as one, over the files' sizes as they were chosen.
                    let chosen = paths
                        .iter()
                        .filter_map(|path| std::fs::metadata(path).ok())
                        .map(|metadata| metadata.len())
                        .sum::<u64>();
                    let mut done = 0;
                    let mut staged = Vec::new();
                    for mut path in paths {
                        worker_ticket
                            .check()
                            .map_err(clipboard_image::StagingError::Refused)?;
                        // ACP classifies the resolved path. An alias with a
                        // document extension can still point to an image.
                        if provider.speaks_acp()
                            && !chat::is_image_path(&path)
                            && let Ok(resolved) = path.canonicalize()
                            && chat::is_image_path(&resolved)
                        {
                            if refuses_images {
                                omissions.refused = true;
                                if matches!(origin, FileOrigin::Drop { .. }) {
                                    omissions.dropped_paths.push(path);
                                }
                                continue;
                            }
                            path = resolved;
                        }
                        let mut file_total = 0;
                        staged.push(clipboard_image::stage_file_active(
                            path,
                            rules.max_image_bytes,
                            provider,
                            &mut |received, total| {
                                file_total = total;
                                progress(done + received, chosen.max(done + total));
                            },
                            &worker_ticket,
                        )?);
                        done += file_total;
                    }
                    Ok((staged, omissions))
                })
                .await
                .map_err(clipboard_image::StagingError::Failed)
                .and_then(|r| r);
                let (result, omissions) = match result {
                    Ok((attachments, omissions)) => (Ok(attachments), omissions),
                    Err(error) => (Err(error), ImageOmissions::default()),
                };
                Message::ChatUi(Action::AttachmentsPrepared(job, result, omissions))
            }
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
                if latest.capabilities.refuses_image_attachments
                    && runtime.attachments.iter().any(is_image_attachment)
                {
                    runtime.composer_note = Some(PROVIDER_REFUSES_IMAGES.into());
                    return settled;
                }
                if !runtime.composer_submit_available()
                    || (!runtime.is_draft() && (latest.exited || latest.read_only_reason.is_some()))
                {
                    let refusal = self.decline_send(
                        target,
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
                    return Task::none();
                };
                return iced::clipboard::read_data::<clipboard_image::Image>().map(move |image| {
                    cosmic::Action::App(Message::ChatUi(Action::PastedImage(job.clone(), image)))
                });
            }
            Action::PastedImage(job, image) => {
                let target = job.target();
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                let provider = runtime.session.launch.provider;
                let rules = chat::AttachmentRules::for_provider(provider);
                let refuses_images = runtime.provider_refuses_images();
                let refusal = if image.is_none() {
                    None
                } else if refuses_images {
                    Some(PROVIDER_REFUSES_IMAGES)
                } else if !runtime.accepts_draft_attachments() {
                    Some("The current model cannot accept images.")
                } else if rules.max_count.is_some_and(|limit| {
                    runtime.attachments.len() + runtime.attachment_inserts.image_saves() >= limit
                }) {
                    Some("This chat has reached its attachment limit.")
                } else {
                    None
                };
                let content = if image.is_some() && refusal.is_none() {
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
                        return iced::clipboard::read().map(move |text| {
                            cosmic::Action::App(Message::ChatUi(match (text, refusal) {
                                (text, Some(refusal)) if refuses_images || text.is_none() => {
                                    Action::PasteRefused(job.clone(), refusal, text)
                                }
                                (text, _) => Action::PastedText(job.clone(), text),
                            }))
                        });
                    }
                    draft_input::ClipboardReply::SaveImage(input) => {
                        let job = job.next(input);
                        let Some(image) = image else {
                            return Task::none();
                        };
                        return staging_task(job.input.id(), move |progress| {
                            let worker_ticket = job.worker.clone();
                            async move {
                                let result = images::run_staging(move || {
                                    clipboard_image::save_active(
                                        image,
                                        rules.max_image_bytes,
                                        provider,
                                        &mut |received, total| progress(received, total),
                                        &worker_ticket,
                                    )
                                })
                                .await
                                .map_err(clipboard_image::StagingError::Failed)
                                .and_then(|r| r);
                                Message::ChatUi(Action::ImageSaved(job, result))
                            }
                        });
                    }
                }
            }
            Action::PastedText(job, text) => {
                let target = job.target();
                let text = text.unwrap_or_default();
                let carried = self
                    .chat_ui
                    .copied_images
                    .as_ref()
                    .map(|copied| copied.carried(&text).to_vec())
                    .unwrap_or_default();
                let ready = self.chat_runtime_mut(target).and_then(|runtime| {
                    runtime.settle_attachment_insert(
                        draft_input::Receipt::Text(job.input),
                        &text,
                        Vec::new(),
                        &carried,
                        None,
                    )
                });
                return self.resume_attachment_send(target, ready);
            }
            Action::PasteRefused(job, refusal, text) => {
                let target = job.target();
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    let receipt = draft_input::Receipt::Text(job.input);
                    if let Some(text) = text {
                        let _ = runtime.settle_attachment_insert(
                            receipt,
                            &text,
                            Vec::new(),
                            &[],
                            Some(refusal),
                        );
                    } else {
                        runtime.fail_attachment_insert(
                            receipt,
                            clipboard_image::StagingError::Refused(refusal.into()),
                        );
                    }
                }
            }
            Action::ImageSaved(job, result) => {
                let target = job.target();
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                let rules = chat::AttachmentRules::for_provider(runtime.session.launch.provider);
                let receipt = draft_input::Receipt::Image(job.input);
                let refuses_images = runtime.provider_refuses_images();
                let ready = match result {
                    Ok(attachment)
                        if !refuses_images
                            && runtime.accepts_draft_attachments()
                            && rules.max_count.is_none_or(|limit| {
                                runtime.attachments.len()
                                    + runtime.attachment_inserts.image_saves().saturating_sub(1)
                                    < limit
                            }) =>
                    {
                        runtime.settle_attachment_insert(receipt, "", vec![attachment], &[], None)
                    }
                    Ok(_) => {
                        let refusal = if refuses_images {
                            PROVIDER_REFUSES_IMAGES
                        } else if runtime.accepts_draft_attachments() {
                            "This chat has reached its attachment limit."
                        } else {
                            "The current model cannot accept images."
                        };
                        runtime.fail_attachment_insert(
                            receipt,
                            clipboard_image::StagingError::Refused(refusal.into()),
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
            Action::AttachmentsPrepared(job, result, mut omissions) => {
                let target = job.target();
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                let receipt = draft_input::Receipt::Files(job.input);
                let mut attachments = match result {
                    Ok(attachments) => attachments,
                    Err(error) => {
                        runtime.fail_attachment_insert(receipt, error);
                        return Task::none();
                    }
                };
                if runtime.provider_refuses_images() {
                    let staged = attachments.len();
                    attachments.retain(|attachment| !is_image_attachment(attachment));
                    omissions.refused |= staged != attachments.len();
                }
                let fallback = file_drop::Dropped::Items(
                    omissions
                        .dropped_paths
                        .into_iter()
                        .map(file_drop::Item::File)
                        .collect(),
                )
                .insertion(file_drop::Spelling::Plain)
                .text;
                let refused = omissions.refused.then_some(PROVIDER_REFUSES_IMAGES);
                let rejection = if omissions.refused
                    && attachments.is_empty()
                    && fallback.is_empty()
                {
                    refused
                } else if !runtime.accepts_draft_attachments()
                    || runtime.attachments.len() + attachments.len() > runtime.attachment_capacity()
                {
                    Some(
                        "The model or attachment limit changed while files loaded. Attach them again.",
                    )
                } else {
                    None
                };
                if let Some(rejection) = rejection {
                    runtime.fail_attachment_insert(
                        receipt,
                        clipboard_image::StagingError::Refused(rejection.into()),
                    );
                    return Task::none();
                }
                let ready =
                    runtime.settle_attachment_insert(receipt, &fallback, attachments, &[], refused);
                return self.resume_attachment_send(target, ready);
            }
            Action::Attach(target) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                if !runtime.accepts_draft_attachments() || runtime.choosing_attachments() {
                    return Task::none();
                }
                let remote = crate::device::is_remote();
                if remote && runtime.provider_refuses_images() {
                    runtime.composer_actions = false;
                    runtime.composer_note = Some(PROVIDER_REFUSES_IMAGES.into());
                    return Task::none();
                }
                if runtime.attachment_inserts.count() >= 2 {
                    runtime.composer_note = Some(
                        "Two attachments are already loading. Wait for them before attaching more."
                            .into(),
                    );
                    return Task::none();
                }
                let Some(id) = runtime.begin_attachment_choice() else {
                    return Task::none();
                };
                // The chooser answers the `+` menu's choice; the menu has
                // nothing left to offer while it is open.
                runtime.composer_actions = false;
                runtime.branch_picker = false;
                // A device window's conversation works in a folder on the
                // device; the chooser shows this computer, whose images are
                // what it can send there.
                let dialog = if remote {
                    // The XDG portal filters by MIME type; macOS's native
                    // panel only by extension.
                    #[cfg(not(target_os = "macos"))]
                    let images = ["image/png", "image/jpeg", "image/gif", "image/webp"]
                        .into_iter()
                        .fold(file_chooser::FileFilter::new("Images"), |filter, mime| {
                            filter.mimetype(mime)
                        });
                    #[cfg(target_os = "macos")]
                    let images = ["png", "jpg", "jpeg", "gif", "webp"].into_iter().fold(
                        file_chooser::FileFilter::new("Images"),
                        |filter, extension| filter.extension(extension),
                    );
                    file_chooser::open::Dialog::new()
                        .title("Attach images from this computer")
                        .filter(images)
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
                    (draft_input::Choice::Stage(input), Ok(Some(paths))) => {
                        let files = job.next(input);
                        let rules = chat::AttachmentRules::for_provider(provider);
                        if rules.images_only && paths.iter().any(|path| !chat::is_image_path(path))
                        {
                            runtime.cancel_attachment_insert(files.input.id(), None);
                            (Task::none(), Some(clipboard_image::StagingError::Refused(
                                "This chat can attach only images (PNG, JPEG, GIF or WebP). Paste the contents of other files into your message instead.".into(),
                            )))
                        } else {
                            (
                                self.stage_chat_attachments(
                                    files,
                                    paths,
                                    provider,
                                    FileOrigin::Chooser,
                                ),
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
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.drop_hover = false;
                }
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                // Dropped files become attachments where the provider takes
                // them, as they would from the chooser. A file it would refuse
                // at send - a document for Codex, a ninth file for Claude, a
                // folder for any - is written into the draft as its path
                // instead, with web addresses and dropped text, as they are.
                let mut staged = None;
                // Said once the drop's own text is in, which as an edit would
                // otherwise put it away.
                let mut note = None;
                let mut omitted_images = false;
                let dropped = match payload.decode() {
                    file_drop::Dropped::Items(items) if runtime.accepts_draft_attachments() => {
                        let rules =
                            chat::AttachmentRules::for_provider(runtime.session.launch.provider);
                        let refuses_images = runtime.provider_refuses_images();
                        let mut room = rules.max_count.map_or(usize::MAX, |limit| {
                            limit.saturating_sub(runtime.attachments.len())
                        });
                        let mut files = Vec::new();
                        let mut rest = Vec::new();
                        for item in items {
                            match item {
                                file_drop::Item::File(path)
                                    if files.contains(&path)
                                        || runtime
                                            .attachments
                                            .iter()
                                            .any(|attachment| attachment.path == path) => {}
                                file_drop::Item::File(path)
                                    if refuses_images && chat::is_image_path(&path) =>
                                {
                                    omitted_images = true;
                                    note = Some(PROVIDER_REFUSES_IMAGES);
                                    rest.push(file_drop::Item::File(path));
                                }
                                file_drop::Item::File(path) if room > 0 && rules.accepts(&path) => {
                                    room -= 1;
                                    files.push(path);
                                }
                                other => rest.push(other),
                            }
                        }
                        if !files.is_empty() {
                            if runtime.attachment_inserts.count() >= 2 {
                                note = Some(
                                    "Two attachments are already loading. Dropped files were inserted as paths; wait before attaching more.",
                                );
                                rest.extend(files.into_iter().map(file_drop::Item::File));
                            } else if let Some((id, lease)) = attachment_draft::admit() {
                                staged = Some((id, files, lease));
                            } else {
                                note = Some(
                                    "Two attachments are already loading. Dropped files were inserted as paths; wait before attaching more.",
                                );
                                rest.extend(files.into_iter().map(file_drop::Item::File));
                            }
                        }
                        file_drop::Dropped::Items(rest)
                    }
                    dropped => dropped,
                };
                let insertion = dropped.insertion(file_drop::Spelling::Plain);
                if let Some(refusal) = insertion.refusal() {
                    self.status = Some(TransientNotice::warning(refusal));
                }
                let has_dropped_text = !insertion.text.is_empty();
                let edited = if !has_dropped_text {
                    Task::none()
                } else {
                    self.handle_chat_ui(Action::Composer(
                        target,
                        text_editor::Action::Edit(text_editor::Edit::Paste(Arc::new(
                            insertion.text,
                        ))),
                    ))
                };
                if let Some(note) = note
                    && let Some(runtime) = self.chat_runtime_mut(target)
                {
                    runtime.composer_note = Some(note.into());
                }
                return Task::batch([
                    edited,
                    staged.map_or_else(Task::none, |(id, files, lease)| {
                        let Some(runtime) = self.chat_runtime_mut(target) else {
                            return Task::none();
                        };
                        // The same synchronous drop has already inserted its
                        // prose. Capture its resulting caret before any IO.
                        let provider = runtime.session.launch.provider;
                        let job = runtime.begin_dropped_attachments(id, lease);
                        self.stage_chat_attachments(
                            job,
                            files,
                            provider,
                            FileOrigin::Drop { omitted_images },
                        )
                    }),
                    cosmic::task::message(Message::FocusCard(target.card)),
                ]);
            }
            _ => unreachable!("attachment actions are routed by chat"),
        }
        Task::none()
    }
}
