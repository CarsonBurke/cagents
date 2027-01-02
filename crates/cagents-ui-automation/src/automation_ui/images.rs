//! The images in a bot's instructions: what its form does with them, and how
//! they show wherever the instructions are read.
//!
//! The text names each by its `[Image N]` reference, as a message in a chat
//! does. N counts every image of the computer that keeps them, so what a
//! person reads is numbered from 1 in the order the text first names each.

use super::*;
use crate::automations::images::MAX_IMAGES;
use crate::chat::ImageReference;
use cagents_ui_kit::{
    attachment_face::{attachment_close, inline_chip_face, inline_chip_width, picture_face},
    attachment_tile,
    editor_history::bookmark::{Bookmark, move_to},
    image_references::{self, numbered_spans},
};
use std::collections::HashSet;

/// The pictures read so far, by their images' IDs: none of one that couldn't
/// be.
pub type Pictures = HashMap<Uuid, Option<widget::image::Handle>>;

fn picture(pictures: &Pictures, image: Uuid) -> Option<&widget::image::Handle> {
    pictures.get(&image)?.as_ref()
}

/// What the form says past [`MAX_IMAGES`].
fn too_many() -> String {
    format!("Instructions can have at most {MAX_IMAGES} images.")
}

/// Images on their way into the form, and where they go.
struct Awaited {
    input: Uuid,
    at: Bookmark,
    /// How many there are, once that is known.
    count: usize,
}

/// The images of a form.
#[derive(Default)]
pub(super) struct DraftImages {
    /// Every image it has had. Those its text names are in the instructions,
    /// so that cutting a passage and pasting it elsewhere moves its images.
    known: Vec<ImageReference>,
    awaited: Vec<Awaited>,
    /// Why the last ones weren't attached.
    error: Option<String>,
}

impl DraftImages {
    pub(super) fn new(images: &[ImageReference]) -> Self {
        Self {
            known: images.to_vec(),
            ..Default::default()
        }
    }

    fn numbers(&self) -> HashSet<u64> {
        self.known.iter().map(|image| image.number).collect()
    }
}

/// The images `text` names, in the order it first names each.
fn named<'a>(text: &str, images: &'a [ImageReference]) -> Vec<&'a ImageReference> {
    if images.is_empty() {
        return Vec::new();
    }
    let mut named: Vec<&ImageReference> = Vec::new();
    for (_, number) in numbered_spans(text) {
        if let Some(image) = images.iter().find(|image| image.number == number)
            && !named.iter().any(|known| known.id == image.id)
        {
            named.push(image);
        }
    }
    named
}

/// Instructions as they are read: `text` with its images numbered from 1, and
/// those images in that order. One the text doesn't name comes last rather
/// than going unseen.
pub fn numbered(text: &str, images: &[ImageReference]) -> (String, Vec<ImageReference>) {
    let mut shown = named(text, images);
    for image in images {
        if !shown.iter().any(|known| known.id == image.id) {
            shown.push(image);
        }
    }
    let mut read = String::with_capacity(text.len());
    let mut from = 0;
    for (span, number) in numbered_spans(text) {
        if let Some(at) = shown.iter().position(|image| image.number == number) {
            read.push_str(&text[from..span.start]);
            read.push_str(&format!("[Image {}]", at + 1));
            from = span.end;
        }
    }
    read.push_str(&text[from..]);
    (read, shown.into_iter().cloned().collect())
}

/// Where the keyboard stops on the picture of `image` at `place`.
pub fn picture_id(place: &str, image: Uuid) -> widget::Id {
    widget::Id::new(format!("bot-image-{place}-{image}"))
}

