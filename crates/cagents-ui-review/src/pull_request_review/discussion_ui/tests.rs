use super::test_support::*;
use super::*;
use crate::github::{ActivityEntry, Happened, PullRequestActivity, ReviewDiffSide};
use crate::pull_request_review::test_support::{entry, loaded, target};

#[tokio::test]
async fn discussion_load_reports_the_redacted_github_error_detail() {
    use crate::process::ProcessOutput;
    use cosmic::iced::futures::StreamExt;

    let failure = ProcessOutput {
        exit_code: Some(1),
        signal: None,
        success: false,
        stdout: vec![],
        stderr:
            b"gh: Could not resolve host: api.github.com (gho_fixturecredential)\nextra detail\n"
                .to_vec(),
    }
    .require_success(Path::new("gh"))
    .unwrap_err();
    let api = ScriptedApi::new();
    *api.conversation_error.lock().unwrap() = Some(failure.into());
    let mut state = ready();
    state.api = Arc::new(api);
    let mut stream = iced::runtime::task::into_stream(state.load_discussion()).unwrap();
    let Some(iced::runtime::Action::Output(action)) = stream.next().await else {
        panic!("discussion load must produce an action");
    };
    drop(state.update_inner(action));

    assert_eq!(
        state.notice.as_deref(),
        Some(
            "Could not load review discussion. gh: Could not resolve host: api.github.com ([redacted])"
        ),
    );
}

/// GitHub says nothing changed since the discussion that couldn't be read, so
/// only what is owed brings it.
#[test]
fn a_discussion_that_was_not_read_is_read_with_the_next_refresh() {
    let mut state = ready();
    let refresh = |state: &mut State| {
        let mut next = loaded(vec![entry("file.rs", ChangeKind::Modified)], vec![]);
        next.discussion_stamp = Some("same".into());
        drop(state.update_inner(super::super::Action::Loaded {
            generation: state.generation,
            load: state.load_generation,
            result: Ok(Arc::new(next)),
        }));
        std::mem::take(&mut state.discussion.loading)
    };
    assert!(refresh(&mut state));
    read_discussion(&mut state, pending_comment());
    assert!(!refresh(&mut state), "nothing changed");

    state.force_conversation = true;
    assert!(refresh(&mut state));
    drop(state.update_discussion(Action::Loaded {
        generation: state.generation,
        load: state.load_generation,
        result: Err("The connection was lost.".into()),
    }));
    assert!(state.notice.is_some());
    assert!(refresh(&mut state), "it is owed");
    read_discussion(&mut state, pending_comment());
    assert!(!refresh(&mut state));

    // The account changed between the pull request's read and this one.
    read_discussion(
        &mut state,
        PullRequestConversation {
            viewer: Some("another".into()),
            ..pending_comment()
        },
    );
    assert!(refresh(&mut state), "it is another account's");
    read_discussion(&mut state, pending_comment());
    assert!(!refresh(&mut state));
}

/// A comment just added isn't among the pending ones until they are read
/// again, so a review waits for them rather than being refused.
#[test]
fn submitting_waits_for_the_pending_comments_to_be_read() {
    let says = |state: &State, text: &str| {
        crate::pull_request_review::tests::element_texts(state.review_popup_for_test())
            .iter()
            .any(|shown| shown == text)
    };
    const READING: &str = "Reading your pending comments…";
    let mut state = ready();
    drop(state.update_discussion(Action::ToggleReview));
    drop(state.update_discussion(Action::Event(ReviewEvent::Approve)));
    state.refreshing = true;
    assert!(
        !says(&state, READING),
        "an ordinary refresh holds nothing up"
    );
    state.refreshing = false;

    drop(state.update_discussion(Action::Begin(anchor())));
    write_draft(&mut state, "Rename this");
    drop(state.update_discussion(Action::Save));
    drop(state.update_discussion(Action::Finished {
        generation: state.generation,
        outcome: Outcome::Applied,
    }));
    assert!(state.refreshing);
    assert!(says(&state, READING));
    drop(state.update_discussion(Action::PrepareSubmit));
    assert!(state.discussion.confirmation.is_none());

    let mut next = loaded(vec![entry("file.rs", ChangeKind::Modified)], vec![]);
    next.context.pending = Some(crate::github::PendingReview {
        id: "REVIEW".into(),
        comment_count: 1,
        commit_oid: Some(next.context.head_oid.clone()),
    });
    drop(state.update_inner(super::super::Action::Loaded {
        generation: state.generation,
        load: state.load_generation,
        result: Ok(Arc::new(next)),
    }));
    assert!(state.discussion.loading);
    assert!(says(&state, READING));

    // One that can't be read says so where the review is submitted.
    drop(state.update_discussion(Action::Loaded {
        generation: state.generation,
        load: state.load_generation,
        result: Err("The connection was lost.".into()),
    }));
    state.notice = None;
    drop(state.update_discussion(Action::PrepareSubmit));
    assert!(state.discussion.submit_error.is_some());
    assert_eq!(state.notice, None);
    assert!(says(&state, READING), "it is read again");

    read_discussion(&mut state, pending_comment());
    assert!(!says(&state, READING));
    drop(state.update_discussion(Action::PrepareSubmit));
    assert!(state.discussion.confirmation.is_some());
}

fn anchor() -> Anchor {
    Anchor {
        path: "file.rs".into(),
        side: ReviewDiffSide::Right,
        start_line: 4,
        line: 7,
    }
}

#[test]
fn offline_cached_review_rejects_comment_actions_until_authority_refreshes() {
    use crate::pull_request_review::Action as ReviewAction;

    let (mut state, _) = crate::pull_request_review::test_support::state();
    drop(state.update(ReviewAction::Open(target(1))));
    state.cache_loading = true;
    drop(state.update(ReviewAction::Cached {
        generation: state.generation,
        result: Ok(Some(Arc::new(cache::fixture()))),
    }));
    drop(state.update(ReviewAction::Loaded {
        generation: state.generation,
        load: state.load_generation,
        result: Err("Offline".into()),
    }));
    let path = RepoPath::parse("src/main.rs").unwrap();
    drop(state.update(ReviewAction::SelectFile(path.clone())));
    assert_eq!(state.load, LoadState::Ready);
    assert_eq!(state.selected(), Some(&path));
    assert!(state.context.is_none());

    let anchor = Anchor {
        path: "src/main.rs".into(),
        ..anchor()
    };
    for action in [
        Action::Begin(anchor.clone()),
        Action::BeginFile("src/main.rs".into()),
        Action::Reply("thread".into()),
    ] {
        // Use the same fencing and update dispatch as the diff gutter.
        let action = state.review_action(action);
        drop(state.update(action));
        assert!(state.discussion.composer.is_none());
        assert!(!state.discussion.busy);
    }
    assert!(!state.can_mutate_discussion());

    crate::pull_request_review::test_support::finish_load(
        &mut state,
        loaded(vec![entry("src/main.rs", ChangeKind::Modified)], vec![]),
    );
    assert!(state.can_mutate_discussion());
    let action = state.review_action(Action::Begin(anchor));
    drop(state.update(action));
    assert!(state.discussion.composer.is_some());
}

#[test]
fn offline_cached_review_keeps_a_restored_draft_without_writing_it() {
    use crate::pull_request_review::Action as ReviewAction;

    let mut drafted = ready();
    drop(drafted.update_discussion(Action::Begin(anchor())));
    drafted.discussion.composer.as_mut().unwrap().content =
        text_editor::Content::with_text("Draft written before going offline");
    let drafts =
        serde_json::from_str(&serde_json::to_string(&drafted.local_drafts()).unwrap()).unwrap();

    let (mut state, _) = crate::pull_request_review::test_support::state();
    drop(state.update(ReviewAction::Open(target(1))));
    state.cache_loading = true;
    drop(state.update(ReviewAction::Cached {
        generation: state.generation,
        result: Ok(Some(Arc::new(cache::fixture()))),
    }));
    drop(state.update(ReviewAction::Loaded {
        generation: state.generation,
        load: state.load_generation,
        result: Err("Offline".into()),
    }));
    state.restore_drafts(drafts, None);
    assert!(state.context.is_none());
    assert!(!state.can_mutate_discussion());
    let dirty = state.cache_dirty;

    for action in [Action::Save, Action::SaveNow, Action::Reanchor] {
        let action = state.review_action(action);
        drop(state.update(action));
        let composer = state
            .discussion
            .composer
            .as_ref()
            .expect("the restored draft stays");
        assert_eq!(
            composer.content.text(),
            "Draft written before going offline"
        );
        assert_eq!(composer.destination, Destination::Line(anchor()));
        assert!(!state.discussion.busy, "no review write may start");
        assert_eq!(state.discussion.sent, None);
        assert_eq!(state.cache_dirty, dirty, "no draft rewrite is scheduled");
    }

    // Once GitHub verifies the review, the kept draft can be posted.
    crate::pull_request_review::test_support::finish_load(
        &mut state,
        loaded(vec![entry("file.rs", ChangeKind::Modified)], vec![]),
    );
    assert!(state.can_mutate_discussion());
    let action = state.review_action(Action::SaveNow);
    drop(state.update(action));
    assert!(state.discussion.busy, "the restored draft is posted");
    assert_eq!(state.discussion.sent, Some(cache::Sent::Composer));
}

#[test]
fn offline_cached_review_reveals_a_restored_file_draft_without_writing_it() {
    use crate::pull_request_review::Action as ReviewAction;

    let mut drafted = ready();
    drop(drafted.update_discussion(Action::BeginFile("file.rs".into())));
    drafted.discussion.composer.as_mut().unwrap().content =
        text_editor::Content::with_text("File note written before going offline");
    let drafts =
        serde_json::from_str(&serde_json::to_string(&drafted.local_drafts()).unwrap()).unwrap();

    let (mut state, _) = crate::pull_request_review::test_support::state();
    drop(state.update(ReviewAction::Open(target(1))));
    state.cache_loading = true;
    drop(state.update(ReviewAction::Cached {
        generation: state.generation,
        result: Ok(Some(Arc::new(cache::fixture()))),
    }));
    drop(state.update(ReviewAction::Loaded {
        generation: state.generation,
        load: state.load_generation,
        result: Err("Offline".into()),
    }));
    state.restore_drafts(drafts, None);
    drop(state.take_effects());
    assert!(!state.has_discussion_authority());
    assert!(state.drafting_file("file.rs"));

    // The file comment control stays live for its own draft offline, and
    // only for it.
    assert!(state.file_comment_enabled("file.rs", false));
    assert!(!state.file_comment_enabled("file.rs", true));
    assert!(!state.file_comment_enabled("src/main.rs", false));
    let action = state.review_action(Action::BeginFile("file.rs".into()));
    drop(state.update(action));
    assert_eq!(state.take_effects(), [Effect::RevealFileDiscussion]);
    let composer = state.discussion.composer.as_ref().expect("the draft stays");
    assert_eq!(
        composer.content.text(),
        "File note written before going offline"
    );
    assert_eq!(composer.destination, Destination::File("file.rs".into()));
    assert!(!state.discussion.busy, "revealing the draft posts nothing");
}

mod reanchor_receipt_tests {
    use super::*;
    use crate::pull_request_review::Action as ReviewAction;
    use cosmic::iced::futures::StreamExt;

    const BODY: &str = "Keep this saved line draft";

    pub(super) async fn outputs(task: ActionTask) -> Vec<ReviewAction> {
        outputs_within(Duration::from_secs(10), task).await
    }

    pub(super) async fn outputs_within(limit: Duration, task: ActionTask) -> Vec<ReviewAction> {
        let Some(mut stream) = iced::runtime::task::into_stream(task) else {
            return Vec::new();
        };
        tokio::time::timeout(limit, async move {
            let mut outputs = Vec::new();
            while let Some(effect) = stream.next().await {
                if let iced::runtime::Action::Output(action) = effect {
                    outputs.push(action);
                }
            }
            outputs
        })
        .await
        .expect("the owned Git/cache fixture must finish")
    }

    async fn finish_cache(state: &mut State, task: ActionTask) {
        let receipts = outputs(task).await;
        assert_eq!(receipts.len(), 1, "one real cache write must finish");
        for receipt in receipts {
            let ReviewAction::CacheSaved { result, .. } = &receipt else {
                panic!("expected the cache's actual receipt, got {receipt:?}");
            };
            assert!(result.is_ok(), "{result:?}");
            drop(state.update(receipt));
        }
        assert!(!state.drafts_need_save());
        assert!(state.restart_blocker().is_none());
    }

