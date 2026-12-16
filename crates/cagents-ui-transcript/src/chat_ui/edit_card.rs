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
//! walks what it kept, never the patch. A large patch is read by a
//! background reader instead (see [`Slot::preview`]), since counting its
//! lines walks all of it.

use crate::design::{self, space};
use crate::ui_controls::{self, FadeEdge, Icon};
use cosmic::Element;
use cosmic::iced::{self, Alignment, Length};
use cosmic::widget;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, OnceLock};

static PREVIEWS_VERSION: AtomicU64 = AtomicU64::new(0);

/// Monotonic counter incremented whenever an edit card [`Slot`] finishes
/// reading its [`Preview`], inline or on the background reader.
pub fn previews_version() -> u64 {
    PREVIEWS_VERSION.load(Ordering::Acquire)
}

/// The size and pitch of a card's code, as the full patch sets it.
const CODE_SIZE: f32 = design::TEXT_BODY;
const LINE_HEIGHT: f32 = 20.0;
/// The column the `+` and `−` markers sit in.
const MARKER_WIDTH: f32 = 16.0;
/// Uniform path elision edge shared across every transcript tool row and
/// edit card: keeps both the leading prefix (`~/`, `/`, `.worktrees/...`)
/// and the trailing filename, eliding the middle at whole glyphs with `…`
/// rather than fading a half-letter at the start.
pub const PATH_FADE_EDGE: FadeEdge = FadeEdge::Middle;

/// A path label styled with the transcript's uniform middle-elision rule.
pub fn path_label<'a>(
    path: impl Into<std::borrow::Cow<'a, str>> + 'a,
) -> ui_controls::FadeText<'a> {
    ui_controls::fade_text(path).edge(PATH_FADE_EDGE)
}

/// The card's heading: its icon, the path and the counts.
const HEAD_HEIGHT: f32 = 28.0;
/// The room above and below the hairline between two hunks' lines.
const DIVIDER_GAP: f32 = space::XS;
/// The largest patch read for its card while the card is drawn. Reading one
/// counts every line it changes, which for a patch this size takes a few
/// microseconds; a larger one is read in the background.
pub const INLINE_BYTES: usize = 16 * 1024;

pub use cagents::chat::edit_preview::{Line, PREVIEW_LINES, Preview, dedent};

/// What a card shows of one change: its [`Preview`], once read.
#[derive(Default)]
pub struct Slot {
    preview: OnceLock<Preview>,
    /// Whether the background reader was asked for it.
    asked: AtomicBool,
}

impl Slot {
    /// One slot for each of `changes` changes.
    pub fn for_changes(changes: usize) -> Arc<[Slot]> {
        (0..changes).map(|_| Slot::default()).collect()
    }

    /// Its preview, where it was read.
    pub fn get(&self) -> Option<&Preview> {
        self.preview.get()
    }