/// The pictures of `images` side by side, each with the number its text has
/// for it, and room for `loading` more. Nothing without any.
pub fn picture_row<'a, Message: Clone + 'static>(
    place: &str,
    images: &[ImageReference],
    pictures: &Pictures,
    loading: usize,
    open: impl Fn(usize) -> Message,
    remove: Option<&dyn Fn(Uuid) -> Message>,
) -> Option<Element<'a, Message>> {
    if images.is_empty() && loading == 0 {
        return None;
    }
    let under = |picture: Element<'a, Message>, caption: String| {
        widget::column::with_capacity(2)
            .spacing(space::XS)
            .align_x(Alignment::Center)
            .push(picture)
            .push(
                crate::design::caption(caption)
                    .class(cosmic::theme::Text::Custom(crate::design::muted_text)),
            )
            .into()
    };
    let attached = images.iter().enumerate().map(|(index, image)| {
        let removal = remove.map(|remove| remove(image.id));
        let called = format!("Image {}", index + 1);
        let caption = match pictures.get(&image.id) {
            Some(None) => format!("{called} couldn't be shown"),
            _ => called.clone(),
        };
        let tile = attachment_tile::tile(
            picture_id(place, image.id),
            picture_face(picture(pictures, image.id)),
            attachment_close(removal.clone()),
            called,
            removal,
        )
        .close_shown()
        .on_open(Some(open(index)));
        under(tile.into(), caption)
    });
    let coming = (0..loading).map(|_| under(picture_face(None), "Attaching…".into()));
    Some(
        widget::row::with_children(attached.chain(coming).collect::<Vec<_>>())
            .spacing(space::S)
            .wrap()
            .vertical_spacing(space::S)
            .into(),
    )
}

/// The pictures of instructions that are only read.
pub(super) fn read_pictures<'a>(
    place: &str,
    images: Vec<ImageReference>,
    pictures: &Pictures,
) -> Option<Element<'a, Action>> {
    picture_row(
        place,
        &images,
        pictures,
        0,
        |at| Action::OpenImage {
            images: images.clone(),
            at,
        },
        None,
    )
}

impl Draft {
    /// The images its instructions name, in the order they name them.
    pub(super) fn images(&self) -> Vec<ImageReference> {
        if self.attached.known.is_empty() {
            return Vec::new();
        }
        named(&self.prompt.text(), &self.attached.known)
            .into_iter()
            .cloned()
            .collect()
    }

    /// What is saved of them: nothing where it has none and had none.
    pub(super) fn saved_images(&self, text: &str) -> Option<Vec<ImageReference>> {
        let images: Vec<_> = named(text, &self.attached.known)
            .into_iter()
            .cloned()
            .collect();
        let had = self
            .saved
            .as_ref()
            .is_some_and(|saved| !saved.images().is_empty());
        (had || !images.is_empty()).then_some(images)
    }

    /// Whether images are still on their way into it.
    pub(super) fn attaches(&self) -> bool {
        self.attached
            .awaited
            .iter()
            .any(|awaited| awaited.count > 0)
    }

    /// Does `action` in the instructions, where a reference to an image is one
    /// piece.
    pub(super) fn write(&mut self, action: text_editor::Action) {
        let numbers = self.attached.numbers();
        if let Some(change) = image_references::perform(&mut self.prompt, &numbers, action) {
            for awaited in &mut self.attached.awaited {
                awaited.at.changed(&change);
            }
        }
    }

    /// Puts the cursor there, out of any reference it falls in.
    pub(super) fn put_cursor(&mut self, cursor: text_editor::Cursor) {
        self.prompt.move_to(cursor);
        image_references::keep_whole(
            &mut self.prompt,
            &self.attached.numbers(),
            image_references::Toward::Outward,
        );
    }

