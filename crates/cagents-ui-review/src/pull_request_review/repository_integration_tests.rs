//! Integration tests exercising `pull_request_review::State` alongside
//! `cagents_ui_kit::repository_widget::RepositoryRuntime`.

use super::*;
use crate::model::CardId;
use crate::repository_widget::{
    RepositoryAction, RepositoryRuntime, ReviewLineFence,
    test_support::{
        current_identity, diff_runtime, diff_text_visible, has_review_line_anchor,
        read_committed_diff, review_annotation_slots, review_line_action, review_view_labels,
        set_document_dirty, set_unspaced_diff, show_empty_added_diff,
    },
};
use cosmic::iced;

fn fixture_oid(digit: u8) -> Oid {
    Oid::parse(std::iter::repeat_n((b'0' + digit) as char, 40).collect::<String>()).unwrap()
}

/// Only the new side of what changed since a file was viewed is the pull
/// request's, so only its lines take a comment, and Git is asked for it as a
/// comparison every device's cagents knows.
#[test]
fn a_comparison_since_viewed_takes_comments_on_new_lines_only() {
    let card = CardId::new();
    let (mut runtime, _) = diff_runtime(card);
    let (mut review, _) = test_support::state();
    drop(review.update(Action::Open(test_support::target(1))));
    let loaded = test_support::loaded(
        vec![test_support::entry("a.rs", ChangeKind::Modified)],
        vec![],
    );
    let range = loaded.range.clone();
    test_support::finish_load(&mut review, loaded);
    let since = |head: &Oid| DiffBasis::PullRequestSince {
        number: range.number,
        head: head.clone(),
        viewed: fixture_oid(2),
    };
    let model = cagents_ui_kit::diff_view::build_diff("old\n", "new\n");
    let offers = |runtime: &mut RepositoryRuntime, basis: DiffBasis| {
        drop(runtime.update(RepositoryAction::OpenCommittedFile {
            card,
            path: RepoPath::parse("a.rs").unwrap(),
            old_path: None,
            basis,
        }));
        assert!(runtime.reviews_pull_request());
        [(Some(1), None), (None, Some(1))].map(|(old, new)| {
            review_line_action(card, runtime, &review, "a.rs", &model, old, new).is_some()
        })
    };
    assert_eq!(offers(&mut runtime, since(&range.head)), [false, true]);
    assert_eq!(offers(&mut runtime, range.basis()), [true, true]);
    assert_eq!(
        offers(&mut runtime, since(&fixture_oid(3))),
        [false, false],
        "an earlier version's lines aren't the pull request's any more"
    );
    let since_viewed = since(&range.head);
    read_committed_diff(&mut runtime, card, "a.rs", &since_viewed, "old\n", "new\n");
    assert_eq!(
        offers(&mut runtime, range.basis()),
        [false, false],
        "the rows are still those of the comparison before"
    );
    read_committed_diff(&mut runtime, card, "a.rs", &range.basis(), "old\n", "new\n");
    assert_eq!(offers(&mut runtime, range.basis()), [true, true]);

    // So a comment being written on one stands above an earlier version.
    drop(review.update(Action::SelectFile(RepoPath::parse("a.rs").unwrap())));
    let begin = review.review_action(discussion_ui::Action::Begin(discussion::Anchor {
        path: "a.rs".into(),
        side: crate::github::ReviewDiffSide::Right,
        start_line: 1,
        line: 1,
    }));
    drop(review.update(begin));
    for (basis, above) in [(range.basis(), false), (since(&fixture_oid(3)), true)] {
        drop(runtime.update(RepositoryAction::OpenCommittedFile {
            card,
            path: RepoPath::parse("a.rs").unwrap(),
            old_path: None,
            basis,
        }));
        let (has_annotation, has_leading) =
            review_annotation_slots(card, &runtime, &review, "a.rs", &model, None, Some(1));
        assert_eq!(has_annotation, !above);
        assert_eq!(has_leading, above);
    }

    let request = cagents_ui_kit::diff_view::diff_request(
        Path::new("/repo"),
        Path::new("a.rs"),
        &since(&range.head),
        None,
    )
    .unwrap();
    assert_eq!(
        request.basis,
        DiffBasis::CommitToParent {
            oid: range.head.clone(),
            parent: Some(fixture_oid(2)),
        }
    );
}

