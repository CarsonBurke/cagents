use super::*;
use crate::account::{
    Account, AccountId,
    probe::conversations::{Listed, Unlisted},
};
use crate::agent::Provider;
use crate::chat;
use crate::interaction::{Ends, ListStep};
use crate::model::{ConfirmedQueueSource, ExitedQueueKey};
use crate::persistence::SavedConversation;
use cagents_conversation_history::{
    self as history, catalog, scan,
    search::{Fit, Keys, LEAD, Query, keep_written, said},
};
use cosmic::iced::futures::StreamExt;
use std::cell::Cell;
use std::collections::HashSet;
use std::sync::{
    OnceLock,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
mod arrive;
mod discard;
mod heard;
mod kept;
mod unsent;
mod view;

/// Conversations read before the first found ones are listed, so the newest
/// appear at once, and between later listings.
pub(super) const FIRST_BATCH: usize = 64;
pub(super) const BATCH: usize = 512;
/// Why a second chat isn't opened from the list of saved ones.
const ALREADY_OPENING: &str = "A chat is already opening. Wait for it to open, then try again.";
/// A conversation written to this recently may still be running elsewhere.
/// Not said of a conversation an agent lists: whether something holds it is
/// known instead.
const RECENT_MS: i64 = 2 * 60 * 1000;
/// How long what an agent listed is shown without asking it again, so that
/// opening the picker again at once starts no agent. Older, it is still
/// shown at once while the agent is asked again, so a conversation started
/// since appears without waiting on the next opening.
const LISTING_FRESH: std::time::Duration = std::time::Duration::from_secs(10);

#[cfg(test)]
thread_local! {
    /// How many times `resume_rows_changed_sorted` ran a full sort over `rows`.
    static RESUME_FULL_SORTS: Cell<usize> = const { Cell::new(0) };
    /// How many individual `Query::fit_with` calls ran inside `resume_matches_cached`.
    static RESUME_FIT_EVALS: Cell<usize> = const { Cell::new(0) };
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct EmptyVisibleSnapshot {
    rows_revision: u64,
    rows_len: usize,
    rows_ptr: usize,
    scope_id: Option<u64>,
    reach: Reach,
}

struct ResumeSearchCache {
    rows_revision: u64,
    rows_len: usize,
    rows_ptr: usize,
    heard_revision: u64,
    whole: String,
    /// Pre-`keep_written`, pre-`scope` matches in `rows` index order.
    matched: Vec<(Fit, usize)>,
}

#[derive(Default)]
pub(super) struct State {
    pub open: bool,
    /// Whether the start page lists the latest conversations from these rows,
    /// with the picker closed. The two never list at once.
    on_page: bool,
    generation: u64,
    pub(super) query: String,
    /// Precompiled matcher for `query`, kept in sync with it so view and
    /// incremental updates never recompile it while the query is unchanged.
    compiled_query: Option<(String, Query)>,
    /// What was said of it, beyond what the rows keep.
    listening: heard::Listening,
    rows: Vec<Row>,
    /// Incremental index of `Source::Listed` rows in `rows`, avoiding O(N)
    /// scans per `Progress::Found` batch when no ACP agent listed rows exist.
    listed_rows: HashMap<(usize, String), usize>,
    listed_rows_dirty: bool,
    /// Snapshot `(rows_revision, len, ptr)` matching `listed_rows` when
    /// non-empty, guarding against direct `rows` mutation (such as test resets).
    listed_rows_snapshot: Option<(u64, usize, usize)>,
    /// Monotonic revision bumped whenever `rows` contents or order change.
    rows_revision: u64,
    /// Snapshot `(rows_revision, len, ptr)` while `rows` is known to be sorted
    /// descending by `updated_at_unix_ms`.
    rows_sorted_snapshot: Option<(u64, usize, usize)>,
    /// Snapshot while `visible` and `counts` reflect an empty query over `rows`
    /// so pure-append `Progress::Found` batches update in O(B).
    empty_visible_snapshot: Option<EmptyVisibleSnapshot>,
    /// Cached query matches for prefix-extension narrowing on keystrokes.
    search_cache: Option<ResumeSearchCache>,
    /// Whether the search was emptied by a key this has yet to be told of.
    emptied: bool,
    /// Unsent work thrown away since the picker opened, the latest last.
    discarded: Vec<discard::Discarded>,
    /// What this window's terminals held when the listing began.
    in_terminals: HashSet<(Identity, PathBuf)>,
    /// Indices of the rows the query and scope admit, best first.
    visible: Vec<usize>,
    /// Match quality for each entry in `visible` while a query is active,
    /// avoiding repeated `Query::fit_with` calls during view rendering.
    visible_fits: Vec<Fit>,
    /// How many rows the query admits at each reach, for the scope choice.
    counts: [usize; Reach::ALL.len()],
    /// The sessions found conversations resume with, and their accounts' names.
    seeds: Arc<[chat::Session]>,
    seed_accounts: Vec<String>,
    /// Where the picker was opened from, and how far beyond it it lists.
    pub(super) scope: Option<Scope>,
    /// Memoized folder-to-scope membership for the active `PlacesTable`.
    within_cache: (u64, HashMap<PathBuf, Within>),
    /// Memoized directory-to-place labels across `Saved` and `Found` batches
    /// for the current listing.
    place_cache: HashMap<PathBuf, CachedPlace>,
    /// Directories conversations ran in that no longer exist.
    pub(super) missing: HashSet<PathBuf>,
    /// The untouched draft `/resume` was asked from, which the resumed
    /// conversation takes the place of.
    pub(super) replace: Option<CardId>,
    /// The conversation `/resume` was typed in. It is not listed: the reader
    /// is already in it. Its transcript, once found, is folded into this
    /// saved entry before the entry is dropped, so it is not listed either.
    pub(super) asked_from: Option<CardId>,
    /// Transcripts read so far and transcripts to read, while indexing.
    indexing: Option<(usize, usize)>,
    /// Each seed's account, and the home its provider keeps history in.
    seed_homes: Vec<(Account, Option<PathBuf>)>,
    /// The seeds whose agents are being asked for their conversations.
    asking: Vec<usize>,
    /// What each agent last listed, kept from one opening to the next.
    listings: HashMap<AccountId, Listing>,
    /// When the conversations this window closed lately were known to have
    /// stopped. What they did before then was done here.
    stopped: HashMap<Identity, i64>,
    /// The agents being asked now, whichever opening asked them, so opening
    /// the picker again starts no second one.
    in_flight: HashSet<AccountId>,
    /// The conversation `/resume` was typed in, which is not listed.
    hidden: Option<Identity>,
    /// Whether a chosen conversation waits for its retiring channel to
    /// settle before it can reopen there.
    pub(super) loading: bool,
    queued_draft_check: Option<u64>,
    kept_draft_recovery: Option<KeptDraftRecovery>,
    transcript_check: Option<TranscriptCheck>,
    /// The transcript of the listed conversation this opening removed
    /// because the file was gone, so the reader can see which file to
    /// restore and an empty list does not read as a failed listing.
    pub(super) withdrawn: Option<PathBuf>,
    held_completions: Vec<(uuid::Uuid, ResumeCompletion)>,
    ask_agents_when_writable: bool,
    /// Panes put in place for conversations still being prepared to resume.
    pub(super) reopening: crate::revision::Revisioned<HashMap<CardId, Reopening>>,
    /// Numbers each preparation, so only the latest answer is applied.
    attempts: u64,
    queue_queries: HashMap<CardId, u64>,
    pub(super) error: Option<String>,
    /// Where the list is scrolled, and how tall its view is.
    results: crate::interaction::ListScroll,
    /// The row the reader chose. With no choice, highlight the best match.
    selected: Option<usize>,
    /// What the reader chose in the window's last process, until it is
    /// listed.
    returning: Option<kept::Chosen>,
    /// Whether the listing began before this window had read which accounts
    /// there are.
    accounts_unread: bool,
    /// The conversation listed first, and since when.
    top: Option<(CardId, std::time::Instant)>,
    /// Where the chat last picked opens, until it has.
    destination: Option<arrive::Destination>,
    /// The chosen conversation's last reply, parsed for its preview.
    preview: Option<view::Preview>,
    /// What earlier openings read, so reopening reads only what changed.
    cache: Arc<catalog::Cache>,
    indexer: Option<iced::task::Handle>,
    /// Tells the indexer's thread to stop reading, which aborting its
    /// listing alone leaves to the next batch.
    cancel: Arc<AtomicBool>,
    /// The reader's Tab traversal setting while the picker owns Tab, which
    /// chooses where to look and must leave the keyboard in the search.
    restore_keyboard_nav: Option<bool>,
}

struct KeptDraftRecovery {
    attempt: u64,
    entry: SavedConversation,
    destination: PathBuf,
    view_generation: u64,
    registry: uuid::Uuid,
    device: crate::device::Device,
}

struct TranscriptCheck {
    attempt: u64,
    card: CardId,
    path: PathBuf,
    device: Option<crate::device::Device>,
}

struct Selection {
    card: CardId,
    listed_identity: Option<Identity>,
}

impl Selection {
    /// Where the chosen conversation is among `rows`.
    fn position<'a>(&self, mut rows: impl Iterator<Item = &'a Row> + Clone) -> Option<usize> {
        rows.clone()
            .position(|row| row.card == self.card)
            .or_else(|| {
                let identity = self.listed_identity.as_ref()?;
                rows.position(|row| row.identity.as_ref() == Some(identity))
            })
    }
}

impl State {
    /// Returns the cached compiled query when it matches `self.query`.
    pub(super) fn cached_query(&self) -> Option<&Query> {
        self.compiled_query
            .as_ref()
            .filter(|(raw, _)| raw == &self.query)
            .map(|(_, query)| query)
    }

    /// Compiles and caches `self.query` when it is non-empty and changed.
    pub(super) fn sync_compiled_query(&mut self) -> Option<&Query> {
        if self.query.trim().is_empty() {
            self.compiled_query = None;
            return None;
        }
        let stale = self
            .compiled_query
            .as_ref()
            .is_none_or(|(raw, _)| raw != &self.query);
        if stale {
            let compiled = Query::new(&self.query);
            self.compiled_query = Some((self.query.clone(), compiled));
        }
        self.compiled_query.as_ref().map(|(_, query)| query)
    }

    /// Match quality cached for `visible[index]` while searching.
    pub(super) fn visible_fit(&self, index: usize) -> Option<Fit> {
        (self.visible_fits.len() == self.visible.len())
            .then(|| self.visible_fits.get(index).copied())
            .flatten()
    }

    pub(super) fn invalidate_row_caches(&mut self) {
        self.rows_revision = self.rows_revision.wrapping_add(1);
        self.rows_sorted_snapshot = None;
        self.empty_visible_snapshot = None;
        self.search_cache = None;
    }

    fn reset_row_indices(&mut self) {
        self.listed_rows.clear();
        self.listed_rows_dirty = false;
        self.listed_rows_snapshot = None;
        self.invalidate_row_caches();
    }

    fn mark_rows_sorted(&mut self) {
        self.rows_sorted_snapshot = Some((
            self.rows_revision,
            self.rows.len(),
            self.rows.as_ptr() as usize,
        ));
    }

    fn rows_are_sorted(&self) -> bool {
        self.rows_sorted_snapshot
            == Some((
                self.rows_revision,
                self.rows.len(),
                self.rows.as_ptr() as usize,
            ))
    }

    fn current_empty_visible_snapshot(&self) -> EmptyVisibleSnapshot {
        EmptyVisibleSnapshot {
            rows_revision: self.rows_revision,
            rows_len: self.rows.len(),
            rows_ptr: self.rows.as_ptr() as usize,
            scope_id: self.scope.as_ref().map(|scope| scope.places_table().id),
            reach: self
                .scope
                .as_ref()
                .map_or(Reach::Everywhere, |scope| scope.reach),
        }
    }

    fn visible_matches_empty_query(&self) -> bool {
        self.empty_visible_snapshot == Some(self.current_empty_visible_snapshot())
    }

    fn ensure_listed_rows_index(&mut self) {
        let current = (
            self.rows_revision,
            self.rows.len(),
            self.rows.as_ptr() as usize,
        );
        let stale = !self.listed_rows.is_empty() && self.listed_rows_snapshot != Some(current);
        if !self.listed_rows_dirty && !stale {
            return;
        }
        self.listed_rows.clear();
        for (index, row) in self.rows.iter().enumerate() {
            if let Source::Listed { seed, id } = &row.source {
                self.listed_rows.insert((*seed, id.clone()), index);
            }
        }
        self.listed_rows_dirty = false;
        self.listed_rows_snapshot = (!self.listed_rows.is_empty()).then_some(current);
    }

    /// Takes back what the picker said about a chat that was opening.
    pub(super) fn withdraw_wait(&mut self) {
        self.error
            .take_if(|error| error.as_str() == ALREADY_OPENING);
    }

    /// Whether any chat listed, whatever the search, holds something unsent,
    /// or did until it was thrown away, which Undo can still take back.
    fn holds_unsent(&self) -> bool {
        !self.discarded.is_empty() || self.rows.iter().any(|row| row.unsent.is_some())
    }
    fn row_at(&self, index: usize) -> Option<&Row> {
        self.visible
            .get(index)
            .and_then(|&index| self.rows.get(index))
    }

    fn selected_index(&self) -> Option<usize> {
        if self.awaits_returning() {
            return None;
        }
        let index = self.selected.unwrap_or(0);
        (index < self.visible.len()).then_some(index)
    }

    fn selected_row(&self) -> Option<&Row> {
        self.row_at(self.selected_index()?)
    }

    /// Capture the choice before changing the rows that `visible` indexes.
    fn selection_to_keep(&self) -> Option<Selection> {
        let row = self.row_at(self.selected?)?;
        // A listed row can be folded into a saved row with a different card.
        let listed_identity = match &row.source {
            Source::Listed { seed, id } => self
                .seed_homes
                .get(*seed)
                .map(|(_, home)| (row.provider, Some(id.clone()), home.clone())),
            _ => None,
        };
        Some(Selection {
            card: row.card,
            listed_identity,
        })
    }
}

/// The conversations an agent listed, and which of them something holds.
#[derive(Debug, Clone, Default)]
struct Listing {
    at: Option<std::time::Instant>,
    conversations: Arc<[Listed]>,
    held: Arc<HashSet<String>>,
    /// The directories its conversations ran in that no longer exist.
    missing: Arc<[PathBuf]>,
    /// Why the agent could not be asked last time.
    error: Option<Unlisted>,
    /// Why the device it runs on could not be asked last time, in a
    /// sentence for the reader.
    unreached: Option<String>,
}

/// What asking an agent for its conversations answered.
#[derive(Debug, Clone)]
pub struct Listened {
    account: AccountId,
    /// `None` when the listing was fresh enough not to ask again.
    listed: Option<Result<Option<Vec<Listed>>, Unlisted>>,
    held: HashSet<String>,
    missing: Vec<PathBuf>,
    /// Why the device the agent runs on could not be asked, when it
    /// could not; what was listed before stays listed.
    unreached: Option<String>,
}

/// A pane put in place for a saved conversation before the service has
/// prepared it to resume. Until preparation answers, nobody knows which
/// identity it will hold, so the pane is neither saved nor shared and starts
/// nothing (see [`Cagents::reopening_prepared`]).
pub(super) struct Reopening {
    attempt: u64,
    /// The conversation as saved, which the pane holds meanwhile.
    entry: SavedConversation,
    stage: ReopenStage,
    /// The exact detached reader already placed by a read-only selection.
    /// The entry still names the saved conversation whose Stop we await.
    pending_reader: Option<Box<chat::Session>>,
    /// A direct History reopen keeps its existing unprepared successor
    /// policy and reads the old owner's archived input first.
    direct_history: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReopenStage {
    /// The conversation is still stopping after its pane closed. Nothing is
    /// asked of it until that settles (see [`Cagents::reopen_once_stopped`]).
    AwaitingStop,
    /// The service is preparing the conversation.
    Preparing,
    /// Preparation failed: the pane says why, and Retry prepares it again.
    Failed,
    /// Another pane opened the conversation meanwhile, so this one closes
    /// as though it had never been put in place: it is not recorded as
    /// closed, and what was kept goes to that pane instead.
    Superseded,
}

/// A conversation as the picker lists it.
struct Row {
    card: CardId,
    title: String,
    provider: Provider,
    directory: PathBuf,
    account: String,
    updated_at_unix_ms: i64,
    /// When its transcript was last written, once found. Unlike the time
    /// above, saving, renaming or closing its pane leaves this alone.
    written_at_unix_ms: Option<i64>,
    open: bool,
    /// Whether it is open in another window, which this one can't go to.
    elsewhere: bool,
    /// Whether some process holds the conversation now, by its agent's lock
    /// on it: another program, another window, or a chat still closing here.
    held: bool,
    /// Where it ran, as the reader knows it: its project, then its branch
    /// or worktree.
    place: String,
    /// What its transcript says, once read.
    summary: Option<Arc<scan::Summary>>,
    bytes: Option<u64>,
    /// What was not sent when it closed, which going back to it puts back.
    unsent: Option<Box<unsent::Unsent>>,
    /// Whether it is off the list, as what it was listed for was thrown away.
    gone: bool,
    keys: Keys,
    /// Cached scope membership for the `PlacesTable` with this ID.
    within: Cell<(u64, Within)>,
    /// What makes it the conversation it is, for one cagents saved or found on
    /// disk, so a listing of the same conversation is matched to it.
    identity: Option<Identity>,
    source: Source,
}

enum Source {
    /// A conversation cagents saved, with the launch it was saved with.
    Saved(Box<SavedConversation>),
    /// A conversation found in a provider's history.
    Found(Box<catalog::Found>),
    /// A conversation an agent listed, by the seed it resumes with.
    Listed { seed: usize, id: String },
}

/// What a conversation's row says for its own `title`, which is empty of one
/// where cagents saved it before anything named it.
fn shown_title(title: &str, provider: Provider) -> String {
    if crate::workspace_model::is_unnamed_chat(title, provider) {
        crate::workspace_model::NEW_CHAT.into()
    } else {
        title.to_owned()
    }
}

impl Row {
    fn saved_unindexed(entry: SavedConversation, account: String, place: String) -> Self {
        let launch = &entry.session.launch;
        Self {
            card: entry.card,
            title: shown_title(&entry.title, launch.provider),
            provider: launch.provider,
            directory: launch.recipe.working_directory.clone(),
            account,
            updated_at_unix_ms: entry.updated_at_unix_ms,
            written_at_unix_ms: None,
            open: entry.open,
            elsewhere: false,
            held: false,
            place,
            summary: None,
            bytes: None,
            unsent: None,
            gone: false,
            keys: Keys::default(),
            within: Cell::new((0, Within::default())),
            identity: None,
            source: Source::Saved(Box::new(entry)),
        }
    }

    #[cfg(test)]
    fn saved(entry: SavedConversation, account: String, place: String) -> Self {
        let mut row = Self::saved_unindexed(entry, account, place);
        row.index();
        row
    }

    fn found(found: catalog::Found, provider: Provider, account: String, place: String) -> Self {
        let mut row = Self::found_inner(found, provider, account, place, Keys::default());
        row.index();
        row
    }

    fn found_with_keys(
        found: catalog::Found,
        provider: Provider,
        account: String,
        place: String,
        mut keys: Keys,
    ) -> Self {
        keys.set_place(&place);
        keys.add_fact(&account);
        Self::found_inner(found, provider, account, place, keys)
    }

    fn found_inner(
        found: catalog::Found,
        provider: Provider,
        account: String,
        place: String,
        keys: Keys,
    ) -> Self {
        Self {
            card: CardId::new(),
            title: found.title.clone(),
            provider,
            directory: found.directory().to_path_buf(),
            account,
            updated_at_unix_ms: found.updated_at_unix_ms,
            written_at_unix_ms: Some(found.updated_at_unix_ms),
            open: false,
            elsewhere: false,
            held: false,
            place,
            summary: Some(found.summary.clone()),
            bytes: Some(found.bytes),
            unsent: None,
            gone: false,
            keys,
            within: Cell::new((0, Within::default())),
            identity: None,
            source: Source::Found(Box::new(found)),
        }
    }

    fn listed(
        card: CardId,
        seed: usize,
        listed: &Listed,
        provider: Provider,
        account: String,
        place: String,
    ) -> Self {
        let mut row = Self {
            card,
            title: listed
                .title
                .clone()
                .unwrap_or_else(|| crate::workspace_model::NEW_CHAT.into()),
            provider,
            directory: listed.directory.clone(),
            account,
            updated_at_unix_ms: listed.updated_at_unix_ms.unwrap_or(0),
            written_at_unix_ms: None,
            open: false,
            elsewhere: false,
            held: false,
            place,
            summary: None,
            bytes: None,
            unsent: None,
            gone: false,
            keys: Keys::default(),
            within: Cell::new((0, Within::default())),
            identity: None,
            source: Source::Listed {
                seed,
                id: listed.id.clone(),
            },
        };
        row.index();
        row
    }

    fn index(&mut self) {
        self.keys = Keys::new(
            &self.title,
            &self.place,
            self.provider,
            &self.account,
            &self.directory,
            self.summary.as_deref(),
        );
        for words in self.unsent.iter().flat_map(|unsent| &unsent.words) {
            self.keys.add_said(words);
        }
    }

    /// Whether its first message was never sent, so that it has no
    /// conversation yet.
    fn never_started(&self) -> bool {
        matches!(&self.source, Source::Saved(entry)
            if entry.session.launch.session_id.is_none())
    }

    /// Whether choosing it copies its unsent words, as the chat is open in
    /// another window and they are kept in this one.
    fn copies_unsent_words(&self) -> bool {
        self.elsewhere
            && self
                .unsent
                .as_ref()
                .is_some_and(|unsent| !unsent.messages.is_empty())
    }

    fn model(&self) -> Option<&str> {
        self.summary.as_deref()?.model.as_deref()
    }

    /// The ID its provider keeps the conversation under.
    fn conversation(&self) -> Option<&str> {
        match &self.source {
            Source::Saved(entry) => entry.session.launch.session_id.as_deref(),
            Source::Found(found) => Some(found.id()),
            Source::Listed { id, .. } => Some(id),
        }
    }
}

/// How far beyond where it was opened the picker lists conversations.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
pub enum Reach {
    Worktree,
    #[default]
    Project,
    Everywhere,
    /// What was never sent, wherever its chat ran. Offered only while there
    /// is some.
    Unsent,
}

impl Reach {
    const ALL: [Self; 4] = [
        Self::Worktree,
        Self::Project,
        Self::Everywhere,
        Self::Unsent,
    ];

    fn index(self) -> usize {
        self as usize
    }

    /// The sidebar's icons: its worktree glyph for a worktree, a folder for a
    /// project. The device menu's for a computer.
    fn icon(self) -> Option<crate::ui_controls::Icon> {
        use crate::ui_controls::Icon;
        match self {
            Self::Worktree => Some(Icon::Worktree),
            Self::Project => Some(Icon::Folder),
            Self::Everywhere => Some(Icon::computer(!crate::device::is_remote())),
            Self::Unsent => None,
        }
    }
}

/// Where the picker was opened from: a project, and the worktree in it.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(super) struct Scope {
    #[serde(deserialize_with = "sidebar::known_or_default")]
    pub(super) reach: Reach,
    pub(super) project: String,
    /// The project's repository and worktrees, as configured and as their
    /// providers resolve them.
    pub(super) roots: Vec<PathBuf>,
    pub(super) worktree: Option<WorktreeScope>,
    /// The single directory this scope was constructed from, so carried open
    /// state persists `(reach, origin)` instead of every worktree root.
    #[serde(skip)]
    pub(super) origin: Option<PathBuf>,
    /// Cached path lookup table built once from `roots` and `worktree`.
    #[serde(skip)]
    places: Arc<OnceLock<PlacesTable>>,
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(super) struct WorktreeScope {
    pub(super) label: String,
    pub(super) roots: Vec<PathBuf>,
    /// Worktrees kept inside this one's directory, which are not it.
    pub(super) nested: Vec<PathBuf>,
}

impl Scope {
    /// Every directory it looks in.
    fn directories(&self) -> Vec<PathBuf> {
        let mut directories = self.roots.clone();
        if let Some(worktree) = &self.worktree {
            directories.extend(worktree.roots.iter().chain(&worktree.nested).cloned());
        }
        directories
    }

    /// Adds what each directory it looks in resolves to, as the providers
    /// that ran there recorded it. Returns whether any new path was added.
    fn resolve(&mut self, resolved: Vec<(PathBuf, PathBuf)>) -> bool {
        let resolved = resolved.into_iter().collect::<HashMap<_, _>>();
        let mut changed = false;
        let mut extend = |paths: &mut Vec<PathBuf>| {
            let mut known = paths.iter().collect::<HashSet<_>>();
            let found = paths
                .iter()
                .filter_map(|path| resolved.get(path))
                .filter(|path| known.insert(path))
                .cloned()
                .collect::<Vec<_>>();
            if !found.is_empty() {
                changed = true;
                paths.extend(found);
            }
        };
        extend(&mut self.roots);
        if let Some(worktree) = &mut self.worktree {
            extend(&mut worktree.roots);
            extend(&mut worktree.nested);
        }
        if changed {
            self.places = Arc::default();
        }
        changed
    }

    fn places_table(&self) -> &PlacesTable {
        self.places.get_or_init(|| PlacesTable::new(self))
    }

    /// The reaches the reader can choose between. `unsent` is whether any
    /// chat holds something unsent.
    fn reaches(&self, unsent: bool) -> impl Iterator<Item = Reach> + '_ {
        Reach::ALL.into_iter().filter(move |reach| match reach {
            Reach::Worktree => self.worktree.is_some(),
            Reach::Project | Reach::Everywhere => true,
            Reach::Unsent => unsent,
        })
    }

    fn label(&self, reach: Reach) -> String {
        match reach {
            Reach::Worktree => self
                .worktree
                .as_ref()
                .map_or_else(String::new, |worktree| worktree.label.clone()),
            Reach::Project => self.project.clone(),
            // It lists one computer's conversations, whatever others are
            // linked.
            Reach::Everywhere => super::device_refusals::environment_computer(None).into_owned(),
            Reach::Unsent => "Unsent".into(),
        }
    }

    /// Where `reach` looks, within a sentence: "in cagents".
    fn place(&self, reach: Reach) -> String {
        match reach {
            Reach::Everywhere => format!(
                "on {}",
                crate::device::selected().map_or(super::device_refusals::THIS_COMPUTER, |device| {
                    device.name.as_str()
                })
            ),
            reach => format!("in {}", self.label(reach)),
        }
    }
}

/// Which of a [`Scope`]'s directories a folder is, or is inside.
#[derive(Debug, Clone, Copy, Default)]
struct Within {
    project: bool,
    worktree: bool,
    nested: bool,
}

impl Within {
    fn reaches(self, unsent: bool) -> [bool; Reach::ALL.len()] {
        Reach::ALL.map(|reach| match reach {
            Reach::Worktree => self.worktree && !self.nested,
            Reach::Project => self.project,
            Reach::Everywhere => true,
            Reach::Unsent => unsent,
        })
    }
}

static NEXT_SCOPE_ID: AtomicU64 = AtomicU64::new(1);

/// A [`Scope`]'s directories indexed once by path and cached on [`Scope`].
#[derive(Debug)]
struct PlacesTable {
    id: u64,
    directories: HashMap<PathBuf, Within>,
}

impl PlacesTable {
    fn new(scope: &Scope) -> Self {
        let capacity = scope.roots.len()
            + scope
                .worktree
                .as_ref()
                .map_or(0, |worktree| worktree.roots.len() + worktree.nested.len());
        let mut directories = HashMap::<PathBuf, Within>::with_capacity(capacity);
        for root in &scope.roots {
            directories.entry(root.clone()).or_default().project = true;
        }
        if let Some(worktree) = &scope.worktree {
            for root in &worktree.roots {
                directories.entry(root.clone()).or_default().worktree = true;
            }
            for nested in &worktree.nested {
                directories.entry(nested.clone()).or_default().nested = true;
            }
        }
        Self {
            id: NEXT_SCOPE_ID.fetch_add(1, Ordering::Relaxed),
            directories,
        }
    }

    fn lookup(&self, directory: &Path) -> Within {
        directory
            .ancestors()
            .filter_map(|folder| self.directories.get(folder))
            .fold(Within::default(), |within, directory| Within {
                project: within.project || directory.project,
                worktree: within.worktree || directory.worktree,
                nested: within.nested || directory.nested,
            })
    }

    fn row_within(&self, row: &Row, folders: &mut HashMap<PathBuf, Within>) -> Within {
        let (cached_id, cached) = row.within.get();
        if cached_id == self.id {
            return cached;
        }
        let within = if let Some(&within) = folders.get(&row.directory) {
            within
        } else {
            let within = self.lookup(&row.directory);
            folders.insert(row.directory.clone(), within);
            within
        };
        row.within.set((self.id, within));
        within
    }
}

/// A [`Scope`]'s directories by path, to tell which conversations each reach
/// lists. Thousands can have run in a project of a thousand worktrees, so each
/// looks up the folder it ran in and those above it, rather than comparing it
/// with every worktree.
#[cfg(test)]
struct Places<'a> {
    table: &'a PlacesTable,
    /// The folders conversations ran in, each looked up once.
    folders: HashMap<&'a Path, Within>,
}

