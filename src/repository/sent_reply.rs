//! What of a [`RepositoryReply`] or a worktree's creation goes to a window
//! on another computer: what a program printed goes as the window would show
//! it.
//!
//! Each `match` names every variant, so that a new one says which it is.

use super::*;
use crate::github::PullRequestCreationOutcome;

fn each<T>(failures: Vec<T>, sent: fn(T) -> T) -> Vec<T> {
    failures.into_iter().map(sent).collect()
}

impl RepositoryReply {
    /// The reply with each [`ProcessFailure::without_credentials`].
    pub fn without_credentials(self) -> Self {
        match self {
            Self::Mutation(outcome) => Self::Mutation(outcome.without_credentials()),
            Self::Commit(outcome) => Self::Commit(outcome.without_credentials()),
            Self::Push(outcome) => Self::Push(outcome.without_credentials()),
            Self::Discarded(Discarded { outcome, recovery }) => Self::Discarded(Discarded {
                outcome: outcome.without_credentials(),
                recovery,
            }),
            Self::PullRequestCreated(answer) => Self::PullRequestCreated(
                answer.map(PullRequestCreationOutcome::without_credentials),
            ),
            Self::Review(answer) => Self::Review(
                answer
                    .map(ReviewAnswer::without_credentials)
                    .map_err(ReviewFailure::without_credentials),
            ),
            reply @ (Self::Snapshot(_)
            | Self::BrowsingSnapshot { .. }
            | Self::History(_)
            | Self::Files(_)
            | Self::BranchComparison(_)
            | Self::Diff(_)
            | Self::MentionFiles(_)
            | Self::GitHub(_)
            | Self::FileInventory(_)
            | Self::File(_)
            | Self::FileWritten(_)
            | Self::WorkRange(_)
            | Self::SavedDiscards(_)
            | Self::CommitMessage(_)
            | Self::PushRemote(_)
            | Self::PushPreview(_)
            | Self::Stashes(_)
            | Self::Statuses(_)) => reply,
        }
    }
}

impl MutationFailure {
    fn without_credentials(self) -> Self {
        match self {
            Self::Process(failure) => Self::Process(failure.without_credentials()),
            failure @ (Self::Path { .. }
            | Self::Reconciliation { .. }
            | Self::Rejected { .. }
            | Self::ConflictMarkers { .. }) => failure,
        }
    }
}

impl MutationOutcome {
    fn without_credentials(self) -> Self {
        match self {
            Self::Applied { paths } => Self::Applied { paths },
            Self::PartiallyApplied { paths, failures } => Self::PartiallyApplied {
                paths,
                failures: each(failures, MutationFailure::without_credentials),
            },
            Self::NotApplied { failure } => Self::NotApplied {
                failure: failure.without_credentials(),
            },
            Self::OutcomeUnknown { failure } => Self::OutcomeUnknown {
                failure: failure.without_credentials(),
            },
        }
    }
}

impl CommitOutcome {
    fn without_credentials(self) -> Self {
        match self {
            Self::Created { oid, warnings } => Self::Created {
                oid,
                warnings: each(warnings, MutationFailure::without_credentials),
            },
            Self::NotCreated { failure } => Self::NotCreated {
                failure: failure.without_credentials(),
            },
            Self::OutcomeUnknown { failure } => Self::OutcomeUnknown {
                failure: failure.without_credentials(),
            },
        }
    }
}

impl PushOutcome {
    fn without_credentials(self) -> Self {
        match self {
            Self::Pushed {
                remote,
                remote_ref,
                oid,
                warnings,
            } => Self::Pushed {
                remote,
                remote_ref,
                oid,
                warnings: each(warnings, MutationFailure::without_credentials),
            },
            Self::NotPushed { failure } => Self::NotPushed {
                failure: failure.without_credentials(),
            },
            Self::OutcomeUnknown { failure } => Self::OutcomeUnknown {
                failure: failure.without_credentials(),
            },
        }
    }
}

