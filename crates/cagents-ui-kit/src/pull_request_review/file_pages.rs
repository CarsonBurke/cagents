//! Viewed-state pages are demand-driven and never overwrite local mutations.

use super::*;
use crate::github::PullRequestFilePage;
use std::sync::{Mutex, PoisonError};

#[derive(Debug, Clone)]
pub enum PageAction {
    Viewport {
        offset: f32,
        height: f32,
    },
    More,
    Loaded {
        generation: u64,
        load: u64,
        cursor: String,
        result: Result<Arc<PullRequestFilePage>, String>,
    },
}

#[derive(Debug)]
pub(super) struct Pages {
    pub cursor: Option<String>,
    pub loading: bool,
    pub error: Option<String>,
    pub offset: f32,
    pub height: f32,
    pub scroll_seen: std::cell::Cell<Option<f32>>,
    pub wanted: Option<RepoPath>,
    pub seek_unviewed: bool,
    pub hydrate_all: bool,
    pub(super) seen: BTreeSet<String>,
    /// Settled later-page marks a refresh could not confirm, with the cursor
    /// of the page that last delivered each. They stay visible until demanded,
    /// then only their own page is reread.
    pub(super) revalidate: BTreeMap<RepoPath, String>,
    /// Whether the current read of the review may still reread one page for
    /// marks the viewed filter hides, which no scrolling would demand. Each
    /// read spends at most one such page, so a mark cleared on GitHub
    /// reappears within a few reads without a burst of page requests.
    pub(super) hidden_reread: bool,
    /// The pages reread for hidden marks since the walk through them last
    /// began, so successive reads reach every page rather than the first.
    pub(super) hidden_reread_done: BTreeSet<String>,
    /// The request cursor of the page that last delivered each later mark.
    /// Cursors stay valid while the head, merge base and viewer do.
    pub(super) origin: HashMap<RepoPath, String>,
    /// While `loading`, the page being reread for revalidation; otherwise the
    /// in-flight request is the next unread page at `cursor`.
    pub(super) revalidating: Option<String>,
    pub(super) base_start: BaseStart,
}

impl Default for Pages {
    fn default() -> Self {
        Self {
            cursor: None,
            loading: false,
            error: None,
            offset: 0.0,
            height: 640.0,
            scroll_seen: std::cell::Cell::new(None),
            wanted: None,
            seek_unviewed: false,
            hydrate_all: false,
            seen: BTreeSet::new(),
            revalidate: BTreeMap::new(),
            hidden_reread: false,
            hidden_reread_done: BTreeSet::new(),
            origin: HashMap::new(),
            revalidating: None,
            base_start: BaseStart::default(),
        }
    }
}

pub(super) fn matches_context(page: &PullRequestFilePage, context: &ReviewContext) -> bool {
    page.pull_request_id == context.pull_request_id
        && page.head_oid == context.head_oid
        && page.base_oid == context.base_oid
        && page.viewer == context.viewer
}

/// Where the changes start from a base branch commit, once GitHub said.
type BaseStart = Arc<Mutex<Option<(String, String)>>>;

/// Takes `page`, read after the base branch moved on, as one of the review at
/// `context` if its changes still start from `merge_base`: that leaves its
/// files and their marks as they are. GitHub is asked once for each such move.
fn on_shown_base(
    api: &dyn GitHubReviewApi,
    key: &PullRequestKey,
    mut page: PullRequestFilePage,
    context: &ReviewContext,
    merge_base: &Oid,
    known: &BaseStart,
    cancellation: &CancellationToken,
) -> Result<PullRequestFilePage, crate::github::GitHubError> {
    if page.base_oid != context.base_oid && page.head_oid == context.head_oid {
        let known = || known.lock().unwrap_or_else(PoisonError::into_inner);
        let said = known()
            .as_ref()
            .filter(|(base, _)| *base == page.base_oid)
            .map(|(_, start)| start.clone());
        let start = if let Some(start) = said {
            start
        } else {
            let start = api.review_merge_base(key, &page.base_oid, &page.head_oid, cancellation)?;
            *known() = Some((page.base_oid.clone(), start.clone()));
            start
        };
        if start == merge_base.as_str() {
            page.base_oid.clone_from(&context.base_oid);
        }
    }
    Ok(page)
}

/// Why a file page is requested.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PageRead {
    /// The next unread page.
    Next,
    /// A completed page, for a stale mark someone can see or asked for.
    Reread,
    /// A completed page, for stale marks the viewed filter hides.
    Hidden,
}

impl State {
    pub(super) fn page_action(&mut self, action: PageAction) -> ActionTask {
        match action {
            PageAction::Viewport { offset, height } => {
                if offset.is_finite() && height.is_finite() {
                    self.pages.offset = offset.max(0.0);
                    self.pages.height = height.max(0.0);
                    if self.pages.scroll_seen.get().is_none() {
                        self.pages.scroll_seen.set(Some(self.pages.offset));
                    }
                }
            }
            PageAction::More => {
                self.pages.error = None;
                return self.load_file_page(true);
            }
            PageAction::Loaded {
                generation,
                load,
                cursor,
                result,
            } => {
                let requested = self
                    .pages
                    .revalidating
                    .as_ref()
                    .or(self.pages.cursor.as_ref());
                if generation != self.generation
                    || load != self.load_generation
                    || !self.pages.loading
                    || requested != Some(&cursor)
                {
                    return ActionTask::none();
                }
                self.pages.loading = false;
                let revalidation = self.pages.revalidating.take().is_some();
                let page = match result {
                    Ok(page) => page,
                    Err(error) => {
                        self.pages.error = Some(error);
                        return ActionTask::none();
                    }
                };
                if !self
                    .context
                    .as_ref()
                    .is_some_and(|context| matches_context(&page, context))
                {
                    self.pages.error = Some(
                        "The signed-in account or pull request changed while loading viewed marks."
                            .into(),
                    );
                    return ActionTask::none();
                }
                // A reread page never advances pagination.
                if !revalidation {
                    if page
                        .next_cursor
                        .as_ref()
                        .is_some_and(|next| next == &cursor || self.pages.seen.contains(next))
                    {
                        self.pages.error = Some("GitHub repeated a file cursor.".into());
                        return ActionTask::none();
                    }
                    self.pages.seen.insert(cursor.clone());
                    self.pages.cursor = page.next_cursor.clone();
                    if self.pages.cursor.is_none() {
                        self.pages.hydrate_all = false;
                    }
                }
                let existing: BTreeSet<String> = self
                    .files
                    .iter()
                    .map(|file| file.entry.path.display().into_owned())
                    .collect();
                let additional: Vec<_> = page
                    .files
                    .iter()
                    .filter(|file| !existing.contains(&file.path))
                    .cloned()
                    .collect();
                if !additional.is_empty() {
                    self.files.extend(join_files(
                        &[],
                        &PullRequestFiles {
                            files: additional,
                            truncated: false,
                        },
                    ));
                    self.rebuild_rows();
                }
                let marks: HashMap<_, _> = page
                    .files
                    .iter()
                    .map(|file| (file.path.as_str(), file))
                    .collect();
                for file in &mut self.files {
                    let Some(remote) = marks.get(file.entry.path.display().as_ref()) else {
                        continue;
                    };
                    self.pages
                        .origin
                        .insert(file.entry.path.clone(), cursor.clone());
                    // Mutations remove revalidation eligibility, including
                    // when their ACK arrives before this older page does.
                    if matches!(file.sync, ViewedSync::Unknown | ViewedSync::Unlisted)
                        || self.pages.revalidate.remove(&file.entry.path).is_some()
                    {
                        file.viewed = remote.viewer_viewed_state == FileViewedState::Viewed;
                        file.sync = ViewedSync::Settled;
                    }
                }
                if !revalidation && self.pages.cursor.is_none() {
                    for file in &mut self.files {
                        if file.sync == ViewedSync::Unknown {
                            // Nor does GitHub have a mark for it.
                            file.viewed = false;
                            file.sync = ViewedSync::Unlisted;
                        }
                    }
                }
                if let Some(range) = self.range.clone() {
                    self.read_marks(&page.files, &range);
                }
                // Whatever is read from here on was asked for after them.
                self.viewed_after_load.clear();
                // A successful page read settles the stale marks for its
                // cursor even if GitHub no longer lists some of their paths.
                self.pages.revalidate.retain(|_, origin| *origin != cursor);
                self.clear_answered_mark();
                self.cache_dirty = true;
                if self.landing.is_some() {
                    self.land();
                } else if self.pages.seek_unviewed {
                    self.next_unviewed();
                }
            }
        }
        ActionTask::none()
    }

