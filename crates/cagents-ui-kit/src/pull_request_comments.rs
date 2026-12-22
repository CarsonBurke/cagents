//! The comments the person keeps with a pull request, beneath its page, and
//! the field they are written in.
//!
//! The daemon keeps them. A comment is shown from the moment it is written
//! and stays here, with what was typed and not finished, until the daemon has
//! it: the application saves [`State::drafts`] with the window.

mod view;

use std::{
    collections::{BTreeMap, HashMap},
    time::{Duration, Instant},
};

use cosmic::iced::widget::text_editor::{self, Motion};
use uuid::Uuid;

use crate::{
    candidates::{
        MAX_TEXT_BYTES,
        items::{Comment, ItemRecord, ItemRef, ItemRequest, Place},
    },
    github::PullRequestKey,
};

/// How long after an arrow moved through the text another press of it is
/// still the same movement. An arrow held to reach the end of a comment stops
/// there instead of running on through the list.
const HELD: Duration = Duration::from_millis(250);

const TOO_LONG: &str = "A comment can be up to 32 KB long. Shorten it to keep it.";
const OUTDATED: &str = "This computer's cagents service is older than this window and can't keep comments yet. Restart cagents, then try again.";

/// Names a pull request, by the one spelling that all its addresses share.
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(transparent)]
pub struct Key(String);

/// What isn't the daemon's yet, by pull request.
pub type Drafts = BTreeMap<Key, Draft>;

/// The pull request a page is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct About {
    key: Key,
    address: String,
    branch: String,
    head: Option<String>,
}

impl About {
    /// `branch` is the pull request's own, and `head` the full ID of the
    /// commit it is shown at. Both can still be unknown while it opens.
    pub fn new(address: String, branch: Option<&str>, head: Option<&str>) -> Option<Self> {
        let named = PullRequestKey::from_url(&address).ok()?;
        Some(Self {
            key: Key(named.canonical()),
            branch: match branch {
                Some(branch) if !branch.is_empty() => branch.to_owned(),
                _ => format!("pull/{}", named.number),
            },
            address,
            head: head
                .filter(|head| crate::repository::Oid::parse((*head).to_owned()).is_ok())
                .map(str::to_owned),
        })
    }

    pub fn key(&self) -> &Key {
        &self.key
    }
}

#[derive(Debug, Clone)]
pub enum Action {
    Edit(text_editor::Action),
    /// Keeps what is written.
    Keep,
    /// An arrow was pressed: up or down through the text, and from its first
    /// or last line on to the next pull request of the list.
    Step(isize),
    /// The keyboard goes back to where the page was opened from.
    Leave,
    /// Puts a comment back in the field to change it.
    Reword(Uuid),
    /// Leaves the comment in the field as it was.
    StopRewording,
    Remove(Uuid),
    /// Sends what couldn't be sent, and reads what couldn't be read, again.
    Again,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effect {
    /// Goes this many pull requests on in the list, keeping the comment if
    /// there is another.
    Walk(isize),
    /// The keyboard goes back to the list.
    Leave,
    /// The keyboard goes to the field.
    Focus,
    /// What isn't the daemon's yet changed.
    Save,
}

/// A change the daemon couldn't be told.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unkept {
    /// What it means for the person.
    pub notice: String,
    pub error: String,
}

/// A change the daemon has yet to keep.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Write {
    id: Uuid,
    /// See [`ItemRef::of_pull_request`].
    address: String,
    branch: String,
    change: Change,
    /// Why the last attempt failed.
    #[serde(skip)]
    error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum Change {
    Comment { text: String, head: Option<String> },
    Reword { revision: u32, text: String },
    Remove { revision: u32 },
}

impl Change {
    fn text(&self) -> Option<&str> {
        match self {
            Self::Comment { text, .. } | Self::Reword { text, .. } => Some(text),
            Self::Remove { .. } => None,
        }
    }
}

