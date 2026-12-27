//! Comments written on the Files changed tab while the agent goes on
//! committing.

use super::*;
use crate::{
    candidates_ui::tests::candidate,
    repository::{ChangeKind, DiffContent, DiffEntry, DiffSide, RepoPath},
};

/// What the branch changes as of the commit `head` repeats.
fn compared(head: &str, files: &[&str]) -> Arc<git::Comparison> {
    Arc::new(git::Comparison {
        head: head.repeat(40),
        merge_base: Some("0".repeat(40)),
        base_ref: "main".into(),
        directory: "/src/acme/.git".into(),
        worktree: "/src/acme-1".into(),
        uncommitted: Vec::new(),
        files: files
            .iter()
            .map(|path| DiffEntry {
                path: RepoPath::parse(*path).unwrap(),
                old_path: None,
                kind: ChangeKind::Added,
                added_lines: Some(3),
                removed_lines: Some(0),
            })
            .collect(),
        omitted: 0,
        gaps: Vec::new(),
    })
}

/// Answers a read of the changes, then the render of its three-line files.
fn show(page: &mut Page, comparison: Arc<git::Comparison>) {
    for effect in page.update(Action::Compared(Ok(comparison)), true) {
        let Effect::Render {
            comparison,
            files,
            theme,
            ticket,
        } = effect
        else {
            continue;
        };
        let rendered = files
            .into_iter()
            .map(|file| {
                let text = "one\ntwo\nthree\n".to_owned();
                let diff = RenderedDiff::from_content(
                    DiffContent::Comparison {
                        old: DiffSide::Absent,
                        new: DiffSide::Text {
                            bytes: text.len() as u64,
                            text,
                            executable: false,
                        },
                        old_label: "main".into(),
                        new_label: "topic".into(),
                    },
                    comparison.files[file].path.as_path(),
                    theme,
                    cosmic::iced::Font::MONOSPACE,
                    &crate::process::CancellationToken::new(),
                );
                (file, Arc::new(diff))
            })
            .collect();
        page.update(Action::Rendered(ticket, rendered), true);
    }
}

/// A page on its Files changed tab, showing `files` as of commit `a`.
fn page_showing(files: &[&str]) -> Page {
    let candidate = candidate(1, "Fix", 100);
    let mut page = Page::new(candidate.id, Some(candidate), Vec::new());
    assert!(reads_changes(
        &page.update(Action::Tab(PageTab::Files), true)
    ));
    show(&mut page, compared("a", files));
    page
}

fn reads_changes(effects: &[Effect]) -> bool {
    effects
        .iter()
        .any(|effect| matches!(effect, Effect::Compare(_)))
}

fn write(page: &mut Page, text: &str) {
    page.update(
        Action::Draft(text_editor::Action::Edit(text_editor::Edit::Paste(
            Arc::new(text.to_owned()),
        ))),
        true,
    );
}

/// The file and line the editor is listed beneath, if it is on one.
fn editor_beneath(page: &Page) -> Option<(PathBuf, u32)> {
    let editor = page.lines.iter().position(|line| *line == Line::Editor)?;
    let Line::Row { file, row } = page.lines[editor.checked_sub(1)?] else {
        return None;
    };
    let RenderedDiff::Text { model, .. } = page.diffs[&file].as_ref() else {
        return None;
    };
    let path = &page.comparison.ready()?.files[file].path;
    Some((
        path.as_path().to_path_buf(),
        model.inline_rows[row].new_line?,
    ))
}

fn drafts(page: &Page) -> Vec<(&str, u32, &str)> {
    page.drafts
        .iter()
        .map(|draft| {
            (
                draft.file.to_str().unwrap(),
                draft.line,
                draft.text.as_str(),
            )
        })
        .collect()
}

/// Answers a read of the page the daemon had something new for, and says what
/// the page then reads.
fn reread(page: &mut Page, events: Vec<Event>) -> Vec<Effect> {
    let effects = page.refresh();
    let [Effect::Show { ticket, .. }] = effects[..] else {
        panic!("{effects:?}");
    };
    let shown = Shown {
        candidate: candidate(1, "Fix", 100),
        timeline: TimelinePage {
            events,
            earlier: None,
            through_ms: None,
        },
        sessions: Vec::new(),
        revision: None,
    };
    page.update(Action::Shown(ticket, Ok(Some(Box::new(shown)))), true)
}