    /// The page to read next with whether it rereads a stale mark: the page
    /// of a demanded stale mark, otherwise the next unread page when it is
    /// demanded. Stale marks never restart pagination.
    fn page_request(&self, force: bool) -> Option<(String, PageRead)> {
        if self.pages.cursor.is_none() && self.pages.revalidate.is_empty() {
            return None;
        }
        let mut demanded: Vec<usize> = [self.pages.wanted.as_ref(), self.selected.as_ref()]
            .into_iter()
            .flatten()
            .filter_map(|path| self.file_index(path))
            .collect();
        let next_forced = force || self.pages.hydrate_all;
        if !next_forced || !self.pages.revalidate.is_empty() {
            let displayed = self.displayed_file_rows(&directory_tallies(&self.rows, &self.files));
            demanded.extend(
                window_rows(&self.rows, &displayed, self.pages.offset, self.pages.height)
                    .into_iter()
                    .filter_map(|position| self.rows[displayed[position]].file),
            );
        }
        let next = self.pages.cursor.as_ref().filter(|_| {
            next_forced
                || demanded
                    .iter()
                    .any(|&index| self.files[index].sync == ViewedSync::Unknown)
        });
        if let Some(origin) = demanded
            .iter()
            .find_map(|&index| self.pages.revalidate.get(&self.files[index].entry.path))
        {
            let read = if next == Some(origin) {
                PageRead::Next
            } else {
                PageRead::Reread
            };
            return Some((origin.clone(), read));
        }
        if let Some(next) = next {
            return Some((next.clone(), PageRead::Next));
        }
        self.hidden_revalidation_origin()
            .map(|origin| (origin.clone(), PageRead::Hidden))
    }

    /// The page this read rereads for stale marks the viewed filter hides:
    /// the first not yet reread in the current walk, or the first of all once
    /// the walk has covered them.
    pub(super) fn hidden_revalidation_origin(&self) -> Option<&String> {
        if !self.hide_viewed || !self.pages.hidden_reread || self.pages.revalidate.is_empty() {
            return None;
        }
        let mut hidden = self
            .files
            .iter()
            .filter(|file| file.viewed)
            .filter_map(|file| self.pages.revalidate.get(&file.entry.path));
        let first = hidden.next()?;
        if !self.pages.hidden_reread_done.contains(first) {
            return Some(first);
        }
        hidden
            .find(|origin| !self.pages.hidden_reread_done.contains(*origin))
            .or(Some(first))
    }

