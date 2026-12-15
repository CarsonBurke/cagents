//! An agent's edit to a file as a card the transcript keeps in view.
//!
//! The steps that made an edit fold into their exchange's strip, and a patch
//! is read in full where the conversation's reported edits are listed. What
//! a reader scanning the transcript wants in between is the gist: which
//! file, how much changed, and the first lines that did. A card says that
//! without being opened, and opens the full patch when pressed.
//!
//! [`Preview`] is read once per change, when its card is first drawn, and
//! keeps only a few lines however large the patch: drawing a card again
//! walks what it kept, never the patch.

use crate::design::{self, space};
use crate::ui_controls::{self, FadeEdge, Icon};
use crate::unified_diff;
use cosmic::Element;
use cosmic::iced::{self, Alignment, Length};
use cosmic::widget;

/// The changed lines a card shows of each file.
pub const PREVIEW_LINES: usize = 4;
/// How much of a changed line a preview keeps. A card shows one line of
/// each, which fades where the card ends, so a minified line is not carried
/// whole into every frame that draws it.
const LINE_CHARS: usize = 240;
/// The size and pitch of a card's code, as the full patch sets it.
const CODE_SIZE: f32 = design::TEXT_BODY;
const LINE_HEIGHT: f32 = 20.0;
/// The column the `+` and `−` markers sit in.
const MARKER_WIDTH: f32 = 16.0;
/// The card's heading: its icon, the path and the counts.
const HEAD_HEIGHT: f32 = 28.0;

/// A changed line: added, or removed when not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    pub added: bool,
    pub text: Box<str>,
}

/// What a card shows of one file's change, read from its patch.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Preview {
    /// The lines the patch adds and removes, as the conversation's list of
    /// changed files counts them ([`unified_diff::counts`]), so a card and
    /// that list never disagree. `None` where they can't be counted.
    pub counts: Option<(u64, u64)>,
    /// Its first [`PREVIEW_LINES`] changed lines, in order.
    pub lines: Vec<Line>,
    /// Every changed line the patch shows, however its hunks add up.
    changed: u64,
}

/// A hunk's `@@ -start,count +start,count @@` line counts.
fn hunk_counts(line: &str) -> Option<(u64, u64)> {
    let ranges = line.strip_prefix("@@ -")?;
    let (old, rest) = ranges.split_once(" +")?;
    let (new, _) = rest.split_once(" @@")?;
    let count = |range: &str| -> Option<u64> {
        let (start, count) = range.split_once(',').unwrap_or((range, "1"));
        start.parse::<u64>().ok()?;
        count.parse().ok()
    };
    Some((count(old)?, count(new)?))
}

/// `text` as a preview keeps it: tabs as spaces, without its line ending,
/// cut to [`LINE_CHARS`].
fn kept(text: &str) -> Box<str> {
    let text = text.strip_suffix('\r').unwrap_or(text);
    let mut kept = String::with_capacity(text.len().min(LINE_CHARS));
    for (index, character) in text.chars().enumerate() {
        if index == LINE_CHARS {
            kept.push('…');
            break;
        }
        match character {
            '\t' => kept.push_str("    "),
            character => kept.push(character),
        }
    }
    kept.into_boxed_str()
}

impl Preview {
    /// Reads `diff`, the patch a provider reported for one file.
    ///
    /// The lines shown are read leniently: a hunk runs for as many lines as
    /// its header declares, so a file header after it is not taken for a
    /// removed line, and one whose header can't be read runs to the next.
    /// Where the patch can be counted, reading stops at the last line shown;
    /// only one that can't be is read to its end for what the card leaves
    /// out.
    pub fn read(diff: &str) -> Self {
        let mut preview = Self {
            counts: unified_diff::counts(diff),
            ..Self::default()
        };
        if let Some((added, removed)) = preview.counts {
            preview.changed = added.saturating_add(removed);
        }
        let start = if diff.starts_with("@@") {
            0
        } else {
            match diff.find("\n@@") {
                Some(at) => at + 1,
                None => return preview,
            }
        };
        // What the open hunk still has to show of each side, or `None` for
        // one whose header gave no counts, which runs to the next header.
        let mut remaining: Option<(u64, u64)> = Some((0, 0));
        let mut changed = 0_u64;
        for line in diff[start..].lines() {
            if line.starts_with("@@") {
                remaining = hunk_counts(line);
                continue;
            }
            if remaining == Some((0, 0)) {
                // Between hunks: a file's header or a note, not its lines.
                continue;
            }
            let (sign, text) = match line.as_bytes().first() {
                Some(b'+') => (Some(true), &line[1..]),
                Some(b'-') => (Some(false), &line[1..]),
                Some(b'\\') => continue,
                // A context line, or a blank one with its space trimmed.
                _ => (None, ""),
            };
            if let Some(added) = sign {
                changed = changed.saturating_add(1);
                if preview.lines.len() < PREVIEW_LINES {
                    preview.lines.push(Line {
                        added,
                        text: kept(text),
                    });
                } else if preview.counts.is_some() {
                    return preview;
                }
            }
            if let Some((old, new)) = &mut remaining {
                if sign != Some(true) {
                    *old = old.saturating_sub(1);
                }
                if sign != Some(false) {
                    *new = new.saturating_sub(1);
                }
            }
        }
        if preview.counts.is_none() {
            preview.changed = changed;
        }
        preview
    }

