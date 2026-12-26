//! A conversation's reported edits, independent of the visible transcript page.
use super::*;
mod scroll_restore;
use crate::chat::{FileChangeKey, FileChangeSource, FilePatchCursor};
use std::{cell::Cell, path::PathBuf, rc::Rc};

// Tasks can outlive a Runtime replacement on the same card. A request ID
// must therefore belong to this process, rather than restart with each State.
static NEXT_REVIEW_REQUEST: AtomicU64 = AtomicU64::new(1);
/// Shown when the agent's process was too busy to answer a query in time.
const UNANSWERED: &str = "The agent was too busy to answer.";
/// Why the reported edits can't be read again: no running agent answers.
const UNREADABLE: &str = "The agent isn't connected";

#[derive(Clone, Copy)]
enum Read<'a> {
    Files(Option<&'a FileChangeKey>),
    Edits,
}

impl Read<'_> {
    /// What a read that stopped when the chat view changed says, and the
    /// name of the control that sends it again.
    fn interrupted(self) -> (&'static str, &'static str) {
        match self {
            Self::Files(_) => (
                "Loading files stopped when the chat view changed.",
                "Try again loading files",
            ),
            Self::Edits => (
                "Loading edits stopped when the chat view changed.",
                "Try again loading edits",
            ),
        }
    }
}

/// Why a read was sent, which decides what is shown while it is answered.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Load {
    /// Asked for by the person, as a page or a retry: what it replaces gives
    /// way to a loading notice.
    #[default]
    Shown,
    /// Following what the conversation reported: what is shown stays, and is
    /// replaced in place once the reply arrives.
    Follow,
    /// Following after a read that stopped when the chat view changed. One
    /// that stops too waits for the next change rather than being sent again.
    Retry,
}

/// What brings the open panel up to date with its conversation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::app) enum Follow {
    /// The conversation published a new snapshot.
    Changed,
    /// The chat came into view.
    Shown,
    /// One of the panel's reads was answered.
    Answered,
}

/// The reads that bring the panel up to date, as [`State::due`] finds them.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Due {
    files: Option<(Option<FileChangeKey>, Load)>,
    edits: Option<(Option<FilePatchCursor>, Load)>,
}

enum LoadError {
    Other(String),
    Interrupted,
}

impl From<String> for LoadError {
    fn from(error: String) -> Self {
        if chat::failure::cache_read::interrupted(&error) {
            Self::Interrupted
        } else if chat::failure::actor_transport::timed_out(&error).is_some() {
            Self::Other(UNANSWERED.into())
        } else {
            Self::Other(error)
        }
    }
}

#[derive(Default)]
pub(super) struct State {
    pub(super) open: bool,
    pub(super) list_scroll: Cell<f32>,
    file_open_request: Option<u64>,
    file_open_line: Option<u32>,
    /// Its worktree's changes were read for it already.
    file_open_read: bool,
    selected: Option<FileChangeKey>,
    /// The edit of the selected file to show first, until the page that
    /// has it arrives.
    seek: Option<Seek>,
    /// The control of the edit card the list was opened from, which closing
    /// it returns the keyboard to.
    pub(super) opened_from: Option<String>,
    pub(super) resolved_path: Option<String>,
    pub(super) list: Option<chat::FileChangesSummary>,
    page: Option<Arc<chat::FileChangePage>>,
    list_request: Option<u64>,
    list_after: Option<FileChangeKey>,
    /// Why the last list read was sent.
    list_load: Load,
    /// The conversation's file revision the last list read followed.
    list_followed: Option<u64>,
    patch_request: Option<u64>,
    /// Where on the selected file's edits the last read started.
    patch_cursor: Option<FilePatchCursor>,
    /// The revision of the selected file's edits that read asked for, which
    /// the store refuses to continue a page from once they changed.
    patch_revision: u64,
    /// Why the last read of the selected file's edits was sent.
    patch_load: Load,
    /// The selected file's revision, where a list read says it, and the
    /// conversation's file revision, that the last read of its edits
    /// followed.
    edits_followed: Option<(Option<u64>, u64)>,
    /// A later page of edits no longer continues the file's edits, which
    /// are therefore read again from the start.
    edits_restart: bool,
    waiting: HashSet<u64>,
    pub(super) patch_index: usize,
    /// The page's patches, read for drawing where the page was received.
    models: Arc<[patch_view::PatchModel]>,
    /// The syntax theme `models` are coloured in.
    theme: crate::settings::SyntaxTheme,
    /// The selected patch as plain text, for one that is not rows.
    patch: Option<tool_text::ToolText>,
    /// Which of the selected patch's folds are open and whether it is shown
    /// whole.
    pub(super) patch_view: patch_view::ViewState,
    loaded_patch: Option<(u64, usize)>,
    files_error: Option<LoadError>,
    edits_error: Option<LoadError>,
    /// The paths this conversation edited within a worktree, as
    /// [`Runtime::edited_under`] last read them, with the summary and root
    /// they were read from.
    edited: std::cell::RefCell<Option<(EditedFrom, Option<Rc<HashSet<PathBuf>>>)>>,
}

/// An edit of the selected file asked for by name, as opening its card
/// does, sought on the file's pages of edits in turn. The pages before the
/// one that has it are not shown, so the panel does not flash through them.
struct Seek {
    /// The id of the item that made the edit.
    item: String,
    /// The file's first page, with its patches read for drawing and the
    /// theme they are coloured in: what is shown if no page lists the edit,
    /// as for a file chosen from the list.
    first: Option<(
        Arc<chat::FileChangePage>,
        Arc<[patch_view::PatchModel]>,
        crate::settings::SyntaxTheme,
    )>,
    /// The page to read next, until it is asked for.
    next: Option<chat::FilePatchCursor>,
    /// The revision of the file's edits the pages are read at.
    revision: u64,
}

/// What an edited set was read from: the summary's revision and coverage,
/// whether it was a page the changes view read, and the worktree root its
/// paths are relative to.
#[derive(Clone, PartialEq, Eq)]
struct EditedFrom {
    revision: u64,
    coverage: chat::FileChangesCoverage,
    listed: bool,
    root: PathBuf,
}

impl State {
    pub(super) fn show(&mut self) {
        self.open = true;
    }

    pub(super) fn close(&mut self) {
        self.open = false;
        self.list_scroll.set(0.0);
        self.file_open_request = None;
        self.selected = None;
        self.seek = None;
        self.opened_from = None;
        self.resolved_path = None;
        self.list = None;
        self.page = None;
        self.models = Arc::new([]);
        self.patch = None;
        self.loaded_patch = None;
        self.patch_request = None;
        self.list_request = None;
        self.list_after = None;
        self.list_load = Load::default();
        self.list_followed = None;
        self.forget_edits();
        self.waiting.clear();
        self.files_error = None;
        self.edits_error = None;
    }

    /// Forgets how the selected file's edits were read, as choosing another
    /// file or none does.
    fn forget_edits(&mut self) {
        self.patch_cursor = None;
        self.patch_revision = 0;
        self.patch_load = Load::default();
        self.edits_followed = None;
        self.edits_restart = false;
    }

    /// Forgets the reads the ended connection was answering, whose replies
    /// can no longer arrive, so that the new connection's first report of
    /// the conversation's edits reads the open panel again.
    pub(super) fn reconnected(&mut self) {
        self.waiting.clear();
        self.list_followed = None;
        self.edits_followed = None;
        // An edit being sought starts over from the file's first page.
        if self.seek.is_some() {
            self.reseek();
            self.edits_restart = true;
        }
    }

    pub(super) fn back(&mut self) {
        if let Some(previous) = self.patch_request.take() {
            self.waiting.remove(&previous);
        }
        self.selected = None;
        self.seek = None;
        self.resolved_path = None;
        self.page = None;
        self.models = Arc::new([]);
        self.patch = None;
        self.loaded_patch = None;
        self.patch_index = 0;
        self.edits_error = None;
        self.forget_edits();
    }

    pub(super) fn select(&mut self, key: FileChangeKey) {
        if let Some(previous) = self.patch_request.take() {
            self.waiting.remove(&previous);
        }
        self.selected = Some(key);
        self.seek = None;
        self.resolved_path = None;
        self.page = None;
        self.models = Arc::new([]);
        self.loaded_patch = None;
        self.patch = None;
        self.patch_index = 0;
        self.patch_request = None;
        self.edits_error = None;
        self.forget_edits();
    }

    /// Selects `key`, showing first the edit the item `item` made to it
    /// once its edits arrive.
    #[cfg(test)]
    pub(super) fn select_edit(&mut self, key: FileChangeKey, item: String) {
        self.select(key);
        self.seek = Some(Seek {
            item,
            first: None,
            next: None,
            revision: 0,
        });
    }

    /// The page to read next for the edit asked for by name, where the
    /// pages read so far do not have it and a later one may: given once,
    /// to be asked for.
    pub(super) fn seeking(&mut self) -> Option<chat::FilePatchCursor> {
        self.seek.as_mut()?.next.take()
    }

    /// Starts the edit asked for by name over from the file's first page,
    /// as reading the file's edits again from the start does: the pages
    /// read before are of another revision.
    fn reseek(&mut self) {
        if let Some(seek) = &mut self.seek {
            seek.first = None;
            seek.next = None;
        }
    }

    /// Whether the shown page's patches are coloured in another theme than
    /// `theme`, as a page read while the theme changed is.
    pub(super) fn coloured_otherwise(&self, theme: crate::settings::SyntaxTheme) -> bool {
        self.page().is_some() && self.theme != theme
    }

    fn request(&mut self, read: Read<'_>, load: Load) -> u64 {
        let id = NEXT_REVIEW_REQUEST.fetch_add(1, Ordering::Relaxed);
        let previous = match read {
            Read::Files(after) => {
                self.list_after = after.cloned();
                self.list_load = load;
                self.files_error = None;
                self.list_request.replace(id)
            }
            Read::Edits => {
                // What a following read replaces stays until its reply.
                if load == Load::Shown {
                    self.patch_index = 0;
                    self.patch = None;
                    self.page = None;
                    self.models = Arc::new([]);
                    self.loaded_patch = None;
                }
                self.patch_load = load;
                self.edits_error = None;
                self.edits_restart = false;
                self.patch_request.replace(id)
            }
        };
        if let Some(previous) = previous {
            self.waiting.remove(&previous);
        }
        self.waiting.insert(id);
        id
    }

    /// Whether `request` was sent and is not answered yet.
    fn in_flight(&self, request: Option<u64>) -> bool {
        request.is_some_and(|id| self.waiting.contains(&id))
    }

    /// The selected file's revision, as the conversation's own summary or
    /// the listed page last said it, where either lists the file.
    fn known_revision(&self, snapshot: &chat::FileChangesSummary) -> Option<u64> {
        let key = self.selected.as_ref()?;
        snapshot
            .files
            .iter()
            .chain(self.list.iter().flat_map(|list| &list.files))
            .find(|file| &file.key == key)
            .map(|file| file.revision)
    }

    /// The reads that bring the open panel up to the conversation's
    /// `snapshot` of its edits, after `follow`.
    ///
    /// The list is read again once for each file revision the conversation
    /// reports, and the selected file's edits once for each revision of
    /// that file, never while a read of the same kind is unanswered: the
    /// read that answers it is followed in turn, so a burst of edits costs
    /// a read at a time, the last one current. A read that stopped when the
    /// chat view changed is sent again once at once, then with each later
    /// change; a read that failed otherwise, once the conversation reports
    /// another revision or the chat comes back into view.
    pub(super) fn due(&self, snapshot: &chat::FileChangesSummary, follow: Follow) -> Due {
        let mut due = Due::default();
        if !self.open {
            return due;
        }
        // A stopped read is sent again at once, once, and otherwise as the
        // chat comes into view or its edits move, as another failure is.
        let failed = |error: &Option<LoadError>, last: Load, moved: bool| match error {
            Some(LoadError::Interrupted) => match follow {
                Follow::Answered => (last != Load::Retry).then_some(Load::Retry),
                Follow::Shown => Some(Load::Retry),
                Follow::Changed => moved.then_some(Load::Retry),
            },
            Some(LoadError::Other(_)) => (follow == Follow::Shown || moved).then_some(Load::Follow),
            None => moved.then_some(Load::Follow),
        };
        if !self.in_flight(self.list_request) {
            let moved = self.list_followed != Some(snapshot.revision);
            due.files = failed(&self.files_error, self.list_load, moved)
                .map(|load| (self.list_after.clone(), load));
        }
        // An edit being sought is read page by page as each answers, unless
        // a read of it failed or must start over.
        let seeking = self.seek.is_some() && self.edits_error.is_none() && !self.edits_restart;
        if self.selected.is_some() && !seeking && !self.in_flight(self.patch_request) {
            let known = self.known_revision(snapshot);
            let moved = self
                .edits_followed
                .is_none_or(|(file, revision)| match known {
                    Some(known) => file != Some(known),
                    None => revision != snapshot.revision,
                });
            due.edits = if self.edits_restart {
                Some((None, self.patch_load))
            } else if self.edits_error.is_some() {
                // From where the failed read started, as Try again does.
                failed(&self.edits_error, self.patch_load, moved)
                    .map(|load| (self.patch_cursor.clone(), load))
            } else {
                // The page shown is read again where it starts.
                failed(&None, self.patch_load, moved)
                    .map(|load| (self.page().and(self.patch_cursor.clone()), load))
            };
        }
        due
    }