/// The tips of a branch at the commit `head` repeats, as [`compared`] has it.
fn tips(head: &str) -> git::Tips {
    git::Tips {
        head: head.repeat(40),
        merge_base: Some("0".repeat(40)),
    }
}

/// The daemon has something new, and the branch is at the commit `head`
/// repeats.
fn moved_to(page: &mut Page, head: &str) -> Vec<Effect> {
    let effects = reread(page, Vec::new());
    assert!(matches!(effects[..], [Effect::Tips(_)]), "{effects:?}");
    page.update(Action::Tips(Ok(tips(head))), true)
}

#[test]
fn a_comment_being_written_stays_on_its_line_while_the_agent_commits() {
    let mut page = page_showing(&["src/lib.rs"]);
    page.update(Action::Comment(0, 2), true);
    write(&mut page, "Rename this");
    // The agent commits a file listed before this one. A read of the changes
    // waits for the comment, and so does one already under way.
    assert!(!reads_changes(&moved_to(&mut page, "b")));
    show(&mut page, compared("b", &["README.md", "src/lib.rs"]));
    assert_eq!(editor_beneath(&page), Some(("src/lib.rs".into(), 2)));
    assert!(page.changes_wait());

    let effects = page.update(Action::SaveDraft, true);
    assert_eq!(drafts(&page), [("src/lib.rs", 2, "Rename this")]);
    assert_eq!(
        page.drafts[0].commit,
        "a".repeat(40),
        "the comment is about the commit it was written on"
    );
    assert!(
        reads_changes(&effects),
        "the newer changes show now: {effects:?}"
    );
    show(&mut page, compared("b", &["README.md", "src/lib.rs"]));
    assert_eq!(page.comparison.ready().unwrap().files.len(), 2);
}

/// Two reads at once could answer in either order, and the older one last.
#[test]
fn the_changes_are_read_again_only_once_the_last_read_answers() {
    let mut page = page_showing(&["src/lib.rs"]);
    assert!(reads_changes(&moved_to(&mut page, "b")));
    // The agent commits again during that read.
    let effects = reread(&mut page, Vec::new());
    assert!(effects.is_empty(), "{effects:?}");
    let effects = page.update(Action::Compared(Ok(compared("b", &["src/lib.rs"]))), true);
    assert!(
        effects
            .iter()
            .any(|effect| matches!(effect, Effect::Tips(_))),
        "{effects:?}"
    );
    assert!(reads_changes(
        &page.update(Action::Tips(Ok(tips("c"))), true)
    ));
    let effects = page.update(Action::Compared(Ok(compared("c", &["src/lib.rs"]))), true);
    assert!(!reads_changes(&effects), "{effects:?}");
    assert_eq!(page.comparison.ready().unwrap().head, "c".repeat(40));
}

/// Setting a branch back to an older commit, or forward again, adds nothing to
/// the timeline.
#[test]
fn a_branch_set_back_to_an_older_commit_is_read_again() {
    let mut page = page_showing(&["src/lib.rs", "src/main.rs"]);
    page.update(Action::Tab(PageTab::Commits), true);
    page.update(
        Action::Commits(Ok(git::Log {
            tips: tips("a"),
            commits: Vec::new(),
        })),
        true,
    );
    page.update(Action::Tab(PageTab::Files), true);

    assert!(reads_changes(&moved_to(&mut page, "b")));
    show(&mut page, compared("b", &["src/lib.rs"]));
    assert_eq!(page.comparison.ready().unwrap().files.len(), 1);
    // The commits are out of date too, and are read once they are shown.
    let effects = page.update(Action::Tab(PageTab::Commits), true);
    assert!(matches!(effects[..], [Effect::Commits(_)]), "{effects:?}");
}

/// The daemon's candidates change whenever any of them does, and most of that
/// is no concern of this page's.
#[test]
fn another_candidates_change_leaves_the_changes_shown_and_the_comment_alone() {
    let mut page = page_showing(&["src/lib.rs"]);
    let shown = page.comparison.ready().unwrap().clone();
    let effects = moved_to(&mut page, "a");
    assert!(effects.is_empty(), "{effects:?}");

    page.update(Action::Comment(0, 2), true);
    write(&mut page, "Rename this");
    moved_to(&mut page, "a");
    assert!(!page.changes_wait());
    // Nor does a commit this page had read before the daemon recorded it.
    let commit = Event {
        sequence: 5,
        at_ms: 200,
        kind: EventKind::Commit {
            oid: "a".repeat(40),
        },
    };
    let effects = reread(&mut page, vec![commit]);
    assert!(!page.changes_wait(), "{effects:?}");
    page.update(Action::Tips(Ok(tips("a"))), true);
    assert!(!page.changes_wait());
    // A branch that moved and came back while the comment was written has
    // nothing newer either.
    moved_to(&mut page, "b");
    assert!(page.changes_wait());
    moved_to(&mut page, "a");
    assert!(!page.changes_wait());

    let effects = page.update(Action::SaveDraft, true);
    assert!(effects.is_empty(), "{effects:?}");
    // The same changes read again are kept, with their diffs.
    let effects = page.update(Action::Compared(Ok(compared("a", &["src/lib.rs"]))), true);
    assert!(effects.is_empty(), "{effects:?}");
    assert!(Arc::ptr_eq(page.comparison.ready().unwrap(), &shown));
    assert_eq!(page.diffs.len(), 1);
}

