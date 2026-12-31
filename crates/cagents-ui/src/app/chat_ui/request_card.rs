//! What the card of a pending request keeps between frames.
//!
//! A request can carry thousands of changed lines. They are read into rows
//! once, away from the update thread, and until they are the card says so and
//! recommends no answer. Which of them the reader opened belongs to the card
//! too, and a request that changes under its ID gets a new card: nothing
//! opened, read or half pressed on the old one says anything about it.

use super::*;
use crate::chat::subject::{Answered, spelled_out};
use crate::settings::SyntaxTheme;
use std::path::Path;

/// How long a card stands before its answers take a press, after it arrives
/// or something above its answers changes height. A press already on its way
/// was meant for what stood there before.
#[cfg(not(test))]
const SETTLING: Duration = Duration::from_millis(500);
#[cfg(test)]
const SETTLING: Duration = Duration::ZERO;

/// The changed lines a card opens by itself, over all its files. The rest are
/// a press away: every drawn line is a widget.
const OPEN_LINES: usize = 300;

/// The longest text that isn't a patch drawn as it is, which is one paragraph
/// to lay out however long it is.
const MAX_TEXT: usize = 32 * 1024;

/// Tells the cards of this process apart, so what was read for one can't
/// reach another that took over its request or its pane.
static NEXT_CARD: AtomicU64 = AtomicU64::new(1);

/// The cards of a conversation's pending requests.
#[derive(Default)]
pub(super) struct Cards {
    cards: HashMap<String, Card>,
    /// The cards on screen, from the top.
    order: Vec<u64>,
    /// When the answers take a press again; see [`SETTLING`].
    settles_at: Option<Instant>,
    /// The other answers shown.
    open: Option<OpenChoices>,
}

/// The other answers a card shows: the ones that go with `answered`. They
/// belong to the card `serial`, and are gone with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenChoices {
    pub(super) serial: u64,
    pub(super) answered: Answered,
}

/// An answer on a button of its own, and the ones behind the chevron beside it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Face<'a> {
    pub(super) choice: &'a chat::Choice,
    /// The answers that go the same way and cover something else.
    pub(super) others: Option<(Answered, Vec<&'a chat::Choice>)>,
}

/// The narrowest yes to lay out first. Keep its disabled split button in
/// place while a patch is read, so a tall list of terms doesn't flash and
/// disappear. Only [`Card::main_answer`] can recommend it, after reading.
pub(super) fn leading_button<'a>(
    request: &'a chat::Request,
    card: Option<&Card>,
) -> Option<&'a chat::Choice> {
    request.main_answer().filter(|_| {
        matches!(
            request.kind,
            chat::RequestKind::Approval | chat::RequestKind::Plan
        ) && card.is_some_and(|card| card.read().is_none() || card.shows_whole())
    })
}

/// How a card sets out the answers to `request`: a yes and a no, each with the
/// others that go its way behind a chevron.
///
/// Only one this version knows is put behind one. Any other keeps its own
/// button, with its terms under it. So do all of them where the card can't
/// show the request whole, or names no narrowest yes: putting the rest away
/// would recommend what is left.
pub(super) fn set_out<'a>(request: &'a chat::Request, card: Option<&Card>) -> Vec<Face<'a>> {
    let ordered = view::ordered_answers(request);
    let alone = |choice| Face {
        choice,
        others: None,
    };
    let Some(allow) = leading_button(request, card) else {
        return ordered.into_iter().map(alone).collect();
    };
    let deny = refusal(request);
    let (mut allowed, mut refused) = (Vec::new(), Vec::new());
    let mut faces = Vec::new();
    for choice in ordered {
        let own = choice.id == allow.id || deny.is_some_and(|deny| deny.id == choice.id);
        match request.answered_by(choice) {
            Some(Answered::Allowed) if !own => allowed.push(choice),
            Some(Answered::Refused) if !own && deny.is_some() => refused.push(choice),
            _ => faces.push(alone(choice)),
        }
    }
    for face in &mut faces {
        face.others = if face.choice.id == allow.id {
            Some((Answered::Allowed, std::mem::take(&mut allowed)))
        } else if deny.is_some_and(|deny| deny.id == face.choice.id) {
            Some((Answered::Refused, std::mem::take(&mut refused)))
        } else {
            None
        }
        .filter(|(_, others)| !others.is_empty());
    }
    faces
}