#[test]
fn review_line_anchor_clears_after_cancel_post_and_refusal() {
    use crate::github::ReviewDiffSide::Right;
    use cosmic::iced::futures::StreamExt;
    use discussion::{Anchor, Outcome};

    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let card = CardId::new();
    let (mut runtime, _) = diff_runtime(card);
    let mut review = discussion_ui::test_support::ready();
    let path = RepoPath::parse("file.rs").unwrap();
    let _ = review.apply_action(card, Action::SelectFile(path), &mut runtime);
    assert_eq!(runtime.selected_path(), Some(Path::new("file.rs")));

    let dispatch_line = |runtime: &mut RepositoryRuntime,
                         review: &mut State,
                         start_line: u64,
                         line: u64,
                         extend: bool|
     -> Anchor {
        let identity = current_identity(runtime, card, PathBuf::from("file.rs"));
        let basis = runtime.selected_diff_basis().clone();
        let fence = ReviewLineFence {
            generation: review.selection_generation(),
            authority_revision: review.authority_revision,
        };
        let task = runtime.update(RepositoryAction::ReviewLine {
            identity,
            basis,
            extend,
            fence,
            anchor: Anchor {
                path: "file.rs".into(),
                side: Right,
                start_line,
                line,
            },
        });
        let mut stream = iced::runtime::task::into_stream(task).unwrap();
        let output = rt.block_on(stream.next()).unwrap();
        let iced::runtime::Action::Output(RepositoryAction::BeginReviewLine {
            fence, anchor, ..
        }) = output
        else {
            panic!("review action");
        };
        let emitted = anchor.clone();
        let _ = review.apply_action(card, Action::begin_line_comment(fence, anchor), runtime);
        emitted
    };

    // 1. Cancel clears the anchor so a later Shift-click starts a single-line comment.
    let anchor = dispatch_line(&mut runtime, &mut review, 10, 10, false);
    assert_eq!((anchor.start_line, anchor.line), (10, 10));
    assert_eq!(
        review
            .line_composer_anchor()
            .map(|anchor| (anchor.start_line, anchor.line)),
        Some((10, 10))
    );

    let cancel = review.review_action(discussion_ui::Action::Cancel);
    let _ = review.apply_action(card, cancel, &mut runtime);
    assert!(review.line_composer_anchor().is_none());
    assert!(!has_review_line_anchor(&runtime));

    let anchor = dispatch_line(&mut runtime, &mut review, 50, 50, true);
    assert_eq!((anchor.start_line, anchor.line), (50, 50));
    assert_eq!(
        review
            .line_composer_anchor()
            .map(|anchor| (anchor.start_line, anchor.line)),
        Some((50, 50))
    );

    // 2. Posting the comment clears the anchor too.
    let typed = review.review_action(discussion_ui::Action::Composer(
        iced::widget::text_editor::Action::Edit(iced::widget::text_editor::Edit::Insert('x')),
    ));
    let _ = review.apply_action(card, typed, &mut runtime);
    let save = review.review_action(discussion_ui::Action::SaveNow);
    let _ = review.apply_action(card, save, &mut runtime);
    let finished = Action::Discussion(discussion_ui::Action::Finished {
        generation: review.selection_generation(),
        outcome: Outcome::Applied,
    });
    let _ = review.apply_action(card, finished, &mut runtime);
    assert!(review.line_composer_anchor().is_none());
    assert!(!has_review_line_anchor(&runtime));

    let anchor = dispatch_line(&mut runtime, &mut review, 60, 60, true);
    assert_eq!((anchor.start_line, anchor.line), (60, 60));

    // 3. A refused Begin (while another composer is open) must not leave a stale anchor.
    let cancel = review.review_action(discussion_ui::Action::Cancel);
    let _ = review.apply_action(card, cancel, &mut runtime);
    let file_comment = review.review_action(discussion_ui::Action::BeginFile("file.rs".into()));
    let _ = review.apply_action(card, file_comment, &mut runtime);
    // Unwritten, it would make way.
    let typed = review.review_action(discussion_ui::Action::Composer(
        iced::widget::text_editor::Action::Edit(iced::widget::text_editor::Edit::Insert('x')),
    ));
    let _ = review.apply_action(card, typed, &mut runtime);
    assert!(review.line_composer_anchor().is_none());

    let refused = dispatch_line(&mut runtime, &mut review, 10, 10, false);
    assert_eq!((refused.start_line, refused.line), (10, 10));
    assert!(review.line_composer_anchor().is_none());
    assert!(!has_review_line_anchor(&runtime));

    let cancel = review.review_action(discussion_ui::Action::Cancel);
    let _ = review.apply_action(card, cancel, &mut runtime);
    let anchor = dispatch_line(&mut runtime, &mut review, 50, 50, true);
    assert_eq!((anchor.start_line, anchor.line), (50, 50));
}