    /// Every changed line the patch shows, the preview's and the rest.
    pub fn changed(&self) -> u64 {
        self.changed
    }

    /// The changed lines the patch shows that the preview leaves out.
    pub fn hidden(&self) -> u64 {
        self.changed.saturating_sub(self.lines.len() as u64)
    }
}

/// Takes off `lines`' common indentation, which says nothing in a few lines
/// lifted out of their file and would push them toward the card's edge.
pub fn dedent(lines: &mut [Line]) {
    let indent = lines
        .iter()
        .filter(|line| !line.text.trim().is_empty())
        .map(|line| line.text.len() - line.text.trim_start_matches(' ').len())
        .min()
        .unwrap_or(0);
    if indent == 0 {
        return;
    }
    for line in lines {
        let cut = indent.min(line.text.len() - line.text.trim_start_matches(' ').len());
        line.text = line.text[cut..].into();
    }
}

/// What happened to a file, as its card's heading says it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Change {
    Edited,
    Added,
    Deleted,
    /// Added and deleted again by the same exchange.
    Discarded,
    /// Moved from this path, as shown.
    Renamed(String),
}

/// `path`'s last component and the directory before it.
fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

impl Change {
    /// The heading's note of what happened to the file now at `path`. A
    /// move names only what changed of the path, so the note does not
    /// crowd out the path itself.
    fn label(&self, path: &str) -> Option<String> {
        match self {
            Self::Edited => None,
            Self::Added => Some("New file".into()),
            Self::Deleted => Some("Deleted".into()),
            Self::Discarded => Some("Added and deleted".into()),
            Self::Renamed(from) => {
                let ((from_directory, from_name), (directory, name)) = (split(from), split(path));
                Some(if from_directory == directory {
                    format!("Renamed from {from_name}")
                } else if from_name == name && !from_directory.is_empty() {
                    format!("Moved from {from_directory}/")
                } else {
                    format!("Moved from {from}")
                })
            }
        }
    }

    fn icon(&self) -> Icon {
        match self {
            Self::Added => Icon::AddedFile,
            Self::Deleted | Self::Discarded => Icon::Delete,
            Self::Edited | Self::Renamed(_) => Icon::Diff,
        }
    }
}

/// One file's card: the edits an exchange made to it, together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct File {
    /// The path as the reader would name it.
    pub path: String,
    pub change: Change,
    /// What its edits added and removed between them, where every one of
    /// them could be counted.
    pub counts: Option<(u64, u64)>,
    /// Its first changed lines.
    pub lines: Vec<Line>,
    /// The changed lines its edits have past those.
    pub hidden: u64,
}

/// About how tall a card drawing `lines` lines under its heading is, before
/// it is first drawn.
pub fn estimate(lines: usize) -> f32 {
    HEAD_HEIGHT + lines as f32 * LINE_HEIGHT + 2.0 * design::BORDER_WIDTH
}

/// `+12 −4`, leaving out a side that is zero, or nothing for no lines.
pub fn counts_label((added, removed): (u64, u64)) -> Option<String> {
    match (added, removed) {
        (0, 0) => None,
        (added, 0) => Some(format!("+{added}")),
        (0, removed) => Some(format!("−{removed}")),
        (added, removed) => Some(format!("+{added} −{removed}")),
    }
}

impl File {
    /// What the card is called to a screen reader.
    pub fn name(&self) -> String {
        let mut name = format!("Review the edit to {}", self.path);
        match &self.change {
            Change::Renamed(from) => name.push_str(&format!(" · Moved from {from}")),
            change => {
                if let Some(label) = change.label(&self.path) {
                    name.push_str(&format!(" · {label}"));
                }
            }
        }
        if let Some((added, removed)) = self.counts {
            name.push_str(&format!(
                " · {added} {} added, {removed} removed",
                if added == 1 { "line" } else { "lines" }
            ));
        }
        name
    }