#[cfg(test)]
impl<'a> Places<'a> {
    fn new(scope: &'a Scope) -> Self {
        Self {
            table: scope.places_table(),
            folders: HashMap::new(),
        }
    }

    /// Whether each reach lists `row`, by [`Reach::index`].
    fn reaches(&mut self, row: &'a Row) -> [bool; Reach::ALL.len()] {
        let table = self.table;
        let within = *self
            .folders
            .entry(&row.directory)
            .or_insert_with(|| table.lookup(&row.directory));
        within.reaches(row.unsent.is_some())
    }
}

/// A directory's own name, or the whole path when it has none.
fn folder_name(directory: &Path) -> String {
    directory.file_name().map_or_else(
        || directory.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}

#[derive(Debug, Clone)]
pub enum Action {
    Open,
    Close,
    Query(String),
    /// Lists conversations from this far beyond where the picker was opened.
    Reach(Reach),
    /// The list was scrolled to `offset` in a view `viewport` tall.
    Scrolled {
        offset: f32,
        viewport: f32,
    },
    Indexed(u64, Progress),
    /// What an agent answered when asked for its conversations.
    Listed(Box<Listened>),
    /// What the daemon heard said of the search, by the question's number.
    Heard(u64, heard::Answer),
    Resume(CardId),
    /// Throws away what this row's chat had not sent.
    Discard(CardId),
    UndoDiscard,
    TranscriptChecked {
        generation: u64,
        attempt: u64,
        missing: bool,
    },
    Submit,
    /// The pointer entered the row at this position among the matches, which
    /// becomes the selection.
    Point(usize, CardId),
    /// The service's answer to preparing the resume pane `CardId` waits on,
    /// for its numbered attempt. `Ok(None)` means it could not be reached to
    /// prepare an unstarted successor, which then resumes as a conversation of
    /// its own, as it would without one.
    Prepared(
        CardId,
        u64,
        Result<Option<Box<chat::Session>>, String>,
        Option<ReopeningQueue>,
    ),
    QueuedDraftChecked(u64, Box<SavedConversation>, Option<ExitedQueueKey>, bool),
    KeptDraftDirectory(u64, Result<PathBuf, String>),
    QueueRecipientScope(
        CardId,
        u64,
        Box<chat::Session>,
        Option<[u8; 32]>,
        Vec<(CardId, ExitedQueueKey)>,
    ),
}

/// Replies to a resume already requested before the workspace writer became
/// unavailable. The numbered operation still owns the pane or picker.
enum ResumeCompletion {
    Prepared(
        CardId,
        u64,
        Result<Option<Box<chat::Session>>, String>,
        Option<ReopeningQueue>,
    ),
    QueuedDraft(u64, Box<SavedConversation>, Option<ExitedQueueKey>, bool),
    OnceStopped(CardId, u64, Option<Box<chat::Session>>),
    QueueRecipient(
        CardId,
        u64,
        Box<chat::Session>,
        Option<[u8; 32]>,
        Vec<(CardId, ExitedQueueKey)>,
    ),
    Channel(Box<SavedConversation>, u64, Option<CardId>, bool),
}

#[derive(PartialEq, Eq)]
enum ResumeOperation {
    Preparation(CardId, u64),
    QueuedDraft(u64),
    Stop(CardId, u64),
    QueueRecipient(CardId, u64),
    Channel(u64),
}

impl ResumeCompletion {
    fn operation(&self) -> ResumeOperation {
        match self {
            Self::Prepared(card, attempt, ..) => ResumeOperation::Preparation(*card, *attempt),
            Self::QueuedDraft(attempt, ..) => ResumeOperation::QueuedDraft(*attempt),
            Self::OnceStopped(card, attempt, ..) => ResumeOperation::Stop(*card, *attempt),
            Self::QueueRecipient(card, attempt, ..) => {
                ResumeOperation::QueueRecipient(*card, *attempt)
            }
            Self::Channel(_, generation, ..) => ResumeOperation::Channel(*generation),
        }
    }
}

/// A completed direct archive is released separately from helper retirement.
#[derive(Debug, Clone)]
pub enum ReopeningQueue {
    Retained(Arc<chat::ExitedQueue>),
    Direct(Arc<chat::ExitedQueue>),
}

impl ReopeningQueue {
    fn receipt(&self) -> &chat::ExitedQueue {
        match self {
            Self::Retained(queue) | Self::Direct(queue) => queue,
        }
    }

    fn direct_ids(&self, source: TerminalId) -> Option<Vec<String>> {
        let Self::Direct(queue) = self else {
            return None;
        };
        chat_ui::completed_queue_key(source, &queue.messages)?;
        Some(
            queue
                .messages
                .iter()
                .map(|message| message.id.clone())
                .collect(),
        )
    }
}

struct DirectQueueRelease {
    origin: CardId,
    source: chat::Session,
    key: ExitedQueueKey,
    ids: Vec<String>,
}

impl DirectQueueRelease {
    fn from_escrow(origin: CardId, proof: &ConfirmedQueueSource) -> Option<Self> {
        let key = proof.receipt_key()?;
        let ids = proof.direct_queue_ids.as_ref()?;
        if proof.source.native_continuity.retains_provider()
            || ids.is_empty()
            || chat::exited_queue_fingerprint(ids.iter().map(String::as_str)) != key.1
        {
            return None;
        }
        Some(Self {
            origin,
            source: proof.source.clone(),
            key,
            ids: ids.clone(),
        })
    }

    fn release(self) {
        if let Ok(socket) = crate::terminal::ipc::daemon_socket_path()
            && let Ok(mut client) = crate::control::ControlClient::connect(&socket)
            && let Err(error) = client.commit_exited_chat_queue(self.source, self.ids)
        {
            tracing::debug!(%error, "Could not release the saved history chat queue");
        }
    }
}

/// What indexing has found so far, in the order it is found.
#[derive(Debug, Clone)]
pub enum Progress {
    /// Conversations cagents saved, and the sessions found ones resume with.
    Saved {
        /// Each with what makes it the conversation it is.
        entries: Vec<(SavedConversation, Identity)>,
        seeds: Arc<[chat::Session]>,
        /// Each seed's account, and the home its provider keeps history in.
        homes: Vec<(Account, Option<PathBuf>)>,
        error: Option<String>,
    },
    /// How many transcripts the providers' histories hold.
    Counted(usize),
    /// Directories listed conversations ran in that no longer exist.
    Missing(Vec<PathBuf>),
    /// Directories the picker looks in, and what each resolves to where
    /// the histories are kept, when that differs.
    Resolved(Vec<(PathBuf, PathBuf)>),
    /// Why the providers' histories could not be read, or not to the end.
    /// What was listed before stays listed.
    Failed(String),
    /// Nothing more is coming.
    Finished,
    /// Conversations found among the next transcripts, and the transcripts
    /// of saved conversations found among them, with better titles for
    /// those that have one.
    Found {
        conversations: Vec<catalog::Found>,
        /// Pre-indexed search keys built on the background thread (without
        /// place or account), parallel to `conversations` when populated.
        keys: Vec<Keys>,
        titles: Vec<(CardId, String)>,
        matched: Vec<(CardId, catalog::Found)>,
        read: usize,
    },
}

#[cfg(test)]
impl Progress {
    /// What indexing first says of `entries` and `seeds`, on the system
    /// accounts of the seeds' providers.
    pub(super) fn saved(entries: Vec<SavedConversation>, seeds: Vec<chat::Session>) -> Self {
        let entries = entries
            .into_iter()
            .map(|entry| {
                let launch = &entry.session.launch;
                let key = identity(
                    launch.provider,
                    launch.session_id.as_deref(),
                    &launch.recipe,
                );
                (entry, key)
            })
            .collect();
        let homes = seeds
            .iter()
            .map(|seed| {
                let provider = seed.launch.provider;
                (
                    Account::system(provider),
                    identity(provider, None, &seed.launch.recipe).2,
                )
            })
            .collect();
        Self::Saved {
            entries,
            seeds: seeds.into(),
            homes,
            error: None,
        }
    }
}

pub(super) fn focus_id() -> widget::Id {
    widget::Id::new("conversation-resume.search")
}

/// Why `session` cannot resume: the folder it ran in is gone.
fn missing_directory(session: &chat::Session) -> String {
    format!(
        "This chat ran in {}, which no longer exists. Restore that folder to resume it.",
        session.launch.recipe.working_directory.display()
    )
}

pub(super) fn same_conversation(a: &chat::Session, b: &chat::Session) -> bool {
    a.launch.provider == b.launch.provider
        && a.launch.session_id == b.launch.session_id
        && a.launch.recipe.working_directory == b.launch.recipe.working_directory
        && conversation_home(a.launch.provider, &a.launch.recipe)
            == conversation_home(b.launch.provider, &b.launch.recipe)
}

/// The chat of the closed pane `closed`, as Resume would open it.
pub(super) fn closed_chat(closed: &CardState) -> Option<SavedConversation> {
    let CardKind::Chat(session) = &closed.kind else {
        return None;
    };
    Some(SavedConversation {
        card: closed.id,
        title: closed.title.clone(),
        session: session.clone(),
        open: false,
        updated_at_unix_ms: 0,
    })
}

/// The chat of `agent` as a closed saved conversation, when its provider
/// conversation ID is known so Resume can reopen it.
pub(super) fn saved_chat_of_agent(
    agent: &crate::agent_execution::Agent,
    title: String,
) -> Option<SavedConversation> {
    let Some(crate::agent_execution::HostedSession::Chat(session)) = &agent.session else {
        return None;
    };
    session
        .launch
        .session_id
        .as_deref()
        .filter(|id| !id.is_empty())?;
    Some(SavedConversation {
        card: CardId::from_uuid(agent.id.as_uuid()),
        title,
        session: session.clone(),
        open: false,
        updated_at_unix_ms: 0,
    })
}

/// What makes two listings the same conversation: its provider, its ID, and
/// the account home its history is kept in.
type Identity = (Provider, Option<String>, Option<PathBuf>);

fn identity(provider: Provider, id: Option<&str>, recipe: &LaunchRecipe) -> Identity {
    (
        provider,
        id.map(str::to_owned),
        conversation_home(provider, recipe),
    )
}

/// The directory a launch keeps its provider's history in, however the
/// launch names it: a recipe that exports the provider's default home and one
/// that leaves the CLI to resolve that default keep the same history.
fn conversation_home(provider: Provider, recipe: &LaunchRecipe) -> Option<PathBuf> {
    let root = provider.session_root(recipe).or_else(|| {
        let variable = crate::account::home_variable(provider)?;
        recipe
            .environment
            .get(variable)
            .filter(|home| !home.is_empty())
            .map(PathBuf::from)
    })?;
    // A device's path means nothing here; both sides of a comparison keep
    // it as the launch names it.
    if crate::device::is_remote() {
        return Some(root);
    }
    Some(root.canonicalize().unwrap_or(root))
}

/// Where the picker reads the providers' histories: this computer's, with
/// what earlier openings read and, outside tests, the catalog a run saves
/// for the next; or, in a device window, the device's, which its daemon
/// reads (#688).
pub(super) enum Histories {
    Local(Arc<catalog::Cache>, Option<PathBuf>),
    Device,
}

/// A listing open on [`Histories`].
enum Reading {
    Local(history::Listing),
    // A device's holds its connection, which a local listing has no use for.
    Device(Box<history::remote::Listing>),
}

impl Reading {
    /// Opens a listing of the seeds' transcripts, and says which of `check`
    /// no longer exist. A device also says what each of `resolve` resolves to
    /// there.
    fn open(
        histories: Histories,
        seeds: Vec<chat::Launch>,
        check: Vec<PathBuf>,
        resolve: Vec<PathBuf>,
        cancel: &AtomicBool,
    ) -> Result<(Self, Vec<PathBuf>, Vec<(PathBuf, PathBuf)>), String> {
        match histories {
            Histories::Local(cache, store) => {
                let (listing, missing) =
                    history::Listing::open(seeds, cache, store, &check, cancel);
                Ok((Self::Local(listing), missing, Vec::new()))
            }
            Histories::Device => {
                let opened = history::remote::Listing::open(seeds, check, resolve)?;
                Ok((
                    Self::Device(Box::new(opened.listing)),
                    opened.missing,
                    opened.resolved,
                ))
            }
        }
    }

    fn total(&self) -> usize {
        match self {
            Self::Local(listing) => listing.total(),
            Self::Device(listing) => listing.total(),
        }
    }

    fn read(
        &mut self,
        from: usize,
        limit: usize,
        cancel: &AtomicBool,
    ) -> Result<history::Page, String> {
        match self {
            Self::Local(listing) => Ok(listing.read(from, limit, None, cancel)),
            Self::Device(listing) => listing.read(from, limit),
        }
    }

    /// Keeps what was read for the next run, or lets the device drop it.
    fn finish(self) {
        match self {
            Self::Local(mut listing) => listing.finish(),
            Self::Device(listing) => listing.close(),
        }
    }
}

/// Lists saved conversations, then every conversation the seeds' providers
/// keep in `histories`, newest first, until `send` reports that nobody is
/// listening or `cancel` is set. `resolve` are the directories the picker
/// looks in, resolved where the histories are, as their providers record them.
fn index(
    saved: Result<Vec<SavedConversation>, String>,
    recoverable: &HashSet<CardId>,
    seeds: Vec<(chat::Session, Account)>,
    histories: Histories,
    resolve: Vec<PathBuf>,
    cancel: &AtomicBool,
    mut send: impl FnMut(Progress) -> bool,
) {
    let (mut entries, error) = match saved {
        Ok(entries) => (entries, None),
        Err(error) => (Vec::new(), Some(error)),
    };
    entries.sort_by_key(|entry| {
        (
            std::cmp::Reverse(entry.open),
            std::cmp::Reverse(entry.updated_at_unix_ms),
        )
    });
    // Persisted descriptors retain their launch configuration and ownership
    // evidence even when a log file is newer, so they win over a found copy.
    let mut seen = HashMap::new();
    let entries = entries
        .into_iter()
        .filter_map(|mut entry| {
            let launch = &entry.session.launch;
            // Builds before this saved the names Muse picks at random.
            if let Some(title) = crate::agent::muse::instead_of_own_name(launch, &entry.title) {
                entry.title = title;
            }
            let launch = &entry.session.launch;
            let key = identity(
                launch.provider,
                launch.session_id.as_deref(),
                &launch.recipe,
            );
            let untitled = crate::workspace_model::is_unnamed_chat(&entry.title, launch.provider);
            let first = !seen.contains_key(&key);
            if first {
                seen.insert(key.clone(), Some((entry.card, untitled)));
            }
            (first || recoverable.contains(&entry.card)).then_some((entry, key))
        })
        .collect::<Vec<_>>();
    // Where saved conversations ran, each asked about once, where they ran.
    let mut check = Vec::new();
    let mut asked = HashSet::new();
    for (entry, _) in &entries {
        let directory = &entry.session.launch.recipe.working_directory;
        if asked.insert(directory.as_path()) {
            check.push(directory.clone());
        }
    }
    // Each seed's account home, resolved once rather than per conversation.
    let (seeds, homes): (Vec<_>, Vec<_>) = seeds
        .into_iter()
        .map(|(seed, account)| {
            let home = identity(seed.launch.provider, None, &seed.launch.recipe).2;
            (seed, (account, home))
        })
        .unzip();
    let seeds: Arc<[chat::Session]> = seeds.into();
    let homes_only = homes
        .iter()
        .map(|(_, home)| home.clone())
        .collect::<Vec<_>>();
    if !send(Progress::Saved {
        entries,
        seeds: seeds.clone(),
        homes,
        error,
    }) {
        return;
    }
    // Known here long before every transcript is found; a device tells both
    // in one answer.
    let resolve = match histories {
        Histories::Local(..) => {
            let resolved = history::resolved_directories(&resolve);
            if !resolved.is_empty() && !send(Progress::Resolved(resolved)) {
                return;
            }
            Vec::new()
        }
        Histories::Device => resolve,
    };
    let launches = seeds.iter().map(|seed| seed.launch.clone()).collect();
    let (mut reading, missing, resolved) =
        match Reading::open(histories, launches, check, resolve, cancel) {
            Ok(opened) => opened,
            Err(error) => {
                send(Progress::Failed(error));
                return;
            }
        };
    let total = reading.total();
    if !missing.is_empty() && !send(Progress::Missing(missing))
        || !resolved.is_empty() && !send(Progress::Resolved(resolved))
        || !send(Progress::Counted(total))
    {
        reading.finish();
        return;
    }
    let homes = homes_only;
    let mut read = 0;
    while read < total && !cancel.load(Ordering::Relaxed) {
        let page = match reading.read(read, if read == 0 { FIRST_BATCH } else { BATCH }, cancel) {
            Ok(page) => page,
            Err(error) => {
                send(Progress::Failed(error));
                break;
            }
        };
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        read = page.read;
        let mut conversations = Vec::new();
        let mut keys = Vec::new();
        let mut titles = Vec::new();
        let mut matched = Vec::new();
        for found in page.conversations {
            let Some(seed) = seeds.get(found.seed) else {
                continue;
            };
            match seen.entry((
                seed.launch.provider,
                Some(found.id().to_owned()),
                homes[found.seed].clone(),
            )) {
                std::collections::hash_map::Entry::Vacant(vacant) => {
                    vacant.insert(None);
                    keys.push(Keys::without_place(
                        &found.title,
                        seed.launch.provider,
                        "",
                        found.directory(),
                        Some(&found.summary),
                    ));
                    conversations.push(found);
                }
                // A saved conversation goes by the name its provider gives
                // it, and one cagents never named by its first message,
                // unless the reader renamed it here.
                std::collections::hash_map::Entry::Occupied(mut occupied) => {
                    if let Some((card, untitled)) = occupied.get_mut().take() {
                        if found.named || found.titled && untitled {
                            titles.push((card, found.title.clone()));
                        }
                        matched.push((card, found));
                    }
                }
            }
        }
        if !page.missing.is_empty() && !send(Progress::Missing(page.missing)) {
            break;
        }
        if !send(Progress::Found {
            conversations,
            keys,
            titles,
            matched,
            read,
        }) {
            break;
        }
    }
    reading.finish();
}

/// What a conversation in the history of `account` resumes from. Nothing there
/// says who chose the account. Where cagents chooses the provider's, nobody is
/// taken to have, so the conversation can go on under another while that one is
/// out.
fn seed(
    account: &Account,
    directory: PathBuf,
    chosen_by_cagents: bool,
) -> Result<chat::Session, String> {
    let mut seed = chat::fresh_session(account.provider, TerminalId::new(), directory, account)?;
    if chosen_by_cagents {
        crate::account::routing::Hold::Preferred.record(&mut seed.launch.recipe);
    }
    Ok(seed)
}

/// The conversation `source` resumed without the service's preparation,
/// which runs under an identity of its own.
fn unprepared_resume(mut source: chat::Session) -> chat::Session {
    source.reset_owned_codex_listener();
    source.id = TerminalId::new();
    source.proof = None;
    source.terminal = None;
    source
}

fn history_reader(source: chat::Session) -> chat::Session {
    chat::Session {
        native_continuity: chat::NativeContinuity::ReconnectOnly,
        ..unprepared_resume(source)
    }
}

/// When a conversation was last active at `at_ms`, as [`Calendar::recent`]
/// reads it against `now_ms`: `5 min ago`, `Yesterday at 23:42`.
///
/// [`Calendar::recent`]: crate::ui_controls::Calendar::recent
fn age(now_ms: i64, at_ms: i64) -> Option<crate::ui_controls::Recent> {
    let calendar = crate::ui_controls::Calendar::at_unix_ms(u64::try_from(now_ms).ok()?);
    Some(calendar.recent(crate::ui_controls::timestamp_ms(
        u64::try_from(at_ms).ok()?,
    )?))
}

fn messages(count: u32) -> String {
    match count {
        1 => "1 message".into(),
        count => format!("{count} messages"),
    }
}

/// Reveal against the scrollable's current layout, including short or scaled windows.
struct RevealSelection {
    selected: usize,
}
impl iced::advanced::widget::Operation<Message> for RevealSelection {
    fn traverse(
        &mut self,
        visit: &mut dyn FnMut(&mut dyn iced::advanced::widget::Operation<Message>),
    ) {
        visit(self);
    }
    fn scrollable(
        &mut self,
        id: Option<&widget::Id>,
        bounds: iced::Rectangle,
        content: iced::Rectangle,
        translation: iced::Vector,
        state: &mut dyn iced::advanced::widget::operation::Scrollable,
    ) {
        if id != Some(&view::results_id()) {
            return;
        }
        let y = crate::interaction::selection_offset(
            view::ROWS.top(self.selected),
            view::ROWS.height,
            bounds.height,
            content.height,
            translation.y,
        );
        state.scroll_to(
            iced::advanced::widget::operation::scrollable::AbsoluteOffset {
                x: None,
                y: Some(y),
            },
        );
    }
}

impl Cagents {
    /// Whether `directory` is gone where conversations run. A device's
    /// folders exist only there, so a device window goes by what the
    /// device reported missing, and the device refuses a start in one it
    /// lost since; looking here would refuse every folder this computer
    /// lacks.
    pub(super) fn directory_gone(&self, directory: &Path) -> bool {
        if crate::device::is_remote() {
            self.resume_ui.missing.contains(directory)
        } else {
            !directory.is_dir()
        }
    }

    /// Whether `launch` resumes as its read-only history, which a Claude
    /// conversation does once its folder is gone, judged where it runs.
    pub(super) fn reads_history_only(&self, launch: &chat::Launch) -> bool {
        if crate::device::is_remote() {
            launch.reads_history_once_gone()
                && self
                    .resume_ui
                    .missing
                    .contains(&launch.recipe.working_directory)
        } else {
            launch.needs_read_only_history()
        }
    }

    pub(super) fn resume_key_event(&mut self, event: &keyboard::Event) -> Option<Task<Message>> {
        if !self.resume_ui.open {
            return None;
        }
        let keyboard::Event::KeyPressed {
            key,
            modifiers,
            physical_key,
            repeat,
            ..
        } = event
        else {
            return None;
        };
        // The field answers keys first, several where they come together, so
        // the search is already as the last of them left it. Only a key that
        // can have emptied it answers for that.
        use keyboard::key::Named;
        let emptied = (matches!(key, keyboard::Key::Named(Named::Delete | Named::Backspace))
            || modifiers.command() && key.to_latin(*physical_key) == Some('x'))
            && std::mem::take(&mut self.resume_ui.emptied);
        if *modifiers == keyboard::Modifiers::COMMAND
            && key.to_latin(*physical_key) == Some('z')
            && !self.resume_ui.discarded.is_empty()
        {
            return Some(self.undo_discard_unsent());
        }
        let keyboard::Key::Named(key) = key else {
            return None;
        };
        // Held down, it doesn't go on to the chats after this one, nor from the
        // last letter of the search to a chat.
        if *key == Named::Delete
            && modifiers.is_empty()
            && !repeat
            && !emptied
            && self.delete_discards()
        {
            let card = self.resume_ui.selected_row()?.card;
            return Some(self.discard_unsent(card));
        }
        if *key == Named::Tab && !modifiers.control() && !modifiers.alt() && !modifiers.logo() {
            return Some(self.step_resume_reach(modifiers.shift()));
        }
        let state = &mut self.resume_ui;
        let step = ListStep::pressed_in_field(event, state.query.is_empty())?;
        state.selected = view::ROWS.step(
            step,
            state.selected_index(),
            state.visible.len(),
            state.results.view_or(view::FIRST_VIEW),
            Ends::Stop,
        );
        if state.selected.is_some() {
            state.returning = None;
        }
        Some(self.reveal_resume_selection())
    }

    /// Moves to the next reach, or the previous one, wrapping around.
    fn step_resume_reach(&mut self, backwards: bool) -> Task<Message> {
        let Some(scope) = &self.resume_ui.scope else {
            return Task::none();
        };
        let reaches = scope
            .reaches(self.resume_ui.holds_unsent())
            .collect::<Vec<_>>();
        let at = reaches
            .iter()
            .position(|reach| *reach == scope.reach)
            .unwrap_or(0);
        let next = if backwards {
            (at + reaches.len() - 1) % reaches.len()
        } else {
            (at + 1) % reaches.len()
        };
        self.update_resume(Action::Reach(reaches[next]))
    }

    /// Scrolls the list just far enough to show the selection. The offset
    /// it will report is taken at once, so the frame drawn before it
    /// reports builds the rows it scrolls to.
    fn reveal_resume_selection(&mut self) -> Task<Message> {
        let state = &mut self.resume_ui;
        let Some(selected) = state.selected_index() else {
            return Task::none();
        };
        let results = &mut state.results;
        if results.view() > 0.0 {
            results.scroll_to(view::ROWS.reveal(
                selected,
                results.view(),
                state.visible.len(),
                results.current(),
            ));
        }
        iced::advanced::widget::operate(RevealSelection { selected }).map(cosmic::Action::App)
    }

    /// Where `directory` is, as the picker narrows to it: its project, and
    /// the worktree within it. `None` outside every open project.
    fn resume_scope(&self, directory: &Path) -> Option<Scope> {
        let (project_name, roots) = self.project_roots(directory)?;
        let (project, worktree) = self.resume_project_and_worktree(directory)?;
        let worktree = worktree.map(|worktree| WorktreeScope {
            label: worktree
                .branch
                .clone()
                .unwrap_or_else(|| folder_name(&worktree.path)),
            roots: vec![worktree.path.clone()],
            nested: project
                .worktrees
                .iter()
                .filter(|other| {
                    other.path != worktree.path && other.path.starts_with(&worktree.path)
                })
                .map(|other| other.path.clone())
                .chain([worktree.path.join(".worktrees")])
                .collect(),
        });
        Some(Scope {
            reach: Reach::Project,
            project: project_name,
            roots,
            worktree,
            origin: Some(directory.to_path_buf()),
            places: Arc::default(),
        })
    }

    /// Refuses the picker while what it would list conversations for, the
    /// active channel or the focused pane, is on another device: it lists
    /// this computer's history.
    fn refuse_resume_here_elsewhere(&mut self) -> bool {
        if let Some(channel) = self.durable.active_channel {
            return self.refuse_channel_elsewhere(channel);
        }
        self.workspace
            .focused()
            .is_some_and(|card| self.refuse_card_elsewhere(card))
    }

    /// Where the reader is working: the selected channel's directory, else
    /// the selected worktree, else the focused pane's.
    fn resume_scope_here(&self) -> Option<Scope> {
        let directory = self
            .durable
            .active_channel
            .and_then(|channel| self.channel_directory(channel))
            .or_else(|| self.active_workspace.clone())
            .or_else(|| {
                let card = self.card_state(self.workspace.focused()?)?;
                match &card.kind {
                    CardKind::Chat(session) => {
                        Some(session.launch.recipe.working_directory.clone())
                    }
                    _ => self.card_worktree(card).map(Path::to_path_buf),
                }
            })?;
        self.resume_scope(&directory)
    }

    /// The project holding `directory` and its deepest worktree holding
    /// `directory`, reusing a single `listed_worktree_holding` lookup.
    fn resume_project_and_worktree(
        &self,
        directory: &Path,
    ) -> Option<(&sidebar::SidebarProject, Option<&sidebar::SidebarWorktree>)> {
        let listed = self.listed_worktree_holding(directory);
        let project = self
            .sidebar_model
            .projects
            .iter()
            .filter_map(|project| {
                let worktree = listed
                    .filter(|(owner, _)| owner.id == project.id)
                    .map(|(_, worktree)| worktree.path.as_path());
                [project.repository.as_path(), project.primary_worktree()]
                    .into_iter()
                    .chain(worktree)
                    .filter(|root| directory.starts_with(root))
                    .map(|root| root.components().count())
                    .max()
                    .map(|depth| (depth, project))
            })
            .max_by_key(|(depth, _)| *depth)
            .map(|(_, project)| project)?;
        let worktree = match listed {
            Some((owner, worktree)) if owner.id == project.id => Some(worktree),
            Some(_) => self.project_worktree_holding(project.id, directory),
            None => None,
        };
        Some((project, worktree))
    }

    /// Where a conversation ran, as the reader knows it: the project, then
    /// the branch it was on or the worktree it ran in; or its folder's name
    /// outside every open project.
    fn resume_place(&self, directory: &Path, branch: Option<&str>) -> String {
        let Some((project, worktree)) = self.resume_project_and_worktree(directory) else {
            return folder_name(directory);
        };
        // A worktree that was removed is no longer listed, but its
        // directory still says which one it was.
        let removed = directory
            .strip_prefix(worktree.map_or(&project.repository, |worktree| &worktree.path))
            .ok()
            .and_then(|rest| {
                let mut parts = rest.components();
                (parts.next()?.as_os_str() == ".worktrees")
                    .then(|| parts.next())
                    .flatten()
                    .map(|part| part.as_os_str().to_string_lossy().into_owned())
            });
        let name = &project.name;
        let label = branch
            .map(str::to_owned)
            .or(removed)
            .or_else(|| worktree.and_then(|worktree| worktree.branch.clone()))
            .or_else(|| worktree.map(|worktree| folder_name(&worktree.path)));
        match label {
            Some(label) => format!("{name} › {label}"),
            None => name.clone(),
        }
    }

    /// Like [`Self::resume_place`], memoizing the directory-to-project lookup
    /// across a batch of rows.
    fn resume_place_cached(
        &self,
        cache: &mut HashMap<PathBuf, CachedPlace>,
        directory: &Path,
        branch: Option<&str>,
    ) -> String {
        if let Some(cached) = cache.get(directory) {
            return cached.format(branch);
        }
        let cached = match self.resume_project_and_worktree(directory) {
            None => CachedPlace::Outside(folder_name(directory)),
            Some((project, worktree)) => {
                let removed = directory
                    .strip_prefix(worktree.map_or(&project.repository, |worktree| &worktree.path))
                    .ok()
                    .and_then(|rest| {
                        let mut parts = rest.components();
                        (parts.next()?.as_os_str() == ".worktrees")
                            .then(|| parts.next())
                            .flatten()
                            .map(|part| part.as_os_str().to_string_lossy().into_owned())
                    });
                let fallback = removed
                    .or_else(|| worktree.and_then(|worktree| worktree.branch.clone()))
                    .or_else(|| worktree.map(|worktree| folder_name(&worktree.path)));
                let default_place = match fallback {
                    Some(label) => format!("{} › {label}", project.name),
                    None => project.name.clone(),
                };
                CachedPlace::Inside {
                    project: project.name.clone(),
                    default_place,
                }
            }
        };
        let place = cached.format(branch);
        cache.insert(directory.to_path_buf(), cached);
        place
    }

    /// Opens the picker from `card`'s composer, narrowed to its project and
    /// searching for `query`, unless something else holds the window.
    pub(super) fn open_resume_from(
        &mut self,
        card: CardId,
        query: String,
    ) -> Option<Task<Message>> {
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card) else {
            return None;
        };
        let directory = runtime.session.launch.recipe.working_directory.clone();
        // The picker lists this computer's conversation history.
        if self.refuse_card_elsewhere(card) {
            return Some(Task::none());
        }
        let scope = self.resume_scope(&directory).or_else(|| {
            // A folder outside every project is a scope of its own.
            Some(Scope {
                reach: Reach::Project,
                project: folder_name(&directory),
                roots: vec![directory.clone()],
                worktree: None,
                origin: Some(directory.clone()),
                places: Arc::default(),
            })
        });
        let task = self.open_resume(scope)?;
        self.resume_ui.asked_from = Some(card);
        Some(Task::batch([
            task,
            self.update_resume(Action::Query(query)),
        ]))
    }

    /// Opens the picker once no resume or other dialog is pending.
    fn open_resume(&mut self, scope: Option<Scope>) -> Option<Task<Message>> {
        if self.modal_is_open() || self.refuse_busy_resume() {
            return None;
        }
        self.chrome_ui.close();
        // Tab chooses where to look. COSMIC's own traversal would also move
        // the keyboard out of the search, onto a scope button that Enter
        // then presses instead of resuming.
        if self.resume_ui.restore_keyboard_nav.is_none() {
            self.resume_ui.restore_keyboard_nav = Some(self.core.keyboard_nav());
            self.core.set_keyboard_nav(false);
        }
        self.resume_ui.open = true;
        self.resume_ui.on_page = false;
        self.resume_ui.destination = None;
        let listing = self.list_conversations(scope);
        Some(Task::batch([
            iced::widget::operation::focus(focus_id()).map(cosmic::Action::App),
            listing,
            self.listen(),
        ]))
    }

    /// Keeps the start page's list of saved conversations to whether it is
    /// shown: read once it is, and dropped with it. The picker takes the rows
    /// over while it is open, and the page reads them again after.
    pub(super) fn sync_start_page_conversations(&mut self, shown: bool) -> Task<Message> {
        if self.resume_ui.open || shown == self.resume_ui.on_page {
            return Task::none();
        }
        if !shown {
            // A conversation chosen on the page may still be opening; its
            // own completion says when that is done.
            if !self.resume_ui.loading {
                self.close_resume();
            }
            return Task::none();
        }
        self.resume_ui.on_page = true;
        self.list_conversations(None)
    }

    /// Whether the start page's list may still find its first conversation.
    pub(super) fn start_page_conversations_pending(&self) -> bool {
        !self.account_ui.registry_ready || self.resume_ui.indexing.is_some()
    }

    /// Whether the picker or the start page is listing conversations.
    fn resume_listed_somewhere(&self) -> bool {
        self.resume_ui.open || self.resume_ui.on_page
    }

    /// Starts reading the conversations within `scope` afresh, newest first,
    /// in place of whatever was listed.
    fn list_conversations(&mut self, scope: Option<Scope>) -> Task<Message> {
        let state = &mut self.resume_ui;
        state.cancel.store(true, Ordering::Relaxed);
        if let Some(indexer) = state.indexer.take() {
            indexer.abort();
        }
        state.generation = state.generation.wrapping_add(1);
        state.query.clear();
        state.compiled_query = None;
        state.emptied = false;
        state.listening.clear();
        state.rows.clear();
        state.reset_row_indices();
        state.discarded.clear();
        state.visible.clear();
        state.visible_fits.clear();
        state.top = None;
        state.seeds = Arc::from([]);
        state.seed_accounts.clear();
        state.seed_homes.clear();
        state.ask_agents_when_writable = false;
        state.asking.clear();
        state.hidden = None;
        state.scope = scope;
        state.within_cache = (0, HashMap::new());
        state.place_cache.clear();
        state.missing.clear();
        state.counts = Default::default();
        state.replace = None;
        state.asked_from = None;
        state.error = None;
        state.withdrawn = None;
        state.indexing = Some((0, 0));
        state.results.reset();
        state.selected = None;
        state.returning = None;
        state.accounts_unread = self.account_ui.reading_registry();
        let generation = state.generation;
        state.cancel = Arc::default();
        let cancel = state.cancel.clone();
        let store = self.session.as_ref().map(SessionRuntime::operation_store);
        let durable = Arc::clone(&self.durable);
        let mut recovery_rows: Vec<_> = self
            .durable
            .kept_chat_drafts
            .iter()
            .filter_map(|(id, draft)| {
                if unsent::expired(draft) {
                    return None;
                }
                if let Some(proof) = self.kept_queue_to_return(*id, draft) {
                    let entry = SavedConversation {
                        card: *id,
                        title: self.card_state(*id).map_or_else(
                            || "Recovered queued messages".into(),
                            |card| format!("Queued draft · {}", self.card_display_title(card)),
                        ),
                        session: proof.source.clone(),
                        open: false,
                        updated_at_unix_ms: draft.closed_at_unix_ms,
                    };
                    return Some((entry, proof.receipt_key()));
                }
                let entry = self.kept_chat_entry(*id)?;
                self.offers_unsent_work(&entry).then_some((entry, None))
            })
            .collect();
        for id in self.carried.aside_kept_draft_cards() {
            if self.durable.kept_chat_drafts.contains_key(&id) {
                continue;
            }
            if let Some(entry) = self.kept_chat_entry(id)
                && self.offers_unsent_work(&entry)
            {
                recovery_rows.push((entry, None));
            }
        }
        // One conversation can have closed more than once. The row with its
        // unsent work stands for it, while a queue is offered beside it.
        let kept: Vec<_> = recovery_rows
            .iter()
            .filter(|(entry, _)| {
                entry.session.launch.session_id.is_some()
                    && self.recoverable_queued_draft(entry).is_none()
            })
            .map(|(entry, _)| entry.session.clone())
            .collect();
        let accounts = self.resume_catalog_accounts();
        let automatic: HashSet<_> = accounts
            .iter()
            .map(|account| account.provider)
            .filter(|provider| self.account_ui.chooses_automatically(*provider))
            .collect();
        // A device window reads the device's histories, which its daemon
        // reads; its seeds start in the device's home, never this computer's.
        let remote = crate::device::is_remote();
        let directory = if remote {
            crate::device::home().cloned()
        } else {
            std::env::current_dir().ok()
        }
        .unwrap_or_else(|| PathBuf::from("/"));
        let histories = if remote {
            Histories::Device
        } else {
            // Tests never read or write the reader's own catalog.
            Histories::Local(
                self.resume_ui.cache.clone(),
                (!cfg!(test)).then(history::store_path).flatten(),
            )
        };
        let resolve = (self.resume_ui.scope.as_ref()).map_or_else(Vec::new, Scope::directories);
        let (sender, receiver) = async_channel::bounded(2);
        let spawned = std::thread::Builder::new()
            .name("resume-index".into())
            .spawn(move || {
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                let mut recovery_rows = recovery_rows;
                if let Some(store) = &store {
                    recovery_rows.retain(|(row, key)| {
                        !key.is_some_and(|key| {
                            matches!(store.has_returned_chat_queue(row.card, key), Ok(true))
                        })
                    });
                }
                let mut saved = store
                    .as_ref()
                    .map_or(Ok(Vec::new()), |store| store.saved_conversations())
                    .map_err(|error| error.to_string());
                if let Ok(entries) = &mut saved {
                    let current = &durable.cards;
                    for card in current {
                        if let CardKind::Chat(session) = &card.kind
                            && session.launch.session_id.is_some()
                        {
                            let updated_at_unix_ms = entries
                                .iter()
                                .find(|entry| entry.card == card.id)
                                .map_or_else(
                                    || chat::now_ms().unwrap_or(0) as i64,
                                    |entry| entry.updated_at_unix_ms,
                                );
                            entries.retain(|entry| entry.card != card.id);
                            entries.push(SavedConversation {
                                card: card.id,
                                title: card.title.clone(),
                                session: session.clone(),
                                open: card.existence.is_open(),
                                updated_at_unix_ms,
                            });
                        }
                    }
                    // What was kept of a conversation now open in another
                    // window waits: it can't open here as well.
                    let elsewhere = |session: &chat::Session| {
                        entries.iter().any(|entry| {
                            entry.open
                                && same_conversation(&entry.session, session)
                                && !current.iter().any(|card| card.id == entry.card)
                        })
                    };
                    recovery_rows.retain(|(row, _)| {
                        !kept.iter().any(|kept| kept.id == row.session.id)
                            || !elsewhere(&row.session)
                    });
                }
                // Release the shared workspace snapshot before reading histories
                // so UI edits do not trigger copy-on-write cloning.
                drop(durable);
                let recovery_ids: HashSet<_> =
                    recovery_rows.iter().map(|(row, _)| row.card).collect();
                let mut unread = None;
                if !recovery_rows.is_empty() {
                    if let Err(error) = &mut saved {
                        unread = Some(std::mem::take(error));
                        saved = Ok(Vec::new());
                    }
                    let entries = saved.as_mut().expect("recovery rows provide a catalog");
                    entries.retain(|entry| {
                        !recovery_ids.contains(&entry.card)
                            && (entry.open
                                || !kept
                                    .iter()
                                    .any(|kept| same_conversation(kept, &entry.session)))
                    });
                    entries.extend(recovery_rows.into_iter().map(|(row, _)| row));
                }
                let seeds = accounts
                    .into_iter()
                    .filter_map(|account| {
                        let chosen_by_cagents = automatic.contains(&account.provider);
                        let seed = seed(&account, directory.clone(), chosen_by_cagents).ok()?;
                        Some((seed, account))
                    })
                    .collect();
                index(
                    saved,
                    &recovery_ids,
                    seeds,
                    histories,
                    resolve,
                    &cancel,
                    |progress| sender.send_blocking(progress).is_ok(),
                );
                // Listing what this window keeps does not hide that the rest
                // could not be read.
                if let Some(error) = unread {
                    let _ = sender.send_blocking(Progress::Failed(error));
                }
            });
        if let Err(error) = spawned {
            self.resume_ui.error = Some(format!("Could not look for chats: {error}"));
        }
        // The end is marked whatever ends it, so a listing never waits on
        // an indexer that is gone.
        let progress = receiver.chain(cosmic::iced::futures::stream::once(async {
            Progress::Finished
        }));
        let (indexer, handle) = Task::stream(progress.map(move |progress| {
            cosmic::Action::App(Message::ResumeConversation(Action::Indexed(
                generation, progress,
            )))
        }))
        .abortable();
        self.resume_ui.indexer = Some(handle);
        indexer
    }

    pub(super) fn update_resume(&mut self, action: Action) -> Task<Message> {
        self.choosing_over_dialog(|app| app.answer_resume(action))
    }

    /// Runs `choose`, which may close the picker to show a conversation. A
    /// dialog the picker covered is what the person sees next, so that has the
    /// keyboard, and the pane shown beneath it doesn't.
    fn choosing_over_dialog(
        &mut self,
        choose: impl FnOnce(&mut Self) -> Task<Message>,
    ) -> Task<Message> {
        if self.shows_unasked().is_some() || !self.resume_covers_dialog() {
            return choose(self);
        }
        // Chosen here, it takes the place of no pane someone was typing in.
        let shown = self.unasked_after(None, choose);
        if self.resume_ui.open {
            return shown;
        }
        Task::batch([shown, self.focus_after_dialog()])
    }

    fn answer_resume(&mut self, action: Action) -> Task<Message> {
        match action {
            Action::Open => {
                if self.refuse_resume_here_elsewhere() {
                    return Task::none();
                }
                let scope = self.resume_scope_here();
                self.open_resume(scope).unwrap_or_else(Task::none)
            }
            Action::Close => {
                self.close_resume();
                // A reopen still waiting for its channel is abandoned with
                // the picker, and so is where it was to open.
                self.resume_ui.destination = None;
                self.resume_ui.loading = false;
                self.resume_ui.generation = self.resume_ui.generation.wrapping_add(1);
                self.focus_after_dialog()
            }
            // The field says so of a Delete that found nothing to take, which
            // must not lose the chosen row.
            Action::Query(query) if query == self.resume_ui.query => Task::none(),
            Action::Query(query) => {
                self.resume_ui.emptied = query.is_empty();
                self.resume_ui.query = query;
                self.resume_ui.sync_compiled_query();
                let listening = self.listen();
                self.refilter_resume();
                Task::batch([self.reveal_resume_selection(), listening])
            }
            Action::Reach(reach) => {
                if let Some(scope) = &mut self.resume_ui.scope {
                    scope.reach = reach;
                }
                self.refilter_resume();
                // The search keeps the keyboard wherever the choice was made.
                Task::batch([
                    self.reveal_resume_selection(),
                    iced::widget::operation::focus(focus_id()).map(cosmic::Action::App),
                ])
            }
            Action::Point(index, card) => {
                // Only the row drawn there: the matches may have changed since.
                let state = &mut self.resume_ui;
                if state.row_at(index).is_some_and(|row| row.card == card) {
                    state.selected = Some(index);
                    state.returning = None;
                }
                Task::none()
            }
            Action::Scrolled { offset, viewport } => {
                self.resume_ui.results.reported(offset, viewport);
                Task::none()
            }
            Action::Indexed(generation, progress) => {
                if !self.resume_listed_somewhere() || generation != self.resume_ui.generation {
                    return Task::none();
                }
                // The histories are read newest first, so once the start page
                // has as many as it lists the rest stay unread.
                let found = matches!(progress, Progress::Found { .. });
                let task = self.resume_indexed(progress);
                let state = &mut self.resume_ui;
                if state.on_page && found && state.visible.len() >= super::start_ui::LATEST {
                    state.cancel.store(true, Ordering::Relaxed);
                    if let Some(indexer) = state.indexer.take() {
                        indexer.abort();
                    }
                    state.indexing = None;
                }
                task
            }
            Action::Listed(listened) => self.resume_listed(*listened),
            Action::Heard(question, answer) => self.resume_heard(question, answer),
            Action::Resume(card) => {
                if !self.resume_listed_somewhere() || self.refuse_busy_resume() {
                    return Task::none();
                }
                let Some(row) = self.resume_ui.rows.iter().find(|row| row.card == card) else {
                    return Task::none();
                };
                if row.provider == Provider::Claude
                    && let Source::Found(found) = &row.source
                {
                    return self.check_resume_transcript(card, found.path.clone());
                }
                self.resume_picked_row(card)
            }
            Action::Discard(card) => self.discard_unsent(card),
            Action::UndoDiscard => self.undo_discard_unsent(),
            Action::TranscriptChecked {
                generation,
                attempt,
                missing,
            } => self.finish_resume_transcript_check(generation, attempt, missing),
            Action::Submit => {
                let card = self.resume_ui.selected_row().map(|row| row.card);
                card.map_or_else(Task::none, |card| self.update_resume(Action::Resume(card)))
            }
            Action::QueuedDraftChecked(attempt, entry, returned, read_history) => self
                .complete_resume(ResumeCompletion::QueuedDraft(
                    attempt,
                    entry,
                    returned,
                    read_history,
                )),
            Action::KeptDraftDirectory(attempt, result) => {
                self.finish_kept_draft_recovery(attempt, result)
            }
            Action::Prepared(card, attempt, result, queue) => {
                self.complete_resume(ResumeCompletion::Prepared(card, attempt, result, queue))
            }
            Action::QueueRecipientScope(card, attempt, recipient, account, returned) => self
                .complete_resume(ResumeCompletion::QueueRecipient(
                    card, attempt, recipient, account, returned,
                )),
        }
    }

    fn check_resume_transcript(&mut self, card: CardId, path: PathBuf) -> Task<Message> {
        let state = &mut self.resume_ui;
        let device = crate::device::selected().cloned();
        let remote = device.is_some();
        state.attempts = state.attempts.wrapping_add(1);
        let attempt = state.attempts;
        let generation = state.generation;
        state.transcript_check = Some(TranscriptCheck {
            attempt,
            card,
            path: path.clone(),
            device,
        });
        state.error = None;
        state.loading = true;
        cosmic::task::future(async move {
            let missing = tokio::task::spawn_blocking(move || {
                if remote {
                    history::remote::transcript_missing(path)
                } else {
                    history::transcript_missing(&path)
                }
            })
            .await
            .unwrap_or(false);
            Message::ResumeConversation(Action::TranscriptChecked {
                generation,
                attempt,
                missing,
            })
        })
    }

    fn finish_resume_transcript_check(
        &mut self,
        generation: u64,
        attempt: u64,
        missing: bool,
    ) -> Task<Message> {
        let listed = self.resume_listed_somewhere();
        let state = &mut self.resume_ui;
        if !listed
            || state.generation != generation
            || state
                .transcript_check
                .as_ref()
                .is_none_or(|check| check.attempt != attempt)
        {
            return Task::none();
        }
        let check = state.transcript_check.take().unwrap();
        state.loading = false;
        if check.device.as_ref() != crate::device::selected() {
            self.resume_error(
                "The selected device changed before this chat opened. Choose it again.",
            );
            return Task::none();
        }
        let Some(row) = self.resume_ui.rows.iter().find(|row| {
            row.card == check.card
                && matches!(&row.source, Source::Found(found) if found.path == check.path)
        }) else {
            return Task::none();
        };
        // A live attachment or ongoing close can have appeared while the
        // check ran. Its existing owner decides whether reopening is possible.
        let has_attachment = self.resume_row_entry(row).is_some_and(|entry| {
            self.existing_conversation_card(&entry.session, None)
                .is_some()
                || self.has_background_close(&entry.session)
        });
        if !missing || has_attachment {
            return self.resume_picked_row(check.card);
        }
        let error = missing_transcript_withdrawn(&row.title);
        let state = &mut self.resume_ui;
        let selected = state.selection_to_keep();
        state.rows.retain(|row| row.card != check.card);
        if !state.listed_rows.is_empty() {
            state.listed_rows_dirty = true;
        }
        state.invalidate_row_caches();
        state.withdrawn = Some(check.path);
        state.preview = None;
        self.resume_rows_changed(selected);
        self.resume_error(&error);
        self.reveal_resume_selection()
    }

    fn resume_picked_row(&mut self, card: CardId) -> Task<Message> {
        let Some(row) = self.resume_ui.rows.iter().find(|row| row.card == card) else {
            return Task::none();
        };
        let gone = "This chat can no longer be resumed.";
        let never_started = row.never_started();
        let missing = self.resume_ui.missing.contains(&row.directory);
        let Some(entry) = self.resume_row_entry(row) else {
            self.resume_error(gone);
            return Task::none();
        };
        let destination = arrive::Destination::of(&self.resume_ui, row);
        // This window can't go to that chat, but it has the words.
        if self.open_outside_window(&entry)
            && let Some(copied) = self.copy_unsent_words(&entry)
        {
            return copied;
        }
        self.resume_ui.destination = destination;
        let unsettled = self.unsent_unsettled(&entry);
        if !unsettled && self.offers_unsent_work(&entry) {
            return self.reopen_kept_chat(entry);
        }
        if never_started {
            // Without its unsent message there is nothing to go back to.
            if !unsettled {
                self.resume_error(gone);
                return Task::none();
            }
            return self.resume_saved_conversation(entry);
        }
        let read_history = entry.session.launch.reads_history_once_gone() && missing;
        self.resume_saved_conversation_with_intent(entry, read_history)
    }

    /// The given name (person over agent) of `card` across this window and any
    /// shared view held by the workspace model, so History rows reflect names
    /// set in another window too (#7854).
    fn resume_pane_given_name(&self, card: CardId) -> Option<&str> {
        if let Some(title) = self.chrome_ui.user_titles.get(&card) {
            return Some(title.as_str());
        }
        let shared = self
            .workspace_model
            .views
            .iter()
            .flat_map(|view| view.panes.iter())
            .find(|pane| pane.id == card);
        shared
            .and_then(|pane| pane.user_title.as_deref())
            .or_else(|| self.chrome_ui.agent_names.get(&card).map(String::as_str))
            .or_else(|| shared.and_then(|pane| pane.agent_title.as_deref()))
    }

    /// Indexes cross-window given names once for a batch of rows so lookups do
    /// not scan every shared view per row.
    fn shared_pane_given_names(&self) -> HashMap<CardId, (Option<&str>, Option<&str>)> {
        let mut names = HashMap::new();
        for pane in self
            .workspace_model
            .views
            .iter()
            .flat_map(|view| view.panes.iter())
        {
            if pane.user_title.is_some() || pane.agent_title.is_some() {
                names
                    .entry(pane.id)
                    .or_insert((pane.user_title.as_deref(), pane.agent_title.as_deref()));
            }
        }
        names
    }

    fn resume_pane_given_name_with<'a>(
        &'a self,
        card: CardId,
        shared: &HashMap<CardId, (Option<&'a str>, Option<&'a str>)>,
    ) -> Option<&'a str> {
        let shared = shared.get(&card).copied();
        self.chrome_ui
            .user_titles
            .get(&card)
            .map(String::as_str)
            .or_else(|| shared.and_then(|(user, _)| user))
            .or_else(|| self.chrome_ui.agent_names.get(&card).map(String::as_str))
            .or_else(|| shared.and_then(|(_, agent)| agent))
    }

    /// What `row` is called where its title is none: as its bot, for a chat
    /// begun in a bot's own folder.
    fn unnamed_row_name(&self, row: &Row) -> Option<String> {
        if !crate::workspace_model::is_unnamed_chat(&row.title, row.provider) {
            return None;
        }
        let bot = (!row.never_started())
            .then(|| self.folder_bot_name(&row.directory))
            .flatten();
        Some(bot.map_or_else(
            || crate::workspace_model::NEW_CHAT.into(),
            |name| crate::hidden_text::shown_line(name).into_owned(),
        ))
    }

    /// What the row of `card` says once its conversation is titled `own`.
    fn resume_shown_title<'a>(&'a self, card: CardId, own: &'a str) -> &'a str {
        self.resume_pane_given_name(card)
            .or_else(|| {
                self.card_state(card)
                    .map(|card| self.chat_display_title(card, own))
            })
            .unwrap_or(own)
    }

    fn resume_shown_title_with<'a>(
        &'a self,
        card: CardId,
        own: &'a str,
        shared: &HashMap<CardId, (Option<&'a str>, Option<&'a str>)>,
    ) -> &'a str {
        self.resume_pane_given_name_with(card, shared)
            .or_else(|| {
                self.card_state(card)
                    .map(|card| self.chat_display_title(card, own))
            })
            .unwrap_or(own)
    }

    pub(super) fn resume_pane_user_title(&self, card: CardId) -> Option<String> {
        self.chrome_ui.user_titles.get(&card).cloned().or_else(|| {
            self.workspace_model
                .views
                .iter()
                .flat_map(|view| view.panes.iter())
                .find(|pane| pane.id == card)
                .and_then(|pane| pane.user_title.clone())
        })
    }

    fn resume_row_entry(&self, row: &Row) -> Option<SavedConversation> {
        let session = match &row.source {
            // Keep the conversation's own/learned title from `entry` rather
            // than the display-only `row.title`, so resuming never writes a
            // user, agent, channel, or managed-agent name into `card.title`
            // (#7854).
            Source::Saved(entry) => return Some(SavedConversation::clone(entry)),
            Source::Found(found) => {
                let seed = self.resume_ui.seeds.get(found.seed)?;
                catalog::session(seed, found)?
            }
            Source::Listed { seed, id } => {
                let seed = self.resume_ui.seeds.get(*seed)?;
                catalog::resumed(seed, id, &row.directory, None)?
            }
        };
        Some(SavedConversation {
            card: row.card,
            title: row.title.clone(),
            session,
            open: false,
            updated_at_unix_ms: row.updated_at_unix_ms,
        })
    }

    fn resume_completion_current(&self, operation: &ResumeOperation) -> bool {
        match *operation {
            ResumeOperation::QueuedDraft(attempt) => {
                self.resume_ui.queued_draft_check == Some(attempt)
            }
            ResumeOperation::Preparation(card, attempt) => self
                .resume_ui
                .reopening
                .get(&card)
                .is_some_and(|reopening| {
                    reopening.attempt == attempt && reopening.stage == ReopenStage::Preparing
                }),
            ResumeOperation::Stop(card, attempt) => self
                .resume_ui
                .reopening
                .get(&card)
                .is_some_and(|reopening| {
                    reopening.attempt == attempt && reopening.stage == ReopenStage::AwaitingStop
                }),
            ResumeOperation::QueueRecipient(card, attempt) => {
                self.resume_ui.queue_queries.get(&card) == Some(&attempt)
            }
            ResumeOperation::Channel(generation) => self.resume_ui.generation == generation,
        }
    }

    fn complete_resume(&mut self, completion: ResumeCompletion) -> Task<Message> {
        let operation = completion.operation();
        if !self.resume_completion_current(&operation) {
            return Task::none();
        }
        if self.workspace_write_held() {
            if !self
                .resume_ui
                .held_completions
                .iter()
                .any(|(_, held)| held.operation() == operation)
            {
                self.resume_ui
                    .held_completions
                    .push((self.workspace_model.identity, completion));
            }
            return Task::none();
        }
        match completion {
            ResumeCompletion::QueuedDraft(_, entry, returned, read_history) => {
                self.resume_ui.queued_draft_check = None;
                self.resume_ui.loading = false;
                if let Some(key) = returned {
                    self.acknowledge_returned_chat_queue(entry.card, key);
                }
                self.resume_saved_conversation_checked(*entry, read_history)
            }
            ResumeCompletion::Prepared(card, attempt, result, queue) => {
                self.reopening_prepared(card, attempt, result, queue.as_ref())
            }
            ResumeCompletion::OnceStopped(card, _, still_running) => {
                self.continue_reopen_after_stop(card, still_running.map(|session| *session))
            }
            ResumeCompletion::QueueRecipient(card, attempt, recipient, account, returned) => {
                self.apply_queue_recipient_scope(card, attempt, &recipient, account, returned)
            }
            ResumeCompletion::Channel(entry, _, replace, read_history) => {
                self.resume_ui.loading = false;
                self.resume_ui.replace = replace;
                self.resume_saved_conversation_with_intent(*entry, read_history)
            }
        }
    }

    pub(super) fn resume_workspace_resume_actions(&mut self) -> Task<Message> {
        if self.workspace_write_held() {
            return Task::none();
        }
        let mut tasks = Vec::new();
        for (registry, completion) in std::mem::take(&mut self.resume_ui.held_completions) {
            if registry == self.workspace_model.identity {
                tasks.push(self.choosing_over_dialog(|app| app.complete_resume(completion)));
            } else {
                self.cancel_held_resume(completion.operation());
            }
        }
        if std::mem::take(&mut self.resume_ui.ask_agents_when_writable) && self.resume_ui.open {
            self.resume_ui.keep_highlight();
            let selected = self.resume_ui.selection_to_keep();
            tasks.push(self.ask_agents());
            if self.resume_rows_changed(selected) {
                tasks.push(self.reveal_resume_selection());
            }
        }
        Task::batch(tasks)
    }

    fn cancel_held_resume(&mut self, operation: ResumeOperation) {
        if !self.resume_completion_current(&operation) {
            return;
        }
        const CHANGED: &str = "Your projects changed meanwhile. Try reopening the chat again.";
        match operation {
            ResumeOperation::QueuedDraft(_) | ResumeOperation::Channel(_) => {
                self.resume_ui.queued_draft_check = None;
                self.resume_ui.loading = false;
                self.resume_error(CHANGED);
            }
            ResumeOperation::Preparation(card, _) | ResumeOperation::Stop(card, _) => {
                if self.reopening_holds_saved_pane(card) {
                    drop(self.fail_reopening(card, CHANGED));
                } else {
                    self.resume_ui.reopening.remove(&card);
                }
            }
            ResumeOperation::QueueRecipient(card, _) => {
                self.resume_ui.queue_queries.remove(&card);
            }
        }
    }

    fn resume_indexed(&mut self, progress: Progress) -> Task<Message> {
        match progress {
            Progress::Saved {
                entries,
                seeds,
                homes,
                error,
            } => {
                self.resume_ui.keep_highlight();
                let selected = self.resume_ui.selection_to_keep();
                let accounts = seeds
                    .iter()
                    .map(|seed| self.resume_account_label(seed))
                    .collect();
                self.resume_ui.in_terminals = self.conversations_in_terminals();
                let asked_from = self.resume_ui.asked_from;
                let mut place_cache = std::mem::take(&mut self.resume_ui.place_cache);
                let shared_titles = self.shared_pane_given_names();
                let mut rows = Vec::with_capacity(entries.len());
                let mut hidden = None;
                for (entry, identity) in entries {
                    // Where the person already is, unless a pane they closed
                    // left something for it: going to it brings that back.
                    if Some(entry.card) == asked_from && self.unsent_work(&entry).is_none() {
                        hidden = Some(identity);
                        continue;
                    }
                    let account = self.resume_account_label(&entry.session);
                    let place = self.resume_place_cached(
                        &mut place_cache,
                        &entry.session.launch.recipe.working_directory,
                        None,
                    );
                    let elsewhere = self.open_outside_window(&entry);
                    // Choosing a kept queue opens a new draft, not the
                    // conversation the terminal is running.
                    let in_terminal = self.recoverable_queued_draft(&entry).is_none()
                        && self.open_in_terminal(
                            &identity,
                            &entry.session.launch.recipe.working_directory,
                        );
                    let mut row = Row::saved_unindexed(entry, account, place);
                    row.elsewhere = elsewhere;
                    row.open |= in_terminal;
                    // The store keeps the conversation's own title; show the
                    // pane's display name (including cross-window names and
                    // channel/agent titles) instead (#7854).
                    let display = self
                        .resume_pane_given_name_with(row.card, &shared_titles)
                        .or_else(|| {
                            let card = self.card_state(row.card)?;
                            Some(match &card.kind {
                                CardKind::Chat(_) => self.chat_display_title(card, &row.title),
                                _ => self.card_display_title(card),
                            })
                            .filter(|title| !title.is_empty())
                        });
                    if let Some(name) = display
                        && name != row.title
                    {
                        row.title = name.to_owned();
                    }
                    if let Source::Saved(entry) = &row.source
                        && let Some(unsent) = self.unsent_work(entry)
                    {
                        // Nothing else tells chats never started apart.
                        if row.never_started()
                            && crate::workspace_model::is_unnamed_chat(&row.title, row.provider)
                            && let Some(beginning) = unsent.beginning()
                        {
                            row.title = beginning;
                        }
                        row.unsent = Some(Box::new(unsent));
                    }
                    if let Some(name) = self.unnamed_row_name(&row) {
                        row.title = name;
                    }
                    row.index();
                    // Each chat never started is its own.
                    row.identity = (!row.never_started()).then_some(identity);
                    rows.push(row);
                }
                let state = &mut self.resume_ui;
                state.place_cache = place_cache;
                if let Some(hidden) = hidden {
                    state.hidden = Some(hidden);
                }
                state.seeds = seeds;
                state.seed_accounts = accounts;
                state.seed_homes = homes;
                state.error = error;
                state.rows.extend(rows);
                state.invalidate_row_caches();
                // Asking starts each agent, which only the picker is for.
                let asking = if self.resume_ui.open {
                    self.ask_agents()
                } else {
                    Task::none()
                };
                let revealed = self.resume_rows_changed_sorted(selected, true);
                if revealed {
                    Task::batch([asking, self.reveal_resume_selection()])
                } else {
                    asking
                }
            }
            Progress::Finished => {
                self.resume_ui.indexing = None;
                self.settle_resume_progress_without_row_changes()
            }
            Progress::Counted(total) => {
                let state = &mut self.resume_ui;
                state.indexing = (total > 0).then_some((0, total));
                self.settle_resume_progress_without_row_changes()
            }
            Progress::Missing(directories) => {
                self.resume_ui.missing.extend(directories);
                Task::none()
            }
            Progress::Resolved(resolved) => {
                let changed = self
                    .resume_ui
                    .scope
                    .as_mut()
                    .is_some_and(|scope| scope.resolve(resolved));
                if !changed {
                    return Task::none();
                }
                // The matches are recounted below, keeping the choice.
                self.resume_ui.keep_highlight();
                let selected = self.resume_ui.selection_to_keep();
                if self.resume_rows_changed_sorted(selected, false) {
                    self.reveal_resume_selection()
                } else {
                    Task::none()
                }
            }
            Progress::Failed(error) => {
                let state = &mut self.resume_ui;
                state.error = Some(match state.error.take() {
                    Some(earlier) => format!("{earlier} {error}"),
                    None => error,
                });
                state.indexing = None;
                self.settle_resume_progress_without_row_changes()
            }
            Progress::Found {
                conversations,
                keys,
                titles,
                matched,
                read,
            } => {
                if conversations.is_empty() && titles.is_empty() && matched.is_empty() {
                    let state = &mut self.resume_ui;
                    state.indexing = state
                        .indexing
                        .map(|(_, total)| (read, total))
                        .filter(|(read, total)| read < total);
                    return self.settle_resume_progress_without_row_changes();
                }
                self.resume_ui.keep_highlight();
                let selected = self.resume_ui.selection_to_keep();
                let learned_titles = if titles.is_empty() {
                    HashMap::new()
                } else {
                    let shared_titles = self.shared_pane_given_names();
                    titles
                        .into_iter()
                        .map(|(card, title)| {
                            let shown = self
                                .resume_shown_title_with(card, &title, &shared_titles)
                                .to_owned();
                            (card, (title, shown))
                        })
                        .collect::<HashMap<_, _>>()
                };
                let mut place_cache = std::mem::take(&mut self.resume_ui.place_cache);
                // Saved conversations learn what their transcripts say.
                let matched = matched
                    .into_iter()
                    .map(|(card, found)| {
                        let place = self.resume_place_cached(
                            &mut place_cache,
                            found.directory(),
                            found.summary.branch.as_deref(),
                        );
                        (card, (found, place))
                    })
                    .collect::<HashMap<_, _>>();
                let mut matched_changed_sort = false;
                if !matched.is_empty() {
                    for index in 0..self.resume_ui.rows.len() {
                        let row = &mut self.resume_ui.rows[index];
                        let Some((found, place)) = matched.get(&row.card) else {
                            continue;
                        };
                        if let Some((title, shown)) = learned_titles.get(&row.card) {
                            if let Source::Saved(entry) = &mut row.source {
                                entry.title.clone_from(title);
                            }
                            row.title.clone_from(shown);
                            if let Some(name) = self.unnamed_row_name(&self.resume_ui.rows[index]) {
                                self.resume_ui.rows[index].title = name;
                            }
                        }
                        let row = &mut self.resume_ui.rows[index];
                        // It may have gone on in a terminal since it was saved.
                        let old_updated = row.updated_at_unix_ms;
                        row.written_at_unix_ms = Some(found.updated_at_unix_ms);
                        row.updated_at_unix_ms =
                            row.updated_at_unix_ms.max(found.updated_at_unix_ms);
                        if row.updated_at_unix_ms != old_updated {
                            matched_changed_sort = true;
                        }
                        row.summary = Some(found.summary.clone());
                        row.bytes = Some(found.bytes);
                        row.place.clone_from(place);
                        row.index();
                    }
                }
                self.resume_ui.ensure_listed_rows_index();
                let mut replaced_listed = HashSet::new();
                let mut rows = Vec::with_capacity(conversations.len());
                let mut prebuilt = keys.into_iter();
                for found in conversations {
                    let prebuilt_keys = prebuilt.next();
                    let Some(seed) = self.resume_ui.seeds.get(found.seed) else {
                        continue;
                    };
                    let provider = seed.launch.provider;
                    let account = self.resume_ui.seed_accounts[found.seed].clone();
                    let place = self.resume_place_cached(
                        &mut place_cache,
                        found.directory(),
                        found.summary.branch.as_deref(),
                    );
                    let found_seed = found.seed;
                    let found_id = found.id().to_owned();
                    let identity = (
                        provider,
                        Some(found_id.clone()),
                        self.resume_ui.seed_homes[found_seed].1.clone(),
                    );
                    if self.resume_ui.hidden.as_ref() == Some(&identity) {
                        continue;
                    }
                    let open = !self.resume_ui.in_terminals.is_empty()
                        && self.open_in_terminal(&identity, found.directory());
                    let mut row = match prebuilt_keys {
                        Some(keys) => Row::found_with_keys(found, provider, account, place, keys),
                        None => Row::found(found, provider, account, place),
                    };
                    row.identity = Some(identity);
                    row.open = open;
                    if let Some(name) = self.unnamed_row_name(&row) {
                        row.title = name;
                        row.index();
                    }
                    if !self.resume_ui.listed_rows.is_empty()
                        && let Some(index) =
                            self.resume_ui.listed_rows.remove(&(found_seed, found_id))
                    {
                        let existing = &self.resume_ui.rows[index];
                        row.card = existing.card;
                        row.held = existing.held;
                        row.updated_at_unix_ms =
                            row.updated_at_unix_ms.max(existing.updated_at_unix_ms);
                        replaced_listed.insert(index);
                    }
                    rows.push(row);
                }
                let state = &mut self.resume_ui;
                state.place_cache = place_cache;
                let existing_sorted = !matched_changed_sort && state.rows_are_sorted();
                let can_append_visible = matched.is_empty()
                    && replaced_listed.is_empty()
                    && state.query.trim().is_empty()
                    && state.visible_matches_empty_query();
                if !replaced_listed.is_empty() {
                    let mut index = 0;
                    state.rows.retain(|_| {
                        let keep = !replaced_listed.contains(&index);
                        index += 1;
                        keep
                    });
                    if !state.listed_rows.is_empty() {
                        state.listed_rows_dirty = true;
                    }
                }
                // Sort only the incoming batch of B rows stably descending.
                rows.sort_by_key(|row| std::cmp::Reverse(row.updated_at_unix_ms));
                let pure_append = existing_sorted
                    && (state.rows.is_empty()
                        || rows.is_empty()
                        || state.rows.last().expect("non-empty").updated_at_unix_ms
                            >= rows.first().expect("non-empty").updated_at_unix_ms);
                state.indexing = state
                    .indexing
                    .map(|(_, total)| (read, total))
                    .filter(|(read, total)| read < total);
                if pure_append {
                    let old_len = state.rows.len();
                    state.rows.extend(rows);
                    state.invalidate_row_caches();
                    state.mark_rows_sorted();
                    if can_append_visible {
                        let revealed = state.append_empty_query_visible(old_len, selected);
                        if revealed {
                            return self.reveal_resume_selection();
                        }
                        return Task::none();
                    }
                    if self.resume_rows_changed_sorted(selected, false) {
                        self.reveal_resume_selection()
                    } else {
                        Task::none()
                    }
                } else if existing_sorted {
                    let existing = std::mem::take(&mut state.rows);
                    state.rows = merge_sorted_rows(existing, rows);
                    if !state.listed_rows.is_empty() {
                        state.listed_rows_dirty = true;
                    }
                    state.invalidate_row_caches();
                    state.mark_rows_sorted();
                    if self.resume_rows_changed_sorted(selected, false) {
                        self.reveal_resume_selection()
                    } else {
                        Task::none()
                    }
                } else {
                    state.rows.extend(rows);
                    state.invalidate_row_caches();
                    if self.resume_rows_changed_sorted(selected, true) {
                        self.reveal_resume_selection()
                    } else {
                        Task::none()
                    }
                }
            }
        }
    }

    /// Settles carried-selection fallback when indexing finishes or updates
    /// without adding or modifying rows.
    fn settle_resume_progress_without_row_changes(&mut self) -> Task<Message> {
        let state = &mut self.resume_ui;
        if state.returning.is_some() && !state.still_listing() {
            let selected = state.selection_to_keep();
            if self.resume_rows_changed_sorted(selected, false) {
                return self.reveal_resume_selection();
            }
        }
        Task::none()
    }

    /// Asks each agent among the seeds for the conversations it keeps,
    /// listing at once what it listed before. One asked recently is not
    /// asked again; only whether something holds its conversations is.
    fn ask_agents(&mut self) -> Task<Message> {
        // A device's agents keep their conversations there, so the device
        // asks them.
        let remote = crate::device::is_remote();
        let waiting_for_workspace = self.workspace_write_held();
        let mut tasks = Vec::new();
        for seed in 0..self.resume_ui.seed_homes.len() {
            let (account, home) = self.resume_ui.seed_homes[seed].clone();
            let provider = account.provider;
            if !provider.speaks_acp() {
                continue;
            }
            let id = account.id();
            let cached = self
                .resume_ui
                .listings
                .get(&id)
                .cloned()
                .unwrap_or_default();
            if cached.at.is_some() {
                self.apply_listing(seed, &cached);
            }
            if waiting_for_workspace {
                // The picker can use its local history and cached rows. An
                // uncached listing may start a provider just to answer it.
                self.resume_ui.ask_agents_when_writable = true;
                continue;
            }
            let fresh = cached.at.is_some_and(|at| at.elapsed() < LISTING_FRESH);
            if self.resume_ui.in_flight.contains(&id) {
                // Its answer is listed in this opening when it comes.
                self.resume_ui.asking.push(seed);
                continue;
            }
            if !fresh {
                self.resume_ui.asking.push(seed);
                self.resume_ui.in_flight.insert(id.clone());
            }
            let known = cached.conversations;
            if remote {
                // The device says which are held and gone every time, as a
                // local listing does; it asks its agent only when stale.
                let known = known
                    .iter()
                    .map(|it| (it.id.clone(), it.directory.clone()))
                    .collect();
                let (known_held, known_missing) = (cached.held, cached.missing);
                tasks.push(cosmic::task::future(async move {
                    let answer = tokio::task::spawn_blocking(move || {
                        history::remote::agent(account, home, !fresh, known)
                    })
                    .await
                    .unwrap_or_else(|error| {
                        tracing::warn!(%error, "asking the device's agent stopped");
                        Err("The device's agents weren't asked for their chats. Open \
                             Resume again."
                            .to_owned())
                    });
                    let listened = match answer {
                        Ok(agent) => Listened {
                            account: id,
                            listed: agent.listed,
                            held: agent.held.into_iter().collect(),
                            missing: agent.missing,
                            unreached: None,
                        },
                        // The device could not be asked: what it listed
                        // before stays listed, and the reader is told why
                        // it may be out of date.
                        Err(error) => Listened {
                            account: id,
                            listed: None,
                            held: (*known_held).clone(),
                            missing: known_missing.to_vec(),
                            unreached: Some(error),
                        },
                    };
                    Message::ResumeConversation(Action::Listed(Box::new(listened)))
                }));
                continue;
            }
            tasks.push(cosmic::task::future(async move {
                let listed = if fresh {
                    None
                } else {
                    // The login shell's, once read, as the account check uses.
                    let search_path = crate::account::probe::search_path().await;
                    Some(
                        crate::account::probe::conversations::list(
                            &account,
                            search_path.as_deref(),
                        )
                        .await,
                    )
                };
                let listing = match &listed {
                    Some(Ok(Some(listed))) => listed
                        .iter()
                        .map(|it| (it.id.clone(), it.directory.clone()))
                        .collect(),
                    Some(Ok(None)) => Vec::new(),
                    _ => known
                        .iter()
                        .map(|it| (it.id.clone(), it.directory.clone()))
                        .collect::<Vec<_>>(),
                };
                let (held, missing) = tokio::task::spawn_blocking(move || {
                    let held = home.map_or_else(HashSet::new, |root| {
                        crate::account::probe::conversations::held(
                            provider,
                            &root,
                            listing.iter().map(|(id, _)| id.as_str()),
                        )
                    });
                    let missing = history::missing_directories(
                        listing.iter().map(|(_, directory)| directory.as_path()),
                        &mut HashSet::new(),
                    );
                    (held, missing)
                })
                .await
                .unwrap_or_default();
                Message::ResumeConversation(Action::Listed(Box::new(Listened {
                    account: id,
                    listed,
                    held,
                    missing,
                    unreached: None,
                })))
            }));
        }
        Task::batch(tasks)
    }

    /// Keeps what an agent answered, and lists it if the picker shows that
    /// agent's conversations now, whichever opening asked.
    fn resume_listed(&mut self, listened: Listened) -> Task<Message> {
        let Listened {
            account,
            listed,
            held,
            missing,
            unreached,
        } = listened;
        let state = &mut self.resume_ui;
        if listed.is_some() || unreached.is_some() {
            state.in_flight.remove(&account);
        }
        let seed = state
            .seed_homes
            .iter()
            .position(|(seeded, _)| seeded.id() == account);
        let listing = state.listings.entry(account).or_default();
        match listed {
            Some(Ok(listed)) => {
                listing.at = Some(std::time::Instant::now());
                listing.conversations = listed.unwrap_or_default().into();
                listing.error = None;
            }
            // What it listed before stays listed, said to be out of date.
            Some(Err(error)) => {
                listing.at = Some(std::time::Instant::now());
                listing.error = Some(error);
            }
            None => {}
        }
        listing.held = Arc::new(held);
        listing.missing = missing.into();
        listing.unreached = unreached;
        let listing = listing.clone();
        let Some(seed) = seed.filter(|_| state.open) else {
            return Task::none();
        };
        state.asking.retain(|asking| *asking != seed);
        state.keep_highlight();
        let selected = state.selection_to_keep();
        self.apply_listing(seed, &listing);
        if self.resume_rows_changed(selected) {
            self.reveal_resume_selection()
        } else {
            Task::none()
        }
    }

    /// Lists what the agent of seed `seed` listed in place of what it
    /// listed before: a conversation cagents saved learns its name, last
    /// activity and whether something holds it, and every other becomes a
    /// row of its own, keeping its place in the list when it was one.
    fn apply_listing(&mut self, seed: usize, listing: &Listing) {
        let Some(provider) = self
            .resume_ui
            .seeds
            .get(seed)
            .map(|seed| seed.launch.provider)
        else {
            return;
        };
        let home = self.resume_ui.seed_homes[seed].1.clone();
        let account = self.resume_ui.seed_accounts[seed].clone();
        let mut cards = HashMap::new();
        self.resume_ui.rows.retain(|row| match &row.source {
            Source::Listed { seed: listed, id } if *listed == seed => {
                cards.insert(id.clone(), row.card);
                false
            }
            _ => true,
        });
        let saved = self
            .resume_ui
            .rows
            .iter()
            .enumerate()
            .filter_map(|(index, row)| Some((row.identity.clone()?, index)))
            .collect::<HashMap<_, _>>();
        let mut rows = Vec::new();
        for listed in listing.conversations.iter() {
            let key = (provider, Some(listed.id.clone()), home.clone());
            let held = listing.held.contains(&listed.id);
            if let Some(&index) = saved.get(&key) {
                let shown = listed.title.as_deref().map(|title| {
                    self.resume_shown_title(self.resume_ui.rows[index].card, title)
                        .to_owned()
                });
                let row = &mut self.resume_ui.rows[index];
                if let (Some(title), Some(shown)) = (listed.title.as_ref(), shown) {
                    if let Source::Saved(entry) = &mut row.source {
                        entry.title.clone_from(title);
                    }
                    row.title = shown;
                }
                if let Some(name) = self.unnamed_row_name(&self.resume_ui.rows[index]) {
                    self.resume_ui.rows[index].title = name;
                }
                let row = &mut self.resume_ui.rows[index];
                row.updated_at_unix_ms = row
                    .updated_at_unix_ms
                    .max(listed.updated_at_unix_ms.unwrap_or(0));
                row.held = held;
                row.index();
                continue;
            }
            if self.resume_ui.hidden.as_ref() == Some(&key) {
                continue;
            }
            let card = cards.get(&listed.id).copied().unwrap_or_else(CardId::new);
            let place = self.resume_place(&listed.directory, None);
            let mut row = Row::listed(card, seed, listed, provider, account.clone(), place);
            if let Some(name) = self.unnamed_row_name(&row)
                && name != row.title
            {
                row.title = name;
                row.index();
            }
            row.held = held;
            row.open = self.open_in_terminal(&key, &row.directory);
            rows.push(row);
        }
        let state = &mut self.resume_ui;
        state.missing.extend(listing.missing.iter().cloned());
        let has_listed = !cards.is_empty() || !rows.is_empty() || !state.listed_rows.is_empty();
        state.rows.extend(rows);
        if has_listed {
            state.listed_rows_dirty = true;
        }
        state.invalidate_row_caches();
    }

    /// Orders and filters the rows again, restoring a choice made before the
    /// change. Returns whether a choice carried from the window's last process
    /// was just listed.
    fn resume_rows_changed(&mut self, selected: Option<Selection>) -> bool {
        self.resume_rows_changed_sorted(selected, true)
    }

    fn resume_rows_changed_sorted(&mut self, selected: Option<Selection>, sort_rows: bool) -> bool {
        let state = &mut self.resume_ui;
        let highlighted = state.selected_index();
        let was_returning = state.returning.is_some();
        let selected = selected.or_else(|| state.returned_choice());
        if sort_rows {
            #[cfg(test)]
            RESUME_FULL_SORTS.with(|count| count.set(count.get() + 1));
            // Stable, so rows already listed keep their order among equals.
            state
                .rows
                .sort_by_key(|row| std::cmp::Reverse(row.updated_at_unix_ms));
            if !state.listed_rows.is_empty() {
                state.listed_rows_dirty = true;
            }
            state.invalidate_row_caches();
            state.mark_rows_sorted();
        }
        let chosen = selected
            .as_ref()
            .and_then(|selection| selection.position(state.rows.iter()));
        let compiled = state.sync_compiled_query().is_some();
        let (visible, visible_fits, counts) = resume_matches_cached(
            &state.rows,
            state.rows_revision,
            &state.query,
            compiled
                .then(|| state.compiled_query.as_ref().map(|(_, query)| query))
                .flatten(),
            &state.listening,
            state.scope.as_ref(),
            &mut state.within_cache,
            &mut state.search_cache,
            chosen,
        );
        state.visible = visible;
        state.visible_fits = visible_fits;
        state.counts = counts;
        state.empty_visible_snapshot = state
            .query
            .trim()
            .is_empty()
            .then(|| state.current_empty_visible_snapshot());
        state.selected = selected.and_then(|selection| {
            selection.position(state.visible.iter().map(|&index| &state.rows[index]))
        });
        let returned = was_returning && state.selected.is_some();
        if state.selected.is_some() || !state.still_listing() {
            state.returning = None;
        }
        if !state.query.trim().is_empty()
            && let (Some(highlighted), Some(now)) = (highlighted, state.selected)
        {
            // The row stays where it is as well, and the others rank around
            // it, so matches found later neither scroll it out of view nor
            // move under the pointer.
            let row = state.visible.remove(now);
            let at = highlighted.min(state.visible.len());
            state.visible.insert(at, row);
            if state.visible_fits.len() == state.visible.len() {
                let fit = state.visible_fits.remove(now);
                state.visible_fits.insert(at, fit);
            }
            state.selected = Some(at);
        }
        state.note_top();
        returned
    }

    /// The agents being asked for their conversations, named for the header.
    fn resume_asking(&self) -> Option<String> {
        let state = &self.resume_ui;
        let mut names = Vec::new();
        for &seed in &state.asking {
            let name = state.seeds.get(seed)?.launch.provider.label();
            if !names.contains(&name) {
                names.push(name);
            }
        }
        (!names.is_empty()).then(|| names.join(" and "))
    }

    /// Why an agent's conversations are not listed, or not up to date.
    fn resume_unlisted(&self) -> Vec<String> {
        let state = &self.resume_ui;
        state
            .seed_homes
            .iter()
            .filter_map(|(account, _)| {
                let listing = state.listings.get(&account.id())?;
                if let Some(unreached) = &listing.unreached {
                    return Some(unreached.clone());
                }
                let agent = account.provider.label();
                Some(match listing.error? {
                    Unlisted::SignedOut => {
                        format!("Sign in to {agent} to list its chats here.")
                    }
                    Unlisted::Failed if listing.conversations.is_empty() => {
                        format!("{agent} did not list its chats. Open this again to retry.")
                    }
                    Unlisted::Failed => format!(
                        "{agent} did not list its chats, so these are the ones it listed before."
                    ),
                })
            })
            // Said only of a search.
            .chain(
                state
                    .listening
                    .unheard()
                    .filter(|_| !state.query.trim().is_empty()),
            )
            .fold(Vec::new(), |mut lines, line| {
                // An unreachable device is said once, not once per agent,
                // nor again beside the listing's own failure.
                if !lines.contains(&line)
                    && !state
                        .error
                        .as_ref()
                        .is_some_and(|error| error.contains(&line))
                {
                    lines.push(line);
                }
                lines
            })
    }

    /// Lists the rows the query and scope admit, from the first.
    fn refilter_resume(&mut self) {
        let state = &mut self.resume_ui;
        state.results.reset();
        state.selected = None;
        state.returning = None;
        let compiled = state.sync_compiled_query().is_some();
        let (visible, visible_fits, counts) = resume_matches_cached(
            &state.rows,
            state.rows_revision,
            &state.query,
            compiled
                .then(|| state.compiled_query.as_ref().map(|(_, query)| query))
                .flatten(),
            &state.listening,
            state.scope.as_ref(),
            &mut state.within_cache,
            &mut state.search_cache,
            None,
        );
        state.visible = visible;
        state.visible_fits = visible_fits;
        state.counts = counts;
        state.empty_visible_snapshot = state
            .query
            .trim()
            .is_empty()
            .then(|| state.current_empty_visible_snapshot());
        state.note_top();
    }

    /// The conversations this window's open terminals hold, which choosing
    /// one of their rows goes to, each with the directory it runs in.
    fn conversations_in_terminals(&self) -> HashSet<(Identity, PathBuf)> {
        self.durable
            .cards
            .iter()
            .filter(|card| self.holds_conversation(card))
            .filter_map(|card| {
                let CardKind::Terminal(terminal) = &card.kind else {
                    return None;
                };
                let launch = chat_ui::conversion(terminal).ok()?.launch;
                let id = launch.session_id.as_deref()?;
                Some((
                    identity(launch.provider, Some(id), &launch.recipe),
                    launch.recipe.working_directory,
                ))
            })
            .collect()
    }

    /// Whether a terminal of this window held `conversation` in `directory`
    /// when the listing began.
    fn open_in_terminal(&self, conversation: &Identity, directory: &Path) -> bool {
        let terminals = &self.resume_ui.in_terminals;
        !terminals.is_empty()
            && terminals.contains(&(conversation.clone(), directory.to_path_buf()))
    }

    /// Notes that the closed conversation of `session` has stopped, so that
    /// what it did until now isn't taken for another program at work.
    pub(super) fn note_conversation_stopped(&mut self, session: &chat::Session) {
        let launch = &session.launch;
        let (Some(id), Some(now)) = (launch.session_id.as_deref(), chat::now_ms()) else {
            return;
        };
        let now = i64::try_from(now).unwrap_or(i64::MAX);
        let stopped = &mut self.resume_ui.stopped;
        stopped.retain(|_, at| now - *at < RECENT_MS);
        stopped.insert(identity(launch.provider, Some(id), &launch.recipe), now);
    }

    #[cfg(test)]
    pub(super) fn knows_conversation_stopped(&self, session: &chat::Session) -> bool {
        let launch = &session.launch;
        let identity = identity(
            launch.provider,
            launch.session_id.as_deref(),
            &launch.recipe,
        );
        self.resume_ui.stopped.contains_key(&identity)
    }

    /// Whether what `row` last did was done by this window's own chat, which
    /// has stopped or which resuming it waits for.
    fn last_ran_here(&self, row: &Row) -> bool {
        let Source::Saved(entry) = &row.source else {
            return false;
        };
        let stopped = row
            .identity
            .as_ref()
            .and_then(|identity| self.resume_ui.stopped.get(identity));
        stopped.is_some_and(|stopped| row.written_at_unix_ms <= Some(*stopped))
            || self.has_background_close(&entry.session)
    }

    /// Whether `entry` is open where this window can't go to it, so that
    /// resuming it here is refused.
    fn open_outside_window(&self, entry: &SavedConversation) -> bool {
        entry.open
            && self
                .existing_conversation_card(&entry.session, None)
                .is_none()
            && self.refused_close_of(&entry.session).is_none()
            && !self.pending_here(entry)
            // Its own closed pane, kept out of sight while it goes, is not
            // the conversation open elsewhere.
            && !self.returned_close_is_hidden(entry.card)
    }

    /// Whether this window has a pane for `entry` that awaits its admission.
    fn pending_here(&self, entry: &SavedConversation) -> bool {
        self.chat_awaiting_admission(entry.card)
            && matches!(self.card_state(entry.card).map(|card| &card.kind),
                Some(CardKind::Chat(session)) if session == &entry.session)
    }

    /// The open pane, other than `except`, that already holds the
    /// conversation of `session`.
    pub(super) fn existing_conversation_card(
        &self,
        session: &chat::Session,
        except: Option<CardId>,
    ) -> Option<CardId> {
        self.existing_conversation_card_where(session, |card| Some(card.id) != except)
    }

    pub(super) fn existing_conversation_card_where(
        &self,
        session: &chat::Session,
        accepts: impl Fn(&CardState) -> bool,
    ) -> Option<CardId> {
        // Two chats their agent hasn't named yet, on the same account and in
        // the same folder, are not one conversation.
        let same = |current: &chat::Session| {
            same_conversation(current, session)
                && (session.launch.session_id.is_some() || current.id == session.id)
        };
        self.durable
            .cards
            .iter()
            .find(|card| {
                accepts(card)
                    && self.holds_conversation(card)
                    && match &card.kind {
                        CardKind::Chat(current) => same(current),
                        CardKind::Terminal(terminal) => {
                            chat_ui::conversion(terminal).is_ok_and(|current| same(&current))
                        }
                        _ => false,
                    }
            })
            .map(|card| card.id)
    }

    /// Whether `card` is an open pane that holds the conversation it names,
    /// rather than one that waits for it, goes, or could only start it again.
    fn holds_conversation(&self, card: &CardState) -> bool {
        card.existence.is_open()
            && !self.chat_awaiting_admission(card.id)
            // A closed pane a shared view put back, kept out of sight until
            // it goes, holds nothing to go to.
            && !self.returned_close_is_hidden(card.id)
            && !(matches!(card.kind, CardKind::Terminal(_)) && self.only_relaunches(card.id))
    }

    /// The other open pane that holds the conversation `card` holds, or which
    /// its ended agent ran, with that conversation.
    pub(super) fn conversation_open_elsewhere(
        &self,
        card: &CardState,
    ) -> Option<(CardId, chat::Session)> {
        let session = match &card.kind {
            CardKind::Chat(session) => session.clone(),
            CardKind::Terminal(terminal) if terminal_ended(terminal) => {
                chat_ui::conversion(terminal).ok()?
            }
            _ => return None,
        };
        session.launch.session_id.as_ref()?;
        let open = self.existing_conversation_card(&session, Some(card.id))?;
        Some((open, session))
    }

    /// The other open pane on the conversation that relaunching the ended
    /// terminal `card` would resume. Resumed as well, the conversation would
    /// have two agents writing it.
    pub(super) fn relaunch_already_open(&self, card: CardId) -> Option<(CardId, chat::Session)> {
        let terminal = self.ended_terminal(card)?;
        if !matches!(
            super::terminal_relaunch_plan(terminal),
            Ok(super::Relaunch::Resume)
        ) {
            return None;
        }
        self.conversation_open_elsewhere(self.card_state(card)?)
    }

    /// Whether `card` is a terminal whose agent has ended and left nothing
    /// running: it can start its conversation again but no longer holds it.
    fn only_relaunches(&self, card: CardId) -> bool {
        self.ended_terminal(card).is_some_and(|terminal| {
            !self.chat_has_parked_runtime(card)
                && !chat_ui::conversion(terminal).is_ok_and(|session| session.owns_codex_listener())
        })
    }

    /// The open terminal that ran the conversation of `entry` until its agent
    /// ended, `entry`'s own card first. Reopened in chat, the conversation
    /// takes that terminal's place: left open, the terminal could start a
    /// second agent on it.
    fn ended_terminal_of(&self, entry: &SavedConversation) -> Option<CardId> {
        entry.session.launch.session_id.as_ref()?;
        let ran = |card: &&CardState| {
            card.existence.is_open()
                && !self.shared_views.quarantined.contains(&card.id)
                && self.only_relaunches(card.id)
                && matches!(&card.kind, CardKind::Terminal(terminal)
                    if chat_ui::conversion(terminal)
                        .is_ok_and(|current| same_conversation(&current, &entry.session)))
        };
        self.card_state(entry.card)
            .filter(ran)
            .or_else(|| self.durable.cards.iter().find(ran))
            .map(|card| card.id)
    }

    /// Continues in chat the conversation the agent of the terminal `card`
    /// ran before it ended, the way Resume conversation reopens it.
    pub(super) fn continue_ended_terminal(
        &mut self,
        card: CardId,
        session: chat::Session,
    ) -> Task<Message> {
        let Some(title) = self.card_state(card).map(|state| state.title.clone()) else {
            return Task::none();
        };
        self.resume_saved_conversation(SavedConversation {
            card,
            title,
            session,
            open: false,
            updated_at_unix_ms: 0,
        })
    }

    fn direct_queue_release(&self, origin: CardId) -> Option<DirectQueueRelease> {
        let proof = self
            .durable
            .kept_chat_drafts
            .get(&origin)?
            .confirmed_waiting
            .as_ref()?;
        DirectQueueRelease::from_escrow(origin, proof)
    }

    fn release_saved_direct_queue(
        &self,
        recipient: CardId,
        release: Option<DirectQueueRelease>,
    ) -> Task<Message> {
        let Some(release) = release.filter(|release| {
            self.durable
                .returned_chat_queues
                .get(&release.origin)
                .and_then(|queues| queues.get(&release.key))
                .is_some_and(|destination| destination.is_none() || *destination == Some(recipient))
        }) else {
            return Task::none();
        };
        self.release_completed_queue_after_save(
            recipient,
            release.origin,
            release.source,
            release.key,
            release.ids,
        )
    }

    pub(super) fn kept_chat_entry(&self, card: CardId) -> Option<SavedConversation> {
        let draft = self
            .durable
            .kept_chat_drafts
            .get(&card)
            .or_else(|| self.carried.aside_kept_draft(card))?;
        if !draft.holds_unsent_work()
            || unix_millis().saturating_sub(draft.closed_at_unix_ms)
                > crate::model::KeptChatDraft::RETENTION_MS
        {
            return None;
        }
        let state = self
            .card_state(card)
            .or_else(|| self.carried.aside_kept_card(card))
            .filter(|state| !state.existence.is_open())?;
        let CardKind::Chat(session) = &state.kind else {
            return None;
        };
        Some(SavedConversation {
            card,
            title: state.title.clone(),
            session: session.clone(),
            open: false,
            updated_at_unix_ms: draft.closed_at_unix_ms,
        })
    }

    /// The saved card's confirmed removal survives disconnects and restarts.
    /// A chat parked in a terminal keeps a separate archive, so look up the
    /// terminal's exact saved identity as well as the archive itself.
    pub(super) fn kept_chat_lost_checkout(&self, entry: &SavedConversation) -> bool {
        if self.directory_gone(&entry.session.launch.recipe.working_directory) {
            return true;
        }
        if !crate::device::is_remote() {
            return false;
        }
        let removed = |card: &CardState| {
            matches!(&card.existence, Existence::Closed { tombstone }
                if tombstone.reason.as_deref() == Some(project_ui::WORKTREE_REMOVED))
        };
        self.card_state(entry.card).is_some_and(removed)
            || self
                .durable
                .kept_chat_drafts
                .get(&entry.card)
                .and_then(|draft| draft.returned_terminal)
                .is_some_and(|terminal| {
                    self.durable.cards.iter().any(|card| {
                        matches!(&card.kind, CardKind::Terminal(saved) if saved.id == terminal)
                            && removed(card)
                    })
                })
    }

    /// Reopen pending work whose old pane no longer has a live workspace.
    /// An absent checkout can only give back an inert draft in the checkout
    /// the user chose, so its old conversation and launch stay in history.
    pub(super) fn reopen_kept_chat(&mut self, entry: SavedConversation) -> Task<Message> {
        if let Some(task) = self.resume_while_workspace_held(&entry) {
            return task;
        }
        if self.kept_chat_lost_checkout(&entry) {
            return self.recover_kept_chat_in_active_workspace(entry);
        }
        if !entry.session.is_unstarted() || self.has_background_close(&entry.session) {
            return self.resume_saved_conversation(entry);
        }
        if let Some(home @ channel_ui::ClosedCardHome::Pending(_)) =
            self.closed_card_home(entry.card)
        {
            return self
                .defer_channel_reopen(home, channel_ui::Reopen::Pane(entry.card))
                .unwrap_or_else(Task::none);
        }
        let mut session = entry.session.clone();
        session.id = TerminalId::new();
        self.place_resumed_conversation(entry, session, None, false)
            .1
    }

    fn recover_kept_chat_in_active_workspace(&mut self, entry: SavedConversation) -> Task<Message> {
        let device = crate::device::selected().cloned();
        let Some(destination) = self
            .active_workspace
            .clone()
            .filter(|path| device.is_some() || path.is_dir())
        else {
            if self.resume_ui.open {
                self.resume_error(
                    "This chat’s folder is gone. Open a project first, then open the chat again.",
                );
                return Task::none();
            }
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
                "The chat’s folder is gone. Open a channel, then use Reopen closed pane to recover its unsent work there.",
            ));
            return Task::none();
        };
        if self.refuse_in_deleting_worktree(&destination) {
            return Task::none();
        }
        let Some(device) = device else {
            return self.move_kept_draft_to_workspace(entry, destination);
        };
        if self.refuse_busy_resume() {
            return Task::none();
        }

        self.resume_ui.attempts = self.resume_ui.attempts.wrapping_add(1);
        let attempt = self.resume_ui.attempts;
        self.resume_ui.loading = true;
        self.resume_ui.kept_draft_recovery = Some(KeptDraftRecovery {
            attempt,
            entry,
            destination: destination.clone(),
            view_generation: self.workspace_view_generation,
            registry: self.workspace_model.identity,
            device,
        });
        cosmic::task::future(async move {
            use crate::device_service::{self, Operation, Reply};
            let reply = tokio::task::spawn_blocking(move || {
                device_service::request_read(Operation::ProjectNavigation {
                    repository: destination,
                    kind: crate::model::ProjectKind::Folder,
                })
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|reply| reply.map_err(|error| error.to_string()));
            let result = reply.and_then(|reply| match reply {
                Reply::ProjectNavigation(navigation) => navigation
                    .worktrees
                    .into_iter()
                    .next()
                    .map(|row| row.path)
                    .ok_or_else(|| {
                        tracing::warn!(
                            "device project navigation reply contained no worktrees for kept draft recovery"
                        );
                        "Couldn't find that project folder on the other computer. Try again."
                            .to_owned()
                    }),
                other => {
                    tracing::warn!(
                        reply = other.kind_name(),
                        "unexpected device reply for kept draft directory"
                    );
                    Err(
                        "Couldn't read the project folder from the other computer. Try again, or update cagents if the two computers run different versions."
                            .to_owned(),
                    )
                }
            });
            Message::ResumeConversation(Action::KeptDraftDirectory(attempt, result))
        })
    }

    fn finish_kept_draft_recovery(
        &mut self,
        attempt: u64,
        result: Result<PathBuf, String>,
    ) -> Task<Message> {
        let Some(recovery) = self
            .resume_ui
            .kept_draft_recovery
            .take_if(|recovery| recovery.attempt == attempt)
        else {
            return Task::none();
        };
        self.resume_ui.loading = false;
        if self.refuse_workspace_write() {
            return Task::none();
        }
        if self.workspace_view_generation != recovery.view_generation
            || self.active_workspace.as_ref() != Some(&recovery.destination)
            || self.workspace_model.identity != recovery.registry
            || crate::device::selected() != Some(&recovery.device)
        {
            self.resume_error("Your projects changed meanwhile. Try reopening the draft again.");
            return Task::none();
        }
        match result {
            Ok(path) if path == recovery.destination => {}
            Ok(_) => {
                self.resume_error("The project is now in a different folder on that computer.");
                return Task::none();
            }
            Err(error) => {
                self.resume_error(&format!(
                    "Couldn't open the project on that computer. {error}"
                ));
                return Task::none();
            }
        }
        let Some(entry) = self.kept_chat_entry(recovery.entry.card).filter(|entry| {
            entry.updated_at_unix_ms == recovery.entry.updated_at_unix_ms
                && entry.session == recovery.entry.session
        }) else {
            return Task::none();
        };
        if self.refuse_in_deleting_worktree(&recovery.destination) {
            return Task::none();
        }
        self.move_kept_draft_to_workspace(entry, recovery.destination)
    }

    fn move_kept_draft_to_workspace(
        &mut self,
        entry: SavedConversation,
        destination: PathBuf,
    ) -> Task<Message> {
        if let Some(reason) = self.missing_checkout_reason(&destination) {
            self.resume_error(reason);
            return Task::none();
        }
        let session = match self.new_draft_session(entry.session.launch.provider, destination) {
            Ok(session) => session,
            Err(error) => {
                self.resume_error(&error);
                return Task::none();
            }
        };
        let release = self.direct_queue_release(entry.card);
        if !self.reclaim_kept_draft(entry.card) {
            return Task::none();
        }
        self.close_resume();
        self.recently_closed
            .retain(|(card, _)| card.id != entry.card);
        self.restore_reopened_queue_to_unstarted_draft(entry.card, entry.session.id);
        let (card, insert) =
            self.insert_resumed_chat_card(session, None, None, Some(entry.card), None, false);
        Task::batch([insert, self.release_saved_direct_queue(card, release)])
    }

    fn recoverable_queued_draft(&self, entry: &SavedConversation) -> Option<&ConfirmedQueueSource> {
        let draft = self.durable.kept_chat_drafts.get(&entry.card)?;
        self.kept_queue_to_return(entry.card, draft)
            .filter(|proof| proof.source == entry.session)
    }

    /// Whether what the closed chat `entry` kept has to be settled before it
    /// opens: an agent not known to have stopped may still send what waited,
    /// and a stopped one's queue may have gone back in another window.
    pub(super) fn unsent_unsettled(&self, entry: &SavedConversation) -> bool {
        self.recoverable_queued_draft(entry).is_some() || self.has_background_close(&entry.session)
    }

    pub(super) fn refuse_busy_resume(&mut self) -> bool {
        // A Codex being ended for chat opens its conversation next, and has
        // ended for nothing if another is opening by then.
        if !self.resume_ui.loading && !self.chat_ui.awaits_ended_codex() {
            return false;
        }
        self.resume_ui.error = Some(ALREADY_OPENING.into());
        // Beside the picker too, which the first request can close before its
        // error is drawn.
        self.report_wait(
            Wait::Resume,
            TransientNotice::error(Raised::Asked, ALREADY_OPENING),
        );
        true
    }

    pub(super) fn resume_saved_conversation(&mut self, entry: SavedConversation) -> Task<Message> {
        self.resume_saved_conversation_with_intent(entry, false)
    }

    fn resume_saved_conversation_with_intent(
        &mut self,
        entry: SavedConversation,
        read_history: bool,
    ) -> Task<Message> {
        let read_history = read_history || self.reads_history_only(&entry.session.launch);
        if self.refuse_busy_resume() {
            return Task::none();
        }
        if let Some(task) = self.resume_while_workspace_held(&entry) {
            return task;
        }
        if let Some(key) = self
            .recoverable_queued_draft(&entry)
            .and_then(ConfirmedQueueSource::receipt_key)
            && let Some(store) = self.session.as_ref().map(SessionRuntime::operation_store)
        {
            self.resume_ui.attempts = self.resume_ui.attempts.wrapping_add(1);
            let attempt = self.resume_ui.attempts;
            self.resume_ui.queued_draft_check = Some(attempt);
            self.resume_ui.error = None;
            self.resume_ui.loading = true;
            let origin = entry.card;
            let release = self.direct_queue_release(origin);
            return cosmic::task::future(async move {
                let returned = tokio::task::spawn_blocking(move || {
                    let returned = matches!(store.has_returned_chat_queue(origin, key), Ok(true));
                    if returned && let Some(release) = release.filter(|release| release.key == key)
                    {
                        release.release();
                    }
                    returned
                })
                .await
                .unwrap_or_default();
                Message::ResumeConversation(Action::QueuedDraftChecked(
                    attempt,
                    Box::new(entry),
                    returned.then_some(key),
                    read_history,
                ))
            });
        }
        self.resume_saved_conversation_checked(entry, read_history)
    }

    fn resume_saved_conversation_checked(
        &mut self,
        mut entry: SavedConversation,
        read_history: bool,
    ) -> Task<Message> {
        let read_history = read_history || self.reads_history_only(&entry.session.launch);
        if let Some(task) = self.resume_while_workspace_held(&entry) {
            return task;
        }
        self.resume_ui.error = None;
        if self.recoverable_queued_draft(&entry).is_some() {
            if self.kept_chat_lost_checkout(&entry) {
                return self.recover_kept_chat_in_active_workspace(entry);
            }
            // Explicitly choosing the closed queue can recover its text even
            // while a different physical account holds that conversation ID.
            let mut draft = entry.session.clone();
            let Some(recipe) = crate::model::agent_recovery::fresh_recipe(&draft.launch.recipe)
            else {
                self.resume_error(
                    "The recovered queue's original launch options could not be kept safely.",
                );
                return Task::none();
            };
            draft.reset_owned_codex_listener();
            draft.id = TerminalId::new();
            draft.launch.recipe = recipe;
            draft.launch.session_id = None;
            draft.launch.draft_model = None;
            draft.proof = None;
            draft.terminal = None;
            draft.native_continuity = chat::NativeContinuity::ReconnectOnly;
            return self.place_resumed_conversation(entry, draft, None, false).1;
        }
        // A normal resume returns to the provider that refused to stop.
        // History reads the selected account independently of that actor.
        if !read_history && let Some(refused) = self.refused_close_of(&entry.session) {
            return self.reopen_refused_close(refused);
        }
        let recover_draft = !read_history
            && self
                .kept_chat_entry(entry.card)
                .is_some_and(|kept| kept.session.id == entry.session.id);
        // Includes a pane still being reopened for this conversation. A
        // detached reader cannot take custody of an explicitly reopened draft.
        if let Some(card) = self.conversation_holder(&entry.session, recover_draft) {
            return self.reveal_resume_card(card, &entry.session);
        }
        let local_pending = self.pending_here(&entry);
        // Its own closed pane, kept out of sight while it goes, is not the
        // conversation open elsewhere.
        let returned = self.returned_close_is_hidden(entry.card);
        if entry.open && !local_pending && !returned {
            self.resume_error("This chat is open outside this window. Return to its original window before resuming.");
            return Task::none();
        }
        if let Some(task) = self.defer_retiring_conversation(&entry, read_history) {
            return task;
        }
        // One whose stop couldn't be sent yet keeps running instead, and
        // reopens as that.
        if !read_history && let Some(kept) = self.keep_running_to_reopen(&entry.session) {
            let reopened = self.resume_saved_conversation_checked(entry, read_history);
            return Task::batch([kept, reopened]);
        }
        // A conversation still stopping after its pane closed reopens on a
        // pane put in place now, which attaches once it has stopped rather
        // than beside the provider being ended.
        if let Some(task) = self.reopen_while_closing(&entry, read_history) {
            return task;
        }
        if !read_history && let Some(running) = self.agent_left_without_pane(&entry.session) {
            let fallback = entry.clone();
            let (card, task) = self.place_resumed_conversation(entry, running, None, false);
            if let Some(card) = card {
                self.arm_agent_attach_fallback(card, fallback);
            }
            return task;
        }
        if read_history {
            let reader = history_reader(entry.session.clone());
            return self.place_resumed_conversation(entry, reader, None, true).1;
        }
        if self.directory_gone(&entry.session.launch.recipe.working_directory) {
            if self.kept_chat_entry(entry.card).is_some() && !self.is_discarded(entry.card) {
                return self.recover_kept_chat_in_active_workspace(entry);
            }
            self.resume_error(&missing_directory(&entry.session));
            return Task::none();
        }
        // When Resume chat opens a conversation that an ended terminal still
        // holds on the strip, take that terminal's recipe rather than a fresh
        // window seed so window-only settings do not override the terminal's.
        if entry.session.terminal.is_none()
            && entry.session.proof.is_none()
            && !entry.session.native_continuity.retains_provider()
            && let Some(terminal_card) = self.ended_terminal_of(&entry)
            && let Some(CardKind::Terminal(terminal)) =
                self.card_state(terminal_card).map(|state| &state.kind)
            && let Ok(converted) = chat_ui::conversion(terminal)
        {
            entry.session.launch = converted.launch;
            entry.session.terminal = converted.terminal;
        }
        let session = &entry.session;
        let prepare = session.native_continuity.retains_provider()
            || chat::is_unstarted_resume_successor(session);
        let direct_history = !prepare
            && self.session.is_some()
            && session.proof.is_some()
            && session.terminal.is_none();
        if prepare || direct_history {
            return self.reopen_before_preparation(entry, direct_history);
        }
        let session = unprepared_resume(entry.session.clone());
        self.place_resumed_conversation(entry, session, None, false)
            .1
    }

    /// The conversation of `session` as an open agent still runs it, where the
    /// agent's own pane was closed without stopping it, as a pane that couldn't
    /// confirm its agent's session is. No view gives such an agent a pane
    /// again, and a second process on its conversation is refused, so
    /// resuming goes to the one that runs.
    pub(super) fn agent_left_without_pane(&self, session: &chat::Session) -> Option<chat::Session> {
        use crate::agent_execution::{HostedSession, Origin};
        session.launch.session_id.as_ref()?;
        self.workspace_model.agents.iter().find_map(|agent| {
            let Some(HostedSession::Chat(running)) = &agent.session else {
                return None;
            };
            (!agent.closed
                && agent.console.is_none()
                && !matches!(agent.origin, Origin::Automation { .. })
                && self
                    .shared_views
                    .closed
                    .contains(&CardId::from_uuid(agent.id.as_uuid()))
                && running
                    .proof
                    .as_ref()
                    .is_some_and(crate::model::HostSessionProof::is_complete)
                && same_conversation(running, session))
            .then(|| running.clone())
        })
    }

    /// Falls back to resuming `fallback` the ordinary way after an attach to
    /// an open agent whose unconfirmed pane was closed finds that the same
    /// background service no longer hosts that chat.
    ///
    /// Places the ordinary resume pane in `card`'s channel or worktree first
    /// so its channel is never emptied, without navigating away or stealing
    /// focus when the user has moved elsewhere. Returns unsent work to
    /// `fallback.card` before any unsaved `Reopening` or read-only reader so
    /// disk snapshots remain lossless, then retires the unattached `card`
    /// without stopping any daemon session. Returns `None` if `card` cannot
    /// be replaced cleanly, leaving ordinary refusal handling to report the
    /// failure on `card`.
    pub(super) fn fallback_missing_agent_attach(
        &mut self,
        card: CardId,
        fallback: SavedConversation,
    ) -> Option<Task<Message>> {
        // The page of its saved conversation, shown while the attach was under
        // way, isn't a connection to it.
        let shows_page = match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) if runtime.never_attached() => true,
            Some(CardRuntime::Chat(_)) => return None,
            _ => false,
        };
        if !self.card_state(card).is_some_and(|state| {
            state.existence.is_open() && matches!(state.kind, CardKind::Chat(_))
        }) || self.workspace.pending_close().is_some()
            || self.pane_transfer_pending(card)
            || self.shared_views.quarantined.contains(&card)
        {
            return None;
        }
        let read_history = self.reads_history_only(&fallback.session.launch);
        if !read_history && self.directory_gone(&fallback.session.launch.recipe.working_directory) {
            return None;
        }
        if !self.try_prepare_shared_removal_quietly(card) {
            return None;
        }
        if shows_page {
            // What was written on it, and what waits there, goes along. The
            // conversation stays the same, so a draft that may have been sent
            // still says so.
            self.stash_unsent_chat(card);
            self.cards.remove(&card);
        }
        let on_strip = self.workspace.order().any(|id| id == card);
        let user_title = self.chrome_ui.user_titles.get(&card).cloned();
        let fallback_card = fallback.card;
        let title = fallback.title.clone();
        let prepare = !read_history
            && (fallback.session.native_continuity.retains_provider()
                || chat::is_unstarted_resume_successor(&fallback.session));
        let direct_history = !read_history
            && !prepare
            && self.session.is_some()
            && fallback.session.proof.is_some()
            && fallback.session.terminal.is_none();
        let (new_card, open_task) = if read_history {
            self.return_unsent_to_origin(card, fallback_card);
            let reader = history_reader(fallback.session);
            self.insert_chat_card_replacing(card, reader, user_title, None, None, true)
        } else if prepare || direct_history {
            self.return_unsent_to_origin(card, fallback_card);
            self.resume_ui.attempts = self.resume_ui.attempts.wrapping_add(1);
            let attempt = self.resume_ui.attempts;
            let session = fallback.session.clone();
            let reopening = Reopening {
                attempt,
                entry: fallback,
                stage: ReopenStage::Preparing,
                pending_reader: None,
                direct_history,
            };
            let (new_card, insert) = self.insert_chat_card_replacing(
                card,
                session,
                user_title,
                None,
                Some(reopening),
                false,
            );
            (
                new_card,
                Task::batch([insert, self.prepare_reopening(new_card)]),
            )
        } else {
            let session = unprepared_resume(fallback.session);
            let placed =
                self.insert_chat_card_replacing(card, session, user_title, Some(card), None, false);
            if self
                .durable
                .returned_chat_queues
                .contains_key(&fallback_card)
                && let Some(queues) = Arc::make_mut(&mut self.durable)
                    .returned_chat_queues
                    .get_mut(&fallback_card)
            {
                for recipient in queues.values_mut().filter(|target| **target == Some(card)) {
                    *recipient = Some(placed.0);
                }
            }
            placed
        };
        if self.apply_reported_title(new_card, title) {
            self.persist();
        }
        self.resolve_notice(NoticeKey::ChatAttach(card));
        let close_task = if on_strip {
            self.remove_chat_card(card, None).unwrap_or_else(Task::none)
        } else {
            self.retire_offstrip_card(card)
        };
        Some(Task::batch([open_task, close_task]))
    }

    /// The pane `card` where this window closed it, as it remembers it. One
    /// a shared view put back and keeps out of sight counts as closed.
    pub(super) fn closed_pane(&self, card: CardId) -> Option<&CardState> {
        match self.card_state(card) {
            Some(state) => {
                (!state.existence.is_open() || self.returned_close_is_hidden(card)).then_some(state)
            }
            None => self
                .recently_closed
                .iter()
                .rev()
                .map(|(state, _)| state)
                .find(|state| state.id == card)
                // An automation's run is taken out of the window and shown anew.
                .filter(|_| self.automation_for_card(card).is_none()),
        }
    }

    /// Whether this window closed `agent`'s chat and can reopen it. Cheap
    /// enough to ask of each row drawn. It is asked of agents a conversation
    /// started, so never of an automation's.
    pub(super) fn closed_agent_reopens(&self, agent: crate::model::AgentId) -> bool {
        self.closed_pane(CardId::from_uuid(agent.as_uuid()))
            .is_some_and(|closed| match &closed.kind {
                CardKind::Chat(session) if session.launch.session_id.is_some() => true,
                // One its agent never named has only what it didn't send.
                _ => closed_chat(closed).is_some_and(|entry| {
                    self.unsent_unsettled(&entry) || self.offers_unsent_work(&entry)
                }),
            })
    }

    /// Reveals another open pane that already holds the conversation of
    /// `closed`, when one exists.
    pub(super) fn reveal_closed_chat_elsewhere(
        &mut self,
        closed: &CardState,
    ) -> Option<Task<Message>> {
        let (open, session) = self.conversation_open_elsewhere(closed)?;
        Some(self.reveal_resume_card(open, &session))
    }

    /// Reopens the chat of `closed`, a pane this window closed, or goes to the
    /// open pane that has it since. What it hadn't sent comes back with it.
    /// `None` without warning when `closed` stays closed: one with neither a
    /// conversation nor anything unsent, or an automation's unless
    /// `allow_automation` confirms its run is already over.
    pub(super) fn try_reopen_closed_chat(
        &mut self,
        closed: &CardState,
        allow_automation: bool,
    ) -> Option<Task<Message>> {
        if let Some(entry) = closed_chat(closed)
            && (allow_automation || self.automation_for_card(closed.id).is_none())
        {
            let unsettled = self.unsent_unsettled(&entry);
            if !unsettled && self.offers_unsent_work(&entry) {
                // Moved out of a folder that is gone, it is known again by
                // when it closed.
                let kept = self.kept_chat_entry(closed.id).unwrap_or(entry);
                return Some(self.reopen_kept_chat(kept));
            }
            if unsettled || entry.session.launch.session_id.is_some() {
                return Some(self.resume_saved_conversation(entry));
            }
        }
        self.reveal_closed_chat_elsewhere(closed)
    }

    /// Reopens the chat of `closed`, a pane this window closed, or goes to the
    /// open pane that has it since. What it hadn't sent comes back with it.
    /// `None` for a pane that stays closed, with a notice saying so that ends
    /// in `remains`: one with neither a conversation nor anything unsent, and
    /// an automation's, whose run could still be writing its own, unless it is
    /// open in another pane already.
    pub(super) fn reopen_closed_chat(
        &mut self,
        closed: &CardState,
        remains: &str,
    ) -> Option<Task<Message>> {
        if let Some(task) = self.try_reopen_closed_chat(closed, false) {
            return Some(task);
        }
        self.status = Some(TransientNotice::warning(
            Raised::Asked,
            format!("This agent's pane was closed in this window.{remains}"),
        ));
        None
    }

    fn resume_while_workspace_held(&mut self, entry: &SavedConversation) -> Option<Task<Message>> {
        if !self.workspace_write_held() {
            return None;
        }
        if let Some(card) = self.resume_existing_while_held(&entry.session) {
            return Some(self.reveal_resume_card(card, &entry.session));
        }
        if !self.resume_ui.open {
            self.refuse_workspace_write();
        }
        Some(Task::none())
    }

    pub(super) fn resume_existing_while_held(&self, session: &chat::Session) -> Option<CardId> {
        // Two unstarted drafts on the same account and in the same folder
        // are not one conversation.
        session
            .launch
            .session_id
            .as_deref()
            .filter(|id| !id.is_empty())?;
        self.existing_conversation_card(session, None)
            .filter(|card| !self.shared_views.quarantined.contains(card))
    }

    fn resume_row_admitted(&self, row: &Row) -> bool {
        !self.workspace_write_held()
            || self
                .resume_row_entry(row)
                .is_some_and(|entry| self.resume_existing_while_held(&entry.session).is_some())
    }

    fn reveal_resume_card(&mut self, card: CardId, session: &chat::Session) -> Task<Message> {
        let (revealed, task) = self.reveal_conversation_card(card, session);
        if !revealed {
            self.report_conversation_scope_refusal();
            return task;
        }
        self.close_resume();
        Task::batch([task, self.return_kept_text(card)])
    }

    /// Selects where the open `card` is and focuses it.
    pub(super) fn reveal_conversation_card(
        &mut self,
        card: CardId,
        session: &chat::Session,
    ) -> (bool, Task<Message>) {
        // The conversation is already open: going to it is navigation.
        let (selected, scope) = self.enter_card_scope(card, session);
        if !selected {
            return (false, scope);
        }
        let queue = self.check_saved_reopened_queue_scope(card);
        // The message is refused while a dialog the picker covered is open.
        let focus = if self.resume_covers_dialog() {
            self.set_terminal_review_owner(None);
            self.choose_workspace_card(card)
        } else {
            cosmic::task::message(Message::FocusCard(card))
        };
        (true, Task::batch([scope, queue, focus]))
    }

    /// Selects the channel or worktree whose strip shows the open `card`, and
    /// answers whether it now does.
    fn enter_card_scope(&mut self, card: CardId, session: &chat::Session) -> (bool, Task<Message>) {
        let (selected, scope) = if let Some(channel) = self
            .durable
            .channels
            .iter()
            .find(|channel| channel.cards.contains(&card))
            .map(|channel| channel.id)
        {
            let scope = self.navigate_to_channel(channel);
            (self.durable.active_channel == Some(channel), scope)
        } else if let Some(CardState {
            kind: CardKind::Chat(reader),
            ..
        }) = self
            .card_state(card)
            .filter(|state| worktree_ui::reads_saved_history(state))
            && let Some(root) = self.missing_history_worktree(&reader.clone())
        {
            (
                true,
                self.show_missing_history_worktree(root, DurableChange::Navigation),
            )
        } else {
            let owner = self
                .card_state(card)
                .and_then(|card| self.card_worktree(card))
                .map(Path::to_path_buf)
                .unwrap_or_else(|| session.launch.recipe.working_directory.clone());
            self.navigate_to_worktree_checked(owner, false)
        };
        (
            selected && self.workspace.order().any(|id| id == card),
            scope,
        )
    }

    /// Request attestation off the window thread. A changed pane or later
    /// attempt cannot consume a reply that was in flight for its predecessor.
    pub(super) fn check_saved_reopened_queue_scope(&mut self, card: CardId) -> Task<Message> {
        if self.workspace_write_held() && self.resume_ui.queue_queries.contains_key(&card) {
            return Task::none();
        }
        let Some(CardState {
            kind: CardKind::Chat(session),
            ..
        }) = self
            .card_state(card)
            .filter(|state| state.existence.is_open())
        else {
            return Task::none();
        };
        if self.reopen_pending(card)
            || session.proof.is_none()
            || !self.has_attested_queue_candidate(session)
        {
            return Task::none();
        }
        let store = self.session.as_ref().map(SessionRuntime::operation_store);
        let candidates = self
            .durable
            .kept_chat_drafts
            .iter()
            .filter_map(|(origin, draft)| {
                let key = draft.confirmed_waiting.as_ref()?.receipt_key()?;
                Some((*origin, key))
            })
            .collect::<Vec<_>>();
        let session = session.clone();
        self.resume_ui.attempts = self.resume_ui.attempts.wrapping_add(1);
        let attempt = self.resume_ui.attempts;
        self.resume_ui.queue_queries.insert(card, attempt);
        cosmic::task::future(async move {
            let requested = session.clone();
            let (account, returned) = tokio::task::spawn_blocking(move || {
                let account = crate::terminal::ipc::daemon_socket_path()
                    .ok()
                    .and_then(|socket| {
                        let mut client = crate::control::ControlClient::connect(&socket).ok()?;
                        client.chat_queue_recipient_scope(requested).ok().flatten()
                    });
                let returned = store
                    .filter(|_| account.is_some())
                    .map_or_else(Vec::new, |store| {
                        candidates
                            .into_iter()
                            .filter(|(origin, key)| {
                                matches!(store.has_returned_chat_queue(*origin, *key), Ok(true))
                            })
                            .collect()
                    });
                (account, returned)
            })
            .await
            .unwrap_or_default();
            Message::ResumeConversation(Action::QueueRecipientScope(
                card,
                attempt,
                Box::new(session),
                account,
                returned,
            ))
        })
    }

    fn apply_queue_recipient_scope(
        &mut self,
        card: CardId,
        attempt: u64,
        recipient: &chat::Session,
        account: Option<[u8; 32]>,
        returned: Vec<(CardId, ExitedQueueKey)>,
    ) -> Task<Message> {
        if self.resume_ui.queue_queries.get(&card) != Some(&attempt) {
            return Task::none();
        }
        self.resume_ui.queue_queries.remove(&card);
        for (origin, key) in returned {
            self.acknowledge_returned_chat_queue(origin, key);
        }
        self.materialize_replica_snapshot();
        let releases = self
            .durable
            .kept_chat_drafts
            .keys()
            .filter_map(|origin| self.direct_queue_release(*origin))
            .collect::<Vec<_>>();
        let mut written = Task::none();
        if let Some(account) = account
            && self.restore_attested_reopened_queues(card, recipient, account)
        {
            self.persist();
            // What was written beside those messages waited for them.
            if self.workspace.focused() == Some(card) {
                written = self.return_kept_text(card);
            }
        }
        let released = releases
            .into_iter()
            .map(|release| self.release_saved_direct_queue(card, Some(release)))
            .collect::<Vec<_>>();
        Task::batch(released.into_iter().chain([written]))
    }

    /// Puts the pane of a conversation the service must prepare in place at
    /// once, then asks the service to prepare it. Preparation either keeps
    /// a live actor or allocates its exact successor, and the pane holds the
    /// saved conversation, starting nothing, until it answers.
    fn reopen_before_preparation(
        &mut self,
        entry: SavedConversation,
        direct_history: bool,
    ) -> Task<Message> {
        self.resume_ui.attempts = self.resume_ui.attempts.wrapping_add(1);
        let attempt = self.resume_ui.attempts;
        let session = entry.session.clone();
        let (card, placed) = self.place_resumed_conversation(entry, session, Some(attempt), false);
        let Some(card) = card else {
            return placed;
        };
        if let Some(reopening) = self.resume_ui.reopening.get_mut(&card) {
            reopening.direct_history = direct_history;
        }
        Task::batch([placed, self.prepare_reopening(card)])
    }

    /// Asks the service to prepare the conversation the pane `card` is
    /// reopening, for its current attempt.
    fn prepare_reopening(&mut self, card: CardId) -> Task<Message> {
        self.prepare_reopening_at(
            card,
            || {
                let socket = crate::terminal::ipc::daemon_socket_path()?;
                let local = (!crate::device::is_remote())
                    .then(crate::daemon::RuntimePaths::discover)
                    .and_then(Result::ok)
                    .filter(|paths| paths.socket == socket);
                Ok((socket, local))
            },
            |socket| {
                let ready = crate::terminal::connect_ready_daemon_for_explicit_action()
                    .map_err(|error| error.to_string())?;
                if ready.socket.as_path() != socket {
                    return Err("The selected service changed while reopening this chat".into());
                }
                Ok(ready.client)
            },
        )
    }

    fn prepare_reopening_at(
        &mut self,
        card: CardId,
        locate: impl FnOnce() -> std::io::Result<(PathBuf, Option<crate::daemon::RuntimePaths>)>
        + Send
        + 'static,
        connect_local: impl FnOnce(&Path) -> Result<crate::control::ControlClient, String>
        + Send
        + 'static,
    ) -> Task<Message> {
        let Some(reopening) = self.resume_ui.reopening.get(&card) else {
            return Task::none();
        };
        let attempt = reopening.attempt;
        let direct_history = reopening.direct_history;
        let origin = reopening.entry.card;
        let store = self.session.as_ref().map(SessionRuntime::operation_store);
        let source = reopening.entry.session.clone();
        let unstarted = chat::is_unstarted_resume_successor(&source);
        cosmic::task::future(async move {
            let response = tokio::task::spawn_blocking(move || {
                let (socket, local) = locate().map_err(|error| error.to_string())?;
                let mut client = match crate::control::ControlClient::connect(&socket) {
                    Ok(client) => client,
                    // Nothing runs to vouch for it, or to refuse it.
                    Err(crate::control::ControlError::Connect(_)) if unstarted => {
                        return Ok((None, Ok(None)));
                    }
                    Err(crate::control::ControlError::Connect(error))
                        if direct_history
                            && matches!(
                                error.kind(),
                                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                            ) =>
                    {
                        if let Some(paths) = &local
                            && !crate::daemon::HostLease::is_held(paths)
                                .map_err(|error| error.to_string())?
                        {
                            let boot = crate::daemon::read_boot_id()
                                .map_err(|error| error.to_string())?;
                            if source.proof.as_ref().is_some_and(|proof| proof.boot_id == boot) {
                                // Ask the successor for the old receipt before
                                // starting another provider execution.
                                connect_local(&socket)?
                            } else {
                                return Ok((None, Ok(None)));
                            }
                        } else {
                            return Err(crate::control::ControlError::Connect(error).told());
                        }
                    }
                    // A person asked for this chat, so a stopped service on
                    // this computer starts for it, as for any other chat.
                    Err(crate::control::ControlError::Connect(error))
                        if !direct_history
                            && local.is_some()
                            && matches!(
                                error.kind(),
                                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                            ) =>
                    {
                        connect_local(&socket)?
                    }
                    Err(error) => return Err(error.told()),
                };
                let source_id = source.id;
                let completed = if !source.native_continuity.retains_provider()
                    && source.proof.as_ref().is_some_and(|proof| {
                        proof.is_complete() && proof.boot_id == client.proof().boot_id
                    })
                {
                    // A failed read from the owner is not evidence of an
                    // empty queue. Leave this history row available to Retry.
                    match client.read_exited_chat_queue(source.clone()) {
                        Ok(queue) => queue,
                        // A predecessor's proof may be refused when its exact
                        // receipt is absent or the daemon predates archive recovery.
                        Err(crate::control::ControlError::Remote {
                            code: crate::terminal::ipc::ProtocolErrorCode::ProofMismatch,
                            retryable: false,
                            ..
                        }) if source.proof.as_ref() != Some(client.proof()) => None,
                        Err(error) => return Err(error.told()),
                    }
                } else {
                    None
                };
                let (queued, prepared) = if direct_history {
                    (None, Ok(Some(Box::new(unprepared_resume(source.clone())))))
                } else {
                    match client.prepare_chat_resume_with_queue(source.clone()) {
                    Ok((queued, prepared)) => (
                        queued,
                        prepared.map(|session| Some(Box::new(session))).map_err(|error| {
                            crate::control::ControlError::Remote {
                                code: error.code,
                                message: error.message,
                                retryable: error.retryable,
                            }
                            .to_string()
                        }),
                    ),
                    Err(error) => (None, Err(error.told())),
                    }
                };
                let queued = queued.map(|queue| ReopeningQueue::Retained(Arc::new(queue)))
                    .or_else(|| completed.map(|queue| ReopeningQueue::Direct(Arc::new(queue))));
                let returned = queued.as_ref()
                    .and_then(|queue| chat_ui::completed_queue_key(source_id, &queue.receipt().messages))
                    .is_some_and(|key| {
                        store.is_some_and(|store| match store.has_returned_chat_queue(origin, key) {
                            Ok(returned) => returned,
                            Err(error) => {
                                tracing::warn!(%error, "Could not check the exact retired queue history");
                                false
                            }
                        })
                    });
                if returned {
                    if let Some(ids) = queued.as_ref().and_then(|queue| queue.direct_ids(source_id))
                        && let Err(error) = client.commit_exited_chat_queue(source, ids)
                    {
                        tracing::debug!(%error, "Could not release the saved history chat queue");
                    }
                    Ok((None, prepared))
                } else {
                    Ok((queued, prepared))
                }
            })
            .await
            .unwrap_or_else(|error| Err(error.to_string()));
            let (queue, result) = response.unwrap_or_else(|error| (None, Err(error)));
            Message::ResumeConversation(Action::Prepared(card, attempt, result, queue))
        })
    }

    /// Whether the pane `card` is reopening a conversation the service is
    /// still preparing, or that is still stopping after its pane closed.
    pub(super) fn reopen_preparing(&self, card: CardId) -> bool {
        matches!(
            self.reopen_stage(card),
            Some(ReopenStage::AwaitingStop | ReopenStage::Preparing)
        )
    }

    /// Whether the pane `card` is reopening a conversation still stopping
    /// after its pane closed.
    pub(super) fn reopen_awaits_stop(&self, card: CardId) -> bool {
        self.reopen_stage(card) == Some(ReopenStage::AwaitingStop)
    }

    pub(super) fn reopen_awaits_stop_for_history(&self, card: CardId) -> bool {
        self.resume_ui
            .reopening
            .get(&card)
            .is_some_and(|reopening| {
                reopening.stage == ReopenStage::AwaitingStop && reopening.pending_reader.is_some()
            })
    }

    /// Puts the pane of a conversation still stopping after its pane closed
    /// in place at once, as any reopen does. It starts nothing, and asks
    /// nothing of the conversation, until the stop settles.
    pub(super) fn reopen_after_stop(
        &mut self,
        entry: SavedConversation,
        read_history: bool,
    ) -> (Option<CardId>, Task<Message>) {
        self.resume_ui.attempts = self.resume_ui.attempts.wrapping_add(1);
        let attempt = self.resume_ui.attempts;
        let session = if read_history {
            history_reader(entry.session.clone())
        } else {
            entry.session.clone()
        };
        let (card, placed) =
            self.place_resumed_conversation(entry, session, Some(attempt), read_history);
        if let Some(card) = card
            && let Some(reopening) = self.resume_ui.reopening.get_mut(&card)
        {
            reopening.stage = ReopenStage::AwaitingStop;
        }
        (card, placed)
    }

    /// Goes on with the reopen in `card` once the conversation it waited for
    /// has stopped. With `still_running`, the stop was refused. An ordinary
    /// reopen returns to that actor, while a History selection keeps its reader.
    pub(super) fn reopen_once_stopped(
        &mut self,
        card: CardId,
        still_running: Option<chat::Session>,
    ) -> Task<Message> {
        let Some(reopening) = self.resume_ui.reopening.get(&card) else {
            return Task::none();
        };
        self.complete_resume(ResumeCompletion::OnceStopped(
            card,
            reopening.attempt,
            still_running.map(Box::new),
        ))
    }

    fn reopening_holds_saved_pane(&self, card: CardId) -> bool {
        self.resume_ui
            .reopening
            .get(&card)
            .is_some_and(|reopening| {
                let placed = reopening
                    .pending_reader
                    .as_deref()
                    .unwrap_or(&reopening.entry.session);
                self.card_state(card).is_some_and(|state| {
                    state.existence.is_open()
                        && matches!(&state.kind, CardKind::Chat(current) if current == placed)
                })
            })
    }

    fn continue_reopen_after_stop(
        &mut self,
        card: CardId,
        still_running: Option<chat::Session>,
    ) -> Task<Message> {
        if !self.reopening_holds_saved_pane(card) {
            self.resume_ui.reopening.remove(&card);
            return Task::none();
        }
        if let Some(reason) = self.deleting_card_reason(card) {
            return self.fail_reopening(card, reason);
        }
        let reopening = self
            .resume_ui
            .reopening
            .get_mut(&card)
            .expect("matching reopen");
        if let Some(reader) = reopening.pending_reader.take() {
            // The pane already holds the local-only reader. The original
            // conversation retains its draft and queue, whatever Stop did.
            self.resume_ui.reopening.remove(&card);
            self.persist();
            return self.open_chat(card, *reader, chat::Intent::OpenHistory);
        }
        if let Some(session) = still_running {
            return self.start_reopened(card, session);
        }
        let source = reopening.entry.session.clone();
        if source.native_continuity.retains_provider()
            || chat::is_unstarted_resume_successor(&source)
        {
            reopening.stage = ReopenStage::Preparing;
            return self.prepare_reopening(card);
        }
        self.start_reopened(card, unprepared_resume(source))
    }

    fn reopen_stage(&self, card: CardId) -> Option<ReopenStage> {
        self.resume_ui
            .reopening
            .get(&card)
            .map(|reopening| reopening.stage)
    }

    /// Whether the pane `card` holds a conversation that has not started
    /// since it was reopened: one being prepared, or whose preparation
    /// failed. Such a pane is neither saved nor shared.
    pub(super) fn reopen_pending(&self, card: CardId) -> bool {
        self.resume_ui.reopening.contains_key(&card)
    }

    /// Whether preparing the conversation the pane `card` reopens failed.
    pub(super) fn reopen_failed(&self, card: CardId) -> bool {
        self.reopen_stage(card) == Some(ReopenStage::Failed)
    }

    /// Whether the pane `card` gives way to another pane holding the
    /// conversation it was reopening, and closes without being recorded.
    pub(super) fn reopen_superseded(&self, card: CardId) -> bool {
        self.reopen_stage(card) == Some(ReopenStage::Superseded)
    }

    /// Applies the service's answer to the pane it was asked for. An answer
    /// for a pane since closed, retried or given another conversation
    /// changes nothing.
    fn reopening_prepared(
        &mut self,
        card: CardId,
        attempt: u64,
        result: Result<Option<Box<chat::Session>>, String>,
        queue: Option<&ReopeningQueue>,
    ) -> Task<Message> {
        self.materialize_replica_snapshot();
        let Some(reopening) = self.resume_ui.reopening.get(&card).filter(|reopening| {
            reopening.attempt == attempt && reopening.stage == ReopenStage::Preparing
        }) else {
            return Task::none();
        };
        let saved_card = reopening.entry.card;
        let source = reopening.entry.session.clone();
        if !self.reopening_holds_saved_pane(card) {
            self.resume_ui.reopening.remove(&card);
            return Task::none();
        }
        let session = match result {
            Ok(Some(session)) if chat::is_prepared_resume(&source, &session) => Ok(*session),
            Ok(Some(_)) => {
                return self.fail_reopening(
                    card,
                    "cagents couldn't get this saved chat ready to resume. It's still in Resume chat.",
                );
            }
            Ok(None) => {
                let mut session = source.clone();
                session.reset_owned_codex_listener();
                session.id = TerminalId::new();
                session.proof = None;
                session.terminal = None;
                Ok(session)
            }
            Err(error) => Err(error),
        };
        let waiting = queue.is_some_and(|queue| {
            let waiting = self.keep_reopened_queue(saved_card, &source, queue.receipt());
            if waiting
                && let Some(ids) = queue.direct_ids(source.id)
                && let Some(proof) = Arc::make_mut(&mut self.durable)
                    .kept_chat_drafts
                    .get_mut(&saved_card)
                    .and_then(|draft| draft.confirmed_waiting.as_mut())
            {
                proof.direct_queue_ids = Some(ids);
            }
            self.persist();
            waiting
        });
        // The final queue first belongs to the saved source. When a native
        // pane already opened, its daemon can independently attest a match.
        if let Ok(opened) = &session
            && let Some(existing) = self.existing_conversation_card(opened, Some(card))
            && (opened.launch.session_id.is_some() || !waiting)
        {
            if waiting
                && self
                    .card_state(existing)
                    .is_some_and(|state| matches!(state.kind, CardKind::Terminal(_)))
            {
                return self.fail_reopening(
                    card,
                    "Close the terminal or switch it to chat, then retry to recover the queued messages.",
                );
            }
            return self.supersede_reopening(card, existing, opened);
        }
        let session = match session {
            Ok(session) => session,
            Err(error) => return self.fail_reopening(card, &error),
        };
        // What may have changed while the service answered.
        if let Some(reason) = self.deleting_card_reason(card) {
            return self.fail_reopening(card, reason);
        }
        if self.directory_gone(&session.launch.recipe.working_directory)
            && !self.reads_history_only(&session.launch)
        {
            let error = missing_directory(&session);
            return self.fail_reopening(card, &error);
        }
        self.start_reopened(card, session)
    }

    /// Gives up the pane `card` put in place to reopen a conversation that
    /// the pane `existing` holds, and shows that one instead.
    pub(super) fn supersede_reopening(
        &mut self,
        card: CardId,
        existing: CardId,
        session: &chat::Session,
    ) -> Task<Message> {
        if let Some(reopening) = self.resume_ui.reopening.get_mut(&card) {
            reopening.stage = ReopenStage::Superseded;
        }
        // Showing the other pane may leave this strip, which then can no
        // longer take this pane's close from its widget.
        let (revealed, reveal) = self.reveal_conversation_card(existing, session);
        let written = if revealed {
            self.return_kept_text(existing)
        } else {
            Task::none()
        };
        let close = if self.workspace.order().any(|id| id == card) {
            self.close_card_unasked(card)
        } else {
            self.retire_offstrip_card(card)
        };
        Task::batch([reveal, written, close])
    }

    /// Starts the prepared `session` in the pane put in place for it, which
    /// from now on is saved and shared like any other.
    fn start_reopened(&mut self, card: CardId, session: chat::Session) -> Task<Message> {
        let Some(reopening) = self.resume_ui.reopening.remove(&card) else {
            return Task::none();
        };
        let release = self.direct_queue_release(reopening.entry.card);
        if let Some(state) = self.card_state_mut(card) {
            state.kind = CardKind::Chat(session.clone());
        }
        // What it had not sent when its card closed comes back with it.
        let reclaimed = if session.is_unstarted() {
            self.reclaim_kept_draft(reopening.entry.card)
        } else {
            self.reclaim_kept_draft_for_actor(reopening.entry.card)
        };
        if reclaimed {
            self.move_chat_draft(reopening.entry.card, card);
        }
        if session.is_unstarted() {
            self.restore_reopened_queue_to_unstarted_draft(card, reopening.entry.session.id);
        }
        self.persist();
        let open = self.open_placed_chat(card, session);
        Task::batch([open, self.release_saved_direct_queue(card, release)])
    }

    /// Shows in the pane why its conversation could not be prepared. It
    /// keeps the saved conversation, and Retry asks again.
    pub(super) fn fail_reopening(&mut self, card: CardId, error: &str) -> Task<Message> {
        if let Some(reopening) = self.resume_ui.reopening.get_mut(&card) {
            reopening.stage = ReopenStage::Failed;
        }
        self.cards.insert(
            card,
            CardRuntime::Failed(crate::ui_controls::sentence(error).into()),
        );
        Task::none()
    }

    /// Retries the failed pane with the same intent as its original reopen.
    pub(super) fn retry_reopening(&mut self, card: CardId) -> Task<Message> {
        if self.workspace_write_held() {
            self.resume_error(chat_ui::WAITING_FOR_WORKSPACE);
            return Task::none();
        }
        let Some(reopening) = self
            .resume_ui
            .reopening
            .get_mut(&card)
            .filter(|reopening| reopening.stage == ReopenStage::Failed)
        else {
            return Task::none();
        };
        if reopening.pending_reader.is_some() {
            return self.continue_reopen_after_stop(card, None);
        }
        self.resume_ui.attempts = self.resume_ui.attempts.wrapping_add(1);
        reopening.attempt = self.resume_ui.attempts;
        reopening.stage = ReopenStage::Preparing;
        self.cards.remove(&card);
        self.prepare_reopening(card)
    }

    /// Forgets the reopen of a pane being closed. A draft kept from the
    /// pane it reopened is kept for this one instead, which a later reopen
    /// brings back.
    pub(super) fn forget_reopening(&mut self, card: CardId) {
        let Some(reopening) = self.resume_ui.reopening.remove(&card).filter(|reopening| {
            reopening.stage != ReopenStage::Superseded && reopening.pending_reader.is_none()
        }) else {
            return;
        };
        let source = reopening.entry.card;
        let drafts = &mut Arc::make_mut(&mut self.durable).kept_chat_drafts;
        if !drafts.contains_key(&card)
            && let Some(draft) = drafts.remove(&source)
        {
            if draft
                .confirmed_waiting
                .as_ref()
                .is_some_and(|proof| proof.direct_queue_ids.is_some())
            {
                drafts.insert(source, draft);
                return;
            }
            if let Some(receipt) = draft.restored_queue.clone() {
                drafts.insert(
                    source,
                    crate::model::KeptChatDraft {
                        restored_queue: Some(receipt),
                        closed_at_unix_ms: draft.closed_at_unix_ms,
                        ..Default::default()
                    },
                );
            }
            if !draft.is_empty() {
                drafts.insert(card, draft);
                self.move_kept_attachments(source, card);
            }
        }
    }

    /// Answers the preparation the pane `card` is waiting on, as the
    /// service would.
    #[cfg(test)]
    pub(super) fn answer_reopening(
        &mut self,
        card: CardId,
        result: Result<Option<Box<chat::Session>>, String>,
    ) -> Task<Message> {
        let attempt = self.resume_ui.reopening[&card].attempt;
        self.update_resume(Action::Prepared(card, attempt, result, None))
    }

    /// Puts a pane in place beside `beside` for `session`, whose pane
    /// `closed` closed, as a reopen does while the service prepares it.
    #[cfg(test)]
    pub(super) fn place_reopening_beside(
        &mut self,
        beside: CardId,
        closed: CardId,
        session: chat::Session,
    ) -> CardId {
        let reopening = Reopening {
            attempt: 0,
            entry: SavedConversation {
                card: closed,
                title: "Reopened".into(),
                session: session.clone(),
                open: false,
                updated_at_unix_ms: 0,
            },
            stage: ReopenStage::Preparing,
            pending_reader: None,
            direct_history: false,
        };
        self.insert_resumed_chat_card(session, Some(beside), None, None, Some(reopening), false)
            .0
    }

    /// Opens the conversation `session` in a new pane where it belongs,
    /// returning that pane. With `attempt`, the pane waits for that
    /// preparation and starts nothing yet.
    fn place_resumed_conversation(
        &mut self,
        entry: SavedConversation,
        session: chat::Session,
        attempt: Option<u64>,
        read_history: bool,
    ) -> (Option<CardId>, Task<Message>) {
        let ended = (!read_history)
            .then(|| self.ended_terminal_of(&entry))
            .flatten();
        let (selected, scope) = match ended {
            Some(terminal) if self.workspace.order().any(|id| id == terminal) => {
                (true, Task::none())
            }
            Some(terminal) => self.enter_card_scope(terminal, &session),
            None => self.enter_resumed_conversation_home(entry.card, &session),
        };
        if !selected {
            self.report_conversation_scope_refusal();
            return (None, scope);
        }
        let (card, placed) =
            self.place_resumed_conversation_in_scope(entry, session, attempt, read_history);
        (Some(card), Task::batch([scope, placed]))
    }

    pub(super) fn place_resumed_conversation_in_scope(
        &mut self,
        entry: SavedConversation,
        session: chat::Session,
        attempt: Option<u64>,
        read_history: bool,
    ) -> (CardId, Task<Message>) {
        let ended = (!read_history)
            .then(|| self.ended_terminal_of(&entry))
            .flatten()
            .filter(|card| self.workspace.order().any(|id| id == *card));
        let user_title = self
            .resume_pane_user_title(entry.card)
            .or_else(|| self.resume_pane_user_title(ended?));
        let replace = self.resume_ui.replace;
        self.close_resume();
        if !read_history {
            self.recently_closed
                .retain(|(card, _)| card.id != entry.card);
        }
        // The draft `/resume` was asked from gives its place to the
        // conversation, where both belong to the same strip.
        let replace = replace.filter(|card| {
            self.chat_draft_is_empty(*card) && self.workspace.order().any(|id| id == *card)
        });
        // What it had not sent when its card closed comes back with it, once
        // it starts.
        let claims_draft = attempt.is_none() && !read_history;
        let release = if claims_draft {
            self.direct_queue_release(entry.card)
        } else {
            None
        };
        let draft_from = if !claims_draft {
            None
        } else if self.reclaim_kept_draft(entry.card) {
            Some(entry.card)
        } else {
            ended.and_then(|card| self.reclaim_ended_terminal_draft(card))
        };
        let title = entry.title.clone();
        let unstarted = session.is_unstarted();
        let source = entry.session.id;
        let from_terminal = ended.is_some() || entry.session.terminal.is_some();
        let reopening = attempt.map(|attempt| Reopening {
            attempt,
            entry,
            stage: ReopenStage::Preparing,
            pending_reader: read_history.then(|| Box::new(session.clone())),
            direct_history: false,
        });
        let (card, insert) = self.insert_resumed_chat_card_with_origin(
            session,
            ended.or(replace),
            user_title,
            draft_from,
            reopening,
            read_history,
            from_terminal,
        );
        if claims_draft && unstarted {
            self.restore_reopened_queue_to_unstarted_draft(card, source);
            self.persist();
        }
        // Manual names were installed before insertion. Otherwise publish
        // the saved automatic title instead of the provider's generic name.
        if self.apply_reported_title(card, title) {
            self.persist();
        }
        let discard = replace.map_or_else(Task::none, |card| self.close_card_unasked(card));
        // Its agent has ended, but what that left running, such as a server
        // it started, is the reader's to stop.
        let ended = ended.map_or_else(Task::none, |card| self.close_card_in_turn(card));
        (
            card,
            Task::batch([
                insert,
                discard,
                ended,
                self.release_saved_direct_queue(card, release),
            ]),
        )
    }

    fn defer_retiring_conversation(
        &mut self,
        entry: &SavedConversation,
        read_history: bool,
    ) -> Option<Task<Message>> {
        let home @ channel_ui::ClosedCardHome::Pending(_) = self.closed_card_home(entry.card)?
        else {
            return None;
        };
        let task = self.defer_channel_reopen(
            home,
            channel_ui::Reopen::Conversation {
                entry: Box::new(entry.clone()),
                generation: self.resume_ui.generation,
                replace: self.resume_ui.replace,
                read_history,
            },
        )?;
        self.resume_ui.loading = true;
        Some(task)
    }

    pub(super) fn finish_deferred_conversation(
        &mut self,
        entry: SavedConversation,
        generation: u64,
        replace: Option<CardId>,
        same_home: bool,
        read_history: bool,
    ) -> Task<Message> {
        if generation != self.resume_ui.generation {
            return Task::none();
        }
        if !same_home {
            self.resume_ui.loading = false;
            self.resume_error("The channel changed while reopening. Select the chat again.");
            return Task::none();
        }
        let completion =
            ResumeCompletion::Channel(Box::new(entry), generation, replace, read_history);
        self.choosing_over_dialog(|app| app.complete_resume(completion))
    }

    pub(super) fn fail_deferred_conversation(&mut self, generation: u64, error: &str) -> bool {
        if generation == self.resume_ui.generation {
            self.resume_ui.loading = false;
            self.resume_error(error);
            return true;
        }
        false
    }

    /// Enters the place a resumed conversation belongs: the channel it was
    /// closed in, brought back if it retired with its last card; else the
    /// channel `/resume` was asked from, when the conversation runs in that
    /// channel's directory; else the channel of the conversation's own
    /// checkout.
    pub(super) fn enter_resumed_conversation_home(
        &mut self,
        card: CardId,
        session: &chat::Session,
    ) -> (bool, Task<Message>) {
        if let Some(root) = self.missing_history_worktree(session) {
            return (
                true,
                self.show_missing_history_worktree(root, DurableChange::Content),
            );
        }
        let home = self.closed_card_home(card);
        let directory = &session.launch.recipe.working_directory;
        if let Some(home) = home
            && let Some(scope) = self.enter_closed_card_home(home)
        {
            return (true, scope);
        }
        if let Some(place) = self.run_chat_place(card, directory) {
            let shown = self.show_bot_place(place);
            return (
                self.shown_bot_place() == Some(place) || self.slots_shown(),
                shown,
            );
        }
        if home.is_none()
            && let Some(channel) = self.durable.active_channel
            && !self.channel_ui.is_deleting(channel)
            && self.channel_directory(channel).as_ref() == Some(directory)
        {
            return self
                .enter_closed_card_home(channel_ui::ClosedCardHome::Channel(channel))
                .map_or_else(|| (false, Task::none()), |scope| (true, scope));
        }
        self.open_checkout(directory.clone(), false, DurableChange::Content)
    }

    pub(super) fn report_conversation_scope_refusal(&mut self) {
        match self.status.as_ref().map(|notice| notice.message.clone()) {
            // The refusal's own notice stands, with its details and severity;
            // the picker, if open, shows its message too.
            Some(message) => self.resume_ui.error = Some(message),
            None => self.resume_error("Couldn't open this chat's folder."),
        }
    }

    /// Closes the picker and stops indexing. Focus is left to whatever the
    /// caller shows next.
    pub(super) fn close_resume(&mut self) {
        // Before a chat opened from it takes back what is kept for it.
        self.finish_discards();
        if let Some(restore) = self.resume_ui.restore_keyboard_nav.take() {
            self.core.set_keyboard_nav(restore);
        }
        let state = &mut self.resume_ui;
        let checking_queue = state.queued_draft_check.take().is_some();
        let checking_destination = state.kept_draft_recovery.take().is_some();
        let checking_transcript = state.transcript_check.take().is_some();
        if checking_queue || checking_destination || checking_transcript {
            state.loading = false;
        }
        state.open = false;
        state.on_page = false;
        state.ask_agents_when_writable = false;
        state.indexing = None;
        state.replace = None;
        state.cancel.store(true, Ordering::Relaxed);
        if let Some(indexer) = state.indexer.take() {
            indexer.abort();
        }
        // Rows hold sessions, which are not small; the cache keeps what
        // reopening needs.
        state.rows = Vec::new();
        state.reset_row_indices();
        state.visible = Vec::new();
        state.visible_fits = Vec::new();
        state.compiled_query = None;
        state.within_cache = (0, HashMap::new());
        state.place_cache.clear();
        state.listening.clear();
        state.selected = None;
        state.returning = None;
        state.accounts_unread = false;
        state.preview = None;
        state.seeds = Arc::from([]);
        state.seed_accounts = Vec::new();
    }

    /// Takes over Tab again from a popup that closed under the picker and
    /// recorded its suppressed traversal: `restore` is the reader's choice.
    pub(super) fn adopt_resume_keyboard_nav(&mut self, restore: bool) -> bool {
        if !self.resume_ui.open {
            return false;
        }
        self.resume_ui.restore_keyboard_nav = Some(restore);
        self.core.set_keyboard_nav(false);
        true
    }

    fn resume_error(&mut self, error: &str) {
        self.resume_ui.error = Some(error.into());
        if !self.resume_ui.open {
            self.status = Some(TransientNotice::error(Raised::Asked, error));
        }
    }
}