/// One pending request's card.
pub(super) struct Card {
    /// The request as it was when this card was made. An answer names it, so
    /// that it can only be given to what the card shows.
    pub(super) request: Arc<chat::Request>,
    pub(super) serial: u64,
    /// The request's own words as they are drawn, with hidden characters
    /// written out: its title, its description and what its answers say.
    pub(super) title: String,
    pub(super) description: String,
    answers: Vec<chat::Choice>,
    /// The request's parts as they are drawn, with hidden characters written
    /// out and without the patches, which are in `changes`.
    pub(super) subject: Option<chat::Subject>,
    pub(super) plan: Option<Plan>,
    changes: Changes,
    /// Whether the reader opened the file that holds what the card can't
    /// show.
    pub(super) opened: bool,
    /// Whether the end of the request was on screen with nothing folded
    /// above it.
    read_to_end: bool,
}

/// A plan's Markdown, parsed once when it arrives.
pub(super) struct Plan {
    pub(super) items: Arc<[cosmic::widget::markdown::Item]>,
    /// Whether it is shown as it was written, since its Markdown would leave
    /// some of it out.
    pub(super) as_written: bool,
    /// Its fences, highlighted when it was parsed.
    pub(super) fences: crate::code_fence::Fences,
}

enum Changes {
    Reading,
    Read {
        drawn: Arc<[Drawn]>,
        /// The syntax theme they are coloured in.
        theme: SyntaxTheme,
        views: Vec<FileView>,
    },
}

/// Why a file yet to be written has no patch: one that makes a file is
/// refused where the file exists, and only writing it tells.
pub(super) const MAY_EXIST: &str = "The file may already exist";
const SPELLED_OUT: &str = "It has hidden characters, shown here as codes";

/// A file's change as the card draws it.
#[derive(Debug, Clone, PartialEq)]
pub enum Drawn {
    Rows(Box<patch_view::PatchModel>),
    /// Not a patch this can read, and shown as the text it is.
    Text(Arc<str>),
    /// No lines change, and the file's name and what happens to it say
    /// everything: an empty file added or deleted, or a file moved.
    Nothing,
    /// The change can't be shown here, or not all of it.
    Unseen,
}

/// How much of a file's change the card shows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct FileView {
    pub(super) open: bool,
    pub(super) patch: patch_view::ViewState,
}

/// What a reader asked of a file in a card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileEvent {
    Open,
    Patch(patch_view::Event),
}

impl Drawn {
    fn of(change: &chat::FileChange, theme: SyntaxTheme) -> Self {
        if change.undrawn().is_some() {
            return Self::Unseen;
        }
        if change.diff.trim().is_empty() {
            return Self::Nothing;
        }
        let diff = spelled_out(&change.diff);
        let model = patch_view::PatchModel::new(
            diff.as_ref().into(),
            Path::new(&change.path),
            change.lines,
            (diff.len() <= CachedItem::HIGHLIGHT_LIMIT).then_some(theme),
        )
        .of_kind(change.kind.clone())
        .unpatchable(if matches!(diff, std::borrow::Cow::Owned(_)) {
            Some(SPELLED_OUT)
        } else {
            (change.kind == chat::ChangeKind::Added).then_some(MAY_EXIST)
        });
        if model.is_raw() {
            return if diff.len() <= MAX_TEXT {
                Self::Text(diff.as_ref().into())
            } else {
                Self::Unseen
            };
        }
        // A patch whose last hunk lacks lines it declares was cut short, and
        // its rows would pass for all of it.
        if model.counts().is_none() {
            return Self::Unseen;
        }
        Self::Rows(Box::new(model))
    }

