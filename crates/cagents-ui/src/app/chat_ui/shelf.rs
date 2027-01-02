//! Images that belong to no conversation, as those in a bot's instructions
//! do: their previews, and the viewer one opens in over the window. Both are
//! what a conversation's images have, addressed to a target that no pane has.
use super::images::{Gallery, ImageRef, ViewerSource};
use super::*;
use crate::app::overlay_stack::ModalLayer;
use crate::automation_ui::images::Pictures;
use crate::chat::ImageReference;

/// The widest and tallest the viewer is over the window.
const VIEWER: (f32, f32) = (1200.0, 900.0);

pub(in crate::app) struct Shelf {
    target: Target,
    thumbnails: thumbnails::Cache,
    pub(super) viewer: Option<Gallery>,
}

impl Default for Shelf {
    fn default() -> Self {
        let mut thumbnails = thumbnails::Cache::default();
        thumbnails.show_pictures(true);
        Self {
            target: Target {
                card: CardId::new(),
                generation: 0,
            },
            thumbnails,
            viewer: None,
        }
    }
}

/// A stored image as the previews and the viewer read it: by its receipt,
/// whatever its path says.
fn attachment(image: &ImageReference) -> Attachment {
    Attachment {
        path: format!("{}.{}", image.id, image.extension).into(),
        reference: Some(image.clone()),
    }
}

/// A preview of an image kept nowhere, if there is one of it.
pub(in crate::app) fn preview(bytes: &[u8]) -> Option<iced::widget::image::Handle> {
    match images::preview(bytes, thumbnails::PICTURE) {
        images::Loaded::Ready(handle) => Some(handle),
        _ => None,
    }
}

impl Shelf {
    /// Keeps previews of `images` alone, the last ones first where they are
    /// too many.
    pub(in crate::app) fn show(&mut self, images: &[ImageReference]) {
        let images: Vec<_> = images.iter().map(attachment).collect();
        self.thumbnails.sync(&images);
    }

    /// The previews of `images` read so far; none of one that can't be.
    pub(in crate::app) fn pictures(&self, images: &[ImageReference]) -> Pictures {
        images
            .iter()
            .filter_map(|image| {
                let picture = self.thumbnails.picture(&attachment(image).path)?;
                Some((image.id, picture))
            })
            .collect()
    }

    /// Whether an answer to `target` is for these images.
    pub(super) fn is(&self, target: Target) -> bool {
        self.target == target
    }

    pub(super) fn complete(&mut self, path: &Arc<PathBuf>, loaded: images::Viewed) {
        self.thumbnails.complete(path, loaded);
    }

    pub(super) fn subscriptions(&self) -> Vec<Subscription<Message>> {
        self.thumbnails.subscriptions(self.target, None)
    }

    pub(super) fn viewing(&self) -> Option<Target> {
        self.viewer.is_some().then_some(self.target)
    }
}

impl State {
    /// Notes that `text` is being copied with the `images` it names, as a
    /// draft's copy does.
    pub(in crate::app) fn note_copied_images(&mut self, text: String, images: Vec<ImageReference>) {
        let images: Vec<_> = images.iter().map(attachment).collect();
        self.copied_images = draft_images::Copied::of(text, &images);
    }

    /// The images that `text`, copied in this window, brings along.
    pub(in crate::app) fn carried_images(&self, text: &str) -> Vec<ImageReference> {
        let copied = self.copied_images.as_ref();
        copied.map_or_else(Vec::new, |copied| {
            (copied.carried(text).iter())
                .filter_map(|image| image.reference.clone())
                .collect()
        })
    }
}

impl Cagents {
    /// Opens one of `images` over the window, with the way to the others.
    pub(in crate::app) fn open_shelf_images(
        &mut self,
        images: &[ImageReference],
        at: usize,
    ) -> Task<Message> {
        let sources = images.iter().enumerate().map(|(index, image)| {
            (
                format!("Image {}", index + 1),
                ViewerSource::Attachment(attachment(image)),
            )
        });
        self.open_shelf(Gallery::standing(sources.collect(), at))
    }