/// What the window's budget opens the picker on a long history with.
#[cfg(all(test, feature = "measurements"))]
impl Cagents {
    /// Has the picker that just opened read none of the providers' histories,
    /// whatever becomes of the task that takes in what its thread reads.
    pub(super) fn stop_reading_histories_for_test(&self) {
        self.resume_ui.cancel.store(true, Ordering::Relaxed);
    }

    /// `progress` as the thread that reads the histories tells of it.
    pub(super) fn resume_progress_for_test(&self, progress: Progress) -> Action {
        Action::Indexed(self.resume_ui.generation, progress)
    }

    /// `messages` as the daemon's answer to what it was last asked.
    pub(super) fn resume_answer_for_test(&self, messages: history::wire::Messages) -> Action {
        Action::Heard(self.resume_ui.listening.question(), Ok(messages))
    }

    /// How many conversations the picker lists.
    pub(super) fn resume_listed_for_test(&self) -> usize {
        self.resume_ui.visible.len()
    }
}

/// Why a listed conversation left the list, naming it, since its row is no
/// longer there to point at. The header says which file to restore.
fn missing_transcript_withdrawn(title: &str) -> String {
    format!("“{title}” can't be resumed because its saved Claude transcript is missing.")
}

enum CachedPlace {
    Outside(String),
    Inside {
        project: String,
        default_place: String,
    },
}

