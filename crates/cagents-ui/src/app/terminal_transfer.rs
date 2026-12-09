//! Clipboard images and dropped files given to a terminal pane, kept where
//! the terminal's shell runs and pasted there as paths.
//!
//! A terminal's program opens files only on the computer it runs on. An
//! image on the clipboard is no file at all, and in a device window a file
//! dropped from this computer isn't on the device. Agent CLIs such as Claude
//! Code and Codex read their own clipboard for an image on Ctrl+V, but a
//! device's can't reach this computer's clipboard. So the window keeps a copy
//! where the shell runs and pastes its path, which those CLIs attach as an
//! image and any other program reads as the file it names.

use std::path::PathBuf;

use cagents_ui_kit::file_drop::{Dropped, Item, Spelling};
use cagents_ui_terminal::ImagePaste;
use cagents_ui_transcript::chat_ui::clipboard_image::{self, Image};

use super::*;

/// The terminal process a transfer was started for. Its paste lands only if
/// the card still shows that process when the copy is kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Target {
    card: CardId,
    terminal: TerminalId,
    execution: Option<uuid::Uuid>,
    /// This transfer among any others under way, for its notice.
    transfer: uuid::Uuid,
}

#[derive(Clone, Debug)]
pub enum Action {
    /// A paste gesture that may find an image on the clipboard.
    Requested(CardId, ImagePaste),
    /// The clipboard's image, if it holds one. `key` is the Ctrl+V the
    /// terminal held back, owed to its program when there is none.
    Read {
        target: Target,
        key: Option<crate::terminal::KeyInput>,
        image: iced::runtime::clipboard::ReadResult<Image>,
    },
    /// The text naming the kept copies, and why anything was left out.
    Kept {
        target: Target,
        result: Result<String, String>,
        note: Option<String>,
    },
}

impl Action {
    /// Only a paste gesture is the person's; a reply finishes work they
    /// began. A held Ctrl+V is let through even so: it was pressed before
    /// any dialog opened, and the key is owed to the terminal's program if
    /// the clipboard holds no image.
    pub(super) fn is_user_action(&self) -> bool {
        matches!(self, Self::Requested(_, ImagePaste::WithoutText))
    }
}

impl Cagents {
    fn transfer_target(&self, card: CardId) -> Option<Target> {
        let Some(CardRuntime::Terminal(handle)) = self.cards.get(&card) else {
            return None;
        };
        (self.ended_terminal(card).is_none() && !self.terminal_close_pending(card)).then(|| {
            Target {
                card,
                terminal: handle.terminal_id(),
                execution: handle.execution_instance(),
                transfer: uuid::Uuid::new_v4(),
            }
        })
    }

    /// The terminal `target` names, if the card still shows that process.
    fn transfer_terminal(&self, target: Target) -> Option<&TerminalSurface> {
        let current = self.transfer_target(target.card)?;
        let Some(CardRuntime::Terminal(handle)) = self.cards.get(&target.card) else {
            return None;
        };
        (current.terminal == target.terminal && current.execution == target.execution)
            .then_some(handle)
    }

    pub(super) fn handle_terminal_transfer(&mut self, action: Action) -> Task<Message> {
        match action {
            Action::Requested(card, request) => {
                let Some(target) = self.transfer_target(card) else {
                    return Task::none();
                };
                let key = match request {
                    ImagePaste::WithoutText => None,
                    ImagePaste::Key(key) => Some(key),
                };
                iced::runtime::clipboard::read_data_result::<Image>().map(move |image| {
                    cosmic::Action::App(Message::TerminalTransfer(Action::Read {
                        target,
                        key: key.clone(),
                        image,
                    }))
                })
            }
            Action::Read { target, key, image } => {
                let image = match image {
                    Ok(Some(image)) => image,
                    // No image: the held Ctrl+V was the program's all along.
                    Ok(None) | Err(_) if key.is_some() => {
                        if let Some(handle) = self.transfer_terminal(target)
                            && let Some(key) = key
                            && let Err(error) = handle.key(key)
                        {
                            self.status = Some(TransientNotice::error(error.to_string()));
                        }
                        return Task::none();
                    }
                    Ok(None) => return Task::none(),
                    Err(error) => {
                        self.status = Some(TransientNotice::error(error.to_string()));
                        return Task::none();
                    }
                };
                if self.transfer_terminal(target).is_none() {
                    return Task::none();
                }
                self.announce_transfer(target, "the pasted image");
                transfer_task(target, move || {
                    let path = clipboard_image::stage_for_terminal(&image)?;
                    Ok((
                        Dropped::Items(vec![Item::File(path)]).insertion(Spelling::Shell),
                        Vec::new(),
                    ))
                })
            }
            Action::Kept {
                target,
                result,
                note,
            } => {
                self.resolve_notice(NoticeKey::TerminalTransfer(target.transfer));
                let text = match result {
                    Ok(text) => text,
                    Err(error) => {
                        self.status = Some(TransientNotice::error(error));
                        return Task::none();
                    }
                };
                let Some(handle) = self.transfer_terminal(target) else {
                    return Task::none();
                };
                if !text.is_empty()
                    && let Err(error) = handle.paste(&text, crate::terminal::PasteOrigin::Drop)
                {
                    self.status = Some(TransientNotice::error(error.to_string()));
                } else if let Some(note) = note {
                    self.status = Some(TransientNotice::warning(note));
                }
                Task::none()
            }
        }
    }