    fn git(root: &Path, arguments: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .args([
                "-c",
                "user.name=Review fixture",
                "-c",
                "user.email=review-fixture@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .arg("-C")
            .arg(root)
            .args(arguments)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "fixture git {arguments:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    async fn saved_draft() -> (tempfile::TempDir, State, Loaded, Loaded) {
        let directory = tempfile::tempdir().unwrap();
        git(directory.path(), &["init", "--quiet"]);
        let commit = |text: &str| {
            std::fs::write(directory.path().join("file.rs"), text).unwrap();
            git(directory.path(), &["add", "--", "file.rs"]);
            git(directory.path(), &["commit", "--quiet", "-m", "fixture"]);
            Oid::parse(git(directory.path(), &["rev-parse", "HEAD"])).unwrap()
        };
        let base = commit("base\n");
        let old_head = commit("a\nb\nc\nd\ne\nf\ng\nh\n");
        let new_head = commit("inserted\na\nb\nc\nd\ne\nf\ng\nh\n");
        let load = |head: Oid| {
            let mut load = loaded(vec![entry("file.rs", ChangeKind::Modified)], vec![]);
            load.context.head_oid = head.as_str().to_owned();
            load.context.base_oid = base.as_str().to_owned();
            load.pull_request.head_ref_oid = head.as_str().to_owned();
            load.pull_request.base_ref_oid = Some(base.as_str().to_owned());
            load.range.head = head;
            load.range.base_tip = base.clone();
            load.range.merge_base = base.clone();
            load
        };
        let old = load(old_head);
        let current = load(new_head);
        let mut state = ready();
        state.cache = Some(Arc::new(cache::JsonStore::new(
            directory.path().join("review-cache.json"),
        )));
        state.target = Some(ReviewTarget {
            worktree: directory.path().to_path_buf(),
            pull_request: Arc::new(old.pull_request.clone()),
            ..target(1)
        });
        state.adopt(&old);
        let save = state.update(ReviewAction::Discussion(Action::Begin(anchor())));
        finish_cache(&mut state, save).await;
        let save = state.update(ReviewAction::Discussion(Action::Composer(
            text_editor::Action::Edit(text_editor::Edit::Paste(Arc::new(BODY.into()))),
        )));
        finish_cache(&mut state, save).await;
        state.adopt(&current);
        // Finish the refresh's real cache write before starting the mapping.
        let save = state.update(ReviewAction::Discussion(Action::Preview));
        finish_cache(&mut state, save).await;
        (directory, state, old, current)
    }

    async fn mapped_receipt(task: ActionTask) -> ReviewAction {
        let mut receipts = outputs(task).await;
        assert_eq!(receipts.len(), 1, "one real mapping receipt expected");
        let receipt = receipts.pop().unwrap();
        assert!(matches!(
            receipt,
            ReviewAction::Discussion(Action::Reanchored { .. })
        ));
        receipt
    }

    #[tokio::test]
    async fn reanchor_receipts_after_close_do_not_dirty_an_empty_review_or_block_reopening() {
        for success_queued_before_close in [true, false] {
            let (_directory, mut state, old, _) = saved_draft().await;
            let original = state.target.clone().unwrap();
            let mapping = state.update(ReviewAction::Discussion(Action::Reanchor));
            let (queued, pending) = if success_queued_before_close {
                (Some(mapped_receipt(mapping).await), None)
            } else {
                (None, Some(mapping))
            };
            assert!(!state.discussion_is_busy());
            assert!(!state.drafts_need_save());
            let order = state.cache_order;
            let closed = state.update(ReviewAction::Close);
            assert!(outputs(closed).await.is_empty());
            assert!(state.target.is_none() && state.range.is_none());
            assert!(state.discussion.composer.is_none());

            let receipt = match queued {
                Some(receipt) => receipt,
                None => mapped_receipt(pending.unwrap()).await,
            };
            let ReviewAction::Discussion(Action::Reanchored { result, .. }) = &receipt else {
                unreachable!()
            };
            assert_eq!(result.is_ok(), success_queued_before_close, "{result:?}");
            let ignored = state.update(receipt);
            assert!(outputs(ignored).await.is_empty(), "no orphan cache save");
            assert!(state.target.is_none() && state.range.is_none());
            assert!(state.discussion.composer.is_none());
            assert!(!state.drafts_need_save());
            assert!(state.restart_blocker().is_none());
            assert_eq!(state.cache_order, order);

            let mut another = target(2);
            another.worktree = original.worktree.clone();
            drop(state.update(ReviewAction::Open(another)));
            assert_eq!(state.target.as_ref().unwrap().pull_request.number, 2);
            drop(state.update(ReviewAction::Close));
            drop(state.update(ReviewAction::Open(original)));
            let composer = state.discussion.composer.as_ref().unwrap();
            assert_eq!(composer.content.text(), BODY);
            assert_eq!(composer.destination, Destination::Line(anchor()));
            assert_eq!(composer.authority.context, old.context);
            assert_eq!(composer.range.as_ref(), Some(&old.range));
            assert!(state.restart_blocker().is_none());
        }
    }

    #[tokio::test]
    async fn current_reanchor_success_saves_its_change_but_failure_keeps_the_saved_draft() {
        let (_directory, mut state, old, current) = saved_draft().await;
        let mapping = state.update(ReviewAction::Discussion(Action::Reanchor));
        let receipt = mapped_receipt(mapping).await;
        let mut failed = receipt.clone();
        let ReviewAction::Discussion(Action::Reanchored { result, .. }) = &mut failed else {
            unreachable!()
        };
        *result = Err("The anchor is ambiguous; choose its new line.".into());
        let unchanged = state.update(failed);
        assert!(outputs(unchanged).await.is_empty());
        assert!(!state.drafts_need_save());
        assert!(state.restart_blocker().is_none());
        assert_eq!(
            state
                .discussion
                .composer
                .as_ref()
                .unwrap()
                .authority
                .context,
            old.context
        );
        assert!(state.notice.as_ref().unwrap().contains("ambiguous"));

        let save = state.update(receipt);
        assert!(state.drafts_need_save());
        assert!(
            state.restart_blocker().is_some(),
            "the changed draft must save"
        );
        let mut mapped = anchor();
        mapped.start_line += 1;
        mapped.line += 1;
        let composer = state.discussion.composer.as_ref().unwrap();
        assert_eq!(composer.destination, Destination::Line(mapped.clone()));
        assert_eq!(composer.authority.context, current.context);
        assert_eq!(composer.range.as_ref(), Some(&current.range));
        assert_eq!(composer.content.text(), BODY);
        finish_cache(&mut state, save).await;

        let target = state.target.clone().unwrap();
        let cache = state.cache.clone().unwrap();
        let mut reopened = State::new(
            Arc::new(ScriptedApi::new()),
            RepositoryService::system("git"),
        )
        .with_cache(Some(cache));
        let open = reopened.update(ReviewAction::Open(target));
        let mut receipts = outputs(open).await;
        assert_eq!(receipts.len(), 1);
        let receipt = receipts.pop().unwrap();
        assert!(matches!(
            &receipt,
            ReviewAction::Cached {
                result: Ok(Some(_)),
                ..
            }
        ));
        // The subsequent live GitHub refresh is outside this local-cache contract.
        drop(reopened.update(receipt));
        let composer = reopened.discussion.composer.as_ref().unwrap();
        assert_eq!(composer.content.text(), BODY);
        assert_eq!(composer.destination, Destination::Line(mapped));
        assert_eq!(composer.authority.context, current.context);
        assert_eq!(composer.range.as_ref(), Some(&current.range));
        assert!(reopened.restart_blocker().is_none());
    }
}

#[test]
fn a_fenced_reanchor_receipt_can_finish_while_an_unrelated_modal_is_open() {
    let mut state = ready();
    drop(state.update_discussion(Action::Begin(anchor())));
    let mut mapped = anchor();
    mapped.line = 12;
    mapped.start_line = 12;
    let callback = crate::pull_request_review::Action::Discussion(Action::Reanchored {
        generation: state.generation,
        composer_revision: state.discussion.composer_revision,
        context: Box::new(state.context.clone().unwrap()),
        result: Ok(mapped.clone()),
        away: false,
    });
    assert!(
        callback.allowed_while_modal(),
        "the shell must deliver this worker receipt beneath a modal"
    );
    drop(state.update(callback));
    assert_eq!(
        state.discussion.composer.as_ref().unwrap().destination,
        Destination::Line(mapped)
    );
}

#[test]
fn late_reanchor_cannot_retarget_a_replacement_reply() {
    let mut state = ready();
    drop(state.update_discussion(Action::Begin(anchor())));
    let composer_revision = state.discussion.composer_revision;
    let context = state.context.clone().unwrap();
    drop(state.update_discussion(Action::Cancel));
    drop(state.update_discussion(Action::Reply("other-thread".into())));
    state.discussion.composer.as_mut().unwrap().content =
        text_editor::Content::with_text("Reply body stays a reply");
    drop(state.update_discussion(Action::Reanchored {
        generation: state.generation,
        composer_revision,
        context: Box::new(context),
        result: Ok(anchor()),
        away: false,
    }));
    let composer = state.discussion.composer.as_ref().unwrap();
    assert_eq!(
        composer.destination,
        Destination::Reply("other-thread".into())
    );
    assert_eq!(composer.content.text(), "Reply body stays a reply");
}

#[test]
fn selecting_another_gutter_anchor_invalidates_an_inflight_mapping() {
    let mut state = ready();
    drop(state.update_discussion(Action::Begin(anchor())));
    let composer_revision = state.discussion.composer_revision;
    let context = state.context.clone().unwrap();
    let mut selected = anchor();
    selected.line = 12;
    selected.start_line = 12;
    drop(state.update_discussion(Action::Begin(selected.clone())));
    drop(state.update_discussion(Action::Reanchored {
        generation: state.generation,
        composer_revision,
        context: Box::new(context),
        result: Ok(anchor()),
        away: false,
    }));
    assert_eq!(
        state.discussion.composer.as_ref().unwrap().destination,
        Destination::Line(selected)
    );
}

#[test]
fn same_draft_mapping_preserves_text_typed_while_git_runs() {
    let mut state = ready();
    drop(state.update_discussion(Action::Begin(anchor())));
    let composer_revision = state.discussion.composer_revision;
    let context = state.context.clone().unwrap();
    drop(
        state.update_discussion(Action::Composer(text_editor::Action::Edit(
            text_editor::Edit::Insert('x'),
        ))),
    );
    let mut mapped = anchor();
    mapped.line = 9;
    mapped.start_line = 9;
    drop(state.update_discussion(Action::Reanchored {
        generation: state.generation,
        composer_revision,
        context: Box::new(context),
        result: Ok(mapped.clone()),
        away: false,
    }));
    let composer = state.discussion.composer.as_ref().unwrap();
    assert_eq!(composer.destination, Destination::Line(mapped));
    assert_eq!(composer.content.text().trim(), "x");
}

#[test]
fn cursor_and_selection_in_a_draft_do_not_dirty_the_review_cache() {
    let mut state = ready();
    drop(state.update_discussion(Action::Begin(anchor())));
    state.discussion.composer.as_mut().unwrap().content =
        text_editor::Content::with_text("Comment draft");
    state.discussion.summary = text_editor::Content::with_text("Review summary");
    state.cache_dirty = false;
    state.discussion.drafts_saved = true;

    for action in [
        text_editor::Action::Move(text_editor::Motion::Right),
        text_editor::Action::Select(text_editor::Motion::Left),
        text_editor::Action::SelectAll,
        text_editor::Action::Click(cosmic::iced::Point::ORIGIN),
    ] {
        drop(state.update_discussion(Action::Composer(action.clone())));
        assert!(!state.cache_dirty && !state.drafts_dirty);
        assert!(state.discussion.drafts_saved);

        drop(state.update_discussion(Action::Summary(action)));
        assert!(!state.cache_dirty && !state.drafts_dirty);
        assert!(state.discussion.drafts_saved);
    }
}

#[test]
fn an_edit_in_a_draft_dirties_the_review_cache() {
    let mut state = ready();
    drop(state.update_discussion(Action::Begin(anchor())));
    let typed = text_editor::Action::Edit(text_editor::Edit::Insert('x'));

    for action in [Action::Composer(typed.clone()), Action::Summary(typed)] {
        state.cache_dirty = false;
        state.drafts_dirty = false;
        state.discussion.drafts_saved = true;
        drop(state.update_discussion(action));
        assert!(state.drafts_dirty);
        assert!(!state.cache_dirty, "the review is as it was");
        assert!(!state.discussion.drafts_saved);
    }

    assert!(
        state
            .discussion
            .composer
            .as_ref()
            .unwrap()
            .content
            .text()
            .contains('x')
    );
    assert!(state.discussion.summary.text().contains('x'));
}

#[test]
fn successful_latest_cache_write_allows_saved_drafts_to_survive_restart() {
    let mut state = ready();
    // A store is present; this test drives its receipt without background I/O.
    let directory = tempfile::tempdir().unwrap();
    state.cache = Some(Arc::new(cache::JsonStore::new(
        directory.path().join("cache"),
    )));
    drop(state.update_discussion(Action::Begin(anchor())));
    state.discussion.composer.as_mut().unwrap().content =
        text_editor::Content::with_text("Saved draft");
    assert!(state.restart_blocker().is_some());
    state.cache_order = 4;
    drop(state.update_inner(super::super::Action::CacheSaved {
        generation: state.generation,
        order: 4,
        draft_version: None,
        result: Ok(true),
    }));
    assert!(state.restart_blocker().is_none());
}

#[test]
fn failed_or_conflicted_cache_write_keeps_the_local_draft_and_restart_fence() {
    let mut state = ready();
    let directory = tempfile::tempdir().unwrap();
    state.cache = Some(Arc::new(cache::JsonStore::new(
        directory.path().join("cache"),
    )));
    drop(state.update_discussion(Action::Begin(anchor())));
    state.discussion.composer.as_mut().unwrap().content =
        text_editor::Content::with_text("Unsaved text");
    state.cache_order = 4;
    drop(state.update_inner(super::super::Action::CacheSaved {
        generation: state.generation,
        order: 4,
        draft_version: Some("new-version".into()),
        result: Err("Draft changed in another window".into()),
    }));
    assert_eq!(
        state.discussion.composer.as_ref().unwrap().content.text(),
        "Unsaved text"
    );
    // Waiting wouldn't save it, and neither would another try here, so the
    // reason stays in view and a refused press points at it.
    let blocked = state.restart_blocker().unwrap();
    assert!(blocked.contains("The reason"), "{blocked}");
    assert!(blocked.contains("Retry saving draft"), "{blocked}");
    let said = |state: &State| {
        super::super::tests::element_texts(state.notice(false))
            .into_iter()
            .filter(|text| text.contains("review draft"))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        said(&state),
        ["Your review draft couldn't be saved. Draft changed in another window"]
    );
    assert!(
        super::super::tests::element_texts(state.notice(false))
            .iter()
            .any(|text| text == "Retry saving draft")
    );
    drop(state.update(super::super::Action::Open(target(2))));
    assert_eq!(state.refused(2), Some(blocked));
    assert_eq!(
        state.unsaved_draft_reason(),
        Some("Draft changed in another window")
    );
    assert_eq!(
        said(&state),
        [
            "Your review draft couldn't be saved, so this review has to stay open. \
             Draft changed in another window"
        ],
        "one row, not the refusal beside the reason"
    );
    drop(state.update_inner(super::super::Action::RetryCacheSave));
    assert!(said(&state).is_empty(), "while it is tried again");
    let blocked = state.restart_blocker().unwrap();
    assert!(blocked.contains("still being saved"), "{blocked}");
    assert!(state.cache_dirty);
    assert_eq!(state.unsaved_draft_reason(), None);
    assert!(!state.discussion.drafts_saved);

    // Refused meanwhile; the refusal goes once the draft is saved.
    drop(state.update(super::super::Action::Open(target(2))));
    assert_eq!(state.refused(2), Some(blocked));
    state.cache_order = 5;
    drop(state.update_inner(super::super::Action::CacheSaved {
        generation: state.generation,
        order: 5,
        draft_version: Some("newer-version".into()),
        result: Ok(true),
    }));
    assert_eq!(state.refused(2), None);
    assert!(said(&state).is_empty());
}

/// A draft that couldn't be saved holds the review and says so only while
/// there is one: discarded, it takes its reason and any refusal along, even
/// when its removal can't be saved either.
#[test]
fn discarding_an_unsaved_draft_takes_its_notice_along() {
    use super::super::Action as ReviewAction;
    let mut state = ready();
    let directory = tempfile::tempdir().unwrap();
    state.cache = Some(Arc::new(cache::JsonStore::new(
        directory.path().join("cache"),
    )));
    let failed = |state: &mut State| {
        drop(state.update(ReviewAction::CacheSaved {
            generation: state.generation,
            order: state.cache_order,
            draft_version: None,
            result: Err("No space left on device".into()),
        }));
    };
    let said = |state: &State| {
        super::super::tests::element_texts(state.notice(false))
            .into_iter()
            .filter(|text| text.contains("review draft"))
            .count()
    };
    drop(state.update(ReviewAction::Discussion(Action::Begin(anchor()))));
    failed(&mut state);
    drop(state.update(ReviewAction::Open(target(2))));
    assert!(state.refused(2).is_some());
    assert_eq!(said(&state), 1);

    let order = state.cache_order;
    drop(state.update(ReviewAction::Discussion(Action::Cancel)));
    assert_eq!(state.refused(2), None);
    assert_eq!(said(&state), 0);
    assert!(state.cache_order > order, "its removal is saved");
    assert!(state.restart_blocker().is_some(), "and waited for");

    drop(state.update(ReviewAction::Open(target(2))));
    assert!(state.refused(2).is_some());
    failed(&mut state);
    assert_eq!(state.refused(2), None);
    assert_eq!(said(&state), 0);
    assert_eq!(state.restart_blocker(), None);
    assert!(state.drafts_need_save(), "the next save tries again");

    // A new draft is held again until it is saved.
    drop(state.update(ReviewAction::Discussion(Action::Begin(anchor()))));
    failed(&mut state);
    assert_eq!(said(&state), 1);
    assert!(state.restart_blocker().is_some());
}

#[test]
fn local_draft_roundtrip_keeps_text_anchor_and_original_head() {
    let mut state = ready();
    drop(state.update_discussion(Action::Begin(anchor())));
    state.discussion.composer.as_mut().unwrap().content =
        text_editor::Content::with_text("Keep across restart");
    state.discussion.summary = text_editor::Content::with_text("Summary survives");
    let drafts =
        serde_json::from_str(&serde_json::to_string(&state.local_drafts()).unwrap()).unwrap();
    let mut restored = ready();
    restored.restore_drafts(drafts, None);
    let composer = restored.discussion.composer.as_ref().unwrap();
    assert_eq!(composer.content.text(), "Keep across restart");
    assert_eq!(composer.destination, Destination::Line(anchor()));
    assert_eq!(restored.discussion.summary.text(), "Summary survives");
    let mut next = loaded(vec![entry("file.rs", ChangeKind::Modified)], vec![]);
    next.context.head_oid = "c".repeat(40);
    restored.adopt(&next);
    assert_eq!(
        restored
            .discussion
            .composer
            .as_ref()
            .unwrap()
            .authority
            .context
            .head_oid,
        "a".repeat(40)
    );
    assert_eq!(
        restored
            .discussion
            .composer
            .as_ref()
            .unwrap()
            .content
            .text(),
        "Keep across restart"
    );
}

#[tokio::test]
async fn reanchored_file_draft_restores_its_new_authority_after_restart() {
    use cosmic::iced::futures::StreamExt;

    async fn save(state: &mut State) {
        let mut stream = iced::runtime::task::into_stream(state.persist_cache()).unwrap();
        let mut saved = false;
        while let Some(action) = stream.next().await {
            if let iced::runtime::Action::Output(action) = action {
                if let super::super::Action::CacheSaved { result, .. } = &action {
                    assert!(result.is_ok(), "{result:?}");
                    saved = true;
                }
                drop(state.update_inner(action));
            }
        }
        assert!(saved, "the cache write must finish before restarting");
    }

    let directory = tempfile::tempdir().unwrap();
    let cache_path = directory.path().join("cache");
    let mut state = ready();
    state.cache = Some(Arc::new(cache::JsonStore::new(cache_path.clone())));
    drop(state.update_discussion(Action::BeginFile("file.rs".into())));
    state.discussion.composer.as_mut().unwrap().content =
        text_editor::Content::with_text("Keep this file comment");
    save(&mut state).await;

    let mut current = loaded(vec![entry("file.rs", ChangeKind::Modified)], vec![]);
    current.context.head_oid = "d".repeat(40);
    current.pull_request.head_ref_oid = current.context.head_oid.clone();
    current.range.head = Oid::parse(current.context.head_oid.as_str()).unwrap();
    current.range.merge_base = Oid::parse("e".repeat(40)).unwrap();
    state.adopt(&current);
    drop(state.update_discussion(Action::Reanchor));
    // Re-anchoring must persist without another keystroke marking the draft dirty.
    save(&mut state).await;
    let target = state.target.clone().unwrap();
    let key = PullRequestKey::new(target.repository.clone(), target.pull_request.number).unwrap();
    drop(state);

    let reopened = cache::JsonStore::new(cache_path);
    let snapshot = cache::Store::load(&reopened, &key).unwrap().unwrap();
    let mut restored = State::new(
        Arc::new(ScriptedApi::new()),
        RepositoryService::system("git"),
    );
    restored.target = Some(target);
    restored.adopt_cache(snapshot);
    restored.adopt(&current);
    let composer = restored.discussion.composer.as_ref().unwrap();
    assert_eq!(composer.content.text(), "Keep this file comment");
    assert_eq!(composer.destination, Destination::File("file.rs".into()));
    assert_eq!(composer.authority.context, current.context);
    assert_eq!(composer.range.as_ref(), Some(&current.range));
    assert_eq!(
        composer.authority.merge_base.as_ref(),
        Some(&current.range.merge_base)
    );
    assert!(!restored.composer_stale(composer));
}

#[test]
fn unresolved_write_receipt_survives_recovery_and_still_fences_mutations() {
    let mut state = ready();
    state.discussion.unknown = Some("The write may have reached GitHub".into());
    let drafts =
        serde_json::from_str(&serde_json::to_string(&state.local_drafts()).unwrap()).unwrap();
    let mut restored = ready();
    restored.restore_drafts(drafts, None);
    assert_eq!(restored.discussion.unknown, state.discussion.unknown);
    assert!(!restored.can_mutate_discussion());
    assert!(restored.restart_blocker().is_some());
}

#[test]
fn empty_comment_submission_explains_refusal_but_empty_approval_is_valid() {
    let mut state = ready();
    drop(state.update_discussion(Action::PrepareSubmit));
    assert!(state.discussion.confirmation.is_none());
    assert!(
        state
            .discussion
            .submit_error
            .as_deref()
            .unwrap()
            .contains("Write a summary")
    );
    drop(state.update_discussion(Action::Event(ReviewEvent::Approve)));
    drop(state.update_discussion(Action::PrepareSubmit));
    assert!(state.discussion.confirmation.is_some());
}
#[test]
fn resolve_and_reply_controls_remain_usable_during_background_refresh() {
    let mut state = ready();
    state.refreshing = true;
    state.discussion.loading = true;
    assert!(state.can_mutate_discussion());
    drop(state.update_discussion(Action::Resolve {
        thread: "thread".into(),
        resolved: true,
    }));
    assert!(
        state.discussion.busy,
        "the action is sent, never dropped by refresh"
    );
    assert!(!state.refreshing);
}

/// Each write is named for what it is while something else waits for it.
#[test]
fn a_write_under_way_is_named_for_what_it_is() {
    let reply = |add_to_review| Mutation::Reply {
        thread: "thread".into(),
        body: "Yes".into(),
        add_to_review,
    };
    let comment = |single| Mutation::Comment {
        anchor: anchor(),
        body: "Why?".into(),
        single,
    };
    for (mutation, named) in [
        (comment(true), "Your comment is still being sent."),
        (
            comment(false),
            "Your comment is still being added to your review.",
        ),
        (
            Mutation::FileComment {
                path: "file.rs".into(),
                body: "Why?".into(),
                single: true,
            },
            "Your comment is still being sent.",
        ),
        (reply(false), "Your reply is still being sent."),
        (
            reply(true),
            "Your reply is still being added to your review.",
        ),
        (
            Mutation::Edit {
                comment: "comment".into(),
                original: Some("Why?".into()),
                body: "Why not?".into(),
            },
            "Your edited comment is still being saved.",
        ),
        (
            Mutation::Delete {
                comment: "comment".into(),
            },
            "Your comment is still being deleted.",
        ),
        (
            Mutation::Discard {
                review_id: "review".into(),
            },
            "Your review is still being discarded.",
        ),
        (
            Mutation::Submit {
                request: SubmitReviewRequest {
                    pull_request_id: "PR_1".into(),
                    commit_oid: "a".repeat(40),
                    review_id: None,
                    event: ReviewEvent::Comment,
                    body: "Looks right".into(),
                },
                comments: Vec::new(),
            },
            "Your review is still being sent.",
        ),
    ] {
        let write = Write::from(&mutation);
        assert!(write.sending.starts_with(named), "{}", write.sending);
    }
}

/// A review with a write under way isn't left, and names what it is sending.
#[test]
fn a_pull_request_that_cannot_open_yet_says_why() {
    let mut state = ready();
    assert_eq!(state.refused(1), None);
    drop(state.update_discussion(Action::Begin(anchor())));
    state.discussion.composer.as_mut().unwrap().content =
        text_editor::Content::with_text("Is this still needed?");
    drop(state.update_discussion(Action::SaveNow));
    let reason = "Your comment is still being sent. Try again once it's posted.";
    drop(state.update(super::super::Action::Open(target(2))));
    assert_eq!(state.refused(2), Some(reason));
    assert_eq!(state.restart_blocker(), Some(reason));
    assert_eq!(state.discussion_write_blocker(), Some(reason));

    state.discussion.busy = false;
    drop(state.update_discussion(Action::Cancel));
    drop(state.update_discussion(Action::Resolve {
        thread: "thread".into(),
        resolved: true,
    }));
    drop(state.update(super::super::Action::Open(target(2))));
    assert_eq!(
        state.refused(2),
        Some("The thread is still being resolved. Try again once it's done.")
    );
    state.discussion.busy = false;
    drop(state.update(super::super::Action::Open(target(2))));
    assert_eq!(state.refused(2), None);
}

/// A remote can name the repository in another case than GitHub does later.
/// What was being written comes back all the same.
#[test]
fn a_parked_draft_returns_however_its_repository_is_spelled() {
    let mut state = ready();
    state.discussion.summary = text_editor::Content::with_text("half a thought");
    drop(state.update(super::super::Action::Close));
    let mut respelled = target(1);
    respelled.repository.owner.make_ascii_uppercase();
    respelled.repository.name.make_ascii_uppercase();
    assert_ne!(respelled.repository, target(1).repository);
    drop(state.update(super::super::Action::Open(respelled)));
    assert_eq!(state.discussion.summary.text(), "half a thought");
    assert!(state.parked_discussions.is_empty());
}

#[test]
fn review_navigation_preserves_drafts_and_blocks_unresolved_writes() {
    let mut state = ready();
    drop(state.update_discussion(Action::Begin(anchor())));
    drop(
        state.update_discussion(Action::Composer(text_editor::Action::Edit(
            text_editor::Edit::Insert('x'),
        ))),
    );
    state.discussion.summary = text_editor::Content::with_text("summary for first PR");
    drop(state.update(super::super::Action::Close));
    assert!(state.target.is_none());
    assert_eq!(state.parked_discussions.len(), 1);
    assert!(
        state.restart_blocker().is_some(),
        "parked drafts still block app exit"
    );
    drop(state.update(super::super::Action::Open(target(2))));
    state.discussion.summary = text_editor::Content::with_text("second PR");
    drop(state.update(super::super::Action::Open(target(1))));
    assert_eq!(state.discussion.summary.text(), "summary for first PR");
    assert_eq!(
        state.discussion.composer.as_ref().unwrap().content.text(),
        "x"
    );
    assert!(
        state.discussion.conversation.is_none(),
        "reload fetched metadata"
    );
    state.discussion.busy = true;
    let generation = state.generation;
    drop(state.update(super::super::Action::Close));
    drop(state.update(super::super::Action::Open(target(2))));
    assert_eq!(state.target.as_ref().unwrap().pull_request.number, 1);
    assert_eq!(
        state.generation, generation,
        "retain ownership of write callbacks"
    );
    state.discussion.busy = false;
    state.discussion.unknown = Some("lost receipt".into());
    drop(state.update(super::super::Action::Close));
    drop(state.update(super::super::Action::Open(target(2))));
    assert_eq!(state.generation, generation);
    assert_eq!(state.discussion.unknown.as_deref(), Some("lost receipt"));
    assert!(!state.can_mutate_discussion());
}

/// A write under way keeps its review open, and what was asked of the one
/// that didn't open must not move it either.
#[test]
fn a_review_that_stays_open_for_its_write_keeps_its_file() {
    use crate::pull_request_review::Action as ReviewAction;

    let mut state = ready().with_descriptions(false);
    state.discussion.busy = true;
    for action in [
        ReviewAction::ShowDescription(2),
        ReviewAction::ReviewChanges(2),
        ReviewAction::ResumeReview(2),
    ] {
        drop(state.update(ReviewAction::Open(target(2))));
        drop(state.update(action));
        assert_eq!(state.target.as_ref().unwrap().pull_request.number, 1);
        assert_eq!(state.selected(), Some(&RepoPath::parse("file.rs").unwrap()));
    }
}

#[test]
fn queued_gutter_action_cannot_create_a_draft_for_a_replaced_target() {
    let mut state = ready();
    let old = state.review_action(Action::Begin(anchor()));
    state.reset_target();
    state.target = Some(target(2));
    state.adopt(&loaded(
        vec![entry("file.rs", ChangeKind::Modified)],
        vec![],
    ));
    state.selected = Some(RepoPath::parse("file.rs").unwrap());
    drop(state.update(old));
    assert!(state.discussion.composer.is_none());
}

#[test]
fn queued_gutter_action_cannot_move_to_a_refreshed_head_of_the_same_pr() {
    let mut state = ready();
    let old = state.review_action(Action::Begin(anchor()));
    let mut next = loaded(vec![entry("file.rs", ChangeKind::Modified)], vec![]);
    next.context.head_oid = "c".repeat(40);
    state.adopt(&next);
    drop(state.update(old));
    assert!(state.discussion.composer.is_none());
}

#[test]
fn draft_retains_original_commit_authority_across_background_refresh() {
    let mut state = ready();
    drop(state.update_discussion(Action::Begin(anchor())));
    let mut next = loaded(vec![entry("file.rs", ChangeKind::Modified)], vec![]);
    next.context.head_oid = "c".repeat(40);
    state.adopt(&next);
    assert_eq!(
        state
            .discussion
            .composer
            .as_ref()
            .unwrap()
            .authority
            .context
            .head_oid,
        "a".repeat(40)
    );
    assert_eq!(state.context.as_ref().unwrap().head_oid, "c".repeat(40));
}

#[test]
fn choosing_a_new_line_reanchors_the_kept_draft_to_the_current_head() {
    let mut state = ready();
    drop(state.update_discussion(Action::Begin(anchor())));
    let composer = state.discussion.composer.as_mut().unwrap();
    composer.content = text_editor::Content::with_text("Keep this draft");
    composer.preview = true;
    let mut extended = anchor();
    extended.line = 9;
    drop(state.update_discussion(Action::Begin(extended.clone())));
    let composer = state.discussion.composer.as_ref().unwrap();
    assert_eq!(composer.content.text(), "Keep this draft");
    assert!(!composer.preview, "it is there to type into");
    assert!(matches!(&composer.destination, Destination::Line(a) if a.line == 9));
    drop(state.update_discussion(Action::Reply("another-thread".into())));
    assert!(matches!(
        state.discussion.composer.as_ref().unwrap().destination,
        Destination::Line(_)
    ));
    let mut next = loaded(vec![entry("file.rs", ChangeKind::Modified)], vec![]);
    next.context.head_oid = "c".repeat(40);
    state.adopt(&next);
    extended.line = 10;
    drop(state.update_discussion(Action::Begin(extended)));
    let composer = state.discussion.composer.as_ref().unwrap();
    assert_eq!(composer.content.text(), "Keep this draft");
    assert_eq!(composer.authority.context.head_oid, "c".repeat(40));
    assert!(matches!(&composer.destination, Destination::Line(a) if a.line == 10));
}

#[test]
fn a_comment_cannot_join_a_review_of_an_older_head_but_can_post_now() {
    let mut state = ready();
    with_old_head_review(&mut state);
    assert!(state.pending_on_old_head());
    drop(state.update_discussion(Action::Begin(anchor())));
    state.discussion.composer.as_mut().unwrap().content =
        text_editor::Content::with_text("Still doubled?");
    drop(state.update_discussion(Action::Save));
    assert!(!state.discussion.busy, "nothing is sent to GitHub");
    assert_eq!(state.notice.as_deref(), Some(discussion::OLD_HEAD_REVIEW));
    assert!(state.discussion.composer.is_some(), "the draft is kept");
    drop(state.update_discussion(Action::SaveNow));
    assert!(state.discussion.busy, "a single comment needs no review");
    assert_eq!(state.discussion.write.applied, "Comment posted to GitHub.");
}

#[test]
fn the_composer_opens_the_discard_confirmation_in_the_review_popover() {
    let mut state = ready();
    with_old_head_review(&mut state);
    drop(state.update_discussion(Action::PrepareDiscard));
    assert!(state.discussion.review_open);
    assert!(matches!(
        &state.discussion.discard_confirmation,
        Some((_, review)) if review == "REVIEW_old"
    ));
    drop(state.update_discussion(Action::ConfirmDiscard));
    assert!(state.discussion.busy);
    drop(state.update_discussion(Action::Finished {
        generation: state.generation,
        outcome: Outcome::Applied,
    }));
    assert_eq!(state.notice.as_deref(), Some("Pending review discarded."));
    assert!(!state.discussion.review_open, "back to the composer");
}

/// A push leaves a pending review on the commit it was written on, where it
/// can still be submitted, and the question says what it covers.
#[test]
fn a_review_of_an_older_head_can_be_submitted() {
    let mut state = ready();
    with_old_head_review(&mut state);
    let mut conversation = pending_comment();
    conversation.threads[0].outdated = true;
    read_discussion(&mut state, conversation);
    drop(state.update_discussion(Action::ToggleReview));
    let says = |state: &State, words: &str| {
        crate::pull_request_review::tests::element_texts(state.review_popup_for_test())
            .iter()
            .any(|text| text.contains(words) && text.contains("doesn’t cover the commits"))
    };
    assert!(says(&state, "1 comment on commit 0000000."));
    drop(state.update_discussion(Action::PrepareSubmit));
    let (_, request, comments) = state.discussion.confirmation.as_ref().unwrap();
    assert_eq!(request.commit_oid, "0".repeat(40));
    assert_eq!(comments.len(), 1);
    assert!(says(&state, "at commit 0000000 with 1 pending comment."));

    drop(state.update_discussion(Action::ConfirmSubmit));
    drop(state.update_discussion(Action::Finished {
        generation: state.generation,
        outcome: Outcome::Declined("Review is outdated.".into()),
    }));
    assert_eq!(
        state.discussion.submit_error.as_deref(),
        Some("GitHub didn’t accept the review. Review is outdated.")
    );
    assert_eq!(state.pending_count(), 1);
}

/// Escape or Cancel closes the review popover back on Review, the
/// control that opened it; a press outside leaves the keyboard alone.
#[test]
fn dismissing_the_review_returns_to_its_control() {
    use crate::ui_controls::focuses;
    let mut state = ready();
    let review = state.question_ids.review.clone();
    drop(state.update_discussion(Action::ToggleReview));
    let dismiss = state.review_close().dismiss();
    assert!(matches!(&dismiss, Action::DismissReview(to) if *to == review));
    assert!(focuses(state.update_discussion(dismiss), &review));
    assert!(!state.discussion.review_open);

    drop(state.update_discussion(Action::ToggleReview));
    assert!(!focuses(
        state.update_discussion(Action::CloseReview),
        &review
    ));
    assert!(!state.discussion.review_open);
}

/// Whatever closes what the person was writing in hands the keyboard back to
/// the control that opened it, or to the diff for a comment on lines.
#[test]
fn a_comment_that_closes_returns_the_keyboard_to_what_opened_it() {
    let mut state = ready();
    let reply = Action::Reply("thread".into());
    let on_file = Action::BeginFile("file.rs".into());
    for (begin, opener) in [
        (reply, Some(state.reply_id("thread"))),
        (on_file, Some(state.question_ids.comment_on_file.clone())),
        (Action::Begin(anchor()), None),
    ] {
        drop(state.update_discussion(begin.clone()));
        drop(state.take_effects());
        drop(state.update_discussion(Action::Cancel));
        assert_eq!(
            state.take_effects(),
            [Effect::ReturnKeyboard(opener.clone())]
        );

        drop(state.update_discussion(begin));
        state.discussion.busy = true;
        state.discussion.sent = Some(cache::Sent::Composer);
        drop(state.take_effects());
        drop(state.update_discussion(Action::Finished {
            generation: state.generation,
            outcome: Outcome::Applied,
        }));
        assert!(state.discussion.composer.is_none());
        assert!(
            state
                .take_effects()
                .contains(&Effect::ReturnKeyboard(opener))
        );
    }
}

/// Undo and Dismiss leave with the last offer. The keyboard goes to the
/// comment that is back, or where cancelling it had led.
#[test]
fn an_offer_to_undo_that_leaves_hands_on_the_keyboard() {
    use crate::ui_controls::focuses;
    let mut state = ready();
    let composer = state.question_ids.composer.clone();
    for (begin, opener) in [
        (
            Action::Reply("thread".into()),
            Some(state.reply_id("thread")),
        ),
        (Action::Begin(anchor()), None),
    ] {
        drop(state.update_discussion(begin));
        write_draft(&mut state, "Why twice?");
        drop(state.update_discussion(Action::Cancel));
        assert!(focuses(state.update_discussion(Action::Undo), &composer));
        drop(state.update_discussion(Action::Cancel));
        drop(state.take_effects());
        drop(state.update_discussion(Action::Forget));
        assert_eq!(state.take_effects(), [Effect::ReturnKeyboard(opener)]);
        drop(state.update_discussion(Action::Forget));
        assert!(state.take_effects().is_empty(), "nothing was offered");
    }

    // What is being written goes first.
    drop(state.update_discussion(Action::Begin(anchor())));
    write_draft(&mut state, "Why twice?");
    drop(state.update_discussion(Action::Cancel));
    drop(state.update_discussion(Action::BeginFile("file.rs".into())));
    drop(state.take_effects());
    drop(state.update_discussion(Action::Forget));
    assert_eq!(
        state.take_effects(),
        [Effect::ReturnKeyboard(Some(composer))]
    );
}

/// The offer before the one dismissed takes its place under the keyboard, so
/// holding Enter must not dismiss that one as well.
#[test]
fn one_press_of_enter_dismisses_one_offer() {
    use crate::ui_controls::accessibility_probe::{control_bounds, headless_renderer};
    use cosmic::iced::advanced::{
        clipboard, mouse,
        widget::{Operation, operation::Focusable},
    };
    use cosmic::iced::keyboard::{self, Key, key::Named};
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};

    /// Focuses the control at a point.
    struct FocusAt(iced::Point);
    impl Operation for FocusAt {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
            operate(self);
        }
        fn focusable(
            &mut self,
            _: Option<&widget::Id>,
            bounds: iced::Rectangle,
            state: &mut dyn Focusable,
        ) {
            if bounds.contains(self.0) {
                state.focus();
            }
        }
    }

    let mut state = ready();
    read_discussion(&mut state, pending_comment());
    for action in [
        Action::Begin(anchor()),
        Action::Reply("thread".into()),
        Action::Edit("comment".into()),
    ] {
        drop(state.update_discussion(action));
        write_draft(&mut state, "Why twice?");
        drop(state.update_discussion(Action::Cancel));
    }
    assert_eq!(state.discussion.cancelled.len(), 3);

    let (_, dismiss) = control_bounds(state.notice(false), 900.0)
        .into_iter()
        .find(|(name, _)| name == "Dismiss")
        .expect("the offer can be dismissed");
    let mut focus = Some(FocusAt(dismiss.center()));
    let mut renderer = headless_renderer();
    let mut cache = Cache::default();
    for (repeat, left) in [(false, 2), (true, 2), (true, 2), (false, 1), (true, 1)] {
        let mut ui = UserInterface::build(
            state.notice(false),
            iced::Size::new(900.0, 2000.0),
            cache,
            &mut renderer,
        );
        if let Some(mut focus) = focus.take() {
            ui.operate(&renderer, &mut focus);
        }
        let mut messages = Vec::new();
        let _ = ui.update(
            &[cosmic::iced::Event::Keyboard(keyboard::Event::KeyPressed {
                key: Key::Named(Named::Enter),
                modified_key: Key::Named(Named::Enter),
                physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Enter),
                location: keyboard::Location::Standard,
                modifiers: keyboard::Modifiers::empty(),
                text: None,
                repeat,
            })],
            mouse::Cursor::Unavailable,
            &mut renderer,
            &mut clipboard::Null,
            &mut messages,
        );
        cache = ui.into_cache();
        for message in messages {
            drop(state.update_inner(message));
        }
        assert_eq!(state.discussion.cancelled.len(), left);
    }
}

/// "Dismiss" and "Retry saving draft" leave with their rows. The keyboard goes
/// to the comment being written, or else back to the diff.
#[test]
fn a_notice_that_leaves_hands_on_the_keyboard() {
    use super::super::Action as ReviewAction;
    let mut state = ready();
    let composer = state.question_ids.composer.clone();
    for place in [None, Some(composer)] {
        if place.is_some() {
            drop(state.update_discussion(Action::Begin(anchor())));
        }
        drop(state.take_effects());
        state.notice = Some("Could not mark file.rs as viewed.".into());
        drop(state.update_inner(ReviewAction::DismissNotice));
        assert_eq!(
            state.take_effects(),
            [Effect::ReturnKeyboard(place.clone())]
        );
        drop(state.update_inner(ReviewAction::DismissNotice));
        assert!(state.take_effects().is_empty(), "nothing was said");
        state.cache_save_error = Some("Disk full".into());
        drop(state.update_inner(ReviewAction::RetryCacheSave));
        assert_eq!(state.take_effects(), [Effect::ReturnKeyboard(place)]);
    }
}

