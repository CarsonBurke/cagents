//! Fenced code in the Markdown the application renders with iced: the file
//! view's preview, a language server's hover, a pull request's discussion and
//! a plan waiting for approval.
//!
//! iced draws a fence on a fixed near-black ground in one dark palette, so in
//! the light theme the words that palette leaves unstyled took the theme's dark
//! ink on that ground and all but vanished (#3430). Here a fence sits on the
//! sunken surface the transcript's fences use, in the palette the editor's
//! syntax theme chose for the current appearance. A syntax theme the reader
//! chose that is dark in the light appearance, or light in the dark one, keeps
//! its own background instead, so the ground always suits the palette. The
//! highlighting is done where the Markdown is parsed, never while drawing.

use cosmic::{
    Element,
    iced::{self, Length, widget::text::Span},
    widget::{self, markdown},
};
use std::collections::HashMap;

use crate::{design, settings::EditorSyntaxTheme};

/// The longest fence highlighted; a longer one is drawn plain.
const HIGHLIGHT_LIMIT: usize = 64 * 1024;

/// Every highlighted fence of some Markdown, in both palettes of one syntax
/// theme.
#[derive(Debug, Default)]
pub struct Fences {
    theme: Option<EditorSyntaxTheme>,
    /// The ground each palette needs instead of the sunken surface, if any.
    papers: [Option<Paper>; 2],
    blocks: HashMap<blake3::Hash, Fence>,
}

/// A palette's own background and default ink, for a palette that would not
/// read on the appearance's sunken surface.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Paper {
    background: iced::Color,
    ink: iced::Color,
}

impl Paper {
    /// The paper `theme`'s palette for the `dark` appearance is drawn on, if
    /// that palette is not of the appearance: Mocha in the light appearance,
    /// say. Choosing to match the app, the default, never needs one.
    fn of(theme: EditorSyntaxTheme, dark: bool) -> Option<Self> {
        let settings = &crate::diff_view::syntect_theme(theme, dark).settings;
        let color = |color: two_face::re_exports::syntect::highlighting::Color| {
            iced::Color::from_rgba8(color.r, color.g, color.b, f32::from(color.a) / 255.0)
        };
        let paper = Self {
            background: color(settings.background?),
            ink: color(settings.foreground?),
        };
        let palette_dark = paper.background.relative_luminance() < paper.ink.relative_luminance();
        (palette_dark != dark).then_some(paper)
    }
}

/// One fence's spans, indexed by whether the appearance is dark.
#[derive(Debug)]
struct Fence([Box<[Span<'static>]>; 2]);

impl Fences {
    /// Makes these the fences of `documents` in `theme`.
    ///
    /// A fence that was here already, in the same theme, is kept rather than
    /// highlighted again, so editing a document costs only the fences the edit
    /// changed; one no longer in `documents` is dropped.
    pub fn sync<'a>(
        &mut self,
        theme: EditorSyntaxTheme,
        documents: impl IntoIterator<Item = &'a [markdown::Item]>,
    ) {
        let mut previous = std::mem::take(&mut self.blocks);
        if self.theme.replace(theme) != Some(theme) {
            previous.clear();
            self.papers = [false, true].map(|dark| Paper::of(theme, dark));
        }
        for items in documents {
            code_blocks(items, &mut |language, code| {
                let key = key(language, code);
                if self.blocks.contains_key(&key) {
                    return;
                }
                if let Some(fence) = previous
                    .remove(&key)
                    .or_else(|| Fence::highlight(language, code, theme))
                {
                    self.blocks.insert(key, fence);
                }
            });
        }
    }

    /// Drops every fence, for Markdown that is gone.
    pub fn clear(&mut self) {
        self.blocks.clear();
    }

    /// How many fences are highlighted.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.blocks.len()
    }

    /// The theme these fences were highlighted in, if any.
    pub fn theme(&self) -> Option<EditorSyntaxTheme> {
        self.theme
    }

    /// Draws a fence: highlighted if it is one of these, plain otherwise.
    pub fn view<'a, Message: 'a>(
        &'a self,
        settings: markdown::Settings,
        language: Option<&str>,
        code: &'a str,
    ) -> Element<'a, Message> {
        let palette = usize::from(cosmic::theme::is_dark());
        let spans = self
            .blocks
            .get(&key(language, code))
            .map(|fence| &fence.0[palette][..]);
        code_block(settings, spans, code, self.papers[palette])
    }
}