/// Git failing to say where the branch is costs neither what is shown nor the
/// news that it may have moved.
#[test]
fn tips_that_could_not_be_read_are_read_again() {
    let mut page = page_showing(&["src/lib.rs"]);
    let effects = reread(&mut page, Vec::new());
    assert!(matches!(effects[..], [Effect::Tips(_)]), "{effects:?}");
    let effects = page.update(Action::Tips(Err("Git was stopped".into())), true);
    assert!(effects.is_empty(), "{effects:?}");
    assert!(page.comparison.ready().is_some());
    assert!(page.load_tab(true, false).is_empty(), "not at once");
    page.age(crate::live_read::retry_wait(1));
    assert!(matches!(page.load_tab(true, false)[..], [Effect::Tips(_)]));
}

#[test]
fn closing_a_comment_without_saving_shows_the_changes_that_waited() {
    for close in [Action::CancelDraft, Action::Dismiss(widget::Id::unique())] {
        let mut page = page_showing(&["src/lib.rs"]);
        page.update(Action::Comment(0, 2), true);
        moved_to(&mut page, "b");
        assert!(reads_changes(&page.update(close, true)));
        assert!(page.drafts.is_empty());
    }
}

#[test]
fn a_comment_on_a_line_no_longer_shown_can_still_be_edited() {
    let mut page = page_showing(&["src/lib.rs"]);
    page.update(Action::Comment(0, 2), true);
    write(&mut page, "Rename this");
    page.update(Action::SaveDraft, true);
    // The agent then drops the file from the branch.
    show(&mut page, compared("b", &["README.md"]));
    assert_eq!(page.lines.last(), Some(&Line::Draft(0)));
    page.update(Action::EditDraft(0), true);
    assert_eq!(
        page.lines.last(),
        Some(&Line::Editor),
        "the editor takes the comment's place"
    );
    assert!(!page.lines.contains(&Line::Draft(0)));
    write(&mut page, "Please: ");
    page.update(Action::SaveDraft, true);
    assert_eq!(drafts(&page), [("src/lib.rs", 2, "Please: Rename this")]);
    assert_eq!(page.drafts[0].commit, "a".repeat(40));
}

#[test]
fn unsent_comments_are_shown_where_they_were_written() {
    let mut page = page_showing(&["src/lib.rs"]);
    page.update(Action::Comment(0, 2), true);
    write(&mut page, "Rename this");
    let focused = |page: &mut Page| {
        page.update(Action::Tab(PageTab::Conversation), true);
        let effects = page.update(Action::FocusUnsent, true);
        effects.into_iter().find_map(|effect| match effect {
            Effect::Focus(id) => Some(id),
            _ => None,
        })
    };
    assert_eq!(focused(&mut page), Some(widget::Id::new(DRAFT_ID)));
    assert_eq!(page.tab, PageTab::Files);
    page.update(Action::SaveDraft, true);
    assert_eq!(focused(&mut page), Some(widget::Id::new(BACK_ID)));
    assert_eq!(page.tab, PageTab::Files);
}