    pub(super) fn load_file_page(&mut self, force: bool) -> ActionTask {
        if self.pages.loading
            || self.pages.error.is_some()
            || self.refreshing
            || self.target.as_ref().is_some_and(|target| {
                !self
                    .api
                    .polling_ready(&target.repository.authority(), false)
            })
            || self.load != LoadState::Ready
            || self.context.is_none()
        {
            return ActionTask::none();
        }
        let (Some((cursor, read)), Some(target)) = (self.page_request(force), self.target.as_ref())
        else {
            return ActionTask::none();
        };
        let Ok(key) = PullRequestKey::new(target.repository.clone(), target.pull_request.number)
        else {
            return ActionTask::none();
        };
        let (Some(context), Some(range)) = (&self.context, &self.range) else {
            return ActionTask::none();
        };
        let (context, merge_base) = (context.clone(), range.merge_base.clone());
        let revalidation = read != PageRead::Next;
        if !revalidation && self.pages.seen.len() >= 99 {
            self.pages.error =
                Some("Reached the file-page limit. Unloaded viewed states remain unknown.".into());
            return ActionTask::none();
        }
        if read == PageRead::Hidden {
            // The walk restarts once every hidden page has been reread.
            if !self.pages.hidden_reread_done.insert(cursor.clone()) {
                self.pages.hidden_reread_done.clear();
                self.pages.hidden_reread_done.insert(cursor.clone());
            }
            self.pages.hidden_reread = false;
        }
        self.pages.loading = true;
        self.pages.revalidating = revalidation.then(|| cursor.clone());
        let api = self.api.clone();
        let base_start = Arc::clone(&self.pages.base_start);
        let cancellation = self.cancellation.clone();
        let generation = self.generation;
        let load = self.load_generation;
        ActionTask::perform(
            async move {
                let request_cursor = cursor.clone();
                let result = tokio::task::spawn_blocking(move || {
                    api.pull_request_file_page(&key, Some(&request_cursor), &cancellation)
                        .and_then(|page| {
                            on_shown_base(
                                api.as_ref(),
                                &key,
                                page,
                                &context,
                                &merge_base,
                                &base_start,
                                &cancellation,
                            )
                        })
                        .map(Arc::new)
                        .map_err(|error| error.to_string())
                })
                .await
                .unwrap_or_else(|error| Err(error.to_string()));
                Action::FilePage(PageAction::Loaded {
                    generation,
                    load,
                    cursor,
                    result,
                })
            },
            |action| action,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{
        entry, finish_load, loaded, remote_file, state, target, viewed_answer,
    };
    use super::*;
    use crate::repository::ChangeKind;

    fn thousand_files() -> State {
        let (mut state, _) = state();
        drop(state.update(Action::Open(target(1))));
        let mut snapshot = loaded(
            (0..1000)
                .map(|i| entry(&format!("file-{i:04}.rs"), ChangeKind::Modified))
                .collect(),
            (0..100)
                .map(|i| remote_file(&format!("file-{i:04}.rs"), true))
                .collect(),
        );
        snapshot.next_file_cursor = Some("page-2".into());
        finish_load(&mut state, snapshot);
        state
    }

    fn answer(state: &mut State, files: Vec<crate::github::PullRequestFile>, viewer: &str) {
        answer_next(state, files, viewer, None);
    }

    fn answer_next(
        state: &mut State,
        files: Vec<crate::github::PullRequestFile>,
        viewer: &str,
        next_cursor: Option<String>,
    ) {
        answer_at(state, "page-2", files, viewer, next_cursor);
    }

    fn answer_at(
        state: &mut State,
        cursor: &str,
        files: Vec<crate::github::PullRequestFile>,
        viewer: &str,
        next_cursor: Option<String>,
    ) {
        let context = state.context.as_ref().unwrap();
        let page = PullRequestFilePage {
            files,
            next_cursor,
            viewer: viewer.into(),
            pull_request_id: context.pull_request_id.clone(),
            head_oid: context.head_oid.clone(),
            base_oid: context.base_oid.clone(),
        };
        drop(state.update(Action::FilePage(PageAction::Loaded {
            generation: state.generation,
            load: state.load_generation,
            cursor: cursor.into(),
            result: Ok(Arc::new(page)),
        })));
    }

    #[test]
    fn thousand_file_review_loads_only_demanded_viewed_pages() {
        let mut state = thousand_files();
        assert_eq!(state.files.len(), 1000);
        assert_eq!(
            state
                .files
                .iter()
                .filter(|file| file.sync == ViewedSync::Unknown)
                .count(),
            900
        );
        assert!(!state.pages.loading, "offscreen pages must remain lazy");
        assert!(
            state
                .take_effects()
                .iter()
                .all(|effect| !matches!(effect, Effect::OpenFile { .. }))
        );
        drop(state.update(Action::FilePage(PageAction::Viewport {
            offset: design::DENSE_ROW_HEIGHT * 105.0,
            height: 400.0,
        })));
        assert!(state.pages.loading);
        answer(&mut state, vec![remote_file("file-0105.rs", true)], "me");
        assert_eq!(state.files[105].sync, ViewedSync::Settled);
        assert!(state.files[105].viewed);
        assert_eq!(
            state.files[999].sync,
            ViewedSync::Unlisted,
            "absent state is not unviewed"
        );
    }

    #[test]
    fn later_pages_reject_changed_viewers_and_preserve_mutation_receipts() {
        let mut state = thousand_files();
        drop(state.update(Action::FilePage(PageAction::More)));
        answer(
            &mut state,
            vec![remote_file("file-0105.rs", true)],
            "someone-else",
        );
        assert!(state.pages.error.is_some());
        assert_eq!(state.files[105].sync, ViewedSync::Unknown);
        drop(state.update(Action::FilePage(PageAction::More)));
        state.files[0].viewed = false; // a completed concurrent mutation
        answer(
            &mut state,
            vec![
                remote_file("file-0000.rs", true),
                remote_file("file-0105.rs", true),
            ],
            "me",
        );
        assert!(!state.files[0].viewed);
        assert!(state.files[105].viewed);
    }

    #[test]
    fn unknown_marks_cannot_be_toggled_or_used_as_next_unviewed() {
        let mut state = thousand_files();
        let path = RepoPath::parse("file-0100.rs").unwrap();
        drop(state.update(Action::SelectFile(path.clone())));
        drop(state.update(Action::MarkViewedAndAdvance));
        assert_eq!(state.selected.as_ref(), Some(&path));
        assert_eq!(state.files[100].sync, ViewedSync::Unknown);
        state.selected = None;
        drop(state.update(Action::NextUnviewed));
        assert!(state.selected.is_none());
        assert!(state.pages.seek_unviewed);
        answer(&mut state, vec![remote_file("file-0100.rs", false)], "me");
        assert_eq!(state.selected.as_ref(), Some(&path));
    }

    /// Some paths GitHub never lists, so no page brings their marks.
    #[test]
    fn a_file_github_does_not_list_is_passed_over_and_says_so() {
        let (mut state, _) = state();
        drop(state.update(Action::Open(target(1))));
        let name = |i: usize| format!("src/file-{i:04}.rs");
        let path = |i: usize| RepoPath::parse(name(i)).unwrap();
        let mut snapshot = loaded(
            (0..103)
                .map(|i| entry(&name(i), ChangeKind::Modified))
                .collect(),
            (0..100).map(|i| remote_file(&name(i), true)).collect(),
        );
        snapshot.next_file_cursor = Some("page-2".into());
        finish_load(&mut state, snapshot.clone());
        drop(state.update(Action::NextUnviewed));
        assert!(state.pages.seek_unviewed);
        answer(
            &mut state,
            vec![
                remote_file(&name(101), false),
                remote_file(&name(102), true),
            ],
            "me",
        );
        assert_eq!(state.selected, Some(path(101)));

        let said = format!("{}.", viewed::UNLISTED);
        drop(state.update(Action::ToggleViewed(path(100))));
        assert_eq!(state.notice.as_ref(), Some(&said));
        assert!(!state.pages.hydrate_all);
        assert!(state.viewed.is_idle());
        drop(state.update(Action::SelectFile(path(100))));
        drop(state.update(Action::MarkViewedAndAdvance));
        assert_eq!(state.selected, Some(path(101)), "it goes on");
        assert_eq!(state.notice.as_ref(), Some(&said));

        finish_load(&mut state, snapshot);
        assert_eq!(state.files[100].sync, ViewedSync::Unlisted);
        let list = state.file_list(
            false,
            crate::repository_widget::CommentRoom::Shown,
            &crate::shortcut_hints::EditorChords::default(),
        );
        let texts = super::super::tests::element_texts(list);
        let caption = "GitHub doesn’t list 1 file, so it can’t be marked viewed";
        assert!(texts.iter().any(|text| text == caption), "{texts:?}");
        assert!(
            !texts.iter().any(|text| text.contains("not loaded")),
            "{texts:?}"
        );

        // The folder's mark is for the files GitHub has.
        drop(state.update(Action::SetDirectoryViewed {
            directory: RepoPath::parse("src").unwrap(),
            viewed: true,
        }));
        assert!(state.files[101].viewed);
        assert!(!state.files[100].viewed);
        assert_eq!(
            directory_tallies(&state.rows, &state.files)[0],
            Tally {
                viewed: 102,
                total: 103,
                unknown: 0,
                unlisted: 1,
            }
        );
        drop(state.update(Action::SelectFile(path(101))));
        drop(state.update(Action::MarkViewedAndAdvance));
        assert_eq!(
            state.notice.as_deref(),
            Some("Every file GitHub lists is viewed.")
        );
    }

    #[test]
    fn a_thousand_file_window_retains_ancestors_without_mounting_offscreen_rows() {
        let files: Vec<_> = (0..1000)
            .map(|i| ReviewFile {
                entry: entry(
                    &format!("src/group-{}/{i:04}.rs", i / 100),
                    ChangeKind::Modified,
                ),
                viewed: false,
                sync: ViewedSync::Unknown,
            })
            .collect();
        let rows = tree_rows(&files);
        let displayed: Vec<_> = (0..rows.len()).collect();
        let positions = window_rows(&rows, &displayed, 520.0 * design::DENSE_ROW_HEIGHT, 640.0);
        assert!(
            positions.len() < 60,
            "only visible rows and ancestors are mounted: {}",
            positions.len()
        );
        assert_eq!(positions[0], 0, "root ancestor remains sticky");
        assert!(positions.contains(&520));
        assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[test]
    fn refresh_preserves_the_viewport_and_fetches_its_unknown_marks() {
        let mut state = thousand_files();
        state.pages.offset = 700.0 * design::DENSE_ROW_HEIGHT;
        state.pages.height = 900.0;
        let mut snapshot = loaded(
            state.files.iter().map(|file| file.entry.clone()).collect(),
            (0..100)
                .map(|i| remote_file(&format!("file-{i:04}.rs"), true))
                .collect(),
        );
        snapshot.next_file_cursor = Some("page-2".into());
        finish_load(&mut state, snapshot);
        assert_eq!(state.pages.offset, 700.0 * design::DENSE_ROW_HEIGHT);
        assert_eq!(state.pages.height, 900.0);
        assert!(
            state.pages.loading,
            "refresh must hydrate the still-visible deep viewport"
        );
    }

    #[test]
    fn refresh_keeps_later_page_marks_and_cursor_for_same_authority() {
        let mut state = thousand_files();
        drop(state.update(Action::FilePage(PageAction::More)));
        answer(&mut state, vec![remote_file("file-0105.rs", true)], "me");
        let mut snapshot = loaded(
            state.files.iter().map(|file| file.entry.clone()).collect(),
            (0..100)
                .map(|i| remote_file(&format!("file-{i:04}.rs"), true))
                .collect(),
        );
        snapshot.next_file_cursor = Some("page-2".into());
        finish_load(&mut state, snapshot.clone());
        finish_load(&mut state, snapshot.clone());
        assert!(state.files[105].viewed);
        assert_eq!(state.files[105].sync, ViewedSync::Settled);
        assert!(state.pages.cursor.is_none());
        assert!(state.pages.seen.contains("page-2"));
        // The base branch moving on changes none of the files.
        snapshot.context.base_oid = "d".repeat(40);
        snapshot.range.base_tip = Oid::parse("d".repeat(40)).unwrap();
        finish_load(&mut state, snapshot.clone());
        assert!(state.files[105].viewed);
        assert_eq!(state.files[105].sync, ViewedSync::Settled);
        assert!(state.pages.cursor.is_none());
        snapshot.context.head_oid = "c".repeat(40);
        snapshot.range.head = Oid::parse(&snapshot.context.head_oid).unwrap();
        finish_load(&mut state, snapshot);
        assert_eq!(state.files[105].sync, ViewedSync::Unknown);
        assert!(
            state.pages.loading,
            "changed heads automatically hydrate later pages"
        );
        answer(&mut state, vec![remote_file("file-0105.rs", true)], "me");
        assert!(state.files[105].viewed);
        assert_eq!(state.files[105].sync, ViewedSync::Settled);
    }

    /// The base branch moving on changes neither the files nor their marks,
    /// unless the changes then start from another commit.
    #[tokio::test]
    async fn a_page_read_after_the_base_moved_on_is_taken() {
        use cosmic::iced::futures::StreamExt;

        for (start, taken) in [("c", true), ("e", false)] {
            let mut state = thousand_files();
            let context = state.context.clone().unwrap();
            let api = Arc::new(ScriptedApi::new());
            *api.merge_base.lock().unwrap() = Some(start.repeat(40));
            state.api = api.clone();
            for next_cursor in [Some("page-3".to_owned()), None] {
                *api.page.lock().unwrap() = Some(PullRequestFilePage {
                    files: vec![remote_file("file-0105.rs", true)],
                    next_cursor,
                    viewer: context.viewer.clone(),
                    pull_request_id: context.pull_request_id.clone(),
                    head_oid: context.head_oid.clone(),
                    base_oid: "d".repeat(40),
                });
                state.pages.error = None;
                let page = state.load_file_page(true);
                let mut answers = iced::runtime::task::into_stream(page).unwrap();
                while let Some(effect) = answers.next().await {
                    if let iced::runtime::Action::Output(answer) = effect {
                        drop(state.update_inner(answer));
                    }
                }
                assert_eq!(state.files[105].viewed, taken);
                assert_eq!(state.pages.error.is_none(), taken);
            }
            let asked = api
                .merge_base_calls
                .load(std::sync::atomic::Ordering::Relaxed);
            assert_eq!(asked, 1, "one move of the base is one question");
        }
    }

    #[test]
    fn a_file_github_does_not_list_counts_as_not_viewed() {
        let mut state = thousand_files();
        // As a mark that couldn't be confirmed leaves it.
        state.files[999].viewed = true;
        drop(state.update(Action::FilePage(PageAction::More)));
        answer(&mut state, vec![remote_file("file-0105.rs", true)], "me");
        assert_eq!(state.files[999].sync, ViewedSync::Unlisted);
        assert!(!state.files[999].viewed);
    }

    #[tokio::test]
    async fn refresh_revalidates_demanded_settled_marks_after_completed_pagination() {
        use crate::repository::{CommandSpec, ProcessExecutor, ProcessFailure, ProcessOutput};
        use cosmic::iced::futures::StreamExt;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        struct Remote {
            viewed: AtomicBool,
            later_reads: AtomicUsize,
        }
        impl ProcessExecutor for Remote {
            fn execute(
                &self,
                command: &CommandSpec,
                _: &CancellationToken,
            ) -> Result<ProcessOutput, ProcessFailure> {
                let later = command.arguments.iter().any(|arg| arg == "cursor=page-2");
                assert!(command.arguments.iter().any(|arg| {
                    arg.to_string_lossy().contains(if later {
                        "files(first:100,after:$cursor)"
                    } else {
                        "files(first:100)"
                    })
                }));
                if later {
                    self.later_reads.fetch_add(1, Ordering::Relaxed);
                }
                let files: Vec<_> = (if later { 100..105 } else { 0..100 })
                    .map(|i| {
                        serde_json::json!({
                            "path": format!("file-{i:04}.rs"),
                            "viewerViewedState": if i != 104 || self.viewed.load(Ordering::Relaxed) {
                                "VIEWED"
                            } else {
                                "UNVIEWED"
                            }
                        })
                    })
                    .collect();
                let body = serde_json::json!({"data": {
                    "viewer": {"login": "me"},
                    "repository": {"pullRequest": {
                        "id": "PR_1", "number": 1, "title": "Review", "state": "OPEN",
                        "headRefName": "feature", "headRefOid": "a".repeat(40),
                        "baseRefName": "main", "baseRefOid": "b".repeat(40),
                        "updatedAt": "2026-11-19T00:00:00Z",
                        "url": "https://viewed-refresh-test.invalid/o/r/pull/1",
                        "viewerDidAuthor": false,
                        "reviews": {"nodes": [], "pageInfo": {"hasNextPage": false}},
                        "files": {"nodes": files, "pageInfo": {
                            "hasNextPage": !later,
                            "endCursor": if later { None } else { Some("page-2") }
                        }}
                    }}
                }});
                Ok(ProcessOutput {
                    success: true,
                    exit_code: Some(0),
                    signal: None,
                    stdout: format!("HTTP/2.0 200 OK\r\n\r\n{body}").into_bytes(),
                    stderr: vec![],
                })
            }
        }

        async fn complete(state: &mut State, task: ActionTask) {
            let mut stream = iced::runtime::task::into_stream(task).unwrap();
            while let Some(action) = stream.next().await {
                if let iced::runtime::Action::Output(action) = action {
                    drop(state.update(action));
                }
            }
        }

        let remote = Arc::new(Remote {
            viewed: AtomicBool::new(true),
            later_reads: AtomicUsize::new(0),
        });
        let api = Arc::new(crate::github::GitHubService::new("gh", remote.clone()));
        let mut state = State::new(api, RepositoryService::system("git"));
        let mut target = target(1);
        target.repository =
            GitHubRepoKey::new("viewed-refresh-test.invalid", None, "o", "r").unwrap();
        drop(state.update(Action::Open(target)));
        let mut snapshot = loaded(
            (0..105)
                .map(|i| entry(&format!("file-{i:04}.rs"), ChangeKind::Modified))
                .collect(),
            (0..100)
                .map(|i| remote_file(&format!("file-{i:04}.rs"), true))
                .collect(),
        );
        snapshot.next_file_cursor = Some("page-2".into());
        finish_load(&mut state, snapshot);
        let task = state.update(Action::FilePage(PageAction::Viewport {
            offset: 102.0 * design::DENSE_ROW_HEIGHT,
            height: 2.0 * design::DENSE_ROW_HEIGHT,
        }));
        complete(&mut state, task).await;
        assert!(state.pages.cursor.is_none());
        assert!(state.files[104].viewed);
        assert_eq!(state.files[104].sync, ViewedSync::Settled);

        for (refresh, viewed) in [false, true].into_iter().enumerate() {
            state.selected = None;
            drop(state.update(Action::FilePage(PageAction::Viewport {
                offset: 0.0,
                height: 2.0 * design::DENSE_ROW_HEIGHT,
            })));
            remote.viewed.store(viewed, Ordering::Relaxed);
            let task = state.update(Action::Refresh);
            complete(&mut state, task).await;
            assert!(!state.refreshing);
            assert!(state.notice.is_none(), "refresh failed: {:?}", state.notice);
            assert_eq!(
                state.files[104].viewed, !viewed,
                "retain the old mark while loading"
            );
            assert_eq!(state.files[104].sync, ViewedSync::Settled);
            assert!(!state.pages.loading, "offscreen marks remain demand-driven");
            let task = state.update(Action::FilePage(PageAction::Viewport {
                offset: 102.0 * design::DENSE_ROW_HEIGHT,
                height: 2.0 * design::DENSE_ROW_HEIGHT,
            }));
            assert!(
                state.pages.loading,
                "returning to page two must revalidate viewed marks after Refresh"
            );
            complete(&mut state, task).await;
            assert_eq!(remote.later_reads.load(Ordering::Relaxed), refresh + 2);
            assert_eq!(state.files[104].viewed, viewed);
            assert_eq!(state.files[104].sync, ViewedSync::Settled);
            assert!(state.pages.cursor.is_none());
            drop(state.update(Action::NextUnviewed));
            assert_eq!(state.selected.is_some(), !viewed);
            if !viewed {
                assert_eq!(
                    state.selected,
                    Some(RepoPath::parse("file-0104.rs").unwrap())
                );
            }
        }
    }

    fn refresh_later_pages(state: &mut State) {
        let mut snapshot = loaded(
            state.files.iter().map(|file| file.entry.clone()).collect(),
            (0..100)
                .map(|i| remote_file(&format!("file-{i:04}.rs"), true))
                .collect(),
        );
        snapshot.next_file_cursor = Some("page-2".into());
        drop(state.update(Action::Refresh));
        finish_load(state, snapshot);
    }

    #[test]
    fn timed_reads_walk_the_pages_of_marks_that_hide_their_own_rows() {
        let mut state = thousand_files();
        let marks = |start: usize, unviewed: Option<usize>| {
            (start..start + 100)
                .map(|index| remote_file(&format!("file-{index:04}.rs"), Some(index) != unviewed))
                .collect()
        };
        drop(state.update(Action::FilePage(PageAction::More)));
        answer_at(
            &mut state,
            "page-2",
            marks(100, None),
            "me",
            Some("page-3".into()),
        );
        drop(state.update(Action::FilePage(PageAction::More)));
        answer_at(&mut state, "page-3", marks(200, None), "me", None);
        drop(state.update(Action::ToggleHideViewed));
        state.pages.offset = 0.0;
        state.pages.height = 2.0 * design::DENSE_ROW_HEIGHT;
        let visible = |state: &State, index| {
            state
                .displayed_file_rows(&directory_tallies(&state.rows, &state.files))
                .iter()
                .any(|&row| state.rows[row].file == Some(index))
        };
        assert!(!visible(&state, 105));
        assert!(!visible(&state, 205));

        let snapshot = Loaded {
            next_file_cursor: Some("page-2".into()),
            ..loaded(
                state.files.iter().map(|file| file.entry.clone()).collect(),
                (0..100)
                    .map(|i| remote_file(&format!("file-{i:04}.rs"), true))
                    .collect(),
            )
        };
        let timed_read = |state: &mut State| {
            let due = state.last_refresh.unwrap() + REVIEW_REFRESH_INTERVAL;
            let load = state.load_generation;
            drop(state.update(Action::RefreshIfDue(due)));
            assert_eq!(state.load_generation, load + 1, "the timed read starts");
            finish_load(state, snapshot.clone());
        };

        // Each timed read rereads one page of hidden marks, the next page of
        // the walk, so no single read bursts through every page.
        timed_read(&mut state);
        assert_eq!(state.pages.revalidating.as_deref(), Some("page-2"));
        assert!(
            !visible(&state, 105),
            "the row waits for the confirmed mark"
        );
        assert!(state.pages.cursor.is_none());
        answer_at(
            &mut state,
            "page-2",
            marks(100, Some(105)),
            "me",
            Some("page-3".into()),
        );
        assert!(visible(&state, 105));
        assert!(!visible(&state, 106));
        assert!(!state.pages.loading, "page three waits for the next read");
        assert!(!visible(&state, 205));

        let host = state.target.as_ref().unwrap().repository.authority();
        crate::github::polling::with_scope("hidden-review-mark-refresh-test", || {
            let due = state.last_refresh.unwrap() + REVIEW_REFRESH_INTERVAL;
            drop(state.update(Action::RefreshIfDue(due)));
            crate::github::polling::failed(
                &host,
                &crate::github::GitHubError::InvalidJson {
                    message: "temporary fixture failure".into(),
                    excerpt: Vec::new(),
                },
            );
            finish_load(&mut state, snapshot.clone());
            assert!(
                !state.pages.loading,
                "the hidden reread waits for shared admission"
            );
            crate::github::polling::succeeded(&host);
            let load = state.load_generation;
            let due = state.last_refresh.unwrap() + REVIEW_REFRESH_INTERVAL;
            drop(state.update(Action::RefreshIfDue(due)));
            assert_eq!(
                state.load_generation, load,
                "the pending hidden reread goes before another read"
            );
            assert_eq!(
                state.pages.revalidating.as_deref(),
                Some("page-2"),
                "the shown row's stale mark is confirmed first"
            );
        });
        answer_at(
            &mut state,
            "page-2",
            marks(100, Some(105)),
            "me",
            Some("page-3".into()),
        );
        assert_eq!(
            state.pages.revalidating.as_deref(),
            Some("page-3"),
            "then this read's page of hidden marks, the walk's next"
        );
        answer_at(&mut state, "page-3", marks(200, Some(205)), "me", None);
        assert!(visible(&state, 105));
        assert!(visible(&state, 205));
        assert!(!state.pages.loading);
        state.selected = None;
        drop(state.update(Action::NextUnviewed));
        assert_eq!(
            state.selected,
            Some(RepoPath::parse("file-0105.rs").unwrap())
        );

        // With every page walked, the next read starts the walk again rather
        // than leaving hidden marks unchecked.
        timed_read(&mut state);
        assert_eq!(state.pages.revalidating.as_deref(), Some("page-2"));
        answer_at(
            &mut state,
            "page-2",
            marks(100, Some(105)),
            "me",
            Some("page-3".into()),
        );
        assert_eq!(state.pages.revalidating.as_deref(), Some("page-3"));
        answer_at(&mut state, "page-3", marks(200, Some(205)), "me", None);
        assert!(!state.pages.loading, "one page of hidden marks per read");
    }

    #[test]
    fn forward_verification_reuses_the_page_for_other_hidden_marks() {
        let mut state = thousand_files();
        drop(state.update(Action::FilePage(PageAction::More)));
        answer(
            &mut state,
            vec![
                remote_file("file-0105.rs", false),
                remote_file("file-0106.rs", true),
            ],
            "me",
        );
        state.files[105].viewed = true;
        state.files[105].sync = ViewedSync::Unverified;
        state.pages.height = 0.0;
        drop(state.update(Action::ToggleHideViewed));
        refresh_later_pages(&mut state);
        assert!(state.pages.loading);
        assert_eq!(state.pages.cursor.as_deref(), Some("page-2"));
        assert!(
            state.pages.revalidating.is_none(),
            "forward demand owns the matching cursor"
        );
        answer(&mut state, vec![remote_file("file-0105.rs", false)], "me");
        assert_eq!(state.files[105].sync, ViewedSync::Settled);
        assert!(!state.files[105].viewed);
        assert!(
            state.pages.revalidate.is_empty(),
            "an omitted mark cannot demand a second read of the cursor"
        );
        assert!(!state.pages.loading);
    }

    #[test]
    fn refresh_rereads_only_the_page_of_a_demanded_later_mark() {
        let mut state = thousand_files();
        drop(state.update(Action::FilePage(PageAction::More)));
        answer_next(
            &mut state,
            vec![remote_file("file-0105.rs", true)],
            "me",
            Some("page-3".into()),
        );
        drop(state.update(Action::FilePage(PageAction::More)));
        answer_at(
            &mut state,
            "page-3",
            vec![remote_file("file-0205.rs", true)],
            "me",
            Some("page-4".into()),
        );
        assert_eq!(state.pages.cursor.as_deref(), Some("page-4"));
        refresh_later_pages(&mut state);
        assert!(!state.pages.loading);
        assert_eq!(state.pages.cursor.as_deref(), Some("page-4"));
        assert!(state.files[205].viewed);
        assert_eq!(state.files[205].sync, ViewedSync::Settled);

        drop(state.update(Action::SelectFile(RepoPath::parse("file-0205.rs").unwrap())));
        assert!(state.pages.loading);
        assert_eq!(state.pages.revalidating.as_deref(), Some("page-3"));
        assert_eq!(state.pages.cursor.as_deref(), Some("page-4"));
        answer_at(
            &mut state,
            "page-3",
            vec![remote_file("file-0205.rs", false)],
            "me",
            Some("page-4".into()),
        );
        assert!(!state.files[205].viewed);
        assert!(!state.pages.loading, "offscreen pages remain lazy");
        assert_eq!(state.pages.cursor.as_deref(), Some("page-4"));
        assert_eq!(state.files[105].sync, ViewedSync::Settled);
        assert!(
            state
                .pages
                .revalidate
                .contains_key(&RepoPath::parse("file-0105.rs").unwrap()),
            "page two waits until one of its marks is demanded"
        );

        drop(state.update(Action::FilePage(PageAction::More)));
        assert!(state.pages.loading);
        assert_eq!(
            state.pages.revalidating, None,
            "Load more continues past the pages already read"
        );
        answer_at(
            &mut state,
            "page-4",
            vec![remote_file("file-0305.rs", true)],
            "me",
            Some("page-5".into()),
        );
        assert_eq!(state.files[305].sync, ViewedSync::Settled);
        assert_eq!(state.pages.cursor.as_deref(), Some("page-5"));
    }

    #[test]
    fn a_failed_reread_waits_for_retry_and_then_settles_its_whole_page() {
        let mut state = thousand_files();
        drop(state.update(Action::FilePage(PageAction::More)));
        answer(
            &mut state,
            vec![
                remote_file("file-0105.rs", true),
                remote_file("file-0106.rs", true),
            ],
            "me",
        );
        assert!(state.pages.cursor.is_none());
        refresh_later_pages(&mut state);
        drop(state.update(Action::SelectFile(RepoPath::parse("file-0105.rs").unwrap())));
        assert_eq!(state.pages.revalidating.as_deref(), Some("page-2"));
        drop(state.update(Action::FilePage(PageAction::Loaded {
            generation: state.generation,
            load: state.load_generation,
            cursor: "page-2".into(),
            result: Err("network".into()),
        })));
        assert!(!state.pages.loading, "a failed reread waits for Retry");
        assert_eq!(state.pages.error.as_deref(), Some("network"));
        assert_eq!(state.pages.revalidate.len(), 2);

        drop(state.update(Action::FilePage(PageAction::More)));
        assert!(state.pages.error.is_none());
        assert_eq!(state.pages.revalidating.as_deref(), Some("page-2"));
        answer(&mut state, vec![remote_file("file-0105.rs", false)], "me");
        assert!(!state.files[105].viewed);
        assert!(
            state.pages.revalidate.is_empty(),
            "a reread settles marks its page no longer lists"
        );
        assert!(state.files[106].viewed);
        assert_eq!(state.files[106].sync, ViewedSync::Settled);
        drop(state.update(Action::SelectFile(RepoPath::parse("file-0106.rs").unwrap())));
        assert!(!state.pages.loading);
    }

    #[test]
    fn revalidation_never_overwrites_a_newer_local_mutation_or_its_receipt() {
        for outcome in [
            None,
            Some(ViewedOutcome::Applied),
            Some(ViewedOutcome::NotApplied("refused".into())),
            Some(ViewedOutcome::Unknown("lost receipt".into())),
        ] {
            let mut state = thousand_files();
            let path = RepoPath::parse("file-0105.rs").unwrap();
            drop(state.update(Action::FilePage(PageAction::More)));
            answer(
                &mut state,
                vec![
                    remote_file("file-0105.rs", true),
                    remote_file("file-0106.rs", true),
                ],
                "me",
            );
            refresh_later_pages(&mut state);
            drop(state.update(Action::SelectFile(path.clone())));
            assert!(state.pages.loading);
            assert!(state.pages.revalidate.contains_key(&path));
            drop(state.update(Action::ToggleViewed(path.clone())));
            assert!(!state.pages.revalidate.contains_key(&path));
            if let Some(outcome) = outcome {
                let answer = viewed_answer(&state, vec![(path.clone(), false, outcome)]);
                drop(state.update(answer));
            }
            let expected = (state.files[105].viewed, state.files[105].sync);
            answer(
                &mut state,
                vec![
                    remote_file("file-0105.rs", true),
                    remote_file("file-0106.rs", false),
                ],
                "me",
            );
            assert_eq!((state.files[105].viewed, state.files[105].sync), expected);
            assert!(
                !state.files[106].viewed,
                "the same page still revalidates its other marks"
            );
            assert!(state.pages.revalidate.is_empty());
        }
    }

    #[test]
    fn refresh_stays_lazy_after_full_hydration_finishes() {
        let mut state = thousand_files();
        drop(state.update(Action::SelectFile(RepoPath::parse("file-0105.rs").unwrap())));
        drop(state.update(Action::MarkViewedAndAdvance));
        assert!(state.pages.hydrate_all);
        answer(
            &mut state,
            (100..1000)
                .map(|i| remote_file(&format!("file-{i:04}.rs"), true))
                .collect(),
            "me",
        );
        assert!(state.pages.cursor.is_none());
        assert!(!state.pages.hydrate_all);
        drop(state.update(Action::SelectFile(RepoPath::parse("file-0000.rs").unwrap())));
        refresh_later_pages(&mut state);
        assert!(
            !state.pages.loading,
            "completed hydration must not make every refresh eager"
        );
        assert!(state.pages.cursor.is_none());
        assert!(state.files[105].viewed);
    }

    #[test]
    fn refresh_rechecks_uncertain_later_marks_after_completed_pagination() {
        for remote_viewed in [false, true] {
            let mut state = thousand_files();
            let path = RepoPath::parse("file-0105.rs").unwrap();
            drop(state.update(Action::FilePage(PageAction::More)));
            answer(&mut state, vec![remote_file("file-0105.rs", true)], "me");
            assert!(state.pages.cursor.is_none());
            let mut snapshot = loaded(
                state.files.iter().map(|file| file.entry.clone()).collect(),
                (0..100)
                    .map(|i| remote_file(&format!("file-{i:04}.rs"), true))
                    .collect(),
            );
            snapshot.next_file_cursor = Some("page-2".into());

            // An already-started refresh must not overwrite the newer lost
            // receipt, even though its optimistic value differs from GitHub.
            drop(state.update(Action::Refresh));
            drop(state.update(Action::ToggleViewed(path.clone())));
            let outcome = viewed_answer(
                &state,
                vec![(path, false, ViewedOutcome::Unknown("lost receipt".into()))],
            );
            drop(state.update(outcome));
            finish_load(&mut state, snapshot.clone());
            assert!(!state.files[105].viewed);
            assert_eq!(state.files[105].sync, ViewedSync::Unverified);
            assert!(state.pages.cursor.is_none());

            // The requested recovery read starts after the outcome. Reopen
            // its completed page without throwing away known earlier marks.
            drop(state.update(Action::Refresh));
            finish_load(&mut state, snapshot);
            assert!(!state.files[105].viewed);
            assert_eq!(state.files[105].sync, ViewedSync::Unknown);
            assert_eq!(state.files[0].sync, ViewedSync::Settled);
            assert!(state.files[0].viewed);
            assert_eq!(state.pages.cursor.as_deref(), Some("page-2"));
            assert!(state.pages.loading);
            answer(
                &mut state,
                vec![remote_file("file-0105.rs", remote_viewed)],
                "me",
            );
            assert_eq!(state.files[105].viewed, remote_viewed);
            assert_eq!(state.files[105].sync, ViewedSync::Settled);
            assert!(state.pages.cursor.is_none());
        }
    }

    #[test]
    fn hiding_viewed_directories_uses_the_same_clamped_window_for_loading() {
        let (mut state, _) = state();
        drop(state.update(Action::Open(target(1))));
        let names: Vec<_> = (0..101).map(|i| format!("group-{i:03}/file.rs")).collect();
        let mut snapshot = loaded(
            names
                .iter()
                .map(|path| entry(path, ChangeKind::Added))
                .collect(),
            names[..100]
                .iter()
                .map(|path| remote_file(path, true))
                .collect(),
        );
        snapshot.next_file_cursor = Some("page-2".into());
        finish_load(&mut state, snapshot);
        state.pages.offset = 5000.0;
        drop(state.update(Action::ToggleHideViewed));
        let displayed = state.displayed_file_rows(&directory_tallies(&state.rows, &state.files));
        assert_eq!(displayed.len(), 2);
        assert!(
            state.pages.loading,
            "the visible unknown file must be requested after the list shrinks"
        );
    }

    #[test]
    fn a_refresh_rejects_old_page_completion() {
        let mut state = thousand_files();
        drop(state.update(Action::FilePage(PageAction::More)));
        let old_load = state.load_generation;
        drop(state.update(Action::Refresh));
        drop(state.update(Action::FilePage(PageAction::Loaded {
            generation: state.generation,
            load: old_load,
            cursor: "page-2".into(),
            result: Err("stale failure".into()),
        })));
        assert!(state.pages.error.is_none());
    }

    fn fail_page(state: &mut State, cursor: &str, error: &str) {
        drop(state.update(Action::FilePage(PageAction::Loaded {
            generation: state.generation,
            load: state.load_generation,
            cursor: cursor.into(),
            result: Err(error.into()),
        })));
    }

    #[test]
    fn next_unviewed_and_mark_viewed_and_advance_retry_after_page_error() {
        let next_path = RepoPath::parse("file-0100.rs").unwrap();

        // NextUnviewed clears a prior page error and retries loading the next page.
        let mut review = thousand_files();
        drop(review.update(Action::FilePage(PageAction::More)));
        fail_page(&mut review, "page-2", "network");
        assert_eq!(review.pages.error.as_deref(), Some("network"));
        assert!(!review.pages.loading);
        drop(review.update(Action::NextUnviewed));
        assert!(review.pages.error.is_none());
        assert!(review.pages.seek_unviewed);
        assert!(review.pages.loading);
        answer(&mut review, vec![remote_file("file-0100.rs", false)], "me");
        assert_eq!(review.selected.as_ref(), Some(&next_path));

        // MarkViewedAndAdvance on an unknown file clears a prior page error and retries.
        let mut review = thousand_files();
        drop(review.update(Action::FilePage(PageAction::More)));
        fail_page(&mut review, "page-2", "network");
        drop(review.update(Action::SelectFile(next_path.clone())));
        assert_eq!(review.pages.error.as_deref(), Some("network"));
        assert!(!review.pages.loading);
        drop(review.update(Action::MarkViewedAndAdvance));
        assert!(review.pages.error.is_none());
        assert!(review.pages.hydrate_all);
        assert!(review.pages.loading);
        answer(&mut review, vec![remote_file("file-0100.rs", false)], "me");
        assert_eq!(review.files[100].sync, ViewedSync::Settled);
        assert!(!review.files[100].viewed);

        // MarkViewedAndAdvance on the last known unviewed file retries when advancing
        // into unknown marks.
        let (mut review, _) = state();
        drop(review.update(Action::Open(target(1))));
        let mut snapshot = loaded(
            (0..105)
                .map(|i| entry(&format!("file-{i:04}.rs"), ChangeKind::Modified))
                .collect(),
            (0..100)
                .map(|i| remote_file(&format!("file-{i:04}.rs"), i != 99))
                .collect(),
        );
        snapshot.next_file_cursor = Some("page-2".into());
        finish_load(&mut review, snapshot);
        drop(review.update(Action::FilePage(PageAction::More)));
        fail_page(&mut review, "page-2", "network");
        drop(review.update(Action::SelectFile(RepoPath::parse("file-0099.rs").unwrap())));
        assert_eq!(review.pages.error.as_deref(), Some("network"));
        assert!(!review.pages.loading);
        drop(review.update(Action::MarkViewedAndAdvance));
        assert!(review.files[99].viewed);
        assert!(review.pages.error.is_none());
        assert!(review.pages.seek_unviewed);
        assert!(review.pages.loading);
        answer(&mut review, vec![remote_file("file-0100.rs", false)], "me");
        assert_eq!(review.selected.as_ref(), Some(&next_path));

        // ReviewChanges from the description also clears a prior page error and retries.
        let mut review = thousand_files();
        drop(review.update(Action::FilePage(PageAction::More)));
        fail_page(&mut review, "page-2", "network");
        assert_eq!(review.pages.error.as_deref(), Some("network"));
        assert!(!review.pages.loading);
        drop(review.update(Action::ReviewChanges(1)));
        assert!(review.pages.error.is_none());
        assert!(review.pages.seek_unviewed);
        assert!(review.pages.loading);
        answer(&mut review, vec![remote_file("file-0100.rs", false)], "me");
        assert_eq!(review.selected.as_ref(), Some(&next_path));
    }

    #[test]
    fn unchanged_refresh_preserves_later_page_github_only_files_and_revalidates_them() {
        let (mut state, _) = state();
        drop(state.update(Action::Open(target(1))));
        let mut snapshot = loaded(
            (0..100)
                .map(|i| entry(&format!("file-{i:04}.rs"), ChangeKind::Modified))
                .collect(),
            (0..100)
                .map(|i| remote_file(&format!("file-{i:04}.rs"), true))
                .collect(),
        );
        snapshot.next_file_cursor = Some("page-2".into());
        finish_load(&mut state, snapshot.clone());
        assert_eq!(state.files.len(), 100);

        let gh_viewed = |viewed: bool| crate::github::PullRequestFile {
            path: "github-only-0100.rs".into(),
            additions: 12,
            deletions: 3,
            change_type: Some(crate::github::RemoteValue("ADDED".into())),
            viewer_viewed_state: if viewed {
                FileViewedState::Viewed
            } else {
                FileViewedState::Unviewed
            },
        };
        let gh_unviewed = |viewed: bool| crate::github::PullRequestFile {
            path: "github-only-0101.rs".into(),
            additions: 5,
            deletions: 1,
            change_type: Some(crate::github::RemoteValue("MODIFIED".into())),
            viewer_viewed_state: if viewed {
                FileViewedState::Viewed
            } else {
                FileViewedState::Unviewed
            },
        };

        drop(state.update(Action::FilePage(PageAction::More)));
        answer(&mut state, vec![gh_viewed(true), gh_unviewed(false)], "me");
        assert_eq!(state.files.len(), 102);
        assert!(state.pages.cursor.is_none());

        let viewed_path = RepoPath::parse("github-only-0100.rs").unwrap();
        let unviewed_path = RepoPath::parse("github-only-0101.rs").unwrap();
        drop(state.update(Action::SelectFile(unviewed_path.clone())));
        drop(state.take_effects());

        // A 30-second unchanged-revision refresh carries only page 1; it must
        // keep page-2+ GitHub-only files, their diff metadata, selection, and
        // viewed baselines, and revalidate them on demand.
        let due = state.last_refresh.unwrap() + REVIEW_REFRESH_INTERVAL;
        let load = state.load_generation;
        drop(state.update(Action::RefreshIfDue(due)));
        assert_eq!(state.load_generation, load + 1);
        finish_load(&mut state, snapshot.clone());

        assert_eq!(state.files.len(), 102);
        assert_eq!(state.selected.as_ref(), Some(&unviewed_path));
        assert!(
            !state.take_effects().contains(&Effect::CloseFile),
            "unchanged refresh must not close an open page-2+ GitHub-only file"
        );
        let retained_viewed = &state.files[state.file_index(&viewed_path).unwrap()];
        assert_eq!(retained_viewed.entry.kind, ChangeKind::Added);
        assert_eq!(retained_viewed.entry.added_lines, Some(12));
        assert_eq!(retained_viewed.entry.removed_lines, Some(3));
        assert!(retained_viewed.viewed);
        assert_eq!(retained_viewed.sync, ViewedSync::Settled);
        let retained_unviewed = &state.files[state.file_index(&unviewed_path).unwrap()];
        assert_eq!(retained_unviewed.entry.kind, ChangeKind::Modified);
        assert_eq!(retained_unviewed.entry.added_lines, Some(5));
        assert_eq!(retained_unviewed.entry.removed_lines, Some(1));
        assert!(!retained_unviewed.viewed);
        assert_eq!(retained_unviewed.sync, ViewedSync::Settled);
        assert!(
            state
                .seen
                .of_viewer("me")
                .iter()
                .any(|at| at.paths.contains(&viewed_path)),
            "viewed baseline for a retained GitHub-only file must not be pruned"
        );
        assert!(state.pages.cursor.is_none());
        assert!(state.pages.loading);
        assert_eq!(state.pages.revalidating.as_deref(), Some("page-2"));

        // Revalidating page 2 updates marks in place without duplicating rows.
        answer(&mut state, vec![gh_viewed(false), gh_unviewed(true)], "me");
        assert_eq!(state.files.len(), 102);
        assert!(!state.files[state.file_index(&viewed_path).unwrap()].viewed);
        assert!(state.files[state.file_index(&unviewed_path).unwrap()].viewed);
        assert!(state.pages.revalidate.is_empty());

        // An unverified mark on a page-2+ GitHub-only file survives an
        // unchanged refresh and reopens pagination to reconcile it.
        drop(state.update(Action::ToggleViewed(unviewed_path.clone())));
        let outcome = viewed_answer(
            &state,
            vec![(
                unviewed_path.clone(),
                false,
                ViewedOutcome::Unknown("lost receipt".into()),
            )],
        );
        drop(state.update(outcome));
        assert_eq!(
            state.files[state.file_index(&unviewed_path).unwrap()].sync,
            ViewedSync::Unverified
        );
        drop(state.update(Action::Refresh));
        finish_load(&mut state, snapshot.clone());
        assert_eq!(state.files.len(), 102);
        assert_eq!(
            state.files[state.file_index(&unviewed_path).unwrap()].sync,
            ViewedSync::Unknown
        );
        assert!(!state.files[state.file_index(&unviewed_path).unwrap()].viewed);
        assert_eq!(state.pages.cursor.as_deref(), Some("page-2"));
        assert!(state.pages.loading);
        answer(&mut state, vec![gh_viewed(false), gh_unviewed(true)], "me");
        assert_eq!(state.files.len(), 102);
        assert!(state.files[state.file_index(&unviewed_path).unwrap()].viewed);
        assert_eq!(
            state.files[state.file_index(&unviewed_path).unwrap()].sync,
            ViewedSync::Settled
        );

        // A new head resets pagination and does not carry over old GitHub-only files.
        snapshot.context.head_oid = "d".repeat(40);
        snapshot.range.head = Oid::parse(&snapshot.context.head_oid).unwrap();
        finish_load(&mut state, snapshot);
        assert_eq!(state.files.len(), 100);
        assert!(state.file_index(&viewed_path).is_none());
        assert!(state.file_index(&unviewed_path).is_none());
        assert!(state.pages.loading);
    }
}

pub(super) const OVERSCAN: usize = 8;
const REBUILD_MARGIN: usize = OVERSCAN / 2;

fn window_range(count: usize, offset: f32, height: f32) -> std::ops::Range<usize> {
    let offset = offset.clamp(
        0.0,
        (count as f32 * design::DENSE_ROW_HEIGHT - height).max(0.0),
    );
    let first = ((offset / design::DENSE_ROW_HEIGHT).floor() as usize)
        .min(count)
        .saturating_sub(OVERSCAN);
    let end = (first + (height.max(0.0) / design::DENSE_ROW_HEIGHT).ceil() as usize + OVERSCAN * 2)
        .min(count);
    first..end
}

/// Whether scrolling to `offset` in a viewport `height` tall requires
/// rebuilding the row window or demanding viewed-state pages, compared to the
/// `(known, known_height)` the window was last built for.
pub(super) fn rebuilds(
    (offset, height): (f32, f32),
    (known, known_height): (f32, f32),
    count: usize,
) -> bool {
    if (height - known_height).abs() > 0.5 {
        return true;
    }
    let max_scroll = (count as f32 * design::DENSE_ROW_HEIGHT - height).max(0.0);
    // When the displayed list shrinks while scrolled deep, the scrollable
    // clamps to `max_scroll` (often `0.0`). Sync `known` down so a later
    // expansion does not build rows for the old deep offset over a `0.0`
    // scrollable and leave the viewport blank.
    if known > max_scroll + 0.5 && (offset - known).abs() > 0.5 {
        return true;
    }
    let built = window_range(count, known, height);
    let clamped = offset.clamp(0.0, max_scroll);
    let visible_first = ((clamped / design::DENSE_ROW_HEIGHT).floor() as usize).min(count);
    let visible_end =
        (((clamped + height.max(0.0)) / design::DENSE_ROW_HEIGHT).ceil() as usize).min(count);
    let need_first = visible_first.saturating_sub(REBUILD_MARGIN);
    let need_end = (visible_end + REBUILD_MARGIN).min(count);
    need_first < built.start || need_end > built.end
}

/// Keep the viewport, overscan, and its open folder ancestors. Gaps become
/// spacers in the same tree, preserving scroll extent and sticky headers.
pub(super) fn window_rows(
    rows: &[Row],
    displayed: &[usize],
    offset: f32,
    height: f32,
) -> Vec<usize> {
    let std::ops::Range { start: first, end } = window_range(displayed.len(), offset, height);
    let mut ancestors: Vec<usize> = Vec::new();
    for position in 0..first {
        let row = &rows[displayed[position]];
        while ancestors
            .last()
            .is_some_and(|parent| rows[displayed[*parent]].depth >= row.depth)
        {
            ancestors.pop();
        }
        if row.file.is_none() {
            ancestors.push(position);
        }
    }
    if let Some(index) = displayed.get(first) {
        while ancestors
            .last()
            .is_some_and(|parent| rows[displayed[*parent]].depth >= rows[*index].depth)
        {
            ancestors.pop();
        }
    }
    ancestors.extend(first..end);
    ancestors
}

/// Reveal against the actual laid-out viewport, including before the first
/// wheel event and after a resize. The result updates the virtual row window.
pub(super) fn reveal_row(id: widget::Id, position: usize, depth: usize) -> iced::Task<PageAction> {
    use iced::advanced::widget::{Operation, operation};
    struct Reveal {
        id: widget::Id,
        position: usize,
        depth: usize,
        viewport: Option<(f32, f32)>,
    }
    impl Operation<PageAction> for Reveal {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation<PageAction>)) {
            visit(self);
        }
        fn scrollable(
            &mut self,
            id: Option<&widget::Id>,
            bounds: iced::Rectangle,
            content: iced::Rectangle,
            translation: iced::Vector,
            state: &mut dyn operation::Scrollable,
        ) {
            if id != Some(&self.id) {
                return;
            }
            let padding = space::XS;
            let offset = reveal_offset(
                self.position,
                self.depth,
                padding,
                translation.y,
                bounds.height,
                content.height,
            );
            state.scroll_to(operation::scrollable::AbsoluteOffset {
                x: None,
                y: Some(offset),
            });
            self.viewport = Some((offset, bounds.height));
        }
        fn finish(&self) -> operation::Outcome<PageAction> {
            self.viewport
                .map_or(operation::Outcome::None, |(offset, height)| {
                    operation::Outcome::Some(PageAction::Viewport { offset, height })
                })
        }
    }
    iced::advanced::widget::operate(Reveal {
        id,
        position,
        depth,
        viewport: None,
    })
}

pub(super) fn reveal_offset(
    position: usize,
    depth: usize,
    padding: f32,
    current: f32,
    height: f32,
    content: f32,
) -> f32 {
    let row = design::DENSE_ROW_HEIGHT;
    let top = padding + position as f32 * row;
    // At very small heights a complete ancestor stack cannot fit. Still reveal
    // as much of the selected row as the viewport permits.
    let headers = (depth as f32 * row).min((height - row).max(0.0));
    let next = if top < current + headers {
        top - headers
    } else if top + row > current + height {
        top + row - height
    } else {
        current
    };
    next.clamp(0.0, (content - height).max(0.0))
}

#[cfg(test)]
mod reveal_tests {
    use super::*;
    #[test]
    fn keyboard_reveal_uses_initial_short_viewport_and_all_sticky_ancestors() {
        let row = design::DENSE_ROW_HEIGHT;
        let forward = reveal_offset(150, 3, 2.0, 0.0, 120.0, 1000.0 * row);
        assert_eq!(forward, 2.0 + 151.0 * row - 120.0);
        let backward = reveal_offset(10, 3, 2.0, 900.0, 600.0, 1000.0 * row);
        assert_eq!(backward, 2.0 + 7.0 * row);
        assert_eq!(
            reveal_offset(10, 3, 2.0, backward, 600.0, 1000.0 * row),
            backward
        );
    }

