//! Images put in a bot's instructions: what the person copied, chose or
//! dropped, kept where a chat's images are before the form names them, and the
//! pictures of those shown.
use super::*;
use crate::app::chat_ui::attachment_inserts::{Images, keep_images};
use crate::file_drop::{Dropped, Item, Payload, Spelling};
use cagents_ui_transcript::chat_ui::clipboard_image;
use cosmic::dialog::file_chooser::{self, FileFilter};
use cosmic::widget::text_editor;
use uuid::Uuid;

/// What the form waits for, as `input`.
#[derive(Debug, Clone)]
pub enum Brought {
    /// The image on the clipboard, if there is one.
    Copied(Uuid, Option<clipboard_image::Image>),
    /// Its text instead.
    Text(Option<String>),
    /// The files chosen, if any were.
    Chosen(Uuid, Result<Vec<PathBuf>, String>),
}

fn brought(brought: Brought) -> cosmic::Action<Message> {
    cosmic::Action::App(Message::BotImages(brought))
}

fn image_files() -> FileFilter {
    let files = FileFilter::new("Images");
    #[cfg(target_os = "macos")]
    let files = crate::chat::IMAGE_EXTENSIONS
        .iter()
        .fold(files, |files, extension| files.extension(extension));
    #[cfg(not(target_os = "macos"))]
    let files = ["image/png", "image/jpeg", "image/webp", "image/gif"]
        .into_iter()
        .fold(files, |files, kind| files.mimetype(kind));
    files
}

fn read_text() -> Task<Message> {
    iced::runtime::clipboard::read_result().map(|text| brought(Brought::Text(text.ok().flatten())))
}

async fn choose_images(input: Uuid) -> Message {
    let dialog = file_chooser::open::Dialog::new()
        .title("Attach images")
        .filter(image_files());
    let files = match dialog.open_files().await {
        Ok(response) => Ok(response
            .urls()
            .iter()
            .filter_map(|url| url.to_file_path().ok())
            .collect()),
        Err(file_chooser::Error::Cancelled) => Ok(Vec::new()),
        Err(error) => Err(error.to_string()),
    };
    Message::BotImages(Brought::Chosen(input, files))
}

/// The images among what was dropped, and the rest of it.
fn dropped_images(mut dropped: Dropped) -> (Vec<PathBuf>, Dropped) {
    let mut images = Vec::new();
    if let Dropped::Items(items) = &mut dropped {
        items.retain(|item| match item {
            Item::File(path) if crate::chat::is_image_path(path) => {
                if !images.contains(path) {
                    images.push(path.clone());
                }
                false
            }
            _ => true,
        });
    }
    (images, dropped)
}

impl Cagents {
    /// Does what the instructions' images take the application for, or hands
    /// `action` back.
    pub(super) fn bot_images(&mut self, action: Action) -> Result<Task<Message>, Action> {
        Ok(match action {
            Action::PasteInstructions => match self.automation_ui.await_images() {
                None => read_text(),
                Some(input) => {
                    iced::runtime::clipboard::read_data_result::<clipboard_image::Image>()
                        .map(move |image| brought(Brought::Copied(input, image.ok().flatten())))
                }
            },
            Action::CopyInstructions => {
                if let Some((text, images)) = self.automation_ui.copied_instructions() {
                    self.chat_ui.note_copied_images(text, images);
                }
                Task::none()
            }
            Action::AttachImages if self.choosing_bot_images => {
                self.automation_ui.refuse_images(
                    "The file chooser is already open. Choose the images there, or cancel it."
                        .into(),
                );
                Task::none()
            }
            Action::AttachImages => match self.automation_ui.await_images() {
                Some(input) => {
                    self.choosing_bot_images = true;
                    cosmic::task::future(choose_images(input))
                }
                None => Task::none(),
            },
            Action::DropInstructions(payload) => self.drop_on_instructions(&payload),
            Action::OpenImage { images, at } => self.open_shelf_images(&images, at),
            action => return Err(action),
        })
    }

