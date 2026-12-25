//! Files of the checkout in front, among the palette's results.
//!
//! The first query that could name a file lists them once, off the update
//! thread: from what the Files view already shows of the checkout, or by the
//! same `git ls-files` it reads. The list is kept while the palette stays
//! open over that checkout. Each query is then ranked off the thread too,
//! one at a time, and until its answer comes the rows on screen are narrowed
//! to those it still finds.
use super::*;
use crate::{
    file_ranking::{self, Candidate, Ranked, rank, split_highlights},
    line_target::LineTarget,
    repository::{MentionFilesRead, MentionFilesUnavailable},
};

/// The most files listed among the other results.
const SHOWN: usize = 8;
/// How long listing the files may take.
const READ_TIME: Duration = Duration::from_secs(20);
/// How long a listing told to stop has to answer with what it reached.
const STOP_TIME: Duration = Duration::from_secs(1);

/// Drops `value` on a thread that may block: freeing every path of a large
/// checkout takes longer than a frame.
fn drop_off_thread<T: Send + 'static>(value: T) {
    match tokio::runtime::Handle::try_current() {
        Ok(runtime) => drop(runtime.spawn_blocking(move || drop(value))),
        Err(_) => drop(value),
    }
}

/// The files one read listed.
#[derive(Clone)]
pub struct Listed {
    files: Arc<Vec<Candidate>>,
    /// The read reached every file, rather than stopping at a bound.
    whole: bool,
}

impl Listed {
    fn new(paths: impl IntoIterator<Item = PathBuf>, whole: bool) -> Self {
        Self {
            files: Arc::new(paths.into_iter().map(Candidate::new).collect()),
            whole,
        }
    }
}

impl Drop for Listed {
    fn drop(&mut self) {
        // A query still being ranked holds them too, and frees them there.
        if let Some(files) = Arc::into_inner(std::mem::take(&mut self.files))
            && !files.is_empty()
        {
            drop_off_thread(files);
        }
    }
}

/// Counts the files: a message or the palette written to a log would
/// otherwise carry every path.
impl std::fmt::Debug for Listed {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Listed")
            .field("files", &self.files.len())
            .field("whole", &self.whole)
            .finish()
    }
}

/// What to do about more files than a listing takes. A device often can't
/// send the Files view of a checkout that large either, so what is offered is
/// what it answers with then: browsing its folders.
fn too_many(on_device: bool) -> &'static str {
    if on_device {
        "There are too many to list from the device. Choose Browse files on the device in the project's menu."
    } else {
        "There are too many to list."
    }
}

/// Where the files are listed from.
enum Source {
    /// What the Files view shows.
    Shown(Arc<RepositorySnapshot>),
    /// The checkout's Git, on the device it is on.
    Checkout(PathBuf),
    /// A folder on this computer that isn't a repository.
    Folder(PathBuf),
}

impl Source {
    fn list(self, cancel: &CancellationToken) -> Result<Listed, String> {
        match self {
            Self::Shown(snapshot) => Ok(Listed::new(
                snapshot
                    .files
                    .paths
                    .iter()
                    .map(|path| path.as_path().to_path_buf()),
                true,
            )),
            Self::Checkout(worktree) => {
                let request = RepositoryRequest::MentionFiles {
                    worktree,
                    previous: None,
                };
                let read = cagents_source_control::answer_repository(request, cancel)?
                    .into_mention_files()?;
                match read {
                    MentionFilesRead::Listed { paths, .. } => Ok(Listed::new(
                        paths
                            .into_iter()
                            // An untracked repository inside this one, which
                            // Git names without looking into it.
                            .filter(|path| !path.ends_with('/'))
                            .map(PathBuf::from),
                        true,
                    )),
                    MentionFilesRead::Unavailable(MentionFilesUnavailable::NotRepository) => {
                        Err("This folder isn't a Git repository.".into())
                    }
                    MentionFilesRead::Unavailable(MentionFilesUnavailable::CheckoutMissing) => {
                        Err("This folder isn't there any more.".into())
                    }
                    MentionFilesRead::Unavailable(MentionFilesUnavailable::TooLarge) => {
                        Err(too_many(crate::device::is_remote()).into())
                    }
                    // Only an answer to a list the request named.
                    MentionFilesRead::Unchanged => Err("Git didn't list them.".into()),
                }
            }
            Self::Folder(root) => {
                let found = repository_widget::walk_directory_files(&root, cancel)?;
                Ok(Listed::new(
                    found
                        .files
                        .into_iter()
                        .filter(|file| !file.directory)
                        .map(|file| file.path),
                    found.coverage.stopped.is_none(),
                ))
            }
        }
    }