impl ReviewAnswer {
    fn without_credentials(self) -> Self {
        match self {
            Self::Started(outcome) => Self::Started(outcome.without_credentials()),
            Self::Thread(outcome) => Self::Thread(outcome.without_credentials()),
            Self::Comment(outcome) => Self::Comment(outcome.without_credentials()),
            Self::Submitted(outcome) => Self::Submitted(outcome.without_credentials()),
            Self::Done(outcome) => Self::Done(outcome.without_credentials()),
            Self::Viewed(files) => Self::Viewed(each(files, |(path, outcome)| {
                let outcome = outcome
                    .map(crate::github::ReviewMutationOutcome::without_credentials)
                    .map_err(ReviewFailure::without_credentials);
                (path, outcome)
            })),
            answer @ (Self::Remotes(_)
            | Self::Range(_)
            | Self::Entries(_)
            | Self::Pruned(_)
            | Self::Context(_)
            | Self::Refresh(_)
            | Self::MergeBase(_)
            | Self::FilePage(_)
            | Self::Files(_)
            | Self::Conversation(_)
            | Self::PullRequest(_)
            | Self::PullRequests(_)
            | Self::PullRequestPage(_)
            | Self::ReviewRequestPage(_)
            | Self::ReviewRequestHistoryPage(_)
            | Self::MatchedRemote(_)
            | Self::Picture(_)) => answer,
        }
    }
}

impl ReviewFailure {
    fn without_credentials(self) -> Self {
        match self {
            Self::Process(failure) => Self::Process(failure.without_credentials()),
            failure @ (Self::Refused(_)
            | Self::RateLimited(_)
            | Self::HeadMoved { .. }
            | Self::Failed(_)) => failure,
        }
    }
}

impl WorktreeCreationOutcome {
    fn without_credentials(self) -> Self {
        match self {
            Self::Created { worktree, warnings } => Self::Created {
                worktree,
                warnings: each(warnings, ProcessFailure::without_credentials),
            },
            Self::NotCreated { failure } => Self::NotCreated {
                failure: failure.without_credentials(),
            },
            Self::OutcomeUnknown { failure, residual } => Self::OutcomeUnknown {
                failure: failure.without_credentials(),
                residual,
            },
        }
    }
}

impl CreateWorktreeRequest {
    /// The request with each [`ProcessFailure::without_credentials`].
    pub fn without_credentials(self) -> Self {
        Self {
            resolution_warnings: each(
                self.resolution_warnings,
                ProcessFailure::without_credentials,
            ),
            ..self
        }
    }
}