/// Escape closes the comment being written without losing what it says; only
/// Cancel drops it.
#[test]
fn escape_keeps_the_comment_being_written() {
    for escape in [Action::CloseDraft, Action::Dismiss(widget::Id::unique())] {
        let mut page = page_showing(&["src/lib.rs"]);
        page.update(Action::Comment(0, 2), true);
        write(&mut page, "Rename this");
        page.update(escape.clone(), true);
        assert!(page.editing.is_none());
        assert_eq!(drafts(&page), [("src/lib.rs", 2, "Rename this")]);

        // Emptied and then left, the comment saved before stays.
        page.update(Action::EditDraft(0), true);
        page.update(Action::Draft(text_editor::Action::SelectAll), true);
        page.update(
            Action::Draft(text_editor::Action::Edit(text_editor::Edit::Delete)),
            true,
        );
        page.update(escape, true);
        assert_eq!(drafts(&page), [("src/lib.rs", 2, "Rename this")]);

        page.update(Action::Comment(0, 3), true);
        write(&mut page, "Never mind");
        page.update(Action::CancelDraft, true);
        assert_eq!(drafts(&page), [("src/lib.rs", 2, "Rename this")]);
    }
}

/// Removing every comment of a review that failed leaves nothing unsent.
#[test]
fn a_failed_review_goes_with_its_last_comment() {
    let mut page = page_showing(&["src/lib.rs"]);
    for line in [1, 2] {
        page.update(Action::Comment(0, line), true);
        write(&mut page, "Rename this");
    }
    page.update(Action::SaveDraft, true);
    page.update(Action::SendReview, true);
    let id = page.sending().expect("the review is on its way").id;
    page.update(Action::Sent(id, Err("the author stopped".into())), true);
    page.update(Action::RemoveDraft(0), true);
    assert!(page.failed.is_some());
    // Clearing the text of the last one removes it too.
    page.update(Action::EditDraft(0), true);
    page.update(Action::Draft(text_editor::Action::SelectAll), true);
    page.update(
        Action::Draft(text_editor::Action::Edit(text_editor::Edit::Delete)),
        true,
    );
    page.update(Action::SaveDraft, true);
    assert!(page.unsent().is_none());
}

/// Pending comments can be sent, changed or removed whatever became of the
/// changes they are on.
#[test]
fn comments_still_list_when_there_are_no_changes_to_show() {
    for changes in [Ok(compared("b", &[])), Err("the branch is gone".to_owned())] {
        let mut page = page_showing(&["src/lib.rs"]);
        page.update(Action::Comment(0, 2), true);
        write(&mut page, "Rename this");
        page.update(Action::SaveDraft, true);
        page.update(Action::Compared(changes), true);
        assert_eq!(page.lines, [Line::Draft(0)]);
        page.update(Action::EditDraft(0), true);
        assert_eq!(page.lines, [Line::Editor]);
        page.update(Action::SaveDraft, true);
        assert_eq!(drafts(&page), [("src/lib.rs", 2, "Rename this")]);
        page.update(Action::RemoveDraft(0), true);
        assert!(page.lines.is_empty());
        assert!(page.unsent().is_none());
    }
}

#[test]
fn a_collapsed_file_stays_collapsed_when_another_is_listed_before_it() {
    let mut page = page_showing(&["src/lib.rs", "src/main.rs"]);
    page.update(Action::ToggleFile(0), true);
    show(
        &mut page,
        compared("b", &["README.md", "src/lib.rs", "src/main.rs"]),
    );
    assert_eq!(page.collapsed, HashSet::from([1]));
}

#[test]
fn turning_to_another_line_keeps_the_comment_being_written() {
    let mut page = page_showing(&["src/lib.rs"]);
    page.update(Action::Comment(0, 1), true);
    write(&mut page, "Rename this");
    // The same line's button goes on with it.
    page.update(Action::Comment(0, 1), true);
    page.update(Action::Comment(0, 3), true);
    assert_eq!(drafts(&page), [("src/lib.rs", 1, "Rename this")]);
    assert_eq!(editor_beneath(&page), Some(("src/lib.rs".into(), 3)));

    // An empty comment leaves nothing behind, and so does a draft cleared
    // of its text. The draft asked for is the one that opens.
    page.update(Action::Comment(0, 2), true);
    write(&mut page, "Split this");
    page.update(Action::EditDraft(0), true);
    assert_eq!(
        drafts(&page),
        [
            ("src/lib.rs", 1, "Rename this"),
            ("src/lib.rs", 2, "Split this")
        ]
    );
    page.update(Action::Draft(text_editor::Action::SelectAll), true);
    page.update(
        Action::Draft(text_editor::Action::Edit(text_editor::Edit::Delete)),
        true,
    );
    page.update(Action::EditDraft(1), true);
    assert_eq!(drafts(&page), [("src/lib.rs", 2, "Split this")]);
    assert_eq!(editor_beneath(&page), Some(("src/lib.rs".into(), 2)));
    write(&mut page, "Please: ");
    page.update(Action::SaveDraft, true);
    assert_eq!(drafts(&page), [("src/lib.rs", 2, "Please: Split this")]);
}