    /// The card, opening the full patch with `open` when pressed.
    pub fn view<M: Clone + 'static>(&self, open: Option<M>) -> Element<'static, M> {
        let mut head: Vec<Element<'static, M>> = vec![
            ui_controls::passive_icon(self.change.icon(), design::LEADING_ICON_SIZE),
            ui_controls::fade_text(self.path.clone())
                .edge(FadeEdge::Start)
                .width(Length::Fill)
                .into(),
        ];
        if let Some(label) = self.change.label(&self.path) {
            head.push(
                ui_controls::fade_text(label)
                    .size(design::TEXT_CAPTION)
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .width(Length::Shrink)
                    .into(),
            );
        }
        if let Some(counts) = self.counts.and_then(counts_label) {
            head.push(ui_controls::change_counts(&counts));
        }
        let mut rows: Vec<Element<'static, M>> = vec![
            widget::container(
                widget::row::with_children(head)
                    .spacing(space::S)
                    .align_y(Alignment::Center),
            )
            .padding([0.0, space::S])
            .height(HEAD_HEIGHT)
            .align_y(Alignment::Center)
            .width(Length::Fill)
            .into(),
        ];
        rows.extend(self.lines.iter().map(line));
        if self.hidden > 0 {
            rows.push(
                widget::container(
                    design::caption(format!(
                        "{} more {}",
                        self.hidden,
                        if self.hidden == 1 { "line" } else { "lines" }
                    ))
                    .line_height(iced::widget::text::LineHeight::Absolute(
                        iced::Pixels(LINE_HEIGHT),
                    )),
                )
                .padding(iced::Padding::ZERO.left(MARKER_WIDTH + space::XS))
                .width(Length::Fill)
                .into(),
            );
        }
        widget::button::custom(widget::column::with_children(rows).width(Length::Fill))
            .name(self.name())
            .padding(design::BORDER_WIDTH)
            .width(Length::Fill)
            .class(card_style())
            .on_press_maybe(open)
            .into()
    }
}

/// A changed line: its marker in the tone of what happened to it, and its
/// text in the reader's ink, over that tone's wash.
fn line<M: 'static>(line: &Line) -> Element<'static, M> {
    let added = line.added;
    let marker = widget::text(if added { "+" } else { "−" })
        .size(CODE_SIZE)
        .font(iced::Font::MONOSPACE)
        .line_height(iced::widget::text::LineHeight::Absolute(iced::Pixels(
            LINE_HEIGHT,
        )))
        .class(cosmic::theme::Text::Custom(if added {
            design::added_text
        } else {
            design::removed_text
        }))
        .align_x(Alignment::Center)
        .width(MARKER_WIDTH);
    widget::container(
        widget::row::with_children(vec![
            marker.into(),
            ui_controls::fade_text(String::from(line.text.clone()))
                .size(CODE_SIZE)
                .line_height(iced::widget::text::LineHeight::Absolute(iced::Pixels(
                    LINE_HEIGHT,
                )))
                .font(iced::Font::MONOSPACE)
                .class(cosmic::theme::Text::Default)
                .width(Length::Fill)
                .into(),
        ])
        .spacing(space::XS)
        .align_y(Alignment::Center),
    )
    .padding(iced::Padding::ZERO.right(space::S))
    .height(LINE_HEIGHT)
    .width(Length::Fill)
    .class(cosmic::theme::Container::custom(move |theme| {
        widget::container::Style {
            background: Some(iced::Background::Color(if added {
                design::diff_added_color(theme)
            } else {
                design::diff_removed_color(theme)
            })),
            ..Default::default()
        }
    }))
    .into()
}

