use super::*;
use crate::{
    model::TerminalId,
    worktree_content::{IgnoredEntry, Inspection},
    worktree_deletion::{Deleted, Session},
};

fn inspected(change: impl FnOnce(&mut Review, &mut Inspection)) -> Review {
    let Answer::Reviewed(review) = Answer::clean() else {
        unreachable!()
    };
    let mut review = Arc::unwrap_or_clone(review);
    let Content::Inspected(mut inspection) = review.content.clone() else {
        unreachable!()
    };
    change(&mut review, &mut inspection);
    review.content = Content::Inspected(inspection);
    review
}

fn unsaved(change: impl FnOnce(&mut Inspection)) -> Review {
    inspected(|_, inspection| {
        inspection.verdict = Verdict::Unsaved {
            uncommitted: true,
            unreachable: false,
            beyond_snapshot: false,
        };
        change(inspection);
    })
}

fn subject() -> Subject {
    Subject {
        repository: "/repo/.git".into(),
        path: "/repo/.worktrees/feature".into(),
        device_main: None,
    }
}

#[test]
fn the_ordinary_merged_worktree_takes_one_line() {
    let merged = inspected(|review, inspection| {
        inspection.verdict = Verdict::Landed;
        review.merged_pull_request = Some(12);
        review.unpushed = Some(3);
        // Folders that tools fill again are not worth a line.
        inspection.ignored = vec![IgnoredEntry {
            path: "target".into(),
            directory: true,
        }];
    });
    assert_eq!(
        consequences(
            &merged,
            Telling::Alone {
                branch_offered: false
            }
        ),
        Consequences {
            kept: vec!["The branch feature is kept.".into()],
            lost: Vec::new(),
        }
    );
    // A group's list still says which are merged.
    assert_eq!(
        consequences(&merged, Telling::Listed).kept,
        ["Its work is merged in #12. The branch feature is kept."]
    );
}

/// The branch can go only once all of it is somewhere else, and goes unasked
/// only when its pull request merged at that very commit.
#[test]
fn a_landed_branch_can_go_with_its_worktree() {
    let landed = inspected(|_, inspection| {
        inspection.verdict = Verdict::Landed;
        inspection.landed_in = Some("refs/remotes/origin/main".into());
    });
    let merged = Review {
        merged_pull_request: Some(12),
        ..landed.clone()
    };
    let default = |landed_in: &str| {
        inspected(|review, inspection| {
            review.merged_pull_request = Some(12);
            inspection.verdict = Verdict::Landed;
            inspection.branch = Some("main".into());
            inspection.landed_in = Some(landed_in.into());
        })
    };
    let kept = inspected(|_, inspection| inspection.verdict = Verdict::CommitsKept);
    let dirty = unsaved(|_| {});
    fn choices(review: &Review) -> (Option<&str>, bool) {
        (landed_branch(review), deletes_branch_by_default(review))
    }
    assert_eq!(choices(&merged), (Some("feature"), true));
    assert_eq!(choices(&landed), (Some("feature"), false));
    assert_eq!(choices(&kept), (None, false));
    assert_eq!(choices(&dirty), (None, false));
    // The default branch is what others land on.
    for landed_in in ["refs/remotes/upstream/main", "refs/heads/main"] {
        assert_eq!(choices(&default(landed_in)), (None, false));
    }
    assert_eq!(
        choices(&default("refs/remotes/origin/team/main")),
        (Some("main"), true)
    );
    assert_eq!(
        consequences(
            &merged,
            Telling::Alone {
                branch_offered: true
            }
        )
        .kept,
        ["Its work is merged in #12."]
    );

    // A choice made about an earlier review never reaches a branch that has
    // commits of its own now.
    for (review, deletes) in [(landed, true), (kept, false), (dirty, false)] {
        let Some(Consent::Review { delete_branch, .. }) =
            Answer::Reviewed(Arc::new(review)).consent(true)
        else {
            panic!("a reviewed worktree can be confirmed")
        };
        assert_eq!(delete_branch, deletes);
    }
}

/// A review with `judgement`, of a worktree whose pull request merged unless
/// `change` says otherwise.
fn judged(
    judgement: Option<Judgement>,
    change: impl FnOnce(&mut Review, &mut Inspection),
) -> Review {
    inspected(|review, inspection| {
        review.merged_pull_request = Some(12);
        review.judgement = judgement;
        inspection.verdict = Verdict::Landed;
        change(review, inspection);
    })
}

/// Whatever speaks for the branch leaves it unticked and is said beside the
/// tick, a line each. Only the stash matters where the branch stays anyway.
#[test]
fn a_branch_somebody_may_miss_is_not_ticked() {
    const STASHED: &str = "It has changes stashed on its branch.";
    for (judgement, doubts, alone) in [
        (Some(Judgement::default()), vec![], None),
        (
            Some(Judgement {
                stash: Some("it has changes stashed on its branch".into()),
                base_of: Some(13),
                ..Judgement::default()
            }),
            vec![STASHED, "Open pull request #13 merges into its branch."],
            Some(STASHED),
        ),
        (
            Some(Judgement {
                elsewhere: Some("it landed in origin/part-1, not in the default branch".into()),
                ..Judgement::default()
            }),
            vec!["It landed in origin/part-1, not in the default branch."],
            None,
        ),
        (
            Some(Judgement {
                unread: Some("its pull requests haven't been read".into()),
                ..Judgement::default()
            }),
            vec!["Its pull requests haven't been read."],
            None,
        ),
        // A service that didn't look may not tick it either.
        (None, vec![UNJUDGED], None),
    ] {
        let merged = judged(judgement.clone(), |_, _| {});
        assert_eq!(landed_branch(&merged), Some("feature"));
        assert_eq!(deletes_branch_by_default(&merged), doubts.is_empty());
        assert_eq!(branch_doubts(&merged), doubts);
        let kept = |review: &Review, branch_offered| {
            consequences(review, Telling::Alone { branch_offered }).kept
        };
        assert_eq!(kept(&merged, true), ["Its work is merged in #12."]);

        let own = judged(judgement, |review, inspection| {
            review.merged_pull_request = None;
            inspection.verdict = Verdict::CommitsKept;
        });
        let said: Vec<_> = std::iter::once("The branch feature is kept.")
            .chain(alone)
            .collect();
        assert_eq!(kept(&own, false), said);
        assert_eq!(consequences(&own, Telling::Listed).kept, said);
        // A Delete pressed early waits until that was read.
        let unread = alone.is_some() || unjudged(&own);
        assert_eq!(nothing_to_show(&Answer::Reviewed(Arc::new(own))), !unread);
    }
}

