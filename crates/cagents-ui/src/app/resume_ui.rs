use super::*;
use crate::account::{
    Account, AccountId,
    probe::conversations::{Listed, Unlisted},
};
use crate::agent::Provider;
use crate::chat;
use crate::model::{ConfirmedQueueSource, ExitedQueueKey};
use crate::persistence::SavedConversation;
use cagents_conversation_history::{self as history, catalog, scan};
use cosmic::iced::futures::StreamExt;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
mod view;

/// Conversations read before the first found ones are listed, so the newest
/// appear at once, and between later listings.
const FIRST_BATCH: usize = 64;
const BATCH: usize = 512;
/// Rows Page Up and Page Down move the selection by.
const PAGE_STEP: usize = 8;
/// A conversation written to this recently may still be running elsewhere.
/// Not said of a conversation an agent lists: whether something holds it is
/// known instead.
const RECENT_MS: i64 = 2 * 60 * 1000;
/// How long what an agent listed is shown without asking it again, so that
/// opening the picker again at once starts no agent. Older, it is still
/// shown at once while the agent is asked again, so a conversation started
/// since appears without waiting on the next opening.
const LISTING_FRESH: std::time::Duration = std::time::Duration::from_secs(10);

#[derive(Default)]
pub(super) struct State {
    pub open: bool,
    generation: u64,
    pub(super) query: String,
    rows: Vec<Row>,
    /// Indices of the rows the query and scope admit, best first.
    visible: Vec<usize>,
    /// How many rows the query admits at each reach, for the scope choice.
    counts: [usize; 3],
    /// The sessions found conversations resume with, and their accounts' names.
    seeds: Arc<[chat::Session]>,
    seed_accounts: Vec<String>,
    /// Where the picker was opened from, and how far beyond it it lists.
    pub(super) scope: Option<Scope>,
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

impl State {
    fn row_at(&self, index: usize) -> Option<&Row> {
        self.visible
            .get(index)
            .and_then(|&index| self.rows.get(index))
    }

    fn selected_index(&self) -> usize {
        self.selected.unwrap_or_default()
    }

    fn selected_row(&self) -> Option<&Row> {
        self.row_at(self.selected_index())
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
    /// closed, and leaves the kept draft where it was.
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
    open: bool,
    /// Whether a process outside this window holds the conversation now, by
    /// its agent's lock on it.
    held: bool,
    /// Where it ran, as the reader knows it: its project, then its branch
    /// or worktree.
    place: String,
    /// What its transcript says, once read.
    summary: Option<Arc<scan::Summary>>,
    bytes: Option<u64>,
    /// What a query is matched against, lowercased once: the title and
    /// place first, each on its own so that where a word falls in one does
    /// not depend on the other, then everything else a reader may remember
    /// it by.
    title_key: String,
    place_key: String,
    content_key: String,
    /// What makes it the conversation it is, for one cagents saved, so a
    /// listing of the same conversation is matched to it.
    identity: Option<Identity>,
    source: Source,
}

enum Source {
    /// A conversation cagents saved, with the launch it was saved with.
    Saved(Box<SavedConversation>),
    /// A conversation found in a provider's history.
    Found(catalog::Found),
    /// A conversation an agent listed, by the seed it resumes with.
    Listed { seed: usize, id: String },
}

impl Row {
    fn saved(entry: SavedConversation, account: String, place: String) -> Self {
        let launch = &entry.session.launch;
        let mut row = Self {
            card: entry.card,
            title: entry.title.clone(),
            provider: launch.provider,
            directory: launch.recipe.working_directory.clone(),
            account,
            updated_at_unix_ms: entry.updated_at_unix_ms,
            open: entry.open,
            held: false,
            place,
            summary: None,
            bytes: None,
            title_key: String::new(),
            place_key: String::new(),
            content_key: String::new(),
            identity: None,
            source: Source::Saved(Box::new(entry)),
        };
        row.index();
        row
    }

    fn found(found: catalog::Found, provider: Provider, account: String, place: String) -> Self {
        let mut row = Self {
            card: CardId::new(),
            title: found.title.clone(),
            provider,
            directory: found.directory().to_path_buf(),
            account,
            updated_at_unix_ms: found.updated_at_unix_ms,
            open: false,
            held: false,
            place,
            summary: Some(found.summary.clone()),
            bytes: Some(found.bytes),
            title_key: String::new(),
            place_key: String::new(),
            content_key: String::new(),
            identity: None,
            source: Source::Found(found),
        };
        row.index();
        row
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
                .unwrap_or_else(|| provider.chat_title().into()),
            provider,
            directory: listed.directory.clone(),
            account,
            updated_at_unix_ms: listed.updated_at_unix_ms.unwrap_or(0),
            open: false,
            held: false,
            place,
            summary: None,
            bytes: None,
            title_key: String::new(),
            place_key: String::new(),
            content_key: String::new(),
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
        self.title_key = self.title.to_lowercase();
        self.place_key = self.place.to_lowercase();
        let summary = self.summary.as_deref();
        self.content_key = [
            self.provider.label(),
            summary
                .and_then(|summary| summary.model.as_deref())
                .unwrap_or_default(),
            summary
                .and_then(|summary| summary.branch.as_deref())
                .unwrap_or_default(),
            &self.account,
            &self.directory.to_string_lossy(),
            summary.map_or("", |summary| summary.asked.as_str()),
            summary
                .and_then(|summary| summary.last_reply.as_deref())
                .unwrap_or_default(),
        ]
        .join("\n")
        .to_lowercase();
    }

    fn model(&self) -> Option<&str> {
        self.summary.as_deref()?.model.as_deref()
    }
}

/// How far beyond where it was opened the picker lists conversations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reach {
    Worktree,
    Project,
    Everywhere,
}

impl Reach {
    const ALL: [Self; 3] = [Self::Worktree, Self::Project, Self::Everywhere];

    fn index(self) -> usize {
        self as usize
    }
}

/// Where the picker was opened from: a project, and the worktree in it.
#[derive(Debug, Clone)]
pub(super) struct Scope {
    pub(super) reach: Reach,
    pub(super) project: String,
    /// The project's repository and worktrees, as configured and as their
    /// providers resolve them.
    pub(super) roots: Vec<PathBuf>,
    pub(super) worktree: Option<WorktreeScope>,
}

#[derive(Debug, Clone)]
pub(super) struct WorktreeScope {
    pub(super) label: String,
    pub(super) roots: Vec<PathBuf>,
    /// Worktrees kept inside this one's directory, which are not it.
    pub(super) nested: Vec<PathBuf>,
}

impl Scope {
    fn admits(&self, reach: Reach, directory: &Path) -> bool {
        match reach {
            Reach::Everywhere => true,
            Reach::Project => self.roots.iter().any(|root| directory.starts_with(root)),
            Reach::Worktree => self.worktree.as_ref().is_some_and(|worktree| {
                worktree
                    .roots
                    .iter()
                    .any(|root| directory.starts_with(root))
                    && !worktree
                        .nested
                        .iter()
                        .any(|nested| directory.starts_with(nested))
            }),
        }
    }

    /// Every directory it looks in.
    fn directories(&self) -> Vec<PathBuf> {
        let mut directories = self.roots.clone();
        if let Some(worktree) = &self.worktree {
            directories.extend(worktree.roots.iter().chain(&worktree.nested).cloned());
        }
        directories
    }

    /// Adds what each directory it looks in resolves to, as the providers
    /// that ran there recorded it.
    fn resolve(&mut self, resolved: &[(PathBuf, PathBuf)]) {
        let extend = |paths: &mut Vec<PathBuf>| {
            for (path, resolved) in resolved {
                if paths.contains(path) && !paths.contains(resolved) {
                    paths.push(resolved.clone());
                }
            }
        };
        extend(&mut self.roots);
        if let Some(worktree) = &mut self.worktree {
            extend(&mut worktree.roots);
            extend(&mut worktree.nested);
        }
    }

    /// The reaches the reader can choose between.
    fn reaches(&self) -> impl Iterator<Item = Reach> + '_ {
        Reach::ALL
            .into_iter()
            .filter(|reach| *reach != Reach::Worktree || self.worktree.is_some())
    }

    fn label(&self, reach: Reach) -> String {
        match reach {
            Reach::Worktree => self
                .worktree
                .as_ref()
                .map_or_else(String::new, |worktree| worktree.label.clone()),
            Reach::Project => self.project.clone(),
            Reach::Everywhere => "Everywhere".into(),
        }
    }
}

