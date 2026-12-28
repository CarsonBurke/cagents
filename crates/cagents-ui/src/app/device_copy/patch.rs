//! Two versions of a device copy's file, compared for drawing in the device
//! dialog: the patch between them, or what keeps them from having one.
use super::*;
use crate::repository::{DiffContent, DiffSide};
use chat_ui::patch_view;

/// Past this many bytes of patch, it is drawn in the text colour, as a long
/// patch in a conversation is.
const HIGHLIGHT_LIMIT: usize = 256 * 1024;
/// Past this many bytes of the two texts, they are listed as one hunk of
/// removed and added lines rather than compared. A device sends sides of at
/// most 2 MiB, so this only bounds a future larger limit.
const COMPARED: usize = 8 * 1024 * 1024;
/// The widest the dialog grows: a diff reads best at a code editor's width.
pub(in crate::app) const MAX_WIDTH: f32 = 1040.0;

/// A comparison read for drawing, off the update thread.
#[derive(Debug, Clone)]
pub enum Prepared {
    Patch {
        model: Arc<patch_view::PatchModel>,
        /// The patch as text, for one too irregular to draw as rows.
        text: Arc<str>,
    },
    /// Both sides hold the same text.
    Same,
    /// It has no text to compare, as the heading and detail say.
    Note { title: String, detail: String },
}

/// Reads `content` for drawing, with its syntax coloured in `theme`.
fn prepare(content: &DiffContent, path: &Path, theme: crate::settings::SyntaxTheme) -> Prepared {
    if let DiffContent::Comparison {
        old,
        new,
        old_label,
        new_label,
    } = content
        && old.is_diffable()
        && new.is_diffable()
    {
        let (before, after) = (
            old.text().unwrap_or_default(),
            new.text().unwrap_or_default(),
        );
        let text = crate::unified_diff::unified(before, after, "", COMPARED);
        if text.is_empty() {
            if before == after {
                return Prepared::Same;
            }
            // The comparison reads a last line the same whether or not a
            // newline ends it, so that is all that differs.
            let unended = if before.ends_with('\n') {
                new_label
            } else {
                old_label
            };
            return Prepared::Note {
                title: "Only the final newline changed".into(),
                detail: format!("{unended}: no newline at the end of the file"),
            };
        }
        let text: Arc<str> = text.into();
        let theme = (text.len() <= HIGHLIGHT_LIMIT).then_some(theme);
        return Prepared::Patch {
            model: Arc::new(patch_view::PatchModel::new(
                text.clone(),
                path,
                crate::chat::LineOrigin::File,
                theme,
            )),
            text,
        };
    }
    let (title, detail) = crate::repository_widget::no_text_summary(content);
    Prepared::Note { title, detail }
}

/// `before` and `after`, two versions of the file at `path` labelled so,
/// read for drawing as one comparison, off the update thread.
pub(in crate::app) fn prepare_texts(
    before: String,
    after: String,
    before_label: String,
    after_label: String,
    path: &Path,
    theme: crate::settings::SyntaxTheme,
) -> Prepared {
    let side = |text: String| DiffSide::Text {
        bytes: text.len() as u64,
        text,
        executable: false,
    };
    prepare(
        &DiffContent::Comparison {
            old: side(before),
            new: side(after),
            old_label: before_label,
            new_label: after_label,
        },
        path,
        theme,
    )
}

impl Prepared {
    /// What it adds and removes, once its patch is read.
    pub(in crate::app) fn counts(&self) -> Option<(u32, u32)> {
        match self {
            Self::Patch { model, .. } => model.counts(),
            _ => None,
        }
    }

    /// The comparison drawn `width` wide in `theme`, scrolled and expanded
    /// as `view` says, which `on_event` changes.
    pub(in crate::app) fn view<'a>(
        &'a self,
        view: &'a patch_view::ViewState,
        width: f32,
        theme: crate::settings::SyntaxTheme,
        sides: patch_view::Sides,
        on_event: impl Fn(patch_view::Event) -> Message + 'a,
    ) -> Element<'a, Message> {
        match self {
            Self::Same => design::body("Both sides hold the same text.").into(),
            Self::Note { title, detail } => widget::column::with_children(vec![
                design::heading(title.as_str()).into(),
                design::body(detail.as_str())
                    .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                    .into(),
            ])
            .spacing(space::XS)
            .into(),
            Self::Patch { model, text } => model
                .view(
                    view,
                    patch_view::Options {
                        width,
                        wrap: false,
                        theme,
                        sides,
                        asks: false,
                        place: patch_view::Place::default(),
                    },
                    on_event,
                )
                .unwrap_or_else(|| {
                    widget::text(text.as_ref())
                        .font(iced::Font::MONOSPACE)
                        .size(design::text_caption())
                        .into()
                }),
        }
    }
}

/// A newly opened diff shows the whole change, not a preview of it.
pub(in crate::app) fn opened_view() -> patch_view::ViewState {
    let mut view = patch_view::ViewState::default();
    view.apply(patch_view::Event::ShowMore);
    view
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(text: &str) -> DiffSide {
        DiffSide::Text {
            text: text.into(),
            bytes: text.len() as u64,
            executable: false,
        }
    }

    fn comparison(old: DiffSide, new: DiffSide) -> DiffContent {
        DiffContent::Comparison {
            old,
            new,
            old_label: "Index".into(),
            new_label: "Working tree".into(),
        }
    }

    #[test]
    fn a_text_change_is_drawn_as_its_patch() {
        let prepared = prepare(
            &comparison(text("one\ntwo\n"), text("one\n2\n")),
            Path::new("notes.txt"),
            crate::settings::SyntaxTheme::default(),
        );
        let Prepared::Patch { model, text } = prepared else {
            panic!("expected a patch, got {prepared:?}");
        };
        assert_eq!(&*text, "@@ -1,2 +1,2 @@\n one\n-two\n+2\n");
        assert!(!model.is_raw());
        assert_eq!(model.counts(), Some((1, 1)));
    }

    #[test]
    fn a_change_with_no_text_says_what_its_sides_are() {
        assert!(matches!(
            prepare(
                &comparison(text("same\n"), text("same\n")),
                Path::new("same.txt"),
                crate::settings::SyntaxTheme::default(),
            ),
            Prepared::Same
        ));
        let Prepared::Note { title, detail } = prepare(
            &comparison(text("small\n"), DiffSide::Oversize { bytes: 3_000_000 }),
            Path::new("big.log"),
            crate::settings::SyntaxTheme::default(),
        ) else {
            panic!("expected a note");
        };
        assert_eq!(title, "No text diff between Index and Working tree");
        assert_eq!(
            detail,
            "Index: 6 bytes of text\nWorking tree: 3000000 bytes, too large to compare"
        );
        let Prepared::Note { title, detail } = prepare(
            &comparison(text("last\n"), text("last")),
            Path::new("unended.txt"),
            crate::settings::SyntaxTheme::default(),
        ) else {
            panic!("a dropped final newline is a change");
        };
        assert_eq!(title, "Only the final newline changed");
        assert_eq!(detail, "Working tree: no newline at the end of the file");
    }
}