/// What Git said of an error doesn't fill the dialog; cagents' own words before
/// it stay whole.
#[test]
fn a_doubt_takes_one_short_line() {
    let review = judged(
        Some(Judgement {
            stash: Some(format!(
                "the stash can't be read: fatal: a\nhint: {}",
                "b".repeat(500)
            )),
            ..Judgement::default()
        }),
        |_, _| {},
    );
    let doubts = branch_doubts(&review);
    let said = doubts[0].strip_prefix("The stash can't be read: ").unwrap();
    assert!(said.starts_with("fatal: a hint: b") && said.ends_with("b…"));
    assert!(said.chars().count() <= 121);
}

/// Names can be long, and what follows one says whether the work is safe.
#[test]
fn a_long_name_doesnt_cut_a_doubt_short() {
    let branch = "b".repeat(100);
    let project = format!("{}/{}", "o".repeat(39), "n".repeat(100));
    for (elsewhere, doubt) in [
        (
            format!("it landed in origin/{branch}, not in the default branch"),
            format!("It landed in origin/{branch}, not in the default branch."),
        ),
        (
            format!("its pull request merged into {project}, which is a fork"),
            format!("Its pull request merged into {project}, which is a fork."),
        ),
    ] {
        let judgement = Judgement {
            elsewhere: Some(elsewhere),
            ..Judgement::default()
        };
        assert_eq!(branch_doubts(&judged(Some(judgement), |_, _| {})), [doubt]);
    }
}

/// The project says which ignored folders tools fill again. Without its word,
/// none are.
#[test]
fn the_projects_own_list_tells_which_ignored_folders_matter() {
    let review = |judgement| {
        judged(judgement, |_, inspection| {
            inspection.verdict = Verdict::CommitsKept;
            inspection.ignored = ["node_modules/", "out/"]
                .map(|path| IgnoredEntry {
                    path: path.into(),
                    directory: true,
                })
                .into();
            inspection.ignored_total = 2;
        })
    };
    let listing = |names: Option<&[&str]>| {
        review(Some(Judgement {
            disposable: names.map(|names| names.iter().map(|name| (*name).to_owned()).collect()),
            ..Judgement::default()
        }))
    };
    let lost = |review: &Review| consequences(review, Telling::Listed).lost;
    const BOTH: &str = "Ignored files will be lost: node_modules/ and out/.";
    assert_eq!(
        lost(&listing(Some(&["out"]))),
        ["Ignored files will be lost: node_modules/."]
    );
    assert!(lost(&listing(Some(&["node_modules", "out"]))).is_empty());
    for unknown in [listing(None), review(None)] {
        assert_eq!(lost(&unknown), [BOTH]);
        assert_eq!(group_consequences([&unknown].into_iter(), 0).lost.len(), 1);
    }
}

#[test]
fn the_notice_says_what_became_of_the_branch() {
    let review = inspected(|_, inspection| inspection.verdict = Verdict::Landed);
    let delete = |deleted_branch: Option<&str>, branch_error: Option<&str>| {
        delete_reviewed(
            &subject(),
            &review,
            true,
            |request| {
                assert!(matches!(&request, Request::Delete(confirmed) if confirmed.delete_branch));
                Ok(Some(Reply::Deleted(Box::new(Deleted {
                    worktree: None,
                    snapshot: None,
                    deleted_branch: deleted_branch.map(Into::into),
                    branch_error: branch_error.map(Into::into),
                }))))
            },
            || panic!("an answer needs no second look"),
        )
        .unwrap()
        .branch
    };
    let said = |branch| report(&[], &gone("feature", branch), &[]).message;
    assert_eq!(
        said(delete(Some("feature"), None)),
        "Deleted worktree feature and its branch."
    );
    assert_eq!(
        said(delete(
            None,
            Some("Branch feature is checked out at /other")
        )),
        "Deleted worktree feature, but its branch was kept: \
         Branch feature is checked out at /other."
    );
    let lost = delete_reviewed(
        &subject(),
        &review,
        true,
        |_| Err(WorktreeDeletionError::Unanswered("connection lost".into())),
        || Ok(false),
    );
    let lost = lost.unwrap().branch;
    assert_eq!(lost, BranchOutcome::Unknown);
    assert_eq!(
        said(lost),
        "Deleted worktree feature, but cagents couldn't confirm that its branch was too."
    );
}

fn gone(label: &str, branch: BranchOutcome) -> Gone {
    Gone {
        project: ProjectId::new(),
        label: label.into(),
        branch,
        snapshot: None,
    }
}

/// Each report is of every deletion that finished so far, by name.
#[test]
fn the_notice_names_every_worktree_deleted_together() {
    use BranchOutcome::{Deleted, Kept, Unknown, Unstated};
    let said = |deleted: &[(&str, BranchOutcome)]| {
        let deleted: Vec<_> = deleted
            .iter()
            .map(|(label, branch)| gone(label, branch.clone()))
            .collect();
        let (latest, earlier) = deleted.split_last().unwrap();
        let notice = report(earlier, latest, &[]);
        assert_eq!(notice.key, Some(NoticeKey::WorktreesDeleted));
        notice.message
    };
    assert_eq!(said(&[("a", Kept)]), "Deleted worktree a; branch kept.");
    assert_eq!(
        said(&[("a", Kept), ("b", Kept), ("c", Kept)]),
        "Deleted 3 worktrees: a, b and c; branches kept."
    );
    assert_eq!(
        said(&[("a", Deleted), ("b", Deleted)]),
        "Deleted 2 worktrees and their branches: a and b."
    );
    assert_eq!(
        said(&[("a", Kept), ("b", Deleted)]),
        "Deleted 2 worktrees: a and b. 1 branch was deleted too."
    );
    // One on no branch had none to keep.
    assert_eq!(said(&[("a", Unstated)]), "Deleted worktree a.");
    assert_eq!(
        said(&[("a", Unstated), ("b", Kept)]),
        "Deleted 2 worktrees: a and b."
    );
    // Its own warning says that nobody knows.
    assert_eq!(
        said(&[("a", Unknown), ("b", Kept)]),
        "Deleted 2 worktrees: a and b."
    );
    let several = ["a", "b", "c", "d", "e"].map(|label| (label, Kept));
    assert_eq!(
        said(&several),
        "Deleted 5 worktrees: a, b, c and 2 more; branches kept."
    );
}