#[test]
fn trying_earlier_events_again_takes_back_that_they_could_not_be_read() {
    let mut page = page_showing(&[]);
    page.earlier = Some(7);
    page.update(Action::Earlier, true);
    page.update(
        Action::EarlierRead(Err("the database is locked".into())),
        true,
    );
    assert!(page.notice.is_some());
    let effects = page.update(Action::Earlier, true);
    assert!(
        matches!(effects[..], [Effect::Earlier { before: 7, .. }]),
        "{effects:?}"
    );
    assert!(page.notice.is_none());
}

/// The turn is in the session that filed the candidate, or in the one its
/// agent went on in once that ended.
#[test]
fn filed_by_opens_the_session_the_author_is_in_now() {
    let candidate = candidate(1, "Fix", 100);
    let filed_by = candidate.author.clone().unwrap();
    let session = |id| Session {
        id,
        lineage: filed_by.session,
        title: None,
        provider: None,
        state: crate::agent::ActivityState::Idle,
        worktree: None,
        channel: None,
    };
    let later = TerminalId::from_uuid(Uuid::from_u128(9));
    for (sessions, opens) in [
        (vec![], filed_by.session),
        (vec![session(later)], later),
        (
            vec![session(later), session(filed_by.session)],
            filed_by.session,
        ),
    ] {
        let mut page = Page::new(candidate.id, Some(candidate.clone()), sessions);
        let effects = page.update(Action::OpenCreatingTurn, true);
        assert!(
            matches!(&effects[..], [Effect::RevealTurn { session, item }]
                if *session == opens && *item == filed_by.transcript_item),
            "{effects:?}"
        );
    }
}

fn clear_editor(page: &mut Page) {
    page.update(Action::Draft(text_editor::Action::SelectAll), true);
    page.update(
        Action::Draft(text_editor::Action::Edit(text_editor::Edit::Delete)),
        true,
    );
}

fn sent_outgoing(effects: &[Effect]) -> Option<Outgoing> {
    effects.iter().find_map(|effect| match effect {
        Effect::Feedback { outgoing, .. } => Some(outgoing.clone()),
        _ => None,
    })
}

fn receipt(outgoing: &Outgoing) -> FeedbackReceipt {
    FeedbackReceipt {
        event: Event {
            sequence: 5,
            at_ms: 200,
            kind: EventKind::Feedback {
                id: outgoing.id,
                feedback: outgoing.feedback.clone(),
                destination: outgoing.destination.clone(),
                delivery: FeedbackDelivery::Pending,
            },
        },
        delivery: FeedbackDelivery::Pending,
    }
}

#[test]
fn sending_a_review_commits_an_edited_draft_before_sending() {
    let mut page = page_showing(&["src/lib.rs"]);
    page.update(Action::Comment(0, 2), true);
    write(&mut page, "Rename this");
    page.update(Action::SaveDraft, true);

    page.update(Action::EditDraft(0), true);
    clear_editor(&mut page);
    write(&mut page, "Rename to parse_config");
    moved_to(&mut page, "b");
    assert!(page.changes_wait());

    let effects = page.update(Action::SendReview, true);
    assert!(page.editing.is_none());
    assert!(!page.lines.contains(&Line::Editor));
    assert!(page.lines.contains(&Line::Draft(0)));
    assert_eq!(drafts(&page), [("src/lib.rs", 2, "Rename to parse_config")]);
    assert!(
        reads_changes(&effects),
        "held changes resume once the editor closes: {effects:?}"
    );
    let outgoing = sent_outgoing(&effects).expect("the review is sent");
    assert_eq!(
        outgoing.feedback,
        Feedback::Review(vec![InlineComment {
            file: PathBuf::from("src/lib.rs"),
            line: 2,
            commit: "a".repeat(40),
            text: "Rename to parse_config".into(),
        }])
    );

    // A failed send keeps the committed draft visible with no open editor.
    page.update(
        Action::Sent(outgoing.id, Err("the author stopped".into())),
        true,
    );
    assert!(page.sending().is_none());
    assert!(page.failed.is_some());
    assert!(page.editing.is_none());
    assert_eq!(drafts(&page), [("src/lib.rs", 2, "Rename to parse_config")]);
    assert!(page.lines.contains(&Line::Draft(0)));

    // Sending again reuses the failed request and clears the draft on Ok.
    let retry = sent_outgoing(&page.update(Action::SendReview, true)).expect("retry sends");
    assert_eq!(retry.id, outgoing.id);
    page.update(Action::Sent(retry.id, Ok(receipt(&retry))), true);
    assert!(page.drafts.is_empty());
    assert!(page.editing.is_none());
    assert!(page.failed.is_none());
    assert!(!page.lines.contains(&Line::Draft(0)));
}

