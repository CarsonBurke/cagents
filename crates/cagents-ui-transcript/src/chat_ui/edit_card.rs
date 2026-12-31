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
//!
//! The lines read as the repository's diff and the editor show a change:
//! their syntax coloured for the file's language, over a light tint of
//! what happened to them, with the words an edit replaced picked out. That
//! styling is worked out by the same background reader once per change
//! ([`Slot::styled`]), so a frame only walks the few spans it kept. A
//! deleted file's card says so rather than showing its lines, and a new
//! file's lines are shown as the code they are, since a tint that marks
//! every one of them alike says nothing the heading does not.

use crate::design::{self, space};
use crate::diff_view::{self, DiffPalette, DiffRowKind, SnippetHighlighter, SyntaxSpan};
use crate::settings::SyntaxTheme;
use crate::ui_controls::{self, FadeEdge, Icon};
use cosmic::Element;
use cosmic::iced::{self, Alignment, Length};
use cosmic::widget;
use std::collections::VecDeque;
use std::ops::Range;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, OnceLock};

static PREVIEWS_VERSION: AtomicU64 = AtomicU64::new(0);

/// Monotonic counter incremented whenever an edit card [`Slot`] finishes
/// reading its [`Preview`], inline or on the background reader, or styling
/// it.
pub fn previews_version() -> u64 {
    PREVIEWS_VERSION.load(Ordering::Acquire)
}

/// The size and pitch of a card's code, as the full patch sets it.
const CODE_SIZE: f32 = design::TEXT_BODY;
const LINE_HEIGHT: f32 = 20.0;
/// The column the `+` and `−` markers sit in.
const MARKER_WIDTH: f32 = 16.0;
/// The edge every transcript tool row and edit card fades a path at: its
/// start, keeping the file at its end, which is what tells it apart.
pub const PATH_FADE_EDGE: FadeEdge = FadeEdge::Start;

/// A path label that fades at [`PATH_FADE_EDGE`].
pub fn path_label<'a>(
    path: impl Into<std::borrow::Cow<'a, str>> + 'a,
) -> ui_controls::FadeText<'a> {
    ui_controls::fade_text(path).edge(PATH_FADE_EDGE)
}

/// The card's heading: its icon, the path and the counts.
const HEAD_HEIGHT: f32 = 28.0;
/// The card's footer: how many lines were left out, or why the patch was not
/// shown.
const FOOTER_HEIGHT: f32 = LINE_HEIGHT + 2.0 * space::XXS;
/// The room above and below the hairline between two hunks' lines, and above
/// the hairline that sets the footer apart from the lines shown before it.
const DIVIDER_GAP: f32 = space::XS;
/// The largest patch read for its card while the card is drawn. Reading one
/// counts every line it changes, which for a patch this size takes a few
/// microseconds; a larger one is read in the background.
pub const INLINE_BYTES: usize = 16 * 1024;

pub use cagents::chat::edit_preview::{Line, PREVIEW_LINES, Preview};

/// What a card shows of one change: its [`Preview`], once read, and how its
/// lines are drawn, once styled.
#[derive(Default)]
pub struct Slot {
    preview: OnceLock<Preview>,
    /// Whether the background reader was asked for it.
    asked: AtomicBool,
    styling: Mutex<Styling>,
}

/// A slot's [`Styled`] lines, and the syntax theme they were last asked in.
#[derive(Default)]
struct Styling {
    styled: Option<Arc<Styled>>,
    asked: Option<SyntaxTheme>,
}