/// A worktree on no branch isn't said to have kept one, however its deletion
/// is learned of.
#[test]
fn a_deletion_tells_a_kept_branch_from_none() {
    let on = |branch: Option<&str>| {
        let branch = branch.map(str::to_owned);
        let missing = Review {
            content: Content::Missing {
                branch: branch.clone(),
                token: "token".into(),
            },
            ..inspected(|_, _| {})
        };
        [
            inspected(|_, inspection| inspection.branch = branch),
            missing,
        ]
    };
    for (branch, outcome) in [
        (Some("feature"), BranchOutcome::Kept),
        (None, BranchOutcome::Unstated),
    ] {
        for review in on(branch) {
            let answered = delete_reviewed(
                &subject(),
                &review,
                false,
                |_| {
                    Ok(Some(Reply::Deleted(Box::new(Deleted {
                        worktree: None,
                        snapshot: None,
                        deleted_branch: None,
                        branch_error: None,
                    }))))
                },
                || panic!("the answer says it is gone"),
            );
            assert_eq!(answered.unwrap().branch, outcome);
            let lost = delete_reviewed(
                &subject(),
                &review,
                false,
                |_| Err(WorktreeDeletionError::Unanswered("connection lost".into())),
                || Ok(false),
            );
            assert_eq!(lost.unwrap().branch, outcome);
        }
    }
}

#[test]
fn unsaved_work_is_named_with_where_it_goes() {
    let mut review = unsaved(|inspection| {
        inspection.staged = 1;
        inspection.modified = 2;
        inspection.untracked = 1;
        inspection.ignored = [".env", "a", "b", "c", "d"]
            .map(|path| IgnoredEntry {
                path: path.into(),
                directory: false,
            })
            .into();
    });
    review.unpushed = Some(1);
    assert_eq!(
        consequences(&review, Telling::Listed).kept,
        [
            "The branch feature is kept, with 1 commit not pushed.",
            "Saved in a Git snapshot first: 1 staged change, 2 changed files and 1 new file.",
        ]
    );
    assert_eq!(
        consequences(
            &review,
            Telling::Alone {
                branch_offered: false
            }
        ),
        Consequences {
            kept: vec![
                "The branch feature is kept, and the changes are saved in a Git snapshot.".into(),
            ],
            lost: vec!["Ignored files will be lost: .env, a, b and 2 more.".into()],
        }
    );
}

#[test]
fn what_no_snapshot_keeps_is_called_lost() {
    let review = unsaved(|inspection| {
        inspection.verdict = Verdict::Unsaved {
            uncommitted: true,
            unreachable: false,
            beyond_snapshot: true,
        };
        inspection.nested = vec!["vendor/tool".into()];
    });
    let said = consequences(&review, Telling::Listed);
    assert_eq!(
        said.lost,
        ["The Git repository inside it, vendor/tool, can't be saved and will be lost."]
    );
    assert_eq!(said.kept, ["The branch feature is kept."]);
    assert!(review.loses_content());
}

/// Content that no snapshot keeps goes only when the person was shown it.
#[test]
fn only_a_shown_loss_is_consent_to_discard() {
    for loses in [false, true] {
        let review = unsaved(|inspection| {
            inspection.verdict = Verdict::Unsaved {
                uncommitted: true,
                unreachable: false,
                beyond_snapshot: loses,
            };
        });
        let sent = delete_reviewed(
            &subject(),
            &review,
            false,
            |request| {
                assert!(
                    matches!(&request, Request::Delete(confirmed) if confirmed.discard == loses)
                );
                Ok(Some(Reply::Changed {
                    reason: "It changed.".into(),
                }))
            },
            || panic!("a refusal needs no second look"),
        );
        assert_eq!(sent, Err(Failure::reconfirm("It changed.")));
    }
}

/// An older device deletes the checkout it was asked about, not another that
/// took its path since.
#[test]
fn an_older_device_deletes_only_the_checkout_it_checked() {
    use crate::device_service::worktree_removal::CheckResult;
    let device = Subject {
        device_main: Some("/repo".into()),
        ..subject()
    };
    let identity = project_ui::tests::fixture_checkout_identity(&device.path, 91);
    let answer = review_with(
        &device,
        |_, _| Ok(None),
        |_, _| Ok(CheckResult::Removable(Some(identity.clone()))),
    );
    let Some(Consent::Device(consented)) = answer.consent(false) else {
        panic!("{answer:?}")
    };
    let delete = |reply: Result<(), String>, listed| {
        delete_on_older_device(
            &device,
            consented.as_deref(),
            |main, name, sent| {
                assert_eq!(
                    (main.as_path(), name.as_str()),
                    (Path::new("/repo"), "feature")
                );
                assert_eq!(sent.as_ref(), Some(&identity));
                reply
            },
            |_| listed,
        )
    };
    // It doesn't say whether the worktree was on a branch.
    let deleted = Done {
        branch: BranchOutcome::Unstated,
        ..Done::default()
    };
    assert_eq!(delete(Ok(()), Ok(false)), Ok(deleted.clone()));
    // A refusal stands even where Git no longer lists the path, and asks
    // again; a lost reply is settled by what Git lists.
    assert_eq!(
        delete(Err(WORKTREE_CHANGED.into()), Ok(false)),
        Err(Failure::reconfirm(WORKTREE_CHANGED))
    );
    assert_eq!(
        delete(Err("connection lost".into()), Ok(false)),
        Ok(deleted)
    );
    assert_eq!(
        delete(Err("connection lost".into()), Ok(true)),
        Err(Failure::retry("connection lost"))
    );
}