    /// The preview of `slots[index]`'s change, whose patch `diff` reads
    /// from `owner`: read now where the patch is at most [`INLINE_BYTES`],
    /// and otherwise asked of the background reader, once, which wakes
    /// [`read`]'s receivers when it is done. `None` until then.
    pub fn preview<'a, T: Send + Sync + 'static>(
        slots: &'a Arc<[Slot]>,
        index: usize,
        owner: &Arc<T>,
        diff: fn(&T, usize) -> &str,
    ) -> Option<&'a Preview> {
        let slot = &slots[index];
        if let Some(preview) = slot.preview.get() {
            return Some(preview);
        }
        let patch = diff(owner, index);
        if patch.len() <= INLINE_BYTES {
            let mut initialized = false;
            let preview = slot.preview.get_or_init(|| {
                initialized = true;
                Preview::read(patch)
            });
            if initialized {
                PREVIEWS_VERSION.fetch_add(1, Ordering::Release);
            }
            return Some(preview);
        }
        if !slot.asked.swap(true, Ordering::Relaxed) {
            // Held weakly, so an item dropped before its turn comes is not
            // read at all. Slots kept for an item that replaced it are asked
            // for again, with the new item, as the wake after this redraws.
            let (slots, owner) = (Arc::downgrade(slots), Arc::downgrade(owner));
            READER.ask(Box::new(move || {
                let Some(slots) = slots.upgrade() else {
                    return;
                };
                let Some(owner) = owner.upgrade() else {
                    slots[index].asked.store(false, Ordering::Relaxed);
                    return;
                };
                let mut initialized = false;
                slots[index].preview.get_or_init(|| {
                    initialized = true;
                    // A patch that cannot be read shows no lines rather
                    // than staying unread, or stopping the reader for
                    // every card after it.
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        Preview::read(diff(&owner, index))
                    }))
                    .unwrap_or_default()
                });
                if initialized {
                    PREVIEWS_VERSION.fetch_add(1, Ordering::Release);
                }
            }));
        }
        None
    }

    /// The heap its preview keeps.
    pub fn retained_bytes(&self) -> usize {
        self.preview.get().map_or(0, Preview::retained_bytes)
    }
}

/// Reads large patches for their cards, one at a time, on a thread of its
/// own, so a card is never what holds up a frame.
struct Reader {
    queue: Mutex<VecDeque<Box<dyn FnOnce() + Send>>>,
    work: Condvar,
    wake: tokio::sync::watch::Sender<u64>,
    started: std::sync::Once,
}

static READER: LazyLock<Reader> = LazyLock::new(|| Reader {
    queue: Mutex::new(VecDeque::new()),
    work: Condvar::new(),
    wake: tokio::sync::watch::channel(0).0,
    started: std::sync::Once::new(),
});

impl Reader {
    fn ask(&'static self, job: Box<dyn FnOnce() + Send>) {
        self.started.call_once(|| {
            std::thread::Builder::new()
                .name("edit-card-reader".into())
                .spawn(|| READER.run())
                .expect("the edit card reader starts");
        });
        self.queue
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push_back(job);
        self.work.notify_one();
    }

    fn run(&self) {
        loop {
            let job = {
                let mut queue = self.queue.lock().unwrap_or_else(|error| error.into_inner());
                loop {
                    match queue.pop_front() {
                        Some(job) => break job,
                        None => {
                            queue = self
                                .work
                                .wait(queue)
                                .unwrap_or_else(|error| error.into_inner());
                        }
                    }
                }
            };
            job();
            self.wake
                .send_modify(|epoch| *epoch = epoch.wrapping_add(1));
        }
    }
}

/// Increments each time the background reader has read a patch, which
/// drawing its card may now show.
pub fn read() -> tokio::sync::watch::Receiver<u64> {
    READER.wake.subscribe()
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
    /// Whether a patch of it is still being read, in the background: the
    /// card keeps the room of its lines, which it does not show yet.
    pub pending: bool,
}