/// How a preview's lines are drawn: the words each one's edit replaced, and
/// its syntax in both palettes of a syntax theme.
#[derive(Debug, PartialEq, Eq)]
pub struct Styled {
    theme: SyntaxTheme,
    lines: Box<[LineStyle]>,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct LineStyle {
    /// The words that changed, as byte ranges of the line's text; the whole
    /// line for one with no partner, which changed as a whole.
    changed: Vec<Range<usize>>,
    /// Its syntax, light palette first.
    syntax: [Vec<SyntaxSpan>; 2],
}

impl Styled {
    /// Styles `preview`'s lines, of the file at `path`, in `theme`.
    ///
    /// A removed line is paired with the added line that replaced it within
    /// their run of changes, as the full patch pairs them, and each side of
    /// each hunk is highlighted as the run of code it is, its grammar chosen
    /// by the file's name.
    pub fn of(preview: &Preview, path: &str, theme: SyntaxTheme) -> Self {
        let lines = &preview.lines;
        let mut styles: Vec<LineStyle> = lines.iter().map(|_| LineStyle::default()).collect();
        // The full patch's budgets for one comparison, which a card's few
        // short lines never reach.
        let (mut pairing, mut intraline) = (1_000_000, 4_000_000);
        let uncancelled = crate::repository::CancellationToken::new();
        let mut start = 0;
        while start < lines.len() {
            let end = start
                + 1
                + lines[start + 1..]
                    .iter()
                    .take_while(|line| !line.starts_run)
                    .count();
            let (added, removed): (Vec<usize>, Vec<usize>) =
                (start..end).partition(|&index| lines[index].added);
            let text = |side: &[usize]| -> Vec<&str> {
                side.iter().map(|&index| &*lines[index].text).collect()
            };
            let (before, after) = diff_view::replacement_changes(
                &text(&removed),
                &text(&added),
                &mut pairing,
                &mut intraline,
                &uncancelled,
            )
            .unwrap_or_else(|_| unreachable!("a fresh token is never cancelled"));
            for (index, changed) in removed
                .into_iter()
                .zip(before)
                .chain(added.into_iter().zip(after))
            {
                styles[index].changed = changed;
            }
            start = end;
        }
        let token = diff_view::syntax_token(Path::new(path));
        let mut offset = 0;
        for hunk in lines.chunk_by(|_, next| !next.opens) {
            // A hunk's removed lines are the file before it and its added
            // lines the file after, each read on from the line before.
            let mut sides: [Option<SnippetHighlighter>; 2] = [None, None];
            for (index, line) in hunk.iter().enumerate() {
                let highlighter = sides[usize::from(line.added)]
                    .get_or_insert_with(|| SnippetHighlighter::new(&token, theme));
                styles[offset + index].syntax = highlighter.line(&line.text);
            }
            offset += hunk.len();
        }
        Self {
            theme,
            lines: styles.into_boxed_slice(),
        }
    }

    fn retained_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self
                .lines
                .iter()
                .map(|line| {
                    std::mem::size_of::<LineStyle>()
                        + line.changed.capacity() * std::mem::size_of::<Range<usize>>()
                        + line
                            .syntax
                            .iter()
                            .map(|spans| spans.capacity() * std::mem::size_of::<SyntaxSpan>())
                            .sum::<usize>()
                })
                .sum::<usize>()
    }
}

/// A changed line as a card draws it: the line its preview read, the
/// indentation the card leaves off it, and how it is styled, once it is.
#[derive(Debug, Clone)]
pub struct CardLine {
    pub line: Line,
    /// The leading bytes left off: the indentation its hunk shares, which
    /// [`dedent`] finds. The line keeps them, as its styling counts them.
    cut: usize,
    /// Its preview's styling, and which of the preview's lines it is.
    style: Option<(Arc<Styled>, usize)>,
}

impl CardLine {
    /// `line`, the `index`th of a preview styled as `styled`, if it is yet.
    pub fn new(line: Line, styled: Option<&Arc<Styled>>, index: usize) -> Self {
        Self {
            line,
            cut: 0,
            style: styled.map(|styled| (styled.clone(), index)),
        }
    }

    /// The text the card shows.
    pub fn text(&self) -> &str {
        &self.line.text[self.cut..]
    }

    fn style(&self) -> Option<&LineStyle> {
        self.style
            .as_ref()
            .and_then(|(styled, index)| styled.lines.get(*index))
    }
}

impl std::borrow::Borrow<Line> for CardLine {
    fn borrow(&self) -> &Line {
        &self.line
    }
}

impl PartialEq for CardLine {
    fn eq(&self, other: &Self) -> bool {
        self.line == other.line
            && self.cut == other.cut
            && match (&self.style, &other.style) {
                (Some((styled, index)), Some((theirs, their_index))) => {
                    index == their_index && Arc::ptr_eq(styled, theirs)
                }
                (None, None) => true,
                _ => false,
            }
    }
}

impl Eq for CardLine {}