    /// `models` are the patches of a page reply, read by [`prepare`] in
    /// `theme`. Answers why an accepted reply was asked for.
    pub(super) fn complete(
        &mut self,
        id: u64,
        result: Result<chat::FileChangeReply, String>,
        models: Arc<[patch_view::PatchModel]>,
        theme: crate::settings::SyntaxTheme,
    ) -> Option<Load> {
        if !self.waiting.remove(&id) {
            return None;
        }
        let error = match result {
            Ok(chat::FileChangeReply::Files(summary))
                if self.list_request == Some(id) && summary.request_id == id =>
            {
                self.list = Some(summary);
                if self.list_load == Load::Shown {
                    self.list_scroll.set(0.0);
                }
                return Some(self.list_load);
            }
            Ok(chat::FileChangeReply::Patches(page))
                if self.patch_request == Some(id)
                    && page.request_id == id
                    && self.selected.as_ref() == Some(&page.key) =>
            {
                let load = self.patch_load;
                // A later page that no longer continues the file's edits, as
                // after they changed, gives way to their first page, where
                // an edit being sought is sought again.
                if page.error.is_some()
                    && self.patch_cursor.is_some()
                    && page.revision != self.patch_revision
                {
                    self.reseek();
                    self.edits_restart = true;
                    return Some(load);
                }
                // An edit asked for by name is shown where a page has it,
                // and sought on the pages after it, as [`Self::seeking`]
                // says, without showing the pages before. One on none of
                // them, such as an edit too large for the store to list,
                // leaves the file's first page shown. A page that reports
                // why the edits could not be read, such as their having
                // changed while they were read, is shown as it is.
                let mut page = Arc::new(page);
                let (mut models, mut theme) = (models, theme);
                if let Some(seek) = &mut self.seek {
                    match page
                        .patches
                        .iter()
                        .position(|patch| patch.item_id == seek.item)
                    {
                        Some(at) => {
                            self.patch_index = at;
                            self.seek = None;
                        }
                        None => match page.next.clone() {
                            Some(next) if page.error.is_none() => {
                                seek.next = Some(next);
                                seek.revision = page.revision;
                                seek.first.get_or_insert((page, models, theme));
                                return Some(load);
                            }
                            _ => {
                                if page.error.is_none()
                                    && let Some(first) = seek.first.take()
                                {
                                    self.patch_request = Some(first.0.request_id);
                                    self.patch_cursor = None;
                                    (page, models, theme) = first;
                                }
                                self.seek = None;
                            }
                        },
                    }
                }
                let previous = self.page.replace(page).filter(|_| load != Load::Shown);
                self.models = models;
                self.theme = theme;
                if let Some(previous) = previous {
                    self.keep_shown_patch(&previous);
                }
                self.sync();
                return Some(load);
            }
            Ok(_) if self.patch_request == Some(id) => {
                LoadError::Other("The requested edits were not returned.".into())
            }
            Ok(_) => LoadError::Other("The requested files were not returned.".into()),
            Err(error) => error.into(),
        };
        if self.patch_request == Some(id) {
            self.edits_error = Some(error);
        } else {
            self.files_error = Some(error);
        }
        None
    }

    /// Keeps the patch that was shown from `previous` selected on the page
    /// that replaced it, as reading the file's edits again does, with its
    /// folds where it is unchanged.
    fn keep_shown_patch(&mut self, previous: &chat::FileChangePage) {
        let (Some(shown), Some(page)) = (previous.patches.get(self.patch_index), &self.page) else {
            return;
        };
        if page.key != previous.key {
            return;
        }
        match page
            .patches
            .iter()
            .position(|patch| patch.item_id == shown.item_id && patch.offset == shown.offset)
        {
            Some(at) => {
                self.patch_index = at;
                let patch = &page.patches[at];
                if patch.diff == shown.diff
                    && patch.lines == shown.lines
                    && patch.patch_too_large == shown.patch_too_large
                {
                    self.loaded_patch = Some((page.request_id, at));
                }
            }
            None => self.patch_index = self.patch_index.min(page.patches.len().saturating_sub(1)),
        }
    }

    fn page(&self) -> Option<&chat::FileChangePage> {
        self.page
            .as_deref()
            .filter(|page| self.selected.as_ref() == Some(&page.key))
    }

    pub(super) fn sync(&mut self) {
        let Some(page) = self.page.clone() else {
            return;
        };
        let id = page.request_id;
        if self.loaded_patch == Some((id, self.patch_index)) {
            return;
        }
        let raw = self
            .models
            .get(self.patch_index)
            .is_none_or(patch_view::PatchModel::is_raw);
        self.patch = page
            .patches
            .get(self.patch_index)
            .filter(|_| raw)
            .map(|patch| {
                tool_text::ToolText::update(
                    self.patch.take(),
                    &patch.diff,
                    tool_text::Language::Diff,
                )
            });
        self.patch_view = patch_view::ViewState::default();
        self.loaded_patch = Some((id, self.patch_index));
    }

    /// Takes `models`, the shown page's patches coloured again, unless the
    /// page has changed since they were read. Folds stay as they were: the
    /// rows are the same.
    pub(super) fn recoloured(
        &mut self,
        id: u64,
        models: Arc<[patch_view::PatchModel]>,
        theme: crate::settings::SyntaxTheme,
    ) {
        if self
            .page()
            .is_some_and(|page| page.request_id == id && page.patches.len() == models.len())
        {
            self.models = models;
            self.theme = theme;
        }
    }

    /// Follows `event` in the selected patch, whose file a copy names from
    /// `place`.
    pub(super) fn update_patch(
        &mut self,
        event: patch_view::Event,
        place: &patch_view::Place,
    ) -> Task<Message> {
        match self.models.get(self.patch_index) {
            Some(model) => model.update(&mut self.patch_view, event, place),
            None => Task::none(),
        }
    }

    /// The lines selected in the shown patch as the beginning of a message
    /// about them.
    pub(super) fn quote(&self, folder: &Path) -> Option<String> {
        self.model()?.quote(&self.patch_view, folder)
    }

    /// The selected patch, read as rows.
    fn model(&self) -> Option<&patch_view::PatchModel> {
        self.page()?;
        self.models.get(self.patch_index)
    }
}

/// Reads a reply's patches for drawing, as [`prepare_page`] does.
pub(super) fn prepare(
    reply: &chat::FileChangeReply,
    theme: crate::settings::SyntaxTheme,
) -> Arc<[patch_view::PatchModel]> {
    match reply {
        chat::FileChangeReply::Patches(page) => prepare_page(page, theme),
        _ => Arc::new([]),
    }
}

/// Reads a page's patches for drawing, as rows where they are patches this
/// can read, with their syntax coloured in `theme`. Done where the page is
/// received, not where it is drawn.
fn prepare_page(
    page: &chat::FileChangePage,
    theme: crate::settings::SyntaxTheme,
) -> Arc<[patch_view::PatchModel]> {
    page.patches
        .iter()
        .map(|patch| {
            patch_view::PatchModel::new(
                patch.diff.as_str().into(),
                Path::new(&page.key.path),
                patch.lines,
                (patch.diff.len() <= CachedItem::HIGHLIGHT_LIMIT).then_some(theme),
            )
            .of_kind(patch.kind.clone())
            .cut(patch.offset.saturating_add(patch.diff.len()) < patch.total_bytes)
            .unpatchable(
                (patch.kind == chat::ChangeKind::Added
                    && patch.status != chat::ToolStatus::Succeeded)
                    .then_some(request_card::MAY_EXIST),
            )
        })
        .collect()
}

fn kind(kind: &chat::ChangeKind) -> &'static str {
    match kind {
        chat::ChangeKind::Added => "Added",
        chat::ChangeKind::Deleted => "Deleted",
        chat::ChangeKind::Updated => "Edited",
        chat::ChangeKind::Renamed { .. } => "Renamed",
    }
}

fn totals(
    additions: Option<u64>,
    deletions: Option<u64>,
    patch_too_large: bool,
    succeeded: u64,
) -> String {
    match (additions, deletions) {
        (Some(added), Some(deleted)) => format!("+{added} −{deleted}"),
        _ if patch_too_large && succeeded > 1 => "Some patches too large".into(),
        _ if patch_too_large => "Patch too large to show".into(),
        _ => "Line totals unavailable".into(),
    }
}

fn patch_label(patch: &chat::FileChangePatch, index: usize) -> String {
    let state = match patch.status {
        chat::ToolStatus::Running => " · Pending",
        chat::ToolStatus::Failed => " · Failed",
        chat::ToolStatus::Succeeded => "",
        chat::ToolStatus::Denied => " · Denied",
        chat::ToolStatus::Stopped => " · Stopped",
        chat::ToolStatus::Ended => " · Ended",
        chat::ToolStatus::Waiting => " · Waiting on background work",
    };
    let history = if patch.imported {
        " · Earlier history"
    } else {
        ""
    };
    let ownership = if patch.ownership_unverified && !patch.imported {
        " · Reported edit"
    } else {
        ""
    };
    let continued = if patch.offset > 0 {
        " · Continued"
    } else {
        ""
    };
    let oversized = if patch.patch_too_large {
        " · Patch too large"
    } else {
        ""
    };
    format!(
        "{} {}{state}{history}{ownership}{continued}{oversized}",
        kind(&patch.kind),
        index + 1
    )
}

impl Runtime {
    /// The files within `root` this conversation itself edited successfully,
    /// relative to it as the worktree's rows are, as its
    /// provider reported them, or `None` while that is not known in full: a
    /// list that is partial, leaves edits unresolved or uncached, or reports
    /// a path relative to a directory it didn't name. A path missing from a
    /// partial list is not one the conversation left alone. Edits replayed
    /// from a conversation this one was forked from are not its own.
    ///
    /// A path through `..` is left out, since a link along it may name a
    /// different directory than folding it would. Whether a path is a link
    /// is for the worktree's changes to say, by what each diff compares.
    /// The set is read again only when the summary it comes from, or the
    /// root, changes.
    pub(in crate::app) fn edited_under(&self, root: &Path) -> Option<Rc<HashSet<PathBuf>>> {
        let snapshot = self.snapshot.file_changes.as_ref();
        // A page the changes view read is the fuller list once it is newer
        // than the conversation's own summary, or as new and as complete: an
        // edit whose contents weren't cached can leave the revision alone.
        let listed = self.changes.list.as_ref().filter(|list| {
            list.revision > snapshot.revision
                || (list.revision == snapshot.revision && list.coverage == snapshot.coverage)
        });
        let summary = listed.unwrap_or(snapshot);
        let from = EditedFrom {
            revision: summary.revision,
            coverage: summary.coverage.clone(),
            listed: listed.is_some(),
            root: root.to_owned(),
        };
        let mut cached = self.changes.edited.borrow_mut();
        if let Some((read_from, edited)) = cached.as_ref()
            && *read_from == from
        {
            return edited.clone();
        }
        let edited = edited_in(summary, root).map(Rc::new);
        *cached = Some((from, edited.clone()));
        edited
    }

    fn change_source(&self, key: &FileChangeKey) -> String {
        match &key.source {
            FileChangeSource::Conversation => "Main chat".into(),
            FileChangeSource::Subagent { id } => self
                .subagent(id)
                .map(|agent| format!("Subagent: {}", self.child_label(agent, 80)))
                // An agent this conversation no longer lists has only the
                // provider's ID, which is not a name to show.
                .unwrap_or_else(|| "Subagent".into()),
        }
    }

    /// Colours the shown page's patches again in the syntax theme, off the
    /// UI thread as the page itself was, after the theme changed.
    pub(in crate::app) fn recolour_changes(&self) -> Task<Message> {
        let Some(page) = self
            .changes
            .page
            .clone()
            .filter(|_| self.changes.page().is_some())
        else {
            return Task::none();
        };
        let (target, theme) = (self.target, self.syntax_theme);
        cosmic::task::future(async move {
            let id = page.request_id;
            let models = tokio::task::spawn_blocking(move || prepare_page(&page, theme))
                .await
                .unwrap_or_else(|_| Arc::from([]));
            Message::ChatUi(Action::ChangesRecoloured(target, id, models, theme))
        })
    }