impl Write {
    fn standing(&self) -> Standing<'_> {
        match &self.error {
            Some(error) => Standing::Failed(error),
            None => Standing::Keeping,
        }
    }

    /// Whether `comment` already says what this would have it say.
    fn says(&self, comment: &Comment) -> bool {
        self.change.text() == Some(comment.text.as_str())
    }

    fn removes(&self) -> bool {
        matches!(self.change, Change::Remove { .. })
    }

    fn unkept(&self, error: String) -> Unkept {
        let on = PullRequestKey::from_url(&self.address)
            .map(|named| format!(" on #{} in {}", named.number, named.repository.name))
            .unwrap_or_default();
        Unkept {
            notice: if self.removes() {
                format!("Your comment{on} isn't deleted yet.")
            } else {
                format!("Your comment{on} isn't saved yet.")
            },
            error,
        }
    }

    fn request(&self) -> ItemRequest {
        let item = ItemRef::of_pull_request(self.address.clone(), &self.branch);
        let id = self.id;
        match self.change.clone() {
            Change::Comment { text, head } => ItemRequest::Comment {
                item,
                id,
                text,
                place: None,
                head,
            },
            Change::Reword { revision, text } => ItemRequest::Reword {
                item,
                id,
                revision,
                text,
            },
            Change::Remove { revision } => ItemRequest::Remove { item, id, revision },
        }
    }
}

/// The comment in the field, when it is one that was kept before.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Rewording {
    id: Uuid,
    revision: u32,
}

/// What of one pull request's comments isn't the daemon's yet.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Draft {
    #[serde(skip_serializing_if = "String::is_empty")]
    text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    rewording: Option<Rewording>,
    #[serde(skip_serializing_if = "String::is_empty")]
    aside: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    writes: Vec<Write>,
}

/// What a page asks the daemon. One at a time, so that each answer is newer
/// than what the page has.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Asked {
    Read,
    Write(Write),
}

#[derive(Default)]
struct Page {
    /// Oldest first.
    kept: Vec<Comment>,
    read: bool,
    /// The daemon may have others by now.
    stale: bool,
    asked: Option<Asked>,
    /// Why the comments couldn't be read.
    unread: Option<String>,
    /// Absent until something is typed.
    text: Option<text_editor::Content<cosmic::Renderer>>,
    rewording: Option<Rewording>,
    /// What was being written when another comment was put in the field.
    aside: String,
    writes: Vec<Write>,
    /// Why the text in the field can't be kept.
    refusal: Option<&'static str>,
}

/// One comment, as the page shows it.
struct Shown<'a> {
    id: Uuid,
    text: &'a str,
    kept: Option<&'a Comment>,
    standing: Standing<'a>,
    /// Whether what isn't the daemon's yet is that it goes.
    removing: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Standing<'a> {
    Kept,
    Keeping,
    Failed(&'a str),
}

#[derive(Default)]
pub struct State {
    pages: HashMap<Key, Page>,
    /// What a page shows before anything is typed there.
    empty: text_editor::Content<cosmic::Renderer>,
    /// When an arrow last moved through the text.
    moved: Option<Instant>,
}

impl State {
    /// The pages with what the window saved of them.
    pub fn restored(drafts: &Drafts) -> Self {
        let pages = drafts
            .iter()
            .map(|(key, draft)| {
                let draft = draft.clone();
                let page = Page {
                    text: (!draft.text.is_empty())
                        .then(|| text_editor::Content::with_text(&draft.text)),
                    rewording: draft.rewording,
                    aside: draft.aside,
                    writes: draft.writes,
                    ..Page::default()
                };
                (key.clone(), page)
            })
            .collect();
        Self {
            pages,
            ..Self::default()
        }
    }

    /// What isn't the daemon's yet, by pull request.
    pub fn drafts(&self) -> Drafts {
        self.pages
            .iter()
            .filter_map(|(key, page)| {
                let draft = Draft {
                    text: page.written(),
                    rewording: page.rewording,
                    aside: page.aside.clone(),
                    writes: page.writes.clone(),
                };
                (draft != Draft::default()).then(|| (key.clone(), draft))
            })
            .collect()
    }

    /// Whether the daemon has yet to be asked for the comments of `about` as
    /// they are now. One that couldn't say isn't asked again by itself.
    pub fn wants_read(&self, about: &About) -> bool {
        self.pages.get(&about.key).is_none_or(|page| {
            page.asked.is_none() && (page.stale || (!page.read && page.unread.is_none()))
        })
    }