/// Commits it had moved away from are no unsaved work, whatever else the
/// deletion lost.
#[test]
fn commits_a_worktree_had_moved_away_from_are_not_called_unsaved() {
    use BranchOutcome::{Deleted, DeletionFailed, Kept};
    let saved = |label: &str, review: Review| {
        let saved = Saved::from_review(&review, Some("refs/snapshot".into()));
        (label.to_owned(), saved.unwrap())
    };
    let said = |deleted: &[(&str, BranchOutcome)], saved: &[(String, Saved)]| {
        let deleted: Vec<_> = deleted
            .iter()
            .map(|(label, branch)| gone(label, branch.clone()))
            .collect();
        let (latest, earlier) = deleted.split_last().unwrap();
        let notice = report(earlier, latest, saved);
        assert!(notice.details.unwrap().contains("work restore snapshot"));
        notice.message
    };
    let landed = || inspected(|_, inspection| inspection.verdict = Verdict::Landed);
    let nested = unsaved(|inspection| {
        inspection.verdict = Verdict::Unsaved {
            uncommitted: true,
            unreachable: false,
            beyond_snapshot: true,
        };
        inspection.nested = vec!["vendor/".into()];
    });
    let missing = Review {
        content: Content::Missing {
            branch: Some("feature".into()),
            token: "token".into(),
        },
        ..landed()
    };
    // Whether its snapshot has such commits or nothing, as an older daemon's
    // may, isn't known.
    assert_eq!(Saved::from_review(&nested, None), None);
    let nested = saved("feature", nested);
    assert!(!nested.1.unsaved());
    assert_eq!(
        said(&[("feature", Kept)], std::slice::from_ref(&nested)),
        "Deleted worktree feature. What Git could save of it is in a Git snapshot."
    );
    assert_eq!(
        said(
            &[("feature", Kept), ("other", Kept)],
            std::slice::from_ref(&nested)
        ),
        "Deleted 2 worktrees: feature and other. \
         What Git could save of feature is in a Git snapshot."
    );
    for other in [landed(), unsaved(|inspection| inspection.modified = 1)] {
        assert_eq!(
            said(
                &[("feature", Kept), ("other", Kept)],
                &[nested.clone(), saved("other", other)]
            ),
            "Deleted 2 worktrees: feature and other. \
             What Git could save of 2 of them is in Git snapshots."
        );
    }
    for review in [landed(), missing] {
        assert_eq!(Saved::from_review(&review, None), None);
        let saved = [saved("feature", review)];
        assert_eq!(
            said(&[("feature", Kept)], &saved),
            "Deleted worktree feature. Commits it had moved away from are in a Git snapshot."
        );
        assert_eq!(
            said(&[("feature", Deleted)], &saved),
            "Deleted worktree feature and its branch. \
             Commits it had moved away from are in a Git snapshot."
        );
        // Of several, it says whose they are.
        assert_eq!(
            said(&[("feature", Kept), ("other", Kept)], &saved),
            "Deleted 2 worktrees: feature and other. \
             Commits feature had moved away from are in a Git snapshot."
        );
        assert_eq!(
            said(&[("feature", DeletionFailed("it moved".into()))], &saved),
            "Deleted worktree feature, but its branch was kept: it moved."
        );
    }
    let both = [("a", Kept), ("b", Kept)];
    assert_eq!(
        said(&both, &[saved("a", landed()), saved("b", landed())]),
        "Deleted 2 worktrees: a and b. \
         Commits 2 of them had moved away from are in Git snapshots."
    );
    let changed = unsaved(|inspection| inspection.modified = 1);
    assert_eq!(
        said(&both, &[saved("a", landed()), saved("b", changed)]),
        "Deleted 2 worktrees: a and b. Work from 2 of them is in Git snapshots."
    );
}

/// Deletions finish together, so the notice says whose work was saved.
#[test]
fn the_notice_names_the_worktree_whose_work_was_saved() {
    let saved = |label: &str| {
        let review = unsaved(|inspection| inspection.modified = 1);
        let saved = Saved::from_review(&review, Some("refs/snapshot".into()));
        (label.to_owned(), saved.unwrap())
    };
    let (feature, other) = (
        gone("feature", BranchOutcome::Kept),
        gone("other", BranchOutcome::Kept),
    );
    assert_eq!(
        report(&[], &feature, &[saved("feature")]).message,
        "Deleted worktree feature. Unsaved changes are in a Git snapshot."
    );
    let earlier = std::slice::from_ref(&feature);
    assert_eq!(
        report(earlier, &other, &[saved("feature")]).message,
        "Deleted 2 worktrees: feature and other. \
         Unsaved changes from feature are in a Git snapshot."
    );
    assert_eq!(
        report(earlier, &other, &[saved("feature"), saved("other")]).message,
        "Deleted 2 worktrees: feature and other. \
         Unsaved work from 2 of them is in Git snapshots."
    );
}

#[test]
fn the_deletion_sends_what_was_shown() {
    let shown = Session {
        id: TerminalId::new(),
        kind: SessionKind::Chat,
        working: true,
    };
    let mut review = unsaved(|_| {});
    review.sessions = vec![shown];
    let done = delete_reviewed(
        &subject(),
        &review,
        false,
        |request| {
            let Request::Delete(confirmed) = request else {
                panic!("{request:?}")
            };
            assert_eq!(confirmed.token, "token");
            assert_eq!(confirmed.sessions, [shown]);
            assert!(!confirmed.discard, "nothing beyond a snapshot was shown");
            assert!(!confirmed.delete_branch);
            Ok(Some(Reply::Deleted(Box::new(Deleted {
                worktree: None,
                snapshot: None,
                deleted_branch: None,
                branch_error: None,
            }))))
        },
        || panic!("an answer needs no second look"),
    );
    assert_eq!(done, Ok(Done::default()));

    let changed = delete_reviewed(
        &subject(),
        &review,
        false,
        |_| {
            Ok(Some(Reply::Changed {
                reason: "It changed.".into(),
            }))
        },
        || panic!("a refusal needs no second look"),
    );
    assert_eq!(changed, Err(Failure::reconfirm("It changed.")));
}