/// A comment on a line that was removed is drawn beneath it, too.
#[test]
fn a_cancelled_comment_on_a_removed_line_is_shown_again() {
    let mut state = ready();
    drop(state.update_discussion(Action::Begin(Anchor {
        side: ReviewDiffSide::Left,
        ..anchor()
    })));
    write_draft(&mut state, "Why drop it?");
    drop(state.update_discussion(Action::Cancel));
    drop(state.take_effects());
    drop(state.update_discussion(Action::Undo));
    assert_eq!(
        state.take_effects(),
        [
            Effect::RevealLineDiscussion {
                side: ReviewDiffSide::Left,
                line: 7
            },
            Effect::ReturnKeyboard(Some(state.question_ids.composer.clone()))
        ]
    );
}

/// Two panes may show the same pull request, whose threads and comments have
/// the same names in both.
#[test]
fn the_controls_of_a_comment_are_its_own_panes() {
    let (one, other) = (ready(), ready());
    assert_eq!(one.reply_id("thread"), one.reply_id("thread"));
    assert_ne!(one.reply_id("thread"), other.reply_id("thread"));
    assert_ne!(one.edit_id("comment"), other.edit_id("comment"));
}

/// Answering that what was sent isn't on GitHub leads back to it, to be sent
/// again.
#[test]
fn a_draft_that_was_not_sent_takes_the_keyboard_back() {
    let settled = |sent, arrived| {
        let mut state = ready();
        if sent != cache::Sent::Summary {
            drop(state.update_discussion(Action::Begin(anchor())));
            drop(state.update_discussion(Action::Preview));
        }
        state.discussion.busy = true;
        state.discussion.sent = Some(sent);
        state.discussion.sending = Some(sending());
        drop(state.update_discussion(Action::Finished {
            generation: state.generation,
            outcome: Outcome::Unknown("reply lost".into()),
        }));
        drop(state.take_effects());
        drop(state.update_discussion(Action::Settle { arrived }));
        (state.take_effects(), state)
    };

    let (effects, state) = settled(cache::Sent::Composer, false);
    let draft = Effect::ReturnKeyboard(Some(state.question_ids.composer.clone()));
    assert_eq!(effects, [reveals_line_7(), draft]);
    assert!(!state.discussion.composer.as_ref().unwrap().preview);

    let (effects, state) = settled(cache::Sent::Composer, true);
    assert!(state.discussion.composer.is_none());
    assert_eq!(effects, [Effect::ReturnKeyboard(None)]);

    let (effects, state) = settled(cache::Sent::Summary, false);
    let review = Effect::ReturnKeyboard(Some(state.question_ids.review.clone()));
    assert_eq!(effects, [review]);

    // A reply whose discussion is gone by then is above every file.
    let mut state = ready();
    read_discussion(&mut state, pending_comment());
    drop(state.update_discussion(Action::Reply("thread".into())));
    write_draft(&mut state, "Agreed");
    state.discussion.sent = Some(cache::Sent::Composer);
    state.discussion.unknown = Some("reply lost".into());
    read_discussion(&mut state, PullRequestConversation::default());
    drop(state.take_effects());
    drop(state.update_discussion(Action::Settle { arrived: false }));
    let draft = Effect::ReturnKeyboard(Some(state.question_ids.composer.clone()));
    assert_eq!(state.take_effects(), [Effect::RevealFileDiscussion, draft]);
}

/// The popover opens with the keyboard in the review's summary, so Tab goes
/// on to its choices and Submit rather than to the pane behind it.
#[test]
fn opening_the_review_takes_the_keyboard() {
    use crate::ui_controls::accessibility_probe::keyboard_enters;
    let mut state = ready();
    let popup = state.question_ids.review_popup.clone();
    let task = state.update_discussion(Action::ToggleReview);
    assert!(keyboard_enters(state.review_control(false), task, &popup));
    let task = state.update_discussion(Action::ToggleReview);
    assert!(!keyboard_enters(state.review_control(false), task, &popup));
}

#[test]
fn a_discard_detour_from_the_composer_returns_there_however_it_ends() {
    let mut state = ready();
    with_old_head_review(&mut state);
    drop(state.update_discussion(Action::PrepareDiscard));
    drop(state.update_discussion(Action::CancelDiscard));
    assert!(
        !state.discussion.review_open,
        "Keep review returns to the composer"
    );

    // Started from the popover, Keep review stays there.
    drop(state.update_discussion(Action::ToggleReview));
    drop(state.update_discussion(Action::PrepareDiscard));
    drop(state.update_discussion(Action::CancelDiscard));
    assert!(state.discussion.review_open);
    drop(state.update_discussion(Action::CloseReview));

    // A refusal is reported in the pane, so the popover must not cover it.
    drop(state.update_discussion(Action::PrepareDiscard));
    drop(state.update_discussion(Action::ConfirmDiscard));
    drop(state.update_discussion(Action::Finished {
        generation: state.generation,
        outcome: Outcome::Refused("Review is gone.".into()),
    }));
    assert!(!state.discussion.review_open);
    assert_eq!(state.notice.as_deref(), Some("Review is gone."));
}

#[test]
fn unknown_write_does_not_offer_an_automatic_retry() {
    let mut state = ready();
    drop(state.update_discussion(Action::Begin(anchor())));
    state.discussion.busy = true;
    state.discussion.sent = Some(cache::Sent::Composer);
    state.discussion.sending = Some(sending());
    drop(state.update_discussion(Action::Finished {
        generation: state.generation,
        outcome: Outcome::Unknown("reply lost".into()),
    }));
    assert!(state.discussion.unknown.is_some());
    assert!(!state.can_mutate_discussion());
    drop(state.update_discussion(Action::Save));
    assert!(!state.discussion.busy);
    assert!(
        state.discussion.composer.is_some(),
        "keep the draft visible for comparison with GitHub"
    );
}

#[test]
fn submission_requires_the_open_draft_to_be_saved_or_cancelled() {
    let mut state = ready();
    drop(state.update_discussion(Action::Begin(anchor())));
    drop(state.update_discussion(Action::PrepareSubmit));
    assert!(state.discussion.confirmation.is_none());
    assert!(state.notice.as_deref().unwrap().contains("Save or cancel"));
}

/// One pending comment of the viewer's, "Rename this", on line 7 of `file.rs`.
fn pending_comment() -> PullRequestConversation {
    use crate::github::{PullRequestComment, RemoteValue};
    let comment = PullRequestComment {
        id: Some("comment".into()),
        author: None,
        body: "Rename this".into(),
        created_at: "2026-01-01T00:00:00Z".into(),
        url: "https://github.com/owner/repo/pull/1#discussion_r1"
            .parse()
            .unwrap(),
        viewer_did_author: true,
        viewer_can_update: false,
        viewer_can_delete: true,
        comment_state: Some(RemoteValue("PENDING".into())),
    };
    PullRequestConversation {
        threads: vec![PullRequestReviewThread {
            id: "thread".into(),
            path: "file.rs".into(),
            line: Some(7),
            start_line: None,
            side: ReviewDiffSide::Right,
            start_side: None,
            outdated: false,
            resolved: false,
            collapsed: false,
            viewer_can_resolve: true,
            viewer_can_unresolve: false,
            comments: vec![comment],
            truncated: false,
        }],
        ..Default::default()
    }
}

/// The same comment once it is published.
fn published_comment() -> PullRequestConversation {
    let mut conversation = pending_comment();
    let comment = &mut conversation.threads[0].comments[0];
    comment.viewer_can_update = true;
    comment.comment_state = Some(crate::github::RemoteValue("SUBMITTED".into()));
    conversation
}

/// Has that comment open with `text` added to it, and the GitHub it is on.
fn editing(text: &str) -> (State, Arc<ScriptedApi>) {
    let mut state = ready();
    let api = Arc::new(ScriptedApi::new());
    *api.context.lock().unwrap() = state.context.clone();
    *api.conversation.lock().unwrap() = published_comment();
    state.api = api.clone();
    state.git = Arc::new(RemoteOnly);
    read_discussion(&mut state, published_comment());
    drop(state.update_discussion(Action::Edit("comment".into())));
    write_draft(&mut state, text);
    (state, api)
}

fn read_discussion(state: &mut State, conversation: PullRequestConversation) {
    drop(state.update_discussion(Action::Loaded {
        generation: state.generation,
        load: state.load_generation,
        result: Ok(Arc::new(conversation)),
    }));
}

fn write_draft(state: &mut State, text: &str) {
    drop(
        state.update_discussion(Action::Composer(text_editor::Action::Edit(
            text_editor::Edit::Paste(Arc::new(text.into())),
        ))),
    );
}

fn draft(state: &State) -> Option<(Destination, String)> {
    (state.discussion.composer.as_ref())
        .map(|composer| (composer.destination.clone(), composer.content.text()))
}

fn offers_undo(state: &State) -> bool {
    crate::pull_request_review::tests::element_texts(state.notice(false))
        .iter()
        .any(|text| text == "Undo")
}

/// Only words the reader can still send or cancel hold them at a file. Those
/// GitHub has, or may have, stay with the file while the reader goes on.
#[test]
fn a_comment_being_sent_does_not_hold_the_reader() {
    let mut state = ready();
    drop(state.update_discussion(Action::Begin(anchor())));
    assert!(state.written().is_none(), "nothing is written");
    write_draft(&mut state, "Rename this");
    assert!(state.written().is_some());

    state.discussion.busy = true;
    assert!(state.written().is_some(), "something else is being sent");
    state.discussion.sent = Some(cache::Sent::Composer);
    assert!(state.written().is_none());
    state.discussion.busy = false;
    state.discussion.unknown = Some("The connection was lost.".into());
    assert!(state.written().is_none());
    state.close_unwritten_comment();
    assert_eq!(state.draft_path(), Some("file.rs"));

    state.discussion.unknown = None;
    assert!(state.written().is_some(), "GitHub refused it");
}

/// A comment whose place moved shows above every file until it is put on the
/// latest changes, and then only on its own, which opens.
#[test]
fn putting_a_moved_comment_on_the_latest_changes_goes_to_it() {
    let push = |state: &mut State, head: &str, names: &[&str]| {
        let entries = names.iter().map(|name| entry(name, ChangeKind::Modified));
        let mut next = loaded(entries.collect(), vec![]);
        next.context.head_oid = head.repeat(40);
        next.pull_request.head_ref_oid = head.repeat(40);
        next.range.head = Oid::parse(head.repeat(40)).unwrap();
        state.adopt(&next);
        state.selected = Some(RepoPath::parse("other.rs").unwrap());
        drop(state.take_effects());
    };
    let went_to = |state: &mut State| match &state.take_effects()[..] {
        [Effect::OpenFile { path, .. }, reveal] => {
            assert_eq!(path.display(), "file.rs");
            reveal.clone()
        }
        effects => panic!("its file opens and then shows it: {effects:?}"),
    };
    let both = ["file.rs", "other.rs"];

    let mut state = ready();
    drop(state.update_discussion(Action::BeginFile("file.rs".into())));
    write_draft(&mut state, "Rename this");
    push(&mut state, "d", &both);
    drop(state.update_discussion(Action::Reanchor));
    assert_eq!(went_to(&mut state), Effect::RevealFileDiscussion);
    assert_eq!(state.selected.as_ref().unwrap().display(), "file.rs");

    // Its file can be gone. The comment then stays where it can be read.
    push(&mut state, "e", &["other.rs"]);
    drop(state.update_discussion(Action::Reanchor));
    assert!(state.take_effects().is_empty());
    assert!(state.composer_stale(state.discussion.composer.as_ref().unwrap()));
    assert!(state.notice.as_ref().unwrap().contains("file.rs"));

    let mut state = ready();
    drop(state.update_discussion(Action::Begin(anchor())));
    write_draft(&mut state, "Rename this");
    push(&mut state, "d", &both);
    state.discussion.composer.as_mut().unwrap().preview = true;
    let answered = state.update_discussion(Action::Reanchored {
        generation: state.generation,
        composer_revision: state.discussion.composer_revision,
        context: Box::new(state.context.clone().unwrap()),
        result: Ok(anchor()),
        away: false,
    });
    assert_eq!(went_to(&mut state), reveals_line_7());
    // The person may be typing elsewhere: it gets the keyboard only if that
    // is free once its changes are read.
    assert_eq!(answered.units(), 0);
    assert!(state.discussion.focus_waits);
    assert!(!state.discussion.composer.as_ref().unwrap().preview);

    // A file that waits to be compared opens before anything scrolls in it.
    state.opening_waits = true;
    drop(state.update_discussion(Action::ShowComposer));
    assert!(!state.opening_waits);
    let effects = state.take_effects();
    let opens = |effect: &Effect| matches!(effect, Effect::OpenFile { .. });
    let opened = effects.iter().position(opens);
    let scrolled = effects.iter().position(|it| *it == reveals_line_7());
    assert!(opened.is_some() && opened < scrolled, "{effects:?}");

    // Its lines can be found in a file the pull request changes no more, and
    // that can come out while they are looked for.
    push(&mut state, "e", &["other.rs"]);
    let answer = Action::Reanchored {
        generation: state.generation,
        composer_revision: state.discussion.composer_revision,
        context: Box::new(state.context.clone().unwrap()),
        result: Ok(anchor()),
        away: false,
    };
    for action in [answer, Action::Reanchor] {
        state.notice = None;
        drop(state.update_discussion(action));
        assert!(state.take_effects().is_empty());
        assert!(state.composer_stale(state.discussion.composer.as_ref().unwrap()));
        assert!(state.notice.as_ref().unwrap().contains("file.rs"));
    }
    assert!(!state.left_draft(CommentRoom::Shown), "every file shows it");
    assert!(state.left_draft(CommentRoom::Elsewhere));
    state.selected = None;
    drop(state.update_discussion(Action::ShowComposer));
    assert_eq!(state.selected.as_ref().unwrap().display(), "other.rs");
}

fn reveals_line_7() -> Effect {
    Effect::RevealLineDiscussion {
        side: crate::github::ReviewDiffSide::Right,
        line: 7,
    }
}

#[test]
fn a_cancelled_comment_can_be_taken_up_again() {
    let mut state = ready();
    drop(state.update_discussion(Action::Begin(anchor())));
    drop(state.update_discussion(Action::Cancel));
    assert!(!offers_undo(&state), "nothing was written");

    drop(state.update_discussion(Action::Begin(anchor())));
    write_draft(&mut state, "Why twice?");
    drop(state.update_discussion(Action::Cancel));
    assert_eq!(draft(&state), None);
    assert!(offers_undo(&state));

    // What is being written isn't replaced, and an empty one loses nothing.
    drop(state.update_discussion(Action::BeginFile("file.rs".into())));
    write_draft(&mut state, "Another");
    drop(state.update_discussion(Action::Undo));
    assert_eq!(draft(&state).unwrap().1, "Another");
    drop(state.update_discussion(Action::Composer(text_editor::Action::SelectAll)));
    drop(
        state.update_discussion(Action::Composer(text_editor::Action::Edit(
            text_editor::Edit::Delete,
        ))),
    );
    drop(state.update_discussion(Action::Cancel));
    state.discussion.drafts_saved = true;
    drop(state.update_discussion(Action::Undo));
    assert_eq!(
        draft(&state),
        Some((Destination::Line(anchor()), "Why twice?".into()))
    );
    assert!(state.drafts_need_save());
    assert!(!offers_undo(&state));

    drop(state.update_discussion(Action::Cancel));
    drop(state.update_discussion(Action::Forget));
    assert!(!offers_undo(&state));
}

/// Cancelling or deleting one comment leaves those before it to be taken up
/// again, and none takes the place of one GitHub hasn't answered for.
#[test]
fn every_cancelled_comment_can_be_taken_up_again() {
    let mut state = ready();
    for text in ["First", "Second"] {
        drop(state.update_discussion(Action::Begin(anchor())));
        write_draft(&mut state, text);
        drop(state.update_discussion(Action::Cancel));
    }
    state.discussion.unknown = Some("The connection was lost.".into());
    drop(state.update_discussion(Action::Undo));
    assert_eq!(draft(&state), None);
    state.discussion.unknown = None;
    drop(state.update_discussion(Action::Undo));
    assert_eq!(draft(&state).unwrap().1, "Second");
    state.discussion.composer = None;
    drop(state.update_discussion(Action::Undo));
    assert_eq!(draft(&state).unwrap().1, "First");
}

/// The offer says what it brings back, and letting go of it leads to the one
/// before.
#[test]
fn undo_says_what_it_brings_back() {
    let mut state = ready();
    read_discussion(&mut state, pending_comment());
    let offer = |state: &State| {
        crate::pull_request_review::tests::element_texts(state.notice(false))
            .into_iter()
            .find(|text| text.contains('“'))
    };
    for (action, text) in [
        (Action::Begin(anchor()), "Why  twice?"),
        (Action::Reply("thread".into()), "Agreed"),
        (Action::Edit("comment".into()), "!".repeat(60).as_str()),
    ] {
        drop(state.update_discussion(action));
        write_draft(&mut state, text);
        drop(state.update_discussion(Action::Cancel));
    }
    let edited = format!("Edit discarded: “Rename this{}…”", "!".repeat(29));
    for said in [
        edited.as_str(),
        "Reply discarded: “Agreed”",
        "Comment discarded: “Why twice?”",
    ] {
        assert_eq!(offer(&state).as_deref(), Some(said));
        drop(state.update_discussion(Action::Forget));
    }
    assert_eq!(offer(&state), None);

    drop(state.update_discussion(Action::Delete("comment".into())));
    drop(state.update_discussion(Action::Finished {
        generation: state.generation,
        outcome: Outcome::Applied,
    }));
    assert_eq!(
        offer(&state).as_deref(),
        Some("Comment deleted: “Rename this”")
    );
}

/// A reply or an edit whose thread is gone comes back as a comment on its
/// line, which the diff goes to.
#[test]
fn a_cancelled_reply_to_a_thread_that_is_gone_comes_back_on_its_line() {
    for action in [
        Action::Reply("thread".into()),
        Action::Edit("comment".into()),
    ] {
        let cut = PullRequestConversation {
            threads_truncated: true,
            ..Default::default()
        };
        for (read, gone) in [
            (None, false),
            (Some(PullRequestConversation::default()), true),
            // It may still be on GitHub, which didn't return it.
            (Some(cut), false),
        ] {
            let partial = read.is_some() && !gone;
            let mut state = ready();
            read_discussion(&mut state, pending_comment());
            drop(state.update_discussion(action.clone()));
            write_draft(&mut state, "Agreed");
            let open = draft(&state).unwrap();
            drop(state.update_discussion(Action::Cancel));
            if let Some(read) = read {
                read_discussion(&mut state, read);
            }
            drop(state.take_effects());
            drop(state.update_discussion(Action::Undo));
            let (destination, text) = draft(&state).unwrap();
            assert_eq!(text, open.1);
            if gone {
                let line = Anchor {
                    start_line: 7,
                    ..anchor()
                };
                assert_eq!(destination, Destination::Line(line));
            } else {
                assert_eq!(destination, open.0);
            }
            let shows = if partial {
                Effect::RevealFileDiscussion
            } else {
                reveals_line_7()
            };
            let back = Effect::ReturnKeyboard(Some(state.question_ids.composer.clone()));
            assert_eq!(state.take_effects(), [shows, back]);
        }
    }
}

/// What was half written on a discussion stays in reach when that is deleted,
/// or its file leaves the changes: above every file, and where the open one
/// can't show it, through the list of files.
#[test]
fn a_reply_whose_discussion_is_gone_shows_above_every_file() {
    let above = |state: &State| {
        state
            .has_leading_annotation("other.rs", [9, 9])
            .then(|| state.leading_annotation("other.rs", [9, 9]))
            .map(crate::pull_request_review::tests::element_texts)
    };
    let row = |state: &State, room| {
        state
            .left_draft_notice(false, room)
            .map(crate::pull_request_review::tests::element_texts)
    };
    let other = || RepoPath::parse("other.rs").unwrap();
    let deleted = PullRequestConversation::default();
    for (action, names, conversation, said) in [
        (
            Action::Reply("thread".into()),
            &["file.rs", "other.rs"][..],
            deleted.clone(),
            "Your reply isn’t sent yet.",
        ),
        (
            Action::Edit("comment".into()),
            &["file.rs", "other.rs"][..],
            deleted.clone(),
            "Your edited comment isn’t sent yet.",
        ),
        (
            Action::Reply("thread".into()),
            &["other.rs"][..],
            pending_comment(),
            "Your reply on file.rs isn’t sent yet.",
        ),
    ] {
        let mut state = ready();
        read_discussion(&mut state, pending_comment());
        drop(state.update_discussion(action));
        write_draft(&mut state, "Agreed");
        let text = draft(&state).unwrap().1;
        let entries = names.iter().map(|name| entry(name, ChangeKind::Modified));
        let mut next = loaded(entries.collect(), vec![]);
        if names.len() == 1 {
            next.context.head_oid = "d".repeat(40);
            next.pull_request.head_ref_oid = "d".repeat(40);
            next.range.head = Oid::parse("d".repeat(40)).unwrap();
        }
        state.adopt(&next);
        state.selected = Some(other());

        // What GitHub may not have listed isn't called gone. A discussion it
        // cut short says nothing of another one, but may have had the comment.
        if names.len() == 2 {
            let edits = matches!(draft(&state).unwrap().0, Destination::Edit(_));
            let mut partial = pending_comment();
            partial.threads[0].id = "another".into();
            partial.threads[0].comments.clear();
            partial.threads[0].truncated = true;
            let cut = PullRequestConversation {
                threads_truncated: true,
                ..Default::default()
            };
            for (partial, gone) in [(partial, !edits), (cut, false)] {
                read_discussion(&mut state, partial);
                let texts = above(&state).expect(said);
                let says = |part: &str| texts.iter().any(|text| text.contains(part));
                assert_eq!(says("is gone from GitHub"), gone, "{texts:?}");
                assert_eq!(says("GitHub didn’t return"), !gone, "{texts:?}");
                assert!(says("Copy") && says("Cancel"), "{texts:?}");
            }
        }

        read_discussion(&mut state, conversation);
        let texts = above(&state).expect(said);
        for control in ["Copy", "Cancel"] {
            assert!(texts.iter().any(|text| text == control), "{texts:?}");
        }
        let answers = "This answers “Rename this” on file.rs, which isn’t in the latest changes.";
        assert_eq!(texts.iter().any(|text| text == answers), names.len() == 1);
        assert!(state.discussed_files().everywhere, "{said}");
        assert_eq!(row(&state, CommentRoom::Shown), None, "{said}");

        // A preview gives way to the changes, and changes that can't be read
        // to those of the next file, if there is one.
        for room in [CommentRoom::Covered, CommentRoom::Failed] {
            let texts = row(&state, room).expect(said);
            assert_eq!(texts[0], said);
            let goes = room == CommentRoom::Covered || names.len() == 2;
            assert_eq!(texts.iter().any(|text| text == "Go to it"), goes);
            assert_eq!(texts.iter().any(|text| text == "Cancel"), !goes);
        }
        drop(state.take_effects());
        drop(state.update_discussion(Action::ShowComposer));
        assert_eq!(state.take_effects(), [Effect::RevealFileDiscussion]);
        if let Some(way) = state.way_to_draft(CommentRoom::Failed) {
            drop(state.update_discussion(way));
            assert_eq!(state.selected.as_ref().unwrap().display(), "file.rs");
        }
        state.selected = None;
        assert!(row(&state, CommentRoom::Elsewhere).is_some(), "{said}");
        drop(state.update_discussion(Action::ShowComposer));
        assert!(state.selected.is_some());

        assert_eq!(draft(&state).unwrap().1, text);
        drop(state.update_discussion(Action::Cancel));
        assert_eq!(draft(&state), None, "{said}");
    }
}

/// The comment's own file may be the one that can't be read, and no other shows
/// it then.
#[test]
fn a_comment_on_a_file_that_cannot_be_read_can_be_copied_and_cancelled() {
    let mut state = ready();
    drop(state.update_discussion(Action::Begin(anchor())));
    write_draft(&mut state, "Rename this");
    for (room, controls) in [
        (CommentRoom::Shown, &[][..]),
        (CommentRoom::Covered, &["Go to it"][..]),
        (CommentRoom::Elsewhere, &["Go to it"][..]),
        (CommentRoom::Failed, &["Copy", "Cancel"][..]),
    ] {
        let texts = state
            .left_draft_notice(false, room)
            .map(crate::pull_request_review::tests::element_texts)
            .unwrap_or_default();
        let shown: Vec<_> = texts
            .iter()
            .filter(|text| ["Go to it", "Copy", "Cancel"].contains(&text.as_str()))
            .collect();
        assert_eq!(shown, controls, "{room:?}");
    }
}

/// Only what GitHub would have returned is called gone, and an edit that
/// changed nothing has nothing to lose with its comment.
#[test]
fn a_draft_whose_comment_is_not_returned_says_why() {
    let mut state = ready();
    read_discussion(&mut state, pending_comment());
    drop(state.update_discussion(Action::Edit("comment".into())));
    let lost = |state: &State| state.lost(state.discussion.composer.as_ref().unwrap());
    assert_eq!(lost(&state), None);
    read_discussion(&mut state, PullRequestConversation::default());
    assert_eq!(lost(&state), Some(Lost::Gone));
    assert!(state.written().is_none(), "nothing was changed");
    write_draft(&mut state, "Agreed");
    assert!(state.written().is_some());

    // GitHub shows a pending comment only to who wrote it.
    let context = state.context.as_mut().unwrap();
    let wrote = std::mem::replace(&mut context.viewer, "another".into());
    assert_eq!(lost(&state), Some(Lost::OtherAccount));
    let texts = crate::pull_request_review::tests::element_texts(
        state.leading_annotation("file.rs", [9, 9]),
    );
    let says = format!("You wrote this as {wrote}. Switch back to that account to send it.");
    assert!(texts.contains(&says), "{texts:?}");

    // Back on it, what the other account was shown isn't what this one is.
    read_discussion(&mut state, PullRequestConversation::default());
    state.context.as_mut().unwrap().viewer = wrote;
    assert_eq!(lost(&state), Some(Lost::Unread));
    let edited = draft(&state);
    drop(state.update_discussion(Action::Cancel));
    drop(state.update_discussion(Action::Undo));
    assert_eq!(draft(&state), edited, "it stays an edit");
    read_discussion(&mut state, PullRequestConversation::default());
    assert_eq!(lost(&state), Some(Lost::Gone));

    // The same when only the discussion was read as the other account.
    read_discussion(
        &mut state,
        PullRequestConversation {
            viewer: Some("another".into()),
            ..Default::default()
        },
    );
    assert_eq!(lost(&state), Some(Lost::Unread));
}

/// Whether a press asks to send the open comment. A press on the box also has
/// the editor clear its selection.
fn asks_to_send(pressed: &super::super::Action) -> bool {
    matches!(pressed, super::super::Action::Discussion(Action::Fenced { action, .. })
        if matches!(**action, Action::Save | Action::SaveNow))
}

/// A box says why it can't be sent before it is tried, on every kind of
/// draft. What GitHub didn't return can still be answered, but not edited.
#[test]
fn a_draft_that_cannot_be_sent_is_not_offered_to_be() {
    let sends = |state: &State, name: &str| {
        let element = || state.annotation("file.rs", Some(7), Some(7), false);
        let above = || state.leading_annotation("file.rs", [9, 9]);
        [
            crate::pull_request_review::tests::press_named(element, name),
            crate::pull_request_review::tests::press_named(above, name),
        ]
        .into_iter()
        .flatten()
        .flatten()
        .any(|action| asks_to_send(&action))
    };
    let cut = || PullRequestConversation {
        threads_truncated: true,
        ..Default::default()
    };
    for (action, name, unread) in [
        (Action::Begin(anchor()), "Comment", true),
        (Action::BeginFile("file.rs".into()), "Comment", true),
        (Action::Reply("thread".into()), "Comment", true),
        (Action::Edit("comment".into()), "Save comment", false),
    ] {
        let mut state = ready();
        read_discussion(&mut state, pending_comment());
        drop(state.update_discussion(action));
        write_draft(&mut state, "Agreed");
        assert!(sends(&state, name), "{name}");

        let context = state.context.as_mut().unwrap();
        let wrote = std::mem::replace(&mut context.viewer, "another".into());
        assert!(!sends(&state, name), "{name} as another account");
        state.context.as_mut().unwrap().viewer = wrote;
        assert!(sends(&state, name), "{name} back on the account");

        read_discussion(&mut state, cut());
        assert_eq!(sends(&state, name), unread, "{name} not returned");
    }
}

