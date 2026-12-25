//! Turns clipboard images and files into paths readable by the terminal.

use std::{borrow::Cow, path::Path, sync::Arc, time::Duration};

use cagents_terminal_client::PendingInput;
use cagents_ui_kit::file_drop::{Dropped, Insertion, Item, Payload, Spelling, URI_LIST};
use cagents_ui_terminal::ClipboardPaste;
use cagents_ui_transcript::chat_ui::clipboard_image::{self, Image};
use cosmic::iced::clipboard::mime::AllowedMimeTypes;
use cosmic::iced::futures::SinkExt;
use iced::runtime::clipboard::{self, ReadResult};

use super::*;
use crate::{device_service::file_upload::Cancellation, terminal::PasteOrigin};

pub(super) struct Transfer {
    card: CardId,
    input: Option<PendingInput>,
    cancellation: Arc<Cancellation>,
    source: TransferSource,
}

/// What the reader did that a transfer delivers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TransferSource {
    PastedImage,
    CopiedFiles,
    DroppedFiles,
}

impl TransferSource {
    /// How the transfer's notices name what it sends.
    fn label(self) -> &'static str {
        match self {
            Self::PastedImage => "the pasted image",
            Self::CopiedFiles => "the copied files",
            Self::DroppedFiles => "the dropped files",
        }
    }

    /// The request a terminal refusing its delivery refused.
    fn request(self) -> TerminalRequest {
        match self {
            Self::PastedImage | Self::CopiedFiles => TerminalRequest::Paste,
            Self::DroppedFiles => TerminalRequest::Drop,
        }
    }
}

impl Transfer {
    fn finish(mut self) -> PendingInput {
        self.input.take().expect("active input reservation")
    }
}

impl Drop for Transfer {
    fn drop(&mut self) {
        self.cancellation.cancel();
        if let Some(input) = &self.input {
            input.discard();
        }
    }
}

#[derive(Clone, Debug)]
pub enum Action {
    Requested(CardId, ClipboardPaste),
    Read {
        id: uuid::Uuid,
        key: Option<crate::terminal::KeyInput>,
        contents: ReadResult<Clipboard>,
    },
    Progress {
        id: uuid::Uuid,
        received: u64,
        total: u64,
        file: Option<String>,
    },
    Kept {
        id: uuid::Uuid,
        result: Result<String, TransferFailure>,
        note: Option<String>,
    },
}

/// Why a transfer sent nothing.
#[derive(Clone, Debug)]
pub enum TransferFailure {
    /// A sentence written for the reader: this pane can't take it.
    Refused(String),
    /// What the copy or upload itself reported.
    Failed(String),
}

impl Action {
    pub(super) fn is_user_action(&self) -> bool {
        matches!(
            self,
            Self::Requested(
                _,
                ClipboardPaste::Requested { key: None, .. } | ClipboardPaste::Selection { .. }
            )
        )
    }
}

#[derive(Clone)]
pub enum Clipboard {
    Text(String),
    Files(Dropped),
    Image(Image),
}

impl std::fmt::Debug for Clipboard {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Clipboard contents must not appear in app-message diagnostics.
        formatter.write_str(match self {
            Self::Text(_) => "Text",
            Self::Files(_) => "Files",
            Self::Image(_) => "Image",
        })
    }
}

struct FileList(Dropped);

impl AllowedMimeTypes for FileList {
    fn allowed() -> Cow<'static, [String]> {
        Cow::Owned(vec![URI_LIST.into()])
    }
}

impl TryFrom<(Vec<u8>, String)> for FileList {
    type Error = &'static str;

    fn try_from((bytes, mime): (Vec<u8>, String)) -> Result<Self, Self::Error> {
        if mime != URI_LIST {
            return Err("Unsupported clipboard file list");
        }
        let dropped = crate::file_drop::Payload::new(mime, bytes).decode();
        if !matches!(&dropped, Dropped::Items(items) if items.iter().any(|item| matches!(item, Item::File(_))))
        {
            return Err("Clipboard has no local files");
        }
        Ok(Self(dropped))
    }
}