    /// The daemon's comments may have changed: a page shows what it has until
    /// it reads them again.
    pub fn changed(&mut self) {
        for page in self.pages.values_mut() {
            page.stale = true;
        }
    }

    /// The daemon can be asked again after it couldn't be reached. Gives the
    /// pages that have something for it.
    pub fn reconnected(&mut self) -> Vec<Key> {
        self.changed();
        for page in self.pages.values_mut() {
            page.unread = None;
        }
        self.pages
            .iter_mut()
            .filter(|(_, page)| !page.writes.is_empty())
            .map(|(key, page)| {
                page.try_again();
                key.clone()
            })
            .collect()
    }

    /// What to ask the daemon next to show `about`.
    pub fn read(&mut self, about: &About) -> Option<ItemRequest> {
        let page = self.pages.entry(about.key.clone()).or_default();
        if !page.read && page.unread.is_none() {
            page.stale = true;
        }
        page.next(Some(about))
    }

    /// What the page `key` has yet to tell the daemon.
    pub fn write(&mut self, key: &Key) -> Option<ItemRequest> {
        self.pages.get_mut(key)?.next(None)
    }

    /// Takes the daemon's answer to what page `key` asked last, `None` from
    /// one that can't keep comments. Gives what it couldn't be told.
    pub fn answered(
        &mut self,
        key: &Key,
        answer: Result<Option<Vec<ItemRecord>>, String>,
    ) -> Option<Unkept> {
        let page = self.pages.get_mut(key)?;
        let asked = page.asked.take()?;
        let answer = answer.and_then(|records| records.ok_or_else(|| OUTDATED.to_owned()));
        match (asked, answer) {
            (asked, Ok(records)) => {
                page.kept = records
                    .into_iter()
                    .flat_map(|record| record.comments)
                    .collect();
                page.read = true;
                page.unread = None;
                if let Asked::Write(sent) = asked {
                    page.settle(&sent);
                }
                page.settle_lost_answers();
                None
            }
            (Asked::Read, Err(error)) => {
                page.unread = Some(error);
                None
            }
            (Asked::Write(sent), Err(error)) => {
                // It may have kept it all the same.
                page.stale = true;
                let write = page.writes.iter_mut().find(|write| write.id == sent.id)?;
                write.error = Some(error.clone());
                Some(write.unkept(error))
            }
        }
    }

    /// Keeps what is written on `about`, if anything is. Whether it did.
    pub fn keep(&mut self, about: &About) -> bool {
        self.pages
            .get_mut(&about.key)
            .is_some_and(|page| page.keep(about))
    }

    pub fn update(&mut self, about: &About, action: Action, now: Instant) -> Vec<Effect> {
        let page = self.pages.entry(about.key.clone()).or_default();
        match action {
            Action::Edit(action) => {
                let edits = action.is_edit();
                page.text
                    .get_or_insert_with(text_editor::Content::new)
                    .perform(action);
                if edits {
                    page.refusal = None;
                    vec![Effect::Save]
                } else {
                    Vec::new()
                }
            }
            Action::Keep => {
                if page.keep(about) {
                    vec![Effect::Save, Effect::Leave]
                } else {
                    Vec::new()
                }
            }
            Action::Step(step) => {
                if page.is_too_long() {
                    return Vec::new();
                }
                let within = page.text.as_mut().is_some_and(|text| {
                    let before = text.cursor();
                    text.perform(text_editor::Action::Move(if step < 0 {
                        Motion::Up
                    } else {
                        Motion::Down
                    }));
                    text.cursor() != before
                });
                let held = self
                    .moved
                    .is_some_and(|moved| now.saturating_duration_since(moved) < HELD);
                if within || held {
                    self.moved = Some(now);
                    return Vec::new();
                }
                vec![Effect::Walk(step)]
            }
            Action::Leave => vec![Effect::Leave],
            Action::Reword(id) => {
                let Some((text, revision)) = page.rewordable(id) else {
                    return Vec::new();
                };
                if page.rewording.is_none() {
                    page.aside = page.written();
                }
                page.rewording = Some(Rewording { id, revision });
                page.put(&text);
                vec![Effect::Save, Effect::Focus]
            }
            Action::StopRewording => {
                page.stop_rewording();
                vec![Effect::Save, Effect::Focus]
            }
            Action::Remove(id) => {
                page.remove(about, id);
                vec![Effect::Save]
            }
            Action::Again => {
                page.try_again();
                page.unread = None;
                page.stale = true;
                vec![Effect::Save]
            }
        }
    }
}

