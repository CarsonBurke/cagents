//! What a window makes of a device's answer to a change, or of none.
use super::*;
use cagents::repository::{
    DiscardRequest, IndexPatchRequest, MutationFailure, MutationOutcome, Oid, OperationKind,
    RepoPath, StageRequest, UnstageRequest,
};
use repository_change::Failure;

/// Every change that a device carries through whatever its window does.
fn whole_changes() -> Vec<RepositoryRequest> {
    let worktree = std::path::PathBuf::from("/srv/demo");
    let discard = DiscardRequest {
        worktree: worktree.clone(),
        tracked: Vec::new(),
        untracked: Vec::new(),
        confirmed: true,
    };
    vec![
        RepositoryRequest::StageWithConflictMarkers(StageRequest {
            worktree: worktree.clone(),
            selection: Vec::new(),
        }),
        RepositoryRequest::Unstage(UnstageRequest {
            worktree: worktree.clone(),
            selection: Vec::new(),
        }),
        RepositoryRequest::ApplyIndexPatch(IndexPatchRequest {
            worktree: worktree.clone(),
            path: RepoPath::parse("notes").unwrap(),
            index: String::new(),
            hunks: String::new(),
            worktree_text: None,
        }),
        RepositoryRequest::Discard(discard.clone()),
        RepositoryRequest::DiscardUndoably(discard),
        RepositoryRequest::RestoreDiscarded {
            worktree: worktree.clone(),
            recovery: "1".into(),
        },
        RepositoryRequest::Abort {
            worktree: worktree.clone(),
            kind: OperationKind::Merge,
        },
        RepositoryRequest::DropStash {
            worktree,
            stash: Oid::parse("a".repeat(40)).unwrap(),
        },
    ]
}

/// An older device may make the change yet, so it can't be called failed.
#[test]
fn a_change_whose_answer_never_came_has_an_unknown_outcome() {
    for request in whole_changes() {
        assert!(changes_whole(&request), "{request:?}");
        let reply = change_device(&request, |_| Err(Failure::Unknown("no answer".into()))).unwrap();
        let outcome = match reply {
            RepositoryReply::Discarded(discarded) => {
                assert!(
                    matches!(
                        request,
                        RepositoryRequest::DiscardUndoably(_)
                            | RepositoryRequest::RestoreDiscarded { .. }
                    ),
                    "{request:?}"
                );
                assert_eq!(discarded.recovery, None);
                discarded.outcome
            }
            reply => reply.into_mutation().unwrap(),
        };
        assert_eq!(
            outcome,
            MutationOutcome::OutcomeUnknown {
                failure: MutationFailure::Rejected {
                    reason: "no answer".into()
                }
            },
            "{request:?}"
        );
    }
}

/// The device says that it didn't start, so the window can say so too.
#[test]
fn a_change_the_device_refused_was_not_made() {
    let late = cagents::device_service::STARTED_TOO_LATE;
    for request in whole_changes() {
        let refused = change_device(&request, |_| Err(Failure::Failed(late.into())));
        assert_eq!(refused.unwrap_err(), late, "{request:?}");
    }
}