impl Fence {
    /// `code` highlighted in both of `theme`'s palettes, if a fence with this
    /// info string and length is highlighted at all.
    fn highlight(language: Option<&str>, code: &str, theme: EditorSyntaxTheme) -> Option<Self> {
        let language = language.and_then(fence_language)?;
        if code.len() > HIGHLIGHT_LIMIT {
            return None;
        }
        let mut highlighter = crate::diff_view::SnippetHighlighter::new(language, theme);
        let mut palettes: [Vec<Span<'static>>; 2] = Default::default();
        for (index, line) in body(code).split_inclusive('\n').enumerate() {
            let syntax = highlighter.line(line);
            let text = line
                .strip_suffix("\r\n")
                .or_else(|| line.strip_suffix('\n'))
                .unwrap_or(line);
            for (spans, syntax) in palettes.iter_mut().zip(&syntax) {
                if index > 0 {
                    spans.push(Span::new("\n"));
                }
                spans.extend(
                    crate::diff_view::syntax_spans(text, syntax)
                        .into_iter()
                        .map(Span::to_static),
                );
            }
        }
        Some(Self(palettes.map(Vec::into_boxed_slice)))
    }
}

/// Draws Markdown whose fences are `fences`.
pub fn view<'a>(
    items: &'a [markdown::Item],
    settings: markdown::Settings,
    fences: &'a Fences,
) -> Element<'a, markdown::Uri> {
    markdown::view_with(items, settings, &Viewer(fences))
}

/// Draws Markdown with its fences drawn by [`Fences::view`].
pub struct Viewer<'a>(pub &'a Fences);

impl<'a> markdown::Viewer<'a, markdown::Uri, cosmic::Theme, cosmic::Renderer> for Viewer<'a> {
    fn on_link_click(uri: markdown::Uri) -> markdown::Uri {
        uri
    }

    fn code_block(
        &self,
        settings: markdown::Settings,
        language: Option<&'a str>,
        code: &'a str,
        _lines: &'a [markdown::Text],
    ) -> Element<'a, markdown::Uri> {
        self.0.view(settings, language, code)
    }
}

/// A fence on the sunken surface, or on `paper` if its palette needs one, set
/// in `spans` or else in plain ink, with a line too long for the width
/// scrolling sideways rather than wrapping.
fn code_block<'a, Message: 'a>(
    settings: markdown::Settings,
    spans: Option<&'a [Span<'a>]>,
    code: &'a str,
    paper: Option<Paper>,
) -> Element<'a, Message> {
    let text: Element<'a, Message> = match spans {
        Some(spans) => iced::widget::rich_text(spans)
            .font(settings.style.code_block_font)
            .size(settings.code_size)
            .wrapping(iced::widget::text::Wrapping::None)
            .into(),
        None => widget::text(body(code))
            .font(settings.style.code_block_font)
            .size(settings.code_size)
            .wrapping(iced::widget::text::Wrapping::None)
            .into(),
    };
    widget::container(
        widget::scrollable(widget::container(text).padding([design::space::S, design::space::M]))
            .direction(iced::widget::scrollable::Direction::Horizontal(
                design::scrollbar(),
            )),
    )
    .width(Length::Fill)
    .class(match paper {
        None => design::surface(Some(design::sunken), [design::RADIUS_S; 4], true),
        Some(paper) => cosmic::theme::Container::custom(move |theme| widget::container::Style {
            background: Some(paper.background.into()),
            text_color: Some(paper.ink),
            border: iced::Border {
                radius: design::RADIUS_S.into(),
                width: design::BORDER_WIDTH,
                color: design::hairline(theme),
            },
            ..Default::default()
        }),
    })
    .into()
}

/// Calls `visit` with the info string and code of every fence in `items`,
/// including those in lists, quotes and tables, in reading order.
pub fn code_blocks<'a>(
    items: &'a [markdown::Item],
    visit: &mut impl FnMut(Option<&'a str>, &'a str),
) {
    for item in items {
        match item {
            markdown::Item::CodeBlock { language, code, .. } => visit(language.as_deref(), code),
            markdown::Item::List { bullets, .. } => {
                for bullet in bullets {
                    let (markdown::Bullet::Point { items } | markdown::Bullet::Task { items, .. }) =
                        bullet;
                    code_blocks(items, visit);
                }
            }
            markdown::Item::Quote(items) => code_blocks(items, visit),
            markdown::Item::Table { columns, rows } => {
                for column in columns {
                    code_blocks(&column.header, visit);
                }
                for row in rows {
                    for cell in &row.cells {
                        code_blocks(cell, visit);
                    }
                }
            }
            _ => {}
        }
    }
}

/// The language a fence's info string names: its first word.
///
/// What follows the language is for whatever runs the block - `rust,ignore`,
/// `ts title="x.ts"` - and is neither a grammar to look up nor a caption.
pub fn fence_language(info: &str) -> Option<&str> {
    info.split(|character: char| character == ',' || character.is_whitespace())
        .find(|word| !word.is_empty())
}

/// A fence's code without the line ending its last line, which would otherwise
/// draw an empty line at the bottom of the block.
fn body(code: &str) -> &str {
    code.strip_suffix('\n')
        .map(|code| code.strip_suffix('\r').unwrap_or(code))
        .unwrap_or(code)
}