    /// Sends the files of a drop on a device window's terminal to the device,
    /// and pastes the drop with each file named by its copy's path there.
    pub(super) fn transfer_drop_to_device(
        &mut self,
        card: CardId,
        dropped: Dropped,
    ) -> Task<Message> {
        let Some(target) = self.transfer_target(card) else {
            return Task::none();
        };
        let Dropped::Items(items) = dropped else {
            unreachable!("only a drop of files needs sending");
        };
        let files = items
            .iter()
            .filter(|item| matches!(item, Item::File(_)))
            .count();
        self.announce_transfer(
            target,
            if files == 1 {
                "the dropped file"
            } else {
                "the dropped files"
            },
        );
        transfer_task(target, move || {
            let mut left_out = Vec::new();
            let sent = items
                .into_iter()
                .filter_map(|item| match item {
                    Item::File(path) => match send_file(&path) {
                        Ok(copy) => Some(Item::File(copy)),
                        Err(reason) => {
                            let name = path.file_name().unwrap_or(path.as_os_str());
                            left_out.push(format!("{}: {reason}", name.to_string_lossy()));
                            None
                        }
                    },
                    item => Some(item),
                })
                .collect();
            Ok((Dropped::Items(sent).insertion(Spelling::Shell), left_out))
        })
    }

    /// A device copy can take a while on a slow connection, so the window
    /// says what it is waiting for until the paste lands.
    fn announce_transfer(&mut self, target: Target, what: &str) {
        let Some(device) = crate::device::selected() else {
            return;
        };
        self.status = Some(TransientNotice::progress(
            NoticeKey::TerminalTransfer(target.transfer),
            format!(
                "Sending {what} to {}… Its path is pasted into the terminal when it arrives.",
                device.name
            ),
        ));
        self.report_status_notice();
    }
}

/// A folder has no single copy to name, and a device's upload store keeps
/// files only.
fn send_file(path: &std::path::Path) -> Result<PathBuf, String> {
    if !path.is_file() {
        return Err("only files can be sent to another computer".into());
    }
    clipboard_image::send_for_terminal(path)
}

/// Runs `keep` off the interface's thread: it reads files and waits on the
/// device, and answers the insertion to paste with any copies it left out.
fn transfer_task(
    target: Target,
    keep: impl FnOnce() -> Result<(cagents_ui_kit::file_drop::Insertion, Vec<String>), String>
    + Send
    + 'static,
) -> Task<Message> {
    cosmic::task::future(async move {
        let kept = tokio::task::spawn_blocking(keep)
            .await
            .map_err(|error| format!("Couldn't keep the pasted copy: {error}"))
            .and_then(|kept| kept);
        let (result, note) = match kept {
            Ok((insertion, left_out)) => {
                let left_out =
                    (!left_out.is_empty()).then(|| format!("Left out {}.", left_out.join("; ")));
                let note = match (insertion.refusal(), left_out) {
                    (Some(refusal), Some(left_out)) => Some(format!("{refusal} {left_out}")),
                    (refusal, left_out) => refusal.or(left_out),
                };
                (Ok(insertion.text), note)
            }
            Err(error) => (Err(error), None),
        };
        Message::TerminalTransfer(Action::Kept {
            target,
            result,
            note,
        })
    })
}