impl Page {
    fn written(&self) -> String {
        self.text
            .as_ref()
            .map(text_editor::Content::text)
            .unwrap_or_default()
    }

    /// Puts `text` in the field, with the cursor after it.
    fn put(&mut self, text: &str) {
        self.refusal = None;
        self.text = (!text.is_empty()).then(|| {
            let mut content = text_editor::Content::with_text(text);
            content.perform(text_editor::Action::Move(Motion::DocumentEnd));
            content
        });
    }

    /// Whether the text in the field is too long to keep, which it then says.
    fn is_too_long(&mut self) -> bool {
        let too_long = self.written().trim().len() > MAX_TEXT_BYTES;
        self.refusal = too_long.then_some(TOO_LONG);
        too_long
    }

    fn stop_rewording(&mut self) {
        self.rewording = None;
        let aside = std::mem::take(&mut self.aside);
        self.put(&aside);
    }

    fn next(&mut self, about: Option<&About>) -> Option<ItemRequest> {
        if self.asked.is_some() {
            return None;
        }
        if let Some(write) = self.writes.iter().find(|write| write.error.is_none()) {
            let request = write.request();
            self.asked = Some(Asked::Write(write.clone()));
            return Some(request);
        }
        let about = about.filter(|_| self.stale)?;
        self.stale = false;
        self.asked = Some(Asked::Read);
        Some(ItemRequest::Read {
            items: vec![ItemRef::of_pull_request(
                about.address.clone(),
                &about.branch,
            )],
        })
    }

    fn keep(&mut self, about: &About) -> bool {
        let text = self.written().trim().to_owned();
        if text.is_empty() {
            return false;
        }
        if self.is_too_long() {
            return false;
        }
        match self.rewording {
            None => self.push(
                about,
                Uuid::new_v4(),
                Change::Comment {
                    text,
                    head: about.head.clone(),
                },
            ),
            Some(Rewording { id, revision }) => {
                let same = self
                    .shown()
                    .iter()
                    .any(|shown| shown.id == id && shown.text == text);
                if let Some(write) = self
                    .writes
                    .iter_mut()
                    .find(|write| write.id == id && write.change.text().is_some())
                {
                    if let Change::Comment { text: said, .. } | Change::Reword { text: said, .. } =
                        &mut write.change
                    {
                        *said = text;
                    }
                    write.error = None;
                } else if !same {
                    self.push(about, id, Change::Reword { revision, text });
                }
            }
        }
        self.stop_rewording();
        true
    }

    fn push(&mut self, about: &About, id: Uuid, change: Change) {
        self.writes.retain(|write| write.id != id);
        self.writes.push(Write {
            id,
            address: about.address.clone(),
            branch: about.branch.clone(),
            change,
            error: None,
        });
    }

    /// What comment `id` says and at which revision, unless it is on its way
    /// to the daemon.
    fn rewordable(&self, id: Uuid) -> Option<(String, u32)> {
        let shown = self.shown().into_iter().find(|shown| shown.id == id)?;
        if shown.standing == Standing::Keeping {
            return None;
        }
        let revision = self
            .writes
            .iter()
            .find_map(|write| match write.change {
                Change::Reword { revision, .. } if write.id == id => Some(revision),
                _ => None,
            })
            .or_else(|| shown.kept.map(|comment| comment.revision))
            .unwrap_or_default();
        Some((shown.text.to_owned(), revision))
    }

    fn remove(&mut self, about: &About, id: Uuid) {
        if self.rewording.is_some_and(|rewording| rewording.id == id) {
            self.stop_rewording();
        }
        if matches!(&self.asked, Some(Asked::Write(sent)) if sent.id == id) {
            return;
        }
        self.writes.retain(|write| write.id != id);
        if let Some(revision) = self
            .kept
            .iter()
            .find(|comment| comment.id == id)
            .map(|comment| comment.revision)
        {
            self.push(about, id, Change::Remove { revision });
        } else {
            // One whose answer was lost may be the daemon's after all.
            self.stale = true;
        }
    }