fn read_clipboard(remote: bool, explicit: bool) -> iced::Task<ReadResult<Clipboard>> {
    let ordinary = move || {
        let image = || {
            clipboard::read_data_result::<Image>()
                .map(|result| result.map(|image| image.map(Clipboard::Image)))
        };
        if explicit {
            clipboard::read_result().then(move |result| match result {
                Ok(Some(text)) => iced::Task::done(Ok(Some(Clipboard::Text(text)))),
                Ok(None) => image(),
                Err(error) => iced::Task::done(Err(error)),
            })
        } else {
            image()
        }
    };
    if remote {
        clipboard::read_data_result::<FileList>().then(move |result| match result {
            Ok(Some(FileList(dropped))) => iced::Task::done(Ok(Some(Clipboard::Files(dropped)))),
            Ok(None) => ordinary(),
            Err(error) => iced::Task::done(Err(error)),
        })
    } else {
        ordinary()
    }
}

impl Cagents {
    fn live_transfer_terminal(&self, card: CardId) -> Option<&TerminalSurface> {
        match self.cards.get(&card) {
            Some(CardRuntime::Terminal(handle)) if self.terminal_takes_input(card) => Some(handle),
            _ => None,
        }
    }

    pub(super) fn reserve_terminal_paste(&mut self, card: CardId) -> Task<Message> {
        let Some(handle) = self.live_transfer_terminal(card) else {
            return Task::none();
        };
        match handle.reserve_input() {
            Ok(input) => self.handle_terminal_transfer(Action::Requested(
                card,
                ClipboardPaste::Requested { input, key: None },
            )),
            Err(error) => {
                self.report_terminal_request_failure(card, TerminalRequest::Paste, error);
                Task::none()
            }
        }
    }

    /// Whether files and images for `card` can be sent where its shell runs.
    /// They are staged and uploaded for the window's primary device alone, so
    /// a pane on another device refuses them rather than receiving paths
    /// that name another computer's files.
    fn transfer_destination(&self, card: CardId) -> Result<(), String> {
        match self.card_device(card) {
            crate::device::DeviceKey::Primary => Ok(()),
            crate::device::DeviceKey::Device(_) => Err(
                "Files and images can't be sent to another computer's terminal from this window yet."
                    .into(),
            ),
        }
    }

    /// Ends transfer `id` without sending anything, as a failed one ends.
    fn refuse_transfer(&mut self, id: uuid::Uuid, reason: String) -> Task<Message> {
        self.handle_terminal_transfer(Action::Kept {
            id,
            result: Err(TransferFailure::Refused(reason)),
            note: None,
        })
    }

    fn begin_transfer(
        &mut self,
        card: CardId,
        input: PendingInput,
        source: TransferSource,
    ) -> uuid::Uuid {
        let id = uuid::Uuid::new_v4();
        self.terminal_ui.transfers.insert(
            id,
            Transfer {
                card,
                input: Some(input),
                cancellation: Arc::default(),
                source,
            },
        );
        id
    }

    /// Whether a paste or dropped file is still on its way to `card`, with
    /// what was typed after it waiting behind it.
    pub(super) fn has_terminal_transfer(&self, card: CardId) -> bool {
        self.terminal_ui
            .transfers
            .values()
            .any(|transfer| transfer.card == card)
    }

    fn transfer_is_live(&self, transfer: &Transfer) -> bool {
        self.live_transfer_terminal(transfer.card)
            .is_some_and(|handle| {
                transfer
                    .input
                    .as_ref()
                    .is_some_and(|input| input.belongs_to(handle))
            })
    }

    pub(super) fn cancel_stale_terminal_transfers(&mut self) {
        let stale: Vec<_> = self
            .terminal_ui
            .transfers
            .iter()
            .filter(|(_, transfer)| !self.transfer_is_live(transfer))
            .map(|(id, _)| *id)
            .collect();
        for id in stale {
            self.terminal_ui.transfers.remove(&id);
            self.resolve_notice(NoticeKey::TerminalTransfer(id));
        }
    }