/// About how tall a card drawing `lines` lines under its heading, with
/// `dividers` between hunks, is before it is first drawn.
pub fn estimate(lines: usize, dividers: usize) -> f32 {
    HEAD_HEIGHT
        + lines as f32 * LINE_HEIGHT
        + dividers as f32 * (2.0 * DIVIDER_GAP + design::BORDER_WIDTH)
        + 2.0 * design::BORDER_WIDTH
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
        if self.pending {
            name.push_str(" · Reading the changes");
        }
        name
    }

    /// The card, opening the full patch with `open` when pressed, as the
    /// control `id`.
    pub fn view<M: Clone + 'static>(&self, open: Option<M>, id: widget::Id) -> Element<'static, M> {
        let path = path_label(self.path.clone());
        // A long note, such as the directory a file moved from, gives way
        // to the path rather than crowding it out.
        let named: Element<'static, M> = match self.change.label(&self.path) {
            Some(label) => ui_controls::split_line(
                path,
                widget::container(
                    ui_controls::fade_text(label)
                        .edge(FadeEdge::Middle)
                        .size(design::TEXT_CAPTION)
                        .class(cosmic::theme::Text::Custom(design::muted_text)),
                )
                .padding(iced::Padding::ZERO.left(space::S)),
            )
            .into(),
            None => path.width(Length::Fill).into(),
        };
        let mut head: Vec<Element<'static, M>> = vec![
            ui_controls::passive_icon(self.change.icon(), design::LEADING_ICON_SIZE),
            named,
        ];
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
        if self.pending {
            rows.push(
                widget::container(design::caption("Reading…").line_height(
                    iced::widget::text::LineHeight::Absolute(iced::Pixels(LINE_HEIGHT)),
                ))
                .padding(iced::Padding::ZERO.left(MARKER_WIDTH + space::XS))
                .width(Length::Fill)
                .height(PREVIEW_LINES as f32 * LINE_HEIGHT)
                .into(),
            );
        }
        for (index, shown) in self.lines.iter().enumerate() {
            if shown.opens && index > 0 {
                rows.push(divider());
            }
            rows.push(line(shown));
        }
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
            .id(id)
            .name(self.name())
            .padding(design::BORDER_WIDTH)
            .width(Length::Fill)
            .class(card_style())
            .on_press_maybe(open)
            .into()
    }
}

/// What sets apart lines from different hunks or edits: a strip of the
/// card's own surface across its tinted lines, with a hairline through it,
/// since they lie elsewhere in the file.
fn divider<M: 'static>() -> Element<'static, M> {
    widget::container(
        widget::container(
            widget::Space::new()
                .width(Length::Fill)
                .height(design::BORDER_WIDTH),
        )
        .width(Length::Fill)
        .class(cosmic::theme::Container::custom(|theme| {
            widget::container::Style {
                background: Some(iced::Background::Color(design::hairline(theme))),
                ..Default::default()
            }
        })),
    )
    .padding([DIVIDER_GAP, 0.0])
    .width(Length::Fill)
    .into()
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

    #[test]
    fn a_small_patch_is_read_as_its_card_is_drawn_and_a_large_one_in_the_background() {
        let changes: Arc<Vec<String>> = Arc::new(vec![
            "@@ -1 +1 @@\n-a\n+b\n".into(),
            format!(
                "@@ -0,0 +1,{0} @@\n{1}",
                4096,
                "+line of a generated file\n".repeat(4096)
            ),
        ]);
        assert!(changes[1].len() > INLINE_BYTES);
        let slots = Slot::for_changes(2);
        let diff: fn(&Vec<String>, usize) -> &str = |changes, index| &changes[index];
        assert_eq!(
            Slot::preview(&slots, 0, &changes, diff).and_then(|preview| preview.counts),
            Some((1, 1))
        );
        let woken = super::read();
        if Slot::preview(&slots, 1, &changes, diff).is_none() {
            let asked = std::time::Instant::now();
            while slots[1].get().is_none() || !woken.has_changed().unwrap() {
                assert!(asked.elapsed().as_secs() < 10, "the reader reads the patch");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        let preview = slots[1].get().expect("read in the background");
        assert_eq!(preview.counts, Some((4096, 0)));
        assert_eq!(preview.lines.len(), PREVIEW_LINES);
        assert!(slots[1].retained_bytes() > 0);

        // Slots kept for an item that replaced the one they were asked for
        // with are asked for again, with the new item.
        let slots = Slot::for_changes(2);
        let replaced = Arc::new(changes.as_ref().clone());
        assert!(Slot::preview(&slots, 1, &replaced, diff).is_none());
        drop(replaced);
        let asked = std::time::Instant::now();
        while slots[1].get().is_none() {
            assert!(asked.elapsed().as_secs() < 10, "the slot is read again");
            if Slot::preview(&slots, 1, &changes, diff).is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(
            slots[1].get().and_then(|preview| preview.counts),
            Some((4096, 0))
        );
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