#[test]
fn gutter_shift_click_extends_multiline_upward_without_truncation() {
    use crate::github::ReviewDiffSide::Right;
    use cosmic::iced::futures::StreamExt;
    use discussion::Anchor;

    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let card = CardId::new();
    let (mut runtime, _) = diff_runtime(card);
    let mut review = discussion_ui::test_support::ready();
    let path = RepoPath::parse("file.rs").unwrap();
    let _ = review.apply_action(card, Action::SelectFile(path), &mut runtime);

    let dispatch_line = |runtime: &mut RepositoryRuntime,
                         review: &mut State,
                         start_line: u64,
                         line: u64,
                         extend: bool|
     -> (u64, u64) {
        let identity = current_identity(runtime, card, PathBuf::from("file.rs"));
        let basis = runtime.selected_diff_basis().clone();
        let fence = ReviewLineFence {
            generation: review.selection_generation(),
            authority_revision: review.authority_revision,
        };
        let task = runtime.update(RepositoryAction::ReviewLine {
            identity,
            basis,
            extend,
            fence,
            anchor: Anchor {
                path: "file.rs".into(),
                side: Right,
                start_line,
                line,
            },
        });
        let mut stream = iced::runtime::task::into_stream(task).unwrap();
        let output = rt.block_on(stream.next()).unwrap();
        let iced::runtime::Action::Output(RepositoryAction::BeginReviewLine {
            fence, anchor, ..
        }) = output
        else {
            panic!("review action");
        };
        let emitted = (anchor.start_line, anchor.line);
        let _ = review.apply_action(card, Action::begin_line_comment(fence, anchor), runtime);
        emitted
    };

    // Multi-line comment 10..=15 (e.g. "Comment on selected lines"):
    // Shift-clicking upward on line 7 must extend to 7..=15 without dropping 11..=15.
    assert_eq!(
        dispatch_line(&mut runtime, &mut review, 10, 15, false),
        (10, 15)
    );
    assert_eq!(
        dispatch_line(&mut runtime, &mut review, 7, 7, true),
        (7, 15)
    );
    assert_eq!(
        dispatch_line(&mut runtime, &mut review, 4, 4, true),
        (4, 15)
    );
    assert_eq!(
        dispatch_line(&mut runtime, &mut review, 20, 20, true),
        (10, 20)
    );
    assert_eq!(
        dispatch_line(&mut runtime, &mut review, 12, 12, true),
        (10, 12)
    );

    // Normal single-line flow: Shift-click down (10 -> 15), back inside (10 -> 12),
    // and backtrack upward around the original click origin (7 -> 10).
    let cancel = review.review_action(discussion_ui::Action::Cancel);
    let _ = review.apply_action(card, cancel, &mut runtime);
    assert_eq!(
        dispatch_line(&mut runtime, &mut review, 10, 10, false),
        (10, 10)
    );
    assert_eq!(
        dispatch_line(&mut runtime, &mut review, 15, 15, true),
        (10, 15)
    );
    assert_eq!(
        dispatch_line(&mut runtime, &mut review, 12, 12, true),
        (10, 12)
    );
    assert_eq!(
        dispatch_line(&mut runtime, &mut review, 7, 7, true),
        (7, 10)
    );
}

