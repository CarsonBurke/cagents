use super::*;
use crate::repository::{WorktreeCreationOutcome, WorktreeOperationReport, test_fixture::git::git};

fn issue(branch: &str) -> IssuePreview {
    IssuePreview {
        id: "2b498c52-7dc7-4c76-ad59-dfc488c40111".into(),
        identifier: "ENG-123".into(),
        title: "Fix login redirect".into(),
        branch_name: branch.into(),
        url: "https://linear.app/acme/issue/ENG-123/fix-login-redirect".into(),
        state: "Todo".into(),
    }
}

fn found() -> IssueAnswer {
    IssueAnswer::Found(Box::new(issue("sam/eng-123-fix-login-redirect")))
}

fn typing(text: &str) -> WorktreeDialog {
    let mut dialog =
        WorktreeDialog::new(ProjectId::new(), "/repo".into(), WorktreeDraft::default());
    dialog.refs_settled = true;
    drop(dialog.edit_branch(text.into()));
    dialog
}

fn repository_with(branch: &str) -> (tempfile::TempDir, crate::repository::WorktreeRefs) {
    let directory = tempfile::tempdir().unwrap();
    git(directory.path(), &["init", "-q", "-b", "main"]);
    git(
        directory.path(),
        &["commit", "-q", "--allow-empty", "-m", "Start"],
    );
    git(directory.path(), &["branch", branch]);
    let refs = RepositoryService::system("git")
        .worktree_refs(directory.path(), &CancellationToken::new())
        .unwrap();
    (directory, refs)
}

#[test]
fn only_text_that_can_name_an_issue_is_asked_about() {
    for (text, certain) in [
        ("ENG-123", true),
        (" ENG-123 ", true),
        ("https://linear.app/acme/issue/ENG-123/title", true),
        ("eng-123", false),
        ("fix-12", false),
    ] {
        let named = named(text.trim()).unwrap();
        assert_eq!(named.certain, certain, "{text}");
        assert!(typing(text).awaits_linear(), "{text}");
    }
    for text in [
        "",
        "feature/one",
        "feature/ENG-123",
        "ENG-123-fix",
        "dependencies-2",
        "2b498c52-7dc7-4c76-ad59-dfc488c40111",
        "https://example.com/issue/ENG-123",
    ] {
        assert!(!typing(text).awaits_linear(), "{text}");
    }
}

#[test]
fn a_found_issue_names_the_branch_until_the_text_changes() {
    let mut dialog = typing("ENG-123");
    assert_eq!(dialog.draft.requested_branch(), "ENG-123");
    dialog.take_answer("ENG-123", found());
    assert_eq!(
        dialog.draft.requested_branch(),
        "sam/eng-123-fix-login-redirect"
    );
    assert_eq!(dialog.draft.branch, "ENG-123");

    drop(dialog.edit_branch("ENG-1234".into()));
    assert_eq!(dialog.draft.requested_branch(), "ENG-1234");
    // The old text's answer comes too late.
    dialog.take_answer("ENG-123", found());
    assert_eq!(dialog.draft.found_issue(), None);
    assert!(dialog.awaits_linear());
}

#[test]
fn an_edit_stops_the_lookup_before_it() {
    let mut dialog = typing("ENG-12");
    let first = dialog.issue_probe.clone();
    drop(dialog.edit_branch("ENG-123".into()));
    assert!(first.is_cancelled());
    let second = dialog.issue_probe.clone();
    drop(dialog.edit_branch("feature/one".into()));
    assert!(second.is_cancelled());
    assert!(!dialog.awaits_linear());
}

#[test]
fn a_declined_issue_leaves_the_name_as_typed() {
    let mut dialog = typing("eng-123");
    dialog.take_answer("eng-123", found());
    dialog.error = Some(WorktreeInputError::at(
        WorktreeField::Branch,
        "It is checked out elsewhere.",
    ));
    drop(dialog.decline_issue());
    assert_eq!(dialog.error, None);
    assert_eq!(dialog.draft.requested_branch(), "eng-123");
    assert_eq!(dialog.draft.found_issue(), None);
}

/// Create pressed before Linear answered goes on by itself only with what
/// the text promised: the issue for `ENG-123`, the branch for `fix-12`.
#[test]
fn a_waiting_request_goes_ahead_only_with_what_was_expected() {
    let unknown = || IssueAnswer::Unknown("Linear has no such issue.".into());
    for (text, answer, goes_ahead) in [
        ("ENG-123", found(), true),
        ("ENG-123", unknown(), false),
        ("fix-12", found(), false),
        ("fix-12", unknown(), true),
    ] {
        let mut dialog = typing(text);
        dialog.create_when_answered = true;
        assert!(!dialog.can_submit());
        dialog.take_answer(text, answer);
        assert_eq!(dialog.goes_ahead(), goes_ahead, "{text}");
        assert!(dialog.can_submit());
    }
}

#[test]
fn an_issue_that_moved_is_shown_before_it_is_used() {
    let mut dialog = typing("OLD-7");
    dialog.create_when_answered = true;
    dialog.take_answer("OLD-7", found());
    assert!(!dialog.goes_ahead());
    assert!(dialog.draft.found_issue().is_some());
}