/// A reason to keep the branch that came up after the review stops a deletion
/// that would take the branch. One the person saw doesn't, and neither does any
/// where the branch stays.
#[test]
fn a_stash_made_since_the_review_keeps_the_branch() {
    const STASHED: &str = "it has changes stashed on its branch";
    let review = |stash: Option<&str>| {
        let judgement = Judgement {
            stash: stash.map(Into::into),
            base_of: Some(13),
            ..Judgement::default()
        };
        judged(Some(judgement), |_, _| {})
    };
    // What became of it, and whether the daemon was asked to delete anything.
    let delete = |confirmed: &Review, now: Answer| {
        let mut asked = false;
        let done = delete_looking_again(
            &subject(),
            confirmed,
            true,
            || now,
            |_| {
                asked = true;
                Ok(Some(Reply::Deleted(Box::new(Deleted {
                    worktree: None,
                    snapshot: None,
                    deleted_branch: Some("feature".into()),
                    branch_error: None,
                }))))
            },
            || panic!("an answer needs no second look"),
        );
        (done.map(|done| done.branch), asked)
    };
    let (clean, stashed) = (review(None), review(Some(STASHED)));
    let reviewed = |review: &Review| Answer::Reviewed(Arc::new(review.clone()));
    let kept = |failure| (Err(failure), false);
    let deleted = (Ok(BranchOutcome::Deleted), true);
    assert_eq!(
        delete(&clean, reviewed(&stashed)),
        kept(Failure::reconfirm("It has changes stashed on its branch."))
    );
    assert_eq!(delete(&clean, reviewed(&clean)), deleted);
    assert_eq!(delete(&stashed, reviewed(&stashed)), deleted);
    assert_eq!(delete(&stashed, reviewed(&clean)), deleted);

    // Without a second look nobody knows, so nothing goes.
    let gone = Review {
        content: Content::Missing {
            branch: Some("feature".into()),
            token: "token".into(),
        },
        judgement: None,
        ..clean.clone()
    };
    assert_eq!(
        delete(&clean, reviewed(&gone)),
        kept(Failure::reconfirm(WORKTREE_CHANGED))
    );
    assert_eq!(
        delete(&clean, Answer::DeviceRemovable(None)),
        kept(Failure::reconfirm(OUTDATED_SERVICE))
    );
    assert_eq!(
        delete(&clean, Answer::Refused("Couldn't check.".into())),
        kept(Failure::retry("Couldn't check."))
    );

    let kept_branch = delete_looking_again(
        &subject(),
        &clean,
        false,
        || panic!("the branch stays, so nothing about it matters"),
        |request| {
            assert!(matches!(&request, Request::Delete(confirmed) if !confirmed.delete_branch));
            Err(WorktreeDeletionError::Refused("busy".into()))
        },
        || panic!("a refusal needs no second look"),
    );
    assert_eq!(kept_branch, Err(Failure::retry("busy")));
}

/// Clearing the way for a branch takes a record nothing else hangs on, and
/// never a folder or a session nobody was asked about.
#[test]
fn only_a_record_is_removed_to_free_its_branch() {
    let record = |sessions| {
        Answer::Reviewed(Arc::new(Review {
            content: Content::Missing {
                branch: Some("refs/heads/feature".into()),
                token: "missing".into(),
            },
            merged_pull_request: None,
            unpushed: None,
            sessions,
            judgement: None,
        }))
    };
    let path = Path::new("/my work");
    let listed = || Ok(true);
    let delete = |consent: &Consent| {
        assert!(matches!(
            consent,
            Consent::Review { review, delete_branch: false } if review.token() == Some("missing")
        ));
        Ok(Done::default())
    };
    let removed = remove_record(path, record(Vec::new()), delete, listed);
    assert_eq!(removed, Ok(Box::default()));
    assert_eq!(
        remove_record(
            path,
            record(Vec::new()),
            |_| Err(Failure::reconfirm("It changed.")),
            listed
        ),
        Err("It changed.".into())
    );

    let open = Session {
        id: TerminalId::new(),
        kind: SessionKind::Terminal,
        working: false,
    };
    for answer in [
        record(vec![open]),
        Answer::clean(),
        Answer::Refused("Git still keeps staged changes for it.".into()),
        Answer::DeviceRemovable(None),
    ] {
        let kept = remove_record(path, answer, |_| panic!("nothing may be deleted"), listed);
        assert!(kept.is_err(), "{kept:?}");
    }

    // Only the person can know whether its disk will be back.
    let disconnected = Answer::Reviewed(Arc::new(Review {
        content: Content::Disconnected {
            branch: Some("feature".into()),
            token: "missing".into(),
        },
        merged_pull_request: None,
        unpushed: None,
        sessions: Vec::new(),
        judgement: None,
    }));
    let kept = remove_record(
        path,
        disconnected,
        |_| panic!("nothing may be deleted"),
        listed,
    )
    .unwrap_err();
    assert!(kept.contains("a disk that isn't connected"), "{kept}");
    // The app's own deletion saves what the command drops.
    let (own, command) = (
        kept.find("in the Worktrees pane"),
        kept.find("\ngit worktree remove '/my work'\n"),
    );
    assert!(own.is_some() && own < command, "{kept}");
    assert!(kept.contains("on another device"), "{kept}");

    // A refusal counts as removed only if Git is known not to list it.
    let refused = |listed: Result<bool, String>| {
        remove_record(
            path,
            Answer::Refused("Git no longer records it.".into()),
            |_| panic!("nothing may be deleted"),
            || listed,
        )
    };
    assert_eq!(refused(Ok(false)), Ok(Box::default()));
    assert_eq!(
        refused(Err("No connection.".into())),
        Err("Git no longer records it.".into())
    );
}