    #[test]
    fn file_page_scroll_report_cuts_messages_and_prefetches_before_unknown_rows() {
        use super::super::test_support::{entry, finish_load, loaded, remote_file, state, target};
        use crate::repository::ChangeKind;
        use cosmic::iced::{
            Event, Point, Rectangle, Size,
            advanced::{Layout, Shell, clipboard, layout, widget::Tree},
            mouse,
        };

        let row = design::DENSE_ROW_HEIGHT;
        let view = 10.0 * row;
        let count = 1_000;
        // Within OVERSCAN / 2 of the built edge stays silent; crossing it rebuilds.
        assert!(!rebuilds((0.0, view), (0.0, view), count));
        assert!(!rebuilds((12.0 * row, view), (0.0, view), count));
        assert!(rebuilds((12.0 * row + 1.0, view), (0.0, view), count));
        assert!(rebuilds((0.0, view - 1.0), (0.0, view), count));
        let end = count as f32 * row - view;
        assert!(!rebuilds((end + 200.0, view), (end, view), count));

        // Drive the real file_scrollable widget pixel-by-pixel past the 100-file
        // first page boundary and verify both ~90%+ message reduction and timely
        // prefetching before unknown rows enter view.
        let (mut state, _) = state();
        drop(state.update(Action::Open(target(1))));
        let mut snapshot = loaded(
            (0..300)
                .map(|i| entry(&format!("file-{i:04}.rs"), ChangeKind::Modified))
                .collect(),
            (0..100)
                .map(|i| remote_file(&format!("file-{i:04}.rs"), true))
                .collect(),
        );
        snapshot.next_file_cursor = Some("page-2".into());
        finish_load(&mut state, snapshot);

        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let bounds = Rectangle::new(Point::ORIGIN, Size::new(320.0, view));
        let mut shown = Tree::new(state.file_scrollable(false, view, None).as_widget());
        let mut kept = Tree::new(state.file_scrollable(false, view, None).as_widget());
        let frame = |state: &State, tree: &mut Tree, event: &Event| {
            let mut element = state.file_scrollable(false, view, None);
            tree.diff(element.as_widget_mut());
            let node = element.as_widget_mut().layout(
                tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, bounds.size()),
            );
            let mut published = Vec::new();
            element.as_widget_mut().update(
                tree,
                event,
                Layout::new(&node),
                mouse::Cursor::Available(bounds.center()),
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut published),
                &bounds,
            );
            published
        };

