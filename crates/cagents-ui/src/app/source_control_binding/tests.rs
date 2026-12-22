use super::*;
use crate::repository::{DiscardRequest, Discarded, MutationOutcome, SavedDiscard};
use std::cell::RefCell;

fn path(name: &str) -> RepoPath {
    RepoPath::parse(name).unwrap()
}

fn saved(recovery: &str, names: &[&str]) -> SavedDiscard {
    SavedDiscard {
        recovery: recovery.into(),
        paths: names.iter().copied().map(path).collect(),
    }
}

/// Discards `a.rs` and `new.rs` with the answers given in order, and returns
/// what came of it with how many requests were sent.
fn discard(
    answers: Vec<Result<RepositoryReply, String>>,
) -> (Result<MutationOutcome, String>, Option<SavedDiscard>, usize) {
    let answers = RefCell::new(answers.into_iter());
    let asked = RefCell::new(Vec::new());
    let request = DiscardRequest {
        worktree: "/project".into(),
        tracked: vec![crate::repository::PathSelection {
            path: path("a.rs"),
            old_path: None,
        }],
        untracked: vec![path("new.rs")],
        confirmed: true,
    };
    let (outcome, undo) = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(discard_undoably(request.clone(), |sent| {
            asked.borrow_mut().push(sent);
            std::future::ready(answers.borrow_mut().next().expect("another request"))
        }));
    let asked = asked.into_inner();
    let list = RepositoryRequest::SavedDiscards {
        worktree: "/project".into(),
    };
    let expected = [
        list.clone(),
        RepositoryRequest::DiscardUndoably(request),
        list,
    ];
    assert_eq!(asked, expected[..asked.len()]);
    (outcome, undo, asked.len())
}

fn listed(saved: &[SavedDiscard]) -> Result<RepositoryReply, String> {
    Ok(RepositoryReply::SavedDiscards(saved.to_vec()))
}

#[test]
fn an_older_device_is_not_asked_to_discard() {
    let refusal = format!("{}: unknown variant", crate::repository::UNREADABLE_REQUEST);
    let (outcome, undo, asked) = discard(vec![Err(refusal)]);
    assert_eq!(outcome, Err(UPDATE_TO_DISCARD.to_owned()));
    assert_eq!(undo, None);
    assert_eq!(asked, 1);
}

#[test]
fn a_finished_discard_offers_what_it_saved() {
    let applied = MutationOutcome::Applied {
        paths: vec![path("a.rs")],
    };
    let (outcome, undo, asked) = discard(vec![
        listed(&[]),
        Ok(RepositoryReply::Discarded(Discarded {
            outcome: applied.clone(),
            recovery: Some("2".into()),
        })),
    ]);
    assert_eq!(outcome, Ok(applied));
    assert_eq!(undo, Some(saved("2", &["a.rs"])));
    assert_eq!(asked, 2);
}

/// Restoring an earlier discard of the same files would put back older work.
#[test]
fn a_lost_answer_offers_only_what_that_discard_saved() {
    let lost = || Err("the connection closed".to_owned());
    let earlier = saved("1", &["a.rs"]);
    let run = |after: Result<RepositoryReply, String>| {
        let (outcome, undo, _) = discard(vec![listed(&[earlier.clone()]), lost(), after]);
        assert_eq!(outcome, Err("the connection closed".to_owned()));
        undo
    };
    // It never ran.
    assert_eq!(run(listed(&[earlier.clone()])), None);
    let this = saved("2", &["a.rs", "new.rs"]);
    assert_eq!(
        run(listed(&[this.clone(), earlier.clone()])),
        Some(this.clone())
    );
    // Another window's, of other files.
    let other = saved("3", &["a.rs", "elsewhere.rs"]);
    assert_eq!(run(listed(&[other, this.clone()])), Some(this.clone()));
    assert_eq!(run(lost()), None);

    // Without knowing what was there before, none can be told to be this one's.
    let (_, undo, asked) = discard(vec![lost(), lost()]);
    assert_eq!(undo, None);
    assert_eq!(asked, 2);
}
