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

/// Answers a read of the changes, then the renders of its three-line files.
fn show(page: &mut Page, comparison: Arc<git::Comparison>) {
    let effects = page.update(Action::Compared(Ok(comparison)), true);
    render(page, effects);
}

/// Answers the renders `effects` ask for, and those asked for next.
fn render(page: &mut Page, effects: Vec<Effect>) {
    let mut effects = std::collections::VecDeque::from(effects);
    while let Some(effect) = effects.pop_front() {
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
        effects.extend(page.update(Action::Rendered(ticket, rendered), true));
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
    reread_as(page, candidate(1, "Fix", 100), events)
}

/// As [`reread`], where the candidate is now `candidate`.
fn reread_as(page: &mut Page, candidate: Candidate, events: Vec<Event>) -> Vec<Effect> {
    let effects = page.refresh();
    let [Effect::Show { ticket, .. }] = effects[..] else {
        panic!("{effects:?}");
    };
    let shown = Shown {
        candidate,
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
        let mut left = page_showing(&["src/lib.rs"]);
        left.update(Action::Comment(0, 2), true);
        write(&mut left, "Rename this");
        left.update(Action::SaveDraft, true);
        // Opened again, the page has the comment and reads the changes anew.
        let candidate = candidate(1, "Fix", 100);
        let mut page = Page::new(candidate.id, Some(candidate), Vec::new());
        page.restore(left.unsent().expect("a comment not sent"));
        page.update(Action::Tab(PageTab::Files), true);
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

/// What `look` finds in the page as it is drawn.
fn drawn<T>(page: &Page, look: impl FnOnce(cosmic::Element<'_, Action>) -> T) -> T {
    let facts = crate::candidates_ui::Facts::default();
    let healthy = crate::daemon_health::State::Responsive;
    look(page.view(view::Context {
        facts: &facts,
        unusable: &[],
        modal_open: false,
        now_ms: 1_000,
        local: true,
        daemon_health: &healthy,
        steward: None,
        projects: &[],
    }))
}

fn offers(page: &Page, name: &str) -> bool {
    drawn(page, |element| {
        crate::ui_controls::accessibility_probe::control_bounds(element, 900.0)
    })
    .iter()
    .any(|(control, _)| control == name)
}

fn says(page: &Page, what: &str) -> bool {
    drawn(page, crate::ui_controls::accessibility_probe::texts)
        .iter()
        .any(|text| text.contains(what))
}

const FROM_BEFORE: &str = "From before the branch or its base moved.";

/// The one commit of a branch at the commit `head` repeats.
fn log(head: &str, subject: &str) -> git::Log {
    git::Log {
        tips: tips(head),
        commits: vec![git::Commit {
            oid: head.repeat(40),
            subject: subject.into(),
            author: "Ada".into(),
            at_ms: 0,
        }],
    }
}

fn reads_commits(effects: &[Effect]) -> bool {
    effects
        .iter()
        .any(|effect| matches!(effect, Effect::Commits(_)))
}

/// Has `page` show the commit `a` on its Commits tab.
fn show_commits(page: &mut Page) {
    assert!(reads_commits(
        &page.update(Action::Tab(PageTab::Commits), true)
    ));
    page.update(Action::Commits(Ok(log("a", "Add a button"))), true);
}

/// As the changes do: see [`changes_shown_stay_when_newer_ones_cannot_be_read`].
#[test]
fn commits_shown_stay_when_they_cannot_be_read_again() {
    let failed = || Action::Commits(Err("Git was stopped".into()));
    let mut page = page_showing(&["src/lib.rs"]);
    show_commits(&mut page);
    assert!(says(&page, "Add a button"));
    assert!(offers(&page, "The commits its base does not have: 1"));
    assert!(!offers(&page, "Try again"));

    assert!(reads_commits(&moved_to(&mut page, "b")));
    assert!(!reads_commits(&page.update(failed(), true)), "not at once");
    assert!(says(&page, "Add a button"));
    assert!(says(&page, FROM_BEFORE));
    assert!(says(&page, "Git was stopped"));
    assert!(offers(&page, "Try again"));
    // Nor are they counted as what the branch has.
    assert!(offers(&page, "The commits its base does not have"));
    // Nor read each time the daemon has something new.
    assert!(!reads_commits(&moved_to(&mut page, "b")));

    assert!(reads_commits(&page.update(Action::RetryRead, true)));
    page.update(failed(), true);
    page.age(crate::live_read::retry_wait(1));
    assert!(reads_commits(&page.load_tab(true, false)));
    page.update(Action::Commits(Ok(log("b", "Remove a button"))), true);
    assert!(says(&page, "Remove a button"));
    assert!(!says(&page, FROM_BEFORE));

    // The branch going back to what is shown leaves nothing else to read.
    assert!(reads_commits(&moved_to(&mut page, "c")));
    page.update(failed(), true);
    moved_to(&mut page, "b");
    assert!(!says(&page, FROM_BEFORE));
}

/// What is shown can be of commits the branch no longer has.
#[test]
fn what_stays_after_a_branch_was_set_back_says_it_is_from_before() {
    let mut page = page_showing(&["src/lib.rs"]);
    show_commits(&mut page);
    // An older commit, which the timeline has no event for.
    assert!(reads_commits(&moved_to(&mut page, "0")));
    page.update(Action::Commits(Err("Git was stopped".into())), true);
    assert!(says(&page, "Add a button"));
    assert!(says(&page, FROM_BEFORE));

    assert!(reads_changes(
        &page.update(Action::Tab(PageTab::Files), true)
    ));
    page.update(Action::Compared(Err("Git was stopped".into())), true);
    assert!(offers(&page, "Collapse src/lib.rs"));
    assert!(says(&page, FROM_BEFORE));

    // So do changes that stay for the comment being written on them.
    page.update(Action::Comment(0, 2), true);
    assert!(page.changes_wait());
    assert!(says(&page, FROM_BEFORE));
}

/// Where the new base can't be found, neither can the tips against it, which
/// would have told that what is shown is out of date.
#[test]
fn what_was_read_against_another_base_says_it_is_from_before() {
    let onto = |base: &str| Candidate {
        base_branch: base.into(),
        ..candidate(1, "Fix", 100)
    };
    let mut page = page_showing(&["src/lib.rs"]);
    show_commits(&mut page);
    let effects = reread_as(&mut page, onto("refs/heads/next"), Vec::new());
    assert!(reads_commits(&effects), "{effects:?}");
    page.update(Action::Commits(Err("next is gone".into())), true);
    page.update(Action::Tips(Err("next is gone".into())), true);
    assert!(says(&page, "Add a button"));
    assert!(says(&page, FROM_BEFORE));

    assert!(reads_changes(
        &page.update(Action::Tab(PageTab::Files), true)
    ));
    page.update(Action::Compared(Err("next is gone".into())), true);
    assert!(offers(&page, "Collapse src/lib.rs"));
    assert!(says(&page, FROM_BEFORE));

    // An answer to a read begun against the last base isn't the news.
    assert!(reads_changes(&page.update(Action::RetryRead, true)));
    let effects = reread_as(&mut page, onto("refs/heads/later"), Vec::new());
    assert!(!reads_changes(&effects), "{effects:?}");
    assert!(reads_changes(&page.update(
        Action::Compared(Ok(compared("a", &["src/lib.rs"]))),
        true
    )));
}

/// What is shown matches the tips against the base it was read against, which
/// doesn't make it current against the new one.
#[test]
fn tips_asked_for_before_the_base_changed_are_read_again() {
    let mut page = page_showing(&["src/lib.rs"]);
    show_commits(&mut page);
    let effects = reread(&mut page, Vec::new());
    assert!(matches!(effects[..], [Effect::Tips(_)]), "{effects:?}");

    let onto_next = Candidate {
        base_branch: "refs/heads/next".into(),
        ..candidate(1, "Fix", 100)
    };
    let effects = reread_as(&mut page, onto_next, Vec::new());
    assert!(reads_commits(&effects), "{effects:?}");
    page.update(Action::Commits(Err("next is gone".into())), true);

    let effects = page.update(Action::Tips(Ok(tips("a"))), true);
    let [Effect::Tips(asked)] = &effects[..] else {
        panic!("{effects:?}");
    };
    assert_eq!(asked.base_branch, "refs/heads/next");
    page.update(Action::Tips(Err("next is gone".into())), true);
    assert!(says(&page, "Add a button"));
    assert!(says(&page, FROM_BEFORE));
    assert!(says(&page, "next is gone"));
    assert!(reads_changes(
        &page.update(Action::Tab(PageTab::Files), true)
    ));
}

/// A comment is about the commit it was written on, whatever the branch has by
/// then, and one on the same line of another commit is another comment.
#[test]
fn a_comment_on_changes_from_before_is_sent_about_their_commit() {
    let mut page = page_showing(&["src/lib.rs"]);
    moved_to(&mut page, "b");
    page.update(Action::Compared(Err("Git was stopped".into())), true);
    page.update(Action::Comment(0, 2), true);
    write(&mut page, "Rename this");
    page.update(Action::SaveDraft, true);

    show(&mut page, compared("b", &["src/lib.rs"]));
    // Pressed while the older comment is open again, too.
    page.update(Action::EditDraft(0), true);
    page.update(Action::Comment(0, 2), true);
    write(&mut page, "Split this");
    page.update(Action::SaveDraft, true);

    page.update(Action::SendReview, true);
    let sent = page.sending().expect("the review is on its way");
    let Feedback::Review(comments) = &sent.feedback else {
        panic!("{sent:?}");
    };
    let sent: Vec<(&str, u32, &str)> = comments
        .iter()
        .map(|comment| (&comment.commit[..1], comment.line, comment.text.as_str()))
        .collect();
    assert_eq!(sent, [("a", 2, "Rename this"), ("b", 2, "Split this")]);
}

/// The changes read last stay to be reviewed when newer ones can't be read,
/// and those are read again when asked, or in time.
#[test]
fn changes_shown_stay_when_newer_ones_cannot_be_read() {
    let failed = || Action::Compared(Err("Git was stopped".into()));

    let mut page = page_showing(&["src/lib.rs"]);
    let lines = page.lines.clone();
    assert!(!offers(&page, "Try again"));
    assert!(reads_changes(&moved_to(&mut page, "b")));
    assert!(!reads_changes(&page.update(failed(), true)), "not at once");
    assert_eq!(page.lines, lines);
    assert_eq!(page.diffs.len(), 1);
    assert!(offers(&page, "Collapse src/lib.rs"));
    assert!(offers(&page, "Try again"));
    // Nor each time the daemon has something new.
    assert!(!reads_changes(&moved_to(&mut page, "b")));

    assert!(reads_changes(&page.update(Action::RetryRead, true)));
    page.update(failed(), true);
    page.age(crate::live_read::retry_wait(1));
    assert!(reads_changes(&page.load_tab(true, false)));
    show(&mut page, compared("b", &["src/lib.rs", "src/main.rs"]));
    assert!(!offers(&page, "Try again"));
    assert!(offers(&page, "Collapse src/main.rs"));

    // The branch going back to what is shown leaves nothing newer to read.
    assert!(reads_changes(&moved_to(&mut page, "c")));
    page.update(failed(), true);
    moved_to(&mut page, "b");
    assert!(!offers(&page, "Try again"));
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

/// The changes stay on screen, where they are read, while the agent commits
/// and while they are drawn in another theme.
#[test]
fn the_changes_stay_in_place_while_they_are_read_again() {
    use cosmic::iced::{
        Event, Size,
        advanced::{clipboard, mouse, widget::operation::scrollable},
        runtime::{UserInterface, user_interface::Cache},
        window,
    };

    // More than are rendered at once, and the reader among the last.
    let names: Vec<String> = (0..git::DIFF_BATCH + 12)
        .map(|file| format!("src/f{file:02}.rs"))
        .collect();
    let files: Vec<&str> = names.iter().map(String::as_str).collect();
    let mut page = page_showing(&files);
    let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let mut cache = Some(Cache::new());
    // Draws the page, scrolled `to` a place, and finds the files on screen.
    let mut shown = |page: &Page, to: Option<f32>| -> Vec<(String, f64)> {
        let facts = crate::candidates_ui::Facts::default();
        let context = view::Context {
            facts: &facts,
            unusable: &[],
            modal_open: false,
            now_ms: 1_000,
            local: true,
            daemon_health: &crate::daemon_health::State::Responsive,
            steward: None,
            projects: &[],
        };
        let size = Size::new(900.0, 600.0);
        let cached = cache.take().unwrap();
        let mut ui = UserInterface::build(page.view(context), size, cached, &mut renderer);
        let mut settle = |ui: &mut UserInterface<'_, Action, cosmic::Theme, cosmic::Renderer>| {
            for _ in 0..4 {
                let _ = ui.update(
                    &[Event::Window(window::Event::RedrawRequested(
                        std::time::Instant::now(),
                    ))],
                    mouse::Cursor::Unavailable,
                    &mut renderer,
                    &mut clipboard::Null,
                    &mut Vec::new(),
                );
            }
            if let Some(y) = to {
                let to = scrollable::AbsoluteOffset {
                    x: None,
                    y: Some(y),
                };
                let id = widget::Id::new(FILES_ID);
                ui.operate(&renderer, &mut scrollable::scroll_to(id, to));
            }
        };
        settle(&mut ui);
        settle(&mut ui);
        let nodes = ui.a11y_nodes(mouse::Cursor::Unavailable);
        let found = nodes
            .root()
            .iter()
            .chain(nodes.children())
            .filter_map(|node| {
                let name = node.node().label()?.strip_prefix("Collapse ")?;
                let top = node.node().bounds()?.y0;
                (150.0..600.0)
                    .contains(&top)
                    .then(|| (name.to_owned(), top))
            })
            .collect();
        cache = Some(ui.into_cache());
        found
    };

    shown(&page, None);
    shown(&page, Some(2_400.0));
    let before = shown(&page, None);
    assert!(before.len() > 1, "{before:?}");
    assert!(before[0].0.as_str() > "src/f23.rs", "{before:?}");
    let in_place = |now: Vec<(String, f64)>| {
        for (name, top) in &before {
            let now = now.iter().find(|(file, _)| file == name);
            assert!(
                now.is_some_and(|(_, now)| (now - top).abs() <= 1.0),
                "{name} was at {top}, is at {now:?}"
            );
        }
    };

    // A commit adds a file above all of them.
    let more: Vec<&str> = std::iter::once("README.md").chain(files).collect();
    let effects = page.update(Action::Compared(Ok(compared("b", &more))), true);
    in_place(shown(&page, None));
    // An older diff's lines may not be where a comment would go.
    page.update(Action::Comment(1, 2), true);
    assert!(page.editing.is_none());
    render(&mut page, effects);
    in_place(shown(&page, None));
    page.update(Action::Comment(1, 2), true);
    assert_eq!(
        editor_beneath(&page),
        Some((PathBuf::from("src/f00.rs"), 2))
    );
    page.update(Action::CancelDraft, true);

    let lines = page.lines.clone();
    let effects = page.set_theme(SyntaxTheme::Mocha);
    assert_eq!(page.lines, lines);
    render(&mut page, effects);
    in_place(shown(&page, None));
    assert!(page.outdated.is_empty());
}

/// A conversation is anchored to its end, so that is where a drag up it starts.
#[test]
fn a_drag_held_above_the_conversation_scrolls_back_to_where_its_text_starts() {
    use crate::text_selection::drag_scroll::probe::{Dragging, HEIGHT};
    use cosmic::iced::Point;

    let mut candidate = candidate(1, "Fix", 100);
    candidate.description = (0..90).map(|i| format!("Paragraph {i}.\n\n")).collect();
    let page = Page::new(candidate.id, Some(candidate), Vec::new());
    let facts = crate::candidates_ui::Facts::default();
    let healthy = crate::daemon_health::State::Responsive;
    let shown = || {
        page.view(view::Context {
            facts: &facts,
            unusable: &[],
            modal_open: false,
            now_ms: 1_000,
            local: true,
            daemon_health: &healthy,
            steward: None,
            projects: &[],
        })
    };
    let mut drag = Dragging::new();
    let inside = Point::new(200.0, HEIGHT / 2.0);
    let above = Point::new(200.0, -80.0);

    let end = drag.settle(shown, inside).page;
    assert!(end > 600.0, "it starts at its end, {end} down");
    drag.hold(shown, inside, above);
    let start = drag.settle(shown, above).page;
    assert!(start < 60.0, "it stopped {start} down");
    drag.release(shown(), above);
    assert!(drag.selected().starts_with("Paragraph 0."));
}