    fn lines(&self) -> usize {
        match self {
            Self::Rows(model) => model.lines(),
            Self::Text(text) => text.lines().count(),
            Self::Nothing | Self::Unseen => 0,
        }
    }

    /// The lines it adds and removes, where they can be counted.
    pub(super) fn counts(&self) -> Option<(u64, u64)> {
        match self {
            Self::Rows(model) => model
                .counts()
                .map(|(added, removed)| (added.into(), removed.into())),
            Self::Nothing => Some((0, 0)),
            Self::Text(_) | Self::Unseen => None,
        }
    }
}

/// Opens the files from the first on for as long as their lines fit in
/// [`OPEN_LINES`], and the one that doesn't as far as it fits.
fn opened(drawn: &[Drawn]) -> Vec<FileView> {
    let mut left = OPEN_LINES;
    drawn
        .iter()
        .map(|change| {
            let lines = change.lines();
            let mut view = FileView::default();
            let mut shown = lines.min(patch_view::SHOWN_ROWS);
            if let Drawn::Rows(_) = change
                && lines > patch_view::SHOWN_ROWS
            {
                let steps = if lines <= left {
                    lines.div_ceil(patch_view::MORE_LINES)
                } else {
                    left / patch_view::MORE_LINES
                };
                for _ in 0..steps {
                    view.patch.apply(patch_view::Event::ShowMore);
                }
                shown = lines.min((steps * patch_view::MORE_LINES).max(shown));
            } else if let Drawn::Text(_) = change {
                shown = lines;
            }
            view.open = shown <= left;
            if view.open {
                left -= shown;
            }
            view
        })
        .collect()
}

/// The answer that refuses `request` and nothing more: the turn goes on.
pub(super) fn refusal(request: &chat::Request) -> Option<&chat::Choice> {
    let named = request
        .subject
        .as_ref()
        .and_then(|subject| subject.refuses.as_ref());
    request.actions.iter().find(|choice| match named {
        Some(named) => &choice.id == named,
        // A provider that offers to cancel stops the turn with it. An ACP
        // option can have any ID, even "deny" for an affirmative answer.
        None => {
            matches!(choice.id.as_str(), "deny" | "decline" | "reject")
                && request.declined_by(choice) == Some(true)
        }
    })
}

impl Card {
    fn new(request: &chat::Request, theme: SyntaxTheme) -> Self {
        let shown = |text: &str| spelled_out(text).into_owned();
        let description = shown(&request.description);
        let plan = (request.kind == chat::RequestKind::Plan).then(|| {
            let drawable = plan_text::drawable(&description);
            let items = match &drawable {
                Some(source) => crate::code_fence::parse(source),
                None => Arc::from([crate::code_fence::as_typed(&description)]),
            };
            let mut fences = crate::code_fence::Fences::default();
            fences.sync(theme, [&items]);
            Plan {
                items,
                as_written: drawable.is_none(),
                fences,
            }
        });
        let subject = request.subject.as_deref().map(|subject| chat::Subject {
            heading: shown(&subject.heading),
            reason: shown(&subject.reason),
            literal: shown(&subject.literal),
            changes: Vec::new(),
            notes: subject.notes.iter().map(|note| shown(note)).collect(),
            details: subject
                .details
                .iter()
                .map(|detail| chat::Detail {
                    label: shown(&detail.label),
                    value: shown(&detail.value),
                })
                .collect(),
            unshown: shown(&subject.unshown),
            whole: subject.whole.clone(),
            allows: subject.allows.clone(),
            refuses: subject.refuses.clone(),
        });
        let answers = request
            .actions
            .iter()
            .map(|choice| chat::Choice {
                id: choice.id.clone(),
                label: shown(&choice.label),
                description: shown(&choice.description),
            })
            .collect();
        let changes = if request
            .subject
            .as_ref()
            .is_none_or(|subject| subject.changes.is_empty())
        {
            Changes::Read {
                drawn: Arc::new([]),
                theme,
                views: Vec::new(),
            }
        } else {
            Changes::Reading
        };
        Self {
            request: Arc::new(request.clone()),
            serial: NEXT_CARD.fetch_add(1, Ordering::Relaxed),
            title: shown(&request.title),
            description,
            answers,
            subject,
            plan,
            changes,
            opened: false,
            read_to_end: false,
        }
    }