    pub(super) fn changes_view(&self, width: f32) -> Element<'_, Message> {
        let target = self.target;
        let summary = self
            .changes
            .list
            .as_ref()
            .unwrap_or(self.snapshot.file_changes.as_ref());
        let readable = self.handle().is_some() && !self.disconnected;
        let narrow = width < 560.0;
        // A page the person asked for, which another follows from, is
        // asked for again from where it failed.
        let retry_more = self.changes.files_error.is_some() && self.changes.list_after.is_some();
        // The patch's width inside the card's padding, the two panes' gap and
        // the detail pane's scrollbar rail.
        let inner = width - 2.0 * space::S;
        let detail_width = if narrow {
            inner
        } else {
            (inner - space::S) * 3.0 / 5.0
        } - design::SCROLLBAR_GUTTER;
        let mut heading: Vec<Element<'_, Message>> = Vec::new();
        if narrow && self.changes.selected.is_some() {
            heading.push(
                crate::ui_controls::icon_button(
                    crate::ui_controls::Icon::ChevronLeft,
                    "Back to files",
                )
                .on_press(action(Action::ChangeBack(target)))
                .into(),
            );
        }
        heading.push(design::heading("Files changed").width(Length::Fill).into());
        heading.push(
            crate::ui_controls::icon_button(
                crate::ui_controls::Icon::Close,
                crate::interaction::RichTip::new("Close files changed").shortcut("Escape"),
            )
            .id(card_control_id(target.card, "chat-changes-close"))
            .on_press(action(Action::ChangesPicker(target, false)))
            .into(),
        );
        let mut rows: Vec<Element<'_, Message>> = vec![
            widget::row::with_children(heading)
                .align_y(Alignment::Center)
                .spacing(space::XS)
                .into(),
            crate::interaction::tooltip(
                crate::ui_controls::FadeText::caption(
                    "Reported edits · line totals include repeated edits",
                ),
                "Changes reported in available chat history. Line totals count reported edits, including repeated edits; they are not a net worktree diff.",
            ),
        ];
        let mut coverage = Vec::new();
        let mut explanation = Vec::new();
        if summary.coverage.has_unloaded_history {
            coverage.push("Partial history");
            explanation
                .push("Earlier chat history is not fully available; this list may be incomplete.");
        }
        if summary.coverage.has_imported_history {
            coverage.push("Includes earlier edits");
            explanation
                .push("Includes earlier chat history, which may predate this chat or a fork.");
        }
        if summary.coverage.has_incomplete_delegated_history {
            coverage.push("Partial subagent history");
            explanation.push("Some earlier subagent edits may be unavailable.");
        }
        if summary.coverage.has_uncached_changes {
            coverage.push("Some edits unavailable");
            explanation.push("Some reported edits could not be included in this list.");
        }
        if !coverage.is_empty() {
            rows.push(crate::interaction::tooltip(
                crate::ui_controls::FadeText::caption(coverage.join(" · ")),
                explanation.join(" "),
            ));
        }
        let mut files: Vec<Element<'_, Message>> = Vec::new();
        if self.changes.list_load == Load::Shown
            && self.changes.in_flight(self.changes.list_request)
        {
            files.push(design::caption("Loading files…").into());
        } else {
            for file in &summary.files {
                let selected = self.changes.selected.as_ref() == Some(&file.key);
                let applied = if file.succeeded > 0 {
                    kind(&file.kind)
                } else {
                    "Proposed edit"
                };
                let mut detail = format!(
                    "{} · {} · {}",
                    applied,
                    self.change_source(&file.key),
                    totals(
                        file.additions,
                        file.deletions,
                        file.patch_too_large,
                        file.succeeded,
                    )
                );
                if file.succeeded > 0 {
                    detail.push_str(&format!(
                        " · {} applied {}",
                        file.succeeded,
                        if file.succeeded == 1 { "edit" } else { "edits" }
                    ));
                }
                if file.pending > 0 {
                    detail.push_str(&format!(" · {} pending", file.pending));
                }
                if file.failed > 0 {
                    detail.push_str(&format!(" · {} unsuccessful", file.failed));
                }
                if file.ownership_unverified && file.imported == 0 {
                    detail.push_str(" · Reported by subagent");
                }
                if file.imported > 0 {
                    detail.push_str(" · Earlier history");
                }
                let shown = self.shown_change_path(&file.key.path);
                let mut file_rows: Vec<Element<'_, Message>> = vec![
                    crate::ui_controls::fade_text(shown.clone())
                        .edge(crate::ui_controls::FadeEdge::Start)
                        .font(iced::Font::MONOSPACE)
                        .width(Length::Fill)
                        .into(),
                    crate::ui_controls::FadeText::caption(detail.clone())
                        .lines(2)
                        .width(Length::Fill)
                        .into(),
                ];
                if let chat::ChangeKind::Renamed { from } = &file.kind {
                    file_rows.push(
                        widget::row::with_children(vec![
                            design::caption("from").into(),
                            crate::ui_controls::FadeText::caption(self.shown_change_path(from))
                                .edge(crate::ui_controls::FadeEdge::Start)
                                .width(Length::Fill)
                                .into(),
                        ])
                        .spacing(space::XS)
                        .into(),
                    );
                }
                // Where the file is, which tells apart two reports that
                // name it alike.
                let place = file
                    .resolved_path
                    .as_deref()
                    .map_or(Cow::Borrowed(&*shown), |resolved| {
                        crate::app::display_path(Path::new(resolved))
                    });
                files.push(crate::interaction::tooltip_described(
                    widget::button::custom(widget::column::with_children(file_rows).spacing(2))
                        .name(format!(
                            "View reported edits for {shown}. {detail}{}",
                            match &file.kind {
                                chat::ChangeKind::Renamed { from } => {
                                    format!(". from {}", self.shown_change_path(from))
                                }
                                _ => String::new(),
                            }
                        ))
                        .selected(selected)
                        .class(crate::ui_controls::control_style(selected, None))
                        .padding([4, 8])
                        .width(Length::Fill)
                        .on_press_maybe(
                            readable
                                .then(|| action(Action::ChangeSelect(target, file.key.clone()))),
                        ),
                    format!("{place}\n{detail}"),
                    if place == shown {
                        String::new()
                    } else {
                        place.into_owned()
                    },
                ));
            }
            if summary.files.is_empty() {
                files.push(design::caption("No file edits have been reported.").into());
            }
            let after = summary.files.last().map(|file| file.key.clone());
            let mut pages = Vec::new();
            // A later page follows the edits there; the first is a press
            // away, as new files are listed on it.
            if self.changes.list_after.is_some() {
                pages.push(
                    crate::ui_controls::button::quiet("Back to first files")
                        .on_press_maybe(readable.then(|| action(Action::ChangeFiles(target, None))))
                        .disabled_reason(UNREADABLE)
                        .into(),
                );
            }
            if !retry_more && summary.has_more {
                pages.push(
                    crate::ui_controls::button::quiet("More files")
                        .on_press_maybe(
                            readable.then(|| action(Action::ChangeFiles(target, after))),
                        )
                        .disabled_reason(UNREADABLE)
                        .into(),
                );
            }
            if !pages.is_empty() {
                files.push(widget::row::with_children(pages).spacing(space::XS).into());
            }
        }
        // Both lists stop at the card's inset; what passes that edge fades
        // into the card rather than being cut there.
        let list = crate::interaction::overflow_fade_y(
            widget::scrollable(
                widget::column::with_children(files)
                    .spacing(2)
                    .padding(design::with_vertical_rail(iced::Padding::ZERO)),
            )
            .id(card_control_id(target.card, "chat-changes-files"))
            .height(Length::Fill),
            design::component_base,
        );
        let list = scroll_restore::on_mount(
            list,
            card_control_id(target.card, "chat-changes-files"),
            &self.changes.list_scroll,
        );
        let body: Element<'_, Message> = if narrow {
            if self.changes.selected.is_some() {
                self.change_detail(readable, detail_width)
            } else {
                list
            }
        } else {
            widget::row::with_children(vec![
                widget::container(list)
                    .width(Length::FillPortion(2))
                    .height(Length::Fill)
                    .into(),
                widget::container(self.change_detail(readable, detail_width))
                    .width(Length::FillPortion(3))
                    .height(Length::Fill)
                    .into(),
            ])
            .spacing(space::S)
            .height(Length::Fill)
            .into()
        };
        rows.push(body);
        // A read that failed recovers by itself as the conversation moves
        // on or the chat comes back into view; Try again doesn't wait.
        for (read, error, shown) in [
            (
                Read::Files(self.changes.list_after.as_ref()),
                &self.changes.files_error,
                !narrow || self.changes.selected.is_none(),
            ),
            (
                Read::Edits,
                &self.changes.edits_error,
                !narrow || self.changes.selected.is_some(),
            ),
        ] {
            let (message, name) = read.interrupted();
            let retry = match read {
                Read::Files(after) => Action::ChangeFiles(target, after.cloned()),
                Read::Edits => Action::ChangePatches(target, self.changes.patch_cursor.clone()),
            };
            let message = match error {
                Some(LoadError::Interrupted) if shown => message,
                Some(LoadError::Other(message)) => message.as_str(),
                _ => continue,
            };
            let mut notice: Vec<Element<'_, Message>> = vec![crate::interaction::tooltip(
                crate::ui_controls::FadeText::caption(message).width(Length::Fill),
                message.to_owned(),
            )];
            if shown {
                notice.push(
                    crate::ui_controls::button::quiet("Try again")
                        .name(name)
                        .on_press_maybe(readable.then(|| action(retry)))
                        .disabled_reason(UNREADABLE)
                        .into(),
                );
            }
            rows.push(
                widget::row::with_children(notice)
                    .align_y(Alignment::Center)
                    .spacing(space::XS)
                    .into(),
            );
        }
        crate::interaction::focused_escape(
            widget::container(
                widget::column::with_children(rows)
                    .spacing(space::XS)
                    .height(Length::Fixed(260.0)),
            )
            .padding(space::S)
            .width(Length::Fill)
            .class(cosmic::theme::Container::Card),
            move || action(Action::ChangesPicker(target, false)),
        )
    }

    /// A reported path as the panel shows it: within the conversation's
    /// folder, relative to it, as its edit cards show it; elsewhere, from the
    /// home directory. A provider that reports paths in full would otherwise
    /// fill the panel with the folder's place, home directory and all.
    fn shown_change_path<'a>(&self, path: &'a str) -> std::borrow::Cow<'a, str> {
        super::turn::shown_path(path, self.working_directory())
    }

    fn change_detail(&self, readable: bool, width: f32) -> Element<'_, Message> {
        let target = self.target;
        let Some(key) = &self.changes.selected else {
            return design::caption("Choose a file to review its reported edits.").into();
        };
        // A failed read offers Try again beneath the panel instead.
        let failed = self.changes.edits_error.is_some();
        let path = design::body(self.shown_change_path(&key.path))
            .font(iced::Font::MONOSPACE)
            .width(Length::Fill);
        let mut rows: Vec<Element<'_, Message>> = match self.changes.resolved_path.as_deref() {
            Some(resolved) => vec![
                widget::row::with_children(vec![
                    path.into(),
                    // Where the file is, which the heading leaves out when it
                    // lies in the conversation's folder.
                    crate::ui_controls::icon_button(
                        crate::ui_controls::Icon::OpenFile,
                        format!("Open {}", crate::app::display_path(Path::new(resolved))),
                    )
                    .on_press(action(Action::OpenChangedFile(
                        target,
                        PathBuf::from(resolved),
                    )))
                    .into(),
                ])
                .spacing(space::XS)
                .align_y(Alignment::Center)
                .into(),
                design::caption(self.change_source(key)).into(),
            ],
            None => vec![
                path.into(),
                design::caption(self.change_source(key)).into(),
                design::caption("The file location was not reported.").into(),
            ],
        };
        let page = self.changes.page();
        if self.changes.in_flight(self.changes.patch_request)
            && (self.changes.patch_load == Load::Shown || page.is_none())
        {
            rows.push(design::caption("Loading reported edits…").into());
        } else if let Some(page) = page {
            if let Some(error) = &page.error {
                rows.push(design::caption(error.as_str()).into());
            } else {
                for (index, patch) in page.patches.iter().enumerate() {
                    rows.push(
                        crate::ui_controls::button::quiet(patch_label(patch, index))
                            .on_press(action(Action::ChangePatch(target, index)))
                            .into(),
                    );
                    if index == self.changes.patch_index {
                        if let chat::ChangeKind::Renamed { from } = &patch.kind {
                            rows.push(
                                design::caption(format!("from {}", self.shown_change_path(from)))
                                    .into(),
                            );
                        }
                        if patch.diff.is_empty() {
                            rows.push(
                                design::caption(if patch.patch_too_large {
                                    "Patch too large to show."
                                } else {
                                    "The agent reported this edit without a text patch."
                                })
                                .into(),
                            );
                        } else {
                            let view = self.changes.model().and_then(|model| {
                                model.view(
                                    &self.changes.patch_view,
                                    patch_view::Options {
                                        width,
                                        wrap: false,
                                        theme: self.syntax_theme,
                                        sides: patch_view::Sides::Change,
                                        asks: self.quotable.get(),
                                        place: self.patch_place(),
                                    },
                                    move |event| action(Action::ChangePatchView(target, event)),
                                )
                            });
                            if let Some(view) = view {
                                rows.push(view);
                            } else if let Some(block) = &self.changes.patch {
                                rows.push(block.view_from_start(
                                    self.syntax_theme,
                                    120.0,
                                    target,
                                    None,
                                ));
                            }
                            let excerpt = patch.offset > 0
                                || patch.offset.saturating_add(patch.diff.len())
                                    < patch.total_bytes;
                            rows.push(
                                crate::ui_controls::button::quiet(if excerpt {
                                    "Copy patch excerpt"
                                } else {
                                    "Copy patch"
                                })
                                .icon(crate::ui_controls::Icon::Copy)
                                .on_press(action(Action::CopyLiteral(patch.diff.clone())))
                                .into(),
                            );
                            if excerpt {
                                rows.push(
                                    design::caption(
                                        "This is part of a larger patch. More edits continues it.",
                                    )
                                    .into(),
                                );
                            }
                        }
                    }
                }
                if page.patches.is_empty() {
                    rows.push(design::caption("No patch details are available.").into());
                }
            }
        } else if self.changes.edits_error.is_none() {
            rows.push(
                design::caption(if readable {
                    "Loading reported edits…"
                } else {
                    "The file's edits load once the agent is connected."
                })
                .into(),
            );
        }
        if !failed {
            rows.push(
                widget::row::with_children(vec![
                    crate::ui_controls::button::quiet("First edits")
                        .on_press_maybe(
                            readable.then(|| action(Action::ChangePatches(target, None))),
                        )
                        .into(),
                    crate::ui_controls::button::quiet("More edits")
                        .on_press_maybe(
                            page.and_then(|page| page.next.clone())
                                .filter(|_| readable)
                                .map(|cursor| action(Action::ChangePatches(target, Some(cursor)))),
                        )
                        .into(),
                ])
                .spacing(space::XS)
                .into(),
            );
        }
        crate::interaction::overflow_fade_y(
            widget::scrollable(
                widget::column::with_children(rows)
                    .spacing(space::XS)
                    .padding(design::with_vertical_rail(iced::Padding::ZERO)),
            )
            .id(card_control_id(target.card, "chat-changes-detail"))
            .height(Length::Fill),
            design::component_base,
        )
    }
}

/// An edit card whose comparison was opened, and where its chat was being read.
pub(in crate::app) struct OpenedEdit {
    /// The card's control in its chat's pane.
    control: String,
    /// The conversation the chat held, and the subagent whose transcript it
    /// showed.
    session: TerminalId,
    /// The provider's name for that conversation, once it has given one.
    /// `/clear` begins another in the same session.
    conversation: Option<String>,
    subagent: Option<String>,
    /// `None` where the transcript hasn't been drawn.
    place: Option<scroll::Reading>,
    /// The runtime of the chat, and how often its reader had moved there.
    moves: (Target, u64),
}

impl Runtime {
    /// The edit card with `control`, whose comparison is being opened.
    fn opened_edit(&self, control: String) -> OpenedEdit {
        OpenedEdit {
            control,
            session: self.session.id,
            conversation: self.session.launch.session_id.clone(),
            subagent: self.selected_subagent.clone(),
            place: self.reading_place(),
            moves: (self.target, self.find_navigation.moves_in_sight()),
        }
    }

    /// Whether the transcript with `edit` is the one shown.
    pub(in crate::app) fn shows_transcript_of(&self, edit: &OpenedEdit) -> bool {
        self.session.id == edit.session
            && (edit.conversation.is_none() || self.session.launch.session_id == edit.conversation)
            && self.selected_subagent == edit.subagent
    }

    /// Whether the reader has done nothing in the chat since opening `edit`:
    /// they haven't scrolled, written, answered or sent anything there. The
    /// comparison may have hidden the chat meanwhile.
    pub(in crate::app) fn is_still_at(&self, edit: &OpenedEdit) -> bool {
        self.shows_transcript_of(edit)
            && edit.moves == (self.target, self.find_navigation.moves_in_sight())
    }