    /// The same of images that are kept nowhere yet, by what they hold.
    pub(in crate::app) fn open_unkept_images(
        &mut self,
        images: Vec<Arc<[u8]>>,
        at: usize,
    ) -> Task<Message> {
        let sources = images
            .into_iter()
            .enumerate()
            .map(|(index, data)| (format!("Image {}", index + 1), ViewerSource::Bytes(data)));
        self.open_shelf(Gallery::standing(sources.collect(), at))
    }

    fn open_shelf(&mut self, gallery: Option<Gallery>) -> Task<Message> {
        let Some(mut gallery) = gallery else {
            return Task::none();
        };
        let target = self.chat_ui.shelf.target;
        gallery.opened_from(crate::interaction::key_pressed_control());
        let read = gallery.read(target);
        self.chat_ui.shelf.viewer = Some(gallery);
        self.make_image_room();
        let focus = iced::widget::operation::focus(images::viewer_focus(target.card))
            .map(cosmic::Action::App);
        Task::batch([read, focus])
    }

    pub(in crate::app) fn shelf_image_open(&self) -> bool {
        self.chat_ui.shelf.viewer.is_some()
    }

    /// Whether `message` is for the viewer, which answers while it covers the
    /// rest of the window.
    pub(in crate::app) fn shelf_image_answers(&self, message: &Message) -> bool {
        let Message::ChatUi(
            Action::CloseImage(target)
            | Action::ImageNext(target, _)
            | Action::ImageFit(target)
            | Action::ImageZoom(target, _)
            | Action::ImageExternal(target)
            | Action::FocusImage(target)
            | Action::Image(ImageRef::Viewer(target, _), _),
        ) = message
        else {
            return false;
        };
        self.chat_ui.shelf.viewing() == Some(*target)
    }

    #[cfg(test)]
    pub(in crate::app) fn shelf_image_close(&self) -> Option<Message> {
        let target = self.chat_ui.shelf.viewing()?;
        Some(Message::ChatUi(Action::CloseImage(target)))
    }

    pub(in crate::app) fn shelf_image_focus(&self) -> iced::widget::Id {
        images::viewer_focus(self.chat_ui.shelf.target.card)
    }

    pub(in crate::app) fn close_shelf_image(&mut self) -> Task<Message> {
        let Some(gallery) = self.chat_ui.shelf.viewer.take() else {
            return Task::none();
        };
        self.make_image_room();
        let back = self.focus_after_closing(ModalLayer::ShelfImage);
        match gallery
            .opener()
            .filter(|_| !crate::interaction::pointer_pressed_last())
        {
            Some(opener) => iced::widget::operation::focus(opener).map(cosmic::Action::App),
            None => back,
        }
    }

    pub(in crate::app) fn shelf_image_key(
        &mut self,
        event: &iced::keyboard::Event,
        captured: bool,
    ) -> Option<Task<Message>> {
        if captured {
            return None;
        }
        let target = self.chat_ui.shelf.viewing()?;
        self.image_key(target, event).map(|(task, _)| task)
    }

    pub(in crate::app) fn shelf_image_dialog(&self) -> Option<Element<'_, Message>> {
        let shelf = &self.chat_ui.shelf;
        let gallery = shelf.viewer.as_ref()?;
        let surface = crate::interaction::opaque(
            widget::container(gallery.pane_view(shelf.target, 0.0, true))
                .class(cosmic::theme::Container::Dialog(true))
                .padding(design::space::S)
                .width(Length::Fill)
                .height(Length::Fill)
                .max_width(VIEWER.0)
                .max_height(VIEWER.1),
        );
        Some(crate::app::dialog_ui::overlay(
            surface,
            Some(action(Action::CloseImage(shelf.target))),
            1.0,
        ))
    }
}