/// A card's frame: a raised surface inside a hairline. The pointer over it
/// deepens the heading's surface and draws its edge in ink, since the
/// changed lines cover most of it in their own tones; keyboard focus rings
/// it in the accent.
fn card_style() -> cosmic::theme::Button {
    // How far toward the ink the edge of a card under the pointer goes.
    const EDGE: f32 = 0.35;
    let appearance = |focused: bool, theme: &cosmic::Theme, tint: Option<f32>| {
        let ink: iced::Color = theme.current_container().on.into();
        let raised = design::raised(theme);
        ui_controls::focus_ring(
            widget::button::Style {
                background: Some(iced::Background::Color(
                    tint.map_or(raised, |tint| design::mix(raised, ink, tint)),
                )),
                border_radius: design::RADIUS_S.into(),
                border_width: design::BORDER_WIDTH,
                border_color: match tint {
                    Some(_) => design::mix(design::hairline(theme), ink, EDGE),
                    None => design::hairline(theme),
                },
                text_color: Some(ink),
                ..design::button_style()
            },
            focused,
            theme,
        )
    };
    cosmic::theme::Button::Custom {
        active: Box::new(move |focused, theme| appearance(focused, theme, None)),
        disabled: Box::new(move |theme| appearance(false, theme, None)),
        hovered: Box::new(move |focused, theme| {
            appearance(focused, theme, Some(design::HOVERED_TINT))
        }),
        pressed: Box::new(move |focused, theme| {
            appearance(focused, theme, Some(design::PRESSED_TINT))
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(diff: &str) -> Preview {
        Preview::read(diff)
    }

    fn shown(preview: &Preview) -> Vec<String> {
        preview
            .lines
            .iter()
            .map(|line| format!("{}{}", if line.added { '+' } else { '-' }, line.text))
            .collect()
    }

    #[test]
    fn a_patch_is_counted_by_its_hunks_and_shows_its_first_changes() {
        let preview = read(
            "--- a/src/auth.rs\n+++ b/src/auth.rs\n@@ -1,4 +1,4 @@\n use std::sync::Arc;\n-let token = slot.read();\n+let mut slot = slot.lock();\n \n context\n",
        );
        assert_eq!(preview.counts, Some((1, 1)));
        assert_eq!(
            shown(&preview),
            ["-let token = slot.read();", "+let mut slot = slot.lock();"]
        );
        assert_eq!(preview.hidden(), 0);
    }

    #[test]
    fn a_long_patch_keeps_its_first_lines_and_counts_every_hunk() {
        let mut diff = String::new();
        for hunk in 0..5 {
            diff.push_str(&format!(
                "@@ -{0},3 +{0},4 @@\n ctx\n-old {hunk}\n+new {hunk}\n+more {hunk}\n ctx\n",
                hunk * 20 + 1
            ));
        }
        let preview = read(&diff);
        assert_eq!(preview.counts, Some((10, 5)));
        assert_eq!(shown(&preview), ["-old 0", "+new 0", "+more 0", "-old 1"]);
        assert_eq!(preview.hidden(), 11);
    }

    #[test]
    fn headers_after_a_finished_hunk_are_not_changed_lines() {
        let preview = read(
            "@@ -1 +1 @@\n-a\n+b\ndiff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1 +1,2 @@\n x\n+y\n",
        );
        assert_eq!(preview.counts, Some((2, 1)));
        assert_eq!(shown(&preview), ["-a", "+b", "+y"]);
    }

    #[test]
    fn a_patch_with_no_hunk_shows_and_counts_nothing() {
        // Such as a turn's diff of a binary file, or a new file's mode.
        let preview = read("new file mode 100644\nBinary files /dev/null and b/x differ\n");
        assert_eq!(preview.counts, None);
        assert!(preview.lines.is_empty());
        assert_eq!(preview.hidden(), 0);
    }

    #[test]
    fn a_patch_that_does_not_add_up_shows_its_lines_without_counting_them() {
        let preview = read("@@ edit @@\n-a\n+b\n\\ No newline at end of file\n+c\n");
        assert_eq!(
            preview.counts, None,
            "counted as the list of changed files counts it"
        );
        assert_eq!(shown(&preview), ["-a", "+b", "+c"]);
        assert_eq!(preview.changed(), 3);
    }

    #[test]
    fn shown_lines_lose_only_their_common_indentation() {
        let line = |text: &str| Line {
            added: true,
            text: text.into(),
        };
        let mut lines = vec![
            line("        let a = 1;"),
            line(""),
            line("            run(a);"),
        ];
        dedent(&mut lines);
        let texts: Vec<_> = lines.iter().map(|line| &*line.text).collect();
        assert_eq!(texts, ["let a = 1;", "", "    run(a);"]);
        let mut flush = vec![line("fn main() {"), line("    run();")];
        dedent(&mut flush);
        assert_eq!(&*flush[1].text, "    run();");
    }

    #[test]
    fn a_long_line_is_cut_and_its_tabs_widened() {
        let line = format!("+\t{}\n", "x".repeat(LINE_CHARS * 2));
        let preview = read(&format!("@@ -0,0 +1 @@\n{line}"));
        let text = &preview.lines[0].text;
        assert!(text.starts_with("    x"));
        assert_eq!(text.chars().count(), LINE_CHARS + 1 + 3);
        assert!(text.ends_with('…'));
    }

    #[test]
    fn a_move_names_only_what_changed_of_the_path() {
        let label = |from: &str, to: &str| Change::Renamed(from.into()).label(to);
        assert_eq!(
            label("src/old.rs", "src/new.rs").as_deref(),
            Some("Renamed from old.rs")
        );
        assert_eq!(
            label("src/a/mod.rs", "src/b/mod.rs").as_deref(),
            Some("Moved from src/a/")
        );
        assert_eq!(
            label("old.rs", "src/new.rs").as_deref(),
            Some("Moved from old.rs")
        );
    }

    #[test]
    fn counts_leave_out_a_side_with_nothing() {
        assert_eq!(counts_label((18, 4)).as_deref(), Some("+18 −4"));
        assert_eq!(counts_label((3, 0)).as_deref(), Some("+3"));
        assert_eq!(counts_label((0, 7)).as_deref(), Some("−7"));
        assert_eq!(counts_label((0, 0)), None);
    }
}