/// Takes off each hunk's common indentation, which says nothing in a few
/// lines lifted out of their file and would push them toward the card's
/// edge, as [`cagents::chat::edit_preview::dedent`] does for the phone.
pub fn dedent(lines: &mut [CardLine]) {
    let cuts = cagents::chat::edit_preview::cuts(lines);
    for (line, cut) in lines.iter_mut().zip(cuts) {
        line.cut = cut;
    }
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

    /// How the lines of `slots[index]`'s preview, of the file at `path`, are
    /// drawn in `theme`: worked out once by the background reader, which
    /// wakes [`read`]'s receivers when it is done. Until then, as another
    /// theme styled them, if one did, so a theme switch does not flash its
    /// cards plain; `None` for a preview not read or styled yet, drawn
    /// without it meanwhile.
    pub fn styled(
        slots: &Arc<[Slot]>,
        index: usize,
        path: &str,
        theme: SyntaxTheme,
    ) -> Option<Arc<Styled>> {
        let slot = &slots[index];
        let preview = slot.preview.get()?;
        if preview.lines.is_empty() {
            return None;
        }
        let mut styling = slot
            .styling
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(styled) = styling
            .styled
            .as_ref()
            .filter(|styled| styled.theme == theme)
        {
            return Some(styled.clone());
        }
        if styling.asked != Some(theme) {
            styling.asked = Some(theme);
            let (slots, path) = (Arc::downgrade(slots), path.to_owned());
            // Ahead of patches waiting to be read: a few lines are styled in
            // well under a frame, and the card is already drawn without it.
            READER.ask_first(Box::new(move || {
                let Some(slots) = slots.upgrade() else {
                    return;
                };
                let slot = &slots[index];
                let Some(preview) = slot.preview.get() else {
                    return;
                };
                // Asked for since in another theme, which wants this one's
                // styling no more.
                if slot
                    .styling
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .asked
                    != Some(theme)
                {
                    return;
                }
                // Lines that cannot be styled are drawn as they are rather
                // than stopping the reader for every card after them.
                let styled = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    Styled::of(preview, &path, theme)
                }))
                .ok();
                let mut styling = slot
                    .styling
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                if styling.asked == Some(theme) {
                    styling.styled = styled.map(Arc::new);
                    PREVIEWS_VERSION.fetch_add(1, Ordering::Release);
                }
            }));
        }
        styling.styled.clone()
    }

    /// Whether its preview is styled in `theme`.
    pub fn is_styled(&self, theme: SyntaxTheme) -> bool {
        self.styling
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .styled
            .as_ref()
            .is_some_and(|styled| styled.theme == theme)
    }

    /// The heap its preview and styling keep.
    pub fn retained_bytes(&self) -> usize {
        self.preview.get().map_or(0, Preview::retained_bytes)
            + self
                .styling
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .styled
                .as_deref()
                .map_or(0, Styled::retained_bytes)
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
        self.queue(job, false);
    }

    /// Asks for `job` before the jobs already waiting.
    fn ask_first(&'static self, job: Box<dyn FnOnce() + Send>) {
        self.queue(job, true);
    }

    fn queue(&'static self, job: Box<dyn FnOnce() + Send>, first: bool) {
        self.started.call_once(|| {
            std::thread::Builder::new()
                .name("edit-card-reader".into())
                .spawn(|| READER.run())
                .expect("the edit card reader starts");
        });
        let mut queue = self.queue.lock().unwrap_or_else(|error| error.into_inner());
        if first {
            queue.push_front(job);
        } else {
            queue.push_back(job);
        }
        drop(queue);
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
    /// The heading's note of what happened to the file now at `path`: what
    /// was done, and for a rename or move where it was. A move names only
    /// what changed of the path, so the note does not crowd out the path
    /// itself.
    fn note(&self, path: &str) -> Option<(&'static str, Option<String>)> {
        match self {
            Self::Edited => None,
            Self::Added => Some(("New file", None)),
            Self::Deleted => Some(("Deleted", None)),
            Self::Discarded => Some(("Added and deleted", None)),
            Self::Renamed(from) => {
                let ((from_directory, from_name), (directory, name)) = (split(from), split(path));
                Some(if from_directory == directory {
                    ("Renamed from", Some(from_name.to_owned()))
                } else if from_name == name && !from_directory.is_empty() {
                    ("Moved from", Some(format!("{from_directory}/")))
                } else {
                    ("Moved from", Some(from.clone()))
                })
            }
        }
    }

    /// [`Self::note`] as one phrase.
    fn label(&self, path: &str) -> Option<String> {
        self.note(path).map(|(done, from)| match from {
            Some(from) => format!("{done} {from}"),
            None => done.to_owned(),
        })
    }

    /// Whether its card shows the lines that changed. A deleted file's are
    /// the whole of it, and that it was deleted is the gist.
    pub fn shows_lines(&self) -> bool {
        !matches!(self, Self::Deleted | Self::Discarded)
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
    /// The file's full absolute path, shown in a hover tooltip when known.
    pub full_path: Option<String>,
    pub change: Change,
    /// What its edits added and removed between them, where every one of
    /// them could be counted.
    pub counts: Option<(u64, u64)>,
    /// Its first changed lines.
    pub lines: Vec<CardLine>,
    /// The changed lines its edits have past those.
    pub hidden: u64,
    /// Whether a patch of it is still being read, in the background: the
    /// card keeps the room of its lines, which it does not show yet.
    pub pending: bool,
    /// Whether an edit to this file had its patch omitted because it exceeded
    /// the per-edit size bound (#7995).
    pub patch_too_large: bool,
}

/// About how tall a card drawing `lines` code lines under its heading, with
/// `dividers` between hunks and an optional `footer` caption, is before it is
/// first drawn.
pub fn estimate(lines: usize, dividers: usize, footer: bool) -> f32 {
    let footer_height = if footer {
        FOOTER_HEIGHT
            + if lines > 0 {
                DIVIDER_GAP + design::BORDER_WIDTH
            } else {
                0.0
            }
    } else {
        0.0
    };
    HEAD_HEIGHT
        + lines as f32 * LINE_HEIGHT
        + dividers as f32 * (2.0 * DIVIDER_GAP + design::BORDER_WIDTH)
        + footer_height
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
        } else if self.patch_too_large {
            name.push_str(" · Patch too large to show");
        }
        name
    }

    /// The card, opening the full patch with `open` when pressed, as the
    /// control `id`.
    pub fn view<M: Clone + 'static>(&self, open: Option<M>, id: widget::Id) -> Element<'static, M> {
        let path = path_label(self.path.clone());
        // A long note, such as the directory a file moved from, gives way
        // to the path rather than crowding it out. Within the note, what was
        // done stays and where it was fades at its start, keeping the folder
        // nearest the file.
        let named: Element<'static, M> = match self.change.note(&self.path) {
            Some((done, from)) => {
                let note = |text: String| {
                    ui_controls::fade_text(text)
                        .size(design::text_caption())
                        .class(cosmic::theme::Text::Custom(design::muted_text))
                };
                let note: Element<'static, M> = match from {
                    Some(from) => widget::row::with_children(vec![
                        note(done.to_owned()).into(),
                        note(from).edge(FadeEdge::Start).into(),
                    ])
                    .spacing(space::XXS)
                    .into(),
                    None => note(done.to_owned()).into(),
                };
                ui_controls::split_line(
                    path,
                    widget::container(note).padding(iced::Padding::ZERO.left(space::S)),
                )
                .into()
            }
            None => path.width(Length::Fill).into(),
        };
        let mut head: Vec<Element<'static, M>> = vec![
            ui_controls::passive_icon(self.change.icon(), design::LEADING_ICON_SIZE),
            named,
        ];
        if let Some(counts) = self.counts.and_then(counts_label) {
            head.push(ui_controls::change_counts(&counts));
        } else if !self.change.shows_lines() && !self.pending && self.patch_too_large {
            head.push(
                design::caption("Patch too large to show")
                    .wrapping(iced::widget::text::Wrapping::None)
                    .into(),
            );
        }
        let header = widget::container(
            widget::row::with_children(head)
                .spacing(space::S)
                .align_y(Alignment::Center),
        )
        .padding([0.0, space::S])
        .height(HEAD_HEIGHT)
        .align_y(Alignment::Center)
        .width(Length::Fill);
        // The full path, only where it says more than the card shows, and
        // only over the heading: the pointer resting on the diff is reading
        // it, not asking where the file is.
        let full = self
            .full_path
            .as_deref()
            .filter(|full| !full.is_empty() && *full != self.path);
        let mut rows: Vec<Element<'static, M>> = vec![match full {
            Some(full) => crate::interaction::tooltip(header, full.to_owned()),
            None => header.into(),
        }];
        if !self.change.shows_lines() {
            return card(rows, self.name(), full, open, id);
        }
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
        let palette = DiffPalette::new(&cosmic::theme::active());
        // A new file's lines are all added: drawn as the code they are,
        // since a tint and a marker on every one say only what its heading
        // does.
        let code = self.change == Change::Added && self.lines.iter().all(|shown| shown.line.added);
        for (index, shown) in self.lines.iter().enumerate() {
            if shown.line.opens && index > 0 {
                rows.push(divider());
            }
            let kind = match (code, shown.line.added) {
                (true, _) => DiffRowKind::Context,
                (false, true) => DiffRowKind::Addition,
                (false, false) => DiffRowKind::Deletion,
            };
            rows.push(line(shown, kind, &palette));
        }
        let footer = if self.pending {
            None
        } else if self.hidden > 0 && self.patch_too_large {
            Some(format!(
                "{} more {} · Patch too large to show",
                self.hidden,
                if self.hidden == 1 { "line" } else { "lines" }
            ))
        } else if self.hidden > 0 {
            Some(format!(
                "{} more {}",
                self.hidden,
                if self.hidden == 1 { "line" } else { "lines" }
            ))
        } else if self.patch_too_large {
            Some("Patch too large to show".into())
        } else {
            None
        };
        if let Some(caption) = footer {
            if !self.lines.is_empty() {
                rows.push(footer_divider());
            }
            rows.push(
                widget::container(
                    ui_controls::FadeText::caption(caption)
                        .line_height(iced::widget::text::LineHeight::Absolute(iced::Pixels(
                            LINE_HEIGHT,
                        )))
                        .width(Length::Fill),
                )
                .padding(
                    iced::Padding::ZERO
                        .left(MARKER_WIDTH + space::XS)
                        .right(space::S),
                )
                .height(FOOTER_HEIGHT)
                .align_y(Alignment::Center)
                .width(Length::Fill)
                .into(),
            );
        }
        card(rows, self.name(), full, open, id)
    }
}