#[test]
fn a_quoted_comment_is_cut_to_its_first_line() {
    assert_eq!(first_line("\n  Why?  \nBecause."), Some("Why?".into()));
    assert_eq!(first_line(" \n"), None);
    let long = "é".repeat(81);
    assert_eq!(first_line(&long), Some(format!("{}…", "é".repeat(80))));
    assert_eq!(first_line(&long[2..]), Some("é".repeat(80)));
}

/// Another window can't have taken a comment from a save that was replaced
/// before it was written, but can have from an earlier one of the same text.
#[test]
fn a_cancelled_comment_forgets_the_save_that_never_was() {
    let directory = tempfile::tempdir().unwrap();
    let mut state = ready();
    state.cache = Some(Arc::new(cache::JsonStore::new(
        directory.path().join("cache"),
    )));
    let versions = |state: &State| -> Vec<String> {
        (state.discussion.saving.iter())
            .map(|save| save.version.clone())
            .collect()
    };
    let basis = |state: &State| state.discussion.cancelled.last().unwrap().basis.clone();
    drop(state.update_discussion(Action::Begin(anchor())));
    write_draft(&mut state, "Why twice?");
    // Begun as far as is known here, as its answer never comes.
    drop(state.persist_cache());
    let begun = versions(&state)[0].clone();

    state.drafts_dirty = true;
    let waits = state.persist_cache();
    let waiting = versions(&state)[1].clone();
    drop(state.update_discussion(Action::Cancel));
    assert_eq!(basis(&state), Some(waiting.clone()));
    drop(state.persist_cache());
    assert!(!versions(&state).contains(&waiting));
    assert_eq!(basis(&state), Some(begun.clone()));

    drop(state.update_discussion(Action::Undo));
    write_draft(&mut state, " Once will do.");
    drop(state.persist_cache());
    drop(state.update_discussion(Action::Cancel));
    assert!(basis(&state).is_some_and(|basis| basis != begun));
    drop(state.persist_cache());
    assert_eq!(basis(&state), None);
    assert_eq!(versions(&state).len(), 2);
    drop(waits);
}

/// What isn't saved yet when a comment is sent is saved after GitHub's answer,
/// as saving it before would lose that the comment was sent.
#[tokio::test]
async fn what_waits_when_a_comment_is_sent_is_saved_after_it() {
    use reanchor_receipt_tests::outputs;

    let directory = tempfile::tempdir().unwrap();
    let store: Arc<dyn cache::Store> =
        Arc::new(cache::JsonStore::new(directory.path().join("cache")));
    let (mut state, _) = commented("Reads well.");
    state.git = Arc::new(RemoteOnly);
    state.cache = Some(store.clone());
    let key = state.snapshot().unwrap().key;
    write_summary(&mut state, "Needs work");
    let posts = state.update_discussion(Action::PostComment);
    assert!(state.discussion.has_receipt());
    assert!(outputs(state.persist_cache()).await.is_empty());

    let Some(super::super::Action::Discussion(posted)) = outputs(posts).await.pop() else {
        panic!("an answer");
    };
    drop(state.update_discussion(posted));
    let task = state.persist_cache();
    for saved in outputs(task).await {
        drop(state.update_inner(saved));
    }
    assert!(!state.drafts_need_save());
    let saved = store.load(&key).unwrap().unwrap().drafts.unwrap();
    assert_eq!(saved.summary.trim_end(), "Needs work");
    assert_eq!(saved.comment, "");
    assert_eq!(saved.unknown, None);
}

/// What another window saved over may have been sent from there.
#[tokio::test]
async fn a_cancelled_copy_of_another_windows_draft_is_not_offered_back() {
    let directory = tempfile::tempdir().unwrap();
    let store: Arc<dyn cache::Store> =
        Arc::new(cache::JsonStore::new(directory.path().join("cache")));
    let save = async |state: &mut State| {
        state.cache_dirty = true;
        let task = state.persist_cache();
        for action in reanchor_receipt_tests::outputs(task).await {
            drop(state.update_inner(action));
        }
    };
    for (elsewhere, answered, rewritten) in [
        (false, true, false),
        (true, true, false),
        (true, false, false),
        (true, true, true),
    ] {
        let mut state = ready();
        state.cache = Some(store.clone());
        drop(state.update_discussion(Action::Begin(anchor())));
        write_draft(&mut state, "Why twice?");
        state.cache_dirty = true;
        let task = state.persist_cache();
        let mut answers = reanchor_receipt_tests::outputs(task).await;
        let Some(super::super::Action::CacheSaved { draft_version, .. }) = answers.last() else {
            panic!("a save's answer: {answers:?}");
        };
        let version = draft_version.clone();
        if answered {
            drop(state.update_inner(answers.remove(0)));
        }
        let mut other = ready();
        other.cache = Some(store.clone());
        if elsewhere {
            other.discussion.cache_version = version;
            other.discussion.drafts_saved = false;
            save(&mut other).await;
        }
        if rewritten {
            write_draft(&mut state, " Once will do.");
        }
        drop(state.update_discussion(Action::Cancel));
        assert!(offers_undo(&state));
        save(&mut state).await;
        // An answer that comes late still counts for the save after it.
        for answer in answers {
            drop(state.update_inner(answer));
        }
        assert_eq!(offers_undo(&state), !elsewhere || rewritten);
    }
}

/// A comment another window sent can't be sent from here too because it was
/// cancelled and taken up again before that was known.
#[tokio::test]
async fn a_comment_taken_up_again_too_soon_is_not_sent_twice() {
    let directory = tempfile::tempdir().unwrap();
    let store: Arc<dyn cache::Store> =
        Arc::new(cache::JsonStore::new(directory.path().join("cache")));
    let save = async |state: &mut State| {
        state.cache_dirty = true;
        state.discussion.drafts_saved = false;
        let task = state.persist_cache();
        for action in reanchor_receipt_tests::outputs(task).await {
            drop(state.update_inner(action));
        }
    };
    let mut state = ready();
    state.cache = Some(store.clone());
    drop(state.update_discussion(Action::Begin(anchor())));
    write_draft(&mut state, "Why twice?");
    save(&mut state).await;
    let taken = state.discussion.cache_version.clone();
    assert!(taken.is_some());

    // Cleared there as it is once it is posted.
    let mut other = ready();
    other.cache = Some(store);
    other.discussion.cache_version = taken.clone();
    save(&mut other).await;
    assert_eq!(other.cache_save_error, None);

    drop(state.update_discussion(Action::Cancel));
    let cleared = state.persist_cache();
    drop(state.update_discussion(Action::Undo));
    let undone = state.persist_cache();
    let cleared = reanchor_receipt_tests::outputs(cleared).await;
    let undone = reanchor_receipt_tests::outputs(undone).await;
    for answer in cleared.into_iter().chain(undone) {
        drop(state.update_inner(answer));
        assert_eq!(state.discussion.cache_version, taken);
    }
    assert!(state.cache_save_error.is_some());

    save(&mut state).await;
    assert!(state.cache_save_error.is_some(), "it was sent from there");
    drop(state.update_discussion(Action::Cancel));
    save(&mut state).await;
    assert!(!offers_undo(&state));
}

/// A comment whose save was refused is only here, even when the answer to the
/// save that cleared it comes first.
#[tokio::test]
async fn a_comment_that_was_never_saved_outlives_its_cancelling() {
    let directory = tempfile::tempdir().unwrap();
    let store: Arc<dyn cache::Store> =
        Arc::new(cache::JsonStore::new(directory.path().join("cache")));
    let mut other = ready();
    other.cache = Some(store.clone());
    other.discussion.comment = text_editor::Content::with_text("Reads well.");
    other.discussion.drafts_saved = false;
    other.cache_dirty = true;
    let task = other.persist_cache();
    for action in reanchor_receipt_tests::outputs(task).await {
        drop(other.update_inner(action));
    }
    assert_eq!(other.cache_save_error, None);

    let mut state = ready();
    drop(state.update_discussion(Action::Begin(anchor())));
    write_draft(&mut state, "Why twice?");
    drop(state.update_discussion(Action::Cancel));
    state.cache = Some(store);
    drop(state.update_discussion(Action::Undo));
    let undone = state.persist_cache();
    let undone = reanchor_receipt_tests::outputs(undone).await;
    drop(state.update_discussion(Action::Cancel));
    let cleared = state.persist_cache();
    let cleared = reanchor_receipt_tests::outputs(cleared).await;
    assert!(matches!(
        (undone.as_slice(), cleared.as_slice()),
        (
            [super::super::Action::CacheSaved { result: Err(_), .. }],
            [super::super::Action::CacheSaved {
                result: Ok(false),
                ..
            }]
        )
    ));
    for answer in cleared.into_iter().chain(undone) {
        drop(state.update_inner(answer));
        assert!(offers_undo(&state));
    }
    drop(state.update_discussion(Action::Undo));
    assert_eq!(draft(&state).unwrap().1, "Why twice?");
}

/// Once its removal is saved, what was cancelled here is only here, whatever
/// another window posts of its own.
#[tokio::test]
async fn a_cancelled_comment_can_be_taken_up_after_another_window_posted_its_own() {
    let directory = tempfile::tempdir().unwrap();
    let store: Arc<dyn cache::Store> =
        Arc::new(cache::JsonStore::new(directory.path().join("cache")));
    let save = async |state: &mut State| {
        state.cache_dirty = true;
        let task = state.persist_cache();
        for action in reanchor_receipt_tests::outputs(task).await {
            drop(state.update_inner(action));
        }
        assert_eq!(state.cache_save_error, None);
    };
    let mut state = ready();
    state.cache = Some(store.clone());
    drop(state.update_discussion(Action::Begin(anchor())));
    write_draft(&mut state, "Why twice?");
    save(&mut state).await;
    drop(state.update_discussion(Action::Cancel));
    save(&mut state).await;

    // Saved, then cleared as it is once it is posted.
    let mut other = ready();
    other.cache = Some(store);
    other.discussion.comment = text_editor::Content::with_text("Reads well.");
    other.discussion.drafts_saved = false;
    save(&mut other).await;
    other.discussion.comment = text_editor::Content::new();
    other.discussion.drafts_saved = false;
    save(&mut other).await;

    drop(state.update_discussion(Action::Undo));
    save(&mut state).await;
    assert!(!state.drafts_need_save());
    drop(state.update_discussion(Action::Cancel));
    save(&mut state).await;
    assert!(offers_undo(&state));
}

/// What a kept save left out is only here, even when that save held other
/// text that another window went on to send.
#[tokio::test]
async fn a_cancelled_comment_outlives_the_text_saved_after_it() {
    let directory = tempfile::tempdir().unwrap();
    let store: Arc<dyn cache::Store> =
        Arc::new(cache::JsonStore::new(directory.path().join("cache")));
    let save = async |state: &mut State| {
        state.cache_dirty = true;
        state.discussion.drafts_saved = false;
        let task = state.persist_cache();
        for action in reanchor_receipt_tests::outputs(task).await {
            drop(state.update_inner(action));
        }
        assert_eq!(state.cache_save_error, None);
    };
    let mut state = ready();
    state.cache = Some(store.clone());
    state.discussion.comment = text_editor::Content::with_text("Reads well.");
    drop(state.update_discussion(Action::Begin(anchor())));
    write_draft(&mut state, "Why twice?");
    save(&mut state).await;
    drop(state.update_discussion(Action::Cancel));
    save(&mut state).await;

    let mut other = ready();
    other.cache = Some(store);
    other.discussion.cache_version = state.discussion.cache_version.clone();
    save(&mut other).await;

    state.discussion.comment = text_editor::Content::new();
    save(&mut state).await;
    assert!(offers_undo(&state));
}

/// The answer to an earlier save says nothing about what was cancelled since,
/// and still tells which version another window may have taken it from.
#[test]
fn a_late_answer_leaves_what_was_cancelled_since() {
    let mut state = ready();
    drop(state.update_discussion(Action::Begin(anchor())));
    write_draft(&mut state, "Why twice?");
    state.drafts_saving("first".into(), None);
    state.drafts_saving("second".into(), None);
    state.draft_save_answered("first", DraftSaved::Kept);
    state.draft_save_answered("second", DraftSaved::Failed);
    drop(state.update_discussion(Action::Cancel));
    let basis = |state: &State| state.discussion.cancelled[0].basis.clone();
    assert_eq!(basis(&state).as_deref(), Some("first"));

    state.drafts_saving("third".into(), Some("first".into()));
    state.draft_save_answered("first", DraftSaved::Kept);
    assert_eq!(basis(&state).as_deref(), Some("first"));
    state.draft_save_answered("third", DraftSaved::Kept);
    assert_eq!(basis(&state), None);
}

#[test]
fn a_cancelled_edit_is_kept_only_when_it_changed_something() {
    let mut state = ready();
    read_discussion(&mut state, pending_comment());
    drop(state.update_discussion(Action::Edit("comment".into())));
    drop(state.update_discussion(Action::Cancel));
    assert!(!offers_undo(&state));
    drop(state.update_discussion(Action::Edit("comment".into())));
    write_draft(&mut state, " too");
    drop(state.update_discussion(Action::Cancel));
    drop(state.update_discussion(Action::Undo));
    assert_eq!(
        draft(&state),
        Some((
            Destination::Edit("comment".into()),
            "Rename this too".into()
        ))
    );
}

#[test]
fn a_deleted_comment_comes_back_as_a_new_draft() {
    let mut on_file = pending_comment();
    on_file.threads[0].line = None;
    let mut replied = pending_comment();
    let first = replied.threads[0].comments[0].clone();
    replied.threads[0].comments.insert(
        0,
        crate::github::PullRequestComment {
            id: Some("first".into()),
            ..first
        },
    );
    let line = Anchor {
        start_line: 7,
        ..anchor()
    };
    for (conversation, destination) in [
        (pending_comment(), Destination::Line(line)),
        (on_file, Destination::File("file.rs".into())),
        (replied, Destination::Reply("thread".into())),
    ] {
        let delete = |state: &mut State, outcome| {
            read_discussion(state, conversation.clone());
            drop(state.update_discussion(Action::Delete("comment".into())));
            drop(state.update_discussion(Action::Finished {
                generation: state.generation,
                outcome,
            }));
        };
        let mut state = ready();
        delete(&mut state, Outcome::Refused("No.".into()));
        assert!(!offers_undo(&state), "it is still there");

        let mut state = ready();
        delete(
            &mut state,
            Outcome::Unknown("The connection was lost.".into()),
        );
        assert!(!offers_undo(&state), "nobody knows yet");
        read_discussion(&mut state, PullRequestConversation::default());
        assert!(offers_undo(&state), "GitHub no longer has it");

        let mut state = ready();
        delete(&mut state, Outcome::Applied);
        assert_eq!(state.notice, None);
        assert!(offers_undo(&state));
        drop(state.update_discussion(Action::Undo));
        assert_eq!(draft(&state), Some((destination, "Rename this".into())));
    }
}

#[test]
fn deleting_and_undoing_a_cross_side_comment_drops_the_other_sides_start_line() {
    use crate::github::{AddReviewThreadRequest, ReviewThreadSubject};

    let cases = [
        // Cross-side with old start_line > new line: must not produce an
        // inverted, unpostable range (20..=10).
        (
            Some(10),
            Some(20),
            ReviewDiffSide::Right,
            Some(ReviewDiffSide::Left),
            Destination::Line(Anchor {
                path: "file.rs".into(),
                side: ReviewDiffSide::Right,
                start_line: 10,
                line: 10,
            }),
        ),
        // Cross-side with old start_line <= new line: must not silently map
        // the old side's line number onto the new side (Right:3..=10).
        (
            Some(10),
            Some(3),
            ReviewDiffSide::Right,
            Some(ReviewDiffSide::Left),
            Destination::Line(Anchor {
                path: "file.rs".into(),
                side: ReviewDiffSide::Right,
                start_line: 10,
                line: 10,
            }),
        ),
        // Same-side multi-line (explicit or implicit start_side) stays a range.
        (
            Some(7),
            Some(4),
            ReviewDiffSide::Right,
            Some(ReviewDiffSide::Right),
            Destination::Line(Anchor {
                path: "file.rs".into(),
                side: ReviewDiffSide::Right,
                start_line: 4,
                line: 7,
            }),
        ),
        (
            Some(7),
            Some(4),
            ReviewDiffSide::Left,
            None,
            Destination::Line(Anchor {
                path: "file.rs".into(),
                side: ReviewDiffSide::Left,
                start_line: 4,
                line: 7,
            }),
        ),
        // Malformed inverted or zero start_line collapses to the thread's line.
        (
            Some(7),
            Some(12),
            ReviewDiffSide::Right,
            Some(ReviewDiffSide::Right),
            Destination::Line(Anchor {
                path: "file.rs".into(),
                side: ReviewDiffSide::Right,
                start_line: 7,
                line: 7,
            }),
        ),
        (
            Some(7),
            Some(0),
            ReviewDiffSide::Right,
            Some(ReviewDiffSide::Right),
            Destination::Line(Anchor {
                path: "file.rs".into(),
                side: ReviewDiffSide::Right,
                start_line: 7,
                line: 7,
            }),
        ),
        // Malformed zero line falls back to a file comment.
        (
            Some(0),
            None,
            ReviewDiffSide::Right,
            None,
            Destination::File("file.rs".into()),
        ),
    ];

    for (line, start_line, side, start_side, expected) in cases {
        let mut conversation = pending_comment();
        let thread = &mut conversation.threads[0];
        thread.line = line;
        thread.start_line = start_line;
        thread.side = side;
        thread.start_side = start_side;

        let mut state = ready();
        read_discussion(&mut state, conversation);
        drop(state.update_discussion(Action::Delete("comment".into())));
        drop(state.update_discussion(Action::Finished {
            generation: state.generation,
            outcome: Outcome::Applied,
        }));
        assert!(offers_undo(&state));
        drop(state.update_discussion(Action::Undo));
        assert_eq!(
            draft(&state),
            Some((expected.clone(), "Rename this".into()))
        );

        if let Destination::Line(anchor) = expected {
            let request = AddReviewThreadRequest {
                review_id: "PRR_1".into(),
                path: anchor.path,
                subject: ReviewThreadSubject::Lines {
                    line: anchor.line,
                    side: anchor.side,
                    start_line: (anchor.start_line != anchor.line).then_some(anchor.start_line),
                    start_side: (anchor.start_line != anchor.line).then_some(anchor.side),
                },
                body: "Rename this".into(),
            };
            assert!(request.validate().is_ok(), "undone draft must be postable");
        }
    }
}

/// A draft comment's Edit and Delete are icons in its card that say,
/// while disabled, why: GitHub's own refusal, or the review write that
/// has to finish first.
#[test]
fn a_draft_comments_disabled_actions_say_why() {
    use cosmic::iced::advanced::{Layout, layout, mouse, widget::Tree};
    let mut state = ready();
    read_discussion(&mut state, pending_comment());
    let described = |state: &State, name: &str| {
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let mut element = state.annotation_at("file.rs", None, Some(7), false, None);
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, iced::Size::new(900.0, 2_000.0)),
        );
        let nodes =
            element
                .as_widget()
                .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
        nodes
            .root()
            .iter()
            .chain(nodes.children())
            .map(|node| node.node())
            .find(|node| node.label() == Some(name))
            .unwrap_or_else(|| panic!("{name}"))
            .description()
            .map(str::to_owned)
    };
    assert_eq!(
        described(&state, "Edit draft comment").as_deref(),
        Some("GitHub doesn't allow you to edit this comment")
    );
    assert_eq!(
        described(&state, "Delete draft comment"),
        None,
        "it can be deleted"
    );
    // Waiting wouldn't let the reader edit it, so GitHub's refusal
    // stays the reason while a write is in flight.
    state.discussion.busy = true;
    assert_eq!(
        described(&state, "Edit draft comment").as_deref(),
        Some("GitHub doesn't allow you to edit this comment")
    );
    assert_eq!(
        described(&state, "Delete draft comment").as_deref(),
        Some("Your review change is still being sent. Try again once it's done.")
    );

    let mut published = published_comment();
    published.threads[0].comments[0].viewer_can_update = false;
    read_discussion(&mut state, published);
    assert_eq!(
        described(&state, "Edit comment").as_deref(),
        Some("GitHub doesn't allow you to edit this comment")
    );
}

#[test]
fn a_published_comment_is_edited_in_the_same_box() {
    use crate::pull_request_review::tests::{element_texts, press_named};
    let mut state = ready();
    read_discussion(&mut state, published_comment());
    let presses = |state: &State, name: &str| {
        press_named(|| state.annotation("file.rs", None, Some(7), false), name)
    };
    assert!(presses(&state, "Delete draft comment").is_none());
    let pressed = presses(&state, "Edit comment").unwrap().pop().unwrap();
    drop(state.update_inner(pressed));
    assert_eq!(
        draft(&state),
        Some((Destination::Edit("comment".into()), "Rename this".into()))
    );
    let texts = element_texts(state.annotation("file.rs", None, Some(7), false));
    for (text, shown) in [
        ("Edit comment", true),
        ("Save comment", true),
        ("Add to review", false),
        ("Comment now", false),
    ] {
        assert_eq!(texts.iter().any(|shows| shows == text), shown, "{text}");
    }

    let saves = |state: &State| {
        let pressed = presses(state, "Save comment").unwrap();
        pressed.iter().any(asks_to_send)
    };
    assert!(!saves(&state), "nothing changed yet");
    write_draft(&mut state, " too");
    assert!(saves(&state));
}

/// A box opened and left as it was gives way to the next one.
#[test]
fn an_unchanged_edit_gives_way_to_another_comment() {
    let (mut state, _) = editing("");
    drop(state.update_discussion(Action::Begin(anchor())));
    assert_eq!(
        draft(&state),
        Some((Destination::Line(anchor()), String::new()))
    );
    drop(state.update_discussion(Action::Edit("comment".into())));
    write_draft(&mut state, " too");
    drop(state.update_discussion(Action::Begin(anchor())));
    assert!(matches!(draft(&state), Some((Destination::Edit(_), _))));
    assert_eq!(
        state.notice.as_deref(),
        Some("Save or cancel the open comment first.")
    );
}

/// Runs a save of the open comment, and has what GitHub answered.
async fn save_comment(state: &mut State) {
    let task = state.update_discussion(Action::Save);
    let answer = reanchor_receipt_tests::outputs(task).await.pop();
    let Some(super::super::Action::Discussion(finished)) = answer else {
        panic!("an answer: {answer:?}");
    };
    drop(state.update_discussion(finished));
}

/// Text written elsewhere is replaced only once the person was told of it and
/// it is on screen.
#[tokio::test]
async fn a_refused_edit_keeps_its_text_and_takes_the_comment_as_it_is_now() {
    let (mut state, api) = editing(" too");
    let mut changed = published_comment();
    changed.threads[0].resolved = true;
    changed.threads[0].comments[0].body = "Rename both".into();
    *api.conversation.lock().unwrap() = changed.clone();
    // Read in the background, it may not have been noticed.
    read_discussion(&mut state, changed.clone());

    for _ in 0..2 {
        save_comment(&mut state).await;
        assert_eq!(state.notice.as_deref(), Some(discussion::CHANGED_ELSEWHERE));
        assert_eq!(draft(&state).unwrap().1, "Rename this too");
        assert!(api.updates.lock().unwrap().is_empty());
    }

    state.discussion.drafts_saved = true;
    read_discussion(&mut state, changed);
    assert!(state.drafts_need_save(), "with the comment it now changes");
    assert!(state.discussion.expanded.contains("thread"));
    save_comment(&mut state).await;
    assert_eq!(
        *api.updates.lock().unwrap(),
        [("comment".to_owned(), "Rename this too".to_owned())]
    );
    assert_eq!(draft(&state), None);
    assert_eq!(state.notice.as_deref(), Some("Comment updated."));
}

#[tokio::test(start_paused = true)]
async fn an_unanswered_edit_settles_when_github_shows_it() {
    for (body, arrived) in [("Rename this too\r\n", true), ("Rename this", false)] {
        let (mut state, api) = editing(" too");
        drop(state.update_discussion(Action::Save));
        api.conversation.lock().unwrap().threads[0].comments[0].body = body.into();
        let looking = lose_answer(&mut state);
        assert!(!asks(&state), "GitHub knows");

        state.discussion.drafts_saved = true;
        drop(state.take_effects());
        found(&mut state, looking).await;
        read_discussion(&mut state, api.conversation.lock().unwrap().clone());
        // The box went from under the keyboard, which goes back to Edit.
        let back = Effect::CatchKeyboard(Some(state.edit_id("comment")));
        assert_eq!(state.take_effects().contains(&back), arrived, "{body}");
        assert!(!asks(&state), "{body}");
        assert_eq!(draft(&state).is_none(), arrived, "{body}");
        assert!(state.drafts_need_save(), "{body}");
        let said = state.notice.as_deref().unwrap();
        assert_eq!(said.contains("your edit is there"), arrived, "{said}");
        assert_eq!(said.contains("save it again"), !arrived, "{said}");
    }
}

fn sending() -> cache::Sending {
    cache::Sending {
        by: ready().context.clone().unwrap().viewer,
        at_ms: crate::live_read::now_ms(),
        undated: false,
    }
}

/// The looking that a lost answer starts.
fn lose_answer(state: &mut State) -> ActionTask {
    state.update_discussion(Action::Finished {
        generation: state.generation,
        outcome: Outcome::Unknown("The connection was lost.".into()),
    })
}

async fn found(state: &mut State, looking: ActionTask) {
    let found = reanchor_receipt_tests::outputs_within(Duration::from_secs(300), looking)
        .await
        .pop();
    let Some(super::super::Action::Discussion(found @ Action::Found { .. })) = found else {
        panic!("what GitHub shows: {found:?}");
    };
    drop(state.update_discussion(found));
}

fn notice_texts(state: &State) -> Vec<String> {
    (state.discussion_notice(false))
        .map(crate::pull_request_review::tests::element_texts)
        .unwrap_or_default()
}

/// Whether the person is asked what became of a write.
fn asks(state: &State) -> bool {
    notice_texts(state).iter().any(|text| text == "It's there")
}

/// Everything that happened on the pull request: each comment by who wrote
/// it, and how many seconds after `since`.
fn activity(since: &cache::Sending, comments: &[(&str, i64, &str)]) -> PullRequestActivity {
    let sent = jiff::Timestamp::from_millisecond(since.at_ms as i64).unwrap();
    let entries = comments.iter().map(|(by, seconds, body)| ActivityEntry {
        by: Some((*by).into()),
        at: (sent + jiff::SignedDuration::from_secs(*seconds)).to_string(),
        what: Happened::Commented {
            id: "comment".into(),
            body: (*body).into(),
            url: "https://github.com/o/r/pull/1#issuecomment-1".into(),
            hidden: false,
        },
    });
    PullRequestActivity {
        head_oid: "a".repeat(40),
        labels: Vec::new(),
        assignees: Vec::new(),
        milestone: None,
        reviewers: Vec::new(),
        closes: Vec::new(),
        checks: Vec::new(),
        unlisted_checks: 0,
        entries: entries.collect(),
        earlier: false,
    }
}