    /// Whether the card scrolls what it asks about by itself, above answers
    /// that stay in view. Approvals, plans, and questions with fields all pin
    /// their action buttons so Submit / Allow / Skip never scroll off-screen.
    pub(super) fn keeps_answers_in_view(&self) -> bool {
        self.plan.is_some()
            || self.subject.is_some()
            || (self.request.kind == chat::RequestKind::Question && !self.request.fields.is_empty())
    }

    /// An answer the request offers, as its button and its terms say it.
    pub(super) fn answer(&self, id: &str) -> Option<&chat::Choice> {
        self.answers.iter().find(|choice| choice.id == id)
    }

    /// The files the request would change, in its order.
    pub(super) fn files(&self) -> &[chat::FileChange] {
        self.request
            .subject
            .as_ref()
            .map_or(&[], |subject| subject.changes.as_slice())
    }

    /// Each file's change and how much of it is shown, or `None` while they
    /// are being read.
    pub(super) fn read(&self) -> Option<impl Iterator<Item = (&Drawn, &FileView)>> {
        match &self.changes {
            Changes::Reading => None,
            Changes::Read { drawn, views, .. } => Some(drawn.iter().zip(views)),
        }
    }

    /// Whether everything the request would do is on the card.
    pub(super) fn shows_whole(&self) -> bool {
        self.request.shows_whole()
            && self
                .read()
                .is_some_and(|mut read| read.all(|(change, _)| *change != Drawn::Unseen))
    }

    /// Whether every file's change is open to its last line.
    fn unfolded(&self) -> bool {
        self.read().is_some_and(|mut read| {
            read.all(|(change, view)| match change {
                Drawn::Rows(model) => view.open && !model.capped(&view.patch),
                Drawn::Text(_) => view.open,
                Drawn::Nothing | Drawn::Unseen => true,
            })
        })
    }

    /// Whether the reader has yet to reach the end of the request, and would
    /// have seen all of it there.
    pub(super) fn awaits_end(&self) -> bool {
        !self.read_to_end && self.unfolded()
    }

    /// The answer the card may make its main one: the narrowest yes, once
    /// what it allows is all there to see and was read to its end.
    pub(super) fn main_answer(&self) -> Option<&chat::Choice> {
        self.request
            .main_answer()
            .filter(|_| self.read_to_end && self.shows_whole())
    }

    fn unread(&self, theme: SyntaxTheme) -> bool {
        match &self.changes {
            Changes::Reading => true,
            Changes::Read {
                drawn,
                theme: read_in,
                ..
            } => !drawn.is_empty() && *read_in != theme,
        }
    }
}

impl Cards {
    /// Follows `requests`: a new or changed one gets a card, and one no
    /// longer pending loses it.
    pub(super) fn follow(&mut self, requests: &[chat::Request], theme: SyntaxTheme) {
        self.cards
            .retain(|id, _| requests.iter().any(|request| &request.id == id));
        for request in requests {
            let kept = self
                .cards
                .get(&request.id)
                .is_some_and(|card| *card.request == *request);
            if !kept {
                self.cards
                    .insert(request.id.clone(), Card::new(request, theme));
            }
        }
        let order: Vec<_> = requests
            .iter()
            .filter_map(|request| self.get(&request.id))
            .map(|card| card.serial)
            .collect();
        self.open.take_if(|open| !order.contains(&open.serial));
        if order != self.order {
            if !order.is_empty() {
                self.settle(SETTLING);
            }
            self.order = order;
        }
    }