#[test]
fn sending_a_review_commits_an_open_new_comment_alongside_existing_drafts() {
    let mut page = page_showing(&["src/lib.rs"]);
    page.update(Action::Comment(0, 1), true);
    write(&mut page, "First comment");
    page.update(Action::SaveDraft, true);

    page.update(Action::Comment(0, 3), true);
    write(&mut page, "Second comment");
    assert!(page.editing.as_ref().unwrap().replaces.is_none());

    let effects = page.update(Action::SendReview, true);
    assert!(page.editing.is_none());
    assert!(!page.lines.contains(&Line::Editor));
    assert!(page.lines.contains(&Line::Draft(0)));
    assert!(page.lines.contains(&Line::Draft(1)));
    assert_eq!(
        drafts(&page),
        [
            ("src/lib.rs", 1, "First comment"),
            ("src/lib.rs", 3, "Second comment"),
        ]
    );
    let outgoing = sent_outgoing(&effects).expect("the review is sent");
    assert_eq!(
        outgoing.feedback,
        Feedback::Review(vec![
            InlineComment {
                file: PathBuf::from("src/lib.rs"),
                line: 1,
                commit: "a".repeat(40),
                text: "First comment".into(),
            },
            InlineComment {
                file: PathBuf::from("src/lib.rs"),
                line: 3,
                commit: "a".repeat(40),
                text: "Second comment".into(),
            },
        ])
    );

    // If delivery fails, both drafts stay intact and no editor stays open.
    page.update(
        Action::Sent(outgoing.id, Err("the author stopped".into())),
        true,
    );
    assert!(page.editing.is_none());
    assert_eq!(
        drafts(&page),
        [
            ("src/lib.rs", 1, "First comment"),
            ("src/lib.rs", 3, "Second comment"),
        ]
    );
}

#[test]
fn sending_a_review_after_clearing_the_only_draft_does_not_send_empty_review() {
    for replacement in ["", "   "] {
        let mut page = page_showing(&["src/lib.rs"]);
        page.update(Action::Comment(0, 2), true);
        write(&mut page, "Rename this");
        page.update(Action::SaveDraft, true);

        page.update(Action::EditDraft(0), true);
        clear_editor(&mut page);
        if !replacement.is_empty() {
            write(&mut page, replacement);
        }
        moved_to(&mut page, "b");

        let effects = page.update(Action::SendReview, true);
        assert!(
            sent_outgoing(&effects).is_none(),
            "cleared draft must not send an empty review: {effects:?}"
        );
        assert!(page.sending().is_none());
        assert!(page.editing.is_none());
        assert!(page.drafts.is_empty());
        assert!(!page.lines.contains(&Line::Editor));
        assert!(!page.lines.contains(&Line::Draft(0)));
        assert!(
            reads_changes(&effects),
            "held changes resume once the editor closes: {effects:?}"
        );
    }
}

#[test]
fn sending_a_review_after_clearing_one_of_two_drafts_sends_only_the_remaining_draft() {
    let mut page = page_showing(&["src/lib.rs"]);
    page.update(Action::Comment(0, 1), true);
    write(&mut page, "First comment");
    page.update(Action::Comment(0, 2), true);
    write(&mut page, "Second comment");
    page.update(Action::SaveDraft, true);

    page.update(Action::EditDraft(0), true);
    clear_editor(&mut page);

    let effects = page.update(Action::SendReview, true);
    assert!(page.editing.is_none());
    assert!(!page.lines.contains(&Line::Editor));
    assert!(page.lines.contains(&Line::Draft(0)));
    assert!(!page.lines.contains(&Line::Draft(1)));
    assert_eq!(drafts(&page), [("src/lib.rs", 2, "Second comment")]);
    let outgoing = sent_outgoing(&effects).expect("remaining draft is sent");
    assert_eq!(
        outgoing.feedback,
        Feedback::Review(vec![InlineComment {
            file: PathBuf::from("src/lib.rs"),
            line: 2,
            commit: "a".repeat(40),
            text: "Second comment".into(),
        }])
    );
}

