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
        agreed_command: None,
        trigger_source: None,
        trigger_id: None,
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
            billed: Some(true),
            unlisted: Some("Codex doesn't list high effort.".into()),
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
        // One saved before there was such a note has none.
        let mut before = serde_json::to_value(&firing).unwrap();
        before["account"]
            .as_object_mut()
            .unwrap()
            .remove("unlisted");
        let before: Firing = serde_json::from_value(before).unwrap();
        assert_eq!((before.unlisted(), before.id), (None, firing.id));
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

/// A window tells these two pauses apart by their words, which a daemon of
/// another version may have sent.
#[test]
fn the_pauses_a_window_knows_by_their_words_keep_them() {
    for (cause, words) in [
        (
            LifecycleCause::PrecheckInterrupted,
            "cagents can't tell whether its first command has ended. Restart the computer it runs on, then enable the automation again.",
        ),
        (
            LifecycleCause::ReleaseBlocked,
            "Its last run is over, but its chat is still open. End that chat, then enable the automation again.",
        ),
    ] {
        assert_eq!(cause.why_paused(None), Some(words));
    }
}

/// The doubts about a folder are read back from these words, by clients from
/// a refusal and by the daemon from runs saved before. Reworded, the words
/// here must still be recognized.
#[test]
fn what_is_said_of_a_folder_in_doubt_is_read_back() {
    const UNCONFIRMED: &str = "cagents can't tell whether its folder is still the same one, which can happen after a restart. If it's the right folder, confirm it to let the automation run.";
    const DIFFERENT: &str = "A different folder is now where its folder was. If it's the right folder, confirm it to let the automation run.";
    const UNUSABLE: &str = "cagents couldn't use its folder: it may have been moved, deleted or replaced. Check it under Edit and save it again, then enable the automation.";
    const REPLACED: &str =
        "Automation target was replaced; review and save its target again before running";
    let mut firing = counted_wire_firing();
    for (words, saved, doubt) in [
        (
            UNCONFIRMED,
            "folder_unconfirmed",
            StartProblem::FolderUnconfirmed,
        ),
        (DIFFERENT, "folder_different", StartProblem::FolderDifferent),
    ] {
        assert_eq!(serde_json::to_value(doubt).unwrap(), saved);
        assert_eq!(
            LifecycleCause::StartPaused.why_paused(Some(doubt)),
            Some(words)
        );
        for private in ["device", "inode", "fingerprint", "target"] {
            assert!(!words.contains(private));
        }
        let refusal = format!("Couldn't change automations.\n{words}");
        assert_eq!(StartProblem::folder_doubt(&refusal), Some(doubt));
        assert!(!StartProblem::was_folder_doubt(&refusal));
        assert!(StartProblem::blames_folder(words));
        firing.diagnostic = Some(words.into());
        assert_eq!(firing.folder_doubt(), Some(doubt));
        firing.diagnostic = Some(format!("The first command printed: {words}"));
        assert_eq!(firing.folder_doubt(), None);
    }

    assert_eq!(
        serde_json::to_value(StartProblem::Folder).unwrap(),
        "folder"
    );
    assert_eq!(StartProblem::Folder.why_paused(), UNUSABLE);
    assert_eq!(StartProblem::folder_doubt(UNUSABLE), None);
    assert!(StartProblem::blames_folder(UNUSABLE));
    assert!(!StartProblem::blames_folder(
        StartProblem::Account.why_paused()
    ));

    // An earlier version didn't tell the two apart, nor record either.
    assert!(StartProblem::was_folder_doubt(REPLACED));
    firing.diagnostic = Some(REPLACED.into());
    for stopped_by in [None, Some(StartProblem::Folder)] {
        firing.stopped_by = stopped_by;
        assert_eq!(
            firing.start_problem(),
            Some(StartProblem::FolderUnconfirmed)
        );
    }
    firing.diagnostic = Some("Automation target cannot be used: not found".into());
    assert_eq!(firing.start_problem(), Some(StartProblem::Folder));
    assert_eq!(
        CONFIRM_ENABLING,
        "Confirm unattended execution before enabling this automation"
    );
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
                billed: None,
                unlisted: None,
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

#[test]
fn bot_trigger_summary_handles_multibyte_utf8_and_redacts_list_shell_commands() {
    let command = "wacli-ai poll --filter '🤖 café 🚀 日本語テスト 1234567890'";
    let when = When::ShellCommand {
        command: command.to_owned(),
        interval_seconds: 60,
        timeout_seconds: 30,
    };
    let summary = when.trigger_summary();
    assert!(summary.starts_with("Every 1m · "));
    assert!(summary.ends_with('…'));

    let redacted = when.list_redacted();
    assert_eq!(
        redacted,
        When::ShellCommand {
            command: String::new(),
            interval_seconds: 60,
            timeout_seconds: 30,
        }
    );
    assert_eq!(redacted.trigger_summary(), "Shell command · every 1m");
}

#[test]
fn external_trigger_validation_and_project_agnostic_scope_rules() {
    assert!(
        ExternalTrigger {
            input: Some("ok".into()),
            source: Some("wacli-ai".into()),
        }
        .validate()
        .is_ok()
    );
    assert!(
        ExternalTrigger {
            input: Some("ok".into()),
            source: Some("bad\nsource".into()),
        }
        .validate()
        .is_err()
    );
    assert!(
        ExternalTrigger {
            input: Some("x".repeat(MAX_TRIGGER_INPUT_BYTES + 1)),
            source: None,
        }
        .validate()
        .is_err()
    );

    let def = Definition {
        name: "Watcher".into(),
        prompt: "Check prompts".into(),
        command: None,
        agent: crate::agent_execution::Spec {
            provider: crate::agent::Provider::Claude,
            account: None,
            target: crate::agent_execution::Target {
                repository: std::path::PathBuf::new(),
                directory: std::path::PathBuf::new(),
                placement: None,
            },
            surface: crate::agent_execution::Surface::Chat,
            model: None,
            permission_mode: None,
            reasoning_effort: None,
        },
        account_chosen: false,
        when: When::PermissionPrompt {
            scope: PromptScope::Project,
        },
        session_mode: SessionMode::Reuse,
        reuse_minutes: None,
        precheck: None,
        visibility: None,
        builtin: None,
        bot: BotOptions {
            pinned: true,
            project_agnostic: true,
            ..Default::default()
        },
    };
    assert!(
        def.validate().is_err(),
        "project-agnostic bots cannot scope events to a single project"
    );
}