impl CachedPlace {
    fn format(&self, branch: Option<&str>) -> String {
        match self {
            Self::Outside(folder) => folder.clone(),
            Self::Inside {
                project,
                default_place,
            } => match branch {
                Some(branch) => format!("{project} › {branch}"),
                None => default_place.clone(),
            },
        }
    }
}

/// Stably merges two slices sorted descending by `updated_at_unix_ms`,
/// placing elements from `existing` before equal-timestamp elements from
/// `incoming`.
fn merge_sorted_rows(existing: Vec<Row>, incoming: Vec<Row>) -> Vec<Row> {
    let mut merged = Vec::with_capacity(existing.len() + incoming.len());
    let mut left = existing.into_iter().peekable();
    let mut right = incoming.into_iter().peekable();
    loop {
        match (left.peek(), right.peek()) {
            (Some(l), Some(r)) => {
                if l.updated_at_unix_ms >= r.updated_at_unix_ms {
                    merged.push(left.next().expect("peeked existing row"));
                } else {
                    merged.push(right.next().expect("peeked incoming row"));
                }
            }
            (Some(_), None) => {
                merged.extend(left);
                break;
            }
            (None, Some(_)) => {
                merged.extend(right);
                break;
            }
            (None, None) => break,
        }
    }
    merged
}