    pub(super) fn handle_terminal_transfer(&mut self, action: Action) -> Task<Message> {
        match action {
            Action::Requested(card, request) => {
                let (input, key, selection) = match request {
                    ClipboardPaste::Requested { input, key } => (input, key, false),
                    ClipboardPaste::Selection { input } => (input, None, true),
                    ClipboardPaste::Interrupted => {
                        self.cancel_stale_terminal_transfers();
                        return Task::none();
                    }
                };
                if !self
                    .live_transfer_terminal(card)
                    .is_some_and(|handle| input.belongs_to(handle))
                {
                    input.discard();
                    return Task::none();
                }
                let contents = if selection {
                    // Always text, and nothing to say when there is none.
                    clipboard::read_primary().map(|text| Ok(text.map(Clipboard::Text)))
                } else {
                    let remote = self
                        .card_endpoint(card)
                        .map_or(true, |endpoint| endpoint.is_remote());
                    read_clipboard(remote, key.is_none())
                };
                let id = self.begin_transfer(card, input, TransferSource::PastedImage);
                contents.map(move |contents| {
                    cosmic::Action::App(Message::TerminalTransfer(Action::Read {
                        id,
                        key: key.clone(),
                        contents,
                    }))
                })
            }
            Action::Read { id, key, contents } => {
                self.cancel_stale_terminal_transfers();
                let Some(transfer) = self.terminal_ui.transfers.get_mut(&id) else {
                    return Task::none();
                };
                match contents {
                    Ok(Some(Clipboard::Image(image))) => {
                        let cancellation = transfer.cancellation.clone();
                        let card = transfer.card;
                        if let Err(reason) = self.transfer_destination(card) {
                            return self.refuse_transfer(id, reason);
                        }
                        self.announce_transfer(id, None);
                        transfer_task(id, move |progress| {
                            let path = clipboard_image::stage_for_terminal(
                                &image,
                                &mut |received, total| progress(received, total, None),
                                &cancellation,
                            )?;
                            Ok((
                                Dropped::Items(vec![Item::File(path)]).insertion(Spelling::Shell),
                                Vec::new(),
                            ))
                        })
                    }
                    Ok(Some(Clipboard::Files(dropped))) => {
                        self.transfer_files(id, dropped, TransferSource::CopiedFiles)
                    }
                    Ok(Some(Clipboard::Text(text))) => {
                        let transfer = self
                            .terminal_ui
                            .transfers
                            .remove(&id)
                            .expect("active paste");
                        let card = transfer.card;
                        let input = transfer.finish();
                        // Apply the same input gates as an ordinary terminal paste at delivery.
                        match self.hold(Message::TerminalFind(terminal_ui::Action::Paste(
                            card, text,
                        ))) {
                            ControlFlow::Continue(Message::TerminalFind(
                                terminal_ui::Action::Paste(card, text),
                            )) => {
                                self.terminal_ui.context = None;
                                self.paste_terminal_text(card, text, Some(&input))
                            }
                            ControlFlow::Break(task) => {
                                input.discard_following();
                                self.report_terminal_input(
                                    card,
                                    TerminalRequest::Paste,
                                    input.release(),
                                );
                                task
                            }
                            ControlFlow::Continue(_) => {
                                unreachable!("admission preserves terminal text paste")
                            }
                        }
                    }
                    Ok(None) | Err(_) if key.is_some() => {
                        let transfer = self
                            .terminal_ui
                            .transfers
                            .remove(&id)
                            .expect("active paste");
                        let card = transfer.card;
                        self.report_terminal_input(
                            card,
                            TerminalRequest::Input,
                            transfer.finish().key(key.expect("held keystroke")),
                        );
                        Task::none()
                    }
                    result => {
                        let transfer = self
                            .terminal_ui
                            .transfers
                            .remove(&id)
                            .expect("active paste");
                        let card = transfer.card;
                        let input = transfer.finish();
                        if let Err(error) = result {
                            let discarded = input.discard_following();
                            self.status = Some(TransientNotice::error(
                                Raised::Asked,
                                with_discard_notice(
                                    format!("{error}. Copy it again, then paste."),
                                    discarded,
                                ),
                            ));
                        }
                        self.report_terminal_input(card, TerminalRequest::Paste, input.release());
                        Task::none()
                    }
                }
            }
            Action::Progress {
                id,
                received,
                total,
                file,
            } => {
                self.announce_transfer(id, Some((received, total, file.as_deref())));
                Task::none()
            }
            Action::Kept { id, result, note } => {
                self.cancel_stale_terminal_transfers();
                let Some(transfer) = self.terminal_ui.transfers.remove(&id) else {
                    return Task::none();
                };
                self.resolve_notice(NoticeKey::TerminalTransfer(id));
                let (card, source) = (transfer.card, transfer.source);
                let input = transfer.finish();
                match result {
                    Ok(text) => {
                        let discarded = note.is_some() && input.discard_following();
                        let delivered = if text.is_empty() {
                            input.release()
                        } else {
                            input.paste(text, PasteOrigin::Drop)
                        };
                        if delivered.is_ok()
                            && let Some(note) = note
                        {
                            self.status = Some(TransientNotice::warning(
                                Raised::Asked,
                                with_discard_notice(note, discarded),
                            ));
                        }
                        self.report_terminal_input(card, source.request(), delivered);
                    }
                    Err(error) => {
                        let discarded = input.discard_following();
                        let _ = input.release();
                        self.status = Some(match error {
                            TransferFailure::Refused(reason) => TransientNotice::error(
                                Raised::Asked,
                                with_discard_notice(reason, discarded),
                            ),
                            TransferFailure::Failed(cause) => TransientNotice::failure(
                                Raised::Asked,
                                with_discard_notice(
                                    format!(
                                        "Couldn't send {} to {}.",
                                        source.label(),
                                        self.terminal_notice_pane(card)
                                    ),
                                    discarded,
                                ),
                                cause,
                            ),
                        });
                    }
                }
                Task::none()
            }
        }
    }