/// A lost answer is a deletion only when Git no longer lists the worktree,
/// and then the notice still says to look for the snapshot.
#[test]
fn a_lost_answer_is_settled_by_what_git_lists() {
    let review = unsaved(|inspection| inspection.modified = 1);
    let settle = |listed: Result<bool, String>| {
        delete_reviewed(
            &subject(),
            &review,
            false,
            |_| Err(WorktreeDeletionError::Unanswered("connection lost".into())),
            || listed,
        )
    };
    let done = settle(Ok(false)).unwrap();
    let saved = done.saved.unwrap();
    assert_eq!(saved.refname, None);
    let notice = report(
        &[],
        &gone("feature", done.branch),
        &[("feature".into(), saved)],
    );
    assert!(
        notice
            .details
            .as_deref()
            .is_some_and(|details| details.contains("cagents work snapshots")),
        "{notice:?}"
    );
    for listed in [Ok(true), Err("unreachable".into())] {
        assert_eq!(settle(listed), Err(Failure::retry("connection lost")));
    }

    // One that was never sent deleted nothing, whatever Git lists.
    assert_eq!(
        delete_reviewed(
            &subject(),
            &review,
            false,
            |_| Err(WorktreeDeletionError::Unreachable("no service".into())),
            || panic!("nothing was sent"),
        ),
        Err(Failure::retry("no service"))
    );
}

/// A device from before reviews is asked the older question; this
/// computer's own service has to be restarted instead.
#[test]
fn a_service_from_before_reviews_is_asked_what_it_understands() {
    use crate::device_service::worktree_removal::CheckResult;
    let outdated = review_with(&subject(), |_, _| Ok(None), |_, _| panic!("not a device"));
    assert_eq!(outdated, Answer::Refused(OUTDATED_SERVICE.into()));

    let device = Subject {
        device_main: Some("/repo".into()),
        ..subject()
    };
    let answer = review_with(
        &device,
        |_, _| Ok(None),
        |main, name| {
            assert_eq!(
                (main.as_path(), name.as_str()),
                (Path::new("/repo"), "feature")
            );
            Ok(CheckResult::Removable(None))
        },
    );
    assert_eq!(answer.consent(false), Some(Consent::Device(None)));

    let refused = review_with(
        &device,
        |_, _| Ok(None),
        |_, _| Ok(CheckResult::Refused("it has uncommitted changes.".into())),
    );
    assert_eq!(
        refused,
        Answer::Refused(
            "the device won't delete this worktree. It has uncommitted changes.".into()
        )
    );
    assert_eq!(refused.consent(false), None);
}

/// The person was promised only what the review said would be saved.
#[test]
fn the_notice_says_how_to_get_back_what_was_saved() {
    let saved = |review: Review| Saved::from_review(&review, Some("refs/snapshot".into()));
    // A branch that wasn't deleted is worth a warning, not worth losing these.
    let kept = gone("feature", BranchOutcome::DeletionFailed("it moved".into()));
    let details = |saved: Saved| {
        // It is the only place that says so, so it waits to be read.
        assert!(stays(report(
            &[],
            &gone("feature", BranchOutcome::Kept),
            &[("feature".into(), saved.clone())],
        )));
        let notice = report(&[], &kept, &[("feature".into(), saved)]);
        assert!(notice.message.contains("its branch was kept"), "{notice:?}");
        notice.details.unwrap()
    };
    let detached = |files| {
        unsaved(|inspection| {
            inspection.verdict = Verdict::Unsaved {
                uncommitted: files > 0,
                unreachable: true,
                beyond_snapshot: false,
            };
            inspection.untracked = files;
        })
    };
    for files in [0, 1] {
        assert_eq!(
            details(saved(detached(files)).unwrap()),
            "To bring a worktree back, run:\nfeature: cagents work restore snapshot"
        );
    }
    assert!(!stays(report(
        &[],
        &gone("feature", BranchOutcome::Kept),
        &[]
    )));
}

/// A restored worktree lacks them, so their names are kept with the snapshot's:
/// first those a tool doesn't make again.
#[test]
fn what_was_saved_remembers_the_ignored_files_it_lacks() {
    let ignored = |entries: &[(&str, bool)], total| {
        let review = unsaved(|inspection| {
            inspection.modified = 1;
            inspection.ignored = entries
                .iter()
                .map(|(path, directory)| IgnoredEntry {
                    path: (*path).into(),
                    directory: *directory,
                })
                .collect();
            inspection.ignored_total = total;
        });
        Saved::from_review(&review, None).unwrap().ignored
    };
    assert_eq!(ignored(&[], 0), None);
    assert_eq!(
        ignored(&[("node_modules/", true), (".env", false)], 2).as_deref(),
        Some(".env and node_modules/")
    );
    assert_eq!(
        ignored(&[(".env", false)], 5).as_deref(),
        Some(".env and 4 more")
    );
}

/// Whatever the snapshot is for, a restored worktree lacks its ignored files.
#[test]
fn a_snapshot_of_commits_moved_away_from_remembers_the_ignored_files_too() {
    let landed = inspected(|_, inspection| {
        inspection.verdict = Verdict::Landed;
        inspection.ignored = vec![IgnoredEntry {
            path: ".env".into(),
            directory: false,
        }];
        inspection.ignored_total = 1;
    });
    let saved = |review: &Review| Saved::from_review(review, Some("refs/snapshot".into())).unwrap();
    let kept = saved(&landed);
    assert!(!kept.unsaved());
    assert_eq!(kept.ignored.as_deref(), Some(".env"));
    // A folder that was already gone had none to lose.
    let missing = Review {
        content: Content::Missing {
            branch: Some("feature".into()),
            token: "token".into(),
        },
        ..landed
    };
    assert_eq!(saved(&missing).ignored, None);
}

/// Whether the notice is still there however long nobody dismisses it.
fn stays(notice: TransientNotice) -> bool {
    let mut log = NoticeLog::default();
    log.record_at(notice, Instant::now());
    log.next_expiry().is_none()
}

/// A clean worktree that keeps a discarded file for Undo.
fn with_discards() -> Review {
    let mut review = inspected(|_, _| {});
    if let Content::Inspected(inspection) = review.content {
        review.content = Content::WithDiscards {
            inspection,
            discarded: "It keeps 1 discarded file for Undo, which would be lost with it.".into(),
        };
    }
    review
}