    /// Writes `images` where they were asked for.
    fn attach(&mut self, at: Bookmark, images: Vec<ImageReference>) {
        let held = self.images();
        let added = images
            .iter()
            .filter(|image| !held.iter().any(|known| known.id == image.id))
            .count();
        if held.len() + added > MAX_IMAGES {
            self.attached.error = Some(too_many());
            return;
        }
        let here = self.prompt.selection_span();
        // What it was to replace has changed since, so it goes to the cursor.
        let to = if at.valid {
            at.cursor
        } else {
            text_editor::Cursor {
                position: here.position,
                selection: None,
            }
        };
        let start = match to.selection {
            Some(anchor)
                if (anchor.line, anchor.column) < (to.position.line, to.position.column) =>
            {
                anchor
            }
            _ => to.position,
        };
        let joins = self
            .prompt
            .line(start.line)
            .and_then(|line| line.text.get(..start.column)?.chars().next_back())
            .is_some_and(|before| !before.is_whitespace());
        let mut text = String::new();
        if joins {
            text.push(' ');
        }
        for image in images {
            text.push_str(&image.token());
            text.push(' ');
            if !self.attached.known.iter().any(|known| known.id == image.id) {
                self.attached.known.push(image);
            }
        }
        let stays = here != to;
        let mut back = Bookmark::new(here);
        move_to(&mut self.prompt, to);
        let numbers = self.attached.numbers();
        let paste = text_editor::Edit::Paste(Arc::new(text));
        if let Some(change) =
            image_references::perform(&mut self.prompt, &numbers, text_editor::Action::Edit(paste))
        {
            for awaited in &mut self.attached.awaited {
                awaited.at.changed(&change);
            }
            back.changed(&change);
            if stays && back.valid {
                move_to(&mut self.prompt, back.cursor);
            }
        }
    }

    /// Takes an image out of the instructions, wherever they name it, with the
    /// space that set each reference apart.
    fn remove_image(&mut self, id: Uuid) {
        let Some(number) = (self.attached.known.iter())
            .find(|image| image.id == id)
            .map(|image| image.number)
        else {
            return;
        };
        loop {
            let found = (0..self.prompt.line_count()).find_map(|index| {
                let line = self.prompt.line(index)?;
                let (mut span, _) =
                    numbered_spans(&line.text).find(|(_, named)| *named == number)?;
                if line.text[span.end..].starts_with(' ') {
                    span.end += 1;
                } else if line.text[..span.start].ends_with(' ') {
                    span.start -= 1;
                }
                Some((index, span))
            });
            let Some((line, span)) = found else { break };
            let at = |column| text_editor::Position { line, column };
            let mut back = Bookmark::new(self.prompt.selection_span());
            move_to(
                &mut self.prompt,
                text_editor::Cursor {
                    position: at(span.end),
                    selection: Some(at(span.start)),
                },
            );
            let gone = cagents_ui_kit::editor_history::native::edit(
                &mut self.prompt,
                text_editor::Edit::Delete,
            );
            let Some(change) = gone else { break };
            for awaited in &mut self.attached.awaited {
                awaited.at.changed(&change);
            }
            back.changed(&change);
            if back.valid {
                move_to(&mut self.prompt, back.cursor);
            }
        }
    }