    /// Lists the files on a thread that may block, within [`READ_TIME`].
    async fn read(self, cancel: CancellationToken) -> Result<Listed, String> {
        let token = cancel.clone();
        let mut reading = tokio::task::spawn_blocking(move || self.list(&token));
        if let Ok(read) = tokio::time::timeout(READ_TIME, &mut reading).await {
            return read.unwrap_or_else(|error| Err(error.to_string()));
        }
        // A folder's walk still answers with what it reached.
        cancel.cancel();
        match tokio::time::timeout(STOP_TIME, reading).await {
            Ok(Ok(Ok(mut listed))) => {
                listed.whole = false;
                Ok(listed)
            }
            _ => Err("Listing them took too long.".into()),
        }
    }
}

#[derive(Debug)]
enum Listing {
    Reading,
    Read(Listed),
    Failed(String),
}

/// The best files for a query, as ranking the whole list found them.
#[derive(Debug)]
struct Answer {
    query: file_ranking::Query,
    rows: Vec<Ranked>,
}

/// The files the open palette searches, and what the last query found.
#[derive(Debug)]
pub(super) struct Files {
    /// The checkout they are in.
    key: ActiveWorktreeKey,
    /// Answers carry the generation they were asked in, so one for a palette
    /// or a checkout since left changes nothing.
    generation: u64,
    cancel: CancellationToken,
    listing: Listing,
    answer: Option<Answer>,
    /// A query is being ranked; the one typed since waits for it.
    ranking: bool,
}

impl Drop for Files {
    /// The palette closing, or going to another checkout, ends the read.
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl Files {
    fn new(key: ActiveWorktreeKey, generation: u64) -> Self {
        Self {
            key,
            generation,
            cancel: CancellationToken::new(),
            listing: Listing::Reading,
            answer: None,
            ranking: false,
        }
    }

    /// Whether the last answer is `query`'s too: the same words, or more of
    /// them where the fewer found nothing.
    fn answers(&self, query: &file_ranking::Query) -> bool {
        self.answer.as_ref().is_some_and(|answer| {
            answer.query.finds_same(query)
                || (answer.rows.is_empty() && query.narrows(&answer.query))
        })
    }

    /// Whether files that `query` finds may still be on their way.
    fn pending(&self, query: &file_ranking::Query) -> bool {
        match self.listing {
            Listing::Reading => true,
            Listing::Read(_) => !self.answers(query),
            Listing::Failed(_) => false,
        }
    }

    /// The files to show for `query`, best first: its answer, or those of
    /// the last answer that it still finds.
    fn shown(&self, query: &file_ranking::Query) -> Vec<(&Candidate, Ranked)> {
        let (Listing::Read(listed), Some(answer)) = (&self.listing, &self.answer) else {
            return Vec::new();
        };
        let rows = if answer.query.finds_same(query) {
            answer.rows.clone()
        } else {
            let last: Vec<usize> = answer.rows.iter().map(|row| row.index).collect();
            rank(&listed.files, query, &[], Some(&last), SHOWN).rows
        };
        rows.into_iter()
            .map(|row| (&listed.files[row.index], row))
            .collect()
    }

    /// The files to rank `query` among, when nothing has and nothing is
    /// being ranked already.
    fn start_ranking(&mut self, query: &file_ranking::Query) -> Option<Arc<Vec<Candidate>>> {
        let Listing::Read(listed) = &self.listing else {
            return None;
        };
        if self.ranking || self.answers(query) {
            return None;
        }
        self.ranking = true;
        Some(Arc::clone(&listed.files))
    }
}

/// How a result a search of its own found answers the query.
#[derive(Debug)]
pub(super) struct Found {
    pub(super) quality: ranking::Quality,
    /// The stretches of the label the query matched.
    pub(super) marks: Vec<std::ops::Range<usize>>,
    /// Where in the label the place it is in starts.
    pub(super) place: usize,
}

impl Cagents {
    /// What the query asks of the files, when it could name one: not in a
    /// picker, nor after a prefix that asks for another kind of result.
    fn palette_file_query(&self) -> Option<file_ranking::Query> {
        if self.palette_is_picker() || self.palette.command_run.is_some() {
            return None;
        }
        let (None, query) = palette_query(self.palette.query.as_deref()?) else {
            return None;
        };
        let query = file_ranking::Query::parse(query.strip_prefix("./").unwrap_or(query));
        (!query.names_nothing()).then_some(query)
    }