/// Nor may a Delete pressed before the review came in go ahead.
#[test]
fn discarded_files_kept_for_undo_are_told_as_lost() {
    let review = with_discards();
    for telling in [
        Telling::Listed,
        Telling::Alone {
            branch_offered: false,
        },
    ] {
        assert_eq!(
            consequences(&review, telling),
            Consequences {
                kept: vec!["The branch feature is kept.".into()],
                lost: vec![
                    "It keeps 1 discarded file for Undo, which would be lost with it.".into()
                ],
            }
        );
    }
    let answer = Answer::Reviewed(Arc::new(review));
    assert!(nothing_to_show(&Answer::clean()));
    assert!(!nothing_to_show(&answer));
    assert!(answer.consent(false).is_some());
}

/// The total never promises a branch to commits that have none, and never
/// passes over a folder that may only be on a disk that isn't connected.
#[test]
fn a_group_totals_what_each_member_loses() {
    let unpushed = |branch: Option<&str>| {
        inspected(|review, inspection| {
            inspection.branch = branch.map(Into::into);
            inspection.verdict = Verdict::Unsaved {
                uncommitted: false,
                unreachable: branch.is_none(),
                beyond_snapshot: false,
            };
            review.unpushed = Some(2);
        })
    };
    let ignoring = inspected(|_, inspection| {
        inspection.ignored = vec![IgnoredEntry {
            path: "notes.db".into(),
            directory: false,
        }];
    });
    let missing = Review {
        content: Content::Missing {
            branch: None,
            token: "token".into(),
        },
        ..ignoring.clone()
    };
    let total = |reviews: &[Review]| group_consequences(reviews.iter(), 0);
    assert_eq!(
        total(&[unpushed(Some("feature")), unpushed(None), ignoring]),
        Consequences {
            kept: vec![
                "1 of these worktrees has commits not pushed, which stay on its branch.".into(),
                "1 of these worktrees has unsaved work, which Git snapshots save first.".into(),
            ],
            lost: vec![
                "1 of these worktrees has ignored files that will be lost, named above.".into()
            ],
        }
    );
    let stash = Judgement {
        stash: Some("it has changes stashed on its branch".into()),
        ..Judgement::default()
    };
    assert_eq!(
        total(&[
            judged(Some(stash), |_, _| {}),
            judged(None, |_, _| {}),
            judged(None, |_, _| {})
        ])
        .kept,
        ["1 of these worktrees has a stash to check, named above."]
    );
    assert_eq!(
        total(&[with_discards()]).lost,
        [
            "1 of these worktrees has discarded files that Undo can't put back afterwards, named above."
        ]
    );
    assert_eq!(
        total(&[missing.clone(), missing.clone()]).lost,
        [
            "The folders of 2 of these worktrees aren't there. If you moved one or its disk isn't \
             connected, cancel."
        ]
    );
    assert_eq!(
        group_consequences([].into_iter(), 2).lost,
        ["2 of these worktrees have work still open as a candidate, named above."]
    );
    assert!(
        consequences(&missing, Telling::Listed)
            .lost
            .iter()
            .any(|said| said.contains("disk isn't connected, cancel"))
    );
    let disconnected = Review {
        content: Content::Disconnected {
            branch: None,
            token: "token".into(),
        },
        ..missing
    };
    assert!(
        consequences(&disconnected, Telling::Listed)
            .lost
            .iter()
            .any(|said| said.starts_with("It may be on a disk that isn't connected."))
    );
}

#[test]
fn working_agents_are_named_where_this_window_can() {
    assert_eq!(stopped_agents(&[], 0), None);
    let said = |names: &[&str], working| stopped_agents(names, working).unwrap();
    assert_eq!(
        said(&[], 1),
        "1 agent is still working and will be stopped."
    );
    assert_eq!(
        said(&["Raise the limits"], 3),
        "3 agents are still working and will be stopped: Raise the limits and 2 more."
    );
}

/// The daemon refuses more removals at once than it can reserve, so a large
/// selection has to take turns.
#[tokio::test]
async fn a_large_selection_takes_turns() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let turns = tokio::sync::Semaphore::new(2);
    let (running, most) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let work = || {
        let (running, most) = (Arc::clone(&running), Arc::clone(&most));
        in_turn(&turns, move || {
            most.fetch_max(running.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(20));
            running.fetch_sub(1, Ordering::SeqCst);
        })
    };
    for done in cosmic::iced::futures::future::join_all((0..8).map(|_| work())).await {
        done.unwrap();
    }
    assert_eq!(most.load(Ordering::SeqCst), 2);
}