    /// Where the reader is, for [`Cagents::return_to_edit`] to bring them back
    /// to once the agent has gone on.
    fn reading_place(&self) -> Option<scroll::Reading> {
        let context = self.selected_subagent.as_deref();
        let mut place = self.scroll_memory.reading(context)?;
        // The edit was on screen, unlike what may have come after it since.
        place.at_end = false;
        if context.is_none() {
            let places = find_navigation::loaded_places(self);
            let known =
                (places.iter().min_by_key(|(_, at)| **at)).map(|(item, at)| (item.clone(), *at));
            let item = place.rows().find_map(|(row, at)| {
                let id = find_navigation::canonical(row);
                Some(scroll::ReadItem {
                    id: id.to_owned(),
                    index: *places.get(id)?,
                    at,
                    known: known.clone(),
                })
            });
            // Of a place that isn't loaded, what was known of it still holds.
            if item.is_some() {
                place.item = item;
            }
        }
        Some(place)
    }
}

/// How long an edit waits for its worktree's changes before the file opens.
const LONGEST_WAIT: Duration = Duration::from_secs(3);

/// An edited file someone asked to open while its worktree's changes are
/// read, which decide whether there is a diff of it to show.
pub(in crate::app) struct HeldEdit {
    target: Target,
    path: PathBuf,
    line: Option<u32>,
    /// The edit card it was asked for from, which its diff goes back to.
    edit: Option<OpenedEdit>,
    /// The worktree holding the file.
    pub(in crate::app) worktree: ActiveWorktreeKey,
    /// The pane in front when it was asked for, and when that was.
    focused: Option<CardId>,
    since: Instant,
    /// The wait is over, and the message that opens it is on its way.
    released: bool,
}

#[cfg(test)]
impl HeldEdit {
    /// Has it wait since long ago.
    pub(in crate::app) fn wait_out(&mut self) {
        self.since -= LONGEST_WAIT;
    }
}

impl Cagents {
    /// Brings the reader of the chat `card` back to where they opened `edit`,
    /// and hands its card the keyboard from the pane's own control, which
    /// keeps it where the card is no longer drawn. A chat that shows another
    /// transcript stays where it is.
    pub(in crate::app) fn return_to_edit(
        &mut self,
        card: CardId,
        edit: OpenedEdit,
    ) -> Task<Message> {
        let given = self.card_keyboard_focus(card);
        let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) else {
            return Task::none();
        };
        if !runtime.shows_transcript_of(&edit) {
            return Task::none();
        }
        let target = runtime.target;
        let seek = if let Some(mut place) = edit.place {
            let moves = runtime.window_may_leave();
            runtime.find_navigation.cancel();
            // Earlier messages may have arrived before it since.
            if let Some(item) = &mut place.item {
                item.move_along(&find_navigation::loaded_places(runtime));
            }
            let loaded =
                (place.item.as_ref()).is_none_or(|item| runtime.loaded_place(&item.id).is_some());
            // They read on from there while a turn goes on below them.
            if loaded
                && !moves
                && runtime.selected_subagent.is_none()
                && !runtime.window_held
                && !runtime.snapshot.has_later
                && !runtime.disconnected
            {
                runtime.defer_history_hold();
            }
            self.keep_at(target, place, moves)
        } else {
            Task::none()
        };
        let focus = workspace_widget::handoff_focus(given, card_control_id(card, &edit.control))
            .chain(crate::interaction::reveal_focused())
            .map(cosmic::Action::App);
        Task::batch([seek, focus])
    }

    /// Opens an edited file from a chat edit card directly in an editor/diff
    /// pane beside the chat, rather than the cramped inline "Files changed"
    /// overlay. Prefers the native working-tree or branch diff view when the
    /// file belongs to a listed worktree with changes, and otherwise opens the
    /// file in an editor pane jumping to the first edited line. A diff goes
    /// back to `control`, the card.
    pub(super) fn open_edit_in_editor_pane(
        &mut self,
        target: Target,
        key: FileChangeKey,
        item: String,
        control: String,
    ) -> Task<Message> {
        if !matches!(self.cards.get(&target.card), Some(CardRuntime::Chat(runtime)) if runtime.target == target)
            || self.workspace_inputs_blocked()
            || self.refuse_card_elsewhere(target.card)
        {
            return Task::none();
        }
        let (full_path, line, edit) = {
            let Some(runtime) = self.chat_runtime_mut(target) else {
                return Task::none();
            };
            runtime.close_footer_menus();
            let edit = runtime.opened_edit(control);
            let resolved = runtime
                .changes
                .list
                .as_ref()
                .unwrap_or(runtime.snapshot.file_changes.as_ref())
                .files
                .iter()
                .find(|file| file.key == key)
                .and_then(|file| file.resolved_path.clone())
                .map(PathBuf::from);
            let path = resolved.unwrap_or_else(|| {
                edits::normalize_lexical_path(runtime.working_directory(), &key.path)
            });
            let line = runtime.edit_first_line(&item, &key.path);
            (path, line, edit)
        };
        self.open_edited_file(target, full_path, line, Some(edit))
    }

    /// Opens the diff of `path`, or the file itself when it has none, once
    /// its worktree's changes are read. The diff goes back to `edit`.
    pub(in crate::app) fn open_edited_file(
        &mut self,
        target: Target,
        path: PathBuf,
        line: Option<u32>,
        edit: Option<OpenedEdit>,
    ) -> Task<Message> {
        if self.refuse_in_deleting_worktree(&path) {
            return Task::none();
        }
        if let Some(task) = self.open_or_hold_worktree_diff(target, &path, line, edit) {
            return task;
        }
        self.chat_open_changed_file_at(target, path, line, false)
    }

    /// [`Self::try_open_worktree_diff`], or while no diff of the file is
    /// known, holds the request until its worktree's changes are read again:
    /// those of a worktree whose panel is closed are out of date.
    fn open_or_hold_worktree_diff(
        &mut self,
        target: Target,
        path: &Path,
        line: Option<u32>,
        edit: Option<OpenedEdit>,
    ) -> Option<Task<Message>> {
        self.input_focus.held_edit = None;
        let open = self.try_open_worktree_diff(target.card, path, line);
        if open.is_some() {
            if let Some(edit) = edit {
                self.note_edit_opener(target.card, edit);
            }
            return open;
        }
        let worktree = self
            .longest_matching_worktree(path)
            .filter(|key| !self.folder_scope(key))?;
        self.input_focus.held_edit = Some(HeldEdit {
            target,
            path: path.to_path_buf(),
            line,
            edit,
            worktree: worktree.clone(),
            focused: self.workspace.focused(),
            since: Instant::now(),
            released: false,
        });
        let read = if self.reads_changes(&worktree) == Some(true) {
            Task::none()
        } else if self.source_control_is_active(&worktree) {
            self.reload_source_control(&worktree)
        } else {
            self.sync_inspector_sources()
        };
        // Wakes the window for `held_edit_due` when nothing else does.
        let longest = cosmic::task::future(async {
            tokio::time::sleep(LONGEST_WAIT).await;
            Message::ChatUi(Action::OpenHeldEdit)
        });
        Some(Task::batch([read, longest]))
    }

    /// Whether the changes of `key` or its branch's are being read, and if so,
    /// whether for the first time.
    fn reads_changes(&self, key: &ActiveWorktreeKey) -> Option<bool> {
        if self.branch_ui.is_pending(key) {
            return Some(true);
        }
        let reading = if self.source_control_is_bound(key) {
            self.refresh_ui.source_cancel.is_some()
        } else {
            (self.inspector_sources.entries.get(key)).is_some_and(|entry| entry.cancel.is_some())
        };
        reading.then(|| {
            self.source_control_model(key).is_some_and(|source| {
                matches!(source.data_state, crate::sidebar::SidebarDataState::Loading)
            })
        })
    }

    /// Once the changes a held edit waits on are read, what opens it. Someone
    /// who went on typing, pressing or to another pane is not brought back;
    /// one who only scrolled still waits for what they pressed.
    pub(in crate::app) fn held_edit_due(&mut self) -> Option<Task<Message>> {
        let held = (self.input_focus.held_edit.as_ref()).filter(|held| !held.released)?;
        if self.workspace.focused() != held.focused
            || self.window_exit.update_prepared
            || self.workspace_inputs_blocked()
            || self.input_focus.input_trace.pressed_since(held.since)
        {
            self.input_focus.held_edit = None;
            return None;
        }
        if self.reads_changes(&held.worktree).is_some() && held.since.elapsed() < LONGEST_WAIT {
            return None;
        }
        self.input_focus.held_edit.as_mut()?.released = true;
        Some(cosmic::task::message(Message::ChatUi(Action::OpenHeldEdit)))
    }

    /// Opens the held edit [`Self::held_edit_due`] released: its diff, or the
    /// file itself, saying that there is none.
    pub(in crate::app) fn open_held_edit(&mut self) -> Task<Message> {
        let Some(HeldEdit {
            target,
            path,
            line,
            edit,
            worktree,
            ..
        }) = (self.input_focus.held_edit).take_if(|held| held.released)
        else {
            return Task::none();
        };
        // An update may have been prepared since the wait ended, and it holds
        // only what a reader presses.
        if self.window_exit.update_prepared
            || self.workspace_inputs_blocked()
            || self.refuse_in_deleting_worktree(&path)
        {
            return Task::none();
        }
        if let Some(task) = self.try_open_worktree_diff(target.card, &path, line) {
            if let Some(edit) = edit {
                self.note_edit_opener(target.card, edit);
            }
            return task;
        }
        let name = path.file_name().unwrap_or_default();
        let name = name.to_string_lossy().into_owned();
        let reason = if self.reads_changes(&worktree).is_some() {
            Some(format!("Still reading the changes to “{name}”"))
        } else {
            self.source_control_model(&worktree)
                .filter(|source| {
                    matches!(source.data_state, crate::sidebar::SidebarDataState::Ready)
                        && source.failure().is_none()
                })
                .map(|source| {
                    // It may be a new file that wasn't listed.
                    let kind = if source.omits_untracked() {
                        "tracked"
                    } else {
                        "uncommitted"
                    };
                    format!("No {kind} changes to “{name}”")
                })
        };
        if let Some(reason) = reason {
            self.status = Some(TransientNotice::success(
                Raised::Asked,
                format!("{reason}, so this is the file itself."),
            ));
        }
        self.chat_open_changed_file_at(target, path, line, true)
    }

    /// Finds the most specific listed worktree owning `full_path` and opens
    /// its native working-tree or branch diff pane beside `opener` when that
    /// file has a known diff in the worktree's source-control model. The diff
    /// starts at `line` of the file, if there is one to go to. Questions about
    /// its lines go to `opener`, which reported changing the file.
    pub(in crate::app) fn try_open_worktree_diff(
        &mut self,
        opener: CardId,
        full_path: &Path,
        line: Option<u32>,
    ) -> Option<Task<Message>> {
        use crate::repository::{ChangeArea, RepoPath};
        use crate::repository_widget::DiffStart;
        use crate::sidebar::BranchChanges;
        let wt_key = self.longest_matching_worktree(full_path)?;
        let rel = full_path.strip_prefix(&wt_key.canonical_path).ok()?;
        if rel.as_os_str().is_empty() {
            return None;
        }
        let repo_path = RepoPath::parse(rel).ok()?;
        let source = self.source_control_model(&wt_key)?;
        for area in [
            ChangeArea::Unstaged,
            ChangeArea::Untracked,
            ChangeArea::Conflict,
            ChangeArea::Staged,
        ] {
            if source
                .group(area)
                .is_some_and(|group| group.rows().iter().any(|row| row.entry.path == repo_path))
            {
                let (open, card) =
                    self.open_working_comparison(wt_key, repo_path.clone(), area, Some(opener));
                self.note_reported_change(card);
                if let Some(line) = line {
                    self.start_comparison_at(card, &repo_path, DiffStart::Line(line));
                }
                return Some(open);
            }
        }
        if let BranchChanges::Ready(branch) = &source.branch_changes
            && let Some(row) = branch.rows.iter().find(|row| row.entry.path == repo_path)
        {
            let basis = branch.basis();
            let old_path = row.entry.old_path.clone();
            let (open, card) = self.open_committed_comparison(
                wt_key,
                repo_path.clone(),
                old_path,
                basis,
                Some(opener),
            );
            self.note_reported_change(card);
            if let Some(line) = line {
                self.start_comparison_at(card, &repo_path, DiffStart::Line(line));
            }
            return Some(open);
        }
        None
    }

    /// Records that the chat the comparison in `card` was just opened from
    /// reported changing its file.
    fn note_reported_change(&mut self, card: Option<CardId>) {
        if let Some(CardRuntime::Repository(runtime)) =
            card.and_then(|card| self.cards.get_mut(&card))
            && let Some(from) = &mut runtime.opened_from
        {
            from.reported = true;
        }
    }

    /// Most specific listed worktree (`canonical_path` longest prefix) holding
    /// `path`, so nested worktrees like `.worktrees/feature/...` resolve to
    /// the inner worktree rather than the outer repository root.
    fn longest_matching_worktree(&self, path: &Path) -> Option<ActiveWorktreeKey> {
        self.sidebar_model
            .projects
            .iter()
            .flat_map(|project| {
                project
                    .worktrees
                    .iter()
                    .filter(|worktree| path.starts_with(&worktree.path))
                    .map(move |worktree| {
                        (
                            worktree.path.components().count(),
                            ActiveWorktreeKey {
                                project_id: project.id,
                                worktree_id: worktree.id,
                                canonical_path: worktree.path.clone(),
                            },
                        )
                    })
            })
            .max_by_key(|(depth, _)| *depth)
            .map(|(_, key)| key)
    }

    pub(super) fn chat_open_changed_file(
        &mut self,
        target: Target,
        path: PathBuf,
    ) -> Task<Message> {
        self.chat_open_changed_file_at(target, path, None, false)
    }

    /// Opens the diff of `path`, or the file itself when it has none. With
    /// `read`, its worktree's changes have just been read for it.
    fn chat_open_changed_file_at(
        &mut self,
        target: Target,
        path: PathBuf,
        line: Option<u32>,
        read: bool,
    ) -> Task<Message> {
        if self.chat_runtime_mut(target).is_none() || self.workspace_inputs_blocked() {
            return Task::none();
        }
        if !path.is_absolute() || path.as_os_str().as_encoded_bytes().contains(&0) {
            self.status = Some(TransientNotice::error(
                Raised::Asked,
                "That isn't a file's full path, so it can't be opened.",
            ));
            return Task::none();
        }
        if self.refuse_in_deleting_worktree(&path) || self.refuse_card_elsewhere(target.card) {
            return Task::none();
        }
        if crate::device::is_remote() {
            // The owning daemon canonicalizes the directory before selecting
            // and reading this file; never resolve a device path on the UI host.
            if let Some(runtime) = self.chat_runtime_mut(target) {
                runtime.request_cards.note_opened(&path);
            }
            if !read && let Some(task) = self.open_or_hold_worktree_diff(target, &path, line, None)
            {
                return task;
            }
            return self.open_file_path_at(
                target.card,
                path,
                line.map(|number| format!("L{number}")),
            );
        }
        let id = NEXT_REVIEW_REQUEST.fetch_add(1, Ordering::Relaxed);
        let runtime = self.chat_runtime_mut(target).unwrap();
        runtime.changes.file_open_request = Some(id);
        runtime.changes.file_open_line = line;
        runtime.changes.file_open_read = read;
        cosmic::task::future(async move {
            let reported = path.clone();
            let result = tokio::task::spawn_blocking(move || std::fs::canonicalize(path))
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result.map_err(|error| error.to_string()));
            Message::ChatUi(Action::ChangedFileResolved(target, id, reported, result))
        })
    }

    pub(super) fn chat_changed_file_resolved(
        &mut self,
        target: Target,
        id: u64,
        reported: PathBuf,
        result: Result<PathBuf, String>,
    ) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        if runtime.changes.file_open_request != Some(id) {
            return Task::none();
        }
        runtime.changes.file_open_request = None;
        let line = runtime.changes.file_open_line.take();
        let read = std::mem::take(&mut runtime.changes.file_open_read);
        if crate::device::is_remote()
            || self.workspace_inputs_blocked()
            || self.refuse_in_deleting_worktree(&reported)
        {
            return Task::none();
        }
        match result {
            Ok(path) => {
                if self.refuse_in_deleting_worktree(&path) {
                    return Task::none();
                }
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.request_cards.note_opened(&reported);
                }
                let diff = if read {
                    self.try_open_worktree_diff(target.card, &path, line)
                } else {
                    self.open_or_hold_worktree_diff(target, &path, line, None)
                };
                if let Some(task) = diff {
                    return task;
                }
                self.open_file_path_at(target.card, path, line.map(|number| format!("L{number}")))
            }
            Err(error) => {
                self.status = Some(TransientNotice::failure(
                    Raised::Asked,
                    "Couldn't open the file the agent reported. It may have been moved or deleted.",
                    error,
                ));
                Task::none()
            }
        }
    }

    /// Brings `target`'s open Files changed panel up to date with what its
    /// conversation reported, after `follow`. Nothing is read for a chat
    /// that is out of view, whose daemon refuses its reads; showing it
    /// follows again.
    pub(in crate::app) fn follow_chat_changes(
        &mut self,
        target: Target,
        follow: Follow,
    ) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        if !runtime.changes.open
            || !runtime.is_visible()
            || runtime.disconnected
            || runtime.handle().is_none()
        {
            return Task::none();
        }
        let Due { files, edits } = runtime.changes.due(&runtime.snapshot.file_changes, follow);
        Task::batch([
            files.map_or_else(Task::none, |(after, load)| {
                self.chat_change_files(target, after, load)
            }),
            edits.map_or_else(Task::none, |(cursor, load)| {
                self.chat_change_patches(target, cursor, load)
            }),
        ])
    }

    pub(super) fn chat_change_files(
        &mut self,
        target: Target,
        after: Option<FileChangeKey>,
        load: Load,
    ) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        let Some(handle) = runtime.handle().cloned() else {
            return Task::none();
        };
        if !runtime.changes.open || runtime.disconnected {
            return Task::none();
        }
        runtime.changes.list_followed = Some(runtime.snapshot.file_changes.revision);
        let id = runtime.changes.request(Read::Files(after.as_ref()), load);
        send(
            target,
            handle,
            id,
            Command::LoadFileChanges {
                request_id: id,
                after,
            },
            runtime.syntax_theme,
        )
    }

    pub(super) fn chat_change_patches(
        &mut self,
        target: Target,
        cursor: Option<FilePatchCursor>,
        load: Load,
    ) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        let Some(handle) = runtime.handle().cloned() else {
            return Task::none();
        };
        let Some(key) = runtime.changes.selected.clone() else {
            return Task::none();
        };
        if !runtime.changes.open || runtime.disconnected {
            return Task::none();
        }
        let snapshot = runtime.snapshot.file_changes.clone();
        let known = runtime.changes.known_revision(&snapshot);
        let shown = runtime
            .changes
            .page()
            .map(|page| page.revision)
            .or_else(|| Some(runtime.changes.seek.as_ref()?.revision));
        // A page asked for continues the edits read so far, which the store
        // refuses once they changed; one that follows them continues them
        // as they now are.
        // A page that continues the edits shown asks for them as they were
        // read, which the store refuses once they changed: a following read
        // then starts over from the first page rather than continue from a
        // place that may now be in another edit.
        let revision = match cursor {
            Some(_) => shown.unwrap_or(0),
            None => known.unwrap_or(0),
        };
        if cursor.is_none() {
            runtime.changes.reseek();
        }
        runtime.changes.edits_followed = Some((known, snapshot.revision));
        runtime.changes.patch_cursor = cursor.clone();
        runtime.changes.patch_revision = revision;
        let id = runtime.changes.request(Read::Edits, load);
        send(
            target,
            handle,
            id,
            Command::LoadFileChangePatches {
                request_id: id,
                key,
                cursor,
                revision,
            },
            runtime.syntax_theme,
        )
    }
}