        let redraw = Event::Window(cosmic::iced::window::Event::RedrawRequested(
            cosmic::iced::time::Instant::now(),
        ));
        let initial = frame(&state, &mut shown, &redraw);
        assert_eq!(
            initial.len(),
            1,
            "first drawn frame syncs actual height once"
        );
        for action in initial {
            drop(state.update(action));
        }
        assert_eq!(state.pages.height, view);
        assert!(frame(&state, &mut kept, &redraw).is_empty());

        let wheel = Event::Mouse(mouse::Event::WheelScrolled {
            delta: mouse::ScrollDelta::Pixels { x: 0.0, y: -4.0 },
        });
        let total_steps = ((95.0 * row) / 4.0) as usize;
        let mut viewport_reports = 0usize;
        let mut first_load_offset = None;
        for _ in 0..total_steps {
            for action in frame(&state, &mut shown, &wheel) {
                if matches!(action, Action::FilePage(PageAction::Viewport { .. })) {
                    viewport_reports += 1;
                }
                drop(state.update(action));
            }
            if state.pages.loading && first_load_offset.is_none() {
                first_load_offset = Some(state.pages.scroll_seen.get().unwrap_or(0.0));
            }
        }
        assert!(
            viewport_reports * 10 <= total_steps,
            "expected >=90% reduction: {viewport_reports} reports over {total_steps} scroll steps"
        );
        assert!(
            viewport_reports >= 10,
            "window kept advancing: {viewport_reports}"
        );
        let triggered_at = first_load_offset.expect("page-2 must load while approaching row 100");
        // Row 100 starts at 100 * row; bottom of viewport is triggered_at + view.
        // Prefetch must start before row 100 enters the visible viewport.
        assert!(
            triggered_at + view <= 100.0 * row,
            "page load triggered too late: offset={triggered_at}, view={view}, row100={}",
            100.0 * row
        );