/// "Reads well.", posted as the pull request's own comment without an answer
/// since, and the GitHub it may be on.
fn lost_comment() -> (State, Arc<ScriptedApi>, ActionTask, cache::Sending) {
    let (mut state, api) = commented("Reads well.");
    drop(state.update_discussion(Action::PostComment));
    assert!(state.discussion.busy);
    let looking = lose_answer(&mut state);
    let sending = state.discussion.sending.clone().unwrap();
    (state, api, looking, sending)
}

fn answers(api: &ScriptedApi, answers: Vec<Result<PullRequestActivity, &str>>) {
    *api.activities.lock().unwrap() = (answers.into_iter())
        .map(|answer| answer.map_err(str::to_owned))
        .collect();
    api.activity_calls
        .store(0, std::sync::atomic::Ordering::SeqCst);
}

fn reads(api: &ScriptedApi) -> usize {
    api.activity_calls.load(std::sync::atomic::Ordering::SeqCst)
}

#[tokio::test(start_paused = true)]
async fn a_comment_github_lists_late_is_found_and_gone_from_the_box() {
    let (mut state, api, looking, sending) = lost_comment();
    let viewer = sending.by.clone();
    answers(
        &api,
        vec![
            Ok(activity(&sending, &[("someone", 1, "Reads well.")])),
            Ok(activity(
                &sending,
                &[
                    ("someone", 1, "Reads well."),
                    (&viewer, 1, "Reads well.\r\n"),
                ],
            )),
        ],
    );
    assert!(!asks(&state));
    assert!(!state.can_mutate_discussion(), "it isn't sent meanwhile");
    found(&mut state, looking).await;
    assert_eq!(reads(&api), 2);
    assert_eq!(state.discussion.comment.text(), "");
    assert!(state.drafts_need_save());
    assert_eq!(
        state.notice.as_deref(),
        Some("GitHub’s answer was lost, but your comment is there.")
    );
}

/// Presses Post once the review is read again, and takes GitHub's answer.
async fn post_again(state: &mut State, api: &ScriptedApi) {
    read_discussion(state, api.conversation.lock().unwrap().clone());
    state.git = Arc::new(RemoteOnly);
    state.load = LoadState::Ready;
    let post = state.update_discussion(Action::PostComment);
    assert!(state.discussion.busy);
    for answer in reanchor_receipt_tests::outputs(post).await {
        drop(state.update_inner(answer));
    }
}

/// However often it is pressed, and in whichever window, the one before is
/// looked for, and what GitHub doesn't tell is asked about.
#[tokio::test(start_paused = true)]
async fn nothing_is_posted_again_until_it_is_known_not_to_be_there() {
    let (mut state, api, looking, sending) = lost_comment();
    answers(&api, vec![Ok(activity(&sending, &[]))]);
    found(&mut state, looking).await;
    let drafts = serde_json::to_string(&state.local_drafts()).unwrap();
    let parked = std::mem::take(&mut state.discussion).into_draft_state();
    assert_eq!(parked.missed.len(), 1, "gone to another pull request");

    let (mut state, api) = commented("");
    state.restore_drafts(serde_json::from_str(&drafts).unwrap(), None);
    for _ in 0..2 {
        answers(&api, vec![Err("No route to GitHub")]);
        post_again(&mut state, &api).await;
        assert_eq!(reads(&api), 1);
        let said = state.discussion.comment_error.as_deref().unwrap();
        assert!(said.contains("No route to GitHub"), "{said}");
    }

    let hour_later = activity(&sending, &[(&sending.by, 3600, "Reads well.")]);
    answers(&api, vec![Ok(hour_later)]);
    post_again(&mut state, &api).await;
    assert!(asks(&state));
    assert_eq!(state.discussion.sending, Some(sending));
    assert!(api.comments.lock().unwrap().is_empty());
    assert_eq!(state.discussion.comment.text(), "Reads well.");

    drop(state.update_discussion(Action::Settle { arrived: false }));
    post_again(&mut state, &api).await;
    assert_eq!(api.comments.lock().unwrap().len(), 1);
    assert_eq!(state.discussion.comment.text(), "");
    assert!(state.discussion.missed.is_empty());
}

/// Whoever looked on GitHub, as it can't be read here, isn't held up by that.
#[tokio::test(start_paused = true)]
async fn what_the_person_says_is_not_there_is_posted_though_github_cannot_be_read() {
    let (mut state, api, looking, _) = lost_comment();
    answers(&api, vec![Err("No route to GitHub")]);
    found(&mut state, looking).await;
    assert!(asks(&state));
    assert!(api.comments.lock().unwrap().is_empty());

    drop(state.update_discussion(Action::Settle { arrived: false }));
    post_again(&mut state, &api).await;
    assert_eq!(api.comments.lock().unwrap().len(), 1);
    assert_eq!(state.discussion.comment.text(), "");
    assert!(state.discussion.missed.is_empty());
}

/// It is posted again only when the person says so, and not if it has turned
/// up by then.
#[tokio::test(start_paused = true)]
async fn a_comment_that_is_not_there_can_be_posted_again_but_never_twice() {
    for turned_up in [false, true] {
        let (mut state, api, looking, sending) = lost_comment();
        let viewer = sending.by.clone();
        answers(&api, vec![Ok(activity(&sending, &[]))]);
        found(&mut state, looking).await;
        assert_eq!(reads(&api), 2, "GitHub may list it late");
        assert_eq!(state.discussion.comment.text(), "Reads well.");
        assert!(state.notice.as_deref().unwrap().contains("post it again"));
        assert!(!asks(&state));
        assert!(api.comments.lock().unwrap().is_empty());

        if turned_up {
            let late = activity(&sending, &[(&viewer, 2, "Reads well.")]);
            answers(&api, vec![Ok(late)]);
        }
        post_again(&mut state, &api).await;
        assert_eq!(api.comments.lock().unwrap().len(), usize::from(!turned_up));
        assert_eq!(state.discussion.comment.text(), "");
    }
}

#[tokio::test(start_paused = true)]
async fn a_github_that_cannot_be_read_is_said_and_tried_again() {
    let (mut state, api, looking, sending) = lost_comment();
    answers(&api, vec![Err("No route to GitHub")]);
    found(&mut state, looking).await;
    assert_eq!(reads(&api), 2, "no loop");
    assert!(asks(&state));
    let texts = notice_texts(&state);
    assert!(
        (texts.iter())
            .any(|text| text.starts_with("GitHub can’t be read")
                && text.contains("No route to GitHub")),
        "{texts:?}"
    );
    assert_eq!(state.discussion.comment.text(), "Reads well.");

    let viewer = sending.by.clone();
    let there = activity(&sending, &[(&viewer, 0, "Reads well.")]);
    answers(&api, vec![Ok(there)]);
    let again = state.update_discussion(Action::LookAgain);
    assert!(!asks(&state), "it is being looked for");
    found(&mut state, again).await;
    assert_eq!(reads(&api), 1);
    assert_eq!(state.discussion.comment.text(), "");
}

/// A window opened later, or beside the one that sent it, looks once it has
/// read the review.
#[tokio::test(start_paused = true)]
async fn a_lost_answer_is_looked_for_once_the_review_is_read_again() {
    let (state, _, _, sending) = lost_comment();
    let drafts: Option<cache::Drafts> =
        serde_json::from_str(&serde_json::to_string(&state.local_drafts()).unwrap()).unwrap();
    for (secs_ago, older, reads_made) in [(0, false, 2), (600, false, 1), (600, true, 1)] {
        let (mut restored, api) = commented("");
        let mut drafts = drafts.clone().unwrap();
        let mut sending = sending.clone();
        sending.at_ms -= secs_ago * 1000;
        // Released versions saved neither who sent it nor when.
        drafts.sending = (!older).then(|| sending.clone());
        sending.undated = older;
        restored.restore_drafts(Some(drafts), None);
        restored.date_lost_write(&sending.by, sending.at_ms);
        assert_eq!(restored.discussion.sending.as_ref(), Some(&sending));
        answers(&api, vec![Ok(activity(&sending, &[]))]);
        let looking = restored.look_for_lost_write();
        drop(restored.look_for_lost_write());
        found(&mut restored, looking).await;
        assert_eq!(reads(&api), reads_made, "{secs_ago}");
        assert_eq!(restored.discussion.unknown, None);
        assert_eq!(restored.discussion.comment.text(), "Reads well.");
    }
}

#[tokio::test(start_paused = true)]
async fn a_lost_approval_is_found_and_only_its_kind_counts() {
    for (state_there, arrived) in [("APPROVED", true), ("COMMENTED", false)] {
        let (mut state, api) = commented("");
        write_summary(&mut state, "Good");
        drop(state.update_discussion(Action::Event(ReviewEvent::Approve)));
        drop(state.update_discussion(Action::PrepareSubmit));
        drop(state.update_discussion(Action::ConfirmSubmit));
        let looking = lose_answer(&mut state);
        let sending = state.discussion.sending.clone().unwrap();
        let mut there = activity(&sending, &[(&sending.by, 1, "")]);
        there.entries[0].what = Happened::Reviewed {
            id: "review".into(),
            state: crate::github::RemoteValue(state_there.into()),
            body: "Good".into(),
            url: "https://github.com/o/r/pull/1#pullrequestreview-1".into(),
            comments: 0,
            hidden: false,
        };
        answers(&api, vec![Ok(there)]);
        found(&mut state, looking).await;
        assert_eq!(state.discussion.summary.text().is_empty(), arrived);
        assert!(state.discussion.confirmation.is_none());
        let said = state.notice.as_deref().unwrap();
        assert_eq!(said.contains("your review is there"), arrived, "{said}");
    }
}

#[test]
fn an_edit_left_halfway_comes_back_with_what_it_started_from() {
    let (state, _) = editing(" too");
    let saved = serde_json::to_value(state.local_drafts()).unwrap();
    let mut older = saved.clone();
    let composer = older["composer"].as_object_mut().unwrap();
    composer.remove("original").unwrap();
    for (saved, original) in [(saved, Some("Rename this")), (older, None)] {
        let mut restored = ready();
        restored.restore_drafts(serde_json::from_value(saved).unwrap(), None);
        assert_eq!(draft(&restored).unwrap().1, "Rename this too");
        let composer = restored.discussion.composer.as_ref().unwrap();
        assert_eq!(composer.original.as_deref(), original);
    }
}

#[test]
fn thread_index_keeps_sides_and_outdated_discussions_separate() {
    let mut state = ready();
    let thread = |id: &str, side, outdated| PullRequestReviewThread {
        id: id.into(),
        path: "file.rs".into(),
        line: Some(7),
        start_line: None,
        side,
        start_side: None,
        outdated,
        resolved: false,
        collapsed: false,
        viewer_can_resolve: true,
        viewer_can_unresolve: false,
        comments: vec![],
        truncated: false,
    };
    let conversation = PullRequestConversation {
        threads: vec![
            thread("left", ReviewDiffSide::Left, false),
            thread("right", ReviewDiffSide::Right, false),
            thread("outdated", ReviewDiffSide::Right, true),
        ],
        ..Default::default()
    };
    drop(state.update_discussion(Action::Loaded {
        generation: state.generation,
        load: state.load_generation,
        result: Ok(Arc::new(conversation)),
    }));
    let ids = |old, new, leading| {
        state
            .threads_on("file.rs", old, new, leading)
            .map(|t| t.id.as_str())
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(Some(7), None, false), ["left"]);
    assert_eq!(ids(None, Some(7), false), ["right"]);
    assert_eq!(ids(None, None, true), ["outdated"]);
    let fallback = |bounds| {
        state
            .threads_at("file.rs", None, None, true, Some(bounds))
            .map(|thread| thread.id.as_str())
            .collect::<Vec<_>>()
    };
    assert_eq!(fallback([7, 6]), ["outdated", "right"]);
    assert_eq!(fallback([0, 0]), ["outdated", "left", "right"]);
    assert_eq!(fallback([7, 7]), ["outdated"]);
    drop(state.update_discussion(Action::Reply("right".into())));
    assert!(state.composer_at("file.rs", None, None, true, Some([0, 0])));
    assert!(!state.composer_at("file.rs", None, None, true, Some([7, 7])));
    assert_eq!(state.draft_path(), Some("file.rs"));
}

/// A comment stays where it was started while the review shows another file
/// or its description, so the list of files says where that is.
#[test]
fn a_comment_not_sent_stays_with_its_file() {
    let mut state = ready();
    assert_eq!(state.draft_path(), None);
    drop(state.update_discussion(Action::Begin(anchor())));
    state.selected = None;
    assert_eq!(state.draft_path(), Some("file.rs"));
    drop(state.update_discussion(Action::Cancel));
    assert_eq!(state.draft_path(), None);
}

#[test]
fn review_popover_is_disclosed_on_demand_and_closing_it_drops_a_confirmation() {
    let mut state = ready();
    state.discussion.summary = text_editor::Content::with_text("Review summary");
    assert!(!state.discussion.review_open, "submission starts hidden");
    drop(state.update_discussion(Action::ToggleReview));
    assert!(state.discussion.review_open);
    drop(state.update_discussion(Action::PrepareSubmit));
    assert!(state.discussion.confirmation.is_some());
    drop(state.update_discussion(Action::CloseReview));
    assert!(!state.discussion.review_open);
    assert!(
        state.discussion.confirmation.is_none(),
        "reopening must not land on a stale confirmation"
    );
}

/// On your own pull request the popover says once, beside the choices it
/// greys, that you can only comment, and on another's not at all.
#[test]
fn a_review_of_your_own_pull_request_says_once_what_you_cannot_do() {
    for own in [true, false] {
        let mut state = ready();
        state.context.as_mut().unwrap().viewer_is_author = own;
        drop(state.update_discussion(Action::ToggleReview));
        let texts = crate::pull_request_review::tests::element_texts(state.review_popup_for_test());
        let said: Vec<_> = texts
            .iter()
            .filter(|text| text.contains("your own pull request"))
            .collect();
        if own {
            assert_eq!(
                said,
                ["You can’t approve or request changes on your own pull request."]
            );
        } else {
            assert!(said.is_empty(), "{said:?}");
        }
    }
}

#[test]
fn a_submitted_review_closes_its_popover_and_resets_the_draft() {
    let mut state = ready();
    drop(state.update_discussion(Action::ToggleReview));
    drop(state.update_discussion(Action::Event(ReviewEvent::Approve)));
    state.discussion.summary = text_editor::Content::with_text("Ship it");
    state.discussion.busy = true;
    state.discussion.submitting = true;
    drop(state.update_discussion(Action::Finished {
        generation: state.generation,
        outcome: Outcome::Applied,
    }));
    assert!(!state.discussion.review_open);
    let back = Effect::ReturnKeyboard(Some(state.question_ids.review.clone()));
    assert!(state.take_effects().contains(&back));
    assert_eq!(state.discussion.event, ReviewEvent::Comment);
    assert!(state.discussion.summary.text().trim().is_empty());
    assert_eq!(state.notice.as_deref(), Some("Review submitted to GitHub."));
}

#[test]
fn a_refused_submission_keeps_the_popover_and_its_draft() {
    for (outcome, said) in [
        (
            Outcome::Declined("No.".into()),
            "GitHub didn’t accept the review. No.",
        ),
        (
            Outcome::Refused("New commits were pushed.".into()),
            "Not sent. New commits were pushed.",
        ),
    ] {
        let mut state = ready();
        drop(state.update_discussion(Action::ToggleReview));
        state.discussion.summary = text_editor::Content::with_text("Needs work");
        state.discussion.busy = true;
        state.discussion.submitting = true;
        drop(state.update_discussion(Action::Finished {
            generation: state.generation,
            outcome,
        }));
        assert!(state.discussion.review_open);
        assert!(
            !state
                .take_effects()
                .iter()
                .any(|effect| matches!(effect, Effect::ReturnKeyboard(_))),
            "the person is still in the popover"
        );
        assert_eq!(state.discussion.summary.text().trim(), "Needs work");
        assert_eq!(state.discussion.submit_error.as_deref(), Some(said));
        assert!(
            state.notice.is_none(),
            "the refusal belongs in the popover, not under it"
        );
    }
}

/// Discarding a blocking local comment from inside the Finish review popover
/// keeps keyboard focus inside the still-open popover instead of yanking it
/// back to the Finish review trigger behind it.
#[test]
fn discarding_a_local_comment_from_the_review_popover_keeps_focus_in_the_popover() {
    let mut state = ready();
    drop(state.update_discussion(Action::BeginFile("file.rs".into())));
    drop(
        state.update_discussion(Action::Composer(text_editor::Action::Edit(
            text_editor::Edit::Insert('x'),
        ))),
    );
    drop(state.update_discussion(Action::ToggleReview));
    assert!(state.discussion.review_open);
    assert!(state.discussion.composer.is_some());
    drop(state.take_effects());

    let task = state.update_discussion(Action::Cancel);
    assert!(state.discussion.review_open);
    assert!(state.discussion.composer.is_none());
    assert!(
        !state
            .take_effects()
            .iter()
            .any(|effect| matches!(effect, Effect::ReturnKeyboard(_))),
        "the person is still in the open review popover"
    );
    assert!(crate::ui_controls::focuses(
        task,
        &state.question_ids.summary
    ));
}

/// While GitHub can't be asked, Submit says until when, rather than to submit
/// again after a read that never starts.
#[test]
fn submitting_during_a_rate_limit_says_until_when() {
    use crate::github::polling;

    for limited in [true, false] {
        // Private hosts, so no other test shares their polling budget.
        let host = format!("submit-while-limited-{limited}.invalid");
        let mut state = ready();
        state.target.as_mut().unwrap().repository =
            GitHubRepoKey::new(&host, None, "o", "r").unwrap();
        let host = state.target.as_ref().unwrap().repository.authority();
        if limited {
            polling::pause(&host, polling::RateLimit::secondary(polling::now() + 120));
        } else {
            polling::failed_scoped(&host);
        }
        state.discussion.rewritten = true;
        drop(state.update_discussion(Action::PrepareSubmit));
        let said = state.discussion.submit_error.as_deref().unwrap();
        assert_eq!(said.contains("Retrying at"), limited, "{said}");
        assert_eq!(said.contains("submit again"), !limited, "{said}");
        assert_eq!(
            state.refreshing, !limited,
            "a press doesn't wait out a failure"
        );
        assert_eq!(state.review_catch_up_owed, limited);
        assert!(state.discussion.confirmation.is_none());

        read_discussion(&mut state, pending_comment());
        let said = state.discussion.submit_error.as_deref().unwrap();
        assert!(!said.contains("Retrying at"), "the limit is over: {said}");
        assert!(said.contains("submit again"), "{said}");
    }
}

/// The time a rate limit named is over by the time the read after it fails.
#[test]
fn a_refused_submission_names_no_time_that_is_over() {
    for discussion in [false, true] {
        let mut state = ready();
        state.target.as_mut().unwrap().repository =
            GitHubRepoKey::new("submit-after-the-limit.invalid", None, "o", "r").unwrap();
        state.discussion.submit_error = Some(format!("{UNREAD} Retrying at 9:00."));
        let (generation, load) = (state.generation, state.load_generation);
        let lost = "The connection was lost.";
        drop(if discussion {
            state.update_discussion(Action::Loaded {
                generation,
                load,
                result: Err(lost.into()),
            })
        } else {
            state.update_inner(super::super::Action::Loaded {
                generation,
                load,
                result: Err(lost.into()),
            })
        });
        assert_eq!(
            state.discussion.submit_error,
            Some(format!("{UNREAD} {lost}"))
        );
    }
}

#[test]
fn a_refused_comment_keeps_its_notice_through_the_reload_it_starts() {
    let mut state = ready();
    // A private host, so no other test's polling budget can block the reload.
    state.target.as_mut().unwrap().repository =
        GitHubRepoKey::new("refused-notice-reload.invalid", None, "o", "r").unwrap();
    state.discussion.busy = true;
    drop(state.update_discussion(Action::Finished {
        generation: state.generation,
        outcome: Outcome::Refused("pending review belongs to another commit".into()),
    }));
    assert!(state.refreshing, "the outcome reloads the review");
    let reload = Arc::new(loaded(vec![entry("file.rs", ChangeKind::Modified)], vec![]));
    drop(state.update(super::super::Action::Loaded {
        generation: state.generation,
        load: state.load_generation,
        result: Ok(Arc::clone(&reload)),
    }));
    assert_eq!(
        state.notice.as_deref(),
        Some("pending review belongs to another commit"),
        "the reload must not erase why nothing was posted"
    );
    drop(state.update(super::super::Action::Loaded {
        generation: state.generation,
        load: state.load_generation,
        result: Ok(reload),
    }));
    assert!(state.notice.is_none(), "only that one reload keeps it");
}

#[test]
fn a_lost_submission_closes_the_popover_over_its_warning() {
    let mut state = ready();
    drop(state.update_discussion(Action::ToggleReview));
    state.discussion.busy = true;
    state.discussion.submitting = true;
    state.discussion.sent = Some(cache::Sent::Summary);
    state.discussion.sending = Some(sending());
    drop(state.update_discussion(Action::Finished {
        generation: state.generation,
        outcome: Outcome::Unknown("lost".into()),
    }));
    assert!(!state.discussion.review_open);
    assert!(state.discussion.unknown.is_some());
}

#[test]
fn confirming_keeps_the_confirmation_on_screen_while_submitting() {
    let mut state = ready();
    state.discussion.summary = text_editor::Content::with_text("Review summary");
    drop(state.update_discussion(Action::ToggleReview));
    drop(state.update_discussion(Action::PrepareSubmit));
    drop(state.update_discussion(Action::CancelSubmit));
    assert!(state.discussion.confirmation.is_none());
    assert!(state.discussion.review_open);
    drop(state.update_discussion(Action::PrepareSubmit));
    drop(state.update_discussion(Action::ConfirmSubmit));
    assert!(state.discussion.busy && state.discussion.submitting);
    assert!(state.discussion.confirmation.is_some());
    drop(state.update_discussion(Action::CancelSubmit));
    assert!(
        state.discussion.confirmation.is_some(),
        "Back cannot dismiss the confirmation while GitHub is receiving it"
    );
    drop(state.update_discussion(Action::CloseReview));
    assert!(
        state.discussion.review_open,
        "an in-flight submission keeps its progress visible"
    );
}

#[test]
fn drafts_accept_typing_during_a_background_refresh() {
    let mut state = ready();
    drop(state.update_discussion(Action::BeginFile("file.rs".into())));
    state.refreshing = true;
    assert!(state.can_mutate_discussion());
    let typed = text_editor::Action::Edit(text_editor::Edit::Insert('x'));
    drop(state.update_discussion(Action::Composer(typed.clone())));
    drop(state.update_discussion(Action::Summary(typed.clone())));
    assert_eq!(
        state
            .discussion
            .composer
            .as_ref()
            .unwrap()
            .content
            .text()
            .trim(),
        "x"
    );
    assert_eq!(state.discussion.summary.text().trim(), "x");
    // A write in flight replaces the draft when it lands, so it is held.
    state.discussion.busy = true;
    drop(state.update_discussion(Action::Composer(typed)));
    assert_eq!(
        state
            .discussion
            .composer
            .as_ref()
            .unwrap()
            .content
            .text()
            .trim(),
        "x"
    );
    // Preview and Cancel are just as local, but not while a write is in
    // flight.
    drop(state.update_discussion(Action::Preview));
    assert!(!state.discussion.composer.as_ref().unwrap().preview);
    drop(state.update_discussion(Action::Cancel));
    assert!(state.discussion.composer.is_some());
    state.discussion.busy = false;
    drop(state.update_discussion(Action::Preview));
    assert!(state.discussion.composer.as_ref().unwrap().preview);
    drop(state.update_discussion(Action::Cancel));
    assert!(state.discussion.composer.is_none());
}

#[test]
fn a_file_comment_opens_above_the_diff_of_the_selected_file_only() {
    let mut state = ready();
    drop(state.update_discussion(Action::BeginFile("other.rs".into())));
    assert!(state.discussion.composer.is_none());
    drop(state.take_effects());

    drop(state.update_discussion(Action::BeginFile("file.rs".into())));
    assert!(matches!(
        &state.discussion.composer.as_ref().unwrap().destination,
        Destination::File(path) if path == "file.rs"
    ));
    assert_eq!(state.take_effects(), [Effect::RevealFileDiscussion]);
    assert!(state.has_leading_annotation("file.rs", [3, 3]));
    assert!(!state.has_annotation("file.rs", Some(1), Some(1), false));

    // One draft at a time: a line comment cannot replace it.
    write_draft(&mut state, "Rename this");
    drop(state.update_discussion(Action::Begin(anchor())));
    assert!(matches!(
        state.discussion.composer.as_ref().unwrap().destination,
        Destination::File(_)
    ));
    // Asking again leads back to the open draft rather than refusing.
    state.notice = None;
    drop(state.update_discussion(Action::BeginFile("file.rs".into())));
    assert_eq!(state.take_effects(), [Effect::RevealFileDiscussion]);
    assert!(state.notice.is_none());
}

/// #3430: a comment's preview draws its code in the editor's syntax
/// theme, and parses only when the reader turns to it.
#[test]
fn the_comment_preview_highlights_its_code_in_the_editor_syntax_theme() {
    use crate::settings::SyntaxTheme;
    let mut state = ready();
    state.set_syntax_theme(SyntaxTheme::Mocha);
    drop(state.update_discussion(Action::Begin(anchor())));
    drop(
        state.update_discussion(Action::Composer(text_editor::Action::Edit(
            text_editor::Edit::Paste(Arc::new("```rust\nfn main() {}\n```\n".into())),
        ))),
    );
    let composer = state.discussion.composer.as_ref().unwrap();
    assert!(composer.markdown.is_empty(), "typing parses nothing");

    drop(state.update_discussion(Action::Preview));
    let composer = state.discussion.composer.as_ref().unwrap();
    assert_eq!(composer.markdown.len(), 1);
    assert_eq!(composer.fences.theme(), Some(SyntaxTheme::Mocha));
    assert_eq!(composer.fences.len(), 1);

    state.set_syntax_theme(SyntaxTheme::Auto);
    let composer = state.discussion.composer.as_ref().unwrap();
    assert_eq!(composer.fences.theme(), Some(SyntaxTheme::Auto));
    assert_eq!(state.discussion.fences.theme(), Some(SyntaxTheme::Auto));

    let parsed = Arc::downgrade(&composer.markdown);
    drop(state.update_discussion(Action::Preview));
    let composer = state.discussion.composer.as_ref().unwrap();
    assert!(!composer.preview);
    assert!(
        parsed.upgrade().is_none(),
        "closing drops the parsed document"
    );
    assert!(composer.markdown.is_empty());
    assert_eq!(composer.fences.len(), 0);

    drop(state.update_discussion(Action::Preview));
    let composer = state.discussion.composer.as_ref().unwrap();
    assert!(composer.preview);
    assert_eq!(composer.markdown.len(), 1);
    assert_eq!(composer.fences.len(), 1);
}

/// Has `text` in the comment box of a review whose GitHub is the API it is
/// returned with.
fn commented(text: &str) -> (State, Arc<ScriptedApi>) {
    let mut state = ready_unselected();
    let api = Arc::new(ScriptedApi::new());
    *api.context.lock().unwrap() = state.context.clone();
    state.api = api.clone();
    write_comment(&mut state, text);
    (state, api)
}

fn write_comment(state: &mut State, text: &str) {
    drop(
        state.update_discussion(Action::CommentBox(text_editor::Action::Edit(
            text_editor::Edit::Paste(Arc::new(text.to_owned())),
        ))),
    );
}