fn send(
    target: Target,
    handle: Arc<ClientHandle>,
    id: u64,
    command: Command,
    theme: crate::settings::SyntaxTheme,
) -> Task<Message> {
    cosmic::task::future(async move {
        let loaded = tokio::task::spawn_blocking(move || {
            handle.file_changes(command).map(|reply| {
                let models = prepare(&reply, theme);
                (reply, models)
            })
        })
        .await
        .map_err(|error| error.to_string())
        .and_then(|result| result);
        let (result, models) = match loaded {
            Ok((reply, models)) => (Ok(reply), models),
            Err(error) => (Err(error), Arc::from([])),
        };
        Message::ChatUi(Action::ChangesLoaded(target, id, result, models, theme))
    })
}

#[cfg(test)]
impl State {
    /// Accepts a reply as [`send`] delivers it.
    pub(super) fn receive(
        &mut self,
        id: u64,
        result: Result<chat::FileChangeReply, String>,
    ) -> bool {
        let models = result.as_ref().map_or_else(
            |_| Arc::from([]),
            |reply| prepare(reply, crate::settings::SyntaxTheme::default()),
        );
        self.complete(id, result, models, crate::settings::SyntaxTheme::default())
            .is_some()
    }

    /// Opens `page`'s file with the page loaded, as a reply to its request.
    pub(super) fn show_page(&mut self, mut page: chat::FileChangePage) {
        self.open = true;
        self.select(page.key.clone());
        page.request_id = self.request(Read::Edits, Load::Shown);
        assert!(self.receive(page.request_id, Ok(chat::FileChangeReply::Patches(page))));
    }
}

/// The files `summary` says were edited here, in full, or `None`.
/// The files `summary` says this conversation edited within `root`, relative
/// to it, or `None` when its list may leave some out.
fn edited_in(summary: &chat::FileChangesSummary, root: &Path) -> Option<HashSet<PathBuf>> {
    let coverage = &summary.coverage;
    if summary.has_more
        || summary.files.len() < summary.total_files
        || coverage.has_unloaded_history
        || coverage.has_incomplete_delegated_history
        || coverage.has_uncached_changes
    {
        return None;
    }
    let mut edited = HashSet::new();
    for file in summary
        .files
        .iter()
        .filter(|file| file.succeeded > file.imported && !file.ownership_unverified)
    {
        let path = Path::new(file.resolved_path.as_deref()?);
        if !path.is_absolute() {
            return None;
        }
        if let Some(path) = lexical_normal(path)
            && let Ok(within) = path.strip_prefix(root)
        {
            edited.insert(within.to_owned());
        }
    }
    Some(edited)
}