/// The person can't delete a worktree while it is locked, and a creation that
/// was interrupted leaves its own lock behind.
#[test]
fn only_a_lock_an_interrupted_creation_left_is_cleared_for_a_deletion() {
    use crate::repository::{BaseRevision, ValidatedBranchName, WorktreeOperationState};
    let root = tempfile::tempdir().unwrap();
    let repository = root.path().canonicalize().unwrap().join("repo");
    std::fs::create_dir(&repository).unwrap();
    let git = |arguments: &[&str]| {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(&repository)
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
            ])
            .args(["-c", "commit.gpgsign=false"])
            .args(arguments)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    git(&["init", "-b", "main"]);
    git(&["commit", "--allow-empty", "-m", "base"]);
    let store = StateStore::open(
        root.path().join("state.sqlite"),
        crate::model::BootId::new("abandoned-lock-test"),
    )
    .unwrap();
    let subject = Subject {
        repository: repository.clone(),
        path: repository.join("worktrees/feature"),
        device_main: None,
    };
    let creation = crate::model::OperationId::new();
    let (progress, _progress) = async_channel::bounded(8);
    let report = RepositoryService::system("git").create_worktree_journaled(
        &store,
        &CreateWorktreeRequest {
            resolution_warnings: Vec::new(),
            setup_intent: None,
            repository: repository.clone(),
            managed_root: repository.join("worktrees"),
            managed_ignore_root: None,
            destination: subject.path.clone(),
            branch: ValidatedBranchName::parse("feature").unwrap(),
            base: BaseRevision::LocalBranch(ValidatedBranchName::parse("main").unwrap()),
            track: false,
            replaces_missing: false,
            operation_id: creation,
        },
        1,
        &CancellationToken::new(),
        &progress,
    );
    assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");

    let path = subject.path.to_str().unwrap();
    let marker = repository.join(".git/worktrees/feature/locked");
    let review = |_: &Subject| {
        if marker.exists() {
            Answer::Reviewed(Arc::new(inspected(|_, inspection| {
                inspection.verdict = Verdict::Blocked(Blocker::Locked);
            })))
        } else {
            Answer::clean()
        }
    };
    let ask = || {
        review_unlocked(&subject, review, |subject| {
            clear_abandoned_lock(subject, &store)
        })
    };

    git(&["worktree", "lock", "--reason", "on a removable disk", path]);
    assert!(ask().refusal().is_some());
    assert!(marker.exists());
    git(&["worktree", "unlock", path]);

    // As the creation leaves it when it stops before unlocking.
    let reason = format!("cagents:{creation}");
    git(&["worktree", "lock", "--reason", &reason, path]);
    let journaled = store
        .journaled_worktree_operation(creation)
        .unwrap()
        .unwrap();
    let mut locked = journaled.payload.clone();
    locked["outcome"]["worktree"]["lock"] = serde_json::json!({ "locked": true, "reason": reason });
    store
        .update_operation(creation, &journaled.payload, &locked, journaled.status)
        .unwrap();
    assert_eq!(ask().refusal(), None);
    assert!(!marker.exists());
}

/// Two candidates filed from one worktree: it can go with both, and not with
/// one alone, while a person who chose the worktree itself is told of them.
#[test]
fn an_open_candidate_keeps_its_worktree_from_the_dismissal_of_another() {
    use crate::candidates::State;
    let candidate = |title: &str, worktree: &str| Candidate {
        id: CandidateId::new_v4(),
        title: title.into(),
        description: String::new(),
        project: "/repo/.git".into(),
        worktree: worktree.into(),
        branch: "feature".into(),
        base_branch: "refs/heads/main".into(),
        author: None,
        created_ms: 100,
        updated_ms: 100,
        state: State::Open,
        channel: None,
        last_viewed_ms: None,
        worktree_gone: false,
        session_ended: false,
    };
    // Where `Answer::clean` was reviewed.
    let open = [
        candidate("Use a cache", "/repo/feature"),
        candidate("Drop the cache", "/repo/feature"),
        candidate("Elsewhere", "/repo/feature-2"),
    ];
    let judged =
        |answer, cause: &Cause| beside_candidates(answer, &subject(), cause, || Ok(open.to_vec()));
    let [first, second, _] = open.each_ref().map(|candidate| candidate.id);

    let (kept, _) = judged(Answer::clean(), &Cause::Dismissal(vec![first]));
    assert_eq!(kept.consent(false), None);
    let refusal = kept.refusal().unwrap();
    assert!(
        refusal.contains("“Drop the cache” is still open"),
        "{refusal}"
    );
    let both = Cause::Dismissal(vec![first, second]);
    assert_eq!(judged(Answer::clean(), &both), (Answer::clean(), None));

    let (answer, told) = judged(Answer::clean(), &Cause::Chosen);
    assert_eq!(answer, Answer::clean(), "the person decides");
    let told = told.unwrap();
    assert!(told.contains("“Use a cache” and 1 more"), "{told}");
    assert!(!told.contains("Dismiss"), "{told}");

    // One filed from a repository inside the worktree is another project's.
    let nested = Candidate {
        project: "/repo/.git/modules/sub".into(),
        ..candidate("Fix the submodule", "/repo/feature/sub")
    };
    let inside = || Ok(vec![nested.clone()]);
    let (kept, _) = beside_candidates(Answer::clean(), &subject(), &both, inside);
    let refusal = kept.refusal().unwrap();
    assert!(refusal.contains("“Fix the submodule”"), "{refusal}");

    // What already refuses is said as it is.
    let refused = Answer::Refused("It is locked.".into());
    assert_eq!(judged(refused.clone(), &both), (refused, None));
    // What can't be ruled out keeps it from a dismissal alone.
    let unknown =
        |cause| beside_candidates(Answer::clean(), &subject(), cause, || Err("offline".into())).0;
    assert_eq!(unknown(&Cause::Chosen), Answer::clean());
    assert!(matches!(unknown(&both), Answer::Kept(reason) if reason.contains("offline")));

    // Right before the deletion those dismissed are closed, so whatever is
    // open then counts, whether it was filed since the review or its own
    // dismissal failed.
    let consent = Answer::clean().consent(false).unwrap();
    let ensure =
        |cause, open: Vec<Candidate>| ensure_unshared(&subject(), &consent, cause, || Ok(open));
    assert_eq!(ensure(&both, vec![open[2].clone()]), Ok(()));
    let failure = ensure(&both, vec![open[1].clone()]).unwrap_err();
    assert!(
        failure.reason.contains("“Drop the cache” is still open"),
        "{failure:?}"
    );
    let failure = ensure(&both, vec![nested.clone()]).unwrap_err();
    assert!(
        failure.reason.contains("“Fix the submodule”"),
        "{failure:?}"
    );
    // A disk that went away since the dismissal may come back.
    let missing = Consent::Review {
        review: Arc::new(Review {
            content: Content::Missing {
                branch: None,
                token: "token".into(),
            },
            merged_pull_request: None,
            unpushed: None,
            sessions: Vec::new(),
            judgement: None,
        }),
        delete_branch: false,
    };
    let used = Candidate {
        worktree: subject().path,
        ..open[1].clone()
    };
    let failure = ensure_unshared(&subject(), &missing, &both, || Ok(vec![used])).unwrap_err();
    assert!(failure.reason.contains("“Drop the cache”"), "{failure:?}");
    assert_eq!(ensure(&Cause::Chosen, open.to_vec()), Ok(()));
    let failure =
        ensure_unshared(&subject(), &consent, &both, || Err("offline".into())).unwrap_err();
    assert!(failure.reason.contains("offline"), "{failure:?}");
}