    /// The checkout or folder whose files the palette finds: the one the
    /// Files view shows, or New editor would open on. None where this window
    /// has no list of them: a project it only sees on another device, or a
    /// device's folder that isn't a repository.
    fn palette_files_key(&self) -> Option<ActiveWorktreeKey> {
        if self.sidebar_focus() == SidebarFocus::Removed {
            return None;
        }
        let key = self
            .sidebar_state
            .active_worktree()
            .cloned()
            .or_else(|| self.editor_worktree())?;
        let listed = self.sidebar_model.contains_worktree(&key)
            && !self.project_elsewhere(key.project_id)
            && !(crate::device::is_remote() && self.folder_scope(&key));
        listed.then_some(key)
    }

    fn palette_files_source(&self, key: &ActiveWorktreeKey) -> Source {
        if self.folder_scope(key) {
            return Source::Folder(key.canonical_path.clone());
        }
        self.source_control_model(key)
            .filter(|source| source.files_built() && self.worktree_shows_files(key))
            .and_then(|source| source.source_snapshot())
            .map_or_else(
                || Source::Checkout(key.canonical_path.clone()),
                |snapshot| Source::Shown(Arc::clone(snapshot)),
            )
    }

    /// Finds the files the query names: lists them first when nothing has
    /// since the palette opened, and ranks them once they are.
    pub(super) fn find_palette_files(&mut self) -> Task<Message> {
        let Some(query) = self.palette_file_query() else {
            return Task::none();
        };
        let Some(files) = &mut self.palette.files else {
            return self.list_palette_files();
        };
        let Some(candidates) = files.start_ranking(&query) else {
            return Task::none();
        };
        let generation = files.generation;
        cosmic::task::future(async move {
            let asked = query.clone();
            let rows = tokio::task::spawn_blocking(move || {
                rank(&candidates, &asked, &[], None, SHOWN).rows
            })
            .await
            .unwrap_or_default();
            Message::Palette(Action::FilesRanked {
                generation,
                query,
                rows,
            })
        })
    }

    fn list_palette_files(&mut self) -> Task<Message> {
        let Some(key) = self.palette_files_key() else {
            return Task::none();
        };
        self.palette.file_lists = self.palette.file_lists.wrapping_add(1);
        let generation = self.palette.file_lists;
        let source = self.palette_files_source(&key);
        let files = Files::new(key, generation);
        let cancel = files.cancel.clone();
        self.palette.files = Some(files);
        cosmic::task::future(async move {
            Message::Palette(Action::FilesListed {
                generation,
                result: source.read(cancel).await,
            })
        })
    }

    /// Takes the files a read listed, unless the palette has since closed or
    /// gone to another checkout.
    pub(super) fn palette_files_listed(
        &mut self,
        generation: u64,
        result: Result<Listed, String>,
    ) -> Task<Message> {
        let Some(files) = self
            .palette
            .files
            .as_mut()
            .filter(|files| files.generation == generation)
        else {
            return Task::none();
        };
        files.listing = match result {
            Ok(listed) => Listing::Read(listed),
            Err(error) => Listing::Failed(error),
        };
        if matches!(files.listing, Listing::Failed(_)) {
            self.forget_waiting_enter();
        }
        self.find_palette_files()
    }

    /// Shows the files ranked for `query` if it is still the one typed, and
    /// otherwise ranks the one that is.
    pub(super) fn palette_files_ranked(
        &mut self,
        generation: u64,
        query: file_ranking::Query,
        rows: Vec<Ranked>,
    ) -> Task<Message> {
        let typed = self.palette_file_query();
        let Some(files) = self
            .palette
            .files
            .as_mut()
            .filter(|files| files.generation == generation)
        else {
            return Task::none();
        };
        files.ranking = false;
        if !typed.is_some_and(|typed| typed.finds_same(&query)) {
            return self.find_palette_files();
        }
        files.answer = Some(Answer { query, rows });
        let shown = self.show_late_palette_results();
        if self.palette.enter_waits
            && matches!(self.palette.selected, Some(EntryIdentity::File(..)))
        {
            self.palette.enter_waits = false;
            return Task::batch([shown, self.update_palette(Action::Submit)]);
        }
        // Finding nothing, it says so rather than closing on a late Enter.
        self.forget_waiting_enter();
        shown
    }

