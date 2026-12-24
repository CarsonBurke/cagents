use super::*;

fn counted_wire_firing() -> Firing {
    Firing {
        id: Uuid::new_v4(),
        automation: Uuid::new_v4(),
        name: "First snapshot".into(),
        revision: 7,
        trigger: Trigger::Scheduled {
            occurrence: Occurrence {
                due_ms: 6_000_000,
                local: "1970-01-01T01:40".into(),
            },
        },
        state: FiringState::Skipped,
        release_pending: false,
        cancel_requested: false,
        created_ms: 60_000,
        started_ms: None,
        finished_ms: Some(6_000_000),
        agent: None,
        run: None,
        skip: Some(SkipReason::Overlap),
        diagnostic: None,
        skipped_occurrences: Some(SkippedOccurrences {
            count: 100,
            first_occurrence_ms: 60_000,
            last_occurrence_ms: 6_000_000,
        }),
        account: None,
        said: None,
        stopped_by: None,
        command: None,
    }
}
#[test]
fn counted_skip_range_roundtrips_json_and_matched_shared_wire() {
    let firing = counted_wire_firing();
    assert_eq!(
        serde_json::from_value::<Firing>(serde_json::to_value(&firing).unwrap()).unwrap(),
        firing
    );
    assert_eq!(
        postcard::from_bytes::<Firing>(&postcard::to_allocvec(&firing).unwrap()).unwrap(),
        firing
    );
}
#[test]
fn published_legacy_firing_json_defaults_to_no_count_not_a_fabricated_interval() {
    let mut firing = counted_wire_firing();
    firing.skip = Some(SkipReason::MissedDeadline);
    firing.skipped_occurrences = None;
    let mut legacy = serde_json::to_value(&firing).unwrap();
    legacy
        .as_object_mut()
        .unwrap()
        .remove("skipped_occurrences");
    assert_eq!(serde_json::from_value::<Firing>(legacy).unwrap(), firing);
}

#[test]
fn the_account_a_run_went_to_is_saved_but_leaves_the_positional_layout_alone() {
    use crate::{account::routing::UsageGap, commands::RoutingReason};
    let without = counted_wire_firing();
    for (reason, says) in [
        (
            AccountReason::Chosen,
            "Ran on Spare, the account this automation names.",
        ),
        (
            AccountReason::Routed(RoutingReason::MissingUsage {
                gap: UsageGap::Missing,
            }),
            "Ran on Spare: no usage reported yet to compare.",
        ),
    ] {
        let used = RunAccount {
            account: "claude/system".parse().unwrap(),
            reason,
            instead_of: None,
        };
        let firing = Firing {
            account: Some(used),
            said: Some("Labelled 4 issues.".into()),
            stopped_by: Some(StartProblem::Folder),
            ..without.clone()
        };
        let described = firing.describe_account(|_| "Spare".into());
        assert_eq!(described.as_deref(), Some(says));
        let saved = serde_json::to_string(&firing).unwrap();
        assert_eq!(serde_json::from_str::<Firing>(&saved).unwrap(), firing);
        let sent = postcard::to_allocvec(&firing).unwrap();
        assert_eq!(sent, postcard::to_allocvec(&without).unwrap());
        assert_eq!(postcard::from_bytes::<Firing>(&sent).unwrap(), without);
    }
}

#[test]
fn what_stopped_a_run_in_a_newer_version_still_reads() {
    let mut saved = serde_json::to_value(counted_wire_firing()).unwrap();
    saved["stopped_by"] = "something_newer".into();
    let firing: Firing = serde_json::from_value(saved).unwrap();
    assert_eq!(firing.stopped_by, Some(StartProblem::Other));
}

#[test]
fn a_run_says_in_one_sentence_which_account_it_went_to_and_why() {
    use crate::{account::routing::ScoredWindow, commands::RoutingReason};
    let says = |state, safe, because: Option<Option<LeftBecause>>| {
        let firing = Firing {
            state,
            account: Some(RunAccount {
                account: "codex/system".parse().unwrap(),
                reason: AccountReason::Routed(RoutingReason::Capacity {
                    remaining_basis_points: 6_000,
                    committed_basis_points: 0,
                    risk_basis_points: 0,
                    risk_window: ScoredWindow::Weekly,
                    safe,
                    reset_ms: None,
                }),
                instead_of: because.map(|because| LeftAccount {
                    account: "claude/system".parse().unwrap(),
                    because,
                }),
            }),
            ..counted_wire_firing()
        };
        firing
            .describe_account(|id| {
                if id.as_str() == "codex/system" {
                    "Work".into()
                } else {
                    "Personal".into()
                }
            })
            .unwrap()
    };
    let ended = FiringState::Succeeded;
    assert_eq!(
        says(ended, true, Some(Some(LeftBecause::Usage))),
        "Ran on Work with 60% left when it started, because Personal was out of usage."
    );
    assert_eq!(
        says(FiringState::Running, true, Some(Some(LeftBecause::SignIn))),
        "Running on Work with 60% left when it started, because Personal was signed out."
    );
    assert_eq!(
        says(ended, false, Some(None)),
        "Ran on Work with 60% left when it started, because Personal could take no more work."
    );
    assert_eq!(
        says(FiringState::Accepted, true, None),
        "On Work with 60% left when it started, which would most likely have gone unused."
    );
    assert_eq!(
        says(ended, false, None),
        "Ran on Work with 60% left when it started. Every account may run out, and this one holds up the least work."
    );
}