/// `rows` in a card's frame, as the control `id` named `name` and described
/// by the file's `full` path, opening the full patch with `open` when pressed.
fn card<M: Clone + 'static>(
    rows: Vec<Element<'static, M>>,
    name: String,
    full: Option<&str>,
    open: Option<M>,
    id: widget::Id,
) -> Element<'static, M> {
    let button = widget::button::custom(widget::column::with_children(rows).width(Length::Fill))
        .id(id)
        .name(name)
        .padding(design::BORDER_WIDTH)
        .width(Length::Fill)
        .class(card_style())
        .on_press_maybe(open);
    match full {
        Some(full) => button.description(full.to_owned()).into(),
        None => button.into(),
    }
}

/// A full-width hairline rule in the card's border tone.
fn hairline<M: 'static>() -> Element<'static, M> {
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
    }))
    .into()
}

/// What sets apart lines from different hunks or edits: a strip of the
/// card's own surface across its tinted lines, with a hairline through it,
/// since they lie elsewhere in the file.
fn divider<M: 'static>() -> Element<'static, M> {
    widget::container(hairline())
        .padding([DIVIDER_GAP, 0.0])
        .width(Length::Fill)
        .into()
}

/// What sets the footer caption apart from the preview lines above it: room on
/// the card's own surface below the last line, closed by a hairline rule.
fn footer_divider<M: 'static>() -> Element<'static, M> {
    widget::container(hairline())
        .padding(iced::Padding::ZERO.top(DIVIDER_GAP))
        .width(Length::Fill)
        .into()
}