#[tokio::test]
async fn cached_offline_gutter_waits_for_verified_review_authority() {
    use cosmic::iced::futures::StreamExt;

    async fn dispatch_gutter(
        runtime: &mut RepositoryRuntime,
        review: &mut State,
        action: RepositoryAction,
    ) {
        let mut stream = iced::runtime::task::into_stream(runtime.update(action)).unwrap();
        let mut delivered = 0;
        while let Some(action) = stream.next().await {
            if let iced::runtime::Action::Output(RepositoryAction::BeginReviewLine {
                fence,
                anchor,
                ..
            }) = action
            {
                drop(review.update(Action::begin_line_comment(fence, anchor)));
                delivered += 1;
            }
        }
        assert_eq!(
            delivered, 1,
            "the selected gutter action reaches the review"
        );
    }

    let directory = tempfile::tempdir().unwrap();
    let store = Arc::new(cache::JsonStore::new(directory.path().join("review.json")));
    cache::Store::save(
        store.as_ref(),
        &cache::fixture(),
        &cache::WriteOrder::capture().unwrap(),
    )
    .unwrap();
    let (review, _) = test_support::state();
    let mut review = review.with_cache(Some(store));
    let open = review.update(Action::Open(test_support::target(1)));
    let mut stream = iced::runtime::task::into_stream(open).unwrap();
    let Some(iced::runtime::Action::Output(cached @ Action::Cached { .. })) = stream.next().await
    else {
        panic!("opening the review reads its real cached snapshot");
    };
    assert!(stream.next().await.is_none());
    drop(review.update(cached));
    drop(review.update(Action::Loaded {
        generation: review.selection_generation(),
        load: 1,
        result: Err("Offline".into()),
    }));
    assert_eq!(review.load_state(), &LoadState::Ready);

    let card = CardId::new();
    let (mut runtime, _) = diff_runtime(card);
    let effects = review.take_effects();
    let [
        Effect::SelectionChanged(Some(1)),
        Effect::OpenFile {
            path,
            old_path,
            basis,
        },
    ] = effects.as_slice()
    else {
        panic!("the cached selection opens its pull request diff: {effects:?}");
    };
    drop(runtime.update(RepositoryAction::OpenCommittedFile {
        card,
        path: path.clone(),
        old_path: old_path.clone(),
        basis: basis.clone(),
    }));
    read_committed_diff(
        &mut runtime,
        card,
        path.as_path().to_str().unwrap(),
        basis,
        "old\n",
        "new\n",
    );
    assert_eq!(runtime.selected_path(), Some(path.as_path()));
    assert_eq!(runtime.selected_diff_basis(), basis);
    assert_eq!(review.selected(), Some(path));
    let path = path.as_path().to_str().unwrap();
    let model = cagents_ui_kit::diff_view::build_diff("old\n", "new\n");
    let action = review_line_action(card, &runtime, &review, path, &model, None, Some(1));
    // Dispatch before asserting availability so the unfixed path reaches its panic.
    if let Some(action) = action.clone() {
        dispatch_gutter(&mut runtime, &mut review, action).await;
    }
    assert!(
        action.is_none(),
        "cached review gutters offer no comment action"
    );
    assert!(!review.has_annotation(path, None, Some(1), false));

    test_support::finish_load(
        &mut review,
        test_support::loaded(
            vec![test_support::entry(path, ChangeKind::Modified)],
            vec![],
        ),
    );
    let action = review_line_action(card, &runtime, &review, path, &model, None, Some(1))
        .expect("verified review authority restores gutter comments");
    dispatch_gutter(&mut runtime, &mut review, action).await;
    assert!(review.has_annotation(path, None, Some(1), false));

    // The line stays on screen for its draft when its change is hidden.
    // The review says where its discussions are as it opens files.
    drop(review.apply_repository_effects(card, &mut runtime));
    assert_eq!(runtime.selected_path(), Some(Path::new(path)));
    set_unspaced_diff(&mut runtime, "old\n", "  old\n");
    assert!(diff_text_visible(&runtime));
}

/// A review can't open its file over edits that aren't saved, and says so when
/// it is asked to.
#[test]
fn a_review_says_why_its_file_does_not_open_over_unsaved_edits() {
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "notes.md", "# Notes\n");
    set_document_dirty(&mut runtime, true);
    let mut review = discussion_ui::test_support::ready();
    let path = RepoPath::parse("file.rs").unwrap();
    let _ = review.apply_action(card, Action::SelectFile(path.clone()), &mut runtime);
    assert_eq!(runtime.selected_path(), Some(Path::new("notes.md")));
    let said = test_support::notice_text(&review).map(str::to_owned);
    assert!(said.unwrap().contains("Save or discard"));
    assert!(!review.take_effects().iter().any(|effect| matches!(
        effect,
        Effect::OpenFile { .. }
            | Effect::RevealFileDiscussion
            | Effect::RevealLineDiscussion { .. }
    )));

    set_document_dirty(&mut runtime, false);
    let _ = review.apply_action(card, Action::SelectFile(path), &mut runtime);
    assert_eq!(runtime.selected_path(), Some(Path::new("file.rs")));
    assert_eq!(test_support::notice_text(&review), None);
}

/// Writing about an empty file in a pull request doesn't hide what became of
/// it.
#[test]
fn an_empty_file_under_discussion_still_says_it_was_added() {
    use discussion_ui::Action as Discuss;
    let card = CardId::new();
    let (mut runtime, _) = diff_runtime(card);
    let (mut review, _) = test_support::state();
    drop(review.update(Action::Open(test_support::target(1))));
    let loaded = test_support::loaded(vec![test_support::entry("a.rs", ChangeKind::Added)], vec![]);
    let basis = loaded.range.basis();
    test_support::finish_load(&mut review, loaded);
    let path = RepoPath::parse("a.rs").unwrap();
    drop(review.update(Action::SelectFile(path.clone())));
    drop(runtime.update(RepositoryAction::OpenCommittedFile {
        card,
        path,
        old_path: None,
        basis,
    }));
    show_empty_added_diff(&mut runtime);
    let says_added = |review: &State| {
        review_view_labels(card, &runtime, Some(review))
            .iter()
            .any(|label| label == "Empty file added")
    };
    assert!(says_added(&review));
    let begin = review.review_action(Discuss::BeginFile("a.rs".into()));
    drop(review.update(begin));
    assert!(review.has_leading_annotation("a.rs", [0; 2]));
    assert!(says_added(&review));
}