    /// The other answers shown.
    pub(super) fn open_choices(&self) -> Option<OpenChoices> {
        self.open
    }

    /// Shows the other answers `open`, or none, which moves what stands above
    /// them.
    pub(super) fn show_choices(&mut self, open: Option<OpenChoices>) {
        let open = open.filter(|open| self.made(open.serial).is_some());
        if self.open != open {
            self.open = open;
            self.moved();
        }
    }

    pub(super) fn get(&self, request: &str) -> Option<&Card> {
        self.cards.get(request)
    }

    /// The card made with this serial, unless it is gone.
    pub(super) fn made(&self, serial: u64) -> Option<&Card> {
        self.cards.values().find(|card| card.serial == serial)
    }

    /// The cards on screen, from the top.
    pub(super) fn in_order(&self) -> impl Iterator<Item = &Card> {
        self.order.iter().filter_map(|serial| self.made(*serial))
    }

    fn by_serial(&mut self, serial: u64) -> Option<&mut Card> {
        self.cards.values_mut().find(|card| card.serial == serial)
    }

    /// Colours the plans in `theme`. The changes are read again for it; see
    /// [`Self::readings`].
    pub(super) fn set_theme(&mut self, theme: SyntaxTheme) {
        for card in self.cards.values_mut() {
            if let Some(plan) = &mut card.plan {
                plan.fences.sync(theme, [&plan.items]);
            }
        }
    }

    /// Takes what was read of a card's changes, unless the card is gone.
    pub(super) fn take(&mut self, serial: u64, read: Arc<[Drawn]>, read_in: SyntaxTheme) {
        let Some(card) = self.by_serial(serial) else {
            return;
        };
        match &mut card.changes {
            // Coloured again: the rows are the same, and stay as opened.
            Changes::Read {
                drawn,
                theme,
                views,
            } if views.len() == read.len() => {
                *drawn = read;
                *theme = read_in;
            }
            changes => {
                *changes = Changes::Read {
                    views: opened(&read),
                    drawn: read,
                    theme: read_in,
                };
                // The rows push the answers down as they come in.
                self.settle(SETTLING);
            }
        }
    }

    /// Follows `event` in a file of the card `serial`. A copy names the file
    /// from `place`.
    pub(super) fn change_file(
        &mut self,
        serial: u64,
        file: usize,
        event: FileEvent,
        place: &patch_view::Place,
    ) -> Task<Message> {
        if let Some(Card {
            changes: Changes::Read { views, drawn, .. },
            ..
        }) = self.by_serial(serial)
            && let Some(view) = views.get_mut(file)
        {
            match event {
                FileEvent::Open => view.open = true,
                FileEvent::Patch(event) => {
                    if let Some(Drawn::Rows(model)) = drawn.get(file) {
                        return model.update(&mut view.patch, event, place);
                    }
                }
            }
        }
        Task::none()
    }

    /// Notes that the end of a card's request was on screen.
    pub(super) fn note_end(&mut self, serial: u64) {
        if let Some(card) = self.by_serial(serial)
            && card.awaits_end()
        {
            card.read_to_end = true;
        }
    }

    /// The file that holds the changes a card can't show.
    pub(super) fn whole(&self, serial: u64) -> Option<std::path::PathBuf> {
        self.made(serial)?
            .subject
            .as_ref()?
            .whole
            .as_ref()
            .map(Into::into)
    }

    /// Notes that `path` was opened, which may hold what a card can't show.
    pub(super) fn note_opened(&mut self, path: &Path) {
        for card in self.cards.values_mut() {
            card.opened |= card
                .subject
                .as_ref()
                .and_then(|subject| subject.whole.as_deref())
                .is_some_and(|whole| Path::new(whole) == path);
        }
    }