    /// The images its text names, drawn there in place of their references.
    pub(super) fn image_chips(
        &self,
        pictures: &Pictures,
    ) -> Vec<crate::ui_controls::field::InlineChip<'static, Action>> {
        let images = self.images();
        if images.is_empty() {
            return Vec::new();
        }
        let text = self.prompt.text();
        let mut chips = Vec::new();
        for (index, image) in images.iter().enumerate() {
            let number = index + 1;
            let occurrences = numbered_spans(&text)
                .filter(|(_, named)| *named == image.number)
                .count();
            for occurrence in 0..occurrences {
                let remove = Action::RemoveImage(image.id);
                let tile = attachment_tile::tile(
                    widget::Id::new(format!("bot-image-chip-{}-{occurrence}", image.id)),
                    inline_chip_face(picture(pictures, image.id), number, false),
                    widget::Space::new().width(0).height(0),
                    format!("Image {number}"),
                    Some(remove),
                )
                .inline()
                .on_open(Some(Action::OpenImage {
                    images: images.clone(),
                    at: index,
                }));
                chips.push(crate::ui_controls::field::InlineChip {
                    token: image.token(),
                    label: Some(format!("Image {number}")),
                    width: inline_chip_width(number, false),
                    element: crate::interaction::tooltip_above(tile, "Preview"),
                });
            }
        }
        chips
    }

    /// The images beneath the instructions, and what is wrong with them.
    pub(super) fn image_rows(&self, pictures: &Pictures) -> Option<Element<'static, Action>> {
        let images = self.images();
        let refused = (!images.is_empty() && self.answers_any_prompts())
            .then(|| format!("{}.", crate::automations::images::ANSWERS_PROMPTS));
        let coming = self.attached.awaited.iter().map(|awaited| awaited.count);
        let row = picture_row(
            "form",
            &images,
            pictures,
            coming.sum(),
            |at| Action::OpenImage {
                images: images.clone(),
                at,
            },
            Some(&Action::RemoveImage),
        );
        let problems: Vec<_> = [self.attached.error.clone(), refused]
            .into_iter()
            .flatten()
            .collect();
        if row.is_none() && problems.is_empty() {
            return None;
        }
        Some(
            widget::column::with_capacity(3)
                .spacing(space::S)
                .width(Length::Fill)
                .push_maybe(row)
                .extend(
                    problems
                        .into_iter()
                        .map(|problem| crate::design::failure(&problem)),
                )
                .into(),
        )
    }

    /// `text` without its images, for what goes by its words.
    pub(super) fn words(&self, text: &str) -> String {
        let numbers = self.attached.numbers();
        let mut words = String::with_capacity(text.len());
        let mut from = 0;
        for (span, number) in numbered_spans(text) {
            if numbers.contains(&number) {
                words.push_str(&text[from..span.start]);
                from = span.end;
            }
        }
        words.push_str(&text[from..]);
        words
    }
}

impl State {
    /// The images of the instructions shown, whose pictures the application
    /// reads.
    pub fn shown_images(&self) -> Vec<ImageReference> {
        if let Some(draft) = &self.draft {
            return if draft.runs_command().is_some() {
                Vec::new()
            } else {
                draft.images()
            };
        }
        match &self.selected {
            Some(selected) if self.run.is_none() => selected.definition.images().to_vec(),
            _ => Vec::new(),
        }
    }

    /// What was read of them.
    pub fn set_pictures(&mut self, pictures: Pictures) {
        self.pictures = pictures;
    }

    /// The agent the form's images are for, if it takes any.
    pub fn attaches_for(&self) -> Option<Provider> {
        let draft = self.draft.as_ref()?;
        (draft.takes_images() && !self.saving()).then(|| provider(draft.provider))
    }

    /// Keeps the place of images the person is attaching, and returns what
    /// [`Action::ImagesStaged`] answers.
    pub fn await_images(&mut self) -> Option<Uuid> {
        self.attaches_for()?;
        let draft = self.draft.as_mut()?;
        draft.attached.error = None;
        let input = Uuid::new_v4();
        draft.attached.awaited.push(Awaited {
            input,
            at: Bookmark::capture(&draft.prompt),
            count: 0,
        });
        Some(input)
    }

    /// `input` turned out to be this many images, which the form then waits
    /// for. Not if it has gone, or has no room for them.
    pub fn expect_images(&mut self, input: Uuid, count: usize) -> bool {
        let Some(draft) = &mut self.draft else {
            return false;
        };
        let full = draft.images().len() + count > MAX_IMAGES;
        let Some(at) = (draft.attached.awaited.iter()).position(|it| it.input == input) else {
            return false;
        };
        if full {
            draft.attached.awaited.remove(at);
            draft.attached.error = Some(too_many());
        } else {
            draft.attached.awaited[at].count = count;
        }
        !full
    }

    /// Knows `images` by the references that text about to be pasted has.
    pub fn bring_images(&mut self, images: impl IntoIterator<Item = ImageReference>) {
        if let Some(draft) = &mut self.draft {
            for image in images {
                if !(draft.attached.known.iter()).any(|known| known.id == image.id) {
                    draft.attached.known.push(image);
                }
            }
        }
    }

    /// What is selected in the instructions, with the images it names.
    pub fn copied_instructions(&self) -> Option<(String, Vec<ImageReference>)> {
        let draft = self.draft.as_ref()?;
        let text = draft.prompt.selection()?;
        let images = named(&text, &draft.attached.known);
        let images = images.into_iter().cloned().collect();
        Some((text, images))
    }