    fn drop_on_instructions(&mut self, payload: &Payload) -> Task<Message> {
        let (images, rest) = dropped_images(payload.decode());
        let rest = if crate::device::is_remote() {
            rest.insertion_elsewhere(
                Spelling::Plain,
                "its bots can't open files of this computer.",
            )
        } else {
            rest.insertion(Spelling::Plain)
        };
        let refusal = rest.refusal();
        let typed = self.paste_in_instructions(rest.text);
        let kept = if images.is_empty() {
            Task::none()
        } else {
            match self.automation_ui.await_images() {
                Some(input) => self.keep_bot_images(input, images.len(), Images::Files(images)),
                None => Task::none(),
            }
        };
        if let Some(refusal) = refusal {
            self.automation_ui.refuse_images(refusal);
        }
        let focus = iced::widget::operation::focus(crate::automation_ui::draft_editor_focus_id())
            .map(cosmic::Action::App);
        Task::batch([typed, kept, focus])
    }

    fn paste_in_instructions(&mut self, text: String) -> Task<Message> {
        if text.is_empty() {
            return Task::none();
        }
        // What was copied in this window brings its images along.
        let images = self.chat_ui.carried_images(&text);
        self.automation_ui.bring_images(images);
        self.update_automation_ui(Action::Prompt(text_editor::Action::Edit(
            text_editor::Edit::Paste(Arc::new(text)),
        )))
    }

    fn keep_bot_images(&mut self, input: Uuid, count: usize, images: Images) -> Task<Message> {
        let Some(provider) = self.automation_ui.attaches_for() else {
            self.automation_ui.forget_images(input, None);
            return Task::none();
        };
        if !self.automation_ui.expect_images(input, count) {
            return Task::none();
        }
        match keep_images(images, provider) {
            Ok(kept) => cosmic::task::future(async move {
                let (images, refused) = kept.await;
                Message::AutomationUi(Action::ImagesStaged {
                    input,
                    images,
                    refused,
                })
            }),
            Err(busy) => {
                self.automation_ui.forget_images(input, Some(busy));
                Task::none()
            }
        }
    }

    pub(in crate::app) fn bot_images_brought(&mut self, brought: Brought) -> Task<Message> {
        match brought {
            Brought::Copied(input, Some(image)) => {
                self.keep_bot_images(input, 1, Images::Copied(image))
            }
            Brought::Copied(input, None) => {
                self.automation_ui.forget_images(input, None);
                read_text()
            }
            Brought::Text(text) => self.paste_in_instructions(text.unwrap_or_default()),
            Brought::Chosen(input, files) => {
                self.choosing_bot_images = false;
                match files {
                    Ok(files) if files.is_empty() => {
                        self.automation_ui.forget_images(input, None);
                        Task::none()
                    }
                    Ok(files) => self.keep_bot_images(input, files.len(), Images::Files(files)),
                    Err(why) => {
                        self.automation_ui.forget_images(input, Some(why));
                        Task::none()
                    }
                }
            }
        }
    }

    /// Reads the pictures of the images that instructions show, on the bots
    /// page and in the request under review.
    pub(in crate::app) fn show_bot_images(&mut self) {
        let shown = self.automation_ui.shown_images();
        let asked = self.automation_approval.images();
        let shelf = &mut self.chat_ui.shelf;
        let mut every = shown.clone();
        every.extend_from_slice(asked);
        // The request's last: where there are too many, those of the page
        // under it give way.
        shelf.show(&every);
        let asked = shelf.pictures(asked);
        self.automation_ui.set_pictures(shelf.pictures(&shown));
        self.automation_approval.set_pictures(asked);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_drop_gives_its_images_apart_from_what_is_written() {
        let payload = Payload::new(
            "text/uri-list".into(),
            b"file:///a/page.png\r\nfile:///a/notes.md\r\nhttps://example.com/\r\nfile:///a/page.png\r\n"
                .to_vec(),
        );
        let (images, rest) = dropped_images(payload.decode());
        assert_eq!(images, [PathBuf::from("/a/page.png")]);
        assert_eq!(
            rest.insertion(Spelling::Plain).text,
            "/a/notes.md https://example.com/ "
        );
        let text = Payload::new("text/plain".into(), b"Like /a/page.png".to_vec());
        assert!(dropped_images(text.decode()).0.is_empty());
    }
}