    pub(super) fn settle(&mut self, after: Duration) {
        self.settles_at = Some(Instant::now() + after);
    }

    /// Notes that the answers moved for something the reader did.
    pub(super) fn moved(&mut self) {
        self.settle(SETTLING);
    }

    /// Whether the cards moved so lately that a press on an answer may have
    /// been meant for something else.
    pub(super) fn settling(&self) -> bool {
        self.settles_at.is_some_and(|at| Instant::now() < at)
    }

    /// Notes that the answers take a press again.
    pub(super) fn settled(&mut self) {
        if !self.settling() {
            self.settles_at = None;
        }
    }

    /// Reads the changes not read yet, and says when the answers may be
    /// pressed.
    pub(super) fn subscriptions(
        &self,
        target: Target,
        theme: SyntaxTheme,
    ) -> impl Iterator<Item = Subscription<Message>> + '_ {
        let settles = self.settles_at.map(|at| settles(target, at));
        self.cards
            .values()
            .filter(move |card| card.unread(theme))
            .map(move |card| {
                Subscription::run_with(
                    Reading {
                        target,
                        serial: card.serial,
                        theme,
                        request: card.request.clone(),
                    },
                    reading,
                )
            })
            .chain(settles)
    }
}

#[cfg(test)]
impl Cards {
    /// Reads the changes at once, as the subscriptions do in time.
    pub(super) fn read_for_test(&mut self) {
        let theme = SyntaxTheme::default();
        let read: Vec<_> = self
            .cards
            .values()
            .map(|card| (card.serial, draw(&card.request, theme)))
            .collect();
        for (serial, drawn) in read {
            self.take(serial, drawn, theme);
        }
    }

    /// Reads the changes, and every card to its end.
    pub(super) fn read_to_end_for_test(&mut self) {
        self.read_for_test();
        for serial in self.order.clone() {
            self.note_end(serial);
        }
    }
}

#[derive(Hash)]
struct Settling {
    target: Target,
    at: Instant,
}

/// Has [`Action::RequestsSettled`] sent at `at`.
pub(super) fn settles(target: Target, at: Instant) -> Subscription<Message> {
    Subscription::run_with(Settling { target, at }, settling)
}

fn settling(wait: &Settling) -> impl iced::futures::Stream<Item = Message> + use<> {
    let (target, at) = (wait.target, tokio::time::Instant::from_std(wait.at));
    iced::futures::stream::once(async move {
        tokio::time::sleep_until(at).await;
        Message::ChatUi(Action::RequestsSettled(target))
    })
}

struct Reading {
    target: Target,
    serial: u64,
    theme: SyntaxTheme,
    request: Arc<chat::Request>,
}

/// The serial stands for the request, which can be long.
impl std::hash::Hash for Reading {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        (self.target, self.serial, self.theme).hash(state);
    }
}

fn reading(read: &Reading) -> impl iced::futures::Stream<Item = Message> + use<> {
    let &Reading {
        target,
        serial,
        theme,
        ref request,
    } = read;
    let request = request.clone();
    iced::futures::stream::once(async move {
        let files = request
            .subject
            .as_ref()
            .map_or(0, |subject| subject.changes.len());
        let drawn = tokio::task::spawn_blocking(move || draw(&request, theme))
            .await
            // What couldn't be read must not pass for nothing to see.
            .unwrap_or_else(|_| vec![Drawn::Unseen; files].into());
        Message::ChatUi(Action::RequestRead(target, serial, drawn, theme))
    })
}