    /// Lets go of a place nothing came to, and says why if there is more to
    /// it than the person changing their mind.
    pub fn forget_images(&mut self, input: Uuid, why: Option<String>) {
        if let Some(draft) = &mut self.draft
            && let Some(at) = (draft.attached.awaited.iter()).position(|it| it.input == input)
        {
            draft.attached.awaited.remove(at);
            if why.is_some() {
                draft.attached.error = why;
            }
        }
    }

    /// Why images can't be attached, said at the instructions.
    pub fn refuse_images(&mut self, why: String) {
        if let Some(draft) = &mut self.draft {
            draft.attached.error = Some(why);
        }
    }

    pub(super) fn images_staged(
        &mut self,
        input: Uuid,
        images: Vec<ImageReference>,
        refused: Option<String>,
    ) {
        let Some(draft) = &mut self.draft else { return };
        let Some(at) = (draft.attached.awaited.iter()).position(|it| it.input == input) else {
            return;
        };
        let awaited = draft.attached.awaited.remove(at);
        draft.attached.error = refused;
        if !images.is_empty() {
            draft.attach(awaited.at, images);
            draft.cursor_placed = true;
        }
    }

    pub(super) fn remove_image(&mut self, id: Uuid) {
        if let Some(draft) = &mut self.draft {
            draft.attached.error = None;
            draft.remove_image(id);
        }
    }
}