#[test]
fn a_kept_comment_goes_on_from_its_end() {
    let (state, _) = commented("Rename this");
    let mut restored = ready_unselected();
    restored.restore_drafts(state.local_drafts(), None);
    write_comment(&mut restored, ", please");
    assert_eq!(restored.answer_text().trim_end(), "Rename this, please");
}

fn write_summary(state: &mut State, text: &str) {
    drop(
        state.update_discussion(Action::Summary(text_editor::Action::Edit(
            text_editor::Edit::Paste(Arc::new(text.to_owned())),
        ))),
    );
}

/// Reads the pull request again with `viewer` signed in.
fn sign_in(state: &mut State, viewer: &str) {
    let mut next = loaded(vec![entry("file.rs", ChangeKind::Modified)], vec![]);
    next.context.viewer = viewer.into();
    state.adopt(&next);
}

/// Whether the comment, and the review, can be sent as they are.
fn can_send(state: &State) -> [bool; 2] {
    let submits = crate::pull_request_review::tests::press_named(
        || state.review_popup_for_test(),
        "Submit review",
    )
    .expect("the review is open")
    .iter()
    .any(|pressed| {
        matches!(
            pressed,
            super::super::Action::Discussion(Action::Fenced { action, .. })
                if matches!(**action, Action::PrepareSubmit)
        )
    });
    [press_in_box(state, "Comment on GitHub").is_some(), submits]
}

/// Text goes out as the account it was written as or not at all, also once
/// another pull request was looked at or the app was started again.
#[test]
fn what_was_written_as_another_account_waits_for_it() {
    for kept in ["here", "parked", "saved"] {
        let (mut state, api) = commented("Reads well.");
        write_summary(&mut state, "Needs work");
        let wrote = state.context.as_ref().unwrap().viewer.clone();
        match kept {
            "parked" => {
                state.discussion = std::mem::take(&mut state.discussion).into_draft_state();
            }
            "saved" => {
                let drafts = serde_json::to_string(&state.local_drafts()).unwrap();
                state = ready_unselected();
                state.api = api.clone();
                state.restore_drafts(serde_json::from_str(&drafts).unwrap(), None);
            }
            _ => {}
        }
        drop(state.update_discussion(Action::ToggleReview));
        assert_eq!(can_send(&state), [true; 2], "{kept}");

        sign_in(&mut state, "another");
        assert_eq!(can_send(&state), [false; 2], "{kept}");
        let says = format!(
            "You wrote this as {wrote}. Switch back to that account to send it, or cut the text and paste it back to send it as another."
        );
        for shown in [
            state
                .comment_box(widget::Id::unique(), Answering::default())
                .unwrap(),
            state.review_popup_for_test(),
        ] {
            let texts = crate::pull_request_review::tests::element_texts(shown);
            assert!(texts.contains(&says), "{kept}: {texts:?}");
        }
        assert!(press_in_box(&state, "Ask an agent").is_some());
        // Nor by a press that was on its way.
        drop(state.update_discussion(Action::PostComment));
        drop(state.update_discussion(Action::PrepareSubmit));
        assert!(!state.discussion.busy);
        assert!(state.discussion.confirmation.is_none());
        // Going on with it doesn't make it the other account's.
        write_comment(&mut state, " And more.");
        write_summary(&mut state, " And more.");
        assert_eq!(can_send(&state), [false; 2], "{kept}");

        sign_in(&mut state, &wrote);
        assert_eq!(can_send(&state), [true; 2], "{kept}");

        // Cut and pasted back, it is the other account's.
        sign_in(&mut state, "another");
        for action in [
            text_editor::Action::SelectAll,
            text_editor::Action::Edit(text_editor::Edit::Delete),
        ] {
            drop(state.update_discussion(Action::CommentBox(action.clone())));
            drop(state.update_discussion(Action::Summary(action)));
        }
        write_comment(&mut state, "Reads well.");
        write_summary(&mut state, "Needs work");
        assert_eq!(can_send(&state), [true; 2], "{kept}");
        sign_in(&mut state, &wrote);
        assert_eq!(can_send(&state), [false; 2], "{kept}");
        assert!(api.comments.lock().unwrap().is_empty());
    }
}

/// Text saved before its account was kept is the next account's to read the
/// pull request, and from then on only that one's.
#[test]
fn an_older_draft_belongs_to_who_reads_the_pull_request_next() {
    let (mut state, _) = commented("Reads well.");
    write_summary(&mut state, "Needs work");
    let mut drafts = serde_json::to_value(state.local_drafts()).unwrap();
    for account in ["summary_by", "comment_by"] {
        assert!(drafts.as_object_mut().unwrap().remove(account).is_some());
    }

    let mut restored = ready_unselected();
    restored.context = None;
    restored.restore_drafts(serde_json::from_value(drafts).unwrap(), None);
    drop(restored.update_discussion(Action::ToggleReview));
    sign_in(&mut restored, "next");
    assert_eq!(restored.discussion.comment.text().trim_end(), "Reads well.");
    assert_eq!(restored.discussion.summary.text().trim_end(), "Needs work");
    assert_eq!(can_send(&restored), [true; 2]);
    let saved = restored.local_drafts().unwrap();
    assert_eq!(saved.summary_by.as_deref(), Some("next"));
    assert_eq!(saved.comment_by.as_deref(), Some("next"));
    sign_in(&mut restored, "another");
    assert_eq!(can_send(&restored), [false; 2]);
}

/// The same saved with a review is that review's account's, whoever reads the
/// pull request next, and stays so after another restart.
#[tokio::test]
async fn an_older_draft_belongs_to_the_account_it_was_saved_with() {
    use reanchor_receipt_tests::outputs;

    async fn save(state: &mut State) {
        let task = state.persist_cache();
        for saved in outputs(task).await {
            drop(state.update_inner(saved));
        }
        assert!(!state.drafts_need_save());
    }

    let directory = tempfile::tempdir().unwrap();
    let store: Arc<dyn cache::Store> =
        Arc::new(cache::JsonStore::new(directory.path().join("cache")));
    let (mut state, _) = commented("Reads well.");
    write_summary(&mut state, "Needs work");
    let wrote = state.context.as_ref().unwrap().viewer.clone();
    let key = state.snapshot().unwrap().key;
    state.discussion.summary_by = None;
    state.discussion.comment_by = None;
    state.cache = Some(store.clone());
    save(&mut state).await;
    let restart = || {
        let mut state = ready_unselected();
        state.context = None;
        state.range = None;
        state.cache = Some(store.clone());
        state.adopt_cache(store.load(&key).unwrap().unwrap());
        state
    };
    let written_as = || {
        let saved = store.load(&key).unwrap().unwrap().drafts.unwrap();
        [saved.summary_by, saved.comment_by]
    };
    assert_eq!(written_as(), [None, None]);

    // The other account is the first to read the pull request.
    let mut second = restart();
    let mut beside = restart();
    sign_in(&mut second, "another");
    drop(second.update_discussion(Action::ToggleReview));
    assert_eq!(can_send(&second), [false; 2]);
    save(&mut second).await;
    assert_eq!(written_as(), [Some(wrote.clone()), Some(wrote.clone())]);
    assert_eq!(store.load(&key).unwrap().unwrap().viewer, "another");

    // Another window that had opened it can't add that any more, which holds
    // up nothing until something is written there.
    sign_in(&mut beside, "another");
    save(&mut beside).await;
    assert!(beside.cache_save_error.is_some());
    assert_eq!(beside.restart_blocker(), None);
    assert_eq!(beside.unsaved_draft_reason(), None);
    write_comment(&mut beside, " And more.");
    for saved in outputs(beside.persist_cache()).await {
        drop(beside.update_inner(saved));
    }
    assert!(beside.unsaved_draft_reason().is_some());

    let mut third = restart();
    assert!(!third.discussion.drafts_claimed, "it is known by now");
    sign_in(&mut third, "another");
    drop(third.update_discussion(Action::ToggleReview));
    assert_eq!(can_send(&third), [false; 2]);
    sign_in(&mut third, &wrote);
    assert_eq!(can_send(&third), [true; 2]);
}

/// What pressing `name` in the comment box asks for, unfenced, if it can be pressed.
fn press_in_box(state: &State, name: &str) -> Option<Action> {
    let pressed = crate::pull_request_review::tests::press_named(
        || {
            state
                .comment_box(widget::Id::unique(), Answering::default())
                .expect("a pull request is open")
        },
        name,
    )?;
    let asked: Vec<_> = pressed
        .iter()
        .map(|pressed| match pressed {
            super::super::Action::Discussion(Action::Fenced { action, .. }) => &**action,
            other => panic!("{other:?} isn't the discussion's"),
        })
        // The box lets go of its selection for a press outside its text.
        .filter(|action| {
            !matches!(
                action,
                Action::CommentBox(text_editor::Action::ClearSelection)
            )
        })
        .collect();
    assert!(asked.len() < 2, "one action: {asked:?}");
    asked.first().map(|action| (*action).clone())
}

/// What pressing "Ask about this" on the discussion of line 7 asks for.
fn press_ask(state: &State) -> Option<Action> {
    let pressed = crate::pull_request_review::tests::press_named(
        || state.annotation("file.rs", None, Some(7), false),
        "Ask about this",
    )?;
    let [super::super::Action::Discussion(asked)] = &pressed[..] else {
        panic!("one action: {pressed:?}");
    };
    Some(asked.clone())
}

#[test]
fn asking_about_a_discussion_hands_over_its_quote() {
    let mut state = ready().with_agents();
    read_discussion(&mut state, pending_comment());
    write_comment(&mut state, "Something else");
    drop(state.take_effects());
    let asked = press_ask(&state).expect("it can be pressed");
    drop(state.update_discussion(asked));
    let effects = state.take_effects();
    let [Effect::AskAbout(quote)] = &effects[..] else {
        panic!("{effects:?}");
    };
    assert!(quote.starts_with("About file.rs:7, in a discussion on pull request #1:\n"));
    assert!(quote.contains("\n> Rename this\n"));
    assert_eq!(state.answer_text().trim_end(), "Something else");
}

/// It writes nothing on GitHub, so nothing being sent there holds it.
#[test]
fn a_discussion_can_be_asked_about_while_github_is_busy() {
    let mut state = ready().with_agents();
    read_discussion(&mut state, pending_comment());
    drop(state.take_effects());
    state.discussion.busy = true;
    assert!(!state.can_mutate_discussion());
    let asked = press_ask(&state).expect("it can be pressed");
    drop(state.update_discussion(asked));
    assert!(matches!(&state.take_effects()[..], [Effect::AskAbout(_)]));
}

#[test]
fn a_shell_without_agents_offers_none() {
    let mut state = ready();
    read_discussion(&mut state, pending_comment());
    assert!(press_ask(&state).is_none());
}

/// What Ctrl+Enter in the box `id` of `element` asks for, unfenced.
fn sent_from<'a>(
    element: Element<'a, super::super::Action>,
    id: &widget::Id,
) -> Vec<super::super::Action> {
    use cosmic::iced::advanced::{clipboard, mouse, widget::operation::focusable};
    use cosmic::iced::keyboard::{self, Key, key::Named};
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let mut ui = UserInterface::build(
        element,
        iced::Size::new(900.0, 2000.0),
        Cache::default(),
        &mut renderer,
    );
    ui.operate(&renderer, &mut focusable::focus(id.clone()));
    let mut messages = Vec::new();
    let _ = ui.update(
        &[cosmic::iced::Event::Keyboard(keyboard::Event::KeyPressed {
            key: Key::Named(Named::Enter),
            modified_key: Key::Named(Named::Enter),
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Enter),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::COMMAND,
            text: None,
            repeat: false,
        })],
        mouse::Cursor::Unavailable,
        &mut renderer,
        &mut clipboard::Null,
        &mut messages,
    );
    messages
        .into_iter()
        .map(|message| match message {
            super::super::Action::Discussion(Action::Fenced { action, .. }) => {
                super::super::Action::Discussion(*action)
            }
            other => other,
        })
        .collect()
}

/// It only puts the comment in a chat, unsent. Posting it takes its button.
#[test]
fn ctrl_enter_in_the_comment_box_asks_an_agent() {
    let (state, _) = commented("Rename this");
    let id = widget::Id::unique();
    let asked = sent_from(
        state
            .comment_box(id.clone(), Answering::default())
            .expect("it is open"),
        &id,
    );
    assert!(
        matches!(
            asked.as_slice(),
            [super::super::Action::Discussion(Action::AskAgent)]
        ),
        "{asked:?}"
    );
}

/// In a review's summary it goes on to the question, which a review that
/// can't be submitted isn't asked.
#[test]
fn ctrl_enter_in_a_review_summary_asks_to_submit_it() {
    let mut state = ready();
    drop(state.update_discussion(Action::ToggleReview));
    let sent =
        |state: &State| sent_from(state.review_popup_for_test(), &state.question_ids.summary);
    assert!(sent(&state).is_empty(), "nothing is written yet");
    state.discussion.summary = text_editor::Content::with_text("Needs work");
    let asked = sent(&state);
    assert!(
        matches!(
            asked.as_slice(),
            [super::super::Action::Discussion(Action::PrepareSubmit)]
        ),
        "{asked:?}"
    );
}

/// The line of a new comment isn't shown over edits that aren't saved, which
/// the review says instead. What is to be written waits with it.
#[test]
fn a_line_is_not_shown_over_edits_that_are_not_saved() {
    let card = crate::model::CardId::new();
    let mut runtime = crate::repository_widget::RepositoryRuntime::dirty_fixture(card);
    assert!(runtime.blocks_navigation() && !runtime.is_saving());
    let mut state = ready();
    let begin = super::super::Action::Discussion(Action::Begin(anchor()));
    let (_, applied) = state.apply_action(card, begin, &mut runtime);
    assert!(applied.repository_tasks.is_empty(), "the file stays put");
    assert_eq!(
        state.notice.as_deref(),
        Some(crate::pull_request_review::UNSAVED_EDITS)
    );
    assert!(state.discussion.composer.is_some());
}

/// Choosing a line is followed by typing, and by Ctrl+Enter, which does what
/// the comment's first button does.
#[test]
fn a_comment_on_a_line_is_written_and_sent_from_the_keyboard() {
    let mut state = ready();
    let id = state.question_ids.composer.clone();
    let begun = state.update_discussion(Action::Begin(anchor()));
    assert!(crate::ui_controls::focuses(begun, &id));
    let shows = |line| Effect::RevealLine {
        side: ReviewDiffSide::Right,
        line,
    };
    assert_eq!(state.take_effects(), [shows(7)], "its line is drawn first");
    let sent = |state: &State| {
        sent_from(
            state.annotation("file.rs", None, Some(7), false),
            &state.question_ids.composer,
        )
    };
    assert!(sent(&state).is_empty(), "nothing is written yet");
    drop(
        state.update_discussion(Action::Composer(text_editor::Action::Edit(
            text_editor::Edit::Insert('x'),
        ))),
    );
    let posted = sent(&state);
    assert!(
        matches!(
            posted.as_slice(),
            [super::super::Action::Discussion(Action::SaveNow)]
        ),
        "{posted:?}"
    );
    // Another line takes the comment there, and the keyboard with it, also
    // from its preview.
    drop(state.update_discussion(Action::Preview));
    let moved = state.update_discussion(Action::Begin(Anchor {
        line: 8,
        ..anchor()
    }));
    assert!(crate::ui_controls::focuses(moved, &id));
    assert_eq!(state.take_effects(), [shows(8)]);
    assert!(!state.discussion.composer.as_ref().unwrap().preview);
}

#[test]
fn a_comment_goes_out_once_and_leaves_the_box_when_it_is_posted() {
    let (mut state, api) = commented("Reads well.");
    assert!(matches!(
        press_in_box(&state, "Comment on GitHub"),
        Some(Action::PostComment)
    ));
    let sending = state.update_discussion(Action::PostComment);
    assert!(state.discussion.busy);
    drop(state.update_discussion(Action::PostComment));
    write_comment(&mut state, " And more.");
    assert_eq!(state.discussion.comment.text(), "Reads well.");
    assert!(api.comments.lock().unwrap().is_empty(), "nothing ran yet");
    assert!(press_in_box(&state, "Ask an agent").is_none());

    // What is asked of GitHub, without the worktree's own remotes.
    drop(sending);
    drop(state.update_discussion(Action::Finished {
        generation: state.generation,
        outcome: Outcome::Applied,
    }));
    assert_eq!(state.discussion.comment.text(), "");
    assert_eq!(state.notice.as_deref(), Some("Comment posted to GitHub."));
}

#[test]
fn a_comment_that_was_not_posted_stays_in_the_box() {
    let (mut state, _) = commented("Reads well.");
    drop(state.update_discussion(Action::PostComment));
    drop(state.update_discussion(Action::Finished {
        generation: state.generation,
        outcome: Outcome::Refused("The conversation is locked.".into()),
    }));
    assert_eq!(state.discussion.comment.text(), "Reads well.");
    assert!(state.notice.is_none());
    let texts = crate::pull_request_review::tests::element_texts(
        state
            .comment_box(widget::Id::unique(), Answering::default())
            .unwrap(),
    );
    assert!(
        texts.contains(&"Not posted. The conversation is locked.".to_owned()),
        "{texts:?}"
    );

    state.load = LoadState::Ready;
    drop(state.update_discussion(Action::PostComment));
    assert!(state.discussion.busy, "it can be sent again");
    drop(state.update_discussion(Action::Finished {
        generation: state.generation,
        outcome: Outcome::Unknown("reply lost".into()),
    }));
    assert_eq!(state.discussion.comment.text(), "Reads well.");
    drop(state.update_discussion(Action::PostComment));
    assert!(!state.discussion.busy, "it may have been posted");

    // Until the person has looked, what was sent is what they look for.
    write_comment(&mut state, " And more.");
    drop(state.update_discussion(Action::AskAgent));
    assert!(!state.discussion.asking);
    assert_eq!(state.discussion.comment.text(), "Reads well.");

    drop(state.update_discussion(Action::Found {
        generation: state.generation,
        found: Found::Unread("No route to GitHub".into()),
    }));
    // It isn't on GitHub, so it is still here to post.
    let pressed = crate::pull_request_review::tests::press_named(
        || state.discussion_notice(false).expect("a lost answer"),
        "It isn't there",
    );
    assert!(
        matches!(
            pressed.as_deref(),
            Some([super::super::Action::Discussion(Action::Fenced { action, .. })])
                if matches!(&**action, Action::Settle { arrived: false })
        ),
        "{pressed:?}"
    );
    drop(state.update_discussion(Action::Settle { arrived: false }));
    assert_eq!(state.discussion.comment.text(), "Reads well.");
    state.load = LoadState::Ready;
    drop(state.update_discussion(Action::PostComment));
    assert!(state.discussion.busy, "it can be sent again");
}

/// Only the draft that may be on GitHub goes once the reader has looked
/// there, also after a restart.
#[test]
fn checking_github_clears_only_the_draft_that_was_sent() {
    let mut state = ready();
    drop(state.update_discussion(Action::Begin(anchor())));
    state.discussion.composer.as_mut().unwrap().content =
        text_editor::Content::with_text("Why here?");
    write_comment(&mut state, "Reads well.");
    drop(state.update_discussion(Action::PostComment));
    drop(state.update_discussion(Action::Finished {
        generation: state.generation,
        outcome: Outcome::Unknown("reply lost".into()),
    }));
    let drafts =
        serde_json::from_str(&serde_json::to_string(&state.local_drafts()).unwrap()).unwrap();
    let mut restored = ready();
    restored.restore_drafts(drafts, None);
    assert!(!restored.can_mutate_discussion());
    restored.discussion.lookup = Lookup::Unread("No route to GitHub".into());
    let notice = || restored.discussion_notice(false).expect("a lost answer");
    let texts = crate::pull_request_review::tests::element_texts(notice());
    assert!(
        texts
            .iter()
            .any(|text| text.contains("whether your comment was posted")),
        "{texts:?}"
    );
    let pressed = crate::pull_request_review::tests::press_named(notice, "Open on GitHub");
    let url = target(1).pull_request.url.to_string();
    assert!(
        matches!(
            pressed.as_deref(),
            Some([super::super::Action::Discussion(Action::Fenced { action, .. })])
                if matches!(&**action, Action::OpenLink(opened) if *opened == url)
        ),
        "{pressed:?}"
    );

    drop(restored.update_discussion(Action::Settle { arrived: true }));
    assert_eq!(restored.discussion.comment.text(), "");
    let composer = restored.discussion.composer.as_ref().unwrap();
    assert_eq!(composer.content.text(), "Why here?");
}

/// A checkout known to be the pull request's repository, and read no further.
struct RemoteOnly;

impl crate::repository::PullRequestGit for RemoteOnly {
    fn remotes(
        &self,
        _worktree: &Path,
        _cancellation: &CancellationToken,
    ) -> Result<Vec<crate::repository::RemoteRecord>, crate::repository::RepositoryError> {
        unreachable!()
    }

    fn matching_remote(
        &self,
        _worktree: &Path,
        _repository: &GitHubRepoKey,
        _cancellation: &CancellationToken,
    ) -> Result<Option<String>, crate::repository::RepositoryError> {
        Ok(Some("origin".into()))
    }

    fn fetch_pull_request_range(
        &self,
        _worktree: &Path,
        _fetch: &crate::repository::PullRequestFetch,
        _cancellation: &CancellationToken,
    ) -> Result<crate::repository::PullRequestRange, crate::repository::RepositoryError> {
        unreachable!()
    }

    fn range_diff_entries(
        &self,
        _worktree: &Path,
        _old: &Oid,
        _new: &Oid,
        _cancellation: &CancellationToken,
    ) -> Result<Vec<crate::repository::DiffEntry>, crate::repository::RepositoryError> {
        unreachable!()
    }

    fn diff(
        &self,
        _request: &crate::repository::DiffRequest,
        _cancellation: &CancellationToken,
    ) -> Result<crate::repository::DiffContent, crate::repository::RepositoryError> {
        unreachable!()
    }

    fn prune_pull_request_refs(
        &self,
        _worktree: &Path,
        _retain: &[u64],
        _cancellation: &CancellationToken,
    ) -> Result<Vec<u64>, crate::repository::RepositoryError> {
        unreachable!()
    }
}

#[test]
fn a_comment_does_not_wait_for_the_diff_it_was_written_beside() {
    let (state, api) = commented("Reads well.");
    let authority = state.authority().unwrap();
    api.context.lock().unwrap().as_mut().unwrap().head_oid = "d".repeat(40);
    let git = RemoteOnly;
    let post = |authority: &Authority| {
        discussion::execute(
            api.as_ref(),
            &git,
            authority,
            &Mutation::OnPullRequest {
                body: "Reads well.".into(),
            },
            &CancellationToken::new(),
        )
    };
    assert_eq!(post(&authority), Outcome::Applied);
    let id = authority.context.pull_request_id.clone();
    assert_eq!(
        *api.comments.lock().unwrap(),
        [(id, "Reads well.".to_owned())]
    );

    api.context.lock().unwrap().as_mut().unwrap().viewer = "someone-else".into();
    assert!(matches!(post(&authority), Outcome::Refused(_)));
    assert_eq!(api.comments.lock().unwrap().len(), 1, "nor as anyone else");
}

#[test]
fn asking_an_agent_hands_over_only_what_the_person_wrote() {
    let (mut state, api) = commented("Why two reads?");
    assert!(matches!(
        press_in_box(&state, "Ask an agent"),
        Some(Action::AskAgent)
    ));
    drop(state.take_effects());
    drop(state.update_discussion(Action::AskAgent));
    assert_eq!(
        state.take_effects(),
        [Effect::AskAgent(AgentAsk {
            target: target(1),
            text: "Why two reads?".into(),
        })]
    );
    assert_eq!(state.discussion.comment.text(), "Why two reads?");
    assert!(api.comments.lock().unwrap().is_empty());

    assert!(state.is_asking(&target(1)) && !state.is_asking(&target(2)));
    assert!(press_in_box(&state, "Ask an agent").is_none());
    drop(state.update_discussion(Action::AskAgent));
    assert!(state.take_effects().is_empty(), "it is asked once");

    // It stays when it reached no chat, and what was written since does too.
    for handed in [None, Some("Something else".to_owned())] {
        drop(state.update_discussion(Action::HandedOver(handed)));
        assert_eq!(state.discussion.comment.text(), "Why two reads?");
        assert!(!state.is_asking(&target(1)));
        drop(state.update_discussion(Action::AskAgent));
    }
    drop(state.update_discussion(Action::HandedOver(Some("Why two reads?".into()))));
    assert_eq!(state.discussion.comment.text(), "");
}

#[test]
fn posting_a_comment_is_blocked_while_asking_an_agent() {
    let (mut state, api) = commented("Why two reads?");
    assert!(matches!(
        press_in_box(&state, "Comment on GitHub"),
        Some(Action::PostComment)
    ));
    drop(state.take_effects());

    drop(state.update_discussion(Action::AskAgent));
    assert!(state.is_asking(&target(1)));
    assert_eq!(
        state.take_effects(),
        [Effect::AskAgent(AgentAsk {
            target: target(1),
            text: "Why two reads?".into(),
        })]
    );

    // Posting on GitHub is disabled in the UI, and Ctrl+Enter does nothing,
    // while the chat lookup is in flight.
    assert!(press_in_box(&state, "Comment on GitHub").is_none());
    let post_node = |state: &State| {
        accessible_nodes(
            state
                .comment_box(widget::Id::unique(), Answering::default())
                .expect("a pull request is open")
                .map(|_| Action::Preview),
        )
        .into_iter()
        .find(|node| node.label() == Some("Comment on GitHub"))
        .expect("the post button is shown")
    };
    let post = post_node(&state);
    assert!(post.is_disabled());
    assert_eq!(post.description(), Some("Wait for the agent chat to open"));
    let id = widget::Id::unique();
    assert!(
        sent_from(
            state
                .comment_box(id.clone(), Answering::default())
                .expect("it is open"),
            &id
        )
        .is_empty(),
        "Ctrl+Enter does nothing while opening a chat"
    );

    // Direct PostComment is refused without starting a GitHub write or
    // cancelling the in-flight agent handoff.
    let refused = state.update_discussion(Action::PostComment);
    assert_eq!(refused.units(), 0, "no GitHub mutation is spawned");
    assert!(!state.discussion.busy);
    assert_eq!(state.discussion.sent, None);
    assert!(state.is_asking(&target(1)));
    assert_eq!(state.discussion.comment.text(), "Why two reads?");
    assert!(api.comments.lock().unwrap().is_empty());

    // Editing the box while the lookup is in flight still keeps posting
    // blocked until HandedOver settles the handoff.
    write_comment(&mut state, " Still looking.");
    assert_eq!(
        state.discussion.comment.text(),
        "Why two reads? Still looking."
    );
    assert!(press_in_box(&state, "Comment on GitHub").is_none());
    let refused = state.update_discussion(Action::PostComment);
    assert_eq!(refused.units(), 0);
    assert!(!state.discussion.busy);
    assert!(state.is_asking(&target(1)));

    // Once HandedOver(None) finishes, posting re-enables with the kept text.
    drop(state.update_discussion(Action::HandedOver(None)));
    assert!(!state.is_asking(&target(1)));
    assert_eq!(
        state.discussion.comment.text(),
        "Why two reads? Still looking."
    );
    let post = post_node(&state);
    assert!(!post.is_disabled());
    assert_eq!(post.description(), Some("Posts to o/r #1 as me"));
    assert!(matches!(
        press_in_box(&state, "Comment on GitHub"),
        Some(Action::PostComment)
    ));
    let posting = state.update_discussion(Action::PostComment);
    assert!(posting.units() > 0);
    assert!(state.discussion.busy);
    assert_eq!(state.discussion.sent, Some(cache::Sent::Comment));
}