fn draw(request: &chat::Request, theme: SyntaxTheme) -> Arc<[Drawn]> {
    request.subject.as_ref().map_or_else(
        || Arc::new([]) as Arc<[Drawn]>,
        |subject| {
            subject
                .changes
                .iter()
                .map(|change| Drawn::of(change, theme))
                .collect()
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::{ChangeKind, Choice, FileChange, LineOrigin, Request, Subject};

    fn patch(lines: usize) -> String {
        format!("@@ -0,0 +1,{lines} @@\n{}", "+line\n".repeat(lines))
    }

    fn change(path: &str, diff: &str) -> FileChange {
        FileChange {
            path: path.into(),
            kind: ChangeKind::Updated,
            diff: diff.into(),
            lines: LineOrigin::File,
            patch_too_large: false,
        }
    }

    fn asks(id: &str, changes: Vec<FileChange>) -> Request {
        let choice = |id: &str, label: &str| Choice {
            id: id.into(),
            label: label.into(),
            description: String::new(),
        };
        Request {
            kind: chat::RequestKind::Approval,
            id: id.into(),
            title: "File change approval".into(),
            description: String::new(),
            fields: Vec::new(),
            actions: vec![choice("allow", "Allow once"), choice("deny", "Deny")],
            subject: Some(Box::new(Subject {
                heading: "Codex wants to edit a file".into(),
                changes,
                allows: Some("allow".into()),
                refuses: Some("deny".into()),
                ..Subject::default()
            })),
        }
    }

    #[test]
    fn a_change_is_recommended_only_once_all_of_it_is_drawn() {
        let mut cards = Cards::default();
        let mut follow = |diff: &str| {
            cards.follow(
                &[asks("ask", vec![change("a.rs", diff)])],
                SyntaxTheme::default(),
            );
            let before = cards.get("ask").unwrap().main_answer().is_some();
            cards.read_to_end_for_test();
            let card = cards.get("ask").unwrap();
            (before, card.main_answer().is_some())
        };
        assert_eq!(follow(&patch(3)), (false, true));
        // Cut short in its last hunk, its rows are only part of it.
        assert_eq!(
            follow("@@ -1,3 +1,3 @@\n-a\n+b\n"),
            (false, false),
            "a hunk without all its lines"
        );
        // Text that isn't a patch is shown as it is, within reason.
        assert_eq!(follow("@@ changed\n+b\n"), (false, true));
        let long = format!("@@ changed\n+{}\n", "b".repeat(MAX_TEXT));
        assert_eq!(follow(&long), (false, false));
    }

    #[test]
    fn allowing_is_recommended_only_after_the_end_was_seen_with_nothing_folded() {
        let theme = SyntaxTheme::default();
        let mut cards = Cards::default();
        let recommended = |cards: &Cards| cards.get("ask").unwrap().main_answer().is_some();
        let first = asks(
            "ask",
            vec![change("a.rs", &patch(290)), change("b.rs", &patch(240))],
        );
        cards.follow(std::slice::from_ref(&first), theme);
        cards.read_for_test();
        let serial = cards.get("ask").unwrap().serial;
        assert!(!recommended(&cards));

        // The end, with a file above it folded.
        cards.note_end(serial);
        assert!(!recommended(&cards));
        // Opened, but only as far as its first rows.
        let place = &patch_view::Place::default();
        let _ = cards.change_file(serial, 1, FileEvent::Open, place);
        cards.note_end(serial);
        assert!(!recommended(&cards));
        for _ in 0..2 {
            let more = FileEvent::Patch(patch_view::Event::ShowMore);
            let _ = cards.change_file(serial, 1, more, place);
        }
        assert!(!recommended(&cards), "the end has to be seen again");
        cards.note_end(serial);
        assert!(recommended(&cards));

        // It stays for this request, and another starts over.
        cards.follow(std::slice::from_ref(&first), theme);
        assert!(recommended(&cards));
        let second = asks("ask", vec![change("a.rs", &patch(3))]);
        cards.follow(std::slice::from_ref(&second), theme);
        cards.read_for_test();
        cards.note_end(serial);
        assert!(!recommended(&cards), "the end seen was the first request's");
        cards.read_to_end_for_test();
        assert!(recommended(&cards));
    }

    #[test]
    fn a_request_that_changes_gets_a_new_card() {
        let mut cards = Cards::default();
        let theme = SyntaxTheme::default();
        let first = asks("ask", vec![change("a.rs", &patch(3))]);
        cards.follow(std::slice::from_ref(&first), theme);
        let serial = cards.get("ask").unwrap().serial;
        let stale = draw(&first, theme);
        cards.follow(std::slice::from_ref(&first), theme);
        assert_eq!(cards.get("ask").unwrap().serial, serial);

        let second = asks("ask", vec![change("b.rs", &patch(3))]);
        cards.follow(std::slice::from_ref(&second), theme);
        assert_ne!(cards.get("ask").unwrap().serial, serial);
        // What was read of the first says nothing about the second.
        cards.take(serial, stale, theme);
        assert!(cards.get("ask").unwrap().read().is_none());
        assert!(cards.get("ask").unwrap().main_answer().is_none());
        cards.follow(&[], theme);
        assert!(cards.get("ask").is_none());
    }

    #[test]
    fn files_open_from_the_first_until_the_card_is_long() {
        let theme = SyntaxTheme::default();
        let drawn = |lines: &[usize]| {
            let changes = lines
                .iter()
                .map(|lines| change("a.rs", &patch(*lines)))
                .collect();
            draw(&asks("ask", changes), theme)
        };
        let more = |times: usize| {
            let mut view = patch_view::ViewState::default();
            for _ in 0..times {
                view.apply(patch_view::Event::ShowMore);
            }
            view
        };
        let views = opened(&drawn(&[10, 40, 200, 240, 10]));
        assert!(views[0].open && views[0].patch == more(0));
        assert!(views[1].open && views[1].patch == more(1));
        assert!(views[2].open && views[2].patch == more(1));
        // Fifty lines are left: too few for another step, enough for its
        // first rows.
        assert!(views[3].open && views[3].patch == more(0));
        assert!(views[4].open);
        let views = opened(&drawn(&[290, 240]));
        assert!(views[0].open && views[0].patch == more(2));
        assert!(!views[1].open);
    }

    #[test]
    fn hidden_characters_are_drawn_as_their_codes() {
        let hidden = change("a.rs", "@@ -0,0 +1 @@\n+if ok \u{202e}{\n");
        let Drawn::Rows(model) = Drawn::of(&hidden, SyntaxTheme::default()) else {
            panic!("a patch");
        };
        assert!(format!("{model:?}").contains("u{202e}"));
        assert!(!format!("{model:?}").contains('\u{202e}'));
    }

    /// A patch copied from a card would hold the codes, or make a file that
    /// may be there already.
    #[test]
    fn a_card_says_why_its_change_makes_no_patch() {
        let refusal = |kind, diff: &str| {
            let change = chat::FileChange {
                kind,
                ..change("a.rs", diff)
            };
            let Drawn::Rows(model) = Drawn::of(&change, SyntaxTheme::default()) else {
                panic!("a patch");
            };
            model.why_unpatchable()
        };
        let edit = "@@ -1 +1 @@\n-a\n+b\n";
        assert_eq!(refusal(chat::ChangeKind::Updated, edit), None);
        assert_eq!(
            refusal(chat::ChangeKind::Updated, "@@ -1 +1 @@\n-\u{202e}a\n+b\n"),
            Some(SPELLED_OUT)
        );
        assert_eq!(
            refusal(chat::ChangeKind::Added, "@@ -0,0 +1 @@\n+b\n"),
            Some(MAY_EXIST)
        );
    }

    #[test]
    fn answers_wait_while_the_cards_move() {
        let mut cards = Cards::default();
        cards.settle(Duration::from_secs(60));
        assert!(cards.settling());
        // A wait that ended before the cards moved again doesn't end this
        // one.
        cards.settled();
        assert!(cards.settling());
        cards.settle(Duration::ZERO);
        cards.settled();
        assert!(!cards.settling() && cards.settles_at.is_none());
    }
}