/// `path` with `.` folded away, as a conversation may report an edit
/// relative to where it ran, or `None` when it climbs with `..`: through a
/// link that names a different directory than folding it would, so such an
/// edit is left unattributed rather than credited to the wrong file.
fn lexical_normal(path: &Path) -> Option<PathBuf> {
    let mut normal = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => return None,
            other => normal.push(other),
        }
    }
    Some(normal)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only the conversation's own completed edits are credited, by the
    /// path it named and none through `..`. Nothing here reads the disk:
    /// whether a path is a link is for the worktree's changes to say.
    #[test]
    fn the_edited_set_credits_only_files_edited_here_by_their_own_path() {
        let root = Path::new("/work/tree");
        let file =
            |path: &str, succeeded, imported, ownership_unverified| chat::FileChangeSummary {
                ownership_unverified,
                resolved_path: Some(path.to_owned()),
                revision: 1,
                key: key(path),
                kind: chat::ChangeKind::Updated,
                succeeded,
                pending: 0,
                failed: 0,
                additions: None,
                deletions: None,
                imported,
                patch_too_large: false,
            };
        let at = |relative: &str| root.join(relative).to_string_lossy().into_owned();
        let files = vec![
            file(&at("./src/actual"), 1, 0, false),
            file(&at("alias"), 1, 0, false),
            file(&at("src/../src/actual"), 1, 0, false),
            file(&at("forked"), 1, 1, false),
            file(&at("unverified"), 1, 0, true),
            file(&at("removed"), 1, 0, false),
        ];
        let summary = chat::FileChangesSummary {
            total_files: files.len(),
            files,
            ..Default::default()
        };
        assert_eq!(
            edited_in(&summary, root),
            Some(HashSet::from(
                ["src/actual", "alias", "removed"].map(PathBuf::from)
            )),
            "paths are given within the worktree, as its rows are"
        );
        assert_eq!(
            edited_in(&summary, &root.join("src")),
            Some(HashSet::from([PathBuf::from("actual")]))
        );
        assert_eq!(
            edited_in(&summary, Path::new("/elsewhere")),
            Some(HashSet::new()),
            "an edit outside the worktree is none of its changes"
        );
        let partial = chat::FileChangesSummary {
            total_files: summary.total_files + 1,
            ..summary.clone()
        };
        assert_eq!(
            edited_in(&partial, root),
            None,
            "a partial list credits nothing"
        );
        let relative = chat::FileChangesSummary {
            files: vec![file("src/actual", 1, 0, false)],
            total_files: 1,
            ..Default::default()
        };
        assert_eq!(
            edited_in(&relative, root),
            None,
            "a relative path names no file"
        );
    }

    fn key(path: &str) -> FileChangeKey {
        FileChangeKey {
            source: FileChangeSource::Conversation,
            path: path.into(),
        }
    }
    fn page(id: u64, key: FileChangeKey, diff: &str, offset: usize) -> chat::FileChangeReply {
        chat::FileChangeReply::Patches(chat::FileChangePage {
            request_id: id,
            key,
            revision: 9,
            patches: vec![chat::FileChangePatch {
                lines: crate::chat::LineOrigin::File,
                item_id: "edit-1".into(),
                kind: chat::ChangeKind::Updated,
                status: chat::ToolStatus::Succeeded,
                imported: false,
                ownership_unverified: false,
                offset,
                total_bytes: offset + diff.len(),
                diff: diff.into(),
                patch_too_large: false,
            }],
            next: None,
            error: None,
        })
    }

    #[test]
    fn a_patch_is_read_as_rows_and_each_patch_opens_folded() {
        let mut state = State {
            open: true,
            ..State::default()
        };
        state.select(key("src/lib.rs"));
        let id = state.request(Read::Edits, Load::Shown);
        let diff = "@@ -1,2 +1,2 @@\n-old\n+new\n keep\n";
        let chat::FileChangeReply::Patches(mut reply) = page(id, key("src/lib.rs"), diff, 0) else {
            unreachable!()
        };
        reply.patches.push(reply.patches[0].clone());
        assert!(state.receive(id, Ok(chat::FileChangeReply::Patches(reply))));
        let model = state.model().expect("the selected patch is read");
        assert!(!model.is_raw());
        assert_eq!(model.counts(), Some((1, 1)));
        assert!(
            state.patch.is_none(),
            "a patch shown as rows is not also laid out as text"
        );
        state.patch_view.apply(patch_view::Event::ShowMore);
        state.patch_index = 1;
        state.sync();
        assert_eq!(state.patch_view, patch_view::ViewState::default());
    }

    #[test]
    fn an_edit_opened_from_its_card_is_the_patch_shown() {
        let reply = |state: &mut State, id: u64, path: &str| {
            let chat::FileChangeReply::Patches(mut page) = page(id, key(path), "+new\n", 0) else {
                unreachable!()
            };
            let mut second = page.patches[0].clone();
            second.item_id = "edit-2".into();
            page.patches.push(second);
            assert!(state.receive(id, Ok(chat::FileChangeReply::Patches(page))));
        };
        let mut state = State {
            open: true,
            ..State::default()
        };
        state.select_edit(key("src/lib.rs"), "edit-2".into());
        let id = state.request(Read::Edits, Load::Shown);
        reply(&mut state, id, "src/lib.rs");
        assert_eq!(
            state.patch_index, 1,
            "the card's edit, not the file's first"
        );
        assert_eq!(state.loaded_patch, Some((id, 1)));

        // Choosing a file from the list shows its first edit again.
        state.select(key("src/main.rs"));
        let id = state.request(Read::Edits, Load::Shown);
        reply(&mut state, id, "src/main.rs");
        assert_eq!(state.patch_index, 0);

        // An edit the page does not hold leaves the first shown.
        state.select_edit(key("src/lib.rs"), "edit-9".into());
        let id = state.request(Read::Edits, Load::Shown);
        reply(&mut state, id, "src/lib.rs");
        assert_eq!(state.patch_index, 0);
        assert_eq!(state.seeking(), None, "with no page after it");

        // One on a later page is sought there, without showing the pages
        // before it.
        let cursor = chat::FilePatchCursor {
            ordinal: 32,
            file_index: 0,
            offset: 0,
        };
        let paged = |id: u64, item: Option<&str>, next: Option<&chat::FilePatchCursor>| {
            let chat::FileChangeReply::Patches(mut page) = page(id, key("src/lib.rs"), "+new\n", 0)
            else {
                unreachable!()
            };
            if let Some(item) = item {
                let mut wanted = page.patches[0].clone();
                wanted.item_id = item.into();
                page.patches.push(wanted);
            }
            page.next = next.cloned();
            chat::FileChangeReply::Patches(page)
        };
        state.select_edit(key("src/lib.rs"), "edit-40".into());
        let first = state.request(Read::Edits, Load::Shown);
        assert!(state.receive(first, Ok(paged(first, None, Some(&cursor)))));
        assert!(state.page().is_none(), "the first page is not shown");
        assert_eq!(state.seeking(), Some(cursor.clone()));
        assert_eq!(state.seeking(), None, "the next page is given once");
        let id = state.request(Read::Edits, Load::Shown);
        assert!(state.receive(id, Ok(paged(id, Some("edit-40"), None))));
        assert_eq!(state.page().map(|page| page.request_id), Some(id));
        assert_eq!(state.patch_index, 1);
        assert_eq!(state.seeking(), None);

        // One that no page lists shows the file's first page again.
        state.select_edit(key("src/lib.rs"), "edit-99".into());
        let first = state.request(Read::Edits, Load::Shown);
        assert!(state.receive(first, Ok(paged(first, None, Some(&cursor)))));
        assert_eq!(state.seeking(), Some(cursor.clone()));
        let last = state.request(Read::Edits, Load::Shown);
        assert!(state.receive(last, Ok(paged(last, None, None))));
        assert_eq!(
            state.page().map(|page| page.request_id),
            Some(first),
            "the first page, not the last"
        );
        assert_eq!(state.patch_index, 0);
        assert_eq!(state.loaded_patch, Some((first, 0)));
        assert_eq!(state.seeking(), None);

        // The first page read in another theme is coloured again once
        // shown, though the last page was read in the current one.
        use crate::settings::SyntaxTheme;
        state.select_edit(key("src/lib.rs"), "edit-99".into());
        let first = state.request(Read::Edits, Load::Shown);
        let reply = paged(first, None, Some(&cursor));
        let models = prepare(&reply, SyntaxTheme::Mocha);
        assert!(
            state
                .complete(first, Ok(reply), models, SyntaxTheme::Mocha)
                .is_some()
        );
        state.seeking();
        let last = state.request(Read::Edits, Load::Shown);
        assert!(state.receive(last, Ok(paged(last, None, None))));
        assert_eq!(state.page().map(|page| page.request_id), Some(first));
        assert!(state.coloured_otherwise(SyntaxTheme::default()));

        // Reading the file again from the start forgets the pages read
        // before, which are of another revision.
        state.select_edit(key("src/lib.rs"), "edit-99".into());
        let stale = state.request(Read::Edits, Load::Shown);
        assert!(state.receive(stale, Ok(paged(stale, None, Some(&cursor)))));
        state.reseek();
        assert_eq!(state.seeking(), None);
        let first = state.request(Read::Edits, Load::Shown);
        assert!(state.receive(first, Ok(paged(first, None, Some(&cursor)))));
        assert_eq!(state.seeking(), Some(cursor.clone()));
        let last = state.request(Read::Edits, Load::Shown);
        assert!(state.receive(last, Ok(paged(last, None, None))));
        assert_eq!(
            state.page().map(|page| page.request_id),
            Some(first),
            "the page read again, not the one before it"
        );

        // A page that says why the edits could not be read is shown, not
        // traded for the first page.
        state.select_edit(key("src/lib.rs"), "edit-99".into());
        let first = state.request(Read::Edits, Load::Shown);
        assert!(state.receive(first, Ok(paged(first, None, Some(&cursor)))));
        state.seeking();
        let failed = state.request(Read::Edits, Load::Shown);
        let chat::FileChangeReply::Patches(mut page) = paged(failed, None, None) else {
            unreachable!()
        };
        page.patches.clear();
        page.error = Some("Reported edits changed".into());
        assert!(state.receive(failed, Ok(chat::FileChangeReply::Patches(page))));
        assert_eq!(
            state.page().and_then(|page| page.error.as_deref()),
            Some("Reported edits changed")
        );
        assert_eq!(state.seeking(), None);
    }

    #[test]
    fn a_page_coloured_again_replaces_its_patches_only_while_it_is_shown() {
        let mut state = State {
            open: true,
            ..State::default()
        };
        state.select(key("src/lib.rs"));
        let id = state.request(Read::Edits, Load::Shown);
        let reply = page(id, key("src/lib.rs"), "@@ -1 +1 @@\n-old\n+new\n", 0);
        assert!(state.receive(id, Ok(reply)));
        state.patch_view.apply(patch_view::Event::ShowMore);
        let recoloured = prepare_page(
            state.page().unwrap(),
            crate::settings::SyntaxTheme::default(),
        );
        let theme = crate::settings::SyntaxTheme::default();
        state.recoloured(id + 1, recoloured.clone(), theme);
        assert!(!Arc::ptr_eq(&state.models, &recoloured), "another page's");
        state.recoloured(id, recoloured.clone(), theme);
        assert!(Arc::ptr_eq(&state.models, &recoloured));
        assert!(
            state.patch_view != patch_view::ViewState::default(),
            "what the reader opened stays open"
        );
    }

    #[test]
    fn unknown_totals_are_not_presented_as_zero() {
        assert_eq!(totals(Some(7), Some(3), false, 1), "+7 −3");
        assert_eq!(totals(None, Some(3), false, 1), "Line totals unavailable");
    }

    /// A query the agent's process did not answer in time leaves the panel
    /// with a plain next step instead of the transport's report; other
    /// failures keep their own words.
    #[test]
    fn an_unanswered_query_reads_as_a_busy_agent_in_the_panel() {
        let mut state = State::default();
        let request = state.request(Read::Files(None), Load::Shown);
        state.complete(
            request,
            Err(format!(
                "{} during the `file_query` request",
                chat::failure::actor_transport::DEADLINE
            )),
            Arc::from([]),
            crate::settings::SyntaxTheme::default(),
        );
        assert!(
            matches!(&state.files_error, Some(LoadError::Other(message)) if message == UNANSWERED)
        );
        let request = state.request(Read::Edits, Load::Shown);
        state.complete(
            request,
            Err("File identity exceeds the limit".into()),
            Arc::from([]),
            crate::settings::SyntaxTheme::default(),
        );
        assert!(
            matches!(&state.edits_error, Some(LoadError::Other(message)) if message == "File identity exceeds the limit")
        );
    }

    /// The panel's buttons, by accessible name, as laid out `width` wide.
    fn buttons(runtime: &Runtime, width: f32) -> Vec<String> {
        use super::super::test_support::{a11y_nodes, laid_out};
        use iced::advanced::Layout;
        use iced_accessibility::accesskit::Role;

        let renderer = crate::app::tests::headless_renderer();
        let mut panel = runtime.changes_view(width);
        let (tree, node) = laid_out(&mut panel, &renderer, iced::Size::new(width, 600.0));
        let accessible = panel.as_widget().a11y_nodes(
            Layout::new(&node),
            &tree,
            iced::mouse::Cursor::Unavailable,
        );
        a11y_nodes(&accessible)
            .map(iced_accessibility::A11yNode::node)
            .filter(|node| node.role() == Role::Button)
            .filter_map(|node| node.label().map(str::to_owned))
            .collect()
    }

    fn summary(revision: u64, files: &[(&str, u64)]) -> chat::FileChangesSummary {
        chat::FileChangesSummary {
            revision,
            files: files
                .iter()
                .map(|&(path, revision)| chat::FileChangeSummary {
                    ownership_unverified: false,
                    resolved_path: None,
                    revision,
                    key: key(path),
                    kind: chat::ChangeKind::Updated,
                    succeeded: 1,
                    pending: 0,
                    failed: 0,
                    additions: Some(1),
                    deletions: Some(0),
                    imported: 0,
                    patch_too_large: false,
                })
                .collect(),
            total_files: files.len(),
            applied_files: files.len(),
            ..Default::default()
        }
    }

    /// The open panel follows the conversation's edits by itself: no
    /// control asks for them again, and each file revision the conversation
    /// reports is read once, never while a read is unanswered.
    #[test]
    fn the_open_list_follows_each_reported_revision_once_without_a_refresh_control() {
        use super::super::tests::live_runtime;

        let (mut runtime, _handle) = live_runtime(crate::agent::Provider::Claude, Vec::new());
        let closed = summary(1, &[("a.rs", 1)]);
        assert_eq!(
            runtime.changes.due(&closed, Follow::Changed),
            Due::default()
        );
        runtime.changes.show();
        assert_eq!(
            runtime.changes.due(&closed, Follow::Changed).files,
            Some((None, Load::Follow))
        );
        runtime.changes.list_followed = Some(1);
        let id = runtime.changes.request(Read::Files(None), Load::Follow);
        // Edits reported while it is answered wait for the reply.
        let moved = summary(3, &[("a.rs", 1), ("b.rs", 3)]);
        assert_eq!(runtime.changes.due(&moved, Follow::Changed), Due::default());
        let mut reply = summary(1, &[("a.rs", 1)]);
        reply.request_id = id;
        runtime.changes.list_scroll.set(40.0);
        assert_eq!(
            runtime.changes.complete(
                id,
                Ok(chat::FileChangeReply::Files(reply)),
                Arc::from([]),
                crate::settings::SyntaxTheme::default(),
            ),
            Some(Load::Follow)
        );
        // Read again as it follows, the list keeps the reader's place.
        assert_eq!(runtime.changes.list_scroll.get(), 40.0);
        assert_eq!(
            runtime.changes.due(&moved, Follow::Answered).files,
            Some((None, Load::Follow))
        );
        runtime.changes.list_followed = Some(3);
        let id = runtime.changes.request(Read::Files(None), Load::Follow);
        let mut reply = moved.clone();
        reply.request_id = id;
        assert!(
            runtime
                .changes
                .receive(id, Ok(chat::FileChangeReply::Files(reply)))
        );
        // Caught up, nothing more is read until another edit is reported.
        assert_eq!(
            runtime.changes.due(&moved, Follow::Answered),
            Due::default()
        );
        assert_eq!(runtime.changes.due(&moved, Follow::Changed), Due::default());
        // A list read while the reply was on its way is not shown as loading.
        runtime.changes.list_followed = Some(4);
        runtime.changes.request(Read::Files(None), Load::Follow);
        let shown = buttons(&runtime, 960.0);
        assert!(
            shown
                .iter()
                .any(|name| name.starts_with("View reported edits for b.rs"))
        );
        assert!(
            !shown
                .iter()
                .any(|name| name.contains("Refresh") || name.contains("Reload")),
            "{shown:?}"
        );
        let mut panel = runtime.changes_view(960.0);
        assert!(
            !super::super::test_support::texts(&mut panel, iced::Size::new(960.0, 600.0))
                .iter()
                .any(|text| text == "Loading files…")
        );
    }

    /// The selected file's edits are read again when its own revision
    /// moves, keeping the patch the reader chose and its folds.
    #[test]
    fn the_selected_files_edits_follow_its_revision_and_keep_the_chosen_patch() {
        let mut state = State::default();
        state.show();
        state.list_followed = Some(2);
        state.select(key("a.rs"));
        let patch = |item: &str, diff: &str| chat::FileChangePatch {
            lines: crate::chat::LineOrigin::File,
            item_id: item.into(),
            kind: chat::ChangeKind::Updated,
            status: chat::ToolStatus::Succeeded,
            imported: false,
            ownership_unverified: false,
            offset: 0,
            total_bytes: diff.len(),
            diff: diff.into(),
            patch_too_large: false,
        };
        let reply = |id, revision, patches| {
            chat::FileChangeReply::Patches(chat::FileChangePage {
                request_id: id,
                key: key("a.rs"),
                revision,
                patches,
                next: None,
                error: None,
            })
        };
        state.edits_followed = Some((Some(2), 2));
        let id = state.request(Read::Edits, Load::Shown);
        assert!(state.receive(
            id,
            Ok(reply(
                id,
                2,
                vec![
                    patch("one", "@@ -1 +1 @@\n-a\n+b\n"),
                    patch("two", "@@ -4 +4 @@\n-c\n+d\n")
                ]
            ))
        ));
        state.patch_index = 1;
        state.sync();
        state.patch_view.apply(patch_view::Event::ShowMore);
        let folds = state.patch_view.clone();

        // Another file's edit leaves this one's edits alone.
        let other = summary(3, &[("a.rs", 2), ("b.rs", 3)]);
        assert_eq!(state.due(&other, Follow::Changed).edits, None);
        // Its own edit reads them again where the shown page starts.
        let own = summary(4, &[("a.rs", 4), ("b.rs", 3)]);
        assert_eq!(
            state.due(&own, Follow::Changed).edits,
            Some((None, Load::Follow))
        );
        state.edits_followed = Some((Some(4), 4));
        let id = state.request(Read::Edits, Load::Follow);
        // What is shown stays while they are read.
        assert!(state.page().is_some());
        assert!(state.receive(
            id,
            Ok(reply(
                id,
                4,
                vec![
                    patch("one", "@@ -1 +1 @@\n-a\n+b\n"),
                    patch("two", "@@ -4 +4 @@\n-c\n+d\n"),
                    patch("three", "@@ -9 +9 @@\n-e\n+f\n"),
                ]
            ))
        ));
        assert_eq!(state.patch_index, 1);
        assert_eq!(state.page().map(|page| page.patches.len()), Some(3));
        assert_eq!(state.loaded_patch, Some((id, 1)));
        assert_eq!(state.patch_view, folds);
        assert_ne!(state.patch_view, patch_view::ViewState::default());
        assert_eq!(state.due(&own, Follow::Answered).edits, None);
    }

    /// A read that stopped when the chat view changed is sent again at once,
    /// once; then with each change or when the chat comes back into view.
    /// Another failure waits for a new revision or for the chat to show,
    /// and offers Try again meanwhile.
    #[test]
    fn failed_reads_recover_by_themselves_and_offer_try_again() {
        use super::super::tests::live_runtime;
        use chat::failure::cache_read;

        let (mut runtime, _handle) = live_runtime(crate::agent::Provider::Claude, Vec::new());
        let current = summary(1, &[("src/lib.rs", 1)]);
        runtime.changes.show();
        runtime.changes.list_followed = Some(1);
        runtime.changes.select(key("src/lib.rs"));
        runtime.changes.edits_followed = Some((Some(1), 1));
        let files = runtime.changes.request(Read::Files(None), Load::Follow);
        let edits = runtime.changes.request(Read::Edits, Load::Shown);
        assert!(
            !runtime
                .changes
                .receive(files, Err(cache_read::HIDDEN.into()))
        );
        assert!(
            !runtime
                .changes
                .receive(edits, Err(cache_read::ATTACHMENT_CHANGED.into()))
        );
        assert_eq!(
            runtime.changes.due(&current, Follow::Answered),
            Due {
                files: Some((None, Load::Retry)),
                edits: Some((None, Load::Retry)),
            }
        );
        // Stopped again, they wait for the next change.
        let files = runtime.changes.request(Read::Files(None), Load::Retry);
        let edits = runtime.changes.request(Read::Edits, Load::Retry);
        assert!(
            !runtime
                .changes
                .receive(files, Err(cache_read::HIDDEN.into()))
        );
        assert!(
            !runtime
                .changes
                .receive(edits, Err(cache_read::HIDDEN.into()))
        );
        assert_eq!(
            runtime.changes.due(&current, Follow::Answered),
            Due::default()
        );
        assert_eq!(
            runtime.changes.due(&current, Follow::Shown),
            Due {
                files: Some((None, Load::Retry)),
                edits: Some((None, Load::Retry)),
            }
        );
        assert_eq!(
            buttons(&runtime, 960.0),
            [
                "Close files changed",
                "Try again loading files",
                "Try again loading edits"
            ]
        );
        // Narrow, each shows where its own pane is.
        assert_eq!(
            buttons(&runtime, 360.0),
            [
                "Back to files",
                "Close files changed",
                "Try again loading edits"
            ]
        );

        // A busy agent's failure is read again with the next revision.
        let files = runtime.changes.request(Read::Files(None), Load::Follow);
        assert!(
            !runtime
                .changes
                .receive(files, Err(chat::failure::actor_transport::DEADLINE.into()))
        );
        assert_eq!(runtime.changes.due(&current, Follow::Changed).files, None);
        assert_eq!(
            runtime.changes.due(&current, Follow::Shown).files,
            Some((None, Load::Follow))
        );
        let moved = summary(2, &[("src/lib.rs", 1)]);
        assert_eq!(
            runtime.changes.due(&moved, Follow::Changed).files,
            Some((None, Load::Follow))
        );
    }

    /// Through the app: opening reads the list as it follows, and edits
    /// reported while that read was answered are read once its reply
    /// arrives, then nothing more.
    #[test]
    fn an_answered_read_is_followed_by_one_read_of_what_was_reported_meanwhile() {
        use super::super::tests::{chat_runtime, chat_runtime_mut, live_app_for};

        let (mut app, card, target) = live_app_for(crate::agent::Provider::Claude, Some("edits"));
        chat_runtime_mut(&mut app, card).set_visible(true).unwrap();
        drop(app.handle_chat_ui(Action::ChangesPicker(target, true)));
        let runtime = chat_runtime_mut(&mut app, card);
        let first = runtime
            .changes
            .list_request
            .expect("opening reads the list");
        assert!(runtime.changes.in_flight(Some(first)));
        assert_eq!(runtime.changes.list_load, Load::Follow);
        let opened = runtime.snapshot.file_changes.revision;
        Arc::make_mut(&mut Arc::make_mut(&mut runtime.snapshot).file_changes).revision = opened + 1;
        let theme = runtime.syntax_theme;
        let reply = |id: u64, revision: u64| {
            Ok(chat::FileChangeReply::Files(chat::FileChangesSummary {
                request_id: id,
                revision,
                ..Default::default()
            }))
        };

        drop(app.handle_chat_ui(Action::ChangesLoaded(
            target,
            first,
            reply(first, opened),
            Arc::from([]),
            theme,
        )));
        let changes = &chat_runtime(&app, card).changes;
        let second = changes.list_request.expect("the new revision is read");
        assert_ne!(second, first);
        assert!(changes.in_flight(Some(second)));
        assert_eq!(changes.list_followed, Some(opened + 1));

        drop(app.handle_chat_ui(Action::ChangesLoaded(
            target,
            second,
            reply(second, opened + 1),
            Arc::from([]),
            theme,
        )));
        let changes = &chat_runtime(&app, card).changes;
        assert_eq!(changes.list_request, Some(second));
        assert!(!changes.in_flight(changes.list_request));
        assert_eq!(
            changes.list.as_ref().map(|list| list.revision),
            Some(opened + 1)
        );
    }

    /// Reads a connection that ended was answering are not waited on, and
    /// the new connection's first report reads the open panel again.
    #[test]
    fn a_reconnected_panel_reads_again_what_the_ended_connection_was_answering() {
        use super::super::tests::live_runtime;

        let (mut runtime, _handle) = live_runtime(crate::agent::Provider::Claude, Vec::new());
        let reported = summary(2, &[("a.rs", 2)]);
        runtime.changes.show();
        runtime.changes.select(key("a.rs"));
        runtime.changes.list_followed = Some(2);
        runtime.changes.request(Read::Files(None), Load::Follow);
        runtime.changes.edits_followed = Some((Some(2), 2));
        runtime.changes.request(Read::Edits, Load::Follow);
        assert_eq!(
            runtime.changes.due(&reported, Follow::Changed),
            Due::default()
        );

        runtime.changes.reconnected();
        assert_eq!(
            runtime.changes.due(&reported, Follow::Changed),
            Due {
                files: Some((None, Load::Follow)),
                edits: Some((None, Load::Follow)),
            }
        );

        // So is an edit sought by name, from the file's first page.
        runtime.changes.select_edit(key("a.rs"), "edit".into());
        runtime.changes.edits_followed = Some((Some(2), 2));
        runtime.changes.request(Read::Edits, Load::Shown);
        assert_eq!(runtime.changes.due(&reported, Follow::Changed).edits, None);
        runtime.changes.reconnected();
        assert_eq!(
            runtime.changes.due(&reported, Follow::Changed).edits,
            Some((None, Load::Shown))
        );
    }

    /// An edit sought by name whose read failed is read again as other
    /// failed reads are, rather than waiting on a page that never comes; a
    /// later page refused because the edits changed starts over from the
    /// first, and any other refusal is shown where it happened.
    #[test]
    fn sought_and_later_edit_pages_recover_from_failed_reads() {
        use super::super::tests::live_runtime;

        let (mut runtime, _handle) = live_runtime(crate::agent::Provider::Claude, Vec::new());
        let reported = summary(9, &[("a.rs", 9)]);
        runtime.changes.show();
        runtime.changes.select_edit(key("a.rs"), "edit".into());
        runtime.changes.edits_followed = Some((Some(9), 9));
        let id = runtime.changes.request(Read::Edits, Load::Shown);
        assert!(
            !runtime
                .changes
                .receive(id, Err("Chat is disconnected".into()))
        );
        assert_eq!(
            runtime.changes.due(&reported, Follow::Shown).edits,
            Some((None, Load::Follow))
        );

        let cursor = chat::FilePatchCursor {
            ordinal: 32,
            file_index: 0,
            offset: 0,
        };
        let refused = |id: u64, revision: u64, error: &str| {
            chat::FileChangeReply::Patches(chat::FileChangePage {
                request_id: id,
                key: key("a.rs"),
                revision,
                patches: Vec::new(),
                next: None,
                error: Some(error.into()),
            })
        };
        runtime.changes.seek = None;
        runtime.changes.patch_cursor = Some(cursor.clone());
        runtime.changes.patch_revision = 9;
        let id = runtime.changes.request(Read::Edits, Load::Shown);
        assert!(runtime.changes.receive(
            id,
            Ok(refused(
                id,
                9,
                "Patch continuation does not name a cached edit"
            ))
        ));
        assert!(!runtime.changes.edits_restart);

        runtime.changes.patch_cursor = Some(cursor);
        runtime.changes.patch_revision = 9;
        let id = runtime.changes.request(Read::Edits, Load::Follow);
        assert!(
            runtime
                .changes
                .receive(id, Ok(refused(id, 10, "Reported edits changed")))
        );
        assert!(runtime.changes.edits_restart);
        assert_eq!(
            runtime.changes.due(&reported, Follow::Answered).edits,
            Some((None, Load::Follow))
        );
    }

    #[test]
    fn trying_more_files_again_sends_the_failed_page_cursor() {
        use super::super::{
            test_support::{button_bounds, centre, click, laid_out},
            tests::live_runtime,
        };
        use iced::{advanced::Layout, mouse::Cursor};

        let (mut runtime, _handle) = live_runtime(crate::agent::Provider::Claude, Vec::new());
        runtime.changes.show();
        let after = key("src/last-on-page.rs");
        let id = runtime
            .changes
            .request(Read::Files(Some(&after)), Load::Shown);
        assert!(
            !runtime
                .changes
                .receive(id, Err(chat::failure::cache_read::HIDDEN.into()))
        );

        let size = iced::Size::new(960.0, 600.0);
        let renderer = crate::app::tests::headless_renderer();
        let mut panel = runtime.changes_view(size.width);
        let (mut tree, node) = laid_out(&mut panel, &renderer, size);
        let layout = Layout::new(&node);
        let accessible = panel
            .as_widget()
            .a11y_nodes(layout, &tree, Cursor::Unavailable);
        assert!(button_bounds(&accessible, "More files").is_none());
        assert!(button_bounds(&accessible, "Back to first files").is_some());
        let retry = button_bounds(&accessible, "Try again loading files").unwrap();
        let mut messages = Vec::new();
        click(
            &mut panel,
            &mut tree,
            layout,
            &renderer,
            Cursor::Available(centre(retry)),
            &iced::Rectangle::with_size(size),
            &mut messages,
        );
        assert!(matches!(messages.as_slice(),
            [Message::ChatUi(Action::ChangeFiles(target, Some(cursor)))]
                if *target == runtime.target && *cursor == after
        ));
    }

    #[test]
    fn a_narrow_edit_view_keeps_a_failed_file_list_notice_visible() {
        use super::super::{test_support::texts, tests::live_runtime};

        let (mut runtime, _handle) = live_runtime(crate::agent::Provider::Claude, Vec::new());
        runtime.changes.show();
        runtime.changes.select(key("src/lib.rs"));
        let id = runtime.changes.request(Read::Files(None), Load::Shown);
        assert!(
            !runtime
                .changes
                .receive(id, Err(chat::failure::actor_transport::DEADLINE.into()))
        );
        let mut panel = runtime.changes_view(360.0);
        assert!(
            texts(&mut panel, iced::Size::new(360.0, 600.0))
                .iter()
                .any(|line| line == UNANSWERED)
        );
    }

    /// A provider that reports paths in full doesn't fill the panel with the
    /// conversation folder's place: its files read as its edit cards name them.
    #[test]
    fn the_panel_names_files_within_the_conversation_folder_relative_to_it() {
        use super::super::{test_support::texts, tests::live_runtime};

        let (mut runtime, _handle) = live_runtime(crate::agent::Provider::Claude, Vec::new());
        runtime.session.launch.recipe.working_directory = PathBuf::from("/work/tree");
        let file = |path: &str, kind| chat::FileChangeSummary {
            ownership_unverified: false,
            resolved_path: None,
            revision: 1,
            key: key(path),
            kind,
            succeeded: 1,
            pending: 0,
            failed: 0,
            additions: Some(1),
            deletions: Some(0),
            imported: 0,
            patch_too_large: false,
        };
        let files = vec![
            file(
                "/work/tree/src/moved.rs",
                chat::ChangeKind::Renamed {
                    from: "/work/tree/src/old.rs".to_owned(),
                },
            ),
            file("/elsewhere/notes.md", chat::ChangeKind::Updated),
        ];
        runtime.changes.list = Some(chat::FileChangesSummary {
            total_files: files.len(),
            files,
            ..Default::default()
        });
        runtime.changes.show();
        runtime.changes.select(key("/work/tree/src/moved.rs"));
        let id = runtime.changes.request(Read::Edits, Load::Shown);
        let chat::FileChangeReply::Patches(mut reply) = page(
            id,
            key("/work/tree/src/moved.rs"),
            "@@ -1 +1 @@\n-a\n+b\n",
            0,
        ) else {
            unreachable!()
        };
        reply.patches[0].kind = chat::ChangeKind::Renamed {
            from: "/work/tree/src/old.rs".to_owned(),
        };
        assert!(
            runtime
                .changes
                .receive(id, Ok(chat::FileChangeReply::Patches(reply)))
        );
        let mut panel = runtime.changes_view(900.0);
        let lines = texts(&mut panel, iced::Size::new(900.0, 600.0));
        let count = |shown: &str| lines.iter().filter(|line| *line == shown).count();
        // The list row and the heading; the list's "from" line and the edit's.
        assert_eq!(count("src/moved.rs"), 2, "{lines:?}");
        assert_eq!(count("src/old.rs"), 1, "{lines:?}");
        assert_eq!(count("from src/old.rs"), 1, "{lines:?}");
        assert_eq!(count("/elsewhere/notes.md"), 1, "{lines:?}");
        assert!(
            lines.iter().all(|line| !line.contains("/work/tree")),
            "{lines:?}"
        );
    }

    #[test]
    fn stale_reply_errors_do_not_replace_the_selected_file() {
        let mut state = State::default();
        let old = state.request(Read::Edits, Load::Shown);
        let current = state.request(Read::Edits, Load::Shown);
        state.receive(old, Err("stale".into()));
        assert!(state.edits_error.is_none());
        assert!(state.waiting.contains(&current));
        state.close();
        state.receive(current, Err("closed".into()));
        assert!(state.edits_error.is_none());
        assert!(state.patch.is_none());
    }

    #[test]
    fn file_selection_discards_old_requests_and_unrelated_streaming_preserves_patch_cache() {
        let mut state = State {
            open: true,
            ..State::default()
        };
        state.select(key("first.rs"));
        let old = state.request(Read::Edits, Load::Shown);
        for index in 0..200 {
            state.select(key(&format!("file-{index}.rs")));
            state.request(Read::Edits, Load::Shown);
            assert_eq!(state.waiting.len(), 1);
        }
        let current = state.patch_request.unwrap();
        state.receive(old, Ok(page(old, key("first.rs"), "-old\n+stale\n", 0)));
        assert!(
            state.patch.is_none(),
            "a late old selection must not become visible"
        );
        state.receive(
            current,
            Ok(page(
                current,
                state.selected.clone().unwrap(),
                "-old\n+selected\n",
                0,
            )),
        );
        let text = state.patch.as_ref().unwrap().text.clone();
        assert_eq!(text.as_ref(), "-old\n+selected\n");
        assert!(state.waiting.is_empty());
        state.sync();
        assert!(
            Arc::ptr_eq(&text, &state.patch.as_ref().unwrap().text),
            "unchanged review data must preserve the patch presentation"
        );
        state.close();
        state.sync();
        assert!(state.patch.is_none());
        assert!(state.page.is_none());
        assert!(state.list.is_none());
    }

    #[test]
    fn two_windows_keep_their_own_file_list_and_same_file_patch_cursor_replies() {
        let mut first = State::default();
        let mut second = State::default();
        let a = first.request(Read::Files(None), Load::Shown);
        let b = second.request(Read::Files(None), Load::Shown);
        // The query transport routes pages to their requesters; neither
        // query can replace a shared actor-wide response slot.
        assert_ne!(a, b);
        let first_list = chat::FileChangesSummary {
            request_id: a,
            revision: 10,
            ..chat::FileChangesSummary::default()
        };
        let second_list = chat::FileChangesSummary {
            request_id: b,
            revision: 20,
            ..chat::FileChangesSummary::default()
        };
        second.receive(b, Ok(chat::FileChangeReply::Files(second_list)));
        first.receive(a, Ok(chat::FileChangeReply::Files(first_list)));
        first.select(key("same.rs"));
        second.select(key("same.rs"));
        let a = first.request(Read::Edits, Load::Shown);
        let b = second.request(Read::Edits, Load::Shown);
        second.receive(b, Ok(page(b, key("same.rs"), "+continued\n", 8192)));
        first.receive(a, Ok(page(a, key("same.rs"), "+first\n", 0)));
        assert_eq!(first.page().unwrap().patches[0].offset, 0);
        assert_eq!(second.page().unwrap().patches[0].offset, 8192);
        assert_eq!(first.patch.as_ref().unwrap().text.as_ref(), "+first\n");
        assert_eq!(second.patch.as_ref().unwrap().text.as_ref(), "+continued\n");
        assert_eq!(first.list.as_ref().unwrap().revision, 10);
        assert_eq!(second.list.as_ref().unwrap().revision, 20);
    }

    #[test]
    fn delayed_retired_review_reply_is_rejected_by_a_replacement_on_the_same_card() {
        let mut retired = State::default();
        retired.select(key("same.rs"));
        let old = retired.request(Read::Edits, Load::Shown);
        let mut replacement = State::default();
        replacement.select(key("same.rs"));
        let current = replacement.request(Read::Edits, Load::Shown);
        assert_ne!(old, current);
        replacement.receive(old, Ok(page(old, key("same.rs"), "+retired\n", 0)));
        assert!(replacement.page.is_none());
        assert!(replacement.waiting.contains(&current));
        replacement.receive(current, Ok(page(current, key("same.rs"), "+current\n", 0)));
        assert_eq!(
            replacement.patch.as_ref().unwrap().text.as_ref(),
            "+current\n"
        );
    }
    #[test]
    fn only_current_accepted_pages_reset_scroll_and_back_retains_the_file_list() {
        let mut state = State::default();
        let old = state.request(Read::Files(None), Load::Shown);
        let current = state.request(Read::Files(None), Load::Shown);
        state.list_scroll.set(800.0);
        let old_reply = chat::FileChangesSummary {
            request_id: old,
            ..Default::default()
        };
        assert!(!state.receive(old, Ok(chat::FileChangeReply::Files(old_reply))));
        assert_eq!(
            state.list_scroll.get(),
            800.0,
            "a late page cannot scroll the current list"
        );
        let current_reply = chat::FileChangesSummary {
            request_id: current,
            ..Default::default()
        };
        assert!(state.receive(current, Ok(chat::FileChangeReply::Files(current_reply))));
        assert_eq!(
            state.list_scroll.get(),
            0.0,
            "the accepted next page starts at its first file"
        );
        state.list_scroll.set(80.0);
        state.select(key("file.rs"));
        let id = state.request(Read::Edits, Load::Shown);
        assert!(state.receive(id, Ok(page(id, key("file.rs"), "+new\n", 0))));
        state.back();
        assert!(state.selected.is_none());
        assert!(state.patch.is_none());
        assert!(state.list.is_some());
        assert_eq!(state.list_scroll.get(), 80.0);
    }

    #[test]
    fn clicking_file_edit_opens_editor_diff_pane_instead_of_modal() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.workspace.resize_viewport(1200.0);
        app.sidebar_model = crate::sidebar::test_support::panel_model();
        app.sidebar_state = crate::sidebar::test_support::panel_state(&app.sidebar_model);
        let worktree = app
            .sidebar_state
            .active_worktree()
            .unwrap()
            .canonical_path
            .clone();
        let chat_card = super::super::tests::live_chat(&mut app, Some("edit-opens-pane"));
        if let Some(CardRuntime::Chat(runtime)) = app.cards.get_mut(&chat_card) {
            runtime.session.launch.recipe.working_directory = worktree.clone();
        }
        let target = match app.cards.get(&chat_card) {
            Some(CardRuntime::Chat(runtime)) => runtime.target,
            _ => unreachable!(),
        };
        // `src/app.rs` is an unstaged change in `panel_model()`'s source control.
        let before_cards = app.workspace.cards().len();
        let key_first = FileChangeKey {
            source: FileChangeSource::Conversation,
            path: "src/app.rs".into(),
        };
        drop(app.handle_chat_ui(Action::OpenEdit(
            target,
            key_first,
            "e1".into(),
            "edit-card.t1.e1.0".into(),
        )));
        let Some(CardRuntime::Chat(runtime)) = app.cards.get(&chat_card) else {
            unreachable!();
        };
        assert!(
            !runtime.changes.open,
            "clicking a file edit card must never open the cramped inline Files changed modal"
        );
        assert_eq!(app.workspace.cards().len(), before_cards + 1);
        let editor = app.workspace.focused().unwrap();
        assert_ne!(editor, chat_card);
        assert!(
            matches!(app.cards.get(&editor), Some(CardRuntime::Repository(_))),
            "file edit must open in a native repository editor/diff pane"
        );
        // Clicking a second edited file in the same worktree reuses the editor
        // pane beside the chat rather than opening a second pane.
        let key_second = FileChangeKey {
            source: FileChangeSource::Conversation,
            path: "README.md".into(),
        };
        drop(app.handle_chat_ui(Action::OpenEdit(
            target,
            key_second,
            "e2".into(),
            "edit-card.t1.e2.0".into(),
        )));
        assert_eq!(
            app.workspace.cards().len(),
            before_cards + 1,
            "multi-file edit clicks should reuse the editor pane beside the chat"
        );
        assert_eq!(app.workspace.focused(), Some(editor));
    }

    /// Going back to an edit card goes back to what was read around it, also
    /// once the agent has written so much that the window has moved past it.
    #[test]
    fn going_back_to_an_edit_card_goes_back_to_what_was_read_there() {
        use super::super::tests::{
            chat_runtime, chat_runtime_mut, history_app_for, presentation_text, publish,
        };
        for moved in [0_u64, 100] {
            let (mut app, card, target, handle) = history_app_for(Provider::Codex);
            let window = |from: u64| {
                move |snapshot: &mut Snapshot| {
                    snapshot.has_earlier = true;
                    snapshot.history.before = 200 + from;
                    snapshot.items = (from..from + 128)
                        .map(|index| presentation_text(&format!("step-{index}"), "Edited"))
                        .collect();
                }
            };
            publish(&mut app, target, &handle, window(0));
            let runtime = chat_runtime_mut(&mut app, card);
            runtime
                .scroll_memory
                .save_window(None, &["step-30", "step-31"]);
            let edit = runtime.opened_edit("edit-card.t1.step-30.0".into());
            // The agent goes on, and the reader who follows it goes along.
            publish(&mut app, target, &handle, window(moved));
            chat_runtime(&app, card)
                .scroll_memory
                .save_window(None, &["step-120"]);

            drop(app.return_to_edit(card, edit));
            let runtime = chat_runtime(&app, card);
            assert_eq!(runtime.scroll_memory.returning(), Some((230, 0.0)));
            assert_eq!(
                runtime.commands.repeats(&Command::Seek { index: 230 }),
                moved > 0,
                "only a place no longer loaded is asked for"
            );
        }
    }

    /// Earlier messages that arrive move the edit along, and it is looked for
    /// where it is now.
    #[test]
    fn going_back_to_an_edit_card_counts_what_arrived_before_it() {
        use super::super::tests::{
            chat_runtime, chat_runtime_mut, history_app_for, presentation_text, publish,
        };
        let (mut app, card, target, handle) = history_app_for(Provider::Codex);
        let window = |before: u64, steps: std::ops::Range<u64>| {
            move |snapshot: &mut Snapshot| {
                snapshot.has_earlier = true;
                snapshot.has_later = before > 200;
                snapshot.history.before = before;
                snapshot.items = steps
                    .map(|index| presentation_text(&format!("step-{index}"), "Edited"))
                    .collect();
            }
        };
        publish(&mut app, target, &handle, window(200, 0..128));
        let runtime = chat_runtime_mut(&mut app, card);
        runtime
            .scroll_memory
            .save_window(None, &["step-30", "step-31"]);
        let edit = runtime.opened_edit("edit-card.t1.step-30.0".into());
        // Fifty arrive before it, and the window goes to them.
        publish(&mut app, target, &handle, window(250, 0..20));

        drop(app.return_to_edit(card, edit));
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.scroll_memory.returning(), Some((280, 0.0)));
        assert!(runtime.commands.repeats(&Command::Seek { index: 280 }));
    }

    /// Hiding the chat isn't leaving the edit, unlike anything done in the
    /// chat; and only its own transcript can be brought back to it.
    #[test]
    fn a_reader_who_carries_on_in_the_chat_has_left_the_edit() {
        use super::super::tests::{chat_runtime, chat_runtime_mut, history_app_for, scroll_up};
        type Goes = fn(&mut Cagents, Target);
        let went: [(&str, Goes); 5] = [
            ("scrolled", scroll_up),
            ("turned the wheel", |app, target| {
                let runtime = app.chat_runtime(target).unwrap();
                runtime.find_navigation.guard().cancel();
            }),
            ("went to the end", |app, target| {
                drop(app.handle_chat_ui(Action::Latest(target)));
            }),
            ("answered", |app, target| {
                let [request, field, value] = ["request", "field", "value"].map(String::from);
                drop(app.handle_chat_ui(Action::Field(target, request, field, value)));
            }),
            ("sent", |app, target| {
                drop(app.handle_chat_ui(Action::Submit(target, PromptMode::Send)));
            }),
        ];
        for (name, goes) in went {
            let (mut app, card, target, _handle) = history_app_for(Provider::Codex);
            let runtime = chat_runtime_mut(&mut app, card);
            let edit = runtime.opened_edit("edit-card.t1.e1.0".into());
            assert!(runtime.is_visible());
            runtime.set_visible(false).unwrap();
            runtime.set_visible(true).unwrap();
            assert!(runtime.is_still_at(&edit), "hidden, not {name}");
            goes(&mut app, target);
            let runtime = chat_runtime(&app, card);
            assert!(!runtime.is_still_at(&edit), "{name}");
            assert!(runtime.shows_transcript_of(&edit), "{name}");
        }

        let (mut app, card, ..) = history_app_for(Provider::Codex);
        let runtime = chat_runtime_mut(&mut app, card);
        runtime.session.launch.session_id = Some("first".into());
        let edit = runtime.opened_edit("edit-card.t1.e1.0".into());
        runtime.select_subagent(Some("scout".into()));
        assert!(!runtime.shows_transcript_of(&edit));
        runtime.select_subagent(None);
        assert!(runtime.shows_transcript_of(&edit));
        runtime.session.launch.session_id = Some("cleared".into());
        assert!(!runtime.shows_transcript_of(&edit), "cleared");
        runtime.session.launch.session_id = None;
        let edit = runtime.opened_edit("edit-card.t1.e1.0".into());
        runtime.session.launch.session_id = Some("named".into());
        assert!(runtime.shows_transcript_of(&edit), "named since");
        runtime.session.id = TerminalId::new();
        assert!(!runtime.shows_transcript_of(&edit), "another conversation");
    }

    #[test]
    fn files_changed_totals_and_labels_distinguish_oversized_patches() {
        assert_eq!(totals(Some(3), Some(1), true, 1), "+3 −1");
        assert_eq!(totals(None, None, true, 1), "Patch too large to show");
        assert_eq!(totals(None, None, true, 2), "Some patches too large");
        assert_eq!(totals(None, None, false, 1), "Line totals unavailable");

        let oversized = chat::FileChangePatch {
            ownership_unverified: false,
            item_id: "big".into(),
            kind: chat::ChangeKind::Updated,
            status: chat::ToolStatus::Succeeded,
            imported: false,
            offset: 0,
            total_bytes: 0,
            diff: String::new(),
            lines: chat::LineOrigin::File,
            patch_too_large: true,
        };
        let empty = chat::FileChangePatch {
            patch_too_large: false,
            ..oversized.clone()
        };
        assert!(patch_label(&oversized, 0).contains("Patch too large"));
        assert!(!patch_label(&empty, 0).contains("Patch too large"));
    }
}