impl State {
    /// Incrementally updates `visible`, `counts`, and carried `returning`
    /// selection for newly appended rows `old_len..self.rows.len()` while the
    /// query is empty and existing rows were untouched.
    fn append_empty_query_visible(&mut self, old_len: usize, selected: Option<Selection>) -> bool {
        let was_returning = self.returning.is_some();
        let kept_selection = selected.is_some();
        let selected = selected.or_else(|| self.returned_choice());
        let reach = self
            .scope
            .as_ref()
            .map_or(Reach::Everywhere, |scope| scope.reach);
        let table = self.scope.as_ref().map(Scope::places_table);
        if let Some(table) = table
            && self.within_cache.0 != table.id
        {
            self.within_cache.0 = table.id;
            self.within_cache.1.clear();
        }
        let folders = &mut self.within_cache.1;
        let old_visible_len = self.visible.len();
        for (offset, row) in self.rows[old_len..].iter().enumerate() {
            if row.gone {
                continue;
            }
            let listed = match table {
                Some(table) => table.row_within(row, folders).reaches(row.unsent.is_some()),
                None => Reach::ALL.map(|candidate| candidate == Reach::Everywhere),
            };
            for (count, admitted) in self.counts.iter_mut().zip(listed) {
                *count += usize::from(admitted);
            }
            if listed[reach.index()] {
                self.visible.push(old_len + offset);
            }
        }
        self.visible_fits.clear();
        if !kept_selection {
            self.selected = selected.and_then(|selection| {
                selection
                    .position(
                        self.visible[old_visible_len..]
                            .iter()
                            .map(|&index| &self.rows[index]),
                    )
                    .map(|rel| old_visible_len + rel)
                    .or_else(|| {
                        selection.position(
                            self.visible[..old_visible_len]
                                .iter()
                                .map(|&index| &self.rows[index]),
                        )
                    })
            });
        }
        let returned = was_returning && self.selected.is_some();
        if self.selected.is_some() || !self.still_listing() {
            self.returning = None;
        }
        self.empty_visible_snapshot = Some(self.current_empty_visible_snapshot());
        self.note_top();
        returned
    }
}