#[test]
fn is_asking_matches_repository_names_case_insensitively() {
    let (mut state, _) = commented("Why two reads?");
    state.target.as_mut().unwrap().repository =
        GitHubRepoKey::new("github.com", None, "Owner", "Repo").unwrap();
    drop(state.update_discussion(Action::AskAgent));

    let same_lowercase = ReviewTarget {
        repository: GitHubRepoKey::new("GITHUB.COM", None, "owner", "repo").unwrap(),
        ..target(1)
    };
    let different_number = ReviewTarget {
        repository: GitHubRepoKey::new("github.com", None, "owner", "repo").unwrap(),
        ..target(2)
    };
    let different_repo = ReviewTarget {
        repository: GitHubRepoKey::new("github.com", None, "owner", "other").unwrap(),
        ..target(1)
    };

    assert!(state.is_asking(&same_lowercase));
    assert!(!state.is_asking(&different_number));
    assert!(!state.is_asking(&different_repo));

    drop(state.update_discussion(Action::HandedOver(None)));
    assert!(!state.is_asking(&same_lowercase));
}

#[test]
fn a_comment_being_written_is_kept_with_the_review() {
    let (mut state, _) = commented("Reads well.");
    assert!(state.drafts_need_save() && state.discussion.has_local_work());
    let drafts =
        serde_json::from_str(&serde_json::to_string(&state.local_drafts()).unwrap()).unwrap();
    let mut restored = ready();
    restored.restore_drafts(drafts, None);
    assert_eq!(restored.discussion.comment.text(), "Reads well.");

    // One kept before there was a box has nothing for it.
    let mut older = serde_json::to_value(state.local_drafts().unwrap()).unwrap();
    older.as_object_mut().unwrap().remove("comment");
    let older: cache::Drafts = serde_json::from_value(older).unwrap();
    assert_eq!(older.comment, "");

    let parked = std::mem::take(&mut state.discussion).into_draft_state();
    assert_eq!(parked.comment.text(), "Reads well.");
}

/// Two windows show the same written comment. One sends it, and the other
/// can't send it too, whether or not GitHub has answered the first. Nor can
/// whoever reads it back should the first die before the answer.
#[tokio::test]
async fn a_comment_shown_in_two_windows_goes_out_once() {
    use reanchor_receipt_tests::outputs;

    async fn keep(state: &mut State) {
        let task = state.persist_cache();
        for saved in outputs(task).await {
            drop(state.update_inner(saved));
        }
        assert!(!state.drafts_need_save());
    }
    async fn post(state: &mut State) -> Action {
        let task = state.update_discussion(Action::PostComment);
        let answer = outputs(task).await.pop();
        let Some(super::super::Action::Discussion(finished)) = answer else {
            panic!("an answer: {answer:?}");
        };
        finished
    }

    let directory = tempfile::tempdir().unwrap();
    let store: Arc<dyn cache::Store> = Arc::new(cache::JsonStore::new(
        directory.path().join("review-cache.json"),
    ));
    let (mut first, api) = commented("Reads well.");
    first.git = Arc::new(RemoteOnly);
    first.cache = Some(store.clone());
    keep(&mut first).await;
    let key = first.snapshot().unwrap().key;
    let saved = || store.load(&key).unwrap().unwrap();
    let restored = || {
        let mut state = ready_unselected();
        state.api = api.clone();
        state.git = Arc::new(RemoteOnly);
        state.cache = Some(store.clone());
        let saved = saved();
        state.restore_drafts(saved.drafts, saved.drafts_version);
        assert_eq!(state.discussion.comment.text(), "Reads well.");
        state
    };
    let mut second = restored();

    let posted = post(&mut first).await;
    assert_eq!(api.comments.lock().unwrap().len(), 1);
    let sent = saved().drafts.unwrap();
    assert!(sent.unknown.is_some());
    assert_eq!(sent.sent, Some(cache::Sent::Comment));
    let after_a_crash = restored();
    assert!(after_a_crash.discussion.unknown.is_some());
    assert!(!after_a_crash.can_mutate_discussion());

    let refused = post(&mut second).await;
    drop(second.update_discussion(refused));
    assert!(second.discussion.comment_error.is_some());
    assert_eq!(second.discussion.comment.text(), "Reads well.");

    drop(first.update_discussion(posted));
    keep(&mut first).await;
    assert!(saved().drafts.is_none());
    second.load = LoadState::Ready;
    let refused = post(&mut second).await;
    drop(second.update_discussion(refused));
    assert_eq!(second.discussion.comment.text(), "Reads well.");
    assert_eq!(api.comments.lock().unwrap().len(), 1);

    // One that never had it can post its own.
    let mut third = ready_unselected();
    third.api = api.clone();
    third.git = Arc::new(RemoteOnly);
    third.cache = Some(store.clone());
    third.restore_drafts(saved().drafts, saved().drafts_version);
    write_comment(&mut third, "So do I.");
    let posted = post(&mut third).await;
    drop(third.update_discussion(posted));
    assert_eq!(third.discussion.comment.text(), "");
    assert_eq!(api.comments.lock().unwrap().len(), 2);
    keep(&mut third).await;

    // The first can go on to another.
    first.load = LoadState::Ready;
    write_comment(&mut first, "One more thing.");
    let posted = post(&mut first).await;
    drop(first.update_discussion(posted));
    assert_eq!(first.discussion.comment.text(), "");
    assert_eq!(api.comments.lock().unwrap().len(), 3);
}

fn accessible_nodes(mut element: Element<'_, Action>) -> Vec<iced_accessibility::accesskit::Node> {
    use cosmic::iced::advanced::{Layout, layout, mouse, widget::Tree};
    let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let mut tree = Tree::new(element.as_widget());
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(iced::Size::ZERO, iced::Size::new(600.0, 600.0)),
    );
    let nodes =
        element
            .as_widget()
            .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
    nodes
        .root()
        .iter()
        .chain(nodes.children())
        .map(|node| node.node().clone())
        .collect()
}

/// A review's verdict is one of three, and a screen reader hears which.
#[test]
fn a_verdict_says_whether_it_is_chosen() {
    use iced_accessibility::accesskit::{Role, Toggled};
    for (selected, toggled) in [(true, Toggled::True), (false, Toggled::False)] {
        let nodes = accessible_nodes(event_choice(
            ReviewEvent::Approve,
            "Ready to merge",
            selected,
            true,
        ));
        let choice = nodes
            .iter()
            .find(|node| node.role() == Role::RadioButton)
            .expect("a verdict is a radio button");
        assert_eq!(choice.label(), Some(ReviewEvent::Approve.label()));
        assert_eq!(choice.description(), Some("Ready to merge"));
        assert_eq!(choice.toggled(), Some(toggled));
    }
}

/// What became of a write is said aloud, wherever the keyboard is.
#[test]
fn what_a_write_came_to_is_announced() {
    let mut state = ready();
    state.notice = Some("Review submitted to GitHub.".into());
    let notice = state.pane_notice(false);
    let nodes = accessible_nodes(notice.map(|_| Action::Preview));
    assert!(nodes.iter().any(|node| {
        node.label() == Some("Review submitted to GitHub.") && node.live() == Some(Live::Polite)
    }));
}

/// A review whose GitHub is `host`, which no other test may have paused, with
/// the viewer's pending comment on line 7.
fn commented_line_7(host: &str) -> State {
    let mut state = ready();
    state.target.as_mut().unwrap().repository = GitHubRepoKey::new(host, None, "o", "r").unwrap();
    read_discussion(&mut state, pending_comment());
    state
}

/// The controls a comment is started from: Review, the file's own comment
/// control, and those of the discussion on line 7.
fn around_line_7(state: &State) -> Element<'_, super::super::Action> {
    let on_file = state.file_comment_control(false, true);
    widget::column::with_children(vec![
        state.review_control(false),
        on_file.expect("a file is open"),
        state.annotation("file.rs", None, Some(7), false),
    ])
    .into()
}

fn finish(state: &mut State, outcome: Outcome) {
    drop(state.update_discussion(Action::Finished {
        generation: state.generation,
        outcome,
    }));
}

/// Sends an answer to the discussion on line 7.
fn send_reply(state: &mut State) {
    drop(state.update_discussion(Action::Reply("thread".into())));
    write_draft(state, "Agreed");
    drop(state.update_discussion(Action::SaveNow));
    assert!(state.discussion.busy);
}

fn repository_pane() -> crate::repository_widget::RepositoryRuntime {
    crate::repository_widget::RepositoryRuntime::new(crate::model::RepositoryView {
        project: crate::model::ProjectId::new(),
        repository: "/repo".into(),
        worktree: "/repo".into(),
        selected_file: None,
        reveal: None,
    })
}

/// Where an answer from GitHub leaves the keyboard, as the pane applies it.
fn caught(state: &mut State) -> ActionTask {
    state
        .apply_repository_effects(crate::model::CardId::new(), &mut repository_pane())
        .focus
}

fn catches(state: &mut State) -> Vec<Effect> {
    let mut effects = state.take_effects();
    effects.retain(|effect| matches!(effect, Effect::CatchKeyboard(_)));
    effects
}

/// A resolved discussion folds once GitHub's answer is read, and the button
/// that asked for it goes. The heading that shows it again gets the keyboard,
/// once, unless it is somewhere else by then.
#[test]
fn a_resolved_discussion_leaves_the_keyboard_on_its_heading() {
    use crate::ui_controls::accessibility_probe::keyboard_after;
    for (held, expected) in [(None, "Resolved · 1 comment"), (Some("Review"), "Review")] {
        let mut state = commented_line_7("resolve-focus.invalid");
        drop(state.update_discussion(Action::Resolve {
            thread: "thread".into(),
            resolved: true,
        }));
        finish(&mut state, Outcome::Applied);
        assert!(catches(&mut state).is_empty(), "it is on the heading");

        let mut resolved = pending_comment();
        resolved.threads[0].resolved = true;
        read_discussion(&mut state, resolved.clone());
        let focus = caught(&mut state);
        let holds = keyboard_after(around_line_7(&state), held, focus);
        assert_eq!(holds.as_deref(), Some(expected));

        read_discussion(&mut state, resolved);
        assert!(catches(&mut state).is_empty());
    }
}

/// Resolve can't be pressed while GitHub is asked, and is Reopen after that.
/// The keyboard goes to the heading at the press, and stays when GitHub can't
/// be read.
#[test]
fn a_press_of_resolve_moves_the_keyboard_to_the_heading() {
    use crate::github::polling;
    use crate::ui_controls::accessibility_probe::keyboard_after;
    let mut state = commented_line_7("resolve-unread-focus.invalid");
    let host = state.target.as_ref().unwrap().repository.authority();
    polling::pause(&host, polling::RateLimit::secondary(polling::now() + 120));
    let resolve = Action::Resolve {
        thread: "thread".into(),
        resolved: true,
    };
    drop(state.update_discussion(resolve.clone()));
    let applied =
        state.apply_repository_effects(crate::model::CardId::new(), &mut repository_pane());
    let moved = cosmic::iced::Task::batch(applied.repository_tasks);
    let heading = keyboard_after(around_line_7(&state), None, moved);
    assert_eq!(heading.as_deref(), Some("Discussion · 1 comment"));

    drop(state.update_discussion(resolve));
    assert!(state.take_effects().is_empty(), "it is being sent");

    finish(&mut state, Outcome::Applied);
    assert!(!state.refreshing, "no read follows");
    let heading = Some(state.fold_id("thread"));
    assert_eq!(catches(&mut state), [Effect::CatchKeyboard(heading)]);
}

/// The buttons a comment is sent with can't be pressed while it is, and lose
/// the keyboard. Once it is refused the keyboard is back in the comment, to
/// send it again.
#[test]
fn a_refused_comment_takes_the_keyboard_back() {
    for outcome in [
        Outcome::Refused("No.".into()),
        Outcome::Declined("No.".into()),
        Outcome::Unsent("No.".into()),
    ] {
        let mut state = commented_line_7("refused-comment-focus.invalid");
        drop(state.update_discussion(Action::Reply("thread".into())));
        write_draft(&mut state, "Agreed");
        drop(state.update_discussion(Action::Preview));
        drop(state.update_discussion(Action::SaveNow));
        assert!(state.discussion.busy);
        drop(state.take_effects());
        finish(&mut state, outcome);
        assert!(!state.discussion.composer.as_ref().unwrap().preview);
        let composer = Some(state.question_ids.composer.clone());
        assert_eq!(catches(&mut state), [Effect::CatchKeyboard(composer)]);

        read_discussion(&mut state, pending_comment());
        assert!(catches(&mut state).is_empty(), "given back once");
    }
}

/// Delete goes with its comment. The keyboard goes to Reply of a discussion
/// that is still there, to the diff in place of one that isn't, or to the
/// comment being written.
#[test]
fn a_deleted_comment_leaves_the_keyboard_where_it_was() {
    use crate::ui_controls::accessibility_probe::keyboard_after;
    let mut both = pending_comment();
    let mut second = both.threads[0].comments[0].clone();
    second.id = Some("second".into());
    both.threads[0].comments.push(second);

    let mut state = commented_line_7("delete-focus.invalid");
    read_discussion(&mut state, both);
    drop(state.update_discussion(Action::Delete("second".into())));
    finish(&mut state, Outcome::Applied);
    read_discussion(&mut state, pending_comment());
    let focus = caught(&mut state);
    let holds = keyboard_after(around_line_7(&state), None, focus);
    assert_eq!(holds.as_deref(), Some("Reply"));

    for writing in [false, true] {
        let mut state = commented_line_7("delete-focus.invalid");
        if writing {
            drop(state.update_discussion(Action::BeginFile("file.rs".into())));
        }
        drop(state.update_discussion(Action::Delete("comment".into())));
        finish(&mut state, Outcome::Applied);
        read_discussion(&mut state, PullRequestConversation::default());
        let composer = writing.then(|| state.question_ids.composer.clone());
        assert_eq!(catches(&mut state), [Effect::CatchKeyboard(composer)]);
    }
}

/// A comment begun or taken up before GitHub's answer is read keeps the
/// keyboard. One gone to while it is being sent goes once it is posted.
#[test]
fn a_comment_gone_to_since_keeps_the_keyboard() {
    let mut state = commented_line_7("undo-delete-focus.invalid");
    drop(state.update_discussion(Action::Delete("comment".into())));
    finish(&mut state, Outcome::Applied);
    drop(state.update_discussion(Action::Undo));
    assert!(state.discussion.composer.is_some());
    read_discussion(&mut state, PullRequestConversation::default());
    assert!(catches(&mut state).is_empty());

    let mut state = commented_line_7("begin-after-reply.invalid");
    send_reply(&mut state);
    finish(&mut state, Outcome::Applied);
    drop(state.update_discussion(Action::BeginFile("file.rs".into())));
    read_discussion(&mut state, pending_comment());
    assert!(catches(&mut state).is_empty());

    let mut state = commented_line_7("show-while-sending.invalid");
    send_reply(&mut state);
    drop(state.update_discussion(Action::ShowComposer));
    finish(&mut state, Outcome::Applied);
    read_discussion(&mut state, pending_comment());
    let reply = Some(state.reply_id("thread"));
    assert_eq!(catches(&mut state), [Effect::CatchKeyboard(reply)]);
}

/// By the read after one that failed, the person has gone on.
#[test]
fn a_read_that_fails_gives_no_keyboard_back_later() {
    use super::super::Action as ReviewAction;
    let lost = "The connection was lost.";
    for fails in ["review", "discussion", "answer"] {
        let mut state = commented_line_7(&format!("failed-{fails}-focus.invalid"));
        drop(state.update_discussion(Action::Resolve {
            thread: "thread".into(),
            resolved: true,
        }));
        finish(&mut state, Outcome::Applied);
        assert!(state.discussion.returns_to.is_some());
        match fails {
            "review" => drop(state.update_inner(ReviewAction::Loaded {
                generation: state.generation,
                load: state.load_generation,
                result: Err(lost.into()),
            })),
            "discussion" => drop(state.update_discussion(Action::Loaded {
                generation: state.generation,
                load: state.load_generation,
                result: Err(lost.into()),
            })),
            _ => {
                let now = std::time::Instant::now();
                let (review, ..) = state.abandon_stuck_reads(now, std::time::Duration::ZERO);
                assert!(review, "GitHub didn't answer");
            }
        }
        read_discussion(&mut state, pending_comment());
        assert!(catches(&mut state).is_empty(), "{fails}");
    }
}

/// A refusal answers the question the review was submitted with, and its
/// buttons go. The popover stays, with the keyboard on Submit.
#[test]
fn a_refused_submission_keeps_the_keyboard_in_the_popover() {
    use crate::ui_controls::accessibility_probe::keyboard_enters;
    use iced_accessibility::accesskit::Role;
    let mut state = ready();
    state.target.as_mut().unwrap().repository =
        GitHubRepoKey::new("refused-focus.invalid", None, "o", "r").unwrap();
    for action in [
        Action::ToggleReview,
        Action::Event(ReviewEvent::Approve),
        Action::PrepareSubmit,
        Action::ConfirmSubmit,
    ] {
        drop(state.update_discussion(action));
    }
    assert!(state.discussion.busy && state.discussion.submitting);
    finish(&mut state, Outcome::Declined("No.".into()));
    let submit = Effect::CatchKeyboard(Some(state.question_ids.submit.clone()));
    assert!(state.effects.contains(&submit), "{:?}", state.effects);
    let focus = caught(&mut state);
    let popup = &state.question_ids.review_popup;
    assert!(keyboard_enters(state.review_control(false), focus, popup));

    // The keyboard comes to Submit with why it is there.
    let nodes = accessible_nodes(state.review_popup());
    let submit = nodes
        .iter()
        .find(|node| node.role() == Role::Button && node.label() == Some("Submit review"));
    let said = state.discussion.submit_error.as_deref();
    assert!(said.is_some());
    assert_eq!(submit.expect("it can be sent again").description(), said);
}

/// Reply is under the review popover by the time the discussion is read again.
#[test]
fn a_late_answer_takes_no_keyboard_out_of_the_popover() {
    let mut state = commented_line_7("popover-focus.invalid");
    for open in [false, true] {
        send_reply(&mut state);
        finish(&mut state, Outcome::Applied);
        if open {
            drop(state.update_discussion(Action::ToggleReview));
        }
        assert_eq!(state.discussion.review_open, open);
        drop(state.take_effects());
        read_discussion(&mut state, pending_comment());
        assert_eq!(caught(&mut state).units() == 0, open);
    }
}

/// "It’s there" and "It isn’t there" lead back to the pull request's own
/// comment box when that is where the comment was written.
#[test]
fn settling_the_pull_requests_own_comment_returns_to_its_box() {
    for arrived in [true, false] {
        let mut state = ready_unselected().with_descriptions(true);
        write_comment(&mut state, "Ship it");
        unconfirm(&mut state);
        assert_eq!(state.answer_id(), None, "nobody knows if it was sent");
        drop(state.take_effects());
        drop(state.update_discussion(Action::Settle { arrived }));
        let own = state.answer_id().cloned();
        assert!(own.is_some());
        assert_eq!(state.take_effects(), [Effect::ReturnKeyboard(own)]);
    }
}

/// A comment that did reach GitHub is on the page only once that is read, so
/// the control it was started from is tried again then. One that didn't is
/// gone to, in its own file.
#[test]
fn settling_a_comment_leads_to_where_it_is() {
    let unanswered = |host: &str| {
        let mut state = commented_line_7(host);
        send_reply(&mut state);
        finish(&mut state, Outcome::Unknown("reply lost".into()));
        drop(state.take_effects());
        state
    };
    let mut state = unanswered("settled-focus.invalid");
    drop(state.update_discussion(Action::Settle { arrived: true }));
    let reply = Some(state.reply_id("thread"));
    assert_eq!(
        state.take_effects(),
        [Effect::ReturnKeyboard(reply.clone())]
    );
    read_discussion(&mut state, pending_comment());
    assert_eq!(catches(&mut state), [Effect::CatchKeyboard(reply)]);

    let mut state = unanswered("not-settled-focus.invalid");
    let names = ["file.rs", "other.rs"];
    let entries = names.map(|name| entry(name, ChangeKind::Modified));
    state.adopt(&loaded(entries.into(), vec![]));
    state.selected = Some(RepoPath::parse("other.rs").unwrap());
    drop(state.take_effects());
    drop(state.update_discussion(Action::Settle { arrived: false }));
    assert_eq!(state.selected.as_ref().unwrap().display(), "file.rs");
    assert!(state.discussion.focus_waits);
    let composer = Effect::ReturnKeyboard(Some(state.question_ids.composer.clone()));
    let effects = state.take_effects();
    assert!(matches!(&effects[0], Effect::OpenFile { path, .. } if path.display() == "file.rs"));
    assert_eq!(effects[1..], [reveals_line_7(), composer]);
}

/// Changes that can't be read leave nowhere to show the comment gone to. The
/// pane's title gets the keyboard in its place, each time a retry fails, and
/// hands it on once one reads them, unless it is on another control by then.
#[test]
fn a_comment_whose_changes_cannot_be_read_leaves_the_keyboard_on_the_title() {
    use super::super::Action as ReviewAction;
    use crate::repository_widget::RepositoryAction;
    use crate::repository_widget::test_support::{fail_comparison, finish_comparison};
    use crate::ui_controls::{accessibility_probe::keyboard_after, button};

    let card = crate::model::CardId::new();
    for (held, failed, retried) in [
        (None, "Title", "Comment"),
        (Some("Review"), "Review", "Review"),
    ] {
        let mut state = ready();
        let mut runtime = repository_pane();
        let controls = |state: &State| -> Element<'static, ()> {
            let title = crate::workspace_widget::card_focus_id(card);
            let composer = state.question_ids.composer.clone();
            widget::column::with_children(vec![
                button::quiet("Title").id(title).on_press(()).into(),
                button::quiet("Review").on_press(()).into(),
                button::quiet("Comment").id(composer).on_press(()).into(),
            ])
            .into()
        };
        for action in [
            ReviewAction::SelectFile(RepoPath::parse("file.rs").unwrap()),
            ReviewAction::Discussion(Action::BeginFile("file.rs".into())),
            ReviewAction::Discussion(Action::ShowComposer),
        ] {
            let _ = state.apply_action(card, action, &mut runtime);
        }
        assert!(state.awaits_composer(&runtime));

        fail_comparison(&mut runtime, "Git didn’t answer");
        let focus = state.changes_read(card, &runtime);
        let holds = keyboard_after(controls(&state), held, focus);
        assert_eq!(holds.as_deref(), Some(failed));
        assert_eq!(state.changes_read(card, &runtime).units(), 0, "said once");

        // Nothing is waited for, so a notice that leaves hands it on.
        assert!(!state.awaits_composer(&runtime));
        state.effects.push(Effect::ReturnKeyboard(None));
        let applied = state.apply_repository_effects(card, &mut runtime);
        assert_eq!(applied.repository_tasks.len(), 1);

        // Retry goes as it is pressed, so nothing may have the keyboard.
        for _ in 0..2 {
            drop(runtime.update(RepositoryAction::RetryDiff { card }));
            assert_eq!(state.changes_read(card, &runtime).units(), 0);
            assert!(state.awaits_composer(&runtime));
            fail_comparison(&mut runtime, "Git didn’t answer");
            let focus = state.changes_read(card, &runtime);
            let holds = keyboard_after(controls(&state), held, focus);
            assert_eq!(holds.as_deref(), Some(failed));
        }

        drop(runtime.update(RepositoryAction::RetryDiff { card }));
        assert_eq!(state.changes_read(card, &runtime).units(), 0);
        finish_comparison(&mut runtime, "old\n", "new\n");
        let focus = state.changes_read(card, &runtime);
        let holds = keyboard_after(controls(&state), Some(failed), focus);
        assert_eq!(holds.as_deref(), Some(retried));
        assert_eq!(state.changes_read(card, &runtime).units(), 0);
    }
}

/// Someone who leaves changes that can't be read waits for nothing, and a
/// control that goes elsewhere hands the keyboard on.
#[test]
fn leaving_changes_that_cannot_be_read_waits_for_no_comment() {
    use super::super::Action as ReviewAction;
    use crate::repository_widget::RepositoryAction;

    let card = crate::model::CardId::new();
    let mut state = ready();
    let mut runtime = repository_pane();
    for action in [
        ReviewAction::SelectFile(RepoPath::parse("file.rs").unwrap()),
        ReviewAction::Discussion(Action::BeginFile("file.rs".into())),
        ReviewAction::Discussion(Action::ShowComposer),
    ] {
        let _ = state.apply_action(card, action, &mut runtime);
    }
    crate::repository_widget::test_support::fail_comparison(&mut runtime, "Git didn’t answer");
    drop(state.changes_read(card, &runtime));
    assert!(state.discussion.focus_failed);

    drop(runtime.update(RepositoryAction::BackToFiles { card }));
    assert_eq!(runtime.selected_path(), None);
    assert_eq!(state.changes_read(card, &runtime).units(), 0);
    assert!(!state.awaits_composer(&runtime));
}

/// A comparison that can't be made is said aloud, each time Retry fails.
#[test]
fn changes_that_cannot_be_read_are_announced() {
    let card = crate::model::CardId::new();
    let mut state = ready();
    let mut runtime = repository_pane();
    let file = RepoPath::parse("file.rs").unwrap();
    let _ = state.apply_action(card, super::super::Action::SelectFile(file), &mut runtime);
    crate::repository_widget::test_support::fail_comparison(&mut runtime, "Git didn’t answer");
    let pane = crate::repository_widget::view(card, &runtime);
    let nodes = accessible_nodes(pane.map(|_| Action::Preview));
    for said in ["Could not compute diff", "Git didn’t answer"] {
        assert!(
            nodes
                .iter()
                .any(|node| node.label() == Some(said) && node.live() == Some(Live::Polite)),
            "{said}"
        );
    }
}

struct PollingGateApi {
    inner: ScriptedApi,
    auto_ready: std::sync::atomic::AtomicBool,
    manual_ready: std::sync::atomic::AtomicBool,
}

impl PollingGateApi {
    fn new(auto_ready: bool, manual_ready: bool) -> Self {
        Self {
            inner: ScriptedApi::new(),
            auto_ready: std::sync::atomic::AtomicBool::new(auto_ready),
            manual_ready: std::sync::atomic::AtomicBool::new(manual_ready),
        }
    }
}

impl GitHubReviewApi for PollingGateApi {
    fn review_context(
        &self,
        key: &PullRequestKey,
        cancellation: &CancellationToken,
    ) -> Result<ReviewContext, crate::github::GitHubError> {
        self.inner.review_context(key, cancellation)
    }

    fn pull_request_file_page(
        &self,
        key: &PullRequestKey,
        cursor: Option<&str>,
        cancellation: &CancellationToken,
    ) -> Result<crate::github::PullRequestFilePage, crate::github::GitHubError> {
        self.inner.pull_request_file_page(key, cursor, cancellation)
    }

    fn pull_request_files(
        &self,
        key: &PullRequestKey,
        cancellation: &CancellationToken,
    ) -> Result<PullRequestFiles, crate::github::GitHubError> {
        self.inner.pull_request_files(key, cancellation)
    }

    fn conversation(
        &self,
        key: &PullRequestKey,
        cancellation: &CancellationToken,
    ) -> Result<crate::github::PullRequestConversation, crate::github::GitHubError> {
        self.inner.conversation(key, cancellation)
    }