impl Draft {
    /// Whether the instructions are written here, for an agent that is given
    /// them.
    pub(super) fn takes_images(&self) -> bool {
        self.runs_command().is_none() && !self.answers_any_prompts()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(number: u64) -> ImageReference {
        ImageReference {
            id: Uuid::from_u128(number.into()),
            number,
            device: Uuid::from_u128(1000),
            name: format!("{number}.png"),
            sha256: "0".repeat(64),
            extension: "png".into(),
        }
    }

    fn type_in(state: &mut State, text: &str) {
        state.update(Action::Prompt(text_editor::Action::Edit(
            text_editor::Edit::Paste(Arc::new(text.into())),
        )));
    }

    fn form() -> State {
        let mut state = State::default();
        state.update(Action::New);
        state
    }

    fn text(state: &State) -> String {
        state.draft.as_ref().unwrap().prompt.text()
    }

    fn attach(state: &mut State, images: &[u64]) {
        let input = state.await_images().unwrap();
        assert!(state.expect_images(input, images.len()));
        state.update(Action::ImagesStaged {
            input,
            images: images.iter().map(|number| image(*number)).collect(),
            refused: None,
        });
    }

    fn numbers(state: &State) -> Vec<u64> {
        let images = state.shown_images().into_iter();
        images.map(|image| image.number).collect()
    }

    #[test]
    fn instructions_are_read_with_their_images_numbered_from_one() {
        let images = [image(7), image(12), image(3)];
        let (text, shown) = numbered(
            "Like [Image 12], not [Image 7]. [Image 12] is new. [Image 9]",
            &images,
        );
        assert_eq!(
            text,
            "Like [Image 1], not [Image 2]. [Image 1] is new. [Image 9]"
        );
        // One that is named nowhere is still shown, last.
        assert_eq!(shown, [image(12), image(7), image(3)]);
    }

    #[test]
    fn an_image_goes_where_it_was_attached_however_long_it_takes() {
        let mut state = form();
        type_in(&mut state, "Like this:");
        let input = state.await_images().unwrap();
        assert!(state.expect_images(input, 1));
        let refused = |state: &State| {
            let draft = state.draft.as_ref().unwrap();
            draft.definition(&state.models, &[]).unwrap_err()
        };
        assert_eq!(refused(&state), "Wait for the image to be attached");
        type_in(&mut state, " and report.");
        state.update(Action::ImagesStaged {
            input,
            images: vec![image(4)],
            refused: None,
        });
        assert_eq!(text(&state), "Like this: [Image 4]  and report.");
        assert_eq!(numbers(&state), [4]);
        assert!(!state.draft.as_ref().unwrap().attaches());
        // It comes to no other form.
        let input = state.await_images().unwrap();
        let mut other = form();
        other.update(Action::ImagesStaged {
            input,
            images: vec![image(5)],
            refused: None,
        });
        assert_eq!(text(&other), "");
    }

    #[test]
    fn cutting_an_images_reference_takes_it_out_until_it_is_pasted() {
        let mut state = form();
        type_in(&mut state, "First ");
        attach(&mut state, &[4, 5]);
        assert_eq!(text(&state), "First [Image 4] [Image 5] ");
        assert_eq!(numbers(&state), [4, 5]);
        let all = text(&state);
        state.update(Action::Prompt(text_editor::Action::SelectAll));
        assert_eq!(
            state.copied_instructions().unwrap(),
            (all.clone(), vec![image(4), image(5)])
        );
        state.update(Action::Prompt(text_editor::Action::Edit(
            text_editor::Edit::Delete,
        )));
        assert!(numbers(&state).is_empty());
        type_in(&mut state, &all);
        assert_eq!(numbers(&state), [4, 5]);
        state.update(Action::RemoveImage(image(4).id));
        assert_eq!(text(&state), "First [Image 5] ");
        assert_eq!(numbers(&state), [5]);
        // Another form knows the image only if it is brought along.
        let mut other = form();
        type_in(&mut other, "[Image 5]");
        assert!(numbers(&other).is_empty());
        other.bring_images([image(5)]);
        assert_eq!(numbers(&other), [5]);
    }

    #[test]
    fn images_alone_do_not_say_what_to_do() {
        let mut state = form();
        attach(&mut state, &[4]);
        let draft = state.draft.as_ref().unwrap();
        assert_eq!(
            draft.definition(&state.models, &[]).unwrap_err(),
            "Say what the agent should do"
        );
        assert_eq!(draft.suggested_name(), "");
    }

    #[test]
    fn instructions_take_so_many_images() {
        let mut state = form();
        attach(&mut state, &(1..=31).collect::<Vec<_>>());
        let input = state.await_images().unwrap();
        assert!(!state.expect_images(input, 2));
        let error = state.draft.as_ref().unwrap().attached.error.as_deref();
        assert_eq!(error, Some("Instructions can have at most 32 images."));
        attach(&mut state, &[40]);
        assert_eq!(numbers(&state).len(), MAX_IMAGES);
    }

    #[test]
    fn a_form_left_comes_back_with_its_images() {
        let mut state = form();
        type_in(&mut state, "Look at ");
        attach(&mut state, &[4]);
        let mut left = state.unsent();
        assert_eq!(left[0].images.as_deref(), Some(&[image(4)][..]));
        let mut next = State::default();
        next.restore_unsent(left.clone());
        next.update(Action::New);
        assert_eq!(text(&next), "Look at [Image 4] ");
        assert_eq!(numbers(&next), [4]);
        // As a version without them leaves it: the words alone.
        left[0].images = None;
        let mut next = State::default();
        next.restore_unsent(left);
        next.update(Action::New);
        assert!(numbers(&next).is_empty());
    }

    #[test]
    fn the_form_says_what_became_of_each_image() {
        use super::super::tests::Outline;
        let mut state = form();
        attach(&mut state, &[4, 5]);
        state.set_pictures(HashMap::from([(image(4).id, None)]));
        let input = state.await_images().unwrap();
        assert!(state.expect_images(input, 1));
        let drawn = Outline::of(&state, 700.0, 4000.0);
        for caption in ["Image 1 couldn't be shown", "Image 2", "Attaching…"] {
            drawn.text(caption);
        }
        // What was copied turned out to be no image.
        state.forget_images(input, Some("It wasn't attached.".into()));
        let drawn = Outline::of(&state, 700.0, 4000.0);
        assert!(!drawn.says("Attaching"));
        drawn.text("It wasn't attached.");
    }
}