        // Kept undrawn copy redrawing must not clobber live scroll_seen (#8003).
        let live = state.pages.scroll_seen.get();
        assert!(frame(&state, &mut kept, &redraw).is_empty());
        assert_eq!(state.pages.scroll_seen.get(), live);
    }

    #[test]
    fn shrinking_then_expanding_file_list_keeps_row_zero_rendered_at_top() {
        use super::super::test_support::{entry, finish_load, loaded, remote_file, state, target};
        use crate::repository::ChangeKind;
        use cosmic::iced::{
            Event, Point, Rectangle, Size,
            advanced::{Layout, Shell, clipboard, layout, widget::Tree},
            mouse,
        };

        let row = design::DENSE_ROW_HEIGHT;
        let view = 10.0 * row;
        // Stale deep `known` after shrinking to 5 rows must trigger a rebuild/sync
        // when the scrollable clamped to 0.0.
        assert!(rebuilds((0.0, view), (200.0 * row, view), 5));

        let (mut state, _) = state();
        drop(state.update(Action::Open(target(1))));
        // 15 unviewed rows (rows 0..15) so when hide_viewed shrinks the list from
        // 300 to 15 rows (max_scroll = 5 * row > 0), wheeling up moves iced's
        // Scrollable to 0.0.
        let snapshot = loaded(
            (0..300)
                .map(|i| entry(&format!("file-{i:04}.rs"), ChangeKind::Modified))
                .collect(),
            (0..300)
                .map(|i| remote_file(&format!("file-{i:04}.rs"), i >= 15))
                .collect(),
        );
        finish_load(&mut state, snapshot);

        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let bounds = Rectangle::new(Point::ORIGIN, Size::new(320.0, view));
        let mut tree = Tree::new(state.file_scrollable(false, view, None).as_widget());
        let frame = |state: &State, tree: &mut Tree, event: &Event| {
            let mut element = state.file_scrollable(false, view, None);
            tree.diff(element.as_widget_mut());
            let node = element.as_widget_mut().layout(
                tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, bounds.size()),
            );
            let mut published = Vec::new();
            element.as_widget_mut().update(
                tree,
                event,
                Layout::new(&node),
                mouse::Cursor::Available(bounds.center()),
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut published),
                &bounds,
            );
            published
        };

        let redraw = Event::Window(cosmic::iced::window::Event::RedrawRequested(
            cosmic::iced::time::Instant::now(),
        ));
        for action in frame(&state, &mut tree, &redraw) {
            drop(state.update(action));
        }

        // Scroll deep down to row ~200.
        let wheel = Event::Mouse(mouse::Event::WheelScrolled {
            delta: mouse::ScrollDelta::Pixels {
                x: 0.0,
                y: -(10.0 * row),
            },
        });
        for _ in 0..20 {
            for action in frame(&state, &mut tree, &wheel) {
                drop(state.update(action));
            }
        }
        assert!(
            state.pages.offset >= 180.0 * row,
            "expected deep offset, got {}",
            state.pages.offset
        );

        // Shrink displayed list to 15 unviewed rows -> max_scroll = 5 * row.
        drop(state.update(Action::ToggleHideViewed));
        for action in frame(&state, &mut tree, &redraw) {
            drop(state.update(action));
        }
        assert!(
            state.pages.offset <= 5.0 * row + 1.0,
            "shrinking must clamp pages.offset to max_scroll, got {}",
            state.pages.offset
        );

        // Case A: User wheels up to 0.0 while shrunken, then re-expands to 300 rows.
        // The viewport is at 0.0 and must render row 0 rather than staying blank at row 200.
        let wheel_up = Event::Mouse(mouse::Event::WheelScrolled {
            delta: mouse::ScrollDelta::Pixels {
                x: 0.0,
                y: 10.0 * row,
            },
        });
        for action in frame(&state, &mut tree, &wheel_up) {
            drop(state.update(action));
        }
        drop(state.update(Action::ToggleHideViewed));
        for action in frame(&state, &mut tree, &redraw) {
            drop(state.update(action));
        }
        assert!(
            state.pages.offset <= 5.0 * row + 1.0,
            "re-expanding at top must not restore stale row-200 offset, got {}",
            state.pages.offset
        );
        let displayed = state.displayed_file_rows(&directory_tallies(&state.rows, &state.files));
        let window = window_rows(&state.rows, &displayed, state.pages.offset, view);
        assert_eq!(
            window.first().copied(),
            Some(0),
            "re-expanding after shrink at top must build rows starting at 0: {window:?}"
        );

        // Case B: Scroll deep to row ~200, shrink without scrolling, then
        // re-expand. iced's scrollable restores its absolute offset (~200 rows)
        // and ScrollReport must re-sync `state.pages.offset` so the rendered
        // window matches the visible rows instead of staying clamped.
        for _ in 0..20 {
            for action in frame(&state, &mut tree, &wheel) {
                drop(state.update(action));
            }
        }
        let deep = state.pages.offset;
        assert!(deep >= 180.0 * row, "expected deep offset, got {deep}");
        drop(state.update(Action::ToggleHideViewed));
        for action in frame(&state, &mut tree, &redraw) {
            drop(state.update(action));
        }
        assert!(state.pages.offset <= 5.0 * row + 1.0);
        drop(state.update(Action::ToggleHideViewed));
        for action in frame(&state, &mut tree, &redraw) {
            drop(state.update(action));
        }
        assert_eq!(state.pages.offset, deep);
        let window = window_rows(&state.rows, &displayed, state.pages.offset, view);
        let visible_row = (deep / row).floor() as usize;
        assert!(
            window.contains(&visible_row),
            "re-expanding with retained scrollable offset must render row {visible_row}: {window:?}"
        );
    }
}