    fn start_review(
        &self,
        repository: &GitHubRepoKey,
        pull_request_id: &str,
        commit_oid: &str,
        cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<crate::github::PendingReview>, crate::github::GitHubError>
    {
        self.inner
            .start_review(repository, pull_request_id, commit_oid, cancellation)
    }

    fn add_review_thread(
        &self,
        repository: &GitHubRepoKey,
        request: &crate::github::AddReviewThreadRequest,
        cancellation: &CancellationToken,
    ) -> Result<
        ReviewMutationOutcome<crate::github::PullRequestReviewThread>,
        crate::github::GitHubError,
    > {
        self.inner
            .add_review_thread(repository, request, cancellation)
    }

    fn reply_to_thread(
        &self,
        repository: &GitHubRepoKey,
        request: &crate::github::ReplyToThreadRequest,
        cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<crate::github::PullRequestComment>, crate::github::GitHubError>
    {
        self.inner
            .reply_to_thread(repository, request, cancellation)
    }

    fn update_comment(
        &self,
        repository: &GitHubRepoKey,
        comment_id: &str,
        body: &str,
        cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<crate::github::PullRequestComment>, crate::github::GitHubError>
    {
        self.inner
            .update_comment(repository, comment_id, body, cancellation)
    }

    fn delete_comment(
        &self,
        repository: &GitHubRepoKey,
        comment_id: &str,
        cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<()>, crate::github::GitHubError> {
        self.inner
            .delete_comment(repository, comment_id, cancellation)
    }

    fn submit_review(
        &self,
        repository: &GitHubRepoKey,
        request: &crate::github::SubmitReviewRequest,
        cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<crate::github::SubmittedReview>, crate::github::GitHubError>
    {
        self.inner.submit_review(repository, request, cancellation)
    }

    fn discard_review(
        &self,
        repository: &GitHubRepoKey,
        review_id: &str,
        cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<()>, crate::github::GitHubError> {
        self.inner
            .discard_review(repository, review_id, cancellation)
    }

    fn set_thread_resolved(
        &self,
        repository: &GitHubRepoKey,
        thread_id: &str,
        resolved: bool,
        cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<()>, crate::github::GitHubError> {
        self.inner
            .set_thread_resolved(repository, thread_id, resolved, cancellation)
    }

    fn set_file_viewed(
        &self,
        repository: &GitHubRepoKey,
        pull_request_id: &str,
        path: &str,
        viewed: bool,
        cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<()>, crate::github::GitHubError> {
        self.inner
            .set_file_viewed(repository, pull_request_id, path, viewed, cancellation)
    }

    fn list_pull_requests(
        &self,
        request: &crate::github::ListPullRequestsRequest,
        cancellation: &CancellationToken,
    ) -> Result<Vec<PullRequest>, crate::github::GitHubError> {
        self.inner.list_pull_requests(request, cancellation)
    }

    fn pull_request_page(
        &self,
        repository: &GitHubRepoKey,
        cursor: Option<&str>,
        cancellation: &CancellationToken,
    ) -> Result<PullRequestPage, crate::github::GitHubError> {
        self.inner
            .pull_request_page(repository, cursor, cancellation)
    }

    fn pull_request(
        &self,
        key: &PullRequestKey,
        cancellation: &CancellationToken,
    ) -> Result<PullRequest, crate::github::GitHubError> {
        self.inner.pull_request(key, cancellation)
    }

    fn polling_ready(&self, _host: &str, manual: bool) -> bool {
        let ready = if manual {
            &self.manual_ready
        } else {
            &self.auto_ready
        };
        ready.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn polling_rate_limit(&self, _host: &str) -> Option<crate::github::polling::RateLimit> {
        (!self.manual_ready.load(std::sync::atomic::Ordering::SeqCst)).then(|| {
            crate::github::polling::RateLimit::secondary(crate::github::polling::now() + 600)
        })
    }

    fn polling_ready_at(&self, _host: &str) -> Option<u64> {
        (!self.auto_ready.load(std::sync::atomic::Ordering::SeqCst))
            .then(|| crate::github::polling::now() + 600)
    }
}

/// An applied discussion mutation reloads through transient failure backoff
/// because the user's write just succeeded and needs fresh review state.
#[test]
fn applied_mutation_reloads_during_transient_backoff() {
    let api = Arc::new(PollingGateApi::new(false, true));
    let mut state = ready();
    state.api = api;
    state.discussion.busy = true;
    let before = state.load_generation;

    drop(state.update_discussion(Action::Finished {
        generation: state.generation,
        outcome: Outcome::Applied,
    }));

    assert!(state.review_is_refreshing());
    assert_eq!(state.load_generation, before + 1);
    assert!(!state.review_catch_up_owed);
}

/// When an actual rate limit blocks the post-mutation reload, the review does
/// not bypass the limit and arms catch-up so it reloads as soon as the limit
/// clears.
#[test]
fn applied_mutation_during_rate_limit_respects_limit_and_arms_catch_up() {
    use std::sync::atomic::Ordering;

    let api = Arc::new(PollingGateApi::new(false, false));
    let mut state = ready();
    state.api = api.clone();
    state.discussion.busy = true;
    state.last_refresh = Some(Instant::now());
    let before = state.load_generation;

    drop(state.update_discussion(Action::Finished {
        generation: state.generation,
        outcome: Outcome::Applied,
    }));

    assert!(
        !state.review_is_refreshing(),
        "must not bypass an active rate limit"
    );
    assert_eq!(state.load_generation, before);
    assert!(state.review_catch_up_owed);

    // Still rate-limited: RefreshIfDue does not start a load.
    drop(state.update(super::super::Action::RefreshIfDue(Instant::now())));
    assert!(!state.review_is_refreshing());
    assert_eq!(state.load_generation, before);
    assert!(state.review_catch_up_owed);

    // Rate limit clears: catch-up triggers immediately without waiting for the
    // 30s cadence.
    api.auto_ready.store(true, Ordering::SeqCst);
    api.manual_ready.store(true, Ordering::SeqCst);
    drop(state.update(super::super::Action::RefreshIfDue(Instant::now())));
    assert!(state.review_is_refreshing());
    assert_eq!(state.load_generation, before + 1);
    assert!(!state.review_catch_up_owed);
}

#[tokio::test]
async fn editing_a_parked_draft_while_loading_flushes_once_cache_arrives() {
    use super::super::Action as ReviewAction;
    use reanchor_receipt_tests::outputs;

    let directory = tempfile::tempdir().unwrap();
    let store: Arc<dyn cache::Store> =
        Arc::new(cache::JsonStore::new(directory.path().join("cache")));
    let mut state = ready();
    state.cache = Some(store.clone());
    let key = state.snapshot().unwrap().key;

    drop(state.update_discussion(Action::ToggleReview));
    drop(state.update_discussion(Action::Begin(anchor())));
    write_draft(&mut state, "Initial comment");
    write_summary(&mut state, "Initial summary");
    for receipt in outputs(state.persist_cache()).await {
        drop(state.update(receipt));
    }
    assert!(!state.drafts_need_save());
    assert!(state.restart_blocker().is_none());

    // Park PR #1's draft by switching to PR #2, then return to PR #1 while it loads.
    drop(state.update(ReviewAction::Open(target(2))));
    let open = state.update(ReviewAction::Open(target(1)));
    let mut cached = outputs(open).await;
    assert_eq!(cached.len(), 1);
    let cached = cached.pop().unwrap();
    assert!(matches!(
        &cached,
        ReviewAction::Cached {
            result: Ok(Some(_)),
            ..
        }
    ));
    assert_eq!(state.load, LoadState::Loading);
    assert!(state.range.is_none());
    assert!(state.discussion.review_open);

    // Edit both composer and summary through `State::update` while `range` is still `None`.
    let append =
        text_editor::Action::Edit(text_editor::Edit::Paste(Arc::new(" + edited".to_owned())));
    assert!(
        outputs(state.update(ReviewAction::Discussion(Action::Composer(append.clone()))))
            .await
            .is_empty()
    );
    assert!(
        outputs(state.update(ReviewAction::Discussion(Action::Summary(append))))
            .await
            .is_empty()
    );
    assert!(state.drafts_dirty, "dirty flag must survive missing range");
    assert!(state.drafts_need_save());
    assert!(state.range.is_none());

    // Adopting the older cached snapshot must keep the newer local edits and leave them dirty
    // for the `persist_cache()` call at the end of `State::update`.
    drop(state.update_inner(cached));
    assert!(state.range.is_some());
    assert_eq!(state.load, LoadState::Ready);
    assert_eq!(
        state
            .discussion
            .composer
            .as_ref()
            .unwrap()
            .content
            .text()
            .trim_end(),
        "Initial comment + edited"
    );
    assert_eq!(
        state.discussion.summary.text().trim_end(),
        "Initial summary + edited"
    );
    assert!(state.drafts_dirty);

    let receipts = outputs(state.persist_cache()).await;
    assert_eq!(receipts.len(), 1);
    for receipt in receipts {
        assert!(matches!(
            &receipt,
            ReviewAction::CacheSaved {
                result: Ok(true),
                ..
            }
        ));
        drop(state.update(receipt));
    }
    assert!(!state.drafts_need_save());
    assert!(!state.waits_for_draft());
    assert!(state.restart_blocker().is_none());

    let saved = store.load(&key).unwrap().unwrap().drafts.unwrap();
    assert_eq!(
        saved.composer.as_ref().unwrap().body.trim_end(),
        "Initial comment + edited"
    );
    assert_eq!(saved.summary.trim_end(), "Initial summary + edited");
}

#[tokio::test]
async fn cancelling_a_parked_draft_while_loading_is_not_clobbered_by_cache_and_persists_removal() {
    use super::super::Action as ReviewAction;
    use reanchor_receipt_tests::outputs;

    let directory = tempfile::tempdir().unwrap();
    let store: Arc<dyn cache::Store> =
        Arc::new(cache::JsonStore::new(directory.path().join("cache")));
    let mut state = ready();
    state.cache = Some(store.clone());
    let key = state.snapshot().unwrap().key;

    drop(state.update_discussion(Action::Begin(anchor())));
    write_draft(&mut state, "Discard while loading");
    for receipt in outputs(state.persist_cache()).await {
        drop(state.update(receipt));
    }
    assert!(!state.drafts_need_save());

    drop(state.update(ReviewAction::Open(target(2))));
    let open = state.update(ReviewAction::Open(target(1)));
    let cached = outputs(open).await.pop().unwrap();
    assert_eq!(state.load, LoadState::Loading);
    assert!(state.range.is_none());
    assert!(state.discussion.composer.is_some());

    assert!(
        outputs(state.update(ReviewAction::Discussion(Action::Cancel)))
            .await
            .is_empty()
    );
    assert!(state.discussion.composer.is_none());
    assert!(
        state.cache_dirty,
        "cancel must remain dirty until persisted"
    );
    assert!(state.drafts_need_save());

    drop(state.update_inner(cached));
    assert!(state.range.is_some());
    assert!(
        state.discussion.composer.is_none(),
        "cached snapshot must not resurrect a draft cancelled while loading"
    );
    assert!(state.cache_dirty);

    let receipts = outputs(state.persist_cache()).await;
    assert_eq!(receipts.len(), 1);
    for receipt in receipts {
        assert!(matches!(
            &receipt,
            ReviewAction::CacheSaved {
                result: Ok(true),
                ..
            }
        ));
        drop(state.update(receipt));
    }
    assert!(!state.drafts_need_save());
    assert!(!state.waits_for_draft());
    assert!(state.restart_blocker().is_none());
    assert!(store.load(&key).unwrap().unwrap().drafts.is_none());
}

#[tokio::test]
async fn cancelling_a_parked_draft_while_loading_then_failed_load_does_not_wedge_restart_blocker() {
    use super::super::Action as ReviewAction;
    use reanchor_receipt_tests::outputs;

    for moved_head in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let store: Arc<dyn cache::Store> =
            Arc::new(cache::JsonStore::new(directory.path().join("cache")));
        let mut state = ready();
        state.cache = Some(store);

        drop(state.update_discussion(Action::Begin(anchor())));
        write_draft(&mut state, "Cancel before offline failure");
        for receipt in outputs(state.persist_cache()).await {
            drop(state.update(receipt));
        }
        assert!(!state.drafts_need_save());

        drop(state.update(ReviewAction::Open(target(2))));
        let mut reopened = target(1);
        if moved_head {
            Arc::make_mut(&mut reopened.pull_request).head_ref_oid = "f".repeat(40);
        }
        let open = state.update(ReviewAction::Open(reopened));
        let cached = if moved_head {
            outputs(open).await.pop().unwrap()
        } else {
            drop(open);
            ReviewAction::Cached {
                generation: state.generation,
                result: Ok(None),
            }
        };

        assert!(
            outputs(state.update(ReviewAction::Discussion(Action::Cancel)))
                .await
                .is_empty()
        );
        assert!(state.discussion.composer.is_none());
        assert!(state.cache_dirty);
        assert!(state.drafts_need_save());

        drop(state.update_inner(cached));
        assert!(state.range.is_none(), "{moved_head}");
        assert!(state.discussion.composer.is_none(), "{moved_head}");
        assert_eq!(state.load, LoadState::Loading);

        // Attempting to leave while the load is still in flight records a SAVING refusal.
        drop(state.update(ReviewAction::Close));
        assert!(state.target.is_some());
        assert_eq!(state.notice.as_deref(), Some(SAVING));

        // Once the load fails with no snapshot available, nothing can be saved and there is no
        // draft text left to lose, so navigation and quit must immediately unblock.
        drop(state.update(ReviewAction::Loaded {
            generation: state.generation,
            load: state.load_generation,
            result: Err("Offline".into()),
        }));
        assert!(matches!(state.load, LoadState::Failed(_)));
        assert!(!state.waits_for_draft(), "{moved_head}");
        assert_eq!(state.restart_blocker(), None, "{moved_head}");
        assert_eq!(state.notice, None, "{moved_head}");

        drop(state.update(ReviewAction::Close));
        assert!(state.target.is_none(), "{moved_head}");
    }
}

#[tokio::test]
async fn editing_a_parked_draft_while_loading_then_failed_load_surfaces_retry_instead_of_saving() {
    use super::super::Action as ReviewAction;
    use reanchor_receipt_tests::outputs;

    for moved_head in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let store: Arc<dyn cache::Store> =
            Arc::new(cache::JsonStore::new(directory.path().join("cache")));
        let mut state = ready();
        state.cache = Some(store.clone());
        let key = state.snapshot().unwrap().key;

        drop(state.update_discussion(Action::Begin(anchor())));
        write_draft(&mut state, "Original");
        for receipt in outputs(state.persist_cache()).await {
            drop(state.update(receipt));
        }
        assert!(!state.drafts_need_save());

        drop(state.update(ReviewAction::Open(target(2))));
        let mut reopened = target(1);
        if moved_head {
            Arc::make_mut(&mut reopened.pull_request).head_ref_oid = "f".repeat(40);
        }
        let open = state.update(ReviewAction::Open(reopened));
        let cached = if moved_head {
            outputs(open).await.pop().unwrap()
        } else {
            drop(open);
            ReviewAction::Cached {
                generation: state.generation,
                result: Ok(None),
            }
        };

        let edit = text_editor::Action::Edit(text_editor::Edit::Paste(Arc::new(
            " + offline edit".to_owned(),
        )));
        assert!(
            outputs(state.update(ReviewAction::Discussion(Action::Composer(edit))))
                .await
                .is_empty()
        );
        assert!(state.drafts_dirty);
        assert!(state.drafts_need_save());

        drop(state.update_inner(cached));
        assert!(state.range.is_none(), "{moved_head}");
        assert_eq!(
            state
                .discussion
                .composer
                .as_ref()
                .unwrap()
                .content
                .text()
                .trim_end(),
            "Original + offline edit"
        );

        drop(state.update(ReviewAction::Open(target(2))));
        assert_eq!(state.refused(2), Some(SAVING));

        drop(state.update(ReviewAction::Loaded {
            generation: state.generation,
            load: state.load_generation,
            result: Err("Offline".into()),
        }));
        assert!(matches!(state.load, LoadState::Failed(_)));
        assert_ne!(state.restart_blocker(), Some(SAVING), "{moved_head}");
        assert_eq!(state.restart_blocker(), Some(UNSAVED), "{moved_head}");
        assert!(state.unsaved_draft_reason().is_some(), "{moved_head}");
        assert_eq!(state.refused(2), Some(UNSAVED), "{moved_head}");
        assert!(
            super::super::tests::element_texts(state.notice(false))
                .iter()
                .any(|text| text == "Retry saving draft"),
            "{moved_head}"
        );

        // Retrying the draft save reloads the PR and flushes the edited draft once loaded.
        drop(state.update_inner(ReviewAction::RetryCacheSave));
        assert_eq!(state.load, LoadState::Loading, "{moved_head}");
        let mut next = loaded(vec![entry("file.rs", ChangeKind::Modified)], vec![]);
        if moved_head {
            let head = Oid::parse("f".repeat(40)).unwrap();
            next.context.head_oid = head.as_str().to_owned();
            next.pull_request.head_ref_oid = head.as_str().to_owned();
            next.range.head = head;
        }
        drop(state.update_inner(ReviewAction::Loaded {
            generation: state.generation,
            load: state.load_generation,
            result: Ok(Arc::new(next)),
        }));
        let receipts = outputs(state.persist_cache()).await;
        assert_eq!(receipts.len(), 1, "{moved_head}");
        for receipt in receipts {
            assert!(matches!(
                &receipt,
                ReviewAction::CacheSaved {
                    result: Ok(true),
                    ..
                }
            ));
            drop(state.update(receipt));
        }
        assert!(!state.drafts_need_save(), "{moved_head}");
        assert_eq!(state.restart_blocker(), None, "{moved_head}");
        let saved = store.load(&key).unwrap().unwrap().drafts.unwrap();
        assert_eq!(
            saved.composer.as_ref().unwrap().body.trim_end(),
            "Original + offline edit"
        );
    }

    // Cancelling an edited draft after the load already failed immediately clears the blocker.
    let directory = tempfile::tempdir().unwrap();
    let store: Arc<dyn cache::Store> =
        Arc::new(cache::JsonStore::new(directory.path().join("cache")));
    let mut state = ready();
    state.cache = Some(store);
    drop(state.update_discussion(Action::Begin(anchor())));
    write_draft(&mut state, "Original");
    for receipt in outputs(state.persist_cache()).await {
        drop(state.update(receipt));
    }
    drop(state.update(ReviewAction::Open(target(2))));
    drop(state.update(ReviewAction::Open(target(1))));
    let edit =
        text_editor::Action::Edit(text_editor::Edit::Paste(Arc::new(" + abandon".to_owned())));
    drop(state.update(ReviewAction::Discussion(Action::Composer(edit))));
    drop(state.update_inner(ReviewAction::Cached {
        generation: state.generation,
        result: Ok(None),
    }));
    drop(state.update(ReviewAction::Loaded {
        generation: state.generation,
        load: state.load_generation,
        result: Err("Offline".into()),
    }));
    assert_eq!(state.restart_blocker(), Some(UNSAVED));
    drop(state.update(ReviewAction::Close));
    assert!(state.target.is_some());
    assert_eq!(state.notice.as_deref(), Some(UNSAVED));

    drop(state.update(ReviewAction::Discussion(Action::Cancel)));
    assert_eq!(state.notice, None);
    assert_eq!(state.restart_blocker(), None);
    assert!(!state.waits_for_draft());
    drop(state.update(ReviewAction::Close));
    assert!(state.target.is_none());
}

#[tokio::test]
async fn noop_and_cleared_fresh_actions_while_loading_do_not_hide_saved_cached_draft() {
    use super::super::Action as ReviewAction;
    use reanchor_receipt_tests::outputs;

    for moved_head in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let store: Arc<dyn cache::Store> =
            Arc::new(cache::JsonStore::new(directory.path().join("cache")));
        let mut writer = ready();
        writer.cache = Some(store.clone());
        let key = writer.snapshot().unwrap().key;
        drop(writer.update_discussion(Action::Begin(anchor())));
        write_draft(&mut writer, "Saved on disk");
        for receipt in outputs(writer.persist_cache()).await {
            drop(writer.update(receipt));
        }
        assert!(!writer.drafts_need_save());
        drop(writer);

        // Fresh state with no parked draft opens PR #1 while the cached snapshot loads.
        let mut state = State::new(
            Arc::new(ScriptedApi::new()),
            RepositoryService::system("git"),
        )
        .with_cache(Some(store.clone()));
        let mut reopened = target(1);
        if moved_head {
            Arc::make_mut(&mut reopened.pull_request).head_ref_oid = "f".repeat(40);
        }
        let open = state.update(ReviewAction::Open(reopened));
        let cached = outputs(open).await.pop().unwrap();
        assert_eq!(state.load, LoadState::Loading);
        assert!(state.range.is_none());
        assert!(state.discussion.composer.is_none());

        // No-op or blocked discussion actions while loading must neither mark drafts dirty
        // nor block leaving.
        for action in [
            Action::Cancel,
            Action::Undo,
            Action::Event(ReviewEvent::Approve),
            Action::Begin(anchor()),
            Action::Summary(text_editor::Action::Edit(text_editor::Edit::Backspace)),
            Action::CommentBox(text_editor::Action::Edit(text_editor::Edit::Backspace)),
            Action::HandedOver(None),
            Action::Finished {
                generation: state.generation.wrapping_sub(1),
                outcome: Outcome::Applied,
            },
        ] {
            assert!(
                outputs(state.update(ReviewAction::Discussion(action)))
                    .await
                    .is_empty(),
                "{moved_head}"
            );
        }
        assert!(!state.drafts_need_save(), "{moved_head}");
        assert!(!state.cache_dirty && !state.drafts_dirty, "{moved_head}");
        assert!(!state.waits_for_draft(), "{moved_head}");
        assert_eq!(state.restart_blocker(), None, "{moved_head}");

        // The comment box takes text by then, which is no draft yet. A restart
        // would lose it, until it is deleted again.
        for (edit, blocker) in [
            (text_editor::Edit::Insert('x'), Some(EARLY)),
            (text_editor::Edit::Backspace, None),
        ] {
            let typed = Action::CommentBox(text_editor::Action::Edit(edit));
            drop(state.update(ReviewAction::Discussion(typed)));
            assert_eq!(state.restart_blocker(), blocker, "{moved_head}");
            assert!(!state.drafts_need_save(), "{moved_head}");
        }

        // Typing into an empty summary and deleting it before `Cached` arrives on a fresh
        // (non-parked) open must still allow the saved cached draft to restore.
        drop(state.update(ReviewAction::Discussion(Action::Summary(
            text_editor::Action::Edit(text_editor::Edit::Insert('x')),
        ))));
        assert!(state.drafts_need_save(), "{moved_head}");
        drop(state.update(ReviewAction::Discussion(Action::Summary(
            text_editor::Action::SelectAll,
        ))));
        drop(state.update(ReviewAction::Discussion(Action::Summary(
            text_editor::Action::Edit(text_editor::Edit::Delete),
        ))));
        assert!(!state.discussion.has_draft(), "{moved_head}");

        drop(state.update_inner(cached));
        assert_eq!(
            state
                .discussion
                .composer
                .as_ref()
                .expect("saved cached draft must restore")
                .content
                .text()
                .trim_end(),
            "Saved on disk",
            "{moved_head}"
        );
        assert!(!state.drafts_need_save(), "{moved_head}");
        assert!(!state.drafts_dirty, "{moved_head}");
        assert_eq!(state.restart_blocker(), None, "{moved_head}");

        if moved_head {
            drop(state.update(ReviewAction::Loaded {
                generation: state.generation,
                load: state.load_generation,
                result: Err("Offline".into()),
            }));
            assert_eq!(state.restart_blocker(), None);
            assert_eq!(state.unsaved_draft_reason(), None);
        } else {
            assert!(outputs(state.persist_cache()).await.is_empty());
            let saved = store.load(&key).unwrap().unwrap().drafts.unwrap();
            assert_eq!(saved.composer.unwrap().body.trim_end(), "Saved on disk");
        }
    }
}

#[tokio::test]
async fn clearing_a_parked_summary_while_loading_is_not_clobbered_by_cache_and_persists_removal() {
    use super::super::Action as ReviewAction;
    use reanchor_receipt_tests::outputs;

    let directory = tempfile::tempdir().unwrap();
    let store: Arc<dyn cache::Store> =
        Arc::new(cache::JsonStore::new(directory.path().join("cache")));
    let mut state = ready();
    state.cache = Some(store.clone());
    let key = state.snapshot().unwrap().key;

    drop(state.update_discussion(Action::ToggleReview));
    write_summary(&mut state, "Initial summary");
    for receipt in outputs(state.persist_cache()).await {
        drop(state.update(receipt));
    }
    assert!(!state.drafts_need_save());

    drop(state.update(ReviewAction::Open(target(2))));
    let open = state.update(ReviewAction::Open(target(1)));
    let cached = outputs(open).await.pop().unwrap();
    assert_eq!(state.load, LoadState::Loading);
    assert!(state.range.is_none());
    assert_eq!(
        state.discussion.summary.text().trim_end(),
        "Initial summary"
    );

    drop(state.update(ReviewAction::Discussion(Action::Summary(
        text_editor::Action::SelectAll,
    ))));
    assert!(
        outputs(state.update(ReviewAction::Discussion(Action::Summary(
            text_editor::Action::Edit(text_editor::Edit::Delete),
        ))))
        .await
        .is_empty()
    );
    assert!(!state.discussion.has_draft());
    assert!(state.drafts_dirty);
    assert!(state.drafts_need_save());

    drop(state.update_inner(cached));
    assert!(state.range.is_some());
    assert!(
        state.discussion.summary.text().is_empty(),
        "cached snapshot must not resurrect a parked summary cleared while loading"
    );
    assert!(state.drafts_dirty);

    let receipts = outputs(state.persist_cache()).await;
    assert_eq!(receipts.len(), 1);
    for receipt in receipts {
        assert!(matches!(
            &receipt,
            ReviewAction::CacheSaved {
                result: Ok(true),
                ..
            }
        ));
        drop(state.update(receipt));
    }
    assert!(!state.drafts_need_save());
    assert!(!state.waits_for_draft());
    assert!(state.restart_blocker().is_none());
    assert!(store.load(&key).unwrap().unwrap().drafts.is_none());
}

/// What is typed before the pull request loaded is the signed-in account's,
/// unless it goes on from a text kept from another: then all of it is that
/// one's.
#[test]
fn early_text_belongs_to_whoever_wrote_what_it_goes_on_from() {
    for (kept, whose, text) in [
        (None, "next", " Tests too"),
        (Some("Reads well."), "first", "Reads well. Tests too"),
    ] {
        let mut state = ready_unselected();
        if let Some(kept) = kept {
            sign_in(&mut state, "first");
            write_comment(&mut state, kept);
        }
        state.load = LoadState::Loading;
        write_comment(&mut state, " Tests too");
        state.load = LoadState::Ready;
        sign_in(&mut state, "next");
        state.keep_early_text();
        assert_eq!(state.discussion.comment.text().trim_end(), text);
        assert_eq!(state.discussion.comment_by.as_deref(), Some(whose));
    }
}

/// The editors of the review popover stand on it, not on the pane it covers.
#[test]
fn the_review_popovers_editors_fade_into_it() {
    use crate::ui_controls::accessibility_probe::assert_editors_fade_into_their_surface;

    let mut state = ready();
    drop(state.update_discussion(Action::Begin(anchor())));
    let lines = "a line\n".repeat(40);
    write_draft(&mut state, &lines);
    drop(state.update_discussion(Action::ToggleReview));
    state.discussion.summary = text_editor::Content::with_text(&lines);
    let faded = assert_editors_fade_into_their_surface(
        || {
            widget::container(state.review_popup_for_test())
                .class(design::elevated())
                .into()
        },
        iced::Size::new(700, 1000),
    );
    assert_eq!(faded, ["Review summary", "Review comment"]);
}