#[test]
fn changing_the_request_takes_back_a_waiting_create() {
    let mut dialog = typing("ENG-123");
    dialog.create_when_answered = true;
    dialog.edit(WorktreeField::Base, "rel".into());
    dialog.take_answer("ENG-123", found());
    assert!(!dialog.goes_ahead());
}

/// Linear may answer before the branches are read, and one of them may have
/// the typed name: the waiting request then checks that one out.
#[test]
fn a_waiting_create_learns_of_an_existing_branch_first() {
    let (_directory, refs) = repository_with("ENG-123");
    for answered in [false, true] {
        let mut dialog = typing("ENG-123");
        dialog.refs_settled = false;
        dialog.create_when_answered = true;
        if answered {
            dialog.take_answer("ENG-123", found());
        }
        assert!(!dialog.goes_ahead());
        dialog.refs = Some(Box::new(refs.clone()));
        dialog.refs_settled = true;
        dialog.keep_existing_branch();
        assert!(dialog.goes_ahead());
        assert_eq!(dialog.draft.requested_branch(), "ENG-123");
        assert_eq!(dialog.draft.found_issue(), None);
    }
}

#[test]
fn an_issue_without_an_answer_is_asked_about_again() {
    let mut dialog = typing("ENG-123");
    dialog.take_answer("ENG-123", IssueAnswer::Unknown("Offline.".into()));
    assert!(!dialog.awaits_linear());
    drop(dialog.ask_linear_again());
    assert!(dialog.awaits_linear());

    dialog.take_answer("ENG-123", found());
    drop(dialog.ask_linear_again());
    assert!(dialog.draft.found_issue().is_some());
}

#[test]
fn a_branch_with_the_typed_name_is_not_taken_for_an_issue() {
    let (_directory, refs) = repository_with("ENG-123");
    let mut dialog = typing("ENG-123");
    dialog.refs = Some(Box::new(refs));
    dialog.keep_existing_branch();
    assert!(!dialog.awaits_linear());
    assert!(dialog.issue_probe.is_cancelled());
    drop(dialog.edit_branch("ENG-124".into()));
    assert!(dialog.awaits_linear());
    drop(dialog.edit_branch("ENG-123".into()));
    assert!(!dialog.awaits_linear());
}

#[test]
fn an_answer_is_only_used_for_the_issue_that_was_meant() {
    let of = |text: &str, result| answer(&named(text).unwrap(), result);
    let link = "https://linear.app/acme/issue/ENG-123/fix-login-redirect";
    assert!(matches!(
        of(link, Ok(issue("sam/eng-123"))),
        IssueAnswer::Found(_)
    ));
    let reason = |answer| match answer {
        IssueAnswer::Unknown(reason) => reason,
        other => panic!("expected a reason, got {other:?}"),
    };
    assert!(
        reason(of(
            "https://linear.app/other/issue/ENG-123/x",
            Ok(issue("sam/eng-123"))
        ))
        .contains("workspace")
    );
    assert!(reason(of("ENG-123", Ok(issue("no such..branch")))).contains("Git"));
    assert!(
        reason(of(
            "ENG-123",
            Err(linear::Error::new("linear_auth_required", "no key"))
        ))
        .contains("cagents linear key set")
    );
    assert!(
        reason(of(
            "ENG-123",
            Err(linear::Error::new("linear_transport", "offline"))
        ))
        .contains("couldn't be reached")
    );
}

fn created(path: &Path) -> WorktreeOperationReport {
    let token = CancellationToken::new();
    let worktree = RepositoryService::system("git")
        .list_worktrees(path, &token)
        .unwrap()
        .into_iter()
        .next()
        .unwrap();
    WorktreeOperationReport {
        operation_id: OperationId::new(),
        generation: 1,
        request: None,
        state: crate::repository::WorktreeOperationState::Created,
        outcome: Some(WorktreeCreationOutcome::Created {
            worktree,
            warnings: Vec::new(),
        }),
        detail: String::new(),
        created_at_unix_ms: 0,
    }
}

#[test]
fn a_created_worktree_is_linked_or_says_it_is_not() {
    let directory = tempfile::tempdir().unwrap();
    git(directory.path(), &["init", "-q", "-b", "main"]);
    git(
        directory.path(),
        &["commit", "-q", "--allow-empty", "-m", "Start"],
    );
    let issue = issue("sam/eng-123");
    let warnings = |report: &WorktreeOperationReport| match &report.outcome {
        Some(WorktreeCreationOutcome::Created { warnings, .. }) => warnings.clone(),
        other => panic!("expected a created worktree, got {other:?}"),
    };

    let mut report = created(directory.path());
    worktree_creation::link(&mut report, &(&issue).into());
    assert!(warnings(&report).is_empty());
    assert_eq!(
        linear::context::resolve_at(directory.path())
            .unwrap()
            .issue_id,
        issue.id
    );

    let mut gone = created(directory.path());
    let Some(WorktreeCreationOutcome::Created { worktree, .. }) = &mut gone.outcome else {
        unreachable!()
    };
    worktree.path = directory.path().join("gone");
    worktree_creation::link(&mut gone, &(&issue).into());
    let [warning] = &warnings(&gone)[..] else {
        panic!("expected one warning");
    };
    assert!(warning.message.starts_with("It isn't linked to ENG-123"));
}