#[test]
fn sending_a_review_while_a_send_is_in_flight_leaves_the_open_editor_alone() {
    let mut page = page_showing(&["src/lib.rs"]);
    page.update(Action::Comment(0, 1), true);
    write(&mut page, "First comment");
    page.update(Action::SaveDraft, true);
    assert!(sent_outgoing(&page.update(Action::SendReview, true)).is_some());

    page.update(Action::Comment(0, 3), true);
    write(&mut page, "Next review");

    let effects = page.update(Action::SendReview, true);
    assert!(effects.is_empty(), "{effects:?}");
    assert!(page.editing.is_some());
    assert_eq!(drafts(&page), [("src/lib.rs", 1, "First comment")]);
}

#[test]
fn landing_a_review_closes_an_unchanged_open_editor_so_it_is_not_sent_twice() {
    let mut page = page_showing(&["src/lib.rs"]);
    page.update(Action::Comment(0, 2), true);
    write(&mut page, "Rename this");
    page.update(Action::SaveDraft, true);

    let outgoing =
        sent_outgoing(&page.update(Action::SendReview, true)).expect("the review is sent");
    // While the review is in flight, add another draft and open the sent one
    // for editing without changing its text.
    page.update(Action::Comment(0, 3), true);
    write(&mut page, "Keep this");
    page.update(Action::SaveDraft, true);
    page.update(Action::EditDraft(0), true);
    moved_to(&mut page, "b");
    assert!(page.changes_wait());

    let effects = page.update(Action::Sent(outgoing.id, Ok(receipt(&outgoing))), true);
    assert!(page.editing.is_none());
    assert!(!page.lines.contains(&Line::Editor));
    assert_eq!(drafts(&page), [("src/lib.rs", 3, "Keep this")]);
    assert_eq!(page.review_comment_count(), 1);
    assert!(
        reads_changes(&effects),
        "held changes resume once the matching editor closes: {effects:?}"
    );

    // Sending again sends only the remaining draft, not the one already sent.
    let next =
        sent_outgoing(&page.update(Action::SendReview, true)).expect("remaining draft is sent");
    assert_eq!(
        next.feedback,
        Feedback::Review(vec![InlineComment {
            file: PathBuf::from("src/lib.rs"),
            line: 3,
            commit: "a".repeat(40),
            text: "Keep this".into(),
        }])
    );

    // Retrying a failed review while its draft is open unchanged closes the
    // editor when the retry lands, leaving nothing to send a second time.
    page.update(
        Action::Sent(next.id, Err("the author stopped".into())),
        true,
    );
    page.update(Action::EditDraft(0), true);
    let retry = sent_outgoing(&page.update(Action::Retry, true)).expect("retry sends");
    page.update(Action::Sent(retry.id, Ok(receipt(&retry))), true);
    assert!(page.editing.is_none());
    assert!(page.drafts.is_empty());
    assert!(!page.lines.contains(&Line::Editor));
    assert_eq!(page.review_comment_count(), 0);
    assert!(sent_outgoing(&page.update(Action::SendReview, true)).is_none());
}

#[test]
fn landing_a_review_keeps_an_open_editor_whose_text_changed_in_flight() {
    let mut page = page_showing(&["src/lib.rs"]);
    page.update(Action::Comment(0, 2), true);
    write(&mut page, "Rename this");
    page.update(Action::SaveDraft, true);

    let outgoing =
        sent_outgoing(&page.update(Action::SendReview, true)).expect("the review is sent");
    page.update(Action::EditDraft(0), true);
    clear_editor(&mut page);
    write(&mut page, "Rename to parse_config");

    page.update(Action::Sent(outgoing.id, Ok(receipt(&outgoing))), true);
    assert!(page.drafts.is_empty());
    let editing = page.editing.as_ref().expect("edited comment stays open");
    assert!(editing.replaces.is_none());
    assert_eq!(editing.content.text().trim(), "Rename to parse_config");
    assert!(page.lines.contains(&Line::Editor));
    assert_eq!(page.review_comment_count(), 1);

    let next = sent_outgoing(&page.update(Action::SendReview, true)).expect("edited draft sends");
    assert_eq!(
        next.feedback,
        Feedback::Review(vec![InlineComment {
            file: PathBuf::from("src/lib.rs"),
            line: 2,
            commit: "a".repeat(40),
            text: "Rename to parse_config".into(),
        }])
    );

    // Same text on a different line is not the comment just sent and stays open.
    page.update(Action::Comment(0, 3), true);
    write(&mut page, "Rename to parse_config");
    page.update(Action::Sent(next.id, Ok(receipt(&next))), true);
    let other = page
        .editing
        .as_ref()
        .expect("comment on another line stays open");
    assert_eq!(other.line, 3);
    assert_eq!(other.content.text().trim(), "Rename to parse_config");
    assert_eq!(page.review_comment_count(), 1);
}