    fn try_again(&mut self) {
        for write in &mut self.writes {
            if write.error.take().is_none() {
                continue;
            }
            // What was refused because the comment changed since goes by what
            // it says now, which the page has read.
            let now = self.kept.iter().find(|comment| comment.id == write.id);
            match (&mut write.change, now) {
                (Change::Reword { revision, .. } | Change::Remove { revision }, Some(now)) => {
                    *revision = now.revision;
                }
                // It is gone, though the person still has something to say.
                (Change::Reword { text, .. }, None) if self.read => {
                    let text = std::mem::take(text);
                    write.id = Uuid::new_v4();
                    write.change = Change::Comment { text, head: None };
                }
                _ => {}
            }
        }
    }

    /// The daemon has `sent`. What was written over it since goes next.
    fn settle(&mut self, sent: &Write) {
        let revision = self
            .kept
            .iter()
            .find(|comment| comment.id == sent.id)
            .map(|comment| comment.revision);
        if let (Some(rewording), Some(revision)) = (&mut self.rewording, revision)
            && rewording.id == sent.id
        {
            rewording.revision = revision;
        }
        let Some(at) = self.writes.iter().position(|write| write.id == sent.id) else {
            return;
        };
        let write = &mut self.writes[at];
        match (write.change != sent.change, write.change.text(), revision) {
            (true, Some(text), Some(revision)) => {
                write.change = Change::Reword {
                    revision,
                    text: text.to_owned(),
                };
                write.error = None;
            }
            _ => {
                self.writes.remove(at);
            }
        }
    }

    /// Drops what the daemon turns out to have, though its answer was lost,
    /// and changes there what was written over since.
    fn settle_lost_answers(&mut self) {
        let kept = &self.kept;
        self.writes.retain_mut(|write| {
            let now = kept.iter().find(|comment| comment.id == write.id);
            if let (Change::Comment { text, .. }, Some(now)) = (&mut write.change, now) {
                write.change = Change::Reword {
                    revision: now.revision,
                    text: std::mem::take(text),
                };
                write.error = None;
                return !write.says(now);
            }
            write.error.is_none()
                || match &write.change {
                    Change::Comment { .. } | Change::Reword { .. } => {
                        now.is_none_or(|now| !write.says(now))
                    }
                    Change::Remove { .. } => now.is_some(),
                }
        });
    }

    /// The comments, oldest first, as they will be once the daemon has
    /// everything.
    fn shown(&self) -> Vec<Shown<'_>> {
        let kept = self.kept.iter().filter_map(|comment| {
            let write = self.writes.iter().find(|write| write.id == comment.id);
            let standing = write.map_or(Standing::Kept, Write::standing);
            // Going, unless the daemon refused.
            let removing = write.is_some_and(Write::removes);
            if standing == Standing::Keeping && removing {
                return None;
            }
            Some(Shown {
                id: comment.id,
                text: write
                    .and_then(|write| write.change.text())
                    .unwrap_or(&comment.text),
                kept: Some(comment),
                standing,
                removing,
            })
        });
        let unkept = self.writes.iter().filter_map(|write| {
            let text = write.change.text()?;
            (!self.kept.iter().any(|comment| comment.id == write.id)).then(|| Shown {
                id: write.id,
                text,
                kept: None,
                standing: write.standing(),
                removing: false,
            })
        });
        kept.chain(unkept).collect()
    }
}

/// What part of the pull request a comment is about, in a few words.
fn place_label(place: &Place) -> Option<String> {
    match place {
        Place::File { path, lines, .. } => Some(match lines {
            None => path.display().to_string(),
            Some(lines) if lines.first == lines.last => {
                format!("{}, line {}", path.display(), lines.first)
            }
            Some(lines) => format!("{}, lines {}–{}", path.display(), lines.first, lines.last),
        }),
        Place::Picture { description, .. } => Some(
            description
                .as_deref()
                .map_or_else(|| "Picture".to_owned(), |said| format!("Picture: {said}")),
        ),
        Place::Other => None,
    }
}

#[cfg(test)]
mod tests;