/// A directory's own name, or the whole path when it has none.
fn folder_name(directory: &Path) -> String {
    directory.file_name().map_or_else(
        || directory.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}

/// Each path, and the path its provider would have recorded when that
/// differs, such as through a symbolic link. A device's paths are resolved
/// on the device as the picker opens ([`Progress::Resolved`]).
fn with_resolved(paths: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    let remote = crate::device::is_remote();
    paths
        .into_iter()
        .flat_map(|path| {
            let resolved = (!remote)
                .then(|| path.canonicalize().ok())
                .flatten()
                .filter(|resolved| *resolved != path);
            std::iter::once(path).chain(resolved)
        })
        .collect()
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
    Resume(CardId),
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
        "This conversation ran in {}, which no longer exists. Restore that folder to resume it.",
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
    /// no longer exist and what each of `resolve` resolves to there.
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
/// looks in, which a device resolves as its providers record them.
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
        .filter_map(|entry| {
            let launch = &entry.session.launch;
            let key = identity(
                launch.provider,
                launch.session_id.as_deref(),
                &launch.recipe,
            );
            let untitled = entry.title == launch.provider.chat_title();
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
            titles,
            matched,
            read,
        }) {
            break;
        }
    }
    reading.finish();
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
        let keyboard::Event::KeyPressed { key, modifiers, .. } = event else {
            return None;
        };
        let keyboard::Key::Named(key) = key else {
            return None;
        };
        use keyboard::key::Named;
        if *key == Named::Tab && !modifiers.control() && !modifiers.alt() && !modifiers.logo() {
            return Some(self.step_resume_reach(modifiers.shift()));
        }
        if !modifiers.is_empty() {
            return None;
        }
        let state = &mut self.resume_ui;
        let selected = state.selected_index();
        let target = match key {
            Named::ArrowDown => selected + 1,
            Named::ArrowUp => selected.saturating_sub(1),
            Named::PageDown => selected + PAGE_STEP,
            Named::PageUp => selected.saturating_sub(PAGE_STEP),
            _ => return None,
        };
        state.selected = state
            .visible
            .len()
            .checked_sub(1)
            .map(|last| target.min(last));
        Some(self.reveal_resume_selection())
    }

    /// Moves to the next reach, or the previous one, wrapping around.
    fn step_resume_reach(&mut self, backwards: bool) -> Task<Message> {
        let Some(scope) = &self.resume_ui.scope else {
            return Task::none();
        };
        let reaches = scope.reaches().collect::<Vec<_>>();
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
        let selected = state.selected_index();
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
        let project = self.resume_project(directory)?;
        let worktree = project
            .worktrees
            .iter()
            .filter(|worktree| directory.starts_with(&worktree.path))
            .max_by_key(|worktree| worktree.path.components().count())
            .map(|worktree| WorktreeScope {
                label: worktree
                    .branch
                    .clone()
                    .unwrap_or_else(|| folder_name(&worktree.path)),
                roots: with_resolved([worktree.path.clone()]),
                nested: with_resolved(
                    project
                        .worktrees
                        .iter()
                        .filter(|other| {
                            other.path != worktree.path && other.path.starts_with(&worktree.path)
                        })
                        .map(|other| other.path.clone())
                        .chain([worktree.path.join(".worktrees")]),
                ),
            });
        Some(Scope {
            reach: Reach::Project,
            project: project_name,
            roots: with_resolved(roots),
            worktree,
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

    /// Where a conversation ran, as the reader knows it: the project, then
    /// the branch it was on or the worktree it ran in; or its folder's name
    /// outside every open project.
    fn resume_place(&self, directory: &Path, branch: Option<&str>) -> String {
        let Some(project) = self.resume_project(directory) else {
            return folder_name(directory);
        };
        let worktree = project
            .worktrees
            .iter()
            .filter(|worktree| directory.starts_with(&worktree.path))
            .max_by_key(|worktree| worktree.path.components().count());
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

    /// The open project `directory` belongs to.
    fn resume_project(&self, directory: &Path) -> Option<&sidebar::SidebarProject> {
        let (id, _, _) = self.project_for_directory(directory)?;
        self.sidebar_model
            .projects
            .iter()
            .find(|project| project.id == id)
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
                roots: with_resolved([directory.clone()]),
                worktree: None,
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
        let state = &mut self.resume_ui;
        state.cancel.store(true, Ordering::Relaxed);
        if let Some(indexer) = state.indexer.take() {
            indexer.abort();
        }
        state.open = true;
        state.generation = state.generation.wrapping_add(1);
        state.query.clear();
        state.rows.clear();
        state.visible.clear();
        state.seeds = Arc::from([]);
        state.seed_accounts.clear();
        state.seed_homes.clear();
        state.ask_agents_when_writable = false;
        state.asking.clear();
        state.hidden = None;
        state.scope = scope;
        state.missing.clear();
        state.counts = [0; 3];
        state.replace = None;
        state.asked_from = None;
        state.error = None;
        state.withdrawn = None;
        state.indexing = Some((0, 0));
        state.results.reset();
        state.selected = None;
        let generation = state.generation;
        state.cancel = Arc::default();
        let cancel = state.cancel.clone();
        let store = self.session.as_ref().map(SessionRuntime::operation_store);
        let current = self.durable.cards.clone();
        let recovery_rows: Vec<_> = self
            .durable
            .kept_chat_drafts
            .iter()
            .filter_map(|(id, draft)| {
                if let Some(proof) = draft.confirmed_waiting.as_ref() {
                    let key = proof.receipt_key();
                    if !draft.waiting.is_empty()
                        && !key.is_some_and(|key| self.returned_chat_queue(*id, key))
                    {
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
                        return Some((entry, key));
                    }
                }
                draft.returned_terminal?;
                self.kept_chat_entry(*id)
                    .filter(|entry| entry.session.launch.session_id.is_some())
                    .map(|entry| (entry, None))
            })
            .collect();
        let accounts = self.resume_catalog_accounts();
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
        let resolve = if remote {
            self.resume_ui
                .scope
                .as_ref()
                .map(Scope::directories)
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let (sender, receiver) = async_channel::bounded(2);
        let spawned = std::thread::Builder::new()
            .name("resume-index".into())
            .spawn(move || {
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
                    for card in &current {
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
                }
                let recovery_ids: HashSet<_> =
                    recovery_rows.iter().map(|(row, _)| row.card).collect();
                if !recovery_rows.is_empty() {
                    if saved.is_err() {
                        saved = Ok(Vec::new());
                    }
                    let entries = saved.as_mut().expect("recovery rows provide a catalog");
                    entries.retain(|entry| !recovery_ids.contains(&entry.card));
                    entries.extend(recovery_rows.into_iter().map(|(row, _)| row));
                }
                let seeds = accounts
                    .into_iter()
                    .filter_map(|account| {
                        let seed = chat::fresh_session(
                            account.provider,
                            TerminalId::new(),
                            directory.clone(),
                            &account,
                        )
                        .ok()?;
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
            });
        if let Err(error) = spawned {
            self.resume_ui.error = Some(format!("Could not look for conversations: {error}"));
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
        Some(Task::batch([
            iced::widget::operation::focus(focus_id()).map(cosmic::Action::App),
            indexer,
        ]))
    }

    pub(super) fn update_resume(&mut self, action: Action) -> Task<Message> {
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
                // the picker.
                self.resume_ui.loading = false;
                self.resume_ui.generation = self.resume_ui.generation.wrapping_add(1);
                if let Some(target) = self.nested_modal_focus_target() {
                    return iced::widget::operation::focus(target).map(cosmic::Action::App);
                }
                self.workspace
                    .focused()
                    .map_or_else(Task::none, |card| self.focus_pane_keyboard(card))
            }
            Action::Query(query) => {
                self.resume_ui.query = query;
                self.refilter_resume();
                self.reveal_resume_selection()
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
                }
                Task::none()
            }
            Action::Scrolled { offset, viewport } => {
                self.resume_ui.results.reported(offset, viewport);
                Task::none()
            }
            Action::Indexed(generation, progress) => {
                if !self.resume_ui.open || generation != self.resume_ui.generation {
                    return Task::none();
                }
                self.resume_indexed(progress)
            }
            Action::Listed(listened) => self.resume_listed(*listened),
            Action::Resume(card) => {
                if !self.resume_ui.open || self.refuse_busy_resume() {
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
        let state = &mut self.resume_ui;
        if !state.open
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
                "The selected device changed before this conversation opened. Choose it again.",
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
        let Some(entry) = self.resume_row_entry(row) else {
            self.resume_error("This conversation can no longer be resumed.");
            return Task::none();
        };
        let read_history = entry.session.launch.reads_history_once_gone()
            && self.resume_ui.missing.contains(&row.directory);
        self.resume_saved_conversation_with_intent(entry, read_history)
    }

    fn resume_row_entry(&self, row: &Row) -> Option<SavedConversation> {
        let session = match &row.source {
            // Resumed under the title it is listed by.
            Source::Saved(entry) => {
                return Some(SavedConversation {
                    title: row.title.clone(),
                    ..SavedConversation::clone(entry)
                });
            }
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
                tasks.push(self.complete_resume(completion));
            } else {
                self.cancel_held_resume(completion.operation());
            }
        }
        if std::mem::take(&mut self.resume_ui.ask_agents_when_writable) && self.resume_ui.open {
            let selected = self.resume_ui.selection_to_keep();
            tasks.push(self.ask_agents());
            self.resume_rows_changed(selected);
        }
        Task::batch(tasks)
    }

    fn cancel_held_resume(&mut self, operation: ResumeOperation) {
        if !self.resume_completion_current(&operation) {
            return;
        }
        const CHANGED: &str = "The workspace changed. Try reopening the conversation again.";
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
        let selected = self.resume_ui.selection_to_keep();
        let mut asking = Task::none();
        match progress {
            Progress::Saved {
                entries,
                seeds,
                homes,
                error,
            } => {
                let accounts = seeds
                    .iter()
                    .map(|seed| self.resume_account_label(seed))
                    .collect();
                let asked_from = self.resume_ui.asked_from;
                let mut rows = Vec::with_capacity(entries.len());
                for (entry, identity) in entries {
                    if Some(entry.card) == asked_from {
                        self.resume_ui.hidden = Some(identity);
                        continue;
                    }
                    let account = self.resume_account_label(&entry.session);
                    let place =
                        self.resume_place(&entry.session.launch.recipe.working_directory, None);
                    let mut row = Row::saved(entry, account, place);
                    // The store keeps the conversation's own title; the
                    // name given its pane shows instead.
                    if let Some(name) = self.given_pane_name(row.card) {
                        row.title = name.to_owned();
                        row.index();
                    }
                    row.identity = Some(identity);
                    rows.push(row);
                }
                let state = &mut self.resume_ui;
                state.seeds = seeds;
                state.seed_accounts = accounts;
                state.seed_homes = homes;
                state.error = error;
                state.rows.extend(rows);
                asking = self.ask_agents();
            }
            Progress::Finished => self.resume_ui.indexing = None,
            Progress::Counted(total) => {
                let state = &mut self.resume_ui;
                state.indexing = (total > 0).then_some((0, total));
            }
            Progress::Missing(directories) => {
                self.resume_ui.missing.extend(directories);
                return Task::none();
            }
            Progress::Resolved(resolved) => {
                if let Some(scope) = &mut self.resume_ui.scope {
                    scope.resolve(&resolved);
                }
                // The matches are recounted below, keeping the choice.
            }
            Progress::Failed(error) => {
                let state = &mut self.resume_ui;
                state.error = Some(match state.error.take() {
                    Some(earlier) => format!("{earlier} {error}"),
                    None => error,
                });
                state.indexing = None;
            }
            Progress::Found {
                conversations,
                titles,
                matched,
                read,
            } => {
                let titles = titles
                    .into_iter()
                    .filter(|(card, _)| self.given_pane_name(*card).is_none())
                    .collect::<HashMap<_, _>>();
                // Saved conversations learn what their transcripts say.
                let matched = matched
                    .into_iter()
                    .map(|(card, found)| {
                        let place =
                            self.resume_place(found.directory(), found.summary.branch.as_deref());
                        (card, (found, place))
                    })
                    .collect::<HashMap<_, _>>();
                for row in &mut self.resume_ui.rows {
                    let Some((found, place)) = matched.get(&row.card) else {
                        continue;
                    };
                    if let Some(title) = titles.get(&row.card) {
                        row.title.clone_from(title);
                    }
                    row.summary = Some(found.summary.clone());
                    row.bytes = Some(found.bytes);
                    row.place.clone_from(place);
                    row.index();
                }
                let mut rows = Vec::with_capacity(conversations.len());
                for found in conversations {
                    let Some(seed) = self.resume_ui.seeds.get(found.seed) else {
                        continue;
                    };
                    let provider = seed.launch.provider;
                    let account = self.resume_ui.seed_accounts[found.seed].clone();
                    let place =
                        self.resume_place(found.directory(), found.summary.branch.as_deref());
                    rows.push(Row::found(found, provider, account, place));
                }
                let state = &mut self.resume_ui;
                state.rows.extend(rows);
                state.indexing = state
                    .indexing
                    .map(|(_, total)| (read, total))
                    .filter(|(read, total)| read < total);
            }
        }
        self.resume_rows_changed(selected);
        asking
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
                        Err(
                            "The device's agents weren't asked for their conversations. Open \
                             Resume again."
                                .to_owned(),
                        )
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
        let selected = state.selection_to_keep();
        self.apply_listing(seed, &listing);
        self.resume_rows_changed(selected);
        Task::none()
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
                let renamed = self
                    .given_pane_name(self.resume_ui.rows[index].card)
                    .is_some();
                let row = &mut self.resume_ui.rows[index];
                if let Some(title) = listed.title.as_ref().filter(|_| !renamed) {
                    row.title.clone_from(title);
                }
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
            row.held = held;
            rows.push(row);
        }
        let state = &mut self.resume_ui;
        state.missing.extend(listing.missing.iter().cloned());
        state.rows.extend(rows);
    }

    /// Orders and filters the rows again, restoring a choice made before the change.
    fn resume_rows_changed(&mut self, selected: Option<Selection>) {
        let state = &mut self.resume_ui;
        // Stable, so rows already listed keep their order among equals.
        state
            .rows
            .sort_by_key(|row| std::cmp::Reverse(row.updated_at_unix_ms));
        let (visible, counts) = resume_matches(&state.rows, &state.query, state.scope.as_ref());
        state.visible = visible;
        state.counts = counts;
        state.selected = selected.and_then(|selection| {
            let visible_rows = || state.visible.iter().map(|&index| &state.rows[index]);
            visible_rows()
                .position(|row| row.card == selection.card)
                .or_else(|| {
                    let identity = selection.listed_identity.as_ref()?;
                    visible_rows().position(|row| row.identity.as_ref() == Some(identity))
                })
        });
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
                        format!("Sign in to {agent} to list its conversations here.")
                    }
                    Unlisted::Failed if listing.conversations.is_empty() => {
                        format!("{agent} did not list its conversations. Open this again to retry.")
                    }
                    Unlisted::Failed => format!(
                        "{agent} did not list its conversations, so these are the ones it listed before."
                    ),
                })
            })
            .fold(Vec::new(), |mut lines, line| {
                // An unreachable device is said once, not once per agent,
                // nor again beside the listing's own failure.
                if !lines.contains(&line)
                    && !state.error.as_ref().is_some_and(|error| error.contains(&line))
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
        let (visible, counts) = resume_matches(&state.rows, &state.query, state.scope.as_ref());
        state.visible = visible;
        state.counts = counts;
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
        self.durable
            .cards
            .iter()
            .find(|card| {
                accepts(card)
                    && card.existence.is_open()
                    && !self.chat_awaiting_admission(card.id)
                    // A closed pane a shared view put back, kept out of sight
                    // until it goes, holds nothing to go to.
                    && !self.returned_close_is_hidden(card.id)
                    && match &card.kind {
                        CardKind::Chat(current) => same_conversation(current, session),
                        CardKind::Terminal(terminal) => chat_ui::conversion(terminal)
                            .is_ok_and(|current| {
                                same_conversation(&current, session)
                                    // A finished terminal cannot display this saved history
                                    // in the read-only strip for its removed checkout.
                                    && !(terminal_ended(terminal)
                                        && !crate::device::is_remote()
                                        && !session.native_continuity.retains_provider()
                                        && session.launch.needs_read_only_history())
                            }),
                        _ => false,
                    }
            })
            .map(|card| card.id)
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
        let draft = self.durable.kept_chat_drafts.get(&card)?;
        if draft.is_empty()
            || unix_millis().saturating_sub(draft.closed_at_unix_ms)
                > crate::model::KeptChatDraft::RETENTION_MS
        {
            return None;
        }
        let state = self
            .card_state(card)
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
            self.status = Some(TransientNotice::warning(
                "The chat’s folder is gone. Open a workspace, then use Reopen closed pane to recover its unsent work there.",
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
                Reply::ProjectNavigation(navigation) => Ok(navigation.repository),
                _ => Err("Unexpected device response".into()),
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
            self.resume_error("The workspace changed. Try reopening the draft again.");
            return Task::none();
        }
        match result {
            Ok(path) if path == recovery.destination => {}
            Ok(_) => {
                self.resume_error("The device workspace now points to a different directory.");
                return Task::none();
            }
            Err(error) => {
                self.resume_error(&format!("Could not open the device workspace. {error}"));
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
        let proof = draft.confirmed_waiting.as_ref()?;
        (!draft.waiting.is_empty()
            && proof.source == entry.session
            && !proof
                .receipt_key()
                .is_some_and(|key| self.returned_chat_queue(entry.card, key)))
        .then_some(proof)
    }

    fn refuse_busy_resume(&mut self) -> bool {
        if !self.resume_ui.loading {
            return false;
        }
        let error = "A conversation is already opening. Wait for it to open, then try again.";
        self.resume_error(error);
        if self.resume_ui.open {
            // The first request can close the picker before its error is drawn.
            self.status = Some(TransientNotice::error(error));
        }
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
        entry: SavedConversation,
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
        if let Some(card) = self.existing_conversation_card_where(&entry.session, |card| {
            let CardKind::Chat(session) = &card.kind else {
                return true;
            };
            !recover_draft
                || !self.durable.local_only_cards.contains(&card.id)
                || !(self.reopen_awaits_stop_for_history(card.id)
                    || self.chat_only_holds_history(card.id, session))
        }) {
            return self.reveal_resume_card(card, &entry.session);
        }
        let local_pending = self.chat_awaiting_admission(entry.card)
            && matches!(self.card_state(entry.card).map(|card| &card.kind),
                Some(CardKind::Chat(session)) if session == &entry.session);
        // Its own closed pane, kept out of sight while it goes, is not the
        // conversation open elsewhere.
        let returned = self.returned_close_is_hidden(entry.card);
        if entry.open && !local_pending && !returned {
            self.resume_error("This conversation is open outside this window. Return to its original window before resuming.");
            return Task::none();
        }
        if let Some(task) = self.defer_retiring_conversation(&entry, read_history) {
            return task;
        }
        // A conversation still stopping after its pane closed reopens on a
        // pane put in place now, which attaches once it has stopped rather
        // than beside the provider being ended.
        if let Some(task) = self.reopen_while_closing(&entry, read_history) {
            return task;
        }
        let session = &entry.session;
        if read_history {
            let reader = history_reader(entry.session.clone());
            return self.place_resumed_conversation(entry, reader, None, true).1;
        }
        if self.directory_gone(&session.launch.recipe.working_directory) {
            if self.kept_chat_entry(entry.card).is_some() {
                return self.recover_kept_chat_in_active_workspace(entry);
            }
            self.resume_error(&missing_directory(session));
            return Task::none();
        }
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
        if revealed {
            self.close_resume();
        } else {
            self.report_conversation_scope_refusal();
        }
        task
    }

    /// Selects where the open `card` is and focuses it.
    pub(super) fn reveal_conversation_card(
        &mut self,
        card: CardId,
        session: &chat::Session,
    ) -> (bool, Task<Message>) {
        // The conversation is already open: going to it is navigation.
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
        if !selected || !self.workspace.order().any(|id| id == card) {
            return (false, scope);
        }
        (
            true,
            Task::batch([
                scope,
                self.check_saved_reopened_queue_scope(card),
                cosmic::task::message(Message::FocusCard(card)),
            ]),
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
        if let Some(account) = account
            && self.restore_attested_reopened_queues(card, recipient, account)
        {
            self.persist();
        }
        Task::batch(
            releases
                .into_iter()
                .map(|release| self.release_saved_direct_queue(card, Some(release))),
        )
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
                    return Err(
                        "The selected service changed while reopening this conversation".into(),
                    );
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
                            return Err(crate::control::ControlError::Connect(error).to_string());
                        }
                    }
                    Err(error) => return Err(error.to_string()),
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
                        Err(error) => return Err(error.to_string()),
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
                    Err(error) => (None, Err(error.to_string())),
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
                    "The service did not prepare this exact saved conversation. Its original identity was retained.",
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
                    "Close the terminal or switch it to native chat, then retry to recover the queued messages.",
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
        let (_, reveal) = self.reveal_conversation_card(existing, session);
        let close = if self.workspace.order().any(|id| id == card) {
            self.close_card_unasked(card)
        } else {
            self.retire_offstrip_card(card)
        };
        Task::batch([reveal, close])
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

    /// Puts a pane in place beside `beside` for `session`, as a reopen does
    /// while the service prepares it.
    #[cfg(test)]
    pub(super) fn place_reopening_beside(
        &mut self,
        beside: CardId,
        session: chat::Session,
    ) -> CardId {
        let reopening = Reopening {
            attempt: 0,
            entry: SavedConversation {
                card: CardId::new(),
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
        let (selected, scope) = self.enter_resumed_conversation_home(entry.card, &session);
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
        let user_title = self.chrome_ui.user_titles.get(&entry.card).cloned();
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
        let draft_from =
            (claims_draft && self.reclaim_kept_draft(entry.card)).then_some(entry.card);
        let title = entry.title.clone();
        let unstarted = session.is_unstarted();
        let source = entry.session.id;
        let reopening = attempt.map(|attempt| Reopening {
            attempt,
            entry,
            stage: ReopenStage::Preparing,
            pending_reader: read_history.then(|| Box::new(session.clone())),
            direct_history: false,
        });
        let (card, insert) = self.insert_resumed_chat_card(
            session,
            replace,
            user_title,
            draft_from,
            reopening,
            read_history,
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
        (
            card,
            Task::batch([
                insert,
                discard,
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
            self.resume_error(
                "The channel changed while reopening. Select the conversation again.",
            );
            return Task::none();
        }
        self.complete_resume(ResumeCompletion::Channel(
            Box::new(entry),
            generation,
            replace,
            read_history,
        ))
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
        let error = self.status.as_ref().map_or_else(
            || "Could not open this conversation's workspace.".into(),
            |notice| notice.message.clone(),
        );
        self.resume_error(&error);
    }

    /// Closes the picker and stops indexing. Focus is left to whatever the
    /// caller shows next.
    pub(super) fn close_resume(&mut self) {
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
        state.visible = Vec::new();
        state.selected = None;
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
            self.status = Some(TransientNotice::error(error));
        }
    }
}

/// Why a listed conversation left the list, naming it, since its row is no
/// longer there to point at. The header says which file to restore.
fn missing_transcript_withdrawn(title: &str) -> String {
    format!("“{title}” can't be resumed because its saved Claude transcript is missing.")
}

/// Indices of the rows matching `query` within `scope`.
/// The rows `query` matches, best first, among those `scope` admits, and how
/// many it matches at each reach. Every word is looked for on its own: in
/// the title and place, where a loose match counts, or anywhere in what was
/// said, where it must appear whole.
fn resume_matches(rows: &[Row], query: &str, scope: Option<&Scope>) -> (Vec<usize>, [usize; 3]) {
    let query = query.trim().to_lowercase();
    let words = query.split_whitespace().collect::<Vec<_>>();
    let mut counts = [0; 3];
    let mut ranked = rows
        .iter()
        .enumerate()
        .filter_map(|(index, row)| {
            let score = words.iter().try_fold(0, |total, word| {
                let named = [&row.title_key, &row.place_key]
                    .into_iter()
                    .filter_map(|key| crate::search_match::score(key, word))
                    .min();
                let score = match named {
                    // A loose title match is weaker than the word itself
                    // anywhere in the conversation.
                    Some(score) if score < 4_000 => score,
                    loose => {
                        if row.content_key.contains(word) {
                            3_999
                        } else {
                            loose? + 1_000
                        }
                    }
                };
                Some(total + score)
            })?;
            let Some(scope) = scope else {
                counts[Reach::Everywhere.index()] += 1;
                return Some((score, index));
            };
            for reach in Reach::ALL {
                if scope.admits(reach, &row.directory) {
                    counts[reach.index()] += 1;
                }
            }
            scope
                .admits(scope.reach, &row.directory)
                .then_some((score, index))
        })
        .collect::<Vec<_>>();
    // Stable, so equally good matches stay newest first.
    ranked.sort_by_key(|(score, _)| *score);
    (ranked.into_iter().map(|(_, index)| index).collect(), counts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use view::{resume_reaches, resume_warning};

    /// As a scan finds conversations, the counts climb, and the segments
    /// keep their place rather than shuffling along the bar.
    #[test]
    fn climbing_counts_keep_the_reach_segments_in_place() {
        use cosmic::iced::advanced::{layout, widget::Tree};
        let scope = Scope {
            reach: Reach::Project,
            project: "project".into(),
            roots: Vec::new(),
            worktree: Some(WorktreeScope {
                label: "fix-auth".into(),
                roots: Vec::new(),
                nested: Vec::new(),
            }),
        };
        let segments = |counts: [usize; 3]| {
            let mut bar = resume_reaches(&scope, &counts);
            let renderer = crate::app::tests::headless_renderer();
            let mut tree = Tree::new(bar.as_widget());
            let node = bar.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(iced::Size::ZERO, iced::Size::new(900.0, 80.0)),
            );
            // The bar and each segment in it; a segment's label and count
            // center in the room it keeps, so they may move within it.
            let segments: Vec<iced::Rectangle> = node
                .children()
                .iter()
                .flat_map(|bar| bar.children().iter().map(layout::Node::bounds))
                .collect();
            assert_eq!(segments.len(), 3, "{counts:?}");
            (node.size(), segments)
        };
        let first = segments([1, 4, 9]);
        for counts in [[12, 40, 98], [120, 400, 999]] {
            assert_eq!(segments(counts), first, "{counts:?}");
        }
    }

    /// A conversation saved while cagents exported Claude's default home and
    /// the same conversation found under a launch that leaves the CLI to
    /// resolve it are one listing, kept in one history.
    #[test]
    fn exporting_the_default_home_or_not_lists_one_conversation() {
        let mut exported = LaunchRecipe::shell("/w".into()).unwrap();
        exported.environment.insert("HOME".into(), "/home/a".into());
        let mut resolved = exported.clone();
        exported
            .environment
            .insert("CLAUDE_CONFIG_DIR".into(), "/home/a/.claude".into());
        resolved.environment.remove("CLAUDE_CONFIG_DIR");
        assert_eq!(
            identity(Provider::Claude, Some("id"), &exported),
            identity(Provider::Claude, Some("id"), &resolved)
        );
        let mut other = exported.clone();
        other
            .environment
            .insert("CLAUDE_CONFIG_DIR".into(), "/home/a/work".into());
        assert_ne!(
            identity(Provider::Claude, Some("id"), &other),
            identity(Provider::Claude, Some("id"), &resolved)
        );
    }

    fn saved(directory: &Path) -> SavedConversation {
        let mut session = chat::fresh_session(
            Provider::Claude,
            TerminalId::new(),
            directory.into(),
            &crate::account::Account::system(Provider::Claude),
        )
        .unwrap();
        session.launch.session_id = Some("f0e49307-af96-4edd-b23f-60b185fe4fea".into());
        // A saved conversation that ran carries the proof of its last start.
        session.proof = Some(crate::model::HostSessionProof {
            host_session_id: "saved-owner".into(),
            boot_id: "fixture-boot".into(),
            host_incarnation: "saved-incarnation".into(),
        });
        SavedConversation {
            card: CardId::new(),
            title: "Review peripheral Rust modules".into(),
            session,
            open: false,
            updated_at_unix_ms: 1,
        }
    }

    /// A picker listing one Claude conversation discovered at a real path and
    /// one saved conversation, as indexing would leave them.
    fn discovered_claude_picker() -> (Cagents, tempfile::TempDir, PathBuf, CardId, CardId) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("discovered.jsonl");
        std::fs::write(&path, "fixture transcript").unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.resume_ui.open = true;
        let row = Row::found(
            catalog::Found {
                seed: 0,
                path: path.clone(),
                title: "Discovered conversation".into(),
                summary: Arc::new(scan::Summary {
                    directory: directory.path().into(),
                    ..Default::default()
                }),
                bytes: 10,
                titled: true,
                named: true,
                updated_at_unix_ms: 2,
            },
            Provider::Claude,
            "Fixture".into(),
            "Project".into(),
        );
        let discovered = row.card;
        let saved = Row::saved(saved(directory.path()), "Fixture".into(), "Project".into());
        let retained = saved.card;
        app.resume_ui.rows = vec![row, saved];
        app.refilter_resume();
        (app, directory, path, discovered, retained)
    }

    /// Chooses `card` and returns the transcript check's receipt.
    async fn check_transcript(app: &mut Cagents, card: CardId) -> Action {
        let check = app.update_resume(Action::Resume(card));
        assert!(app.resume_ui.loading);
        let mut replies = iced::runtime::task::into_stream(check).unwrap();
        let Some(iced::runtime::Action::Output(cosmic::Action::App(Message::ResumeConversation(
            reply @ Action::TranscriptChecked { .. },
        )))) = replies.next().await
        else {
            panic!("choosing a discovered Claude row checks its transcript");
        };
        reply
    }

    #[tokio::test]
    async fn a_present_claude_transcript_resumes_its_row() {
        let (mut app, _directory, _path, discovered, _) = discovered_claude_picker();
        let reply = check_transcript(&mut app, discovered).await;
        assert!(matches!(
            reply,
            Action::TranscriptChecked { missing: false, .. }
        ));
        drop(app.update_resume(reply));
        assert!(app.resume_ui.transcript_check.is_none());
        assert!(app.resume_ui.withdrawn.is_none());
        assert!(
            app.resume_ui.rows.iter().any(|row| row.card == discovered),
            "a present transcript keeps its row"
        );
        assert!(
            app.resume_ui
                .error
                .as_deref()
                .is_none_or(|error| !error.contains("transcript is missing")),
            "{:?}",
            app.resume_ui.error
        );
    }

    #[tokio::test]
    async fn a_removed_claude_transcript_withdraws_only_its_discovered_row() {
        let (mut app, _directory, path, discovered, retained) = discovered_claude_picker();
        std::fs::remove_file(&path).unwrap();
        let reply = check_transcript(&mut app, discovered).await;
        assert!(matches!(
            reply,
            Action::TranscriptChecked { missing: true, .. }
        ));
        let old = reply.clone();
        drop(app.update_resume(reply));
        assert!(app.resume_ui.open);
        assert!(!app.resume_ui.loading);
        assert_eq!(app.resume_ui.rows.len(), 1);
        assert_eq!(app.resume_ui.rows[0].card, retained);
        assert_eq!(
            app.resume_ui.error.as_deref(),
            Some(missing_transcript_withdrawn("Discovered conversation").as_str())
        );
        assert_eq!(app.resume_ui.withdrawn.as_ref(), Some(&path));
        assert!(app.card_state(discovered).is_none());

        drop(app.update_resume(Action::Close));
        app.resume_ui.open = true;
        app.resume_ui.error = None;
        drop(app.update_resume(old));
        assert!(
            app.resume_ui.error.is_none(),
            "a closed picker does not accept an old receipt"
        );
    }

    /// Delivers `entries` to an open picker as indexing would.
    fn list(app: &mut Cagents, generation: u64, entries: Vec<SavedConversation>) {
        let _ = app.update_resume(Action::Indexed(
            generation,
            Progress::saved(entries, Vec::new()),
        ));
        let _ = app.update_resume(Action::Indexed(generation, Progress::Counted(0)));
    }

    /// A saved conversation the service must prepare: its retained actor
    /// either still runs or has ended.
    fn retained(directory: &Path) -> SavedConversation {
        let mut entry = saved(directory);
        entry.session.native_continuity =
            chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
        assert!(entry.session.has_valid_native_continuity());
        entry
    }

    /// The reconnect-only successor the daemon allocates for the ended actor
    /// of `source`, never another retained actor.
    fn successor(source: &chat::Session) -> chat::Session {
        let mut prepared = source.clone();
        prepared.reset_owned_codex_listener();
        prepared.id = TerminalId::new();
        prepared.proof = None;
        prepared.terminal = None;
        prepared.native_continuity = chat::NativeContinuity::ReconnectOnly;
        prepared
    }

    fn exited_queue(messages: impl Into<Vec<chat::QueuedMessage>>) -> Arc<chat::ExitedQueue> {
        Arc::new(chat::ExitedQueue {
            messages: messages.into(),
            account_scope: Some([7; 32]),
            confirmed_session: Some("f0e49307-af96-4edd-b23f-60b185fe4fea".into()),
        })
    }

    fn answer_queue_scope(app: &mut Cagents, card: CardId, account: Option<[u8; 32]>) {
        let CardKind::Chat(session) = app.card_state(card).unwrap().kind.clone() else {
            panic!("the receiver is a native chat");
        };
        let attempt = app.resume_ui.queue_queries[&card];
        drop(app.update_resume(Action::QueueRecipientScope(
            card,
            attempt,
            Box::new(session),
            account,
            Vec::new(),
        )));
    }

    fn prepared_answer(
        card: CardId,
        attempt: u64,
        result: Result<Option<Box<chat::Session>>, String>,
    ) -> Action {
        Action::Prepared(card, attempt, result, None)
    }

    #[test]
    fn a_removed_device_worktree_draft_survives_reload_and_waits_for_a_current_destination() {
        const CHILD: &str = "CAGENTS_TEST_REMOVED_DEVICE_DRAFT";
        const TEST: &str = "app::resume_ui::tests::a_removed_device_worktree_draft_survives_reload_and_waits_for_a_current_destination";
        if std::env::var_os(CHILD).is_none() {
            let root = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture"])
                .env(CHILD, "1")
                .env("XDG_CONFIG_HOME", root.path().join("config"))
                .env("XDG_DATA_HOME", root.path().join("data"))
                .output()
                .unwrap();
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        crate::device::save(crate::device::Device {
            name: "draft-device".into(),
            host: "fixture-device".into(),
            executable: "cagents".into(),
        })
        .unwrap();
        crate::device::select(Some("draft-device")).unwrap();

        let directory = tempfile::tempdir().unwrap();
        let source = saved(directory.path());
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let durable = Arc::make_mut(&mut app.durable);
        durable.cards.push(CardState {
            id: source.card,
            generation: durable.generation,
            title: source.title.clone(),
            width_fraction: 0.5,
            existence: project_ui::removed_existence(project_ui::WORKTREE_REMOVED),
            kind: CardKind::Chat(source.session.clone()),
        });
        let draft = crate::model::KeptChatDraft {
            text: "Recover the draft from the deleted checkout".into(),
            attachments: vec![chat::Attachment::file("/device/shared-note.txt")],
            closed_at_unix_ms: unix_millis(),
            ..Default::default()
        };
        durable.kept_chat_drafts.insert(source.card, draft.clone());
        let snapshot = app.persistent_workspace();
        let database = directory.path().join("device-window.sqlite");
        let boot = crate::model::BootId::new("fixture-boot");
        let store = crate::persistence::StateStore::open(&database, boot.clone()).unwrap();
        store
            .save_workspace(
                &snapshot,
                crate::persistence::SnapshotBase {
                    workspace: 0,
                    cards: &std::collections::BTreeMap::new(),
                },
            )
            .unwrap();
        drop(store);
        drop(app);

        let store = crate::persistence::StateStore::open(&database, boot).unwrap();
        let read = store.load_workspace(snapshot.id, None).unwrap().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.workspace = Cagents::rebuild_workspace(&read);
        app.chat_ui = chat_ui::State::for_workspace(&read);
        app.durable = Arc::new(read);
        let reopen = |app: &mut Cagents| {
            drop(app.run_workspace_command(
                crate::workspace_widget::GlobalShortcut::ReopenPane,
                keyboard::Modifiers::empty(),
            ));
            let recovery = app.resume_ui.kept_draft_recovery.as_ref().unwrap();
            assert_eq!(recovery.entry.card, source.card);
            assert_eq!(app.durable.kept_chat_drafts[&source.card], draft);
            recovery.attempt
        };

        let local_only = directory.path().join("local-only");
        std::fs::create_dir(&local_only).unwrap();
        app.active_workspace = Some(local_only);
        let first = reopen(&mut app);
        drop(app.update_resume(Action::KeptDraftDirectory(
            first,
            Err("the device directory does not exist".into()),
        )));
        assert_eq!(app.durable.kept_chat_drafts[&source.card], draft);

        let remote_only = directory.path().join("device-only");
        app.active_workspace = Some(remote_only.clone());
        let second = reopen(&mut app);
        app.workspace_view_generation = app.workspace_view_generation.wrapping_add(1);
        drop(app.update_resume(Action::KeptDraftDirectory(second, Ok(remote_only.clone()))));
        assert_eq!(app.durable.kept_chat_drafts[&source.card], draft);

        let third = reopen(&mut app);
        drop(app.update_resume(Action::KeptDraftDirectory(second, Ok(remote_only.clone()))));
        assert_eq!(app.durable.kept_chat_drafts[&source.card], draft);
        drop(app.update_resume(Action::KeptDraftDirectory(third, Ok(remote_only.clone()))));

        let recovered = app.workspace.focused().unwrap();
        assert_ne!(recovered, source.card);
        let CardKind::Chat(session) = &app.card_state(recovered).unwrap().kind else {
            panic!("the recovered pane is a chat draft");
        };
        assert!(session.is_unstarted());
        assert_eq!(session.launch.recipe.working_directory, remote_only);
        assert!(!remote_only.exists());
        assert!(!app.chat_start_pending(recovered));
        assert_eq!(
            app.chat_composer_text(recovered).as_deref(),
            Some(draft.text.as_str())
        );
        let saved = app.persistent_workspace();
        assert_eq!(saved.chat_drafts[&recovered], draft.text);
        assert_eq!(saved.chat_draft_attachments[&recovered], draft.attachments);
        assert!(!saved.kept_chat_drafts.contains_key(&source.card));
        assert_eq!(
            app.card_state(source.card).unwrap().kind,
            CardKind::Chat(source.session)
        );
    }

    /// The pane put in place for a reopen, and the attempt it waits on.
    fn reopening(app: &Cagents) -> (CardId, u64) {
        let card = app.workspace.focused().expect("the reopened pane");
        (card, app.resume_ui.reopening[&card].attempt)
    }

    fn hold_workspace(app: &mut Cagents) {
        app.set_workspace_reopening(Some(
            crate::app::shared_views::WorkspaceReopening::Unverified,
        ));
    }

    #[test]
    fn a_resume_selection_waits_without_replacing_or_closing_a_pane() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let entry = retained(directory.path());
        app.resume_ui.open = true;
        list(&mut app, 0, vec![entry.clone()]);
        hold_workspace(&mut app);
        let cards = app.durable.cards.len();
        let focused = app.workspace.focused();
        app.resume_ui.replace = focused;
        assert!(!app.resume_row_admitted(&app.resume_ui.rows[0]));
        for action in [Action::Resume(entry.card), Action::Submit] {
            assert_eq!(app.update_resume(action).units(), 0);
            assert!(app.resume_ui.open);
            assert_eq!(app.resume_ui.replace, focused);
            assert_eq!(app.workspace.focused(), focused);
            assert_eq!(app.durable.cards.len(), cards);
            assert!(app.resume_ui.reopening.is_empty());
        }
    }

    #[test]
    fn a_resume_selection_can_reveal_the_existing_reader_while_held() {
        use super::super::chat_ui::tests::live_chat_in;

        let directory = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat_in(
            &mut app,
            Provider::Claude,
            directory.path(),
            Some("f0e49307-af96-4edd-b23f-60b185fe4fea"),
        );
        let mut entry = saved(directory.path());
        let CardKind::Chat(session) = &app.card_state(card).unwrap().kind else {
            panic!("the reader is a chat");
        };
        entry.session = session.clone();
        app.resume_ui.open = true;
        list(&mut app, 0, vec![entry]);
        hold_workspace(&mut app);
        let count = app.durable.cards.len();
        assert!(app.resume_row_admitted(&app.resume_ui.rows[0]));
        assert!(app.update_resume(Action::Submit).units() > 0);
        assert!(!app.resume_ui.open);
        assert_eq!(app.durable.cards.len(), count);
        assert!(app.resume_ui.reopening.is_empty());
        assert!(!app.chat_start_began(card));
    }

    #[test]
    fn a_preparation_receipt_preserves_the_saved_pane_and_queue_until_writable() {
        use super::super::chat_ui::tests::chat_runtime_attempt;

        let directory = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let entry = retained(directory.path());
        let prepared = successor(&entry.session);
        drop(app.resume_saved_conversation(entry.clone()));
        let (card, attempt) = reopening(&app);
        hold_workspace(&mut app);
        let receipt = Action::Prepared(
            card,
            attempt,
            Ok(Some(Box::new(prepared.clone()))),
            Some(ReopeningQueue::Retained(exited_queue([
                chat::QueuedMessage::new("held".into(), "Run the tests".into()),
            ]))),
        );
        for action in [receipt.clone(), receipt.clone()] {
            assert_eq!(app.update_resume(action).units(), 0);
            assert_eq!(
                app.card_state(card).unwrap().kind,
                CardKind::Chat(entry.session.clone())
            );
            assert!(!app.durable.kept_chat_drafts.contains_key(&entry.card));
            assert!(app.reopen_preparing(card));
            assert!(!app.chat_start_began(card));
        }
        assert_eq!(app.resume_ui.held_completions.len(), 1);
        app.set_workspace_reopening(None);
        drop(app.resume_workspace_resume_actions());
        assert_eq!(app.card_state(card).unwrap().kind, CardKind::Chat(prepared));
        assert!(app.durable.kept_chat_drafts.contains_key(&entry.card));
        let started = chat_runtime_attempt(&app, card);
        assert_eq!(app.resume_workspace_resume_actions().units(), 0);
        assert_eq!(app.update_resume(receipt).units(), 0);
        assert_eq!(chat_runtime_attempt(&app, card), started);
    }

    #[test]
    fn a_preparation_receipt_cannot_commit_into_a_different_registry() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let entry = retained(directory.path());
        drop(app.resume_saved_conversation(entry.clone()));
        let (card, attempt) = reopening(&app);
        hold_workspace(&mut app);
        drop(app.update_resume(prepared_answer(
            card,
            attempt,
            Ok(Some(Box::new(successor(&entry.session)))),
        )));

        app.workspace_model.identity = uuid::Uuid::new_v4();
        app.set_workspace_reopening(None);
        assert_eq!(app.resume_workspace_resume_actions().units(), 0);
        assert_eq!(
            app.card_state(card).unwrap().kind,
            CardKind::Chat(entry.session)
        );
        assert!(app.reopen_failed(card));
        assert!(!app.chat_start_began(card));
    }

    #[test]
    fn a_stop_receipt_waits_for_the_workspace_before_preparing_a_resume() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let entry = retained(directory.path());
        let (card, placed) = app.reopen_after_stop(entry.clone(), false);
        let card = card.unwrap();
        drop(placed);
        hold_workspace(&mut app);
        assert_eq!(app.reopen_once_stopped(card, None).units(), 0);
        assert!(app.reopen_awaits_stop(card));

        app.set_workspace_reopening(None);
        assert!(app.resume_workspace_resume_actions().units() > 0);
        assert!(app.reopen_preparing(card));
        assert!(!app.reopen_awaits_stop(card));
        assert_eq!(
            app.card_state(card).unwrap().kind,
            CardKind::Chat(entry.session)
        );
        assert!(!app.chat_start_began(card));
        assert_eq!(app.reopen_once_stopped(card, None).units(), 0);
        assert_eq!(app.resume_workspace_resume_actions().units(), 0);
    }

    #[test]
    fn a_queue_check_waits_for_writable_before_placing_the_reopening_pane() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let entry = retained(directory.path());
        app.resume_ui.open = true;
        app.resume_ui.loading = true;
        app.resume_ui.queued_draft_check = Some(1);
        hold_workspace(&mut app);
        let reply = Action::QueuedDraftChecked(1, Box::new(entry.clone()), None, false);
        assert_eq!(app.update_resume(reply.clone()).units(), 0);
        assert!(app.resume_ui.open && app.resume_ui.loading);
        assert!(app.resume_ui.reopening.is_empty());

        app.set_workspace_reopening(None);
        drop(app.resume_workspace_resume_actions());
        let (card, _) = reopening(&app);
        assert_eq!(app.resume_ui.reopening[&card].entry.card, entry.card);
        assert!(!app.resume_ui.open && !app.resume_ui.loading);
        assert_eq!(app.update_resume(reply).units(), 0);
        assert_eq!(app.resume_ui.reopening.len(), 1);
    }

    #[test]
    fn an_attested_queue_receipt_waits_without_retiring_its_attempt() {
        use super::super::chat_ui::tests::live_chat_in;

        let directory = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat_in(
            &mut app,
            Provider::Claude,
            directory.path(),
            Some("f0e49307-af96-4edd-b23f-60b185fe4fea"),
        );
        let CardKind::Chat(session) = &app.card_state(card).unwrap().kind else {
            panic!("the recipient is a chat");
        };
        let answer =
            Action::QueueRecipientScope(card, 1, Box::new(session.clone()), None, Vec::new());
        app.resume_ui.queue_queries.insert(card, 1);
        hold_workspace(&mut app);
        drop(app.update_resume(answer.clone()));
        assert_eq!(app.resume_ui.queue_queries.get(&card), Some(&1));

        app.set_workspace_reopening(None);
        drop(app.resume_workspace_resume_actions());
        assert!(!app.resume_ui.queue_queries.contains_key(&card));
        assert!(app.resume_ui.held_completions.is_empty());
        assert_eq!(app.update_resume(answer).units(), 0);
    }

    #[test]
    fn a_channel_retirement_receipt_waits_before_reopening_its_conversation() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let entry = retained(directory.path());
        let generation = app.resume_ui.generation;
        app.resume_ui.loading = true;
        hold_workspace(&mut app);
        assert_eq!(
            app.finish_deferred_conversation(entry.clone(), generation, None, true, false)
                .units(),
            0
        );
        assert!(app.resume_ui.loading);
        assert!(app.resume_ui.reopening.is_empty());

        app.set_workspace_reopening(None);
        drop(app.resume_workspace_resume_actions());
        let (card, _) = reopening(&app);
        assert_eq!(app.resume_ui.reopening[&card].entry.card, entry.card);
        assert!(!app.resume_ui.loading);
        assert_eq!(app.resume_workspace_resume_actions().units(), 0);
    }

    #[test]
    fn a_busy_picker_reports_refusals_from_a_row_and_enter() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let first = retained(directory.path());
        let mut second = saved(directory.path());
        second.session.launch.session_id = Some("5aec1039-41d2-4f85-88e8-8240e123811a".into());
        app.resume_ui.open = true;
        list(&mut app, 0, vec![second.clone()]);
        app.resume_ui.loading = true;
        app.resume_ui.queued_draft_check = Some(1);

        for action in [Action::Resume(second.card), Action::Submit] {
            app.resume_ui.error = None;
            drop(app.update(Message::ResumeConversation(action)));
            assert_eq!(
                app.resume_ui.error.as_deref(),
                Some("A conversation is already opening. Wait for it to open, then try again.")
            );
            assert!(app.resume_ui.open && app.resume_ui.loading);
            assert_eq!(app.resume_ui.queued_draft_check, Some(1));
            assert!(app.resume_ui.reopening.is_empty());
        }

        drop(
            app.update(Message::ResumeConversation(Action::QueuedDraftChecked(
                1,
                Box::new(first.clone()),
                None,
                false,
            ))),
        );
        let (card, _) = reopening(&app);
        assert_eq!(app.resume_ui.reopening[&card].entry.card, first.card);
        assert!(!app.resume_ui.open && !app.resume_ui.loading);
        assert!(app.notices.recent().any(|entry| {
            entry.notice
                == TransientNotice::error(
                    "A conversation is already opening. Wait for it to open, then try again.",
                )
                && entry.repeats == 2
        }));
    }

    #[test]
    fn retained_claude_reopen_places_its_pane_before_preparation_answers() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let entry = retained(directory.path());
        let source = entry.session.clone();
        // Do not execute this UI task: HOST preparation/retirement is covered
        // by the real-helper tests. This tests placement and reply admission.
        drop(app.resume_saved_conversation(entry.clone()));

        // The pane is there before any answer, holding the saved
        // conversation, and nothing has started in it.
        let (card, attempt) = reopening(&app);
        assert!(app.workspace.order().any(|id| id == card));
        let state = app.card_state(card).unwrap();
        assert!(state.existence.is_open());
        assert_eq!(state.kind, CardKind::Chat(source.clone()));
        assert_eq!(state.title, "Review peripheral Rust modules");
        assert!(!app.cards.contains_key(&card), "drawn as starting");
        assert!(!app.chat_start_began(card));
        assert!(app.chat_start_pending(card));
        assert!(!app.resume_ui.loading, "other conversations stay resumable");
        // Returning it to a terminal now would retire the actor being prepared.
        assert!(app.chat_switch_blocker(card).unwrap().contains("reopening"));
        // Its identity is not known yet, so it is neither saved nor shared.
        let saved = app.persistent_workspace();
        assert!(saved.cards.iter().all(|saved| saved.id != card));
        assert_ne!(saved.focused, Some(card));

        let prepared = successor(&source);
        drop(app.update_resume(prepared_answer(
            card,
            attempt,
            Ok(Some(Box::new(prepared.clone()))),
        )));
        // The same pane starts the exact allocation the daemon answered with.
        assert_eq!(app.workspace.focused(), Some(card));
        let state = app.card_state(card).unwrap();
        assert_eq!(state.kind, CardKind::Chat(prepared));
        assert_eq!(state.title, "Review peripheral Rust modules");
        assert!(!app.reopen_pending(card));
        assert!(app.chat_start_began(card), "its start began");
        assert!(
            app.persistent_workspace()
                .cards
                .iter()
                .any(|saved| saved.id == card)
        );
        assert_eq!(app.durable.cards.len(), 1);
    }

    /// The offer to resume work an update stopped can be taken while the
    /// conversation is still reopening. Its message waits for the
    /// conversation, and until then is saved like any held message, so
    /// closing the app first keeps it as the draft.
    #[test]
    fn a_resume_message_held_while_reopening_is_kept_as_its_draft() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let entry = retained(directory.path());
        drop(app.resume_saved_conversation(entry.clone()));
        let (card, attempt) = reopening(&app);
        drop(app.update_resume(prepared_answer(
            card,
            attempt,
            Ok(Some(Box::new(successor(&entry.session)))),
        )));
        assert!(app.chat_start_began(card));
        assert!(!app.cards.contains_key(&card), "nothing has attached yet");

        assert!(
            app.resume_lost_work(card, "Carry on".into(), None)
                .is_some(),
            "a reopening conversation takes the message"
        );
        assert_eq!(app.persistent_workspace().chat_drafts[&card], "Carry on");
    }

    /// Until it is prepared, a reopening pane is not saved, so a message
    /// held there would not outlive the window. It refuses the resume, which
    /// stays on offer.
    #[test]
    fn a_pane_still_being_prepared_refuses_a_resume_message() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let entry = retained(directory.path());
        drop(app.resume_saved_conversation(entry));
        let (card, _) = reopening(&app);
        assert!(app.reopen_preparing(card));
        assert!(!app.chat_takes_resume(card));
        assert!(
            app.resume_lost_work(card, "Carry on".into(), None)
                .is_none()
        );
    }

    #[test]
    fn reopening_a_closed_chat_puts_its_pane_back_before_any_answer() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        drop(app.select_worktree(directory.path().to_path_buf(), false));
        let entry = retained(directory.path());
        let closed = CardState {
            id: entry.card,
            generation: app.durable.generation,
            title: entry.title.clone(),
            width_fraction: app.settings.default_column_fraction,
            existence: Existence::Closed {
                tombstone: crate::model::Tombstone {
                    operation_id: None,
                    closed_at_unix_ms: 1,
                    reason: Some("closed by user".into()),
                },
            },
            kind: CardKind::Chat(entry.session.clone()),
        };
        app.recently_closed
            .push((closed, app.active_workspace_destination()));

        drop(app.reopen_closed_pane(entry.card));

        let (card, _) = reopening(&app);
        assert!(app.workspace.order().any(|id| id == card));
        assert_eq!(
            app.card_state(card).unwrap().kind,
            CardKind::Chat(entry.session.clone())
        );
        assert!(app.recently_closed.is_empty());
        // Asked again meanwhile, it shows the pane already reopening.
        drop(app.resume_saved_conversation(entry));
        assert_eq!(app.durable.cards.len(), 1);
        assert_eq!(app.workspace.focused(), Some(card));
    }

    #[test]
    fn prepared_resume_transfers_a_manual_title_before_publication() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.settings_path = Some(directory.path().join("settings.toml"));
        app.settings_write_blocked = false;
        let mut entry = retained(directory.path());
        entry.title = "Parser recovery".into();
        app.chrome_ui
            .user_titles
            .insert(entry.card, entry.title.clone());
        let prepared = successor(&entry.session);
        let before_settings = app.settings_save_generation;
        drop(app.resume_saved_conversation(entry.clone()));
        let (card, attempt) = reopening(&app);
        // The pane carries its manual name while it waits.
        assert_eq!(app.card_state(card).unwrap().title, "Parser recovery");
        drop(app.update_resume(prepared_answer(
            card,
            attempt,
            Ok(Some(Box::new(prepared.clone()))),
        )));

        let card = app.card_state(card).unwrap().clone();
        assert_eq!(card.kind, CardKind::Chat(prepared));
        assert_eq!(card.title, "Parser recovery");
        assert_eq!(app.chrome_ui.user_titles[&card.id], "Parser recovery");
        assert!(app.settings_save_generation > before_settings);
        app.apply_reported_title(card.id, "Original provider prompt".into());
        assert_eq!(
            app.card_display_title(app.card_state(card.id).unwrap()),
            "Parser recovery"
        );
        assert_eq!(
            app.capture_settings_save().unwrap().view.user_titles[&card.id],
            "Parser recovery"
        );

        // The saved list keeps the resumed card's own title, and the row
        // shows the manual name over it, whatever provider indexing finds.
        let current = app.card_state(card.id).unwrap();
        let CardKind::Chat(session) = &current.kind else {
            panic!("a resumed chat");
        };
        let saved = SavedConversation {
            card: card.id,
            title: current.title.clone(),
            session: session.clone(),
            open: false,
            updated_at_unix_ms: 2,
        };
        let generation = app.resume_ui.generation;
        app.resume_ui.open = true;
        list(&mut app, generation, vec![saved]);
        drop(app.update_resume(Action::Indexed(
            generation,
            Progress::Found {
                conversations: Vec::new(),
                titles: vec![(card.id, "Original provider prompt".into())],
                matched: Vec::new(),
                read: 1,
            },
        )));
        let row = app
            .resume_ui
            .rows
            .iter()
            .find(|row| row.card == card.id)
            .unwrap();
        assert_eq!(row.title, "Parser recovery");
        assert!(
            matches!(&row.source, Source::Saved(saved) if saved.title == "Original provider prompt")
        );
    }

    #[test]
    fn unstarted_successor_resumes_through_the_daemon_which_may_refuse_it() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        // A prepared successor the card closed before it ever started.
        let mut entry = saved(directory.path());
        entry.session.proof = None;
        assert!(chat::is_unstarted_resume_successor(&entry.session));
        let source = entry.session.clone();
        drop(app.resume_saved_conversation(entry.clone()));
        let (card, attempt) = reopening(&app);
        assert!(app.chat_start_pending(card), "the daemon keeps its lineage");
        let mut prepared = source.clone();
        prepared.id = TerminalId::new();
        drop(app.update_resume(prepared_answer(
            card,
            attempt,
            Ok(Some(Box::new(prepared.clone()))),
        )));
        assert_eq!(app.card_state(card).unwrap().kind, CardKind::Chat(prepared));

        // With no daemon to vouch for it or refuse it, it resumes on its own.
        let mut app = crate::app::tests::context_inspector_test_app(false);
        drop(app.resume_saved_conversation(entry));
        let (card, attempt) = reopening(&app);
        drop(app.update_resume(prepared_answer(card, attempt, Ok(None))));
        let CardKind::Chat(session) = &app.card_state(card).unwrap().kind else {
            panic!("the conversation resumes as a chat");
        };
        assert_ne!(session.id, source.id);
        assert_eq!(session.launch, source.launch);
        assert!(app.chat_start_began(card));
    }

    #[test]
    fn a_refused_preparation_says_so_in_the_pane_and_retry_asks_again() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let entry = retained(directory.path());
        let source = entry.session.clone();
        drop(app.resume_saved_conversation(entry));
        let (card, attempt) = reopening(&app);
        // A refusal, such as the daemon not answering in time, is shown where
        // the pane is, as a sentence, and starts nothing.
        let refusal = "the daemon did not answer within 5 s";
        drop(app.update_resume(prepared_answer(card, attempt, Err(refusal.into()))));
        assert!(matches!(app.cards.get(&card),
            Some(CardRuntime::Failed(failure))
                if failure.message() == "The daemon did not answer within 5 s."));
        // Switching it to a terminal would reopen what was refused.
        assert!(app.chat_switch_blocker(card).unwrap().contains("Retry"));
        assert!(app.reopen_failed(card));
        assert!(!app.chat_start_pending(card), "Retry is offered");
        assert!(!app.chat_start_began(card));
        assert_eq!(
            app.card_state(card).unwrap().kind,
            CardKind::Chat(source.clone())
        );
        assert!(
            app.persistent_workspace()
                .cards
                .iter()
                .all(|saved| saved.id != card)
        );
        // The same answer arriving twice changes nothing more.
        drop(app.update_resume(prepared_answer(
            card,
            attempt,
            Ok(Some(Box::new(successor(&source)))),
        )));
        assert!(app.reopen_failed(card));

        // Retry waits for a new answer, and only that one applies.
        drop(app.update(Message::RetryCard(card)));
        assert!(!app.cards.contains_key(&card));
        assert!(app.chat_start_pending(card));
        let retried = app.resume_ui.reopening[&card].attempt;
        assert_ne!(retried, attempt);
        drop(app.update_resume(prepared_answer(
            card,
            attempt,
            Ok(Some(Box::new(successor(&source)))),
        )));
        assert!(app.reopen_preparing(card), "a stale answer is ignored");
        let prepared = successor(&source);
        drop(app.update_resume(prepared_answer(
            card,
            retried,
            Ok(Some(Box::new(prepared.clone()))),
        )));
        assert_eq!(app.card_state(card).unwrap().kind, CardKind::Chat(prepared));
        assert!(app.chat_start_began(card));

        // A reply that is not this exact conversation is refused in place too.
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let entry = retained(directory.path());
        drop(app.resume_saved_conversation(entry.clone()));
        let (card, attempt) = reopening(&app);
        let mut altered = successor(&entry.session);
        altered.launch.session_id = Some("another-thread".into());
        drop(app.update_resume(prepared_answer(card, attempt, Ok(Some(Box::new(altered))))));
        assert!(app.reopen_failed(card));
        assert_eq!(
            app.card_state(card).unwrap().kind,
            CardKind::Chat(entry.session)
        );

        // Close removes the failed pane, asking nothing of the service, and
        // it can be reopened again.
        drop(app.update(Message::CloseCard(card)));
        drop(app.update(Message::CommitClose(card)));
        assert!(!app.card_state(card).unwrap().existence.is_open());
        assert!(!app.reopen_pending(card));
        assert!(!app.chat_ui.transition_pending());
        assert!(
            app.recently_closed
                .iter()
                .any(|(closed, _)| closed.id == card)
        );
    }

    #[test]
    fn preparation_cannot_change_the_saved_thread_account_or_launch() {
        let directory = tempfile::tempdir().unwrap();
        let source = saved(directory.path()).session;
        let mut prepared = source.clone();
        prepared.id = TerminalId::new();
        prepared.proof = None;
        assert!(chat::is_prepared_resume(&source, &prepared));
        for mutation in 0..4 {
            let mut altered = prepared.clone();
            match mutation {
                0 => altered.launch.session_id = Some("another-thread".into()),
                1 => {
                    altered
                        .launch
                        .recipe
                        .environment
                        .insert("CLAUDE_CONFIG_DIR".into(), "/other-account".into());
                }
                2 => altered.launch.recipe.arguments.push("--different".into()),
                _ => altered.launch.provider = Provider::Codex,
            }
            assert!(!chat::is_prepared_resume(&source, &altered));
        }
    }

    #[test]
    fn closed_conversation_resumes_exact_identity_in_its_original_project() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let entry = saved(root.as_path());
        let original = entry.session.clone();
        let _ = app.resume_saved_conversation(entry);
        let card = app.card_state(app.workspace.focused().unwrap()).unwrap();
        let CardKind::Chat(session) = &card.kind else {
            panic!("native conversation")
        };
        assert_ne!(session.id, original.id);
        assert_eq!(session.launch, original.launch);
        assert!(session.proof.is_none());
        assert!(session.terminal.is_none());
        assert_eq!(app.active_workspace.as_deref(), Some(root.as_path()));
        assert_eq!(card.title, "Review peripheral Rust modules");
        // An already-open conversation focuses its original pane instead of
        // creating another provider writer.
        let entry = SavedConversation {
            card: card.id,
            title: card.title.clone(),
            session: session.clone(),
            open: true,
            updated_at_unix_ms: 1,
        };
        let before = app.durable.cards.len();
        let _ = app.resume_saved_conversation(entry);
        assert_eq!(app.durable.cards.len(), before);
    }

    #[test]
    fn a_read_only_reopen_stays_read_only_until_the_conversation_stops() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let checkout = root.join("returned");
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.worktree_protections
            .use_fixture_runtime(root.join("runtime"));
        std::fs::create_dir(root.join("runtime")).unwrap();
        let entry = retained(&checkout);
        app.resume_ui.missing.insert(checkout.clone());

        // The picker still offers History while the directory comes back
        // and the provider's Stop receipt is pending.
        std::fs::create_dir(&checkout).unwrap();
        let (card, placed) = app.reopen_after_stop(entry.clone(), true);
        let card = card.unwrap();
        drop(placed);
        assert!(app.reopen_awaits_stop(card));
        assert!(!app.chat_start_began(card));

        drop(app.reopen_once_stopped(card, None));
        let CardKind::Chat(reader) = &app.card_state(card).unwrap().kind else {
            panic!("expected a detached transcript reader");
        };
        let reader = reader.clone();
        assert_ne!(reader.id, entry.session.id);
        assert_eq!(reader.launch, entry.session.launch);
        assert_eq!(
            reader.native_continuity,
            chat::NativeContinuity::ReconnectOnly
        );
        assert!(app.chat_start_began(card));
        app.cards
            .insert(card, CardRuntime::Failed("missing reply".into()));
        assert_eq!(
            app.chat_retry_intent(card, &reader),
            chat::Intent::OpenHistory
        );
    }

    #[test]
    fn a_read_only_stop_waiter_opens_history_when_its_unregistered_checkout_stays_missing() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let checkout = root.join("unregistered-checkout");
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let runtime = root.join("runtime");
        std::fs::create_dir(&runtime).unwrap();
        app.worktree_protections.use_fixture_runtime(runtime);
        let entry = retained(&checkout);

        let (card, placed) = app.reopen_after_stop(entry.clone(), true);
        let card = card.expect("History can wait in a missing checkout");
        drop(placed);
        assert_eq!(app.history_workspace(), Some(checkout.as_path()));
        assert!(app.reopen_awaits_stop(card));
        assert!(!app.chat_start_began(card));
        assert!(
            !app.persistent_workspace()
                .cards
                .iter()
                .any(|pane| pane.id == card)
        );
        let CardKind::Chat(reader) = app.card_state(card).unwrap().kind.clone() else {
            panic!("the pending pane should hold its detached transcript reader");
        };
        assert_ne!(reader.id, entry.session.id);
        assert_eq!(reader.launch, entry.session.launch);
        assert!(reader.proof.is_none());
        assert_eq!(
            reader.native_continuity,
            chat::NativeContinuity::ReconnectOnly
        );
        assert_eq!(app.resume_ui.reopening[&card].entry.session, entry.session);

        // Navigating away and opening the same selection still finds the
        // placeholder, including when the picker names the old actor.
        let alternate = root.join("other");
        std::fs::create_dir(&alternate).unwrap();
        assert!(app.select_worktree_checked(alternate, false).0);
        assert!(!app.workspace.order().any(|pane| pane == card));
        let (revealed, task) = app.reveal_conversation_card(card, &entry.session);
        drop(task);
        assert!(revealed);
        assert_eq!(app.history_workspace(), Some(checkout.as_path()));
        assert!(!app.chat_start_began(card));

        drop(app.reopen_once_stopped(card, None));
        assert!(!checkout.exists());
        assert!(!app.reopen_pending(card));
        assert_eq!(
            app.card_state(card).unwrap().kind,
            CardKind::Chat(reader.clone())
        );
        assert!(app.durable.local_only_cards.contains(&card));
        assert!(app.chat_start_began(card));
        assert_eq!(app.reopen_once_stopped(card, None).units(), 0);
        app.cards
            .insert(card, CardRuntime::Failed("missing reply".into()));
        assert_eq!(
            app.chat_retry_intent(card, &reader),
            chat::Intent::OpenHistory
        );
    }

    fn saved_chat(app: &Cagents, card: CardId) -> Option<chat::Session> {
        match &app.card_state(card)?.kind {
            CardKind::Chat(session) => Some(session.clone()),
            _ => None,
        }
    }

    #[test]
    fn reselecting_history_after_stop_refusal_preserves_the_actor_and_exact_account() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let checkout = root.join("returned-checkout");
        let runtime = root.join("runtime");
        std::fs::create_dir(&checkout).unwrap();
        std::fs::create_dir(&runtime).unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.worktree_protections.use_fixture_runtime(runtime);
        let original = super::super::chat_ui::tests::live_chat_in(
            &mut app,
            Provider::Claude,
            &checkout,
            Some("7c50b3a3-6f7c-4a41-b4f9-cab5307e692a"),
        );
        let source = saved_chat(&app, original).unwrap();
        drop(app.update(Message::CloseCard(original)));
        let stop = app.background_close_for_test(original).unwrap();

        let entry = SavedConversation {
            card: original,
            title: "First account's conversation".into(),
            session: source.clone(),
            open: false,
            updated_at_unix_ms: 1,
        };
        let mut other = entry.clone();
        other.card = CardId::new();
        other.session.id = TerminalId::new();
        other.session.launch.recipe.environment.insert(
            "CLAUDE_CONFIG_DIR".into(),
            root.join("other-account").to_string_lossy().into_owned(),
        );
        let select_history = |app: &mut Cagents, card| {
            app.resume_ui.open = true;
            let generation = app.resume_ui.generation;
            list(app, generation, vec![entry.clone(), other.clone()]);
            app.resume_ui.missing.insert(checkout.clone());
            drop(app.update_resume(Action::Resume(card)));
        };

        // The checkout came back before the user activated the indexed History row.
        select_history(&mut app, entry.card);
        let card = app.workspace.focused().unwrap();
        let reader = saved_chat(&app, card).unwrap();
        assert!(app.reopen_awaits_stop_for_history(card));
        assert!(app.durable.local_only_cards.contains(&card));
        assert!(app.history_workspace().is_none());

        drop(app.update(Message::ChatUi(chat_ui::Action::Retired(
            stop,
            Err("Stop was refused".into()),
        ))));
        assert!(!app.reopen_pending(card));
        assert_eq!(saved_chat(&app, card), Some(reader.clone()));
        assert_eq!(app.refused_close_of(&source), Some(source.id));

        select_history(&mut app, entry.card);
        assert_eq!(app.workspace.focused(), Some(card));
        assert_eq!(saved_chat(&app, card), Some(reader));
        assert_eq!(app.refused_close_of(&source), Some(source.id));

        select_history(&mut app, other.card);
        let other_card = app.workspace.focused().unwrap();
        assert_ne!(other_card, card);
        let other_reader = saved_chat(&app, other_card).unwrap();
        assert_ne!(other_reader.id, other.session.id);
        assert_eq!(other_reader.launch, other.session.launch);
        assert!(app.durable.local_only_cards.contains(&other_card));
        assert_eq!(app.refused_close_of(&source), Some(source.id));

        drop(
            app.update(Message::ChatUi(chat_ui::Action::ReopenRefusedClose(
                source.id,
            ))),
        );
        let reopened = app.workspace.focused().unwrap();
        assert_ne!(reopened, card);
        assert_ne!(reopened, other_card);
        assert_eq!(saved_chat(&app, reopened), Some(source.clone()));
        assert!(app.chat_start_began(reopened));
        assert!(app.refused_close_of(&source).is_none());
    }

    #[test]
    fn a_failed_read_only_stop_waiter_retries_as_a_transcript_reader() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let entry = retained(directory.path());
        let kept = crate::model::KeptChatDraft {
            text: "Keep the refused actor's unsent prompt".into(),
            closed_at_unix_ms: unix_millis(),
            ..Default::default()
        };
        Arc::make_mut(&mut app.durable)
            .kept_chat_drafts
            .insert(entry.card, kept.clone());
        let (card, placed) = app.reopen_after_stop(entry.clone(), true);
        let card = card.unwrap();
        drop(placed);
        hold_workspace(&mut app);
        assert_eq!(
            app.reopen_once_stopped(card, Some(entry.session.clone()))
                .units(),
            0
        );

        app.workspace_model.identity = uuid::Uuid::new_v4();
        app.set_workspace_reopening(None);
        drop(app.resume_workspace_resume_actions());
        assert!(app.reopen_failed(card));
        assert!(!app.chat_start_began(card));

        drop(app.retry_reopening(card));
        assert!(!app.reopen_pending(card));
        let CardKind::Chat(reader) = &app.card_state(card).unwrap().kind else {
            panic!("expected the saved transcript reader");
        };
        let reader = reader.clone();
        assert_ne!(reader.id, entry.session.id);
        assert_eq!(reader.launch, entry.session.launch);
        assert!(app.chat_start_began(card));
        assert_eq!(app.durable.kept_chat_drafts.get(&entry.card), Some(&kept));
        assert!(app.held_chat_draft(card).is_none());
        app.cards
            .insert(card, CardRuntime::Failed("missing reply".into()));
        assert_eq!(
            app.chat_retry_intent(card, &reader),
            chat::Intent::OpenHistory
        );
    }

    #[test]
    fn closing_and_reopening_history_leave_the_unsent_prompt_with_the_refused_actor() {
        use super::super::chat_ui::tests::{live_chat_in, write};

        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let runtime = root.join("runtime");
        let checkout = root.join("checkout");
        std::fs::create_dir(&runtime).unwrap();
        std::fs::create_dir(&checkout).unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.worktree_protections.use_fixture_runtime(runtime);
        let original = live_chat_in(
            &mut app,
            Provider::Claude,
            &checkout,
            Some("7c50b3a3-6f7c-4a41-b4f9-cab5307e692a"),
        );
        let CardKind::Chat(source) = &app.card_state(original).unwrap().kind else {
            panic!("expected the live conversation");
        };
        let source = source.clone();
        let draft = "Keep this unsent prompt for the running conversation";
        write(&mut app, original, draft);
        drop(app.update(Message::CloseCard(original)));
        let stop = app.background_close_for_test(original).unwrap();
        let kept = app.durable.kept_chat_drafts[&original].clone();
        assert_eq!(kept.text.trim(), draft);

        let entry = SavedConversation {
            card: original,
            title: "Saved conversation".into(),
            session: source.clone(),
            open: false,
            updated_at_unix_ms: 1,
        };
        let _ = app.resume_saved_conversation_with_intent(entry.clone(), true);
        let pending = app.workspace.focused().unwrap();
        assert!(app.reopen_awaits_stop_for_history(pending));
        drop(app.update(Message::CloseCard(pending)));
        assert!(!app.reopen_pending(pending));
        assert_eq!(app.durable.kept_chat_drafts.get(&original), Some(&kept));
        assert!(!app.durable.kept_chat_drafts.contains_key(&pending));

        drop(app.update(Message::ChatUi(chat_ui::Action::Retired(
            stop,
            Err("Stop was refused".into()),
        ))));
        assert_eq!(app.refused_close_of(&source), Some(source.id));
        let _ = app.resume_saved_conversation_with_intent(entry, true);
        let history = app.workspace.focused().unwrap();
        assert_ne!(history, pending);
        assert!(app.durable.local_only_cards.contains(&history));
        assert!(app.held_chat_draft(history).is_none());
        assert_eq!(app.durable.kept_chat_drafts.get(&original), Some(&kept));

        drop(
            app.update(Message::ChatUi(chat_ui::Action::ReopenRefusedClose(
                source.id,
            ))),
        );
        let resumed = app.workspace.focused().unwrap();
        let CardKind::Chat(resumed_session) = &app.card_state(resumed).unwrap().kind else {
            panic!("expected the actor's conversation");
        };
        assert_eq!(resumed_session.id, source.id);
        assert_eq!(resumed_session.launch, source.launch);
        assert_eq!(app.held_chat_draft(resumed).map(str::trim), Some(draft));
        assert!(app.held_chat_draft(history).is_none());
    }

    #[test]
    fn a_saved_history_reader_restores_without_taking_the_refused_actor() {
        use super::super::chat_ui::tests::{live_chat_in, write};
        use crate::persistence::{SnapshotBase, StateStore};

        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let checkout = root.join("checkout");
        let runtime = root.join("runtime");
        std::fs::create_dir(&checkout).unwrap();
        std::fs::create_dir(&runtime).unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.worktree_protections
            .use_fixture_runtime(runtime.clone());
        let original = live_chat_in(
            &mut app,
            Provider::Claude,
            &checkout,
            Some("7c50b3a3-6f7c-4a41-b4f9-cab5307e692a"),
        );
        let source = saved_chat(&app, original).unwrap();
        let draft = "This draft still belongs to the refused actor";
        write(&mut app, original, draft);
        drop(app.update(Message::CloseCard(original)));
        let stop = app.background_close_for_test(original).unwrap();

        std::fs::remove_dir(&checkout).unwrap();
        let entry = app.kept_chat_entry(original).unwrap();
        drop(app.resume_saved_conversation_with_intent(entry, true));
        let history = app.workspace.focused().unwrap();
        let reader = saved_chat(&app, history).unwrap();
        drop(app.update(Message::ChatUi(chat_ui::Action::Retired(
            stop,
            Err("Stop was refused".into()),
        ))));
        assert_eq!(app.refused_close_of(&source), Some(source.id));

        let snapshot = app.persistent_workspace();
        let database = root.join("history.sqlite");
        let boot = crate::model::BootId::new("fixture-boot");
        let store = StateStore::open(&database, boot.clone()).unwrap();
        store
            .save_workspace(
                &snapshot,
                SnapshotBase {
                    workspace: 0,
                    cards: &std::collections::BTreeMap::new(),
                },
            )
            .unwrap();
        drop(store);
        drop(app);
        std::fs::create_dir(&checkout).unwrap();

        let store = StateStore::open(&database, boot).unwrap();
        let restored = store.load_workspace(snapshot.id, None).unwrap().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.worktree_protections.use_fixture_runtime(runtime);
        app.workspace = Cagents::rebuild_workspace(&restored);
        app.chat_ui = chat_ui::State::for_workspace(&restored);
        app.durable = Arc::new(restored);

        assert!(!app.awaits_stop(history, &reader));
        let mut other_account = source.clone();
        other_account.id = TerminalId::new();
        other_account.launch.recipe.environment.insert(
            "CLAUDE_CONFIG_DIR".into(),
            root.join("other-account").to_str().unwrap().to_owned(),
        );
        assert_eq!(app.refused_close_of(&other_account), None);
        assert!(app.awaits_stop(original, &source));
        // The saved Stop may reconcile before the History worker publishes
        // any read-only metadata. It cannot consume the reader's pane.
        drop(app.resume_stopping_chats());
        assert_eq!(app.refused_close_of(&source), Some(source.id));
        assert_eq!(saved_chat(&app, history), Some(reader.clone()));
        drop(app.initialize_runtimes());
        assert!(app.chat_start_began(history));
        assert_eq!(
            app.chat_retry_intent(history, &reader),
            chat::Intent::OpenHistory
        );
        assert_eq!(app.held_chat_draft(history), None);

        drop(
            app.update(Message::ChatUi(chat_ui::Action::ReopenRefusedClose(
                source.id,
            ))),
        );
        let actor = app.workspace.focused().unwrap();
        assert_ne!(actor, history);
        assert_eq!(saved_chat(&app, actor).unwrap().id, source.id);
        assert_eq!(app.held_chat_draft(actor).map(str::trim), Some(draft));
        assert_eq!(saved_chat(&app, history), Some(reader));
    }

    #[test]
    fn reopening_a_stopped_panes_draft_does_not_focus_a_detached_reader() {
        use super::super::chat_ui::tests::{live_chat_in, write};

        for keep_recently_closed in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path().canonicalize().unwrap();
            let checkout = root.join("checkout");
            let runtime = root.join("runtime");
            std::fs::create_dir(&checkout).unwrap();
            std::fs::create_dir(&runtime).unwrap();
            let mut app = crate::app::tests::context_inspector_test_app(false);
            app.worktree_protections.use_fixture_runtime(runtime);
            let original = live_chat_in(
                &mut app,
                Provider::Claude,
                &checkout,
                Some("7c50b3a3-6f7c-4a41-b4f9-cab5307e692a"),
            );
            let draft = "Recover the unsent prompt when the checkout returns";
            write(&mut app, original, draft);
            drop(app.update(Message::CloseCard(original)));
            let stop = app.background_close_for_test(original).unwrap();
            assert_eq!(app.durable.kept_chat_drafts[&original].text.trim(), draft);

            std::fs::remove_dir(&checkout).unwrap();
            let entry = app.kept_chat_entry(original).unwrap();
            drop(app.resume_saved_conversation_with_intent(entry.clone(), true));
            let history = app.workspace.focused().unwrap();
            let reader = saved_chat(&app, history).unwrap();
            assert!(app.reopen_awaits_stop_for_history(history));
            drop(app.update(Message::ChatUi(chat_ui::Action::Retired(stop, Ok(())))));
            assert!(!app.reopen_pending(history));
            assert!(app.chat_only_holds_history(history, &reader));
            assert!(app.held_chat_draft(history).is_none());

            std::fs::create_dir(&checkout).unwrap();
            if !keep_recently_closed {
                app.recently_closed.retain(|(card, _)| card.id != original);
            }
            drop(app.reopen_closed_pane(original));
            let reopened = app.workspace.focused().unwrap();
            assert_ne!(reopened, original);
            assert_ne!(reopened, history);
            assert_eq!(app.held_chat_draft(reopened).map(str::trim), Some(draft));
            assert_eq!(saved_chat(&app, history), Some(reader));
            assert!(app.held_chat_draft(history).is_none());
            assert!(app.kept_chat_entry(original).is_none());
        }
    }

    #[test]
    fn a_picker_row_keeps_its_read_only_promise_when_the_checkout_returns() {
        let temp = tempfile::tempdir().unwrap();
        let checkout = temp.path().canonicalize().unwrap().join("returned");
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.worktree_protections
            .use_fixture_runtime(temp.path().join("runtime"));
        std::fs::create_dir(temp.path().join("runtime")).unwrap();
        app.resume_ui.open = true;
        let entry = saved(&checkout);
        let generation = app.resume_ui.generation;
        list(&mut app, generation, vec![entry.clone()]);
        app.resume_ui.missing.insert(checkout.clone());

        std::fs::create_dir(&checkout).unwrap();
        drop(app.update_resume(Action::Resume(entry.card)));
        let card = app.workspace.focused().unwrap();
        let CardKind::Chat(reader) = &app.card_state(card).unwrap().kind else {
            panic!("expected the saved reader");
        };
        let reader = reader.clone();
        assert_eq!(reader.launch, entry.session.launch);
        assert_ne!(reader.id, entry.session.id);
        assert!(app.chat_start_began(card));
        app.cards
            .insert(card, CardRuntime::Failed("missing reply".into()));
        assert_eq!(
            app.chat_retry_intent(card, &reader),
            chat::Intent::OpenHistory
        );
    }

    #[test]
    fn missing_history_restores_its_indexed_worktree_without_its_terminal() {
        let instance = tempfile::tempdir().unwrap();
        let root = instance.path().canonicalize().unwrap();
        let live = root.join("other");
        let missing = root.join("former");
        let directory = missing.join("nested");
        std::fs::create_dir_all(&live).unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.worktree_protections
            .use_fixture_runtime(root.join("runtime"));
        std::fs::create_dir(root.join("runtime")).unwrap();
        let project = ProjectId::new();
        let mut sidebar = SidebarProject::new(
            project,
            RepositoryId::new(),
            "Other workspace".into(),
            live.clone(),
            Vec::new(),
            Vec::new(),
        );
        sidebar.kind = crate::model::ProjectKind::Folder;
        app.sidebar_model.projects.push(sidebar);
        let channel = app
            .create_channel(
                project,
                "Open in the other workspace".into(),
                crate::model::ChannelTitleSource::Manual,
                None,
            )
            .unwrap();
        drop(app.select_channel(channel));
        assert_eq!(app.durable.active_channel, Some(channel));
        app.known_worktree_roots.insert(missing.clone());
        let entry = saved(&directory);
        let mut terminal_recipe = entry.session.launch.recipe.clone();
        terminal_recipe.arguments.extend([
            Provider::Claude.resume_flag().into(),
            entry.session.launch.session_id.clone().unwrap(),
        ]);
        let terminal = CardId::new();
        Arc::make_mut(&mut app.durable).cards.push(CardState {
            id: terminal,
            generation: 0,
            title: "Terminal in the removed worktree".into(),
            kind: CardKind::Terminal(crate::app::terminal_session_with_id(
                terminal_recipe,
                TerminalId::new(),
            )),
            width_fraction: 0.5,
            existence: Existence::Open,
        });
        assert_eq!(
            app.existing_conversation_card(&entry.session, None),
            Some(terminal),
            "an exact terminal without an observed exit still owns the conversation"
        );
        let CardKind::Terminal(session) = &mut app.card_state_mut(terminal).unwrap().kind else {
            unreachable!();
        };
        session.continuity = TerminalContinuity::Exited {
            last_exit: crate::model::TerminalExit {
                code: Some(0),
                signal: None,
                occurred_at_unix_ms: 1,
            },
        };
        app.resume_ui.open = true;
        drop(app.resume_saved_conversation(entry.clone()));
        let history = app.workspace.focused().expect("the history is focused");
        assert_ne!(history, terminal);
        assert_eq!(app.workspace.order().collect::<Vec<_>>(), [history]);
        let CardKind::Chat(session) = &app.card_state(history).unwrap().kind else {
            panic!("native history")
        };
        assert_eq!(session.launch, entry.session.launch);
        assert!(!app.resume_ui.open);
        assert_eq!(app.history_workspace(), Some(missing.as_path()));
        assert_eq!(app.durable.active_channel, None);
        assert!(!app.worktree_protections.protects_path(&missing, &missing));
        assert!(app.durable.local_only_cards.contains(&history));

        drop(app.update(Message::NewTerminal));
        assert_eq!(app.workspace.order().collect::<Vec<_>>(), [history]);

        let workspace = app.persistent_workspace();
        assert_eq!(
            workspace.active_worktree.as_deref(),
            Some(missing.as_path())
        );
        let mut reopened = crate::app::tests::context_inspector_test_app(false);
        reopened
            .worktree_protections
            .use_fixture_runtime(root.join("runtime"));
        reopened.durable = workspace;
        drop(reopened.restore_workspace_scope(true, None));
        assert_eq!(reopened.history_workspace(), Some(missing.as_path()));
        assert_eq!(reopened.workspace.order().collect::<Vec<_>>(), [history]);
        assert!(reopened.card_state(terminal).unwrap().existence.is_open());

        let existing = SavedConversation {
            card: history,
            open: true,
            session: match &reopened.card_state(history).unwrap().kind {
                CardKind::Chat(session) => session.clone(),
                _ => panic!("retained native history"),
            },
            ..entry
        };
        assert!(reopened.select_worktree_checked(live, false).0);
        reopened.resume_ui.open = true;
        drop(reopened.resume_saved_conversation(existing));
        assert_eq!(reopened.history_workspace(), Some(missing.as_path()));
        assert_eq!(reopened.workspace.order().collect::<Vec<_>>(), [history]);
        assert!(!reopened.resume_ui.open);
    }

    #[test]
    fn resume_keeps_the_picker_when_the_existing_checkout_refuses_protection() {
        let instance = tempfile::tempdir().unwrap();
        let runtime = tempfile::tempdir().unwrap();
        let checkout = instance.path().canonicalize().unwrap();
        let exclusive =
            crate::worktree_cleanup::fixture_protection(runtime.path(), &checkout, true).unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.worktree_protections
            .use_fixture_runtime(runtime.path().into());
        app.resume_ui.open = true;
        let before = app.workspace.order().collect::<Vec<_>>();
        let entry = saved(&checkout);
        drop(app.resume_saved_conversation(entry.clone()));
        assert!(app.resume_ui.open);
        assert!(
            app.resume_ui
                .error
                .as_deref()
                .is_some_and(|error| error.contains("Cannot open this worktree"))
        );
        assert_eq!(app.workspace.order().collect::<Vec<_>>(), before);
        drop(exclusive);

        drop(app.resume_saved_conversation(entry));
        assert!(!app.resume_ui.open);
        assert_eq!(app.active_workspace.as_deref(), Some(checkout.as_path()));
        assert!(app.workspace.focused().is_some());
    }

    #[test]
    fn resume_footer_remains_inside_short_and_scaled_window_layouts() {
        use iced::advanced::{
            layout,
            widget::{Operation, Tree, operation},
        };
        #[derive(Default)]
        struct Bounds {
            list: Option<iced::Rectangle>,
            cancel: Option<iced::Rectangle>,
        }
        impl Operation for Bounds {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn scrollable(
                &mut self,
                id: Option<&widget::Id>,
                bounds: iced::Rectangle,
                _: iced::Rectangle,
                _: iced::Vector,
                _: &mut dyn operation::Scrollable,
            ) {
                if id == Some(&widget::Id::new("conversation-resume.results")) {
                    self.list = Some(bounds);
                }
            }
            fn focusable(
                &mut self,
                id: Option<&widget::Id>,
                bounds: iced::Rectangle,
                _: &mut dyn operation::Focusable,
            ) {
                if id == Some(&widget::Id::new("conversation-resume.cancel")) {
                    self.cancel = Some(bounds);
                }
            }
        }
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.resume_ui.open = true;
        for _ in 0..20 {
            app.resume_ui.rows.push(Row::saved(
                saved(std::path::Path::new("/fixture")),
                "Fixture".into(),
                "fixture".into(),
            ));
        }
        app.resume_ui.visible = (0..20).collect();
        let renderer = crate::app::tests::headless_renderer();
        for size in [
            iced::Size::new(1100.0, 900.0),
            iced::Size::new(1100.0, 600.0),
            iced::Size::new(880.0, 480.0),
        ] {
            (app.window_width, app.window_height) = (size.width, size.height);
            let mut element = app.resume_dialog().unwrap();
            let mut tree = Tree::new(element.as_widget());
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(iced::Size::ZERO, size),
            );
            let mut bounds = Bounds::default();
            element.as_widget_mut().operate(
                &mut tree,
                iced::advanced::Layout::new(&node),
                &renderer,
                &mut bounds,
            );
            let cancel = bounds.cancel.expect("Cancel remains mounted");
            let list = bounds.list.expect("results viewport remains mounted");
            assert!(list.height > 96.0, "{size:?}: {list:?}");
            assert!(
                list.y + list.height <= cancel.y,
                "list cannot displace footer"
            );
            assert!(
                cancel.y + cancel.height <= size.height,
                "{size:?}: {cancel:?}"
            );
        }
    }

    /// The panel's height is worked out before it is laid out, from the
    /// header's expected height: that must be the height it is laid out at,
    /// or the list would start lower or higher than the panel allowed for.
    #[test]
    fn the_header_is_as_tall_as_the_panel_allows_for() {
        use iced::advanced::{
            layout,
            widget::{Operation, Tree, operation},
        };
        struct List(Option<iced::Rectangle>);
        impl Operation for List {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn scrollable(
                &mut self,
                id: Option<&widget::Id>,
                bounds: iced::Rectangle,
                _: iced::Rectangle,
                _: iced::Vector,
                _: &mut dyn operation::Scrollable,
            ) {
                if id == Some(&view::results_id()) {
                    self.0 = Some(bounds);
                }
            }
        }
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.resume_ui.open = true;
        let root = PathBuf::from("/fixture");
        app.resume_ui.scope = Some(Scope {
            reach: Reach::Project,
            project: "fixture".into(),
            roots: vec![root.clone()],
            worktree: Some(WorktreeScope {
                label: "feature".into(),
                roots: vec![root.join(".worktrees/feature")],
                nested: Vec::new(),
            }),
        });
        for _ in 0..40 {
            app.resume_ui
                .rows
                .push(Row::saved(saved(&root), "Fixture".into(), "fixture".into()));
        }
        app.resume_ui.visible = (0..40).collect();
        let size = iced::Size::new(1_600.0, 1_000.0);
        (app.window_width, app.window_height) = (size.width, size.height);
        let renderer = crate::app::tests::headless_renderer();
        let header = |app: &Cagents| {
            let mut element = app.resume_dialog().unwrap();
            let mut tree = Tree::new(element.as_widget());
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(iced::Size::ZERO, size),
            );
            let mut list = List(None);
            element.as_widget_mut().operate(
                &mut tree,
                iced::advanced::Layout::new(&node),
                &renderer,
                &mut list,
            );
            list.0.expect("the list is mounted").y - (size.height - 720.0) / 2.0
        };
        let with_places = header(&app);
        app.resume_ui.scope = None;
        let without = header(&app);
        assert_eq!(
            (with_places, without),
            (view::header_height(true), view::header_height(false)),
            "the header's height, with and without the places to look"
        );
    }

    #[test]
    fn resume_selection_uses_the_actual_viewport_and_preserves_visible_rows() {
        // Rows are 52 px with 2 px between, inside 8 px: the fourth ends at
        // 8 + 3 * 54 + 52 = 222, and is revealed with the 24 px fade beneath.
        let reveal = |selected, view, current| view::ROWS.reveal(selected, view, 20, current);
        assert_eq!(reveal(3, 160.0, 0.0), 222.0 + 24.0 - 160.0);
        assert_eq!(reveal(3, 420.0, 0.0), 0.0);
        assert_eq!(reveal(0, 160.0, 248.0), 0.0);
        // The last row sits flush with the end: nothing fades past it.
        assert_eq!(reveal(19, 160.0, 248.0), view::ROWS.content(20) - 160.0);
    }

    /// The keyboard reveals the row it moves to in the frame it moves, from
    /// the view the list last reported, so the rows it scrolls to are built.
    #[test]
    fn the_keyboard_scrolls_the_list_it_builds_to_the_selection() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.resume_ui.open = true;
        let generation = app.resume_ui.generation;
        list(
            &mut app,
            generation,
            (0..600).map(|_| saved(directory.path())).collect(),
        );
        let viewport = 400.0;
        drop(app.update_resume(Action::Scrolled {
            offset: 0.0,
            viewport,
        }));
        for _ in 0..40 {
            press(&mut app, keyboard::key::Named::PageDown);
        }
        let selected = app.resume_ui.selected_index();
        assert_eq!(selected, 320);
        let scroll = app.resume_ui.results.offset();
        let top = view::ROWS.top(selected);
        assert!(
            top >= scroll && top + view::ROWS.height <= scroll + viewport,
            "row {selected} at {top} is outside {scroll}..{}",
            scroll + viewport
        );
        let built = view::ROWS.built(scroll, viewport, 600);
        assert!(built.contains(&selected), "{built:?}");
        assert!(built.len() < 40, "only the rows near view: {built:?}");
        // A new search starts from the top again.
        drop(app.update_resume(Action::Query(String::new())));
        assert_eq!(app.resume_ui.results.offset(), 0.0);
    }

    #[test]
    fn resume_picker_preserves_the_exact_final_queue_across_a_refusal_and_retry() {
        use super::super::chat_ui::tests::{answer_start, chat_runtime_attempt, fixture_handle};

        let directory = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let entry = retained(directory.path());
        let old_card = entry.card;
        let source = entry.session.clone();
        let already_returned = chat::QueuedMessage::new("seen".into(), "Review the changes".into());
        let mut unseen = chat::QueuedMessage::new("unseen".into(), "Run the tests".into());
        unseen.attachments = vec![chat::Attachment::file(directory.path().join("notes.txt"))];
        let stale = chat::QueuedMessage::new("stale".into(), "Already processed".into());
        let kept = crate::model::KeptChatDraft {
            text: "Review the changes\nTyped afterwards".into(),
            waiting: vec![stale.clone()],
            restored_queue: Some(crate::model::RestoredQueue {
                source: source.id,
                ids: vec![already_returned.id.clone()],
            }),
            closed_at_unix_ms: unix_millis(),
            ..Default::default()
        };
        Arc::make_mut(&mut app.durable)
            .kept_chat_drafts
            .insert(old_card, kept);
        drop(app.resume_saved_conversation(entry));
        let (card, attempt) = reopening(&app);

        // The old actor's receipt is independent of the failed preparation.
        drop(app.update_resume(Action::Prepared(
            card,
            attempt,
            Err("Could not prepare the successor".into()),
            Some(ReopeningQueue::Retained(exited_queue([
                already_returned,
                unseen.clone(),
            ]))),
        )));
        assert!(app.reopen_failed(card));
        let saved = app.persistent_workspace();
        assert_eq!(saved.kept_chat_drafts[&old_card].waiting, [unseen.clone()]);
        assert_eq!(
            saved.kept_chat_drafts[&old_card].text,
            "Review the changes\nTyped afterwards"
        );

        drop(app.retry_reopening(card));
        let retry = app.resume_ui.reopening[&card].attempt;
        let prepared = successor(&source);
        // A late result from the old attempt cannot overwrite the queue
        // or consume the closed draft.
        drop(app.update_resume(Action::Prepared(
            card,
            attempt,
            Ok(Some(Box::new(prepared.clone()))),
            Some(ReopeningQueue::Retained(exited_queue([stale]))),
        )));
        assert_eq!(
            app.durable.kept_chat_drafts[&old_card].waiting,
            [unseen.clone()]
        );
        // The retry can still use the saved evidence if no receipt arrives.
        drop(app.update_resume(prepared_answer(card, retry, Ok(Some(Box::new(prepared))))));
        assert_eq!(
            app.durable.kept_chat_drafts[&old_card].waiting,
            [unseen.clone()]
        );
        assert!(app.chat_waiting_to_save(card).messages.is_empty());

        let target = chat_runtime_attempt(&app, card);
        let handle = fixture_handle(&app, card, source.launch.session_id.as_deref());
        answer_start(&mut app, target, Ok(handle));
        answer_queue_scope(&mut app, card, Some([7; 32]));
        assert_eq!(
            app.chat_composer_text(card).unwrap().trim(),
            "Run the tests\nReview the changes\nTyped afterwards"
        );
        let saved = app.persistent_workspace();
        assert_eq!(saved.chat_draft_attachments[&card], unseen.attachments);
        assert!(saved.chat_waiting_messages[&card].messages.is_empty());
    }

    #[test]
    fn a_pane_closed_while_reopening_takes_nothing_from_a_late_answer() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let entry = retained(directory.path());
        let kept = crate::model::KeptChatDraft {
            text: "Unsent question".into(),
            closed_at_unix_ms: unix_millis(),
            ..Default::default()
        };
        Arc::make_mut(&mut app.durable)
            .kept_chat_drafts
            .insert(entry.card, kept);
        drop(app.resume_saved_conversation(entry.clone()));
        let (card, attempt) = reopening(&app);
        drop(app.update(Message::CloseCard(card)));
        drop(app.update(Message::CommitClose(card)));
        assert!(!app.card_state(card).unwrap().existence.is_open());
        assert!(!app.reopen_pending(card));
        // Its close asked nothing of the service: nothing closes, and no
        // start is left to give up.
        assert!(!app.chat_ui.transition_pending());

        let late_queue = Some(ReopeningQueue::Retained(exited_queue([
            chat::QueuedMessage::new("late".into(), "Held text".into()),
        ])));
        drop(app.update_resume(Action::Prepared(
            card,
            attempt,
            Ok(Some(Box::new(successor(&entry.session)))),
            late_queue,
        )));
        assert!(!app.card_state(card).unwrap().existence.is_open());
        assert!(!app.chat_start_began(card));
        assert_eq!(
            app.card_state(card).unwrap().kind,
            CardKind::Chat(entry.session.clone())
        );
        assert!(
            app.durable
                .cards
                .iter()
                .all(|card| !card.existence.is_open())
        );
        // It can be reopened again, with the draft its first pane kept.
        assert!(
            app.recently_closed
                .iter()
                .any(|(closed, _)| closed.id == card)
        );
        assert_eq!(app.durable.kept_chat_drafts[&card].text, "Unsent question");
        assert!(app.durable.kept_chat_drafts[&card].waiting.is_empty());
        drop(app.reopen_closed_pane(card));
        let (reopened, attempt) = reopening(&app);
        assert_ne!(reopened, card);
        drop(app.update_resume(prepared_answer(
            reopened,
            attempt,
            Ok(Some(Box::new(successor(&entry.session)))),
        )));
        assert_eq!(app.held_chat_draft(reopened), Some("Unsent question"));
    }

    #[test]
    fn a_pane_given_another_conversation_while_reopening_keeps_it() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let entry = retained(directory.path());
        drop(app.resume_saved_conversation(entry.clone()));
        let (card, attempt) = reopening(&app);
        let other = saved(directory.path()).session;
        app.card_state_mut(card).unwrap().kind = CardKind::Chat(other.clone());
        drop(app.update_resume(prepared_answer(
            card,
            attempt,
            Ok(Some(Box::new(successor(&entry.session)))),
        )));
        assert_eq!(app.card_state(card).unwrap().kind, CardKind::Chat(other));
        assert!(!app.reopen_pending(card));
        assert!(!app.chat_start_began(card));
    }

    #[test]
    fn preparation_rechecks_a_conversation_opened_while_waiting() {
        use super::super::chat_ui::tests::{
            answer_start, chat_runtime_attempt, fixture_handle, write,
        };

        let directory = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        // The conversation the daemon will answer with is opened in another
        // pane while the reopen waits.
        let entry = retained(directory.path());
        let source = entry.card;
        let seen = chat::QueuedMessage::new("seen".into(), "Unsent question".into());
        let mut unseen = chat::QueuedMessage::new("unseen".into(), "Held text".into());
        unseen.attachments = vec![chat::Attachment::file(directory.path().join("notes.txt"))];
        let still_held = chat::QueuedMessage::new("current-provider".into(), "Held text".into());
        let kept = crate::model::KeptChatDraft {
            text: "Unsent question".into(),
            restored_queue: Some(crate::model::RestoredQueue {
                source: entry.session.id,
                ids: vec![seen.id.clone()],
            }),
            closed_at_unix_ms: unix_millis(),
            ..Default::default()
        };
        Arc::make_mut(&mut app.durable)
            .kept_chat_drafts
            .insert(source, kept);
        let prepared = successor(&entry.session);
        drop(app.resume_saved_conversation(entry.clone()));
        let (card, attempt) = reopening(&app);
        let (existing, _) =
            app.insert_resumed_chat_card(prepared.clone(), None, None, None, None, false);
        assert_ne!(card, existing);
        let target = chat_runtime_attempt(&app, existing);
        let handle = fixture_handle(&app, existing, prepared.launch.session_id.as_deref());
        answer_start(&mut app, target, Ok(handle.clone()));
        let mut snapshot = (*handle.snapshot()).clone();
        snapshot.generation += 1;
        snapshot.queued_messages = vec![still_held.clone()];
        handle.publish_snapshot_for_test(snapshot);
        write(&mut app, existing, "Already working here");
        let queue = exited_queue([seen, unseen.clone()]);
        let receipt = Action::Prepared(
            card,
            attempt,
            Ok(Some(Box::new(prepared.clone()))),
            Some(ReopeningQueue::Retained(queue.clone())),
        );
        drop(app.update_resume(receipt.clone()));
        drop(app.update_resume(receipt));
        answer_queue_scope(&mut app, existing, Some([7; 32]));
        // The placeholder gives way to the pane already holding it, and its
        // close stops nothing that pane holds.
        assert!(!app.chat_start_began(card));
        drop(app.update(Message::CommitClose(card)));
        assert!(!app.card_state(card).unwrap().existence.is_open());
        assert!(!app.reopen_pending(card));
        assert!(app.card_state(existing).unwrap().existence.is_open());
        assert!(!app.chat_start_began(card));
        assert!(!app.chat_close_owned(existing));
        // The placeholder was never the conversation's pane: there is nothing
        // of it to reopen, and the kept draft stays where it was.
        assert!(
            app.recently_closed
                .iter()
                .all(|(closed, _)| closed.id != card)
        );
        assert!(!app.durable.kept_chat_drafts.contains_key(&card));
        let saved = app.persistent_workspace();
        assert!(saved.kept_chat_drafts[&source].waiting.is_empty());
        assert_eq!(
            saved.kept_chat_drafts[&source]
                .restored_queue
                .as_ref()
                .unwrap()
                .ids,
            ["seen", "unseen"]
        );

        // A second independently admitted preparation can replay the same
        // exact receipt after the first placeholder has already gone.
        drop(app.reopen_before_preparation(entry, false));
        let (repeated, attempt) = reopening(&app);
        drop(app.update_resume(Action::Prepared(
            repeated,
            attempt,
            Ok(Some(Box::new(prepared))),
            Some(ReopeningQueue::Retained(queue)),
        )));
        drop(app.update(Message::CommitClose(repeated)));
        assert_eq!(app.chat_waiting_to_save(existing).messages, [still_held]);
        assert_eq!(
            app.chat_composer_text(existing).unwrap().trim(),
            "Held text\nAlready working here"
        );
        assert_eq!(
            app.persistent_workspace().chat_draft_attachments[&existing],
            unseen.attachments
        );
        assert_eq!(
            app.durable.kept_chat_drafts[&source].text,
            "Unsent question"
        );
    }

    #[test]
    fn a_terminal_winner_keeps_the_queue_reachable_after_close() {
        use super::super::chat_ui::tests::{answer_start, chat_runtime_attempt, fixture_handle};

        let directory = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(true);
        let template = app.workspace.focused().unwrap();
        let CardKind::Terminal(mut opened) = app.card_state(template).unwrap().kind.clone() else {
            panic!("the fixture started with a terminal");
        };
        let entry = retained(directory.path());
        let old_card = entry.card;
        let source = entry.session.clone();
        drop(app.resume_saved_conversation(entry));
        let (card, attempt) = reopening(&app);

        // This terminal acquired the exact conversation while preparation
        // was in flight. The replay must never become part of its input.
        let recipe = source.launch.terminal_recipe().unwrap();
        opened.id = TerminalId::new();
        opened.launch = recipe.clone();
        opened.continuity = crate::model::TerminalContinuity::RelaunchAvailable {
            recipe,
            last_exit: Some(crate::model::TerminalExit {
                code: Some(0),
                signal: None,
                occurred_at_unix_ms: 1,
            }),
        };
        drop(app.insert_terminal_card(opened.clone(), None));
        let terminal = app.workspace.focused().unwrap();
        app.cards.insert(terminal, CardRuntime::Completed);
        let queued = chat::QueuedMessage::new("late".into(), "Return to the queue".into());
        let prepared = successor(&source);
        drop(app.update_resume(Action::Prepared(
            card,
            attempt,
            Ok(Some(Box::new(prepared.clone()))),
            Some(ReopeningQueue::Retained(exited_queue([queued.clone()]))),
        )));
        assert!(app.reopen_failed(card));
        assert!(app.held_chat_draft(terminal).is_none());
        assert_eq!(
            app.persistent_workspace().kept_chat_drafts[&old_card].waiting,
            [queued]
        );

        drop(app.update(Message::CloseCard(terminal)));
        drop(app.update(Message::CompletedTerminalClosed {
            card: terminal,
            session: Box::new(opened),
            allow_active: true,
            result: Ok(Box::new(
                super::super::terminal_close::CompletedCloseOutcome::Closed,
            )),
        }));
        drop(app.update(Message::CommitClose(terminal)));
        assert!(!app.card_state(terminal).unwrap().existence.is_open());
        drop(app.retry_reopening(card));
        let retry = app.resume_ui.reopening[&card].attempt;
        drop(app.update_resume(prepared_answer(card, retry, Ok(Some(Box::new(prepared))))));
        let target = chat_runtime_attempt(&app, card);
        let handle = fixture_handle(&app, card, source.launch.session_id.as_deref());
        answer_start(&mut app, target, Ok(handle));
        answer_queue_scope(&mut app, card, Some([7; 32]));
        assert_eq!(
            app.chat_composer_text(card).unwrap().trim(),
            "Return to the queue"
        );
        assert!(app.durable.kept_chat_drafts[&old_card].waiting.is_empty());
    }

    #[test]
    fn ordinary_resume_recovers_the_confirmed_queue_of_a_previous_pane_after_restart() {
        use super::super::chat_ui::tests::{
            answer_start, chat_runtime_attempt, fixture_handle, write,
        };

        let directory = tempfile::tempdir().unwrap();
        let mut source = retained(directory.path());
        let final_thread = source.session.launch.session_id.clone();
        source.session.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        // A remote provider path need not exist on this desktop. Only the
        // capture received on the daemon connection can identify the account.
        let remote_home = directory.path().join("remote-only-account");
        source
            .session
            .launch
            .recipe
            .unset_environment
            .remove("CLAUDE_CONFIG_DIR");
        source.session.launch.recipe.environment.insert(
            "CLAUDE_CONFIG_DIR".into(),
            remote_home.to_string_lossy().into_owned(),
        );
        assert!(!remote_home.exists());

        let mut app = crate::app::tests::context_inspector_test_app(false);
        let kept = crate::model::KeptChatDraft {
            text: "The old draft stays separate".into(),
            closed_at_unix_ms: unix_millis(),
            ..Default::default()
        };
        Arc::make_mut(&mut app.durable)
            .kept_chat_drafts
            .insert(source.card, kept);
        let mut queued =
            chat::QueuedMessage::new("exact".into(), "Recover the queued prompt".into());
        queued.attachments = vec![chat::Attachment::file(directory.path().join("notes.txt"))];
        assert!(app.keep_reopened_queue(
            source.card,
            &source.session,
            &exited_queue([queued.clone()]),
        ));

        assert!(!app.has_attested_queue_candidate(&source.session));
        let mut current = successor(&source.session);
        current.launch.session_id = final_thread;
        let (winner, _) =
            app.insert_resumed_chat_card(current.clone(), None, None, None, None, false);
        let target = chat_runtime_attempt(&app, winner);
        let handle = fixture_handle(&app, winner, current.launch.session_id.as_deref());
        answer_start(&mut app, target, Ok(handle));
        write(&mut app, winner, "The winning draft");

        let durable = app.persistent_workspace();
        let boot = crate::model::BootId::new("fixture-boot");
        let path = directory.path().join("state.sqlite3");
        let store = crate::persistence::StateStore::open(&path, boot.clone()).unwrap();
        store
            .save_workspace(
                &durable,
                crate::persistence::SnapshotBase {
                    workspace: 0,
                    cards: &std::collections::BTreeMap::new(),
                },
            )
            .unwrap();
        drop(store);
        drop(app);

        let store = crate::persistence::StateStore::open(&path, boot).unwrap();
        let read = store.load_workspace(durable.id, None).unwrap().unwrap();
        let latest = |card| {
            store
                .saved_conversations()
                .unwrap()
                .into_iter()
                .find(|entry| entry.card == card)
                .unwrap()
        };
        let current = latest(winner);
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.workspace = Cagents::rebuild_workspace(&read);
        app.chat_ui = chat_ui::State::for_workspace(&read);
        app.durable = Arc::new(read);
        assert!(app.resume_ui.reopening.is_empty());

        drop(app.open_placed_chat(winner, current.session.clone()));
        let target = chat_runtime_attempt(&app, winner);
        let handle = fixture_handle(&app, winner, current.session.launch.session_id.as_deref());
        answer_start(&mut app, target, Ok(handle));
        // The live recipient captured a different account inode even though
        // its saved recipe still spells the same account path.
        drop(app.resume_saved_conversation(current.clone()));
        answer_queue_scope(&mut app, winner, Some([9; 32]));
        assert_eq!(
            app.chat_composer_text(winner).unwrap().trim(),
            "The winning draft"
        );
        assert_eq!(
            app.durable.kept_chat_drafts[&source.card].waiting,
            [queued.clone()]
        );
        // A reply for an earlier attempt cannot apply while the next checks.
        drop(app.resume_saved_conversation(current.clone()));
        let stale = app.resume_ui.queue_queries[&winner];
        let CardKind::Chat(expected) = app.card_state(winner).unwrap().kind.clone() else {
            panic!("the winner is a native chat");
        };
        drop(app.resume_saved_conversation(current.clone()));
        drop(app.update_resume(Action::QueueRecipientScope(
            winner,
            stale,
            Box::new(expected),
            Some([7; 32]),
            Vec::new(),
        )));
        assert_eq!(
            app.chat_composer_text(winner).unwrap().trim(),
            "The winning draft"
        );
        answer_queue_scope(&mut app, winner, Some([7; 32]));
        drop(app.resume_saved_conversation(current));
        assert_eq!(
            app.chat_composer_text(winner).unwrap().trim(),
            "Recover the queued prompt\nThe winning draft"
        );
        let saved = app.persistent_workspace();
        assert_eq!(saved.chat_draft_attachments[&winner], queued.attachments);
        let kept = &saved.kept_chat_drafts[&source.card];
        assert_eq!(kept.text, "The old draft stays separate");
        assert!(kept.waiting.is_empty());
        assert!(kept.confirmed_waiting.is_none());
        assert_eq!(kept.restored_queue.as_ref().unwrap().ids, ["exact"]);
    }

    #[test]
    fn an_unattested_queue_has_its_own_recovery_entry_even_with_an_open_conversation() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let entry = retained(directory.path());
        let queued = chat::QueuedMessage::new("archived".into(), "Review the saved change".into());
        assert!(app.keep_reopened_queue(
            entry.card,
            &entry.session,
            &chat::ExitedQueue {
                messages: vec![queued],
                account_scope: None,
                confirmed_session: entry.session.launch.session_id.clone(),
            },
        ));
        let current = successor(&entry.session);
        let (winner, _) =
            app.insert_resumed_chat_card(current.clone(), None, None, None, None, false);
        let mut visible_history = None;
        let mut winner_row = entry.clone();
        winner_row.card = winner;
        winner_row.session = current;
        winner_row.open = true;
        index(
            Ok(vec![winner_row, entry.clone()]),
            &HashSet::from([entry.card]),
            Vec::new(),
            Histories::Local(Default::default(), None),
            Vec::new(),
            &AtomicBool::new(false),
            |progress| {
                if let Progress::Saved { entries, .. } = progress {
                    visible_history = Some(entries);
                }
                false
            },
        );
        let entry = visible_history
            .unwrap()
            .into_iter()
            .map(|(entry, _)| entry)
            .find(|candidate| candidate.card == entry.card)
            .expect("the original recovery entry is listed separately");
        drop(app.resume_saved_conversation(entry.clone()));
        let recovered = app.workspace.focused().unwrap();
        assert_ne!(recovered, winner);
        assert_eq!(
            app.chat_composer_text(recovered).unwrap().trim(),
            "Review the saved change"
        );
        assert!(
            matches!(&app.card_state(recovered).unwrap().kind, CardKind::Chat(session) if session.is_unstarted())
        );
        assert!(!app.chat_start_began(recovered));
        let origin = &app.durable.kept_chat_drafts[&entry.card];
        assert!(origin.is_empty());
        assert_eq!(origin.restored_queue.as_ref().unwrap().ids, ["archived"]);
    }

    #[test]
    fn recovering_an_inert_queue_checkpoints_the_exact_origin_across_reload() {
        use super::super::chat_ui::tests::{
            answer_start, chat_runtime_attempt, dismiss_restored_queue_notice, fixture_handle,
        };

        let directory = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let entry = retained(directory.path());
        let cards = &mut Arc::make_mut(&mut app.durable).cards;
        cards.push(CardState {
            id: entry.card,
            generation: 0,
            title: entry.title.clone(),
            width_fraction: 0.5,
            existence: Existence::Closed {
                tombstone: crate::model::Tombstone {
                    operation_id: None,
                    closed_at_unix_ms: unix_millis(),
                    reason: None,
                },
            },
            kind: CardKind::Chat(entry.session.clone()),
        });
        let mut first = chat::QueuedMessage::new("held-1".into(), "Review the saved change".into());
        first.attachments = vec![chat::Attachment::file(directory.path().join("old.txt"))];
        let second = chat::QueuedMessage::new("held-2".into(), "Keep this follow-up".into());
        let receipt = Arc::new(chat::ExitedQueue {
            messages: vec![first.clone(), second],
            account_scope: None,
            confirmed_session: entry.session.launch.session_id.clone(),
        });
        let key = chat_ui::completed_queue_key(entry.session.id, &receipt.messages).unwrap();
        assert!(app.keep_reopened_queue(entry.card, &entry.session, &receipt));
        drop(app.resume_saved_conversation(entry.clone()));
        let inert = app.workspace.focused().unwrap();
        dismiss_restored_queue_notice(&mut app, inert);

        assert_eq!(
            app.durable.returned_chat_queues[&entry.card][&key],
            Some(inert)
        );
        let now = unix_millis();
        let drafts = &mut Arc::make_mut(&mut app.durable).kept_chat_drafts;
        for index in 0..=crate::model::KeptChatDraft::LIMIT {
            drafts.insert(
                CardId::new(),
                crate::model::KeptChatDraft {
                    text: format!("independent draft {index}"),
                    closed_at_unix_ms: now + index as i64,
                    ..Default::default()
                },
            );
        }
        let snapshot = app.persistent_workspace();
        let boot = crate::model::BootId::new("fixture-boot");
        let path = directory.path().join("state.sqlite3");
        let store = crate::persistence::StateStore::open(&path, boot.clone()).unwrap();
        store
            .save_workspace(
                &snapshot,
                crate::persistence::SnapshotBase {
                    workspace: 0,
                    cards: &std::collections::BTreeMap::new(),
                },
            )
            .unwrap();
        drop(store);
        drop(app);

        let store = crate::persistence::StateStore::open(&path, boot).unwrap();
        let read = store.load_workspace(snapshot.id, None).unwrap().unwrap();
        assert_eq!(
            read.kept_chat_drafts.len(),
            crate::model::KeptChatDraft::LIMIT
        );
        assert!(!read.kept_chat_drafts.contains_key(&entry.card));
        assert_eq!(read.returned_chat_queues[&entry.card][&key], None);
        let original = store
            .saved_conversations()
            .unwrap()
            .into_iter()
            .find(|row| row.card == entry.card)
            .expect("the original named history remains available");
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.workspace = Cagents::rebuild_workspace(&read);
        app.chat_ui = chat_ui::State::for_workspace(&read);
        app.durable = Arc::new(read);
        let CardKind::Chat(inert_session) = app.card_state(inert).unwrap().kind.clone() else {
            panic!("the saved recovery is an inert chat");
        };
        assert!(inert_session.is_unstarted());
        drop(app.open_placed_chat(inert, inert_session));
        assert_eq!(
            app.chat_composer_text(inert).unwrap().trim(),
            "Review the saved change\nKeep this follow-up"
        );

        let prepared = successor(&original.session);
        let named = original.session.launch.session_id.clone();
        drop(app.resume_saved_conversation(original));
        let (current, attempt) = reopening(&app);
        drop(app.update_resume(Action::Prepared(
            current,
            attempt,
            Ok(Some(Box::new(prepared))),
            Some(ReopeningQueue::Retained(receipt)),
        )));
        let target = chat_runtime_attempt(&app, current);
        let handle = fixture_handle(&app, current, named.as_deref());
        answer_start(&mut app, target, Ok(handle));
        assert!(app.chat_composer_text(current).unwrap().trim().is_empty());
        let saved = app.persistent_workspace();
        assert_eq!(saved.chat_draft_attachments[&inert], first.attachments);
        assert!(!saved.chat_draft_attachments.contains_key(&current));
        assert_eq!(saved.chat_drafts[&inert].lines().count(), 2);
        assert!(!saved.kept_chat_drafts.contains_key(&entry.card));
        assert_eq!(saved.returned_chat_queues[&entry.card].len(), 1);
    }

    #[test]
    fn direct_history_resume_starts_an_ordinary_successor_when_the_local_daemon_is_stopped() {
        use std::os::unix::fs::OpenOptionsExt;
        use std::os::unix::net::UnixListener;

        for (case, stale_socket, held_lease, local, starts) in [
            ("missing socket", false, false, true, true),
            ("refused socket", true, false, true, true),
            ("shutdown lease", true, true, true, false),
            ("remote socket", false, false, false, false),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let paths = crate::daemon::RuntimePaths {
                directory: directory.path().into(),
                socket: directory.path().join("daemon.sock"),
                lock: directory.path().join("cagentsd.lock"),
            };
            if stale_socket {
                drop(UnixListener::bind(&paths.socket).unwrap());
            }
            let _lease = held_lease.then(|| {
                let file = std::fs::OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .mode(0o600)
                    .open(&paths.lock)
                    .unwrap();
                file.lock().unwrap();
                file
            });

            let mut app = crate::app::tests::context_inspector_test_app(false);
            let entry = saved(directory.path());
            let source = entry.session.clone();
            let (writer, _) = SessionRuntime::open(
                directory.path().join("resume.sqlite3"),
                crate::model::BootId::new("stopped-history-daemon"),
            )
            .unwrap();
            app.session = Some(writer);
            drop(app.resume_saved_conversation(entry));
            let (card, _) = reopening(&app);
            assert!(app.resume_ui.reopening[&card].direct_history);

            let task = app.prepare_reopening_at(
                card,
                move || Ok((paths.socket.clone(), local.then_some(paths))),
                |_| panic!("a different boot cannot have a local receipt"),
            );
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let mut output = iced::runtime::task::into_stream(task).unwrap();
            let message = runtime.block_on(async {
                tokio::time::timeout(Duration::from_secs(10), output.next())
                    .await
                    .unwrap()
                    .unwrap()
            });
            let iced::runtime::Action::Output(cosmic::Action::App(Message::ResumeConversation(
                action,
            ))) = message
            else {
                panic!("expected the result of the stopped-daemon lookup");
            };
            drop(app.update_resume(action));
            if starts {
                assert!(app.chat_start_began(card), "{case}");
                let CardKind::Chat(successor) = &app.card_state(card).unwrap().kind else {
                    panic!("{case}: expected the ordinary history successor");
                };
                assert_ne!(successor.id, source.id, "{case}");
                assert_eq!(successor.launch, source.launch, "{case}");
                assert!(successor.proof.is_none(), "{case}");
            } else {
                assert!(app.reopen_failed(card), "{case}");
                assert!(!app.chat_start_began(card), "{case}");
            }
        }
    }

    #[test]
    fn direct_history_reads_the_exact_receipt_from_a_same_boot_successor() {
        use crate::terminal::ipc::{
            ClientEnvelope, ClientRequest, ExitedQueuePage, PROTOCOL_VERSION, ProtocolError,
            ProtocolErrorCode, ServerEnvelope, ServerMessage, ServerResponse, read_frame,
            write_frame,
        };
        use std::os::unix::net::UnixStream;

        for legacy in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let paths = crate::daemon::RuntimePaths {
                directory: directory.path().into(),
                socket: directory.path().join("daemon.sock"),
                lock: directory.path().join("cagentsd.lock"),
            };
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let mut entry = saved(directory.path());
            let boot = crate::daemon::read_boot_id().unwrap();
            entry.session.proof.as_mut().unwrap().boot_id = boot.clone();
            let source = entry.session.clone();
            let (writer, _) =
                SessionRuntime::open(directory.path().join("history.sqlite3"), boot.clone())
                    .unwrap();
            app.session = Some(writer);
            drop(app.resume_saved_conversation(entry));
            let (card, _) = reopening(&app);

            let (window, mut daemon) = UnixStream::pair().unwrap();
            daemon
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let queue = exited_queue([chat::QueuedMessage::new(
                "held".into(),
                "Unsent text".into(),
            )]);
            let bytes = postcard::to_stdvec(&*queue).unwrap();
            let peer = std::thread::spawn(move || {
                let proof = crate::model::HostSessionProof {
                    host_session_id: "successor".into(),
                    boot_id: boot,
                    host_incarnation: "new-incarnation".into(),
                };
                let response = |id, message| ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(id),
                    proof: proof.clone(),
                    message,
                };
                let hello: ClientEnvelope = read_frame(&mut daemon).unwrap().unwrap();
                assert!(matches!(hello.request, ClientRequest::Connect { .. }));
                write_frame(
                    &mut daemon,
                    &response(
                        hello.request_id,
                        ServerMessage::Response {
                            response: ServerResponse::Connected {
                                proof: proof.clone(),
                                resumed: vec![],
                            },
                        },
                    ),
                )
                .unwrap();
                let request: ClientEnvelope = read_frame(&mut daemon).unwrap().unwrap();
                assert_eq!(request.proof.as_ref(), Some(&proof));
                assert_eq!(
                    request.request,
                    ClientRequest::ChatReadExitedQueue {
                        source: source.clone(),
                        execution: None,
                    }
                );
                let reply = if legacy {
                    ServerMessage::Error(ProtocolError::new(
                        ProtocolErrorCode::ProofMismatch,
                        "old owner's proof",
                        false,
                    ))
                } else {
                    ServerMessage::Response {
                        response: ServerResponse::ChatExitedQueue {
                            source: source.id,
                            queued: Some(ExitedQueuePage {
                                receipt: uuid::Uuid::new_v4(),
                                total: bytes.len() as u32,
                                offset: 0,
                                bytes,
                            }),
                        },
                    }
                };
                write_frame(&mut daemon, &response(request.request_id, reply)).unwrap();
            });
            let socket = paths.socket.clone();
            let task = app.prepare_reopening_at(
                card,
                move || Ok((paths.socket.clone(), Some(paths))),
                move |expected_socket| {
                    assert_eq!(expected_socket, socket.as_path());
                    crate::control::ControlClient::from_stream(window).map_err(|e| e.to_string())
                },
            );
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let mut output = iced::runtime::task::into_stream(task).unwrap();
            let message = runtime.block_on(async {
                tokio::time::timeout(Duration::from_secs(10), output.next())
                    .await
                    .unwrap()
                    .unwrap()
            });
            let iced::runtime::Action::Output(cosmic::Action::App(Message::ResumeConversation(
                Action::Prepared(preparing, _, result, recovered),
            ))) = message
            else {
                panic!("expected History preparation");
            };
            assert_eq!(preparing, card);
            assert!(result.unwrap().is_some());
            assert_eq!(
                recovered.map(|receipt| receipt.receipt().clone()),
                (!legacy).then_some((*queue).clone())
            );
            peer.join().unwrap();
        }
    }

    #[test]
    fn direct_history_queue_releases_from_the_original_row_after_escrow_reload() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("direct-history.sqlite3");
        let boot = crate::model::BootId::new("direct-history");
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let mut entry = retained(directory.path());
        entry.session.native_continuity = chat::NativeContinuity::ReconnectOnly;
        let durable = Arc::make_mut(&mut app.durable);
        durable.cards.push(CardState {
            id: entry.card,
            generation: 0,
            title: entry.title.clone(),
            width_fraction: 0.5,
            existence: Existence::Closed {
                tombstone: crate::model::Tombstone {
                    operation_id: None,
                    closed_at_unix_ms: unix_millis(),
                    reason: None,
                },
            },
            kind: CardKind::Chat(entry.session.clone()),
        });
        durable.kept_chat_drafts.insert(
            entry.card,
            crate::model::KeptChatDraft {
                text: "An earlier queued message".into(),
                restored_queue: Some(crate::model::RestoredQueue {
                    source: entry.session.id,
                    ids: vec!["first".into()],
                }),
                closed_at_unix_ms: unix_millis(),
                ..Default::default()
            },
        );
        let (writer, _) = SessionRuntime::open(&path, boot).unwrap();
        app.session = Some(writer);
        let first = chat::QueuedMessage::new("first".into(), "An earlier queued message".into());
        let last = chat::QueuedMessage::new("last".into(), "The unseen queued message".into());
        let receipt = exited_queue([first, last.clone()]);
        let key = chat_ui::completed_queue_key(entry.session.id, &receipt.messages).unwrap();
        drop(app.resume_saved_conversation(entry.clone()));
        let (placeholder, attempt) = reopening(&app);
        assert!(app.resume_ui.reopening[&placeholder].direct_history);
        let failed = app.update_resume(Action::Prepared(
            placeholder,
            attempt,
            Err("Preparation was refused".into()),
            Some(ReopeningQueue::Direct(receipt)),
        ));
        assert_eq!(failed.units(), 0, "kept escrow cannot release the archive");
        app.forget_reopening(placeholder);
        app.persist();
        let writer = app.session.take().unwrap();
        writer.flush(Duration::from_secs(10)).unwrap();
        let store = writer.operation_store();
        let saved = store.load_workspace(app.durable.id, None).unwrap().unwrap();
        assert!(!store.has_returned_chat_queue(entry.card, key).unwrap());
        assert_eq!(saved.kept_chat_drafts[&entry.card].waiting, [last]);
        assert!(!saved.kept_chat_drafts.contains_key(&placeholder));
        drop(app);

        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.workspace = Cagents::rebuild_workspace(&saved);
        app.chat_ui = chat_ui::State::for_workspace(&saved);
        app.durable = Arc::new(saved);
        app.session = Some(writer);
        let release = app.direct_queue_release(entry.card).unwrap();
        assert_eq!(release.source, entry.session);
        assert_eq!(release.ids, ["first", "last"]);
        assert_eq!(release.key, key);
        let unrelated = CardId::new();
        assert_eq!(
            app.release_saved_direct_queue(unrelated, Some(release))
                .units(),
            0
        );

        // The background lookup found no returned checkpoint. Select the
        // escrow as the pager would after that lookup.
        let task = app.resume_saved_conversation_checked(entry.clone(), false);
        let recipient = app.workspace.focused().unwrap();
        assert_ne!(recipient, entry.card);
        assert!(task.units() > 0);
        drop(task);
        app.session
            .as_ref()
            .unwrap()
            .flush(Duration::from_secs(10))
            .unwrap();
        assert!(store.has_returned_chat_queue(entry.card, key).unwrap());
        assert!(!store.has_returned_chat_queue(recipient, key).unwrap());
        let saved = store.load_workspace(app.durable.id, None).unwrap().unwrap();
        assert_eq!(
            saved.chat_drafts[&recipient].trim(),
            "The unseen queued message\nAn earlier queued message",
        );
    }

    #[test]
    fn resume_preserves_an_independent_draft_beside_an_already_returned_queue() {
        use super::super::chat_ui::tests::{answer_start, chat_runtime_attempt, fixture_handle};

        let directory = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let entry = retained(directory.path());
        let fingerprint = chat::exited_queue_fingerprint(["one"]);
        let file = chat::Attachment::file(directory.path().join("typed.txt"));
        Arc::make_mut(&mut app.durable).kept_chat_drafts.insert(
            entry.card,
            crate::model::KeptChatDraft {
                text: "independently typed".into(),
                attachments: vec![file.clone()],
                waiting: vec![chat::QueuedMessage::new(
                    "one".into(),
                    "already returned".into(),
                )],
                confirmed_waiting: Some(Box::new(crate::model::ConfirmedQueueSource {
                    source: entry.session.clone(),
                    account_scope: None,
                    confirmed_session: entry.session.launch.session_id.clone(),
                    fingerprint: Some(fingerprint),
                    direct_queue_ids: None,
                })),
                closed_at_unix_ms: unix_millis(),
                ..Default::default()
            },
        );

        // An older window still holds the escrow. The selected row's
        // asynchronous store check has just confirmed it was returned.
        let attempt = 1;
        app.resume_ui.queued_draft_check = Some(attempt);
        app.resume_ui.loading = true;
        drop(app.update_resume(Action::QueuedDraftChecked(
            attempt,
            Box::new(entry.clone()),
            Some((entry.session.id, fingerprint)),
            false,
        )));
        let (card, attempt) = reopening(&app);
        drop(app.update_resume(Action::Prepared(
            card,
            attempt,
            Ok(Some(Box::new(successor(&entry.session)))),
            None,
        )));
        let target = chat_runtime_attempt(&app, card);
        let handle = fixture_handle(&app, card, entry.session.launch.session_id.as_deref());
        answer_start(&mut app, target, Ok(handle));
        let saved = app.persistent_workspace();
        assert_eq!(saved.chat_drafts[&card].trim(), "independently typed");
        assert_eq!(saved.chat_draft_attachments[&card], [file]);
        assert!(!saved.kept_chat_drafts.contains_key(&entry.card));
    }

    #[test]
    fn a_placeholder_superseded_from_another_channel_closes_with_the_switch() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let entry = retained(directory.path());
        let prepared = successor(&entry.session);
        drop(app.resume_saved_conversation(entry));
        let (card, attempt) = reopening(&app);
        // Another window put the conversation in a channel meanwhile.
        let existing = CardId::new();
        let channel = crate::model::ChannelId::new();
        let project = ProjectId::new();
        app.sidebar_model.projects.push(SidebarProject::new(
            project,
            RepositoryId::new(),
            "project".into(),
            directory.path().into(),
            vec![crate::sidebar::SidebarWorktree::from_durable(
                crate::model::WorktreeId::new(),
                directory.path().into(),
                Some("main".into()),
            )],
            Vec::new(),
        ));
        let durable = Arc::make_mut(&mut app.durable);
        durable.cards.push(CardState {
            id: existing,
            generation: durable.generation,
            title: "Review peripheral Rust modules".into(),
            width_fraction: 0.5,
            existence: Existence::Open,
            kind: CardKind::Chat(prepared.clone()),
        });
        durable.channels.push(crate::model::ProjectChannel {
            id: channel,
            project_id: project,
            title: "Parser".into(),
            title_source: Default::default(),
            ordinal: 1,
            shared: false,
            cards: vec![existing],
            focused: Some(existing),
            checkout: None,
        });
        app.refresh_sidebar_channels();

        drop(app.update_resume(prepared_answer(card, attempt, Ok(Some(Box::new(prepared))))));
        // The channel holding it is shown, and the placeholder is gone with
        // the strip it was on, rather than left waiting off screen.
        assert_eq!(app.durable.active_channel, Some(channel));
        assert!(app.workspace.order().all(|id| id != card));
        assert!(!app.card_state(card).unwrap().existence.is_open());
        assert!(!app.reopen_pending(card));
        assert!(!app.chat_start_began(card));
        assert!(
            app.recently_closed
                .iter()
                .all(|(closed, _)| closed.id != card)
        );
    }

    #[test]
    fn a_reopen_answered_after_its_folder_went_away_fails_in_place() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        // An unstarted successor with no saved transcript to show read-only
        // in its place.
        let mut entry = saved(directory.path());
        entry.session.proof = None;
        entry.session.launch.session_id = Some("unsaved-thread".into());
        assert!(chat::is_unstarted_resume_successor(&entry.session));
        assert!(!entry.session.launch.needs_read_only_history());
        drop(app.resume_saved_conversation(entry));
        let (card, attempt) = reopening(&app);
        let path = directory.path().to_path_buf();
        drop(directory);
        // With no daemon to vouch for it, it would resume on its own.
        drop(app.update_resume(prepared_answer(card, attempt, Ok(None))));
        assert!(app.reopen_failed(card));
        assert!(!app.chat_start_began(card));
        assert!(matches!(app.cards.get(&card),
            Some(CardRuntime::Failed(failure))
                if failure.message().contains(&path.display().to_string())));
    }

    #[test]
    fn picker_search_and_stale_results_do_not_change_the_workspace() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.resume_ui.open = true;
        app.resume_ui.generation = 2;
        list(&mut app, 1, vec![saved(directory.path())]);
        assert!(app.resume_ui.rows.is_empty());
        list(&mut app, 2, vec![saved(directory.path())]);
        assert!(app.resume_ui.indexing.is_none());
        let _ = app.update_resume(Action::Query("PERIPHERAL".into()));
        assert_eq!(app.resume_ui.visible.len(), 1);
        let _ = app.update_resume(Action::Query("rust review".into()));
        assert_eq!(app.resume_ui.visible.len(), 1);
        let _ = app.update_resume(Action::Query("not this conversation".into()));
        assert!(app.resume_ui.visible.is_empty());
        let _ = app.update_resume(Action::Submit);
        assert!(app.durable.cards.is_empty());
        let _ = app.update_resume(Action::Close);
        list(&mut app, 2, vec![saved(directory.path())]);
        assert!(!app.resume_ui.open);
        assert!(app.durable.cards.is_empty());
    }

    /// Newer conversations found while the picker is open land above the
    /// selection, which stays on the newest until the reader moves it, and
    /// then stays with the row they moved to.
    #[test]
    fn the_selection_follows_the_reader_not_the_arrivals() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.resume_ui.open = true;
        let generation = app.resume_ui.generation;
        let older = saved(directory.path());
        let _ = app.update_resume(Action::Indexed(
            generation,
            Progress::saved(vec![older.clone()], vec![older.session.clone()]),
        ));
        let found = |updated_at_unix_ms| found(directory.path(), "Newer", updated_at_unix_ms);
        let arrive = |app: &mut Cagents, updated_at_unix_ms| {
            let _ = app.update_resume(Action::Indexed(
                generation,
                Progress::Found {
                    conversations: vec![found(updated_at_unix_ms)],
                    titles: Vec::new(),
                    matched: Vec::new(),
                    read: 1,
                },
            ));
        };
        let selected = |app: &Cagents| app.resume_ui.selected_row().unwrap().card;
        arrive(&mut app, 2);
        assert_ne!(selected(&app), older.card, "the newest is first");
        let _ = app.resume_key_event(&keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(keyboard::key::Named::ArrowDown),
            modified_key: keyboard::Key::Named(keyboard::key::Named::ArrowDown),
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        });
        assert_eq!(selected(&app), older.card);
        arrive(&mut app, 3);
        assert_eq!(selected(&app), older.card, "the reader's choice holds");
        let _ = app.update_resume(Action::Indexed(
            generation,
            Progress::Found {
                conversations: (4..104).map(found).collect(),
                titles: Vec::new(),
                matched: Vec::new(),
                read: 1,
            },
        ));
        assert_eq!(selected(&app), older.card);
        assert_eq!(
            app.resume_ui.selected_index(),
            102,
            "it moves down past the hundred newer rows"
        );
    }

    fn press(app: &mut Cagents, key: keyboard::key::Named) {
        let _ = app.resume_key_event(&keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(key),
            modified_key: keyboard::Key::Named(key),
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        });
    }

    /// Every match is in the one list: the keyboard walks past what a
    /// screen holds without asking for more, and stops at the last.
    #[test]
    fn the_keyboard_reaches_every_row() {
        use keyboard::key::Named;
        let directory = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.resume_ui.open = true;
        let generation = app.resume_ui.generation;
        list(
            &mut app,
            generation,
            (0..120).map(|_| saved(directory.path())).collect(),
        );
        assert_eq!(app.resume_ui.visible.len(), 120);
        for _ in 0..12 {
            press(&mut app, Named::PageDown);
        }
        assert_eq!(app.resume_ui.selected_index(), 12 * PAGE_STEP);
        while app.resume_ui.selected_index() < 110 {
            press(&mut app, Named::ArrowDown);
        }
        for _ in 0..10 {
            press(&mut app, Named::PageDown);
        }
        assert_eq!(app.resume_ui.selected_index(), 119, "and stops at the last");
        press(&mut app, Named::PageUp);
        assert_eq!(app.resume_ui.selected_index(), 119 - PAGE_STEP);
        press(&mut app, Named::ArrowDown);
        press(&mut app, Named::ArrowUp);
        assert_eq!(app.resume_ui.selected_index(), 119 - PAGE_STEP);
    }

    /// Focus stays in the search while the keys move the selection, so the
    /// search names the chosen conversation to a screen reader: an editable
    /// combo box over the matches' list box, whose active descendant is the
    /// chosen row, the one option marked selected. Only the rows in and near
    /// view are built, so each says where it is among all the matches.
    #[test]
    fn the_search_names_the_chosen_conversation_to_assistive_technologies() {
        use iced::advanced::{Layout, layout, widget::Tree};
        use iced_accessibility::{
            A11yId, IdEq,
            accesskit::{NodeId, Role},
        };
        use keyboard::key::Named;
        let directory = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.resume_ui.open = true;
        let generation = app.resume_ui.generation;
        list(
            &mut app,
            generation,
            (0..120).map(|_| saved(directory.path())).collect(),
        );
        // The list's view, as it reports it once drawn.
        let offset = app.resume_ui.results.offset();
        app.resume_ui.results.reported(offset, 400.0);
        let check = |app: &Cagents| {
            let renderer = crate::app::tests::headless_renderer();
            let mut element = app.resume_dialog().expect("the picker is open");
            let mut tree = Tree::new(element.as_widget());
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(iced::Size::ZERO, iced::Size::new(1200.0, 900.0)),
            );
            let accessible = element.as_widget().a11y_nodes(
                Layout::new(&node),
                &tree,
                iced::mouse::Cursor::Unavailable,
            );
            let nodes: Vec<_> = accessible
                .root()
                .iter()
                .chain(accessible.children())
                .collect();
            let by_id = |id: NodeId| {
                let id = A11yId::from(id);
                nodes
                    .iter()
                    .find(|node| IdEq::eq(node.id(), &id))
                    .map(|node| node.node())
                    .expect("the node is in the tree")
            };
            let row = |card| NodeId::from(A11yId::from(view::row_id(card)));
            let index = app.resume_ui.selected_index();
            let chosen = app.resume_ui.selected_row().unwrap().card;
            let field = nodes
                .iter()
                .map(|node| node.node())
                .find(|node| node.role() == Role::EditableComboBox)
                .expect("the search reads as a combo box");
            assert_eq!(field.active_descendant(), Some(row(chosen)));
            let [list] = field.controls() else {
                panic!("the search controls one list: {:?}", field.controls());
            };
            let list = by_id(*list);
            assert_eq!(list.role(), Role::ListBox);
            assert!(list.children().contains(&row(chosen)));
            let option = by_id(row(chosen));
            assert_eq!(option.role(), Role::ListBoxOption);
            assert_eq!(option.is_selected(), Some(true));
            assert_eq!(option.position_in_set(), Some(index));
            assert_eq!(option.size_of_set(), Some(120));
            let others: Vec<_> = list
                .children()
                .iter()
                .filter(|id| **id != row(chosen))
                .map(|id| by_id(*id))
                .collect();
            assert!(!others.is_empty(), "the rows near it are built too");
            for other in others {
                assert_eq!(other.role(), Role::ListBoxOption);
                assert_eq!(other.is_selected(), Some(false));
            }
        };
        check(&app);
        press(&mut app, Named::PageDown);
        press(&mut app, Named::PageDown);
        press(&mut app, Named::ArrowDown);
        assert_eq!(app.resume_ui.selected_index(), 2 * PAGE_STEP + 1);
        check(&app);
    }

    /// `/resume` lists conversations to go to, so the one it was typed in,
    /// where the reader already is, is not among them.
    #[test]
    fn resume_does_not_offer_the_conversation_it_was_typed_in() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.resume_ui.open = true;
        let generation = app.resume_ui.generation;
        let here = SavedConversation {
            open: true,
            updated_at_unix_ms: 2,
            ..saved(directory.path())
        };
        let earlier = saved(directory.path());
        app.resume_ui.asked_from = Some(here.card);
        list(&mut app, generation, vec![here, earlier.clone()]);
        let listed = app
            .resume_ui
            .visible
            .iter()
            .map(|&index| app.resume_ui.rows[index].card)
            .collect::<Vec<_>>();
        assert_eq!(listed, [earlier.card]);
    }

    /// The picker opens on its project, with its worktree and every
    /// project a keystroke away, each counted.
    /// Tab chooses where to look, so COSMIC's traversal is off while the
    /// picker is open: otherwise the keyboard leaves the search for a scope
    /// button, and Enter presses it instead of resuming.
    #[test]
    fn the_picker_owns_tab_while_open() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.core.set_keyboard_nav(true);
        drop(app.update_resume(Action::Open));
        assert!(app.resume_ui.open);
        assert!(!app.core.keyboard_nav());
        drop(app.update_resume(Action::Close));
        assert!(app.core.keyboard_nav(), "the reader's setting comes back");

        app.core.set_keyboard_nav(false);
        drop(app.update_resume(Action::Open));
        drop(app.update_resume(Action::Close));
        assert!(!app.core.keyboard_nav(), "an existing choice is kept");
    }

    #[test]
    fn the_picker_looks_in_its_project_until_told_to_look_wider() {
        let project = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let worktree = project.path().join(".worktrees/fix-auth");
        std::fs::create_dir_all(&worktree).unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.resume_ui.open = true;
        app.resume_ui.scope = Some(Scope {
            reach: Reach::Project,
            project: "project".into(),
            roots: vec![project.path().into()],
            worktree: Some(WorktreeScope {
                label: "fix-auth".into(),
                roots: vec![worktree.clone()],
                nested: Vec::new(),
            }),
        });
        let entry = |directory: &Path| {
            let mut entry = saved(directory);
            entry.card = CardId::new();
            entry.session.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
            entry
        };
        let inside = entry(&project.path().join("src"));
        let branch = entry(&worktree);
        let outside = entry(elsewhere.path());
        let generation = app.resume_ui.generation;
        list(
            &mut app,
            generation,
            vec![inside.clone(), branch.clone(), outside.clone()],
        );
        let listed = |app: &Cagents| {
            let mut cards = app
                .resume_ui
                .visible
                .iter()
                .map(|&index| app.resume_ui.rows[index].card)
                .collect::<Vec<_>>();
            cards.sort();
            cards
        };
        let sorted = |mut cards: Vec<CardId>| {
            cards.sort();
            cards
        };
        assert_eq!(listed(&app), sorted(vec![inside.card, branch.card]));
        assert_eq!(app.resume_ui.counts, [1, 2, 3]);
        let tab = |app: &mut Cagents, shift: bool| {
            let mut event = crate::app::dialog_ui::tests::key_press(keyboard::key::Named::Tab);
            if let keyboard::Event::KeyPressed { modifiers, .. } = &mut event {
                *modifiers = if shift {
                    keyboard::Modifiers::SHIFT
                } else {
                    keyboard::Modifiers::empty()
                };
            }
            assert!(
                app.resume_key_event(&event).is_some(),
                "Tab chooses where to look"
            );
        };
        tab(&mut app, false);
        assert_eq!(listed(&app).len(), 3, "everywhere");
        tab(&mut app, false);
        assert_eq!(listed(&app), [branch.card], "wraps around to the worktree");
        tab(&mut app, true);
        assert_eq!(listed(&app).len(), 3, "Shift+Tab goes back");
        let _ = app.update_resume(Action::Reach(Reach::Project));
        let _ = app.update_resume(Action::Query("zzzz".into()));
        assert!(listed(&app).is_empty());
        assert_eq!(app.resume_ui.counts, [0, 0, 0]);
    }

    /// A word in the title ranks above the same word elsewhere in the
    /// conversation, which ranks above a loose match of the title.
    #[test]
    fn search_ranks_the_title_over_what_was_said_over_a_loose_match() {
        let directory = tempfile::tempdir().unwrap();
        let row = |title: &str, asked: &str, updated_at_unix_ms| {
            let mut found = found(directory.path(), title, updated_at_unix_ms);
            found.summary = Arc::new(scan::Summary {
                asked: asked.into(),
                ..scan::Summary::clone(&found.summary)
            });
            Row::found(found, Provider::Claude, String::new(), "project".into())
        };
        let rows = vec![
            row("Rename the parser", "", 4),
            row("Sweep warnings", "the parser panics on empty input", 3),
            row("Port a rewrite", "", 2),
            row("Parser recovery", "", 1),
            row("Unrelated", "", 0),
        ];
        let titles = |rows: &[Row], query: &str| {
            let (visible, _) = resume_matches(rows, query, None);
            visible
                .into_iter()
                .map(|index| rows[index].title.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            titles(&rows, "parser"),
            ["Parser recovery", "Rename the parser", "Sweep warnings"]
        );
        assert_eq!(titles(&rows, "prt rwrt"), ["Port a rewrite"]);
        assert_eq!(titles(&rows, "empty parser"), ["Sweep warnings"]);
        assert_eq!(
            titles(&rows, "").len(),
            5,
            "an empty search lists everything, newest first"
        );

        // A word that names only where conversations ran matches them all
        // alike, so they stay newest first rather than shortest title first.
        let place = |title: &str, place: &str, updated_at_unix_ms| {
            let found = found(directory.path(), title, updated_at_unix_ms);
            Row::found(found, Provider::Claude, String::new(), place.into())
        };
        let rows = vec![
            place(
                "Move the billing exports to the new queue",
                "old-migration",
                3,
            ),
            place("Profile", "old-migration", 2),
            place("Draft the release notes", "main", 1),
        ];
        assert_eq!(
            titles(&rows, "old-migration"),
            ["Move the billing exports to the new queue", "Profile"]
        );
    }

    #[test]
    fn ages_and_sizes_read_at_a_glance() {
        let now = 1_800_000_000_000;
        let minute = 60_000;
        let age = |at| age(now, at).unwrap().text;
        assert_eq!(age(now - 20_000), "Just now");
        assert_eq!(age(now - 5 * minute), "5 min ago");
        assert_eq!(age(now - 3 * 60 * minute), "3 hours ago");
        assert_eq!(age(now + minute), "Just now", "a clock behind the file");
        assert_eq!(chat::approximate_size(512), "512 B");
        assert_eq!(chat::approximate_size(12_300), "12.3 KB");
        assert_eq!(chat::approximate_size(220_000_000), "220 MB");
        assert_eq!(messages(1), "1 message");
        assert_eq!(messages(42), "42 messages");
    }

    /// Saved conversations are listed before any history is read; a found
    /// copy of one only lends it the provider's title; and the newest found
    /// arrive first and alone.
    #[test]
    fn indexing_lists_saved_conversations_first_and_found_ones_newest_first() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("claude");
        let account = crate::account::Account {
            provider: Provider::Claude,
            home: crate::account::AccountHome::Linked {
                key: uuid::Uuid::new_v4(),
                path: home.clone(),
            },
        };
        let seed = chat::fresh_session(
            Provider::Claude,
            TerminalId::new(),
            root.path().into(),
            &account,
        )
        .unwrap();
        let projects = provider_root(&seed).join("projects/project");
        std::fs::create_dir_all(&projects).unwrap();
        let ids = (0..FIRST_BATCH + 2)
            .map(|_| uuid::Uuid::new_v4().to_string())
            .collect::<Vec<_>>();
        for (age, id) in ids.iter().enumerate() {
            let path = projects.join(format!("{id}.jsonl"));
            std::fs::write(
                &path,
                format!(
                    "{}\n",
                    serde_json::json!({"type":"user","sessionId":id,"cwd":root.path(),"message":{"content":format!("Review prompt {age}")}})
                ),
            )
            .unwrap();
            let modified = std::time::SystemTime::now() - Duration::from_secs(age as u64 * 60);
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(modified)
                .unwrap();
        }
        let mut entry = saved(root.path());
        entry.session = seed.clone();
        entry.session.launch.session_id = Some(ids[1].clone());
        entry.title = Provider::Claude.chat_title().into();
        // One cagents already named keeps its name over a first message.
        let mut named = saved(root.path());
        named.session = seed.clone();
        named.session.launch.session_id = Some(ids[3].clone());
        named.title = "Flaky tests".into();
        let mut progress = Vec::new();
        index(
            Ok(vec![entry.clone(), named]),
            &HashSet::new(),
            vec![(seed, account)],
            Histories::Local(Default::default(), None),
            Vec::new(),
            &AtomicBool::new(false),
            |step| {
                progress.push(step);
                true
            },
        );
        let Progress::Saved { entries, .. } = &progress[0] else {
            panic!("saved conversations come first")
        };
        assert_eq!(entries.len(), 2);
        assert!(matches!(progress[1], Progress::Counted(count) if count == ids.len()));
        let Progress::Found {
            conversations,
            titles,
            matched,
            read,
        } = &progress[2]
        else {
            panic!("the newest conversations come next")
        };
        assert_eq!(*read, FIRST_BATCH);
        assert_eq!(conversations.len(), FIRST_BATCH - 2);
        assert_eq!(conversations[0].id(), ids[0]);
        assert_eq!(conversations[1].id(), ids[2]);
        assert_eq!(titles, &[(entry.card, "Review prompt 1".to_owned())]);
        // Both saved conversations learn what their transcripts say.
        assert_eq!(matched.len(), 2);
        let Progress::Found { read, .. } = &progress[3] else {
            panic!("the rest follow")
        };
        assert_eq!(*read, ids.len());
        // Nobody listening stops indexing at once.
        let mut steps = 0;
        index(
            Ok(Vec::new()),
            &HashSet::new(),
            Vec::new(),
            Histories::Local(Default::default(), None),
            Vec::new(),
            &AtomicBool::new(false),
            |_| {
                steps += 1;
                false
            },
        );
        assert_eq!(steps, 1);
    }

    const OUTSIDE: &str = "61d4342c-6107-4eeb-9f69-bd7ce741ea0d";
    const KNOWN: &str = "0b5f3c1e-2d4a-4f6b-8c7d-9e0f1a2b3c4d";
    const ANOTHER: &str = "1c6a4d2f-3e5b-4a7c-9d8e-0f1a2b3c4d5e";
    const LATER: &str = "2d7b5e3a-4f6c-4b8d-8e9f-1a2b3c4d5e6f";
    const KEPT: &str = "3e8c6f4b-5a7d-4c9e-9f0a-2b3c4d5e6f7a";

    /// What Antigravity answers when asked for its conversations.
    fn listened(app: &mut Cagents, listed: Option<Vec<Listed>>, held: &[&str]) {
        answered(app, listed.map(|listed| Ok(Some(listed))), held);
    }

    fn answered(
        app: &mut Cagents,
        listed: Option<Result<Option<Vec<Listed>>, Unlisted>>,
        held: &[&str],
    ) {
        let account = crate::account::Account::system(Provider::Antigravity).id();
        let _ = app.update_resume(Action::Listed(Box::new(Listened {
            account,
            listed,
            held: held.iter().map(|id| (*id).to_owned()).collect(),
            missing: Vec::new(),
            unreached: None,
        })));
    }

    fn conversation(id: &str, directory: &Path, title: &str, updated_at_unix_ms: i64) -> Listed {
        Listed {
            id: id.into(),
            directory: directory.into(),
            title: Some(title.into()),
            updated_at_unix_ms: Some(updated_at_unix_ms),
        }
    }

    fn antigravity_seed(directory: &Path) -> chat::Session {
        chat::fresh_session(
            Provider::Antigravity,
            TerminalId::new(),
            directory.into(),
            &crate::account::Account::system(Provider::Antigravity),
        )
        .unwrap()
    }

    /// Opens the picker afresh, as `open_resume` does, without its indexer.
    fn reopen(app: &mut Cagents) -> u64 {
        let state = &mut app.resume_ui;
        state.open = true;
        state.generation += 1;
        state.rows.clear();
        state.visible.clear();
        state.selected = None;
        state.asking.clear();
        state.seed_homes.clear();
        state.hidden = None;
        state.generation
    }

    fn listed_titles(app: &Cagents) -> Vec<(&str, bool)> {
        let state = &app.resume_ui;
        state
            .visible
            .iter()
            .map(|&index| (state.rows[index].title.as_str(), state.rows[index].held))
            .collect()
    }

    fn picker_with_stale_listing(directory: &Path) -> (Cagents, Vec<Listed>, SavedConversation) {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let seed = antigravity_seed(directory);
        let generation = reopen(&mut app);
        let _ = app.update_resume(Action::Indexed(
            generation,
            Progress::saved(Vec::new(), vec![seed.clone()]),
        ));
        let listing = vec![
            conversation(OUTSIDE, directory, "Newest", 40),
            conversation(ANOTHER, directory, "Earlier", 20),
            conversation(KEPT, directory, "Oldest", 10),
        ];
        listened(&mut app, Some(listing.clone()), &[]);
        let account = Account::system(Provider::Antigravity).id();
        app.resume_ui.listings.get_mut(&account).unwrap().at =
            Some(std::time::Instant::now() - LISTING_FRESH);

        let other = SavedConversation {
            title: "Claude conversation".into(),
            updated_at_unix_ms: 30,
            ..saved(directory)
        };
        let generation = reopen(&mut app);
        let _ = app.update_resume(Action::Indexed(
            generation,
            Progress::saved(vec![other.clone()], vec![seed]),
        ));
        assert_eq!(app.resume_ui.asking, [0]);
        assert_eq!(
            listed_titles(&app),
            [
                ("Newest", false),
                ("Claude conversation", false),
                ("Earlier", false),
                ("Oldest", false),
            ]
        );
        (app, listing, other)
    }

    #[test]
    fn refresh_keeps_the_selected_conversation_as_the_submit_target() {
        let directory = tempfile::tempdir().unwrap();
        let (mut app, listing, other) = picker_with_stale_listing(directory.path());
        press(&mut app, keyboard::key::Named::ArrowDown);
        let selected = |app: &Cagents| app.resume_ui.selected_row().unwrap().card;
        assert_eq!(selected(&app), other.card);

        listened(&mut app, Some(listing), &[]);

        assert_eq!(selected(&app), other.card);
        let _ = app.update_resume(Action::Submit);
        assert!(!app.resume_ui.open);
        let opened = app.card_state(app.workspace.focused().unwrap()).unwrap();
        let CardKind::Chat(session) = &opened.kind else {
            panic!("submitting opens a conversation");
        };
        assert_eq!(session.launch.provider, Provider::Claude);
        assert_eq!(session.launch.session_id, other.session.launch.session_id);
    }

    #[test]
    fn refresh_keeps_the_first_conversation_chosen_with_the_keyboard() {
        use keyboard::key::Named::{ArrowDown, ArrowUp};

        let directory = tempfile::tempdir().unwrap();
        let (mut app, mut listing, other) = picker_with_stale_listing(directory.path());
        let newer = listing.remove(0);
        listened(&mut app, Some(listing.clone()), &[]);
        assert_eq!(app.resume_ui.row_at(0).unwrap().card, other.card);
        press(&mut app, ArrowDown);
        press(&mut app, ArrowUp);

        listing.push(newer);
        listened(&mut app, Some(listing), &[]);

        assert_eq!(app.resume_ui.row_at(0).unwrap().title, "Newest");
        assert_eq!(app.resume_ui.selected_row().unwrap().card, other.card);
        let _ = app.update_resume(Action::Submit);
        assert!(!app.resume_ui.open);
        let opened = app.card_state(app.workspace.focused().unwrap()).unwrap();
        let CardKind::Chat(session) = &opened.kind else {
            panic!("submitting opens a conversation");
        };
        assert_eq!(session.launch.session_id, other.session.launch.session_id);
    }

    #[test]
    fn refresh_keeps_the_pointed_conversation_when_it_is_saved() {
        let directory = tempfile::tempdir().unwrap();
        let (mut app, mut listing, _) = picker_with_stale_listing(directory.path());
        let listed_card = app.resume_ui.row_at(0).unwrap().card;
        let _ = app.update_resume(Action::Point(0, listed_card));

        listing.push(conversation(LATER, directory.path(), "Later", 50));
        listened(&mut app, Some(listing), &[]);

        assert_eq!(app.resume_ui.row_at(0).unwrap().title, "Later");
        assert_eq!(app.resume_ui.selected_row().unwrap().card, listed_card);

        let seed = app.resume_ui.seeds[0].clone();
        let mut session = seed.clone();
        session.launch.session_id = Some(OUTSIDE.into());
        let entry = SavedConversation {
            card: CardId::new(),
            title: "Saved conversation".into(),
            session,
            open: false,
            updated_at_unix_ms: 40,
        };
        let generation = app.resume_ui.generation;
        let _ = app.update_resume(Action::Indexed(
            generation,
            Progress::saved(vec![entry.clone()], vec![seed]),
        ));

        assert!(app.resume_ui.rows.iter().all(|row| row.card != listed_card));
        assert_eq!(app.resume_ui.row_at(0).unwrap().title, "Later");
        assert_eq!(app.resume_ui.selected_row().unwrap().card, entry.card);
    }

    #[test]
    fn refresh_selects_the_best_match_when_the_selected_conversation_disappears() {
        let directory = tempfile::tempdir().unwrap();
        let (mut app, mut listing, _) = picker_with_stale_listing(directory.path());
        press(&mut app, keyboard::key::Named::ArrowDown);
        press(&mut app, keyboard::key::Named::ArrowDown);
        assert_eq!(app.resume_ui.selected_row().unwrap().title, "Earlier");

        listing.retain(|conversation| conversation.id != ANOTHER);
        listened(&mut app, Some(listing), &[]);

        assert_eq!(
            listed_titles(&app),
            [
                ("Newest", false),
                ("Claude conversation", false),
                ("Oldest", false)
            ]
        );
        assert_eq!(app.resume_ui.selected_row().unwrap().title, "Newest");
    }

    /// Antigravity's conversations are listed as it lists them, those
    /// started outside cagents too; one cagents saved goes by the name the
    /// agent gives it; and only one something holds is said to run, however
    /// recently any was active.
    #[test]
    fn an_agent_lists_its_conversations_and_says_which_are_held() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let generation = reopen(&mut app);
        let seed = antigravity_seed(directory.path());
        let mut known = SavedConversation {
            card: CardId::new(),
            title: Provider::Antigravity.chat_title().into(),
            session: seed.clone(),
            open: false,
            updated_at_unix_ms: 1_000,
        };
        known.session.launch.session_id = Some(KNOWN.into());
        let _ = app.update_resume(Action::Indexed(
            generation,
            Progress::saved(vec![known.clone()], vec![seed.clone()]),
        ));
        assert_eq!(app.resume_ui.asking, [0]);
        assert_eq!(app.resume_asking().as_deref(), Some("Antigravity"));

        let now = chat::now_ms().unwrap() as i64;
        listened(
            &mut app,
            Some(vec![
                conversation(OUTSIDE, directory.path(), "From the terminal", now),
                conversation(
                    KNOWN,
                    directory.path(),
                    "Filter environment variables",
                    now - 1,
                ),
            ]),
            &[OUTSIDE],
        );
        assert!(app.resume_ui.asking.is_empty());
        assert_eq!(
            listed_titles(&app),
            [
                ("From the terminal", true),
                ("Filter environment variables", false),
            ]
        );
        let state = &app.resume_ui;
        assert!(matches!(state.rows[1].source, Source::Saved(_)));
        assert_eq!(state.rows[1].updated_at_unix_ms, now - 1);
        // Active this very moment, but held by nothing: no warning.
        assert_eq!(
            resume_warning(&state.rows[0], now, false).as_deref(),
            Some("Antigravity has it open in another window or terminal now.")
        );
        assert_eq!(resume_warning(&state.rows[1], now, false), None);
        let outside = state.rows[0].card;

        // Asked again, the agent no longer lists one; the one it still
        // lists keeps its row.
        listened(
            &mut app,
            Some(vec![
                conversation(OUTSIDE, directory.path(), "From the terminal", now),
                conversation(ANOTHER, directory.path(), "Another", 500),
            ]),
            &[],
        );
        let state = &app.resume_ui;
        assert_eq!(state.rows.len(), 3);
        assert_eq!(state.rows[0].card, outside);
        assert!(!state.rows[0].held);
        let row = &state.rows[0];
        let Source::Listed { seed: 0, id } = &row.source else {
            panic!("a listed conversation resumes by its seed")
        };
        let session = catalog::resumed(&state.seeds[0], id, &row.directory, None).unwrap();
        assert_eq!(session.launch.session_id.as_deref(), Some(OUTSIDE));
        assert_eq!(session.launch.provider, Provider::Antigravity);
    }

    /// Opening the picker again while the agent is still being asked asks
    /// no second one, and lists its answer when it comes; opening it again
    /// soon after lists at once what it answered, asking only whether
    /// something holds those conversations.
    #[test]
    fn an_agent_is_asked_once_however_often_the_picker_opens() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let seed = antigravity_seed(directory.path());
        let generation = reopen(&mut app);
        let _ = app.update_resume(Action::Indexed(
            generation,
            Progress::saved(Vec::new(), vec![seed.clone()]),
        ));
        assert_eq!(app.resume_ui.in_flight.len(), 1);
        let generation = reopen(&mut app);
        let _ = app.update_resume(Action::Indexed(
            generation,
            Progress::saved(Vec::new(), vec![seed.clone()]),
        ));
        assert_eq!(app.resume_ui.asking, [0]);
        assert_eq!(app.resume_ui.in_flight.len(), 1);
        listened(
            &mut app,
            Some(vec![conversation(LATER, directory.path(), "Later", 5_000)]),
            &[],
        );
        assert!(app.resume_ui.in_flight.is_empty());
        assert_eq!(listed_titles(&app), [("Later", false)]);

        let generation = reopen(&mut app);
        let _ = app.update_resume(Action::Indexed(
            generation,
            Progress::saved(Vec::new(), vec![seed]),
        ));
        assert!(app.resume_ui.asking.is_empty());
        assert!(app.resume_ui.in_flight.is_empty());
        assert_eq!(listed_titles(&app), [("Later", false)]);
        // Whether something holds them comes after.
        listened(&mut app, None, &[LATER]);
        assert_eq!(listed_titles(&app), [("Later", true)]);
        // Closed, the picker lists nothing more.
        app.resume_ui.open = false;
        app.resume_ui.rows.clear();
        listened(&mut app, None, &[]);
        assert!(app.resume_ui.rows.is_empty());
    }

    /// The conversation `/resume` was typed in is not listed, and a name the
    /// reader gave one is not replaced by the agent's.
    #[test]
    fn a_listing_keeps_the_readers_conversation_and_names() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let seed = antigravity_seed(directory.path());
        let saved = |id: &str, title: &str| {
            let mut entry = SavedConversation {
                card: CardId::new(),
                title: title.into(),
                session: seed.clone(),
                open: false,
                updated_at_unix_ms: 1,
            };
            entry.session.launch.session_id = Some(id.into());
            entry
        };
        let here = saved(KNOWN, "Here");
        let renamed = saved(KEPT, "My name for it");
        app.chrome_ui
            .user_titles
            .insert(renamed.card, renamed.title.clone());
        let generation = reopen(&mut app);
        app.resume_ui.asked_from = Some(here.card);
        let _ = app.update_resume(Action::Indexed(
            generation,
            Progress::saved(vec![here, renamed], vec![seed]),
        ));
        listened(
            &mut app,
            Some(vec![
                conversation(KNOWN, directory.path(), "The agent's name", 3),
                conversation(KEPT, directory.path(), "The agent's other name", 2),
            ]),
            &[],
        );
        assert_eq!(listed_titles(&app), [("My name for it", false)]);
    }

    /// An agent that cannot answer says so beside the list, in the reader's
    /// terms, and keeps what it listed before; one not installed says
    /// nothing.
    #[test]
    fn an_agent_that_cannot_list_says_why() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let generation = reopen(&mut app);
        let _ = app.update_resume(Action::Indexed(
            generation,
            Progress::saved(Vec::new(), vec![antigravity_seed(directory.path())]),
        ));
        answered(&mut app, Some(Ok(None)), &[]);
        assert!(app.resume_unlisted().is_empty());
        assert!(app.resume_ui.rows.is_empty());
        listened(
            &mut app,
            Some(vec![conversation(KEPT, directory.path(), "Kept", 1)]),
            &[],
        );
        answered(&mut app, Some(Err(Unlisted::Failed)), &[]);
        assert_eq!(app.resume_ui.rows.len(), 1);
        assert_eq!(
            app.resume_unlisted(),
            ["Antigravity did not list its conversations, so these are the ones it listed before."]
        );
        answered(&mut app, Some(Err(Unlisted::SignedOut)), &[]);
        assert_eq!(
            app.resume_unlisted(),
            ["Sign in to Antigravity to list its conversations here."]
        );
        // A device that could not be asked is not the agent's failure: it
        // says so, keeps the rows and is asked again next time.
        let unreached = "Lost the connection to build-server while listing its conversations.";
        let account = crate::account::Account::system(Provider::Antigravity).id();
        app.resume_ui.in_flight.insert(account.clone());
        let _ = app.update_resume(Action::Listed(Box::new(Listened {
            account: account.clone(),
            listed: None,
            held: HashSet::new(),
            missing: Vec::new(),
            unreached: Some(unreached.into()),
        })));
        assert_eq!(app.resume_ui.rows.len(), 1);
        assert_eq!(app.resume_unlisted(), [unreached]);
        assert!(!app.resume_ui.in_flight.contains(&account));
        // Nor is it said twice when the listing failed the same way.
        app.resume_ui.error = Some(unreached.into());
        assert!(app.resume_unlisted().is_empty());
    }

    fn found(directory: &Path, title: &str, updated_at_unix_ms: i64) -> catalog::Found {
        catalog::Found {
            seed: 0,
            path: directory.join("transcript.jsonl"),
            summary: Arc::new(scan::Summary {
                id: uuid::Uuid::new_v4().to_string(),
                directory: directory.into(),
                ..Default::default()
            }),
            title: title.into(),
            bytes: 0,
            titled: true,
            named: true,
            updated_at_unix_ms,
        }
    }

    fn provider_root(seed: &chat::Session) -> PathBuf {
        seed.launch
            .provider
            .session_root(&seed.launch.recipe)
            .unwrap()
    }

    #[test]
    fn pointing_at_a_row_selects_it_and_leaving_keeps_preview_and_highlight_together() {
        use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
        use cosmic::iced::{Event, Point, Size, mouse};
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.resume_ui.open = true;
        for index in 0..20 {
            let mut entry = saved(std::path::Path::new("/fixture"));
            entry.title = format!("Row {index}");
            app.resume_ui
                .rows
                .push(Row::saved(entry, "Fixture".into(), "fixture".into()));
        }
        app.resume_ui.visible = (0..20).collect();
        let mut renderer = crate::app::tests::headless_renderer();
        let size = Size::new(1396.0, 873.0);
        // Moves the real pointer to `to` over the mounted picker and applies
        // what it reports, as the application would.
        let mut point = |app: &mut Cagents, cache: Cache, to: Point| {
            let mut ui =
                UserInterface::build(app.resume_dialog().unwrap(), size, cache, &mut renderer);
            let mut messages = Vec::new();
            let _ = ui.update(
                &[Event::Mouse(mouse::Event::CursorMoved { position: to })],
                mouse::Cursor::Available(to),
                &mut renderer,
                &mut cosmic::iced::advanced::clipboard::Null,
                &mut messages,
            );
            let cache = ui.into_cache();
            for message in messages {
                if let Message::ResumeConversation(action) = message {
                    drop(app.update(Message::ResumeConversation(action)));
                }
            }
            cache
        };
        let row = |app: &Cagents, title: &str| {
            let ui = UserInterface::build(
                app.resume_dialog().unwrap(),
                size,
                Cache::new(),
                &mut crate::app::tests::headless_renderer(),
            );
            let nodes = ui.a11y_nodes(mouse::Cursor::Unavailable);
            let name = format!("Resume {title}");
            let rect = nodes
                .root()
                .iter()
                .chain(nodes.children())
                .find(|node| node.node().label() == Some(name.as_str()))
                .unwrap_or_else(|| panic!("mounted {name}"))
                .node()
                .bounds()
                .unwrap();
            Point::new(
                ((rect.x0 + rect.x1) / 2.0) as f32,
                ((rect.y0 + rect.y1) / 2.0) as f32,
            )
        };
        let selected = |app: &Cagents| app.resume_ui.selected_row().unwrap().title.clone();
        // The pointer crossing rows reaches only the picker, so no update
        // it makes rebuilds the workspace's projection.
        let projections = crate::app::terminal_output_tests::projections();
        let mut cache = Cache::new();
        let second = row(&app, "Row 2");
        cache = point(&mut app, cache, second);
        assert_eq!(selected(&app), "Row 2");
        // Leaving by any side, including below the dialog where the list
        // hears nothing, leaves the selection where it was.
        for outside in [
            Point::new(1300.0, 860.0),
            Point::new(1300.0, 500.0),
            Point::new(600.0, 30.0),
        ] {
            cache = point(&mut app, cache, outside);
            assert_eq!(selected(&app), "Row 2", "{outside:?}");
        }
        let fourth = row(&app, "Row 4");
        cache = point(&mut app, cache, fourth);
        assert_eq!(selected(&app), "Row 4");
        drop(cache);
        // A row reported after the matches changed under it selects nothing.
        let stale = app.resume_ui.rows[app.resume_ui.visible[7]].card;
        drop(app.update(Message::ResumeConversation(Action::Point(3, stale))));
        assert_eq!(selected(&app), "Row 4");
        assert_eq!(
            crate::app::terminal_output_tests::projections(),
            projections
        );
    }
}