    pub(super) fn handle_terminal_drop(
        &mut self,
        card: CardId,
        payload: Payload,
        input: PendingInput,
    ) -> Task<Message> {
        if !self
            .live_transfer_terminal(card)
            .is_some_and(|handle| input.belongs_to(handle))
        {
            input.discard();
            return Task::none();
        }
        // A device's shell can only open the copies made on the device.
        let dropped = payload.decode();
        let focus = cosmic::task::message(Message::FocusCard(card));
        if self
            .card_endpoint(card)
            .map_or(true, |endpoint| endpoint.is_remote())
            && let Dropped::Items(items) = &dropped
            && items.iter().any(|item| matches!(item, Item::File(_)))
        {
            let id = self.begin_transfer(card, input, TransferSource::DroppedFiles);
            return Task::batch([
                self.transfer_files(id, dropped, TransferSource::DroppedFiles),
                focus,
            ]);
        }

        let insertion = dropped.insertion(Spelling::Shell);
        let refusal = insertion.refusal();
        let result = if insertion.text.is_empty() {
            input.release()
        } else {
            input.paste(insertion.text, PasteOrigin::Drop)
        };
        if let Err(error) = result {
            self.report_terminal_request_failure(card, TerminalRequest::Drop, error);
        } else {
            self.terminal_took_request(card);
            if let Some(refusal) = refusal {
                self.status = Some(TransientNotice::warning(Raised::Asked, refusal));
            }
        }
        // A drop is aimed the way a click is, so typing carries on in
        // the pane the drop landed in.
        focus
    }

    fn transfer_files(
        &mut self,
        id: uuid::Uuid,
        dropped: Dropped,
        source: TransferSource,
    ) -> Task<Message> {
        let transfer = self
            .terminal_ui
            .transfers
            .get_mut(&id)
            .expect("active file transfer");
        transfer.source = source;
        let cancellation = transfer.cancellation.clone();
        let card = transfer.card;
        if let Err(reason) = self.transfer_destination(card) {
            return self.refuse_transfer(id, reason);
        }
        self.announce_transfer(id, None);
        transfer_task(id, move |progress| {
            let Dropped::Items(items) = dropped else {
                unreachable!("only a list of files needs sending");
            };
            let mut left_out = Vec::new();
            let mut sent = Vec::with_capacity(items.len());
            for item in items {
                cancellation.check()?;
                let Item::File(path) = item else {
                    sent.push(item);
                    continue;
                };
                let name = path
                    .file_name()
                    .unwrap_or(path.as_os_str())
                    .to_string_lossy();
                match send_file(
                    &path,
                    &mut |received, total| progress(received, total, Some(&name)),
                    &cancellation,
                ) {
                    Ok(copy) => sent.push(Item::File(copy)),
                    Err(reason) => {
                        left_out.push(format!("{name}: {}", reason.trim_end_matches('.')))
                    }
                }
            }
            Ok((Dropped::Items(sent).insertion(Spelling::Shell), left_out))
        })
    }