/// Whether `new_whole` (normalized `Query::text()`) strictly extends
/// `prev_whole` such that every row matching `new_whole` under `Query::fit_with`
/// (before `keep_written`) is guaranteed to have matched `prev_whole`.
fn resume_query_narrows(prev_whole: &str, new_whole: &str) -> bool {
    if prev_whole.is_empty() || new_whole.is_empty() {
        return false;
    }
    if prev_whole == new_whole {
        return true;
    }
    let mut prev_words = prev_whole.split(' ').peekable();
    let mut new_words = new_whole.split(' ');
    let mut prev_count = 0usize;
    while let Some(prev_word) = prev_words.next() {
        prev_count += 1;
        // `Told::has` tracks up to 64 words; fall back to full scan beyond that.
        if prev_count > 64 {
            return false;
        }
        let Some(new_word) = new_words.next() else {
            return false;
        };
        if prev_words.peek().is_some() {
            if new_word != prev_word {
                return false;
            }
        } else if !new_word.starts_with(prev_word) {
            return false;
        }
    }
    true
}

const FIT_BUCKETS: usize = 9;

fn fit_bucket(fit: Fit) -> usize {
    match fit {
        Fit::Title => 0,
        Fit::TitleWord => 1,
        Fit::InTitle => 2,
        Fit::Named => 3,
        Fit::Said => 4,
        Fit::Together => 5,
        Fit::Words => 6,
        Fit::Facts => 7,
        Fit::Loose => 8,
    }
}