    /// Lists again when the checkout in front is no longer the one listed,
    /// as when the project was switched or the worktree deleted behind the
    /// open palette, and for the first time when one only now came in front.
    /// Files listed while the palette was on another page, such as a saved
    /// command's input, are ranked on the way back.
    pub(in crate::app) fn follow_palette_files(&mut self) -> Task<Message> {
        let Some(files) = &self.palette.files else {
            return self.find_palette_files();
        };
        if self.palette_files_key().as_ref() == Some(&files.key) {
            return self.find_palette_files();
        }
        self.palette.files = None;
        self.forget_waiting_enter();
        let shown = self.show_late_palette_results();
        Task::batch([shown, self.find_palette_files()])
    }

    /// The results for the files the query finds, in the order ranked.
    pub(super) fn palette_file_entries(&self) -> Vec<Entry> {
        let (Some(files), Some(query)) = (&self.palette.files, self.palette_file_query()) else {
            return Vec::new();
        };
        let shown = files.shown(&query);
        // The files keep the ranker's order, in which initials come before a
        // word inside a name: one found by its letters is only a loose match
        // where no file after it holds the words themselves.
        let named = shown.iter().rposition(|(_, row)| !row.by_letters);
        shown
            .into_iter()
            .enumerate()
            .filter_map(|(place, (candidate, row))| {
                let path = RepoPath::parse(&candidate.path).ok()?;
                let quality = if query.is_name_of(candidate) {
                    ranking::Quality::Named
                } else if named.is_some_and(|last| place <= last) {
                    ranking::Quality::File
                } else {
                    ranking::Quality::FileLetters
                };
                let (folder, name) = candidate.text.split_at(candidate.name);
                let folder = folder.trim_end_matches('/');
                let (in_folder, in_name) =
                    split_highlights(&row.highlights, candidate.name, folder.len());
                let mut label = name.to_owned();
                let mut marks = in_name;
                if !folder.is_empty() {
                    label.push_str(" · ");
                    let start = label.len();
                    label.push_str(folder);
                    marks.extend(
                        in_folder
                            .into_iter()
                            .map(|range| range.start + start..range.end + start),
                    );
                }
                let message = Message::Palette(Action::OpenFile {
                    key: files.key.clone(),
                    path,
                    line: query.line,
                });
                Some(Entry {
                    search: String::new(),
                    also: &[],
                    kind: ranking::Kind::of(&message),
                    label,
                    detail: query
                        .line
                        .map_or_else(String::new, |target| format!("Line {}", target.line))
                        .into(),
                    identity: EntryIdentity::capture(&message),
                    category: entry_category(&message),
                    rank: (place, 0),
                    found: Some(Found {
                        quality,
                        marks,
                        place: name.len(),
                    }),
                    message,
                })
            })
            .collect()
    }

    /// Whether files the query finds may still be on their way.
    pub(super) fn palette_files_pending(&self) -> bool {
        self.palette
            .files
            .as_ref()
            .zip(self.palette_file_query())
            .is_some_and(|(files, query)| files.pending(&query))
    }

    /// Why files the query names may be missing from the results.
    pub(super) fn palette_files_note(&self) -> Option<String> {
        let query = self.palette_file_query()?;
        let files = self.palette.files.as_ref()?;
        match &files.listing {
            Listing::Failed(error) => Some(format!(
                "Files couldn't be read. {}",
                design::failure_cause(error)
            )),
            Listing::Read(listed) if !listed.whole && !files.pending(&query) => {
                Some("This folder is too large to search all of its files.".into())
            }
            Listing::Read(_) | Listing::Reading => None,
        }
    }

    /// Why the file at `key` can't be opened now, left in the notice, as
    /// when its project went to another device's window.
    pub(super) fn refuse_palette_file(&mut self, key: &ActiveWorktreeKey) -> bool {
        if !self.sidebar_model.contains_worktree(key) {
            drop(self.unavailable_palette_result());
            return true;
        }
        if self.refuse_project_elsewhere(key.project_id)
            || self.refuse_in_deleting_worktree(&key.canonical_path)
        {
            self.refuse_in_palette();
            return true;
        }
        false
    }

    /// Opens a file as its row in the Files view does, at `line` when one
    /// was typed.
    pub(super) fn open_palette_file(
        &mut self,
        key: &ActiveWorktreeKey,
        path: &RepoPath,
        line: Option<LineTarget>,
    ) -> Task<Message> {
        if self.modal_is_open() {
            return Task::none();
        }
        let opener = self.panel_opener();
        self.route_panel_open_in(key, path, line, opener)
    }
}

#[cfg(test)]
mod tests;