    fn announce_transfer(&mut self, id: uuid::Uuid, progress: Option<(u64, u64, Option<&str>)>) {
        let (Some(device), Some(transfer)) = (
            crate::device::selected(),
            self.terminal_ui.transfers.get(&id),
        ) else {
            return;
        };
        let label = transfer.source.label();
        let detail = progress.map_or_else(String::new, |(received, total, file)| {
            const MIB: f64 = 1024.0 * 1024.0;
            let amount = format!(
                "{:.1} of {:.1} MiB",
                received as f64 / MIB,
                total as f64 / MIB
            );
            match file {
                Some(name) => format!(" {amount} sent for {name}."),
                None => format!(" {amount} sent."),
            }
        });
        let key = NoticeKey::TerminalTransfer(id);
        let message = format!(
            "Sending {label} to {}…{detail} The path will be pasted when the transfer finishes.",
            device.name
        );
        if progress.is_none() {
            self.report_notice(TransientNotice::progress(Raised::Asked, key, message));
        } else if let Some(entry) = self
            .notices
            .entries
            .iter_mut()
            .find(|entry| entry.notice.key.as_ref() == Some(&key))
        {
            // Keep the notice's identity so Dismiss still addresses it as the bytes change.
            entry.notice.message = message;
        }
    }

    /// Reports `request`'s input to `card`, if its terminal refused it.
    pub(super) fn report_terminal_input(
        &mut self,
        card: CardId,
        request: TerminalRequest,
        result: Result<(), crate::terminal::TerminalSendError>,
    ) {
        match result {
            Ok(()) => self.terminal_took_request(card),
            Err(error) => self.report_terminal_request_failure(card, request, error),
        }
    }
}

fn with_discard_notice(mut message: String, discarded: bool) -> String {
    if discarded {
        message.push_str(" Input typed during the paste was cleared.");
    }
    message
}

fn send_file(
    path: &Path,
    progress: clipboard_image::Progress<'_>,
    cancellation: &Cancellation,
) -> Result<PathBuf, String> {
    if path.is_dir() {
        return Err("only files can be sent to another computer".into());
    }
    clipboard_image::send_for_terminal(path, progress, cancellation)
}

type Progress<'a> = &'a mut dyn FnMut(u64, u64, Option<&str>);