fn key(language: Option<&str>, code: &str) -> blake3::Hash {
    let mut hasher = blake3::Hasher::new();
    hasher.update(language.unwrap_or_default().as_bytes());
    hasher.update(&[0]);
    hasher.update(code.as_bytes());
    hasher.finalize()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(text: &str) -> Vec<markdown::Item> {
        markdown::parse(text).collect()
    }

    fn spans(fences: &Fences, language: &str, code: &str, dark: bool) -> *const Span<'static> {
        fences.blocks[&key(Some(language), code)].0[usize::from(dark)].as_ptr()
    }

    /// #3430: in the light theme the words of `cargo clean && cargo build`
    /// that the palette leaves unstyled were drawn in dark ink on a
    /// near-black ground, at about 1:1.
    ///
    /// The bar is 3:1 rather than 4.5:1 because the palettes are the editor's
    /// own: the light one sets an operator at about 4.4:1 on this ground, as
    /// it does in the transcript's fences.
    #[test]
    fn every_word_of_a_fence_reads_on_its_ground_in_either_appearance() {
        let items = parsed(
            "```sh\ncargo clean && cargo build --locked\n```\n\n```rust\nfn main() { let answer = \"42\"; }\n```\n",
        );
        for &syntax in EditorSyntaxTheme::ALL {
            let mut fences = Fences::default();
            fences.sync(syntax, [&items[..]]);
            for (theme, dark) in [
                (cosmic::Theme::light(), false),
                (cosmic::Theme::dark(), true),
            ] {
                let (ground, ink) = fences.papers[usize::from(dark)].map_or_else(
                    || (design::sunken(&theme), theme.current_container().on.into()),
                    |paper| (paper.background, paper.ink),
                );
                for fence in fences.blocks.values() {
                    for span in fence.0[usize::from(dark)].iter() {
                        if span.text.trim().is_empty() {
                            continue;
                        }
                        let contrast = span.color.unwrap_or(ink).relative_contrast(ground);
                        assert!(
                            contrast >= 3.0,
                            "{:?} at {contrast:.2}:1 in {syntax:?} when {}",
                            span.text,
                            if dark { "dark" } else { "light" }
                        );
                    }
                }
            }
        }
        let mut fences = Fences::default();
        fences.sync(EditorSyntaxTheme::Auto, [&items[..]]);
        assert_eq!(
            fences.papers,
            [None, None],
            "matching the app draws on the sunken surface"
        );
    }

    #[test]
    fn fences_anywhere_in_a_document_are_highlighted_once_and_kept_across_edits() {
        let kept = "let kept = 1;\n";
        let mut fences = Fences::default();
        let before = parsed(&format!(
            "```rust\n{kept}```\n\n- item\n\n  ```sh\n  echo listed\n  ```\n\n> ```py\n> quoted = 1\n> ```\n\n```\nno language\n```\n"
        ));
        fences.sync(EditorSyntaxTheme::Auto, [&before[..]]);
        assert_eq!(
            fences.blocks.len(),
            3,
            "a fence naming no language is drawn plain"
        );
        let first = spans(&fences, "rust", kept, false);

        let after = parsed(&format!(
            "# Edited\n\n```rust\n{kept}```\n\n```sh\necho new\n```\n"
        ));
        fences.sync(EditorSyntaxTheme::Auto, [&after[..]]);
        assert_eq!(
            fences.blocks.len(),
            2,
            "fences no longer in the document are dropped"
        );
        assert_eq!(
            spans(&fences, "rust", kept, false),
            first,
            "an unchanged fence is not highlighted again"
        );

        let colors = |fences: &Fences| {
            fences.blocks[&key(Some("rust"), kept)].0[0]
                .iter()
                .map(|span| span.color)
                .collect::<Vec<_>>()
        };
        let auto = colors(&fences);
        fences.sync(EditorSyntaxTheme::Mocha, [&after[..]]);
        assert_eq!(fences.theme(), Some(EditorSyntaxTheme::Mocha));
        assert_ne!(colors(&fences), auto, "a new theme highlights again");
    }

    #[test]
    fn a_fence_draws_its_lines_without_a_blank_one_after_them() {
        let items = parsed("```rust,ignore\nfn a() {}\r\nfn b() {}\n```\n");
        let mut fences = Fences::default();
        fences.sync(EditorSyntaxTheme::Auto, [&items[..]]);
        let fence = fences
            .blocks
            .values()
            .next()
            .expect("the fence is highlighted");
        for palette in &fence.0 {
            let text: String = palette.iter().map(|span| &*span.text).collect();
            assert_eq!(text, "fn a() {}\nfn b() {}");
        }
    }

    #[test]
    fn an_oversized_fence_is_drawn_plain() {
        let code = "x\n".repeat(HIGHLIGHT_LIMIT);
        let items = parsed(&format!("```rust\n{code}```\n"));
        let mut fences = Fences::default();
        fences.sync(EditorSyntaxTheme::Auto, [&items[..]]);
        assert!(fences.blocks.is_empty());
    }
}