impl WorktreeOperationReport {
    /// The report with each [`ProcessFailure::without_credentials`].
    pub fn without_credentials(self) -> Self {
        Self {
            request: self.request.map(CreateWorktreeRequest::without_credentials),
            outcome: self
                .outcome
                .map(WorktreeCreationOutcome::without_credentials),
            ..self
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::ReviewMutationOutcome;
    use crate::github_identity::PullRequestKey;

    fn said(stdout: &str, stderr: &str) -> ProcessFailure {
        ProcessFailure {
            kind: ProcessFailureKind::Exit,
            program: "git".into(),
            exit_code: Some(1),
            signal: None,
            stdout: stdout.into(),
            stderr: stderr.into(),
            message: "process exited with status 1".into(),
            started: true,
        }
    }

    /// Every reply that carries a process's failure, each place it can be.
    fn replies(failure: &ProcessFailure) -> Vec<RepositoryReply> {
        let process = || MutationFailure::Process(failure.clone());
        let failure = || failure.clone();
        let oid = || Oid::parse_object("1111111111111111111111111111111111111111").unwrap();
        let not_applied = || MutationOutcome::NotApplied { failure: process() };
        let key = PullRequestKey::from_url("https://github.com/acme/shop/pull/7").unwrap();
        let mutations = [
            MutationOutcome::PartiallyApplied {
                paths: Vec::new(),
                failures: vec![process(), process()],
            },
            not_applied(),
            MutationOutcome::OutcomeUnknown { failure: process() },
        ];
        let commits = [
            CommitOutcome::Created {
                oid: oid(),
                warnings: vec![process()],
            },
            CommitOutcome::NotCreated { failure: process() },
            CommitOutcome::OutcomeUnknown { failure: process() },
        ];
        let pushes = [
            PushOutcome::Pushed {
                remote: "origin".into(),
                remote_ref: RemoteSideRef::branch(&ValidatedBranchName::parse("main").unwrap()),
                oid: oid(),
                warnings: vec![process()],
            },
            PushOutcome::NotPushed { failure: process() },
            PushOutcome::OutcomeUnknown { failure: process() },
        ];
        let created = [
            PullRequestCreationOutcome::Created {
                url: key.repository.pull_request_url(key.number).parse().unwrap(),
                key,
                pull_request: None,
                normalization_warning: Some(Box::new(failure())),
            },
            PullRequestCreationOutcome::NotCreated { failure: failure() },
            PullRequestCreationOutcome::OutcomeUnknown { failure: failure() },
        ];
        let reviews = [
            Ok(ReviewAnswer::Started(ReviewMutationOutcome::NotApplied {
                failure: failure(),
            })),
            Ok(ReviewAnswer::Thread(ReviewMutationOutcome::NotApplied {
                failure: failure(),
            })),
            Ok(ReviewAnswer::Comment(ReviewMutationOutcome::NotApplied {
                failure: failure(),
            })),
            Ok(ReviewAnswer::Submitted(ReviewMutationOutcome::NotApplied {
                failure: failure(),
            })),
            Ok(ReviewAnswer::Done(ReviewMutationOutcome::OutcomeUnknown {
                failure: failure(),
            })),
            Ok(ReviewAnswer::Viewed(vec![
                (
                    "a".into(),
                    Ok(ReviewMutationOutcome::NotApplied { failure: failure() }),
                ),
                ("b".into(), Err(ReviewFailure::Process(failure()))),
            ])),
            Err(ReviewFailure::Process(failure())),
        ];
        let mut replies = vec![RepositoryReply::Discarded(Discarded {
            outcome: not_applied(),
            recovery: Some("kept".into()),
        })];
        replies.extend(mutations.map(RepositoryReply::Mutation));
        replies.extend(commits.map(RepositoryReply::Commit));
        replies.extend(pushes.map(RepositoryReply::Push));
        replies.extend(created.map(|outcome| RepositoryReply::PullRequestCreated(Ok(outcome))));
        replies.extend(reviews.map(RepositoryReply::Review));
        replies
    }

    #[test]
    fn every_reply_quotes_a_process_as_a_window_shows_it() {
        let printed = said(
            "To https://user:made-up@example.invalid/a.git\n! [rejected] main -> main\n",
            "remote: no\nfatal: unable to access 'https://user:made-up@example.invalid/a.git/'\n",
        );
        let shown = said(
            "To https://[redacted]@example.invalid/a.git\n! [rejected] main -> main\n",
            "remote: no\nfatal: unable to access 'https://[redacted]@example.invalid/a.git/'\n",
        );
        for (printed, shown) in replies(&printed).into_iter().zip(replies(&shown)) {
            assert_eq!(printed.without_credentials(), shown);
        }
    }

    #[test]
    fn every_reply_keeps_ordinary_output_as_it_was_printed() {
        let mut printed = said(
            "\x1b[31mlint\x1b[0m:\tsrc/main.rs\r\nWriting: 10%\rWriting: 100%\n\n",
            "To https://example.invalid/a.git\n! [rejected]\tmain -> main (fetch first)\nno end",
        );
        printed.stderr.extend(b"\nnot text: \xff\xfe\n");
        for reply in replies(&printed) {
            assert_eq!(reply.clone().without_credentials(), reply);
        }
    }
}