/// A changed line as `kind` draws it: its marker in the tone of what
/// happened to it, over that tone's light tint, and its text in its syntax's
/// colours, with the words an edit replaced picked out, as the repository's
/// diff draws them. A line not styled yet is drawn in the reader's ink.
fn line<M: 'static>(
    shown: &CardLine,
    kind: DiffRowKind,
    palette: &DiffPalette,
) -> Element<'static, M> {
    let marker: Element<'static, M> = match kind {
        DiffRowKind::Addition | DiffRowKind::Deletion => {
            let added = kind == DiffRowKind::Addition;
            widget::text(if added { "+" } else { "−" })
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
                .width(MARKER_WIDTH)
                .into()
        }
        _ => widget::Space::new().width(MARKER_WIDTH).into(),
    };
    let mut text = ui_controls::fade_text(shown.text().to_owned())
        .size(CODE_SIZE)
        .line_height(iced::widget::text::LineHeight::Absolute(iced::Pixels(
            LINE_HEIGHT,
        )))
        .font(iced::Font::MONOSPACE)
        .class(cosmic::theme::Text::Default)
        .width(Length::Fill);
    if let Some(style) = shown.style() {
        text = text.styled(stretches(&shown.line.text, shown.cut, style, kind, palette));
    }
    let row = widget::container(
        widget::row::with_children(vec![marker, text.into()])
            .spacing(space::XS)
            .align_y(Alignment::Center),
    )
    .padding(iced::Padding::ZERO.right(space::S))
    .height(LINE_HEIGHT)
    .width(Length::Fill);
    match kind {
        DiffRowKind::Addition | DiffRowKind::Deletion => {
            let background = palette.row_background(kind);
            row.class(cosmic::theme::Container::custom(move |_| {
                widget::container::Style {
                    background: Some(iced::Background::Color(background)),
                    ..Default::default()
                }
            }))
            .into()
        }
        // On the card's own surface, which deepens under the pointer.
        _ => row.into(),
    }
}