/// The rows `query` matches by what they keep or what was `heard`, best first,
/// among those `scope` admits, and how many it matches at each reach. The row
/// `chosen` stays listed though chats that have the word were found since.
#[cfg(test)]
fn resume_matches(
    rows: &[Row],
    query: &str,
    heard: &heard::Listening,
    scope: Option<&Scope>,
    chosen: Option<usize>,
) -> (Vec<usize>, [usize; Reach::ALL.len()]) {
    let mut within_cache = (0, HashMap::new());
    let mut search_cache = None;
    let (visible, _, counts) = resume_matches_cached(
        rows,
        0,
        query,
        None,
        heard,
        scope,
        &mut within_cache,
        &mut search_cache,
        chosen,
    );
    (visible, counts)
}

#[allow(clippy::too_many_arguments)]
fn resume_matches_cached(
    rows: &[Row],
    rows_revision: u64,
    query: &str,
    compiled_query: Option<&Query>,
    heard: &heard::Listening,
    scope: Option<&Scope>,
    within_cache: &mut (u64, HashMap<PathBuf, Within>),
    search_cache: &mut Option<ResumeSearchCache>,
    chosen: Option<usize>,
) -> (Vec<usize>, Vec<Fit>, [usize; Reach::ALL.len()]) {
    let mut counts = [0; Reach::ALL.len()];
    let reach = scope.map_or(Reach::Everywhere, |scope| scope.reach);
    let table = scope.map(Scope::places_table);
    if let Some(table) = table
        && within_cache.0 != table.id
    {
        within_cache.0 = table.id;
        within_cache.1.clear();
    }
    let folders = &mut within_cache.1;
    let mut reaches = |row: &Row| match table {
        Some(table) => table.row_within(row, folders).reaches(row.unsent.is_some()),
        None => Reach::ALL.map(|reach| reach == Reach::Everywhere),
    };

    if query.trim().is_empty() {
        *search_cache = None;
        let mut visible = Vec::with_capacity(rows.len());
        for (index, row) in rows.iter().enumerate() {
            if row.gone {
                continue;
            }
            let listed = reaches(row);
            for (count, listed) in counts.iter_mut().zip(listed) {
                *count += usize::from(listed);
            }
            if listed[reach.index()] {
                visible.push(index);
            }
        }
        return (visible, Vec::new(), counts);
    }

    let owned_query;
    let query = match compiled_query {
        Some(query) => query,
        None => {
            owned_query = Query::new(query);
            &owned_query
        }
    };
    let rows_len = rows.len();
    let rows_ptr = rows.as_ptr() as usize;
    let heard_revision = heard.cache_revision();
    let query_text = query.text();

    let mut ranked = match search_cache.as_ref() {
        Some(cached)
            if cached.rows_revision == rows_revision
                && cached.rows_len == rows_len
                && cached.rows_ptr == rows_ptr
                && cached.heard_revision == heard_revision
                && cached.whole == query_text =>
        {
            cached.matched.clone()
        }
        Some(cached)
            if cached.rows_revision == rows_revision
                && cached.rows_len == rows_len
                && cached.rows_ptr == rows_ptr
                && cached.heard_revision == heard_revision
                && heard.can_narrow_query(&cached.whole, query_text)
                && resume_query_narrows(&cached.whole, query_text) =>
        {
            let matched = cached
                .matched
                .iter()
                .filter_map(|&(_, index)| {
                    let row = rows.get(index)?;
                    if row.gone {
                        return None;
                    }
                    #[cfg(test)]
                    RESUME_FIT_EVALS.with(|count| count.set(count.get() + 1));
                    let fit = query.fit_with(&row.keys, || heard.told(row, query))?;
                    Some((fit, index))
                })
                .collect::<Vec<_>>();
            *search_cache = Some(ResumeSearchCache {
                rows_revision,
                rows_len,
                rows_ptr,
                heard_revision,
                whole: query_text.to_owned(),
                matched: matched.clone(),
            });
            matched
        }
        _ => {
            let matched = rows
                .iter()
                .enumerate()
                .filter(|(_, row)| !row.gone)
                .filter_map(|(index, row)| {
                    #[cfg(test)]
                    RESUME_FIT_EVALS.with(|count| count.set(count.get() + 1));
                    let fit = query.fit_with(&row.keys, || heard.told(row, query))?;
                    Some((fit, index))
                })
                .collect::<Vec<_>>();
            *search_cache = Some(ResumeSearchCache {
                rows_revision,
                rows_len,
                rows_ptr,
                heard_revision,
                whole: query_text.to_owned(),
                matched: matched.clone(),
            });
            matched
        }
    };

    let chosen = ranked
        .iter()
        .copied()
        .find(|(_, index)| Some(*index) == chosen);
    // Before the scope, so that a chat elsewhere that has the word is pointed
    // to rather than one here that only has its letters.
    keep_written(&mut ranked, |(fit, _)| *fit);
    let kept = chosen.filter(|chosen| !ranked.contains(chosen));
    ranked.retain(|(_, index)| {
        let listed = reaches(&rows[*index]);
        for (count, listed) in counts.iter_mut().zip(listed) {
            *count += usize::from(listed);
        }
        listed[reach.index()]
    });
    if let Some(kept) = kept.filter(|(_, index)| reaches(&rows[*index])[reach.index()]) {
        // Only here: looking elsewhere lists the rows anew, without it.
        counts[reach.index()] += 1;
        ranked.push(kept);
    }
    // Stable O(N) counting/bucket sort over the 9 Fit variants, keeping
    // equally good matches newest first.
    let mut bucket_counts = [0usize; FIT_BUCKETS];
    for &(fit, _) in &ranked {
        bucket_counts[fit_bucket(fit)] += 1;
    }
    let mut offsets = [0usize; FIT_BUCKETS];
    let mut sum = 0usize;
    for bucket in 0..FIT_BUCKETS {
        offsets[bucket] = sum;
        sum += bucket_counts[bucket];
    }
    let mut visible = vec![0usize; sum];
    let mut fits = vec![Fit::Title; sum];
    for (fit, index) in ranked {
        let bucket = fit_bucket(fit);
        let at = offsets[bucket];
        offsets[bucket] = at + 1;
        visible[at] = index;
        fits[at] = fit;
    }
    (visible, fits, counts)
}

#[cfg(test)]
mod tests;