fn transfer_task(
    id: uuid::Uuid,
    keep: impl FnOnce(Progress<'_>) -> Result<(Insertion, Vec<String>), String> + Send + 'static,
) -> Task<Message> {
    cosmic::task::stream(iced::stream::channel(
        8,
        move |mut output: iced::futures::channel::mpsc::Sender<Message>| async move {
            let (reports, mut receiver) = tokio::sync::mpsc::channel(1);
            let work = tokio::task::spawn_blocking(move || {
                let mut last = None::<Instant>;
                keep(&mut |received, total, file| {
                    let now = Instant::now();
                    if total >= 1024 * 1024
                        && (received == total
                            || last.is_none_or(|last| {
                                now.duration_since(last) >= Duration::from_millis(250)
                            }))
                    {
                        last = Some(now);
                        let _ = reports.try_send(Action::Progress {
                            id,
                            received,
                            total,
                            file: file.map(str::to_owned),
                        });
                    }
                })
            });
            while let Some(report) = receiver.recv().await {
                if output
                    .send(Message::TerminalTransfer(report))
                    .await
                    .is_err()
                {
                    return;
                }
            }
            let kept = work
                .await
                .map_err(|error| format!("Couldn't keep the pasted copy: {error}"))
                .and_then(|kept| kept);
            let (result, note) = match kept {
                Ok((insertion, left_out)) => {
                    let left_out = (!left_out.is_empty())
                        .then(|| format!("Left out {}.", left_out.join("; ")));
                    let note = match (insertion.refusal(), left_out) {
                        (Some(refusal), Some(left_out)) => Some(format!("{refusal} {left_out}")),
                        (refusal, left_out) => refusal.or(left_out),
                    };
                    (Ok(insertion.text), note)
                }
                Err(error) => (Err(TransferFailure::Failed(error)), None),
            };
            let _ = output
                .send(Message::TerminalTransfer(Action::Kept { id, result, note }))
                .await;
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_terminal_drop_holds_a_key_from_the_same_widget_event_batch() {
        use cosmic::iced::advanced::{Layout, Shell, clipboard, layout, widget::Tree};
        use cosmic::iced::clipboard::dnd::{DndEvent, OfferEvent};
        use cosmic::iced::{Event, Rectangle, Size, keyboard::key, mouse};

        let mut app = super::super::tests::context_inspector_test_app(true);
        app.refresh_ui.focused = true;
        let card = app.workspace.focused().unwrap();
        let CardKind::Terminal(session) = &app.card_state(card).unwrap().kind else {
            panic!("terminal fixture");
        };
        let (handle, _receiver) =
            cagents_terminal_client::HostedTerminalHandle::blocked_commands_for_test(session.id);
        let terminal = TerminalSurface::from(handle);
        app.cards
            .insert(card, CardRuntime::Terminal(terminal.clone()));

        let renderer = super::super::tests::headless_renderer();
        let size = Size::new(900.0, 600.0);
        let mut pane = app.card_view(card, true, false);
        let mut tree = Tree::new(pane.as_widget());
        let node =
            pane.as_widget_mut()
                .layout(&mut tree, &renderer, &layout::Limits::new(size, size));
        let layout = Layout::new(&node);
        let mut destinations = clipboard::DndDestinationRectangles::new();
        pane.as_widget()
            .drag_destinations(&tree, layout, &renderer, &mut destinations);
        let destinations = destinations.into_rectangles();
        let [destination] = destinations.as_slice() else {
            panic!("expected one terminal drop target");
        };
        let id = Some(destination.id);
        let mut messages = Vec::new();
        let mut update = |event| {
            let mut shell = Shell::new(&mut messages);
            pane.as_widget_mut().update(
                &mut tree,
                &event,
                layout,
                mouse::Cursor::Unavailable,
                &renderer,
                &mut clipboard::Null,
                &mut shell,
                &Rectangle::with_size(size),
            );
            shell.is_event_captured()
        };
        update(Event::Dnd(DndEvent::Offer(
            id,
            OfferEvent::Motion {
                x: destination.rectangle.x + 1.0,
                y: destination.rectangle.y + 1.0,
            },
        )));
        update(Event::Dnd(DndEvent::Offer(id, OfferEvent::Drop)));
        update(Event::Dnd(DndEvent::Offer(
            id,
            OfferEvent::Data {
                data: b"file:///tmp/report.txt\r\n".to_vec(),
                mime_type: URI_LIST.into(),
            },
        )));
        let key_captured = update(Event::Keyboard(
            super::super::tests::KeyPress::named(key::Named::Enter)
                .code(key::Code::Enter)
                .event(),
        ));

        assert!(
            messages
                .iter()
                .any(|message| matches!(message, Message::TerminalDropped { .. }))
        );
        assert!(key_captured, "the following key must queue at the widget");
        assert!(terminal.interrupt_pending_input());
    }

    /// Files for a pane on another device are refused before anything is
    /// staged or sent, and the pane gets its input back.
    #[test]
    fn a_pane_on_another_device_refuses_files_without_sending_them() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        let CardKind::Terminal(session) = &app.card_state(card).unwrap().kind else {
            panic!("terminal fixture");
        };
        let (handle, _receiver) =
            cagents_terminal_client::HostedTerminalHandle::blocked_commands_for_test(session.id);
        let terminal = TerminalSurface::from(handle);
        app.cards
            .insert(card, CardRuntime::Terminal(terminal.clone()));
        super::super::device_keys::place_card_on(&mut app, card, super::super::device_keys::away());

        let id = app.begin_transfer(
            card,
            terminal.reserve_input().unwrap(),
            TransferSource::DroppedFiles,
        );
        drop(app.transfer_files(
            id,
            Dropped::Items(vec![Item::File("/tmp/report.txt".into())]),
            TransferSource::DroppedFiles,
        ));
        assert!(app.terminal_ui.transfers.is_empty());
        assert!(!app.notice_stands(NoticeKey::TerminalTransfer(id)));
        assert!(app.status.as_ref().is_some_and(|status| {
            status
                .message
                .starts_with("Files and images can't be sent to another computer's terminal")
        }));
        // The reservation was released, so the pane takes input again.
        drop(terminal.reserve_input().unwrap());
    }

    #[test]
    fn copied_file_lists_keep_the_drop_parser_and_its_file_order() {
        let FileList(dropped) = FileList::try_from((
            b"# copied files\r\nfile:///tmp/first%20file\r\nfile:///tmp/second\r\n".to_vec(),
            URI_LIST.into(),
        ))
        .unwrap();
        assert_eq!(
            dropped,
            Dropped::Items(vec![
                Item::File("/tmp/first file".into()),
                Item::File("/tmp/second".into()),
            ])
        );
        assert!(
            FileList::try_from((b"https://example.test/notes\n".to_vec(), URI_LIST.into()))
                .is_err()
        );
    }

    #[test]
    fn a_text_reply_cannot_open_a_paste_confirmation_over_another_dialog() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        let CardKind::Terminal(session) = &app.card_state(card).unwrap().kind else {
            panic!("terminal fixture");
        };
        let (handle, _receiver) =
            cagents_terminal_client::HostedTerminalHandle::blocked_commands_for_test(session.id);
        let terminal = TerminalSurface::from(handle);
        app.cards
            .insert(card, CardRuntime::Terminal(terminal.clone()));
        let input = terminal.reserve_input().unwrap();
        let id = app.begin_transfer(card, input.clone(), TransferSource::PastedImage);
        app.settings.confirm_multiline_paste = true;
        app.settings_ui.reset_confirm = true;

        drop(app.handle_terminal_transfer(Action::Read {
            id,
            key: None,
            contents: Ok(Some(Clipboard::Text("first line\nsecond line".into()))),
        }));
        assert!(app.terminal_ui.paste.is_none());
        assert!(app.terminal_ui.transfers.is_empty());
        assert!(!input.belongs_to(&terminal));
    }

    /// A middle click reads the primary selection and nothing else, and with
    /// nothing selected gives its place in the input up without a word.
    #[test]
    fn a_middle_click_reads_the_primary_selection_alone() {
        use iced::futures::StreamExt;

        let mut app = super::super::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        let CardKind::Terminal(session) = &app.card_state(card).unwrap().kind else {
            panic!("terminal fixture");
        };
        let (handle, _receiver) =
            cagents_terminal_client::HostedTerminalHandle::blocked_commands_for_test(session.id);
        let terminal = TerminalSurface::from(handle);
        app.cards
            .insert(card, CardRuntime::Terminal(terminal.clone()));
        let input = terminal.reserve_input().unwrap();
        let action = Action::Requested(
            card,
            ClipboardPaste::Selection {
                input: input.clone(),
            },
        );
        assert!(action.is_user_action());
        app.status = None;
        let task = app.handle_terminal_transfer(action);
        let mut stream = iced::runtime::task::into_stream(task).unwrap();
        iced::futures::executor::block_on(async {
            let Some(iced::runtime::Action::Clipboard(clipboard::Action::Read {
                target: iced::advanced::clipboard::Kind::Primary,
                channel,
            })) = stream.next().await
            else {
                panic!("the selection is read first");
            };
            channel.send(Ok(None)).unwrap();
            let Some(iced::runtime::Action::Output(cosmic::Action::App(
                Message::TerminalTransfer(read),
            ))) = stream.next().await
            else {
                panic!("nothing else is read");
            };
            assert!(matches!(
                read,
                Action::Read {
                    key: None,
                    contents: Ok(None),
                    ..
                }
            ));
            drop(app.handle_terminal_transfer(read));
        });
        assert!(app.terminal_ui.transfers.is_empty());
        assert!(app.status.is_none());
        assert!(!input.belongs_to(&terminal));
    }

    #[test]
    fn a_replaced_terminal_discards_a_pending_clipboard_reply() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        let CardKind::Terminal(session) = &app.card_state(card).unwrap().kind else {
            panic!("terminal fixture");
        };
        let terminal = session.id;
        let surface = || {
            let (handle, receiver) =
                cagents_terminal_client::HostedTerminalHandle::blocked_commands_for_test(terminal);
            (TerminalSurface::from(handle), receiver)
        };
        let (original, _original_receiver) = surface();
        app.cards
            .insert(card, CardRuntime::Terminal(original.clone()));
        let id = app.begin_transfer(
            card,
            original.reserve_input().unwrap(),
            TransferSource::PastedImage,
        );
        assert!(app.holds_local_files());
        let cancellation = app.terminal_ui.transfers[&id].cancellation.clone();
        let (replacement, _replacement_receiver) = surface();
        app.cards.insert(card, CardRuntime::Terminal(replacement));
        app.settings.confirm_multiline_paste = true;

        drop(app.handle_terminal_transfer(Action::Read {
            id,
            key: None,
            contents: Ok(Some(Clipboard::Text("first line\nsecond line".into()))),
        }));
        assert!(app.terminal_ui.paste.is_none());
        assert!(app.terminal_ui.transfers.is_empty());
        assert!(!app.holds_local_files());
        assert!(cancellation.check().is_err());
    }
}