#[test]
fn review_comment_count_tracks_saved_drafts_and_open_editor_without_double_counting() {
    let mut page = page_showing(&["src/lib.rs"]);
    assert_eq!(page.review_comment_count(), 0);

    // An empty or whitespace-only new editor contributes nothing.
    page.update(Action::Comment(0, 1), true);
    assert_eq!(page.review_comment_count(), 0);
    write(&mut page, "   ");
    assert_eq!(page.review_comment_count(), 0);

    // Non-empty unsaved text is counted.
    clear_editor(&mut page);
    write(&mut page, "First comment");
    assert_eq!(page.review_comment_count(), 1);

    // Saving keeps the count at 1.
    page.update(Action::SaveDraft, true);
    assert_eq!(page.review_comment_count(), 1);

    // A second unsaved comment in an open editor increases the count to 2.
    page.update(Action::Comment(0, 3), true);
    assert_eq!(page.review_comment_count(), 1);
    write(&mut page, "Second comment");
    assert_eq!(page.review_comment_count(), 2);

    // Cancelling the second comment returns the count to 1.
    page.update(Action::CancelDraft, true);
    assert_eq!(page.review_comment_count(), 1);

    // Editing an already-saved draft does not double-count it.
    page.update(Action::EditDraft(0), true);
    assert_eq!(page.review_comment_count(), 1);
    write(&mut page, "Updated: ");
    assert_eq!(page.review_comment_count(), 1);

    // Clearing the only saved draft in the editor drops the count to 0.
    clear_editor(&mut page);
    assert_eq!(page.review_comment_count(), 0);
    page.update(Action::CancelDraft, true);
    assert_eq!(page.review_comment_count(), 1);

    // Clearing one of two saved drafts drops the count from 2 to 1.
    page.update(Action::Comment(0, 2), true);
    write(&mut page, "Second comment");
    page.update(Action::SaveDraft, true);
    assert_eq!(page.review_comment_count(), 2);
    page.update(Action::EditDraft(0), true);
    clear_editor(&mut page);
    assert_eq!(page.review_comment_count(), 1);
}

#[test]
fn viewing_a_pull_request_carries_the_candidate_project_and_number() {
    let candidate = candidate(1, "Fix", 100);
    let project = candidate.project.clone();
    let mut page = Page::new(candidate.id, Some(candidate), Vec::new());

    let url = "https://github.com/acme/atlas/pull/42".to_owned();
    let effects = page.update(
        Action::ViewPullRequest {
            number: Some(42),
            url: url.clone(),
        },
        true,
    );
    assert!(
        matches!(
            &effects[..],
            [Effect::OpenPullRequest {
                project: Some(effect_project),
                number: Some(42),
                url: effect_url,
            }] if *effect_project == project && *effect_url == url
        ),
        "{effects:?}"
    );

    // Promoted CTA and timeline PR links pass `number: None` and parse it from the URL.
    let effects = page.update(
        Action::ViewPullRequest {
            number: None,
            url: url.clone(),
        },
        true,
    );
    assert!(
        matches!(
            &effects[..],
            [Effect::OpenPullRequest {
                project: Some(effect_project),
                number: Some(42),
                url: effect_url,
            }] if *effect_project == project && *effect_url == url
        ),
        "{effects:?}"
    );

    // Non-GitHub URLs still emit OpenPullRequest with `number: None`.
    let custom = "https://example.com/pr".to_owned();
    let effects = page.update(
        Action::ViewPullRequest {
            number: None,
            url: custom.clone(),
        },
        true,
    );
    assert!(
        matches!(
            &effects[..],
            [Effect::OpenPullRequest {
                project: Some(effect_project),
                number: None,
                url: effect_url,
            }] if *effect_project == project && *effect_url == custom
        ),
        "{effects:?}"
    );

    // Non-PR markdown links continue to use OpenUrl.
    let docs = "https://example.com/docs".to_owned();
    let effects = page.update(Action::OpenUrl(docs.clone()), true);
    assert!(
        matches!(&effects[..], [Effect::OpenUrl(effect_url)] if *effect_url == docs),
        "{effects:?}"
    );
}
