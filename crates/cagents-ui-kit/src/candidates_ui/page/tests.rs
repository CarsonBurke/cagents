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
        merge_base: "0".repeat(40),
        base_ref: "main".into(),
        directory: "/src/acme-1".into(),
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

fn committed(page: &mut Page, sequence: i64) {
    page.merge(vec![Event {
        sequence,
        at_ms: 200,
        kind: EventKind::Commit {
            oid: "b".repeat(40),
        },
    }]);
}

#[test]
fn a_comment_being_written_stays_on_its_line_while_the_agent_commits() {
    let mut page = page_showing(&["src/lib.rs"]);
    page.update(Action::Comment(0, 2), true);
    write(&mut page, "Rename this");
    // The agent commits a file listed before this one. A read of the changes
    // waits for the comment, and so does one already under way.
    committed(&mut page, 5);
    assert!(!reads_changes(&page.load_tab(true, false)));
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
    committed(&mut page, 5);
    assert!(reads_changes(&page.load_tab(true, false)));
    // The agent commits again during that read.
    committed(&mut page, 6);
    assert!(!reads_changes(&page.load_tab(true, false)));
    let effects = page.update(Action::Compared(Ok(compared("b", &["src/lib.rs"]))), true);
    assert!(reads_changes(&effects), "{effects:?}");
    let effects = page.update(Action::Compared(Ok(compared("c", &["src/lib.rs"]))), true);
    assert!(!reads_changes(&effects), "{effects:?}");
    assert_eq!(page.comparison.ready().unwrap().head, "c".repeat(40));
}

#[test]
fn closing_a_comment_without_saving_shows_the_changes_that_waited() {
    for close in [Action::CancelDraft, Action::Dismiss(widget::Id::unique())] {
        let mut page = page_showing(&["src/lib.rs"]);
        page.update(Action::Comment(0, 2), true);
        committed(&mut page, 5);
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