/// The stretches `text`, a line styled as `style`, is drawn in as `kind`,
/// from its byte `cut` on: the spans the repository's diff draws such a
/// line in, as stretches of the text the card shows, those alike in style
/// run together.
fn stretches(
    text: &str,
    cut: usize,
    style: &LineStyle,
    kind: DiffRowKind,
    palette: &DiffPalette,
) -> Vec<ui_controls::Stretch> {
    let spans = diff_view::styled_line_spans::<()>(
        text,
        &style.changed,
        &style.syntax[usize::from(palette.dark)],
        kind,
        palette,
        Some(iced::font::Family::Monospace),
    );
    let mut stretches: Vec<ui_controls::Stretch> = Vec::with_capacity(spans.len());
    let mut at = 0;
    for span in spans {
        let range = at..at + span.text.len();
        at = range.end;
        let range = range.start.max(cut) - cut..range.end.saturating_sub(cut);
        if range.is_empty() {
            continue;
        }
        let stretch = ui_controls::Stretch {
            range,
            color: span.color.unwrap_or(palette.foreground()),
            font: span.font,
            ground: span
                .highlight
                .and_then(|highlight| match highlight.background {
                    iced::Background::Color(color) => Some(color),
                    _ => None,
                }),
        };
        match stretches.last_mut() {
            Some(last)
                if last.range.end == stretch.range.start
                    && (last.color, last.font, last.ground)
                        == (stretch.color, stretch.font, stretch.ground) =>
            {
                last.range.end = stretch.range.end;
            }
            _ => stretches.push(stretch),
        }
    }
    stretches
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
            appearance(focused, theme, Some(design::pointed_tint(theme)))
        }),
        pressed: Box::new(move |focused, theme| {
            appearance(focused, theme, Some(design::pressed_tint(theme)))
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

    /// `diff` read and styled as a card of `path` styles it.
    fn styled(diff: &str, path: &str) -> (Preview, Arc<Styled>) {
        let preview = Preview::read(diff);
        let styled = Arc::new(Styled::of(&preview, path, SyntaxTheme::default()));
        (preview, styled)
    }

    #[test]
    fn a_replaced_line_marks_only_the_words_that_changed() {
        let (preview, styled) = styled(
            "@@ -1,2 +1,3 @@\n-let total = count + 1;\n+let total = count + 2;\n context\n+fn added() {}\n",
            "src/total.rs",
        );
        let changed: Vec<_> = styled
            .lines
            .iter()
            .map(|line| line.changed.clone())
            .collect();
        assert_eq!(
            changed,
            [vec![20..21], vec![20..21], vec![0..13]],
            "the pair's one changed word, and a line after unchanged ones changed whole"
        );
        for (line, style) in preview.lines.iter().zip(&styled.lines) {
            for palette in &style.syntax {
                assert!(!palette.is_empty(), "{:?} is highlighted", line.text);
            }
        }

        // Drawn, only the changed word stands on a ground of its own, and a
        // line that changed whole has none: its tint already says so.
        for theme in [cosmic::Theme::dark(), cosmic::Theme::light()] {
            let palette = DiffPalette::new(&theme);
            let grounds = |index: usize, kind: DiffRowKind| -> Vec<Range<usize>> {
                let line = CardLine::new(preview.lines[index].clone(), Some(&styled), index);
                let style = line.style().expect("styled");
                stretches(&line.line.text, 0, style, kind, &palette)
                    .into_iter()
                    .filter(|stretch| stretch.ground.is_some())
                    .map(|stretch| stretch.range)
                    .collect()
            };
            assert_eq!(grounds(0, DiffRowKind::Deletion), [20..21]);
            assert_eq!(grounds(1, DiffRowKind::Addition), [20..21]);
            assert!(grounds(2, DiffRowKind::Addition).is_empty());
            // As a new file's code, on the card's own surface.
            assert!(grounds(2, DiffRowKind::Context).is_empty());
        }
    }

    #[test]
    fn a_dedented_line_is_styled_from_where_it_is_cut() {
        let (preview, styled) = styled(
            "@@ -1,2 +1,2 @@\n-    let limit = 1;\n+    let limit = 3;\n",
            "src/limit.rs",
        );
        let mut lines: Vec<CardLine> = preview
            .lines
            .iter()
            .enumerate()
            .map(|(index, line)| CardLine::new(line.clone(), Some(&styled), index))
            .collect();
        dedent(&mut lines);
        assert_eq!(lines[1].text(), "let limit = 3;");
        let palette = DiffPalette::new(&cosmic::Theme::dark());
        let drawn = stretches(
            &lines[1].line.text,
            lines[1].cut,
            lines[1].style().expect("styled"),
            DiffRowKind::Addition,
            &palette,
        );
        assert_eq!(drawn.first().map(|stretch| stretch.range.start), Some(0));
        assert_eq!(
            drawn.last().map(|stretch| stretch.range.end),
            Some(lines[1].text().len())
        );
        assert!(
            drawn
                .windows(2)
                .all(|pair| pair[0].range.end == pair[1].range.start)
        );
        let ground: Vec<_> = drawn
            .iter()
            .filter(|stretch| stretch.ground.is_some())
            .map(|stretch| &lines[1].text()[stretch.range.clone()])
            .collect();
        assert_eq!(ground, ["3"]);
    }

    #[test]
    fn a_deleted_files_card_is_its_heading_alone() {
        use cosmic::iced::advanced::{layout, widget::Tree};
        let renderer = crate::tests::headless_renderer();
        let height = |change: Change, hidden: u64| {
            let preview = Preview::read(&format!(
                "@@ -1,3453 +0,0 @@\n{}",
                "-fn removed() {}\n".repeat(3453)
            ));
            let file = File {
                path: "src/removed.rs".into(),
                full_path: None,
                change,
                counts: preview.counts,
                lines: preview
                    .lines
                    .iter()
                    .enumerate()
                    .map(|(index, line)| CardLine::new(line.clone(), None, index))
                    .collect(),
                hidden,
                pending: false,
                patch_too_large: false,
            };
            let mut card = file.view::<()>(None, widget::Id::unique());
            let mut tree = Tree::new(card.as_widget());
            card.as_widget_mut()
                .layout(
                    &mut tree,
                    &renderer,
                    &layout::Limits::new(iced::Size::ZERO, iced::Size::new(600.0, 4000.0)),
                )
                .size()
                .height
        };
        assert!(!Change::Deleted.shows_lines() && !Change::Discarded.shows_lines());
        assert_eq!(height(Change::Deleted, 3449), estimate(0, 0, false));
        assert_eq!(height(Change::Discarded, 3449), estimate(0, 0, false));
        assert_eq!(
            height(Change::Edited, 3449),
            estimate(PREVIEW_LINES, 0, true),
            "an edit shows its first lines and counts the rest"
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

    #[test]
    fn oversized_patch_card_reports_and_measures_its_caption() {
        use cosmic::iced::advanced::{layout, widget::Tree};
        let renderer = crate::tests::headless_renderer();
        let measure = |file: &File, width: f32| {
            let mut card = file.view::<()>(None, widget::Id::unique());
            let mut tree = Tree::new(card.as_widget());
            card.as_widget_mut()
                .layout(
                    &mut tree,
                    &renderer,
                    &layout::Limits::new(iced::Size::ZERO, iced::Size::new(width, 4000.0)),
                )
                .size()
                .height
        };
        let edited = File {
            path: "src/huge.rs".into(),
            full_path: None,
            change: Change::Edited,
            counts: None,
            lines: Vec::new(),
            hidden: 0,
            pending: false,
            patch_too_large: true,
        };
        assert!(edited.name().contains("Patch too large to show"));
        assert_eq!(measure(&edited, 600.0), estimate(0, 0, true));
        // Narrow viewports must stay single-line so virtualized scroll height
        // matches `estimate` without wrapping or clipping.
        assert_eq!(measure(&edited, 180.0), estimate(0, 0, true));

        let mixed = File {
            hidden: 12,
            ..edited.clone()
        };
        assert_eq!(measure(&mixed, 180.0), estimate(0, 0, true));

        let deleted = File {
            change: Change::Deleted,
            ..edited.clone()
        };
        assert!(deleted.name().contains("Patch too large to show"));
        assert_eq!(measure(&deleted, 600.0), estimate(0, 0, false));
        assert_eq!(measure(&deleted, 180.0), estimate(0, 0, false));
    }

    #[test]
    fn preview_card_with_footer_measures_to_its_exact_estimate() {
        use cosmic::iced::advanced::{layout, widget::Tree};
        let renderer = crate::tests::headless_renderer();
        let measure = |file: &File, width: f32| {
            let mut card = file.view::<()>(None, widget::Id::unique());
            let mut tree = Tree::new(card.as_widget());
            card.as_widget_mut()
                .layout(
                    &mut tree,
                    &renderer,
                    &layout::Limits::new(iced::Size::ZERO, iced::Size::new(width, 4000.0)),
                )
                .size()
                .height
        };
        let preview = Preview::read(&format!(
            "@@ -0,0 +1,21 @@\n{}",
            "+use example::auth::Refresher;\n".repeat(21)
        ));
        let lines: Vec<CardLine> = preview
            .lines
            .iter()
            .enumerate()
            .map(|(index, line)| CardLine::new(line.clone(), None, index))
            .collect();
        assert_eq!(lines.len(), PREVIEW_LINES);

        let with_footer = File {
            path: "tests/refresh_race.rs".into(),
            full_path: None,
            change: Change::Added,
            counts: preview.counts,
            lines,
            hidden: preview.hidden(),
            pending: false,
            patch_too_large: false,
        };
        let without_footer = File {
            hidden: 0,
            ..with_footer.clone()
        };
        assert_eq!(
            measure(&with_footer, 600.0),
            estimate(PREVIEW_LINES, 0, true)
        );
        assert_eq!(
            measure(&with_footer, 180.0),
            estimate(PREVIEW_LINES, 0, true)
        );
        assert_eq!(
            measure(&without_footer, 600.0),
            estimate(PREVIEW_LINES, 0, false)
        );
        assert_eq!(
            measure(&with_footer, 600.0) - measure(&without_footer, 600.0),
            FOOTER_HEIGHT + DIVIDER_GAP + design::BORDER_WIDTH,
            "a footer under code preview lines adds both the footer row and its hairline separator"
        );

        let multi_hunk_preview = Preview::read(
            "@@ -1,2 +1,2 @@\n-let a = 1;\n+let a = 2;\n@@ -20,4 +20,4 @@\n-let b = 1;\n+let b = 2;\n-let c = 1;\n+let c = 2;\n",
        );
        let multi_hunk = File {
            path: "src/auth.rs".into(),
            full_path: None,
            change: Change::Edited,
            counts: multi_hunk_preview.counts,
            lines: multi_hunk_preview
                .lines
                .iter()
                .enumerate()
                .map(|(index, line)| CardLine::new(line.clone(), None, index))
                .collect(),
            hidden: multi_hunk_preview.hidden(),
            pending: false,
            patch_too_large: true,
        };
        assert_eq!(
            measure(&multi_hunk, 600.0),
            estimate(PREVIEW_LINES, 1, true)
        );
        assert_eq!(
            measure(&multi_hunk, 180.0),
            estimate(PREVIEW_LINES, 1, true)
        );
    }

    #[test]
    fn shortened_file_card_shows_full_path_tooltip_over_its_heading_only() {
        use cosmic::iced::advanced::{Layout, Shell, clipboard, layout, mouse, widget::Tree};
        use cosmic::iced::{Event, Point, Rectangle, Size, Vector, time::Instant, window};
        use std::time::Duration;

        let renderer = crate::tests::headless_renderer();
        let viewport = Rectangle::with_size(Size::new(600.0, 400.0));
        // Whether resting the pointer `y` below the card's top opens a tip,
        // and the card's accessible description.
        let hover_opens_tooltip = |file: &File, y: f32| -> (bool, Option<String>) {
            let mut card = file.view::<()>(Some(()), widget::Id::unique());
            let mut tree = Tree::new(card.as_widget());
            let node = card.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, viewport.size()),
            );
            let bounds = node.bounds();
            let cursor = mouse::Cursor::Available(Point::new(bounds.center_x(), bounds.y + y));
            let accessible = card
                .as_widget()
                .a11y_nodes(Layout::new(&node), &tree, cursor);
            let description = accessible
                .root()
                .first()
                .and_then(|node| node.node().description().map(str::to_owned));

            let t0 = Instant::now();
            for at in [t0, t0 + Duration::from_millis(500)] {
                let mut messages = Vec::new();
                card.as_widget_mut().update(
                    &mut tree,
                    &Event::Window(window::Event::RedrawRequested(at)),
                    Layout::new(&node),
                    cursor,
                    &renderer,
                    &mut clipboard::Null,
                    &mut Shell::new(&mut messages),
                    &viewport,
                );
            }
            let opened = card
                .as_widget_mut()
                .overlay(
                    &mut tree,
                    Layout::new(&node),
                    &renderer,
                    &viewport,
                    Vector::ZERO,
                )
                .is_some();
            (opened, description)
        };
        let heading = HEAD_HEIGHT / 2.0;
        let diff = HEAD_HEIGHT + 1.5 * LINE_HEIGHT;

        let line = |text: &str| {
            CardLine::new(
                Line {
                    added: true,
                    text: text.into(),
                    opens: false,
                    starts_run: false,
                },
                None,
                0,
            )
        };
        let shortened = File {
            path: "src/auth.rs".into(),
            full_path: Some("/project/src/auth.rs".into()),
            change: Change::Edited,
            counts: Some((3, 1)),
            lines: vec![line("let a = 1;"), line("let b = 2;"), line("let c = 3;")],
            hidden: 0,
            pending: false,
            patch_too_large: false,
        };
        let (opened, description) = hover_opens_tooltip(&shortened, heading);
        assert!(
            opened,
            "shortened edit card must open its full-path tooltip over its heading"
        );
        assert_eq!(description.as_deref(), Some("/project/src/auth.rs"));
        let (opened, _) = hover_opens_tooltip(&shortened, diff);
        assert!(
            !opened,
            "reading the card's diff lines must not open the path tooltip"
        );

        let same = File {
            path: "/etc/hosts".into(),
            full_path: Some("/etc/hosts".into()),
            ..shortened.clone()
        };
        let (opened, description) = hover_opens_tooltip(&same, heading);
        assert!(
            !opened,
            "a tooltip repeating the path the card already shows says nothing"
        );
        assert!(
            description.as_deref().unwrap_or_default().is_empty(),
            "a11y description must not repeat a path already in the card's name: {description:?}"
        );

        let without_full = File {
            full_path: None,
            ..shortened
        };
        let (opened, description) = hover_opens_tooltip(&without_full, heading);
        assert!(!opened, "card without a full path must not open a tooltip");
        assert!(description.as_deref().unwrap_or_default().is_empty());
    }
}
