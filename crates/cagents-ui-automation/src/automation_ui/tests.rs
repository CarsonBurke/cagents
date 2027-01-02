use super::test_support::*;
use super::*;
use crate::chat::Model;

/// The places offered in a window with one project, and whose events each is.
const WATCHED: [(Place, PromptScope); 2] = [
    (Place::OwnFolder, PromptScope::Everywhere),
    (Place::Project(0), PromptScope::Project),
];

#[test]
fn a_row_answering_in_every_project_names_no_single_project() {
    let label = |when| {
        let mut answering = automation();
        answering.definition.when = when;
        cagents_ui_kit::bot::place(&answering.summary(None)).into_owned()
    };
    assert_eq!(
        label(When::PermissionPrompt {
            scope: PromptScope::Everywhere,
        }),
        "Every project"
    );
    let own = label(When::PermissionPrompt {
        scope: PromptScope::Project,
    });
    assert_eq!(own, label(automation().definition.when));
    assert_ne!(own, "Every project");
    assert_eq!(
        label(When::PullRequestMerged {
            scope: PromptScope::Everywhere,
        }),
        "Every project"
    );
}

#[test]
fn an_automation_a_merge_starts_edits_and_saves_as_one() {
    for (place, scope) in WATCHED {
        let (mut state, _) = editing(None, None);
        state.update(Action::Trigger(PULL_REQUEST_MERGED));
        state.update(Action::Place(place));
        let draft = state.draft.as_ref().unwrap();
        assert!(draft.runs_on_merges());
        assert!(!draft.answers_prompts());
        let saved = draft.definition(&state.models, &[]).unwrap();
        assert_eq!(saved.when, When::PullRequestMerged { scope });

        // Saved and edited again, it still starts on merges.
        state.update(Action::CancelEdit);
        state.selected.as_mut().unwrap().definition = saved.clone();
        state.update(Action::Edit);
        let draft = state.draft.as_ref().unwrap();
        assert!(draft.runs_on_merges());
        assert_eq!(draft.definition(&state.models, &[]).unwrap(), saved);
    }
}

#[test]
fn an_automation_on_the_steward_queue_edits_and_saves_as_one() {
    for (place, scope) in WATCHED {
        let (mut state, _) = editing(None, None);
        // Neither has a place in a run about one item in its own worktree.
        state.update(Action::Keep(REUSE_TIMES.len()));
        state.update(Action::Precheck(true));
        state.update(Action::Trigger(STEWARD_QUEUE));
        state.update(Action::Place(place));
        let draft = state.draft.as_ref().unwrap();
        let first = draft.definition(&state.models, &[]).unwrap();
        assert_eq!(first.when, When::StewardQueue { scope, at_once: 1 });
        assert_eq!(first.session_mode, SessionMode::Fresh);
        assert_eq!(first.precheck, None);

        state.update(Action::AtOnce(2));
        // More than there may be is no choice.
        state.update(Action::AtOnce(MAX_AT_ONCE as usize));
        let draft = state.draft.as_ref().unwrap();
        let saved = draft.definition(&state.models, &[]).unwrap();
        assert_eq!(saved.when, When::StewardQueue { scope, at_once: 3 });

        // Read back from what was saved.
        state.draft = None;
        state.selected.as_mut().unwrap().definition = saved.clone();
        state.update(Action::Edit);
        let draft = state.draft.as_ref().unwrap();
        assert!(draft.stewards());
        assert_eq!(draft.definition(&state.models, &[]).unwrap(), saved);
    }
}

#[test]
fn automation_draft_dirty_baseline_tracks_values_and_restored_edits() {
    for existing in [None, Some(automation())] {
        let mut draft = Draft::new(&[], &[], existing.as_ref());
        assert!(!draft.dirty());
        draft.launch.custom = !draft.launch.custom;
        draft
            .prompt
            .perform(text_editor::Action::Move(text_editor::Motion::DocumentEnd));
        assert!(
            !draft.dirty(),
            "chooser and caret do not change saved values"
        );
        let original = draft.name.clone();
        draft.name.push_str(" revised");
        assert!(draft.dirty());
        draft.name = original;
        assert!(!draft.dirty(), "editing back to the baseline is clean");
        draft.timeout = "invalid timeout".into();
        assert!(draft.dirty(), "invalid input is still unsaved work");
    }
}
/// What the window saved comes back in the form it was written in, and goes
/// when it is discarded.
#[test]
fn what_was_written_in_an_automation_comes_back_with_its_form() {
    let reopened = |written: &State| {
        let saved = serde_json::to_string(&written.unsent()).unwrap();
        let mut state = State {
            targets: written.targets.clone(),
            accounts: written.accounts.clone(),
            ..State::default()
        };
        state.restore_unsent(serde_json::from_str(&saved).unwrap());
        assert_eq!(
            state.unsent(),
            written.unsent(),
            "kept until its form opens"
        );
        state
    };
    let write = |state: &mut State| {
        state.update(Action::Field(Field::Name, "Morning review".into()));
        state.update(Action::Schedule(3));
        state.update(Action::Weekday(4));
        state.update(Action::Keep(REUSE_TIMES.len()));
    };
    let mut state = State::default();
    state.update(Action::New);
    assert!(state.unsent().is_empty(), "nothing is written yet");
    write(&mut state);
    let written = state.draft.as_ref().unwrap().values();
    let mut state = reopened(&state);
    state.update(Action::New);
    assert!(state.draft.as_ref().unwrap().values() == written);
    assert_eq!(state.unsent().len(), 1);
    state.update(Action::CancelEdit);
    let asked = state.discard_generation;
    state.update(Action::DiscardDraft(asked));
    assert!(state.unsent().is_empty());

    // An edit comes back to its own automation, against the revision and the
    // definition it was written on: a later one is not replaced unasked.
    let (mut state, existing) = editing(None, None);
    write(&mut state);
    let written = state.draft.as_ref().unwrap().values();
    let base = state.draft.as_ref().unwrap().base;
    let mut selected = state.selected.clone().unwrap();
    let mut state = reopened(&state);
    state.update(Action::New);
    assert!(!state.draft_dirty(), "a new one is another form");
    state.update(Action::CancelEdit);
    selected.revision += 1;
    selected.definition.prompt.push_str(" And say so.");
    state.selected = Some(selected);
    state.update(Action::Edit);
    let draft = state.draft.as_ref().unwrap();
    assert!(draft.values() == written);
    assert_eq!(draft.base, base);
    assert_eq!(draft.saved.as_deref(), Some(&existing.definition));
}
/// JSON can't name every path, and one it can't must not keep the rest of what
/// is written from being saved.
#[test]
fn an_edit_of_an_automation_whose_path_cant_be_saved_is_kept_without_it() {
    use std::os::unix::ffi::OsStringExt;

    let (mut state, mut existing) = editing(None, None);
    state.update(Action::CancelEdit);
    let directory = std::ffi::OsString::from_vec(b"/fixture/\xff".to_vec());
    existing.definition.agent.target.directory = directory.into();
    state.targets[0].target = existing.definition.agent.target.clone();
    state.selected = Some(existing.clone());
    state.update(Action::Edit);
    state.update(Action::Field(Field::Name, "Renamed".into()));
    let draft = state.draft.as_ref().unwrap();
    assert_eq!(draft.saved.as_deref(), Some(&existing.definition));

    let left = state.unsent();
    assert_eq!(left[0].name, "Renamed");
    assert_eq!(left[0].target, None);
    assert_eq!(left[0].saved, None);
    let kept = serde_json::to_string(&left).unwrap();
    assert_eq!(
        serde_json::from_str::<Vec<crate::automations::UnsentAutomation>>(&kept).unwrap(),
        left
    );
}
#[test]
fn the_name_written_for_a_new_automation_is_seen_when_it_comes_back() {
    for name in ["Morning review", ""] {
        let mut state = State::default();
        state.update(Action::New);
        state.update(Action::Field(Field::Name, name.into()));
        state.update(Action::Schedule(3));
        let left = state.unsent();
        let mut state = State::default();
        state.restore_unsent(left);
        state.update(Action::New);
        let draft = state.draft.as_ref().unwrap();
        assert_eq!(draft.name, name);
    }
}
/// A project and an account that aren't offered any more are chosen again
/// before the form can be saved: no other takes their place, however often the
/// window goes.
#[test]
fn what_was_written_for_a_project_that_is_gone_goes_to_no_other() {
    let (mut state, existing) = editing(None, None);
    state.update(Action::CancelEdit);
    state.update(Action::New);
    state.update(Action::Field(Field::Name, "Morning review".into()));
    let draft = state.draft.as_mut().unwrap();
    draft.provider = provider_index(Provider::Codex).unwrap();
    draft.account = DraftAccount::Listed(0);
    let account = existing.definition.agent.account.clone();
    let mut left = state.unsent();
    assert_eq!(left[0].account, account);
    assert_eq!(left[0].target, Some(existing.definition.agent.target));
    let mut elsewhere = state.targets.clone();
    elsewhere[0].target.directory = "/elsewhere".into();
    for _ in 0..2 {
        let mut state = State {
            targets: elsewhere.clone(),
            ..State::default()
        };
        state.restore_unsent(left);
        state.update(Action::New);
        let draft = state.draft.as_ref().unwrap();
        assert_eq!(draft.name, "Morning review");
        assert_eq!(draft.target, None);
        assert!(draft.account == DraftAccount::Gone);
        assert!(draft.definition(&state.models, &[]).is_err());
        left = state.unsent();
        assert_eq!(left[0].account, account);
    }
}
#[test]
fn automation_draft_navigation_requires_generation_fenced_discard() {
    let mut state = State::default();
    state.update(Action::New);
    state.update(Action::Field(Field::Name, "Keep this draft".into()));
    let selected = Uuid::new_v4();
    assert!(state.update(Action::Select(selected)).is_none());
    assert!(state.draft_dialog_open());
    let old = state.discard_generation;
    state.update(Action::Field(Field::Name, "ignored under modal".into()));
    assert_eq!(state.draft.as_ref().unwrap().name, "Keep this draft");
    state.update(Action::KeepDraft(old));
    assert!(!state.draft_dialog_open());
    assert!(state.draft_dirty());
    state.update(Action::CancelEdit);
    let current = state.discard_generation;
    state.update(Action::DiscardDraft(old));
    assert!(state.draft_dialog_open());
    assert!(state.has_draft());
    state.update(Action::DiscardDraft(current));
    assert!(!state.has_draft());
    state.update(Action::New);
    assert!(
        state.update(Action::Select(selected)).is_some(),
        "untouched New may be replaced"
    );
    assert!(!state.has_draft());
}
/// A pass whose first read fails waits before trying again, though the
/// read after it succeeds; a pass that reads everything clears the wait.
#[test]
fn a_pass_with_a_failed_read_backs_off_though_a_later_read_succeeds() {
    let mut state = State {
        selected: Some(automation()),
        ..State::default()
    };
    for (failures, show) in [
        (1, Err("The daemon is busy".to_owned())),
        (2, Err("The daemon is busy".to_owned())),
    ] {
        state.changed();
        let Some(Effect::Request { sequence, .. }) = state.update(Action::Tick) else {
            panic!("the open automation is read");
        };
        let Some(Effect::Request {
            sequence: list,
            request: Request::List { .. },
        }) = state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(show),
        })
        else {
            panic!("the list beside it is read after it");
        };
        assert_eq!(
            state.read_failures(),
            failures - 1,
            "the pass is unfinished"
        );
        state.update(Action::Received {
            sequence: list,
            result: std::sync::Arc::new(Ok(Response::Listed(vec![
                state.selected.as_ref().unwrap().summary(None),
            ]))),
        });
        assert_eq!(state.read_failures(), failures);
        assert!(state.read_owed(), "what failed is read again");
    }
    let mut sequence = match state.update(Action::Tick) {
        Some(Effect::Request { sequence, .. }) => sequence,
        _ => panic!("the open automation is read again"),
    };
    let automation = state.selected.clone().unwrap();
    let mut result = Ok(Response::Automation(Box::new(automation.clone())));
    while let Some(Effect::Request {
        sequence: next,
        request,
    }) = state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(result),
    }) {
        sequence = next;
        result = Ok(match request {
            Request::List { .. } => Response::Listed(vec![automation.summary(None)]),
            Request::History { .. } => Response::History(crate::automations::HistoryPage {
                firings: Vec::new(),
                next: None,
            }),
            Request::Audit { .. } => Response::Audit(crate::automations::LifecyclePage {
                events: Vec::new(),
                next: None,
                earlier_events_unavailable: false,
            }),
            request => panic!("unexpected read {request:?}"),
        });
    }
    assert_eq!(state.read_failures(), 0);
    assert!(!state.read_owed());
}

#[test]
fn a_change_is_read_once_nothing_holds_it_back() {
    let mut state = State::default();
    assert!(!state.read_owed());
    state.changed();
    assert!(state.read_owed());
    let Some(Effect::Request { sequence, .. }) = state.update(Action::Tick) else {
        panic!("the change is read");
    };
    assert!(!state.read_owed(), "a read is in flight");
    // The person's own read sets the background one aside, which is
    // owed again once theirs is done.
    let Some(Effect::Request {
        sequence: theirs, ..
    }) = state.update(Action::ReadList)
    else {
        panic!("the list is read");
    };
    assert_ne!(sequence, theirs);
    assert!(!state.read_owed());
    state.update(Action::Received {
        sequence: theirs,
        result: std::sync::Arc::new(Ok(Response::Listed(Vec::new()))),
    });
    assert!(state.read_owed());
    assert_eq!(state.read_failures(), 0);
    // An open editor holds the read back until it closes.
    state.update(Action::New);
    assert!(state.has_draft() && !state.read_owed());
    state.update(Action::CancelEdit);
    assert!(state.read_owed());
}

#[test]
fn an_automation_opened_before_the_list_reads_the_list_after_it() {
    let mut state = State::default();
    let opened = automation();
    let id = opened.id;
    state.read_list_later();
    assert!(matches!(
        state.update(Action::Select(id)),
        Some(Effect::Request { request: Request::Show { id: shown }, .. }) if shown == id
    ));
    assert!(!state.read_owed(), "the automation's own read goes first");
    state.pending = None;
    state.selected = Some(opened.clone());
    assert!(state.read_owed(), "then the list's");
    assert!(matches!(
        state.update(Action::Tick),
        Some(Effect::Request {
            request: Request::List { after: None, .. },
            ..
        })
    ));
    let Some((sequence, Pending::RefreshList)) = state.pending else {
        panic!("the list is read in the background")
    };
    state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Ok(Response::Listed(vec![opened.summary(None)]))),
    });
    assert_eq!(state.selected.as_ref().map(|shown| shown.id), Some(id));
    assert!(!state.read_owed(), "everything shown was read");
    assert!(matches!(
        state.update(Action::Tick),
        Some(Effect::Request {
            request: Request::Show { .. },
            ..
        })
    ));

    // Opened from elsewhere again, beside a list already read, nothing
    // more is read than the automation itself.
    state.pending = None;
    state.read_list_later();
    assert!(!state.read_owed());
}
#[test]
fn automation_draft_edit_and_new_replacement_preserve_work_until_confirmed() {
    let mut state = State {
        selected: Some(automation()),
        ..Default::default()
    };
    state.update(Action::Edit);
    assert!(!state.draft_dirty());
    state.update(Action::Field(Field::Name, "Edited definition".into()));
    for next in [Action::New, Action::Edit] {
        state.update(next);
        assert_eq!(state.draft.as_ref().unwrap().name, "Edited definition");
        assert!(state.draft_dialog().is_some());
        state.update(state.keep_draft_action().unwrap());
    }
    state.update(Action::New);
    let generation = state.discard_generation;
    state.update(Action::DiscardDraft(generation));
    assert_eq!(state.draft.as_ref().unwrap().name, "");
    assert!(!state.draft_dirty());
}
#[test]
fn automation_draft_close_cannot_discard_an_inflight_save() {
    let mut state = State::default();
    state.update(Action::New);
    state.update(Action::Field(Field::Name, "Unsaved".into()));
    state.pending = Some((7, Pending::Save));
    assert!(state.draft_close_blocker().unwrap().contains("save"));
    assert!(!state.can_discard_draft());
    assert!(!state.discard_draft_before_close());
    state.update(Action::Received {
        sequence: 7,
        result: std::sync::Arc::new(Err("Save failed".into())),
    });
    assert!(!state.can_discard_draft(), "it may have been saved");
    not_made(&mut state);
    assert!(state.draft_dirty());
    assert!(state.can_discard_draft());
    assert!(state.discard_draft_before_close());
    assert!(state.draft_close_blocker().is_none());
}

#[test]
fn run_activation_supersedes_startup_reads_and_ignores_their_late_replies() {
    let mut state = State::default();
    let Some(Effect::Request { sequence: old, .. }) = state.update(Action::Refresh) else {
        panic!("startup list request expected");
    };
    assert!(state.can_open_run());
    let run = crate::model::RunId::new();
    let Some(Effect::Request { sequence, request }) = state.update(Action::InspectRun(run)) else {
        panic!("exact notification run request expected");
    };
    assert!(matches!(request, Request::ShowRun { run: requested } if requested == run));
    assert_ne!(sequence, old);
    state.update(Action::Received {
        sequence: old,
        result: std::sync::Arc::new(Ok(Response::Listed(Vec::new()))),
    });
    assert!(matches!(state.pending, Some((current, Pending::ViewRun(_))) if current == sequence));
}

/// Fails the read in flight for `why`.
fn fail_read(state: &mut State, why: &str) {
    let (sequence, _) = state.pending.expect("something is read");
    state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Err(why.into())),
    });
}

#[test]
fn a_run_that_could_not_be_read_is_tried_again_by_its_own_button() {
    use crate::ui_controls::accessibility_probe::press_control;

    let names = |state: &State| {
        let mut names = buttons(state, 900.0);
        names.retain(|(name, _)| name == "Try again");
        names
    };
    let once = [("Try again".to_owned(), true)];
    let noticed = crate::model::RunId::new();
    let listed = history_firing(100, crate::automations::FiringState::Succeeded);
    for opens in [Action::InspectRun(noticed), Action::Run(listed.id)] {
        // The history loads, or fails for the same reason or another.
        for history in [
            Ok(vec![listed.clone()]),
            Err("offline"),
            Err("history is locked"),
        ] {
            let mut state = State::default();
            state.update(opens.clone());
            assert!(names(&state).is_empty());
            fail_read(&mut state, "offline");
            assert_eq!(names(&state), once);

            state.update(Action::Tick);
            assert!(matches!(
                state.pending,
                Some((_, Pending::RefreshHistory { scope: None }))
            ));
            assert_eq!(names(&state), once);
            match history {
                Ok(firings) => {
                    let (sequence, _) = state.pending.unwrap();
                    state.update(Action::Received {
                        sequence,
                        result: std::sync::Arc::new(Ok(Response::History(
                            crate::automations::HistoryPage {
                                firings,
                                next: None,
                            },
                        ))),
                    });
                    assert_eq!(state.history.len(), 1);
                }
                Err(why) => fail_read(&mut state, why),
            }
            assert_eq!(names(&state), once);

            let pressed = press_control(|| state.view(), "Try again");
            let [again] = &pressed[..] else {
                panic!("one press, one action");
            };
            let Some(Effect::Request { request, .. }) = state.update(again.clone()) else {
                panic!("the run is read again");
            };
            match (&opens, request) {
                (Action::InspectRun(run), Request::ShowRun { run: asked }) => {
                    assert_eq!(*run, asked);
                }
                (Action::Run(id), Request::ShowFiring { id: asked }) => assert_eq!(*id, asked),
                _ => panic!("the same run is read"),
            }
            assert_eq!(state.error, None);
            assert!(names(&state).is_empty());

            // The keyboard goes on from the button it pressed, which was
            // gone while the run was read.
            assert_eq!(state.take_focus(), None);
            fail_read(&mut state, "offline");
            assert_eq!(names(&state), once);
            assert_eq!(state.take_focus(), Some(retry_run_button_id()));
        }
    }

    // One that is no longer kept can't be read however often it is tried.
    let mut state = State::default();
    state.update(Action::InspectRun(noticed));
    fail_read(&mut state, crate::automations::RUN_DETAILS_EXPIRED);
    assert!(state.error.is_some());
    assert!(names(&state).is_empty());

    // What fails next is not the run, and doesn't offer it.
    let mut state = State::default();
    state.update(Action::InspectRun(noticed));
    fail_read(&mut state, "offline");
    state.update(Action::AllHistory);
    fail_read(&mut state, "offline");
    assert_eq!(names(&state), [("Try again".to_owned(), true)]);
}

#[test]
fn run_activation_does_not_discard_edits_consent_or_mutations() {
    let run = crate::model::RunId::new();
    let folder = FolderPress {
        automation: Uuid::new_v4(),
        revision: 1,
        doubt: StartProblem::FolderDifferent,
        shown_command: None,
        resumes: true,
    };
    for pending in [
        Pending::Save,
        Pending::Mutate,
        Pending::CheckFolder(folder),
        Pending::SaveFolder(folder),
        Pending::ResumeFolder(folder),
        Pending::OpenRun,
    ] {
        let mut state = State {
            pending: Some((1, pending)),
            ..State::default()
        };
        assert!(!state.can_open_run());
        assert!(state.update(Action::InspectRun(run)).is_none());
        assert!(state.pending.is_some());
    }
    let mut state = State {
        selected: Some(automation()),
        ..State::default()
    };
    state.update(Action::Remove);
    assert!(!state.can_open_run());
    assert!(state.update(Action::InspectRun(run)).is_none());
    assert!(state.confirmation.is_some());
    state.update(Action::Edit);
    assert!(!state.can_open_run());
    assert!(state.update(Action::InspectRun(run)).is_none());
    assert!(state.draft.is_some());
}

#[test]
fn refreshing_choices_preserves_the_open_drafts_launch_selection() {
    for surface in [Surface::Chat, Surface::Terminal] {
        let mut existing = automation();
        existing.definition.agent.surface = surface;
        let account = AccountChoice {
            label: "Original account".into(),
            id: existing.definition.agent.account.clone().unwrap(),
            provider: Provider::Claude,
            new_chats: false,
            left: None,
        };
        let target = TargetChoice {
            project: "Fixture".into(),
            label: "Original target".into(),
            main: true,
            target: existing.definition.agent.target.clone(),
            defaults: BTreeMap::new(),
            own: BTreeSet::new(),
            may_leave: Arc::default(),
        };
        let mut state = State {
            selected: Some(existing.clone()),
            ..State::default()
        };
        state.set_choices(vec![target], vec![account], Models::default());
        state.update(Action::Edit);
        // A refresh may remove or reorder the live catalog while the editor
        // is open; its numeric selections must retain their original meaning.
        state.set_choices(Vec::new(), Vec::new(), Models::default());
        let draft = state.draft.as_ref().unwrap();
        let unchanged = draft.definition(&Models::default(), &[]).unwrap();
        assert!(unchanged.saved_as(&existing.definition));
        assert_eq!(draft.accounts[0].label, "Original account");
        assert_eq!(draft.targets[0].label, "Original target");
        assert!(state.accounts.is_empty());
        assert!(state.targets.is_empty());
        // Renaming changes only the name; the surface is not an edit.
        state.update(Action::Field(Field::Name, "Renamed review".into()));
        let renamed = state
            .draft
            .as_ref()
            .unwrap()
            .definition(&Models::default(), &[])
            .unwrap();
        assert_eq!(renamed.name, "Renamed review");
        assert_eq!(renamed.agent, existing.definition.agent);
    }
}

#[test]
fn editing_invalidates_a_queued_automation_confirmation() {
    let mut state = State {
        selected: Some(automation()),
        ..State::default()
    };
    state.update(Action::Remove);
    let old = state.confirmation.as_ref().unwrap().generation;
    state.update(Action::Edit);
    state.update(Action::Field(Field::Name, "New launch".into()));
    assert!(state.update(Action::Confirm(old)).is_none());
    assert!(state.pending.is_none());
    assert_eq!(state.draft.as_ref().unwrap().name, "New launch");
}

/// What the page's own button for `action` does, as drawn now.
fn pressed(state: &State, action: BotAction) -> Action {
    let open = state.selected.as_ref().expect("a page is open");
    action.on_page(open).expect("its button can be pressed")
}

fn history_firing(created_ms: u64, state: crate::automations::FiringState) -> Firing {
    Firing {
        id: Uuid::new_v4(),
        automation: Uuid::new_v4(),
        name: "Example".into(),
        revision: 1,
        trigger: crate::automations::Trigger::Manual {
            request: Uuid::new_v4(),
        },
        state,
        release_pending: false,
        cancel_requested: false,
        created_ms,
        started_ms: None,
        finished_ms: None,
        agent: None,
        run: None,
        skip: None,
        diagnostic: None,
        skipped_occurrences: None,
        account: None,
        said: None,
        stopped_by: None,
        command: None,
        agreed_command: None,
        trigger_source: None,
        trigger_id: None,
    }
}

/// A run waiting for an agent slot reads as waiting, not queued to
/// start, in its history row and its title, and its request says what
/// holds it.
#[test]
fn a_run_waiting_for_an_agent_slot_reads_as_waiting() {
    use crate::automations::FiringState;
    let diagnostic = "Waiting for an agent slot: 3 of the 3 agent runs allowed at once are active or unconfirmed.";
    let mut waiting = history_firing(100, FiringState::Accepted);
    waiting.diagnostic = Some(diagnostic.into());
    assert_eq!(
        firing_state_label(&waiting, &Calendar::now()),
        "Waiting for an agent slot"
    );
    let mut queued = waiting.clone();
    queued.run = Some(crate::model::RunId::new());
    queued.diagnostic = None;
    assert_eq!(firing_state_label(&queued, &Calendar::now()), "Queued");

    let automation = test_support::automation();
    waiting.automation = automation.id;
    let mut state = State {
        rows: vec![automation.summary(None)].into(),
        selected: Some(automation),
        ..Default::default()
    };
    let Some(Effect::Request { sequence, .. }) = state.update(pressed(&state, BotAction::Run))
    else {
        panic!("run request expected")
    };
    state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Ok(Response::Firing(waiting.clone().into()))),
    });
    assert_eq!(
        state.notice.as_deref(),
        Some(format!("Run requested. {diagnostic}").as_str())
    );
    // The list row beside it says the same, not "Queued".
    assert_eq!(
        cagents_ui_kit::bot::last_label(&state.rows[0]),
        Some("Waiting for an agent slot")
    );

    // One that waits for its chat says no more than that.
    use crate::automations::{CHAT_AT_WORK, CHAT_RUNS_COMMAND};
    for (cause, label) in [
        (CHAT_AT_WORK, "Waiting for its chat"),
        (CHAT_RUNS_COMMAND, "Waiting for a command in its chat"),
    ] {
        waiting.diagnostic = Some(format!("Trying again: {cause}"));
        let Some(Effect::Request { sequence, .. }) = state.update(pressed(&state, BotAction::Run))
        else {
            panic!("run request expected")
        };
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::Firing(waiting.clone().into()))),
        });
        assert_eq!(state.notice, Some(format!("Run requested: {label}")));
    }
}

/// A run its account stopped says so beside its automation too, though it
/// already started.
#[test]
fn a_run_waiting_for_its_account_reads_as_waiting() {
    use crate::automations::FiringState;
    let automation = test_support::automation();
    let mut waiting = history_firing(100, FiringState::Accepted);
    waiting.automation = automation.id;
    waiting.run = Some(crate::model::RunId::new());
    waiting.diagnostic = Some("Waiting for usage: Personal is out until 14:30.".into());
    assert_eq!(
        firing_state_label(&waiting, &Calendar::now()),
        "Waiting for usage"
    );
    let mut state = State {
        rows: vec![automation.summary(None)].into(),
        ..Default::default()
    };
    state.refresh_last_outcome(&waiting, true);
    assert_eq!(
        cagents_ui_kit::bot::last_label(&state.rows[0]),
        Some("Waiting for usage")
    );

    // Only a run started by hand can wait while the automation is paused.
    state.rows[0].enabled = false;
    let row = &state.rows[0];
    let standing = cagents_ui_kit::bot::Standing::of(row, Default::default(), None);
    let facts = cagents_ui_kit::bot::facts(row, &standing, &Calendar::now());
    assert!(
        facts.contains("Waiting for usage · Started by hand"),
        "{facts}"
    );

    waiting.diagnostic = None;
    state.refresh_last_outcome(&waiting, true);
    assert_eq!(
        cagents_ui_kit::bot::last_label(&state.rows[0]),
        Some("Queued")
    );
}

/// A row has room to name the first trigger and count the others. A search
/// finds each of them.
#[test]
fn a_row_counts_its_other_triggers_and_is_found_by_each() {
    use cagents_ui_kit::bot::{Query, Standing, facts, trigger_words};
    let mut bot = automation();
    bot.definition.when = When::PullRequestMerged {
        scope: PromptScope::Everywhere,
    };
    let said = |bot: &Automation| {
        let row = bot.summary(None);
        facts(
            &row,
            &Standing::of(&row, Default::default(), None),
            &Calendar::now(),
        )
    };
    assert!(said(&bot).ends_with("When a pull request merges"));
    bot.definition.bot.extra_triggers = vec![When::PermissionPrompt {
        scope: PromptScope::Everywhere,
    }];
    assert!(said(&bot).ends_with("When a pull request merges · +1 trigger"));
    bot.definition.bot.extra_triggers.extend([
        When::External {
            label: Some("wacli-ai".into()),
        },
        shell_trigger("curl example.com"),
        automation().definition.when,
    ]);
    assert!(said(&bot).ends_with("When a pull request merges · +4 triggers"));

    let row = bot.summary(None);
    let words = trigger_words(&row);
    let schedule = automation().definition.when.trigger_summary();
    for search in [
        "pull request merged",
        "asks for permission",
        "wacli",
        "shell command",
        &schedule,
    ] {
        assert!(Query::new(search).finds([&*words], []), "{search}: {words}");
    }
    // Lists carry no commands, a trigger's among them.
    assert!(!words.contains("curl"));
    assert!(!serde_json::to_string(&row).unwrap().contains("curl"));
}

/// The times skipped for a run are newer than it, and would hide that it goes
/// on, and then how it ended.
#[test]
fn a_time_skipped_for_a_run_does_not_hide_how_the_run_stands() {
    use crate::automations::{FiringState, SkipReason};
    let automation = test_support::automation();
    let mut state = State {
        rows: vec![automation.summary(None)].into(),
        ..Default::default()
    };
    let mut skipped = history_firing(200, FiringState::Skipped);
    skipped.automation = automation.id;
    skipped.skip = Some(SkipReason::Overlap);
    let mut run = history_firing(100, FiringState::Running);
    run.automation = automation.id;
    for outcome in [FiringState::Running, FiringState::Failed] {
        run.state = outcome;
        state.refresh_last_outcome(&skipped, true);
        state.refresh_last_outcome(&run, true);
        assert_eq!(state.rows[0].last_state, Some(outcome));
    }
}

/// Which of several runs under way needs the person, only the list knows.
#[test]
fn a_newer_run_does_not_hide_that_another_of_the_steward_queue_needs_you() {
    use crate::automations::{FiringState, PromptScope, When};
    let mut automation = test_support::automation();
    automation.definition.when = When::StewardQueue {
        scope: PromptScope::Project,
        at_once: 2,
    };
    automation.active_firing = Some(Uuid::new_v4());
    let mut state = State {
        rows: vec![automation.summary(Some(FiringState::Waiting))].into(),
        ..Default::default()
    };
    let mut run = history_firing(100, FiringState::Running);
    run.automation = automation.id;
    state.refresh_last_outcome(&run, true);
    assert_eq!(state.rows[0].last_state, Some(FiringState::Waiting));

    state.rows[0].active_firing = None;
    run.state = FiringState::Failed;
    state.refresh_last_outcome(&run, true);
    assert_eq!(state.rows[0].last_state, Some(FiringState::Failed));
}

#[test]
fn coalesced_skips_keep_one_history_identity_and_show_the_range_in_detail() {
    use crate::automations::{
        FiringState, HistoryPage, Occurrence, SkipReason, SkippedOccurrences,
    };

    for (count, last) in [(None, 60_000), (Some(1), 60_000), (Some(3), 180_000)] {
        let owner = automation();
        let mut firing = history_firing(60_000, FiringState::Skipped);
        firing.automation = owner.id;
        firing.name = owner.definition.name.clone();
        // Created a minute after it was due, so the row's time is the
        // due time rather than the creation time.
        firing.trigger = crate::automations::Trigger::Scheduled {
            occurrence: Occurrence {
                due_ms: 120_000,
                local: "fixture-first".into(),
            },
        };
        firing.created_ms = 180_000;
        firing.skip = Some(SkipReason::Capacity);
        firing.diagnostic = Some("At capacity; try later".into());
        firing.skipped_occurrences = count.map(|count| SkippedOccurrences {
            count,
            first_occurrence_ms: 60_000,
            last_occurrence_ms: last,
        });
        let cursor = HistoryCursor {
            created_ms: firing.created_ms,
            id: firing.id,
        };
        let mut state = State {
            calendar: Some(Calendar::new(
                "1970-01-02T00:00:00Z".parse().unwrap(),
                jiff::tz::TimeZone::UTC,
            )),
            ..State::default()
        };
        let Some(Effect::Request {
            sequence,
            request: Request::History { id: None, .. },
        }) = state.update(Action::AllHistory)
        else {
            panic!("read the real history page");
        };
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::History(HistoryPage {
                firings: vec![firing.clone()],
                next: Some(cursor.clone()),
            }))),
        });
        assert_eq!(state.history.len(), 1);
        assert_eq!(state.history[0].id, firing.id);
        assert_eq!(state.history_next, Some(cursor.clone()));
        let expected_state = match count {
            Some(1) => "Skipped · 1 occurrence · Yesterday at 00:01",
            Some(_) => "Skipped · 3 occurrences · Yesterday, 00:01 – 00:03",
            None => "Skipped",
        };
        let row = match count {
            Some(_) => format!("Daily review · Scheduled · {expected_state}"),
            None => format!("Daily review · Yesterday at 00:02 · Scheduled · {expected_state}"),
        };
        for width in [300.0, 900.0] {
            let history = Outline::of(&state, width, 700.0);
            history.text("Daily review");
            history.part(expected_state);
            assert!(buttons(&state, width).contains(&(
                format!("{row}. {}", crate::automations::SkipReason::Capacity.why()),
                true
            )));
            assert!(buttons(&state, width).contains(&("Older runs".to_owned(), true)));
        }
        let Some(Effect::Request {
            sequence,
            request: Request::ShowFiring { id },
        }) = state.update(Action::Run(firing.id))
        else {
            panic!("the existing history identity opens its exact detail");
        };
        assert_eq!(id, firing.id);
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::Detail(Box::new(RunDetail {
                chat_detached: false,
                prompt: None,
                definition: owner.definition,
                firing,
                agent: None,
                run: None,
            })))),
        });
        let detail = Outline::of(&state, 900.0, 700.0);
        detail.text(&format!("Daily review · {expected_state}"));
        detail.text("At capacity; try later");
        assert_eq!(state.history_next, Some(cursor));
        assert!(state.pending.is_none());
    }
    let empty = State {
        section: Section::RunHistory,
        history_status: HistoryStatus::Loaded,
        ..Default::default()
    };
    let history = Outline::of(&empty, 900.0, 700.0);
    history.text("No runs yet");
    let selected = State {
        selected: Some(automation()),
        history_status: HistoryStatus::Loaded,
        ..Default::default()
    };
    Outline::of(&selected, 900.0, 700.0).text("No runs yet");
}

#[test]
fn latest_outcome_follows_history_without_older_details_overwriting_it() {
    use crate::automations::{FiringState, HistoryPage};
    let selected = automation();
    let mut state = State {
        rows: vec![selected.summary(None)].into(),
        selected: Some(selected.clone()),
        ..Default::default()
    };
    let mut latest = history_firing(100, FiringState::Accepted);
    latest.automation = selected.id;
    for outcome in [
        FiringState::Accepted,
        FiringState::Running,
        FiringState::Succeeded,
    ] {
        latest.state = outcome;
        let Some(Effect::Request { sequence, .. }) = state.update(Action::History) else {
            panic!("history request expected");
        };
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::History(HistoryPage {
                firings: vec![latest.clone()],
                next: None,
            }))),
        });
        assert_eq!(state.rows[0].last_state, Some(outcome));
    }
    let mut older = history_firing(1, FiringState::Failed);
    older.automation = selected.id;
    state.refresh_last_outcome(&older, false);
    assert_eq!(state.rows[0].last_state, Some(FiringState::Succeeded));
    // Even an authoritative newest page can include older firings too.
    state.refresh_last_outcome(&older, true);
    assert_eq!(state.rows[0].last_state, Some(FiringState::Succeeded));
    let Some(Effect::Request { sequence, .. }) = state.update(Action::History) else {
        panic!("history request expected");
    };
    state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Err("offline".into())),
    });
    assert_eq!(state.rows[0].last_state, Some(FiringState::Succeeded));
}

fn history_page(firings: Vec<Firing>, more: bool) -> crate::automations::HistoryPage {
    let next =
        more.then(|| history_cursor(history_key(firings.last().expect("nonempty cursor page"))));
    crate::automations::HistoryPage { firings, next }
}

#[test]
fn newer_runs_join_the_loaded_history_and_update_last_outcome() {
    use crate::automations::{FiringState, HistoryPage};
    let selected = automation();
    let mut loaded = history_firing(1, FiringState::Succeeded);
    loaded.automation = selected.id;
    let mut newer = history_firing(100, FiringState::Running);
    newer.automation = selected.id;
    let mut state = State {
        section: Section::RunHistory,
        rows: vec![selected.summary(Some(loaded.state))].into(),
        history: vec![loaded.clone()].into(),
        history_status: HistoryStatus::Loaded,
        pending: Some((1, Pending::RefreshHistory { scope: None })),
        ..Default::default()
    };
    state.update(Action::Received {
        sequence: 1,
        result: std::sync::Arc::new(Ok(Response::History(HistoryPage {
            firings: vec![newer.clone(), loaded.clone()],
            next: None,
        }))),
    });
    // The newer run joins the history at the top; the loaded run stays.
    assert_eq!(
        state
            .history
            .iter()
            .map(|firing| firing.id)
            .collect::<Vec<_>>(),
        [newer.id, loaded.id]
    );
    assert_eq!(state.rows[0].last_state, Some(FiringState::Running));
    newer.state = FiringState::Failed;
    state.pending = Some((2, Pending::RefreshHistory { scope: None }));
    state.update(Action::Received {
        sequence: 2,
        result: std::sync::Arc::new(Ok(Response::History(HistoryPage {
            firings: vec![newer.clone()],
            next: None,
        }))),
    });
    assert_eq!(state.rows[0].last_state, Some(FiringState::Failed));
    assert_eq!(
        state
            .history
            .iter()
            .map(|firing| firing.id)
            .collect::<Vec<_>>(),
        [newer.id],
        "a complete page that no longer lists a settled run drops it"
    );

    // A run that joined an open page may have gone unseen, unlike those the
    // user asks for or comes back to.
    newer.run = Some(crate::model::RunId::new());
    let mut refresh = |sequence, returned| {
        if returned {
            state.reopened();
        }
        state.pending = Some((sequence, Pending::RefreshHistory { scope: None }));
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::History(HistoryPage {
                firings: vec![newer.clone()],
                next: None,
            }))),
        });
        state.take_listed_runs()
    };
    assert!(refresh(3, false).is_empty());
    assert_eq!(refresh(4, true), newer.run.as_slice());
    assert!(refresh(5, false).is_empty());
    state.pending = None;
    let Some(Effect::Request { sequence, .. }) = state.update(Action::History) else {
        panic!("history request expected");
    };
    state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Ok(Response::History(HistoryPage {
            firings: vec![newer.clone()],
            next: None,
        }))),
    });
    assert_eq!(state.take_listed_runs(), newer.run.as_slice());
    assert!(state.take_listed_runs().is_empty());
}

#[test]
fn runs_behind_an_open_run_are_seen_once_it_is_closed_after_coming_back() {
    use crate::automations::{FiringState, HistoryPage};
    let automation = automation();
    let mut shown = history_firing(100, FiringState::Succeeded);
    let mut failed = history_firing(200, FiringState::Failed);
    shown.automation = automation.id;
    failed.automation = automation.id;
    failed.run = Some(crate::model::RunId::new());
    let detail = RunDetail {
        chat_detached: false,
        prompt: None,
        definition: automation.definition.clone(),
        firing: shown.clone(),
        agent: None,
        run: None,
    };
    for (selected, left) in [
        (None, Action::CloseRun),
        (None, Action::New),
        (Some(automation.clone()), Action::CloseRun),
    ] {
        let mut state = State {
            run: Some(detail.clone()),
            history: vec![shown.clone()].into(),
            history_status: HistoryStatus::Loaded,
            ..Default::default()
        };
        match selected {
            Some(selected) => state.selected = Some(selected),
            None => state.set_section(Section::RunHistory),
        }
        state.reopened();
        // Only the open run is read, so nothing behind it was seen.
        let Some(Effect::Request { sequence, .. }) = state.update(Action::Tick) else {
            panic!("run read expected");
        };
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::Detail(Box::new(detail.clone())))),
        });
        assert!(state.take_listed_runs().is_empty());

        assert!(state.update(left).is_none());
        state.draft = None;
        assert!(state.read_owed(), "the runs behind it are read again");
        let scope = state.selected.as_ref().map(|selected| selected.id);
        state.pending = Some((90, Pending::RefreshHistory { scope }));
        state.update(Action::Received {
            sequence: 90,
            result: std::sync::Arc::new(Ok(Response::History(HistoryPage {
                firings: vec![failed.clone(), shown.clone()],
                next: None,
            }))),
        });
        assert_eq!(state.take_listed_runs(), failed.run.as_slice());
    }
}

/// The run may have ended while it was open, which the list behind it was not
/// told of.
#[test]
fn a_run_history_is_read_again_after_a_run_opened_from_it_was_polled() {
    let owner = automation();
    let mut state = State {
        run: Some(run_of(&owner)),
        history_status: HistoryStatus::Loaded,
        ..Default::default()
    };
    state.set_section(Section::RunHistory);
    let Some(Effect::Request { sequence, .. }) = state.update(Action::Tick) else {
        panic!("run read expected");
    };
    state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Ok(Response::Detail(Box::new(run_of(&owner))))),
    });
    assert!(state.update(Action::CloseRun).is_none());
    assert!(state.read_owed());
    assert!(matches!(
        state.update(Action::Tick),
        Some(Effect::Request {
            request: Request::History {
                id: None,
                before: None,
                ..
            },
            ..
        })
    ));
}

/// A poll had already counted the change it was reading as read.
#[test]
fn a_poll_let_go_for_an_opened_automation_is_owed_again() {
    let owner = automation();
    let mut state = State {
        selected: Some(owner.clone()),
        ..Default::default()
    };
    state.changed = true;
    assert!(state.update(Action::Tick).is_some());
    assert!(!state.changed);
    state.make_way();
    assert!(state.read_owed());
    assert!(matches!(
        state.update(Action::Select(owner.id)),
        Some(Effect::Request {
            request: Request::Show { .. },
            ..
        })
    ));
}

#[test]
fn authoritative_list_outcomes_retire_earlier_detail_fences() {
    use crate::automations::FiringState;
    let automation = automation();
    let mut old = history_firing(100, FiringState::Succeeded);
    old.automation = automation.id;
    let mut state = State {
        rows: vec![automation.summary(Some(old.state))].into(),
        last_firings: BTreeMap::from([(automation.id, (old.created_ms, old.id))]),
        pending: Some((1, Pending::List { append: false })),
        ..Default::default()
    };
    // Another firing finishes after our cached history. The list reports
    // its state but has no firing identity that could authorize old detail.
    state.update(Action::Received {
        sequence: 1,
        result: std::sync::Arc::new(Ok(Response::Listed(vec![
            automation.summary(Some(FiringState::Failed)),
        ]))),
    });
    let Some(Effect::Request { sequence, .. }) = state.update(Action::Run(old.id)) else {
        panic!("old run detail expected");
    };
    state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Ok(Response::Detail(Box::new(RunDetail {
            chat_detached: false,
            prompt: None,
            definition: automation.definition,
            firing: old,
            agent: None,
            run: None,
        })))),
    });
    assert_eq!(state.rows[0].last_state, Some(FiringState::Failed));
}

#[test]
fn periodic_list_reads_allow_new_drafts_without_accepting_late_replies() {
    let automation = automation();
    let row = automation.summary(None);
    let mut state = State {
        rows: vec![row.clone()].into(),
        ..Default::default()
    };
    let Some(Effect::Request { sequence: poll, .. }) = state.update(Action::Tick) else {
        panic!("list poll expected");
    };
    assert!(state.pending.unwrap().1.background_read());
    assert!(state.update(Action::Tick).is_none());
    state.update(Action::ReadList);
    state.update(Action::Received {
        sequence: poll,
        result: std::sync::Arc::new(Ok(Response::Listed(Vec::new()))),
    });
    assert_eq!(state.rows.len(), 1, "superseded list is ignored");
    state.pending = None;
    let Some(Effect::Request { sequence: poll, .. }) = state.update(Action::Tick) else {
        panic!("next list poll expected");
    };
    state.update(Action::New);
    assert!(state.draft.is_some());
    state.update(Action::Received {
        sequence: poll,
        result: std::sync::Arc::new(Ok(Response::Listed(vec![row]))),
    });
    assert!(state.pending.is_none());
    assert!(state.draft.is_some());
    // An explicit initial load still retains its foreground guard.
    state.draft = None;
    state.update(Action::Refresh);
    state.update(Action::New);
    assert!(state.draft.is_none());
}

#[test]
fn periodic_run_reads_allow_navigation_and_ignore_superseded_replies() {
    let detail = RunDetail {
        chat_detached: false,
        prompt: None,
        definition: automation().definition,
        firing: history_firing(100, crate::automations::FiringState::Running),
        agent: None,
        run: None,
    };
    let mut state = State {
        run: Some(detail.clone()),
        ..Default::default()
    };
    let Some(Effect::Request { sequence: poll, .. }) = state.update(Action::Tick) else {
        panic!("run poll expected");
    };
    assert!(state.pending.unwrap().1.background_read());
    assert!(state.update(Action::Tick).is_none());
    let Some(Effect::Request {
        sequence: browse,
        request,
    }) = state.update(Action::AllHistory)
    else {
        panic!("navigation supersedes the run poll");
    };
    assert!(matches!(request, Request::History { id: None, .. }));
    state.update(Action::Received {
        sequence: poll,
        result: std::sync::Arc::new(Ok(Response::Detail(Box::new(detail)))),
    });
    assert!(state.run.is_none());
    assert_eq!(state.pending.unwrap().0, browse);
}

/// Where the pane's text, its one text field and its scrolling regions
/// land, in the order the view builds them.
#[derive(Default)]
pub(super) struct Outline {
    texts: Vec<(String, cosmic::iced::Rectangle)>,
    field: Option<cosmic::iced::Rectangle>,
    /// Each scrolling region's viewport and the content it scrolls.
    scrollables: Vec<(cosmic::iced::Rectangle, cosmic::iced::Rectangle)>,
}

impl cosmic::iced::advanced::widget::Operation for Outline {
    fn traverse(
        &mut self,
        visit: &mut dyn FnMut(&mut dyn cosmic::iced::advanced::widget::Operation),
    ) {
        visit(self);
    }
    fn text(&mut self, _: Option<&widget::Id>, bounds: cosmic::iced::Rectangle, text: &str) {
        self.texts.push((text.to_owned(), bounds));
    }
    fn text_input(
        &mut self,
        _: Option<&widget::Id>,
        bounds: cosmic::iced::Rectangle,
        _: &mut dyn cosmic::iced::advanced::widget::operation::TextInput,
    ) {
        self.field.get_or_insert(bounds);
    }
    fn scrollable(
        &mut self,
        _: Option<&widget::Id>,
        bounds: cosmic::iced::Rectangle,
        content: cosmic::iced::Rectangle,
        _: cosmic::iced::Vector,
        _: &mut dyn cosmic::iced::advanced::widget::operation::Scrollable,
    ) {
        self.scrollables.push((bounds, content));
    }
}

impl Outline {
    pub(super) fn of(state: &State, width: f32, height: f32) -> Self {
        use cosmic::iced::Size;
        use cosmic::iced::advanced::{Layout, layout, widget::Tree};
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let mut element = state.view();
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(width, height)),
        );
        let mut outline = Self::default();
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut outline);
        outline
    }

    /// The first text that reads `label`.
    pub(super) fn text(&self, label: &str) -> cosmic::iced::Rectangle {
        self.texts
            .iter()
            .find(|(text, _)| text == label)
            .unwrap_or_else(|| panic!("{label:?} is drawn"))
            .1
    }

    /// Whether any text has `part` in it.
    pub(super) fn says(&self, part: &str) -> bool {
        self.texts.iter().any(|(text, _)| text.contains(part))
    }

    /// The first text that has `part` in it.
    fn part(&self, part: &str) -> cosmic::iced::Rectangle {
        self.texts
            .iter()
            .find(|(text, _)| text.contains(part))
            .unwrap_or_else(|| panic!("{part:?} is drawn in {:?}", self.texts))
            .1
    }

    /// The last text that reads `label`: below the header, when both
    /// draw it.
    fn last(&self, label: &str) -> cosmic::iced::Rectangle {
        self.texts
            .iter()
            .rfind(|(text, _)| text == label)
            .unwrap_or_else(|| panic!("{label:?} is drawn"))
            .1
    }
}

/// Completes a real Save action/reply rather than seeding a notice string.
fn saved_notice_state() -> State {
    let (mut state, mut saved) = editing(None, None);
    state.update(Action::Field(Field::Name, "Saved automation A".into()));
    let Some(Effect::Request {
        sequence,
        request:
            Request::Edit {
                id,
                revision,
                definition,
            },
    }) = state.update(Action::Save)
    else {
        panic!("the valid draft sends its explicit Save");
    };
    assert_eq!(id, saved.id);
    assert_eq!(revision, saved.revision);
    assert_eq!(definition.name, "Saved automation A");
    // Navigation cannot replace a draft while that Save is in flight.
    for action in [Action::New, Action::Edit] {
        assert!(state.update(action).is_none());
        assert!(matches!(state.pending, Some((pending, Pending::Save)) if pending == sequence));
        assert_eq!(state.draft.as_ref().unwrap().name, "Saved automation A");
    }
    saved.revision += 1;
    saved.definition = definition;
    let id = saved.id;
    let Some(Effect::Request {
        sequence: history_sequence,
        request: Request::History {
            id: Some(observed), ..
        },
    }) = state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Ok(Response::Automation(Box::new(saved)))),
    })
    else {
        panic!("the saved detail requests its own history");
    };
    assert_eq!(observed, id);
    state.update(Action::Received {
        sequence: history_sequence,
        result: std::sync::Arc::new(Ok(Response::History(crate::automations::HistoryPage {
            firings: vec![],
            next: None,
        }))),
    });
    settle_pause_cause(&mut state);
    assert!(state.pending.is_none());
    assert!(!state.has_draft());
    assert!(
        state
            .notice
            .as_deref()
            .is_some_and(|notice| notice.starts_with("Saved."))
    );
    let outline = Outline::of(&state, 900.0, 700.0);
    assert!(
        outline
            .texts
            .iter()
            .any(|(text, _)| text == "Saved. It’s off until you turn it on.")
    );
    state
}

fn assert_unsaved_form(state: &State) {
    let outline = Outline::of(state, 900.0, 700.0);
    assert!(
        !outline
            .texts
            .iter()
            .any(|(text, _)| text == "Saved. It’s off until you turn it on."),
        "the previous success must not label this draft saved"
    );
    outline.text("Save");
}

#[test]
fn saved_as_paused_retires_once_the_automation_is_read_enabled() {
    let mut state = saved_notice_state();
    let read = |state: &mut State, enabled| {
        let mut automation = state.selected.clone().unwrap();
        automation.enabled = enabled;
        state.sequence += 1;
        state.pending = Some((state.sequence, Pending::RefreshAutomation));
        state.update(Action::Received {
            sequence: state.sequence,
            result: std::sync::Arc::new(Ok(Response::Automation(Box::new(automation)))),
        });
    };
    read(&mut state, false);
    assert_eq!(state.notice.as_deref(), Some(SAVED_PAUSED));
    read(&mut state, true);
    assert_eq!(state.notice, None, "it was enabled somewhere else");
}

#[test]
fn saved_confirmation_retires_when_new_opens_an_unsaved_blank_draft() {
    let mut state = saved_notice_state();
    assert!(
        state.update(Action::New).is_none(),
        "opening a form sends no mutation"
    );
    let draft = state.draft.as_ref().unwrap();
    assert!(draft.base.is_none());
    assert_eq!(draft.name, "");
    assert!(draft.prompt.text().is_empty());
    assert!(!state.draft_dirty());
    assert!(state.notice.is_none());
    assert_unsaved_form(&state);
    state.update(Action::Field(Field::Name, "Unsaved automation B".into()));
    assert!(state.draft_dirty());
    assert_unsaved_form(&state);
    state.update(Action::CancelEdit);
    assert!(
        state.draft_dialog_open(),
        "closing still protects the new unsaved work"
    );
    state.update(state.keep_draft_action().unwrap());
    assert_eq!(state.draft.as_ref().unwrap().name, "Unsaved automation B");
    assert_unsaved_form(&state);
}

#[test]
fn saved_confirmation_retires_only_after_edit_enters_a_draft() {
    let mut state = saved_notice_state();
    // An Edit action without a selection cannot enter an editor and must
    // not retire the completed operation's notice.
    let selected = state.selected.take();
    let notice = state.notice.clone();
    assert!(state.update(Action::Edit).is_none());
    assert!(!state.has_draft());
    assert_eq!(state.notice, notice);
    state.selected = selected;
    assert!(state.update(Action::Edit).is_none());
    assert!(state.draft.as_ref().unwrap().base.is_some());
    assert!(!state.draft_dirty());
    assert!(state.notice.is_none());
    assert_unsaved_form(&state);
    state.update(Action::Field(Field::Name, "Unsaved revision of A".into()));
    assert!(state.draft_dirty());
    assert_unsaved_form(&state);
    // Rejected and canceled discard answers cannot replace the edit or
    // revive a save confirmation from the previous revision.
    state.update(Action::New);
    let generation = state.discard_generation;
    assert!(state.draft_dialog_open());
    state.update(Action::DiscardDraft(generation.wrapping_add(1)));
    assert!(state.draft_dialog_open());
    assert_eq!(state.draft.as_ref().unwrap().name, "Unsaved revision of A");
    state.update(Action::KeepDraft(generation));
    assert!(!state.draft_dialog_open());
    assert!(state.draft_dirty());
    assert_eq!(state.draft.as_ref().unwrap().name, "Unsaved revision of A");
    assert_unsaved_form(&state);
}

#[test]
fn opening_a_bot_is_reported_once() {
    let paused = automation();
    let mut enabled = automation();
    enabled.enabled = true;
    enabled.definition.name = "Weekly audit".into();
    let mut state = State {
        rows: vec![paused.summary(None), enabled.summary(None)].into(),
        list_status: ListStatus::Loaded,
        ..Default::default()
    };
    let show = |state: &mut State, action: Action, result: Result<Response, String>| {
        let Some(Effect::Request {
            sequence,
            request: Request::Show { id },
        }) = state.update(action)
        else {
            panic!("the automation is read")
        };
        assert_eq!(id, paused.id);
        assert_eq!(state.take_opened(), None, "not before it is shown");
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(result),
        });
    };
    assert_eq!(state.take_opened(), None);
    show(
        &mut state,
        Action::Select(paused.id),
        Err("The daemon is busy".into()),
    );
    assert_eq!(state.take_opened(), None, "it was never seen");
    assert!(state.error.as_deref().unwrap().contains("busy"));
    show(
        &mut state,
        Action::Select(paused.id),
        Ok(Response::Automation(paused.clone().into())),
    );
    assert_eq!(state.take_opened(), Some(paused.id));
    assert_eq!(state.take_opened(), None, "taken once");

    // Held back by unsaved work, it is opened only once the work is
    // discarded, and not at all when it is kept.
    let mut state = State {
        selected: Some(enabled.clone()),
        ..Default::default()
    };
    state.update(Action::Edit);
    state.update(Action::Field(Field::Name, "Unsaved".into()));
    state.update(Action::Select(paused.id));
    assert!(state.draft_dialog().is_some());
    assert_eq!(state.take_opened(), None);
    state.update(state.keep_draft_action().unwrap());
    assert_eq!(state.take_opened(), None);
    state.update(Action::Select(paused.id));
    let generation = state.discard_generation;
    show(
        &mut state,
        Action::DiscardDraft(generation),
        Ok(Response::Automation(paused.clone().into())),
    );
    assert_eq!(state.take_opened(), Some(paused.id));
}

#[test]
fn selected_automation_leads_with_its_actions_and_folds_its_instructions() {
    let mut owner = automation();
    owner.enabled = true;
    owner.definition.prompt = "Read the open pull requests and summarize them.\n".repeat(40);
    let mut firing = history_firing(100, crate::automations::FiringState::Succeeded);
    firing.automation = owner.id;
    firing.name = owner.definition.name.clone();
    let mut state = State {
        // Read in the schedule's own zone, which the line then leaves out.
        calendar: Some(Calendar::new(
            jiff::Timestamp::now(),
            jiff::tz::TimeZone::UTC,
        )),
        rows: vec![owner.summary(None)].into(),
        selected: Some(owner.clone()),
        history: vec![firing].into(),
        list_status: ListStatus::Loaded,
        history_status: HistoryStatus::Loaded,
        ..Default::default()
    };
    let prompt = owner.definition.prompt.as_str();
    for width in [340.0, 900.0] {
        let outline = Outline::of(&state, width, 4000.0);
        assert!(
            !outline.texts.iter().any(|(text, _)| text == prompt),
            "at {width} px the instructions start folded"
        );
        let summary = outline.part("Every day at 09:00");
        let disclosure = outline.last("Show all");
        let runs = outline.last("Runs");
        let lifecycle = outline.last("Show changes");
        assert!(outline.last("Daily review").y < summary.y);
        assert!(summary.y < disclosure.y);
        assert!(disclosure.y < runs.y && runs.y < lifecycle.y);
        assert!(
            outline
                .texts
                .iter()
                .any(|(text, _)| text == "Started by hand"),
            "a run under its own automation does not repeat its name"
        );
    }
    assert!(state.update(Action::ToggleInstructions).is_none());
    let outline = Outline::of(&state, 900.0, 4000.0);
    let instructions = outline.text(prompt);
    assert!(instructions.y < outline.last("Show less").y);
    assert!(outline.last("Show less").y < outline.last("Runs").y);
    // Another bot opens folded, and a paused one with all of it: a press there
    // turns on what it says.
    let mut other = automation();
    other.enabled = true;
    other.definition.prompt = "Another line\n".repeat(40);
    let shown = |other: &Automation| {
        let state = State {
            selected: Some(other.clone()),
            instructions_open: Some(owner.id),
            ..State::default()
        };
        Outline::of(&state, 900.0, 4000.0)
            .texts
            .iter()
            .any(|(text, _)| *text == other.definition.prompt)
    };
    assert!(!shown(&other));
    other.enabled = false;
    assert!(shown(&other));
}

#[test]
fn removal_names_what_goes_without_reviewing_the_launch_again() {
    let mut state = State {
        selected: Some(automation()),
        list_status: ListStatus::Loaded,
        history_status: HistoryStatus::Loaded,
        ..Default::default()
    };
    state.update(Action::Remove);
    let outline = Outline::of(&state, 900.0, 900.0);
    outline.text("Remove this bot?");
    outline.last("Daily review");
    assert!(
        !outline
            .texts
            .iter()
            .any(|(text, _)| text == "Permissions" || text == "Review changes"),
        "removal does not repeat the launch review"
    );
}

#[test]
fn a_short_stacked_pane_keeps_the_selected_automation_scrollable() {
    let owner = automation();
    let mut rows = vec![owner.summary(None)];
    for index in 0..4 {
        let mut other = automation();
        other.definition.name = format!("Other automation {index}");
        rows.push(other.summary(None));
    }
    let state = State {
        rows: rows.into(),
        selected: Some(owner),
        list_status: ListStatus::Loaded,
        history_status: HistoryStatus::Loaded,
        ..Default::default()
    };
    for width in [300.0, 480.0] {
        for height in [160.0, 240.0, 360.0] {
            let outline = Outline::of(&state, width, height);
            assert_eq!(
                outline.scrollables.len(),
                1,
                "narrow pane drills into the selected automation cleanly"
            );
            let details = outline.scrollables[0].0;
            assert!(
                details.height > 0.0,
                "at {width}x{height} the selected automation must have a usable viewport: {details:?}"
            );
            assert!(
                details.y + details.height <= height + 0.5,
                "the selected viewport stays inside the pane: {details:?}"
            );
        }
    }
}

#[test]
fn a_run_leads_back_to_where_it_was_opened() {
    use crate::automations::FiringState;
    let mut state = State::default();
    assert!(matches!(
        state.update(Action::AllHistory),
        Some(Effect::Request {
            request: Request::History { id: None, .. },
            ..
        })
    ));
    state.pending = None;
    let firing = history_firing(100, FiringState::Succeeded);
    state.history = vec![firing.clone()].into();
    state.history_status = HistoryStatus::Loaded;
    let mut owner = automation();
    owner.id = firing.automation;
    let mut detail = run_of(&owner);
    detail.firing = firing;
    state.run = Some(detail.clone());
    let (parent, back) = state.run_trail(&detail);
    assert_eq!(parent, "Run history");
    assert!(matches!(back, Action::CloseRun));
    assert!(state.update(Action::CloseRun).is_none(), "nothing is read");
    assert!(state.run.is_none() && state.shows_all_history());
    assert_eq!(state.history.len(), 1, "the history page is kept");

    // From its bot's own page, the bot's name leads back to that.
    state.set_section(Section::Automations);
    state.selected = Some(owner);
    state.run = Some(detail.clone());
    let (parent, back) = state.run_trail(&detail);
    assert_eq!(parent, "Daily review");
    assert!(matches!(back, Action::CloseRun));
    state.update(Action::CloseRun);
    assert!(state.run.is_none() && state.selected.is_some());
}

/// With no bot chosen the pane shows the runs of them all, never nothing.
#[test]
fn leaving_the_last_thing_open_shows_every_run() {
    let mut state = State::default();
    state.update(Action::New);
    assert_eq!(state.title(), "New bot");
    state.update(Action::CancelEdit);
    assert!(state.shows_all_history());
    assert_eq!(state.title(), "Run history");
    assert!(state.read_owed(), "and reads them");
    assert!(matches!(
        state.update(Action::Tick),
        Some(Effect::Request {
            request: Request::History { id: None, .. },
            ..
        })
    ));
}

#[test]
fn a_proposal_is_reviewed_by_what_was_listed() {
    let mut state = State::default();
    let proposal = crate::automations::ProposalSummary {
        id: Uuid::from_u128(55),
        revision: 4,
        repository: std::path::PathBuf::from("/fixture"),
        name: "Weekday recap".into(),
    };
    state.set_proposals(std::slice::from_ref(&proposal));
    assert!(matches!(
        state.update(Action::SelectProposal(proposal.id)),
        Some(Effect::ReviewProposal { id, revision: 4 }) if id == proposal.id
    ));
    assert!(
        state
            .update(Action::SelectProposal(Uuid::from_u128(99)))
            .is_none()
    );
}

#[test]
fn commands_section_suppresses_automation_polls_and_returns_to_prior_section() {
    let mut state = State {
        changed: true,
        ..Default::default()
    };
    assert_eq!(state.section(), Section::Automations);
    assert!(!state.shows_commands());
    assert!(state.read_owed());

    // Enter Run history, then Commands.
    let _ = state.update(Action::AllHistory);
    state.pending = None;
    assert_eq!(state.section(), Section::RunHistory);

    assert!(state.update(Action::ShowCommands).is_none());
    assert_eq!(state.section(), Section::Commands);
    assert!(state.shows_commands());
    assert!(
        !state.read_owed(),
        "behind Commands only the list is read, when that changed"
    );
    assert!(state.update(Action::Tick).is_none());
    assert!(state.update(Action::Refresh).is_none());

    // Leaving Commands without picking a specific tab returns to Run history.
    state.leave_commands();
    assert_eq!(state.section(), Section::RunHistory);
    assert!(!state.shows_commands());

    // Re-entering Commands with a dirty draft still leaves Commands when
    // Browse, AllHistory, or Select arrives, opening the discard-draft dialog
    // instead of corrupting the draft behind Commands.
    state.set_section(Section::Automations);
    let _ = state.update(Action::New);
    let _ = state.update(Action::Field(Field::Name, "Nightly".into()));
    assert!(state.draft_dirty());
    state.show_commands();
    assert!(state.shows_commands());
    let _ = state.update(Action::AllHistory);
    assert!(!state.shows_commands());
    assert!(state.draft_dialog_open());
    assert_eq!(state.section(), Section::Automations);

    // Refresh while on Commands does not clear an open error or confirmation.
    let mut guarded = State {
        error: Some("Save failed".into()),
        error_is_command: true,
        ..Default::default()
    };
    guarded.show_commands();
    assert!(guarded.update(Action::Refresh).is_none());
    assert_eq!(guarded.error.as_deref(), Some("Save failed"));

    // Completing an in-flight Pending::Save while the user is on Commands
    // does not yank them out of Commands and defers history reads via `changed`.
    let saved = automation();
    let mut saving = State {
        section: Section::Commands,
        last_automation_section: Section::RunHistory,
        pending: Some((7, Pending::Save)),
        ..Default::default()
    };
    assert!(
        saving
            .update(Action::Received {
                sequence: 7,
                result: std::sync::Arc::new(Ok(Response::Automation(Box::new(saved)))),
            })
            .is_none()
    );
    assert!(saving.shows_commands());
    assert!(saving.changed);
    saving.leave_commands();
    assert_eq!(saving.section(), Section::Automations);
}

#[test]
fn refreshing_with_an_automation_open_reads_the_list_it_and_its_newest_runs() {
    use crate::automations::FiringState;
    let owner = automation();
    let mut state = State {
        rows: vec![owner.summary(None)].into(),
        selected: Some(owner.clone()),
        history: vec![history_firing(100, FiringState::Succeeded)].into(),
        history_status: HistoryStatus::Loaded,
        ..Default::default()
    };
    let Some(Effect::Request {
        sequence,
        request: Request::List { .. },
    }) = state.update(Action::Refresh)
    else {
        panic!("the list is read first");
    };
    let Some(Effect::Request {
        sequence,
        request: Request::Show { id },
    }) = state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Ok(Response::Listed(vec![owner.summary(None)]))),
    })
    else {
        panic!("then the open automation");
    };
    assert_eq!(id, owner.id);
    assert!(matches!(
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::Automation(Box::new(owner)))),
        }),
        Some(Effect::Request {
            request: Request::History { before: None, .. },
            ..
        })
    ));
    assert!(
        matches!(state.pending, Some((_, Pending::History { append: false }))),
        "the newest page replaces the kept one"
    );
}

#[test]
fn a_failed_refresh_keeps_the_loaded_history_for_the_poll_to_refresh() {
    use crate::automations::FiringState;
    let owner = automation();
    let kept = history_firing(100, FiringState::Succeeded);
    let mut state = State {
        rows: vec![owner.summary(None)].into(),
        selected: Some(owner.clone()),
        history: vec![kept.clone()].into(),
        history_status: HistoryStatus::Loaded,
        ..Default::default()
    };
    let Some(Effect::Request { sequence, .. }) = state.update(Action::Refresh) else {
        panic!("the list is read first");
    };
    let Some(Effect::Request { sequence, .. }) = state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Ok(Response::Listed(vec![owner.summary(None)]))),
    }) else {
        panic!("then the open automation");
    };
    state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Err("offline".into())),
    });
    assert_eq!(state.history_status, HistoryStatus::Loaded);
    let Some(Effect::Request { sequence, .. }) = state.update(Action::Tick) else {
        panic!("the poll resumes");
    };
    assert!(matches!(
        state.pending,
        Some((_, Pending::RefreshAutomation))
    ));
    state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Ok(Response::Automation(Box::new(owner)))),
    });
    assert!(
        matches!(state.pending, Some((_, Pending::RefreshHistory { .. }))),
        "the poll refreshes the loaded page in the background"
    );
    assert_eq!(state.history.len(), 1, "the loaded page stays on screen");
}

/// The buttons the pane announces, by accessible name, and whether each
/// can be pressed.
pub(super) fn buttons(state: &State, width: f32) -> Vec<(String, bool)> {
    use iced_accessibility::accesskit::Role;
    controls(state, width)
        .into_iter()
        .filter(|(role, ..)| *role == Role::Button)
        .map(|(_, name, usable, _)| (name, usable))
        .collect()
}

/// The open bot's switch: whether it is on, and whether it can be turned.
fn switch(state: &State) -> (bool, bool) {
    use iced_accessibility::accesskit::Role;
    let name = &state.selected.as_ref().unwrap().definition.name;
    controls(state, 900.0)
        .into_iter()
        .find(|(role, label, ..)| *role == Role::Switch && label == name)
        .map(|(_, _, usable, on)| (on, usable))
        .expect("its switch")
}

/// Every named control: what it is, its name, whether it can be used and
/// whether it is on.
fn controls(
    state: &State,
    width: f32,
) -> Vec<(iced_accessibility::accesskit::Role, String, bool, bool)> {
    use cosmic::iced::Size;
    use cosmic::iced::advanced::{Layout, layout, mouse, widget::Tree};
    let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let mut element = state.view();
    let mut tree = Tree::new(element.as_widget());
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, Size::new(width, 700.0)),
    );
    let nodes =
        element
            .as_widget()
            .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
    nodes
        .root()
        .iter()
        .chain(nodes.children())
        .map(|node| {
            (
                node.node().role(),
                node.node().label().unwrap_or_default().to_owned(),
                !node.node().is_disabled(),
                node.node().toggled() == Some(iced_accessibility::accesskit::Toggled::True),
            )
        })
        .collect()
}

pub(super) fn run_of(owner: &Automation) -> RunDetail {
    let mut firing = history_firing(100, crate::automations::FiringState::Succeeded);
    firing.automation = owner.id;
    RunDetail {
        chat_detached: false,
        prompt: None,
        definition: owner.definition.clone(),
        firing,
        agent: None,
        run: None,
    }
}

fn diagnostic_run(firing_diagnostic: Option<&str>, result_diagnostic: Option<&str>) -> RunDetail {
    let mut detail = run_of(&automation());
    let agent = crate::model::AgentId::new();
    let run = crate::agent_execution::Run {
        id: crate::model::RunId::new(),
        agent,
        state: crate::agent_execution::State::Failed,
        revision: 1,
        accepted_ms: 100,
        started_ms: None,
        finished_ms: Some(200),
        provider_key: None,
        result: crate::agent_execution::ResultSummary {
            diagnostic: result_diagnostic.map(str::to_owned),
            ..Default::default()
        },
    };
    detail.firing.state = crate::automations::FiringState::Failed;
    detail.firing.finished_ms = run.finished_ms;
    detail.firing.agent = Some(agent);
    detail.firing.run = Some(run.id);
    detail.firing.diagnostic = firing_diagnostic.map(str::to_owned);
    detail.run = Some(run);
    detail
}

#[test]
fn run_history_opens_a_live_fresh_terminal_until_it_finishes() {
    use crate::{
        agent_execution::{HostedSession, Placement, State as RunState},
        automations::FiringState,
        model::{
            BootId, ChannelId, HostIncarnation, HostSessionId, LaunchRecipe, TerminalContinuity,
            TerminalExit, TerminalId, TerminalSession,
        },
    };

    let mut detail = diagnostic_run(None, None);
    detail.definition.session_mode = SessionMode::Fresh;
    detail.definition.agent.surface = Surface::Terminal;
    let console = TerminalSession {
        id: TerminalId::new(),
        launch: LaunchRecipe {
            program: "claude".into(),
            arguments: Vec::new(),
            working_directory: "/work".into(),
            environment: Default::default(),
            unset_environment: Default::default(),
        },
        transcript_path: None,
        resume_hint: None,
        predecessor: None,
        recovery_origin: None,
        owned_codex_listener: None,
        continuity: TerminalContinuity::Live {
            host_session_id: HostSessionId::new("host"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("instance"),
        },
    };
    detail.agent = Some(Agent {
        name: None,
        id: detail.firing.agent.unwrap(),
        origin: Origin::Automation {
            id: detail.firing.automation,
        },
        spec: detail.definition.agent.clone(),
        placement: Placement::Channel(ChannelId::new()),
        session: Some(HostedSession::Terminal(console.clone())),
        console: Some(console),
        created_ms: 100,
        closed: false,
    });
    detail.firing.state = FiringState::Running;
    detail.run.as_mut().unwrap().state = RunState::Running;
    let mut state = State {
        run: Some(detail.clone()),
        ..Default::default()
    };
    assert!(matches!(
        state.update(Action::OpenSession),
        Some(Effect::Request {
            request: Request::ShowFiring { .. },
            ..
        })
    ));

    // The execution result can settle ahead of its firing's history row.
    detail.run.as_mut().unwrap().state = RunState::Succeeded;
    assert!(openable_run_agent(&detail).is_none());
    detail.firing.state = FiringState::Succeeded;
    detail
        .agent
        .as_mut()
        .unwrap()
        .console
        .as_mut()
        .unwrap()
        .continuity = TerminalContinuity::Exited {
        last_exit: TerminalExit {
            code: Some(0),
            signal: None,
            occurred_at_unix_ms: 200,
        },
    };
    let mut state = State {
        run: Some(detail),
        ..Default::default()
    };
    assert!(state.update(Action::OpenSession).is_none());
    assert!(state.pending.is_none());
    Outline::of(&state, 900.0, 700.0).text("This run's terminal has ended.");
}

#[test]
fn run_history_opens_a_completed_chat_with_a_saved_conversation() {
    use crate::agent_execution::{HostedSession, Placement, State as RunState};
    use crate::automations::FiringState;
    use crate::model::{
        BootId, ChannelId, HostIncarnation, HostSessionId, HostSessionProof, LaunchRecipe,
        TerminalId,
    };

    let mut detail = diagnostic_run(None, None);
    detail.definition.session_mode = SessionMode::Fresh;
    detail.firing.state = FiringState::Succeeded;
    detail.run.as_mut().unwrap().state = RunState::Succeeded;
    detail.agent = Some(Agent {
        name: None,
        id: detail.firing.agent.unwrap(),
        origin: Origin::Automation {
            id: detail.firing.automation,
        },
        spec: detail.definition.agent.clone(),
        placement: Placement::Channel(ChannelId::new()),
        session: Some(HostedSession::Chat(crate::chat::Session {
            id: TerminalId::new(),
            proof: Some(HostSessionProof {
                host_session_id: HostSessionId::new("host"),
                boot_id: BootId::new("boot"),
                host_incarnation: HostIncarnation::new("instance"),
            }),
            native_continuity: Default::default(),
            terminal: None,
            owned_codex_listener: None,
            launch: crate::chat::Launch {
                provider: Provider::Claude,
                session_id: Some(Uuid::new_v4().to_string()),
                recipe: LaunchRecipe {
                    program: "claude".into(),
                    arguments: Vec::new(),
                    working_directory: "/work".into(),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                draft_model: None,
            },
        })),
        console: None,
        created_ms: 100,
        closed: false,
    });
    let firing = detail.firing.id;
    let mut state = State {
        run: Some(detail),
        ..Default::default()
    };
    assert!(matches!(
        state.update(Action::OpenSession),
        Some(Effect::Request {
            request: Request::ShowFiring { id },
            ..
        }) if id == firing
    ));
}

#[test]
fn run_details_show_identical_diagnostics_once_without_losing_result_or_notices() {
    let diagnostic = "Cannot start claude: No such file or directory (os error 2)";
    let mut detail = diagnostic_run(Some(diagnostic), Some(diagnostic));
    detail.firing.release_pending = true;
    let result = &mut detail.run.as_mut().unwrap().result;
    result.text = "Retained partial result".into();
    result.truncated = true;
    let state = State {
        run: Some(detail),
        ..Default::default()
    };
    for width in [360.0, 900.0] {
        let outline = Outline::of(&state, width, 700.0);
        assert_eq!(
            outline
                .texts
                .iter()
                .filter(|(text, _)| text == diagnostic)
                .count(),
            1,
            "one initiating diagnostic at width {width}"
        );
        for text in [
            "Only the start of this result was kept.",
            "Its session hasn't closed yet, and the bot counts it as running until it has. Subagents that are still working keep it open.",
            "Open agent",
            "Run history",
        ] {
            outline.text(text);
        }
        assert!(
            !outline.texts.iter().any(|(text, _)| text == "Cancel run"),
            "a finished run has nothing left to cancel"
        );
    }
}

/// A run that waits to start neither says that it started nor that it is about
/// to, and can be cancelled.
#[test]
fn run_details_of_a_run_yet_to_start_say_that_it_waits() {
    let diagnostic = "Waiting for usage: Work is out until Friday.";
    let mut detail = run_of(&automation());
    detail.firing.state = crate::automations::FiringState::Accepted;
    detail.firing.finished_ms = None;
    detail.firing.diagnostic = Some(diagnostic.into());
    let state = State {
        run: Some(detail),
        ..Default::default()
    };
    let outline = Outline::of(&state, 900.0, 700.0);
    for text in [diagnostic, "Cancel run"] {
        outline.text(text);
    }
    let says = |start: &str| {
        outline
            .texts
            .iter()
            .any(|(text, _)| text.starts_with(start))
    };
    // "Started by hand" is what asked for it, not when it began.
    assert!(says("Started by hand · Waiting since "));
    assert!(!says("The agent") && !says("The automation is paused"));
}

/// A run started by hand on a paused automation goes on after its wait.
#[test]
fn a_waiting_run_started_by_hand_says_that_it_goes_on_while_paused() {
    use crate::automations::{FiringState, Occurrence, Trigger};
    let mut automation = automation();
    automation.enabled = false;
    let mut detail = run_of(&automation);
    detail.firing.state = FiringState::Accepted;
    detail.firing.finished_ms = None;
    detail.firing.diagnostic = Some("Waiting for usage: Work is out until Friday.".into());
    detail.firing.trigger = Trigger::Manual {
        request: Uuid::new_v4(),
    };
    let mut state = State {
        run: Some(detail),
        selected: Some(automation),
        ..Default::default()
    };
    let says = |state: &State| {
        Outline::of(state, 900.0, 700.0)
            .texts
            .iter()
            .any(|(text, _)| text.starts_with("The bot is off, but"))
    };
    assert!(says(&state));
    state.selected.as_mut().unwrap().enabled = true;
    assert!(!says(&state));
    state.selected.as_mut().unwrap().enabled = false;
    state.run.as_mut().unwrap().firing.trigger = Trigger::Scheduled {
        occurrence: Occurrence {
            due_ms: 1,
            local: "2026-03-02T09:00".into(),
        },
    };
    assert!(!says(&state));
}

/// An account added elsewhere is read again once, and named after.
#[test]
fn a_run_on_an_account_not_listed_asks_for_the_accounts_once() {
    use crate::automations::{AccountReason, RunAccount};
    let work = account("Work", Provider::Codex);
    let mut detail = run_of(&automation());
    detail.firing.account = Some(RunAccount {
        account: work.id.clone(),
        reason: AccountReason::Default,
        instead_of: None,
        billed: None,
        unlisted: Some("Codex doesn't list high effort.".into()),
    });
    let mut state = State {
        run: Some(detail),
        ..Default::default()
    };
    assert!(state.take_unlisted_account());
    assert!(!state.take_unlisted_account());
    state.set_labels(vec![work], true);
    let page = Outline::of(&state, 900.0, 700.0);
    page.text("Ran on Work, the account new chats in its project use.");
    page.text("Codex doesn't list high effort.");
    state.unlisted_accounts.clear();
    assert!(!state.take_unlisted_account());

    // So is the account an automation's page names.
    let home = account("Home", Provider::Codex);
    let mut shown = automation();
    shown.definition.agent.account = Some(home.id.clone());
    state.selected = Some(shown);
    assert!(state.take_unlisted_account());
    assert!(!state.take_unlisted_account());
}

/// The run's history row and its page say why it never started, and its page
/// doesn't say that it started.
#[test]
fn a_skipped_run_says_why_in_history_and_on_its_page() {
    use crate::automations::{FiringState, SkipReason, Trigger};
    let owner = automation();
    let mut detail = run_of(&owner);
    detail.firing.state = FiringState::Skipped;
    detail.firing.skip = Some(SkipReason::Overlap);
    detail.firing.finished_ms = Some(detail.firing.created_ms);
    detail.firing.trigger = Trigger::Scheduled {
        occurrence: crate::automations::Occurrence {
            due_ms: detail.firing.created_ms,
            local: "2026-03-02T09:00".into(),
        },
    };
    let why = SkipReason::Overlap.why();
    let history = State {
        section: Section::RunHistory,
        history: vec![detail.firing.clone()].into(),
        history_status: HistoryStatus::Loaded,
        ..Default::default()
    };
    assert!(
        buttons(&history, 900.0)
            .iter()
            .any(|(name, _)| name.ends_with(why)),
        "{:?}",
        buttons(&history, 900.0)
    );
    let mut state = State {
        run: Some(detail),
        ..Default::default()
    };
    let outline = Outline::of(&state, 900.0, 700.0);
    outline.text(why);
    let facts = |part: &str| outline.texts.iter().any(|(text, _)| text.contains(part));
    assert!(facts("Scheduled for ") && !facts("Started ") && !facts("Ended "));

    // Skipped for a run that asked something, it says that instead.
    let waited = crate::automations::WAITED_FOR_ANSWER;
    state.run.as_mut().unwrap().firing.diagnostic = Some(waited.into());
    let outline = Outline::of(&state, 900.0, 700.0);
    outline.text(waited);
    assert!(outline.texts.iter().all(|(text, _)| text != why));
}

/// A run cut off leaves its automation paused, which its own page says however
/// it was opened, and one that finished says what keeps it.
#[test]
fn a_run_that_holds_its_automation_says_why() {
    let closing = "Its session hasn't closed yet, and the bot counts it as running until it has. Subagents that are still working keep it open.";
    let paused = "Its bot was turned off because this run was cut off. Check what its chat got done, end that chat, then turn the bot on again.";
    let mut detail = diagnostic_run(None, None);
    detail.firing.state = crate::automations::FiringState::Interrupted;
    detail.firing.release_pending = true;
    let says = |detail: &RunDetail, text: &str| {
        let state = State {
            run: Some(detail.clone()),
            ..Default::default()
        };
        Outline::of(&state, 900.0, 700.0)
            .texts
            .iter()
            .any(|(shown, _)| shown == text)
    };
    assert!(says(&detail, paused) && !says(&detail, closing));
    // The person's own chat now, it doesn't stop the automation.
    detail.chat_detached = true;
    assert!(!says(&detail, paused) && says(&detail, closing));

    // What its subagents keep it from is said once, and only while they do.
    let at_work = crate::automations::SUBAGENTS_AT_WORK;
    detail.firing.state = crate::automations::FiringState::Succeeded;
    detail.firing.diagnostic = Some(at_work.into());
    assert!(says(&detail, at_work) && !says(&detail, closing));
    detail.firing.release_pending = false;
    assert!(!says(&detail, at_work) && !says(&detail, closing));
}

/// That a run was cut off and went on by itself is in its result too. Its page
/// says it once, beside whatever else there is to say.
#[test]
fn a_run_that_went_on_by_itself_says_so_once() {
    use crate::automations::{FiringState, STOPPED_WITH_IT, SUBAGENTS_AT_WORK};
    let went_on = "It was cut off, and cagents had it go on by itself.";
    let at_work = format!("{SUBAGENTS_AT_WORK} {went_on}");
    let stopped = format!("{STOPPED_WITH_IT}npm test");
    for (note, release_pending, shown) in [
        (at_work.as_str(), true, vec![at_work.as_str()]),
        // Let go of by a release that doesn't know the sentence.
        (at_work.as_str(), false, vec![went_on]),
        (stopped.as_str(), false, vec![stopped.as_str(), went_on]),
    ] {
        let mut detail = diagnostic_run(Some(note), Some(went_on));
        detail.firing.state = FiringState::Succeeded;
        detail.firing.release_pending = release_pending;
        let state = State {
            run: Some(detail),
            ..Default::default()
        };
        let outline = Outline::of(&state, 900.0, 700.0);
        let said: Vec<&str> = outline
            .texts
            .iter()
            .map(|(text, _)| text.as_str())
            .filter(|text| text.contains(went_on) || text.starts_with(STOPPED_WITH_IT))
            .collect();
        assert_eq!(said, shown);
    }
}

#[test]
fn a_paused_page_prefers_what_says_more_and_speaks_for_an_older_daemon() {
    use crate::automations::LifecycleCause;
    let mut automation = automation();
    automation.updated_ms = 300;
    let fixed = LifecycleCause::ReleaseBlocked.why_paused(None);
    automation.paused_because = fixed.map(str::to_owned);
    assert_eq!(paused_reason(&automation, None), fixed);
    let particular = "You took over this chat. End it, then turn the automation on again.";
    automation.blocked = Some(particular.into());
    assert_eq!(paused_reason(&automation, None), Some(particular));
    // Any other pause says the same everywhere.
    let interrupted = LifecycleCause::RunInterrupted.why_paused(None);
    automation.paused_because = interrupted.map(str::to_owned);
    assert_eq!(paused_reason(&automation, None), interrupted);

    automation.paused_because = None;
    automation.blocked = None;
    let mut pause = SystemPause {
        cause: LifecycleCause::ProjectClosed,
        occurred_ms: 300,
    };
    assert_eq!(
        paused_reason(&automation, Some(pause)),
        LifecycleCause::ProjectClosed.why_paused(None)
    );
    pause.occurred_ms = 200;
    assert_eq!(
        paused_reason(&automation, Some(pause)),
        None,
        "changed since"
    );
    pause.occurred_ms = 300;
    pause.cause = LifecycleCause::RunInterrupted;
    assert_eq!(
        paused_reason(&automation, Some(pause)),
        None,
        "no longer blocked"
    );
}

/// One of the steward queue works in its item's worktree, which its page
/// names rather than the automation's own folder.
#[test]
fn run_details_name_the_folder_the_agent_worked_in_and_how_long_it_took() {
    let mut detail = diagnostic_run(None, None);
    detail.firing.state = crate::automations::FiringState::Succeeded;
    let mut spec = detail.definition.agent.clone();
    spec.surface = Surface::Chat;
    spec.target.directory = "/work/item".into();
    detail.agent = Some(Agent {
        name: None,
        id: detail.firing.agent.unwrap(),
        origin: Origin::Automation {
            id: detail.firing.automation,
        },
        spec,
        placement: crate::agent_execution::Placement::Channel(crate::model::ChannelId::new()),
        session: None,
        console: None,
        created_ms: 100,
        closed: false,
    });
    detail.firing.started_ms = Some(60_000);
    detail.firing.finished_ms = Some(60_000 + 14 * 60_000);
    let state = State {
        run: Some(detail),
        ..Default::default()
    };
    let outline = Outline::of(&state, 900.0, 700.0);
    let facts = |part: &str| outline.texts.iter().any(|(text, _)| text.contains(part));
    assert!(facts(" after 14 min") && facts("/work/item"));
    outline.text("The agent finished without a final message.");
}

#[test]
fn run_details_without_result_text_render_no_blank_body() {
    let diagnostic = "Cannot start claude: No such file or directory (os error 2)";
    let state = State {
        run: Some(diagnostic_run(Some(diagnostic), Some(diagnostic))),
        ..Default::default()
    };
    for width in [360.0, 900.0] {
        let outline = Outline::of(&state, width, 700.0);
        assert!(
            outline.texts.iter().all(|(text, _)| !text.is_empty()),
            "no empty result body at width {width}"
        );
        outline.text(diagnostic);
    }
}

#[test]
fn run_details_preserve_distinct_diagnostics_and_result_text_even_when_it_matches() {
    let summary = "Provider launch failed";
    let extra = "Provider launch failed: executable is unavailable";
    let mut detail = diagnostic_run(Some(summary), Some(extra));
    detail.run.as_mut().unwrap().result.text = summary.into();
    let mut state = State {
        run: Some(detail),
        ..Default::default()
    };
    state.run_result.show(summary);
    // The result is Markdown, whose text the outline doesn't hold. What went
    // wrong is above it, so a long one hides none of it.
    let outline = Outline::of(&state, 900.0, 700.0);
    assert!(outline.text(extra).y < outline.text("The last thing its agent said:").y);
    for width in [360.0, 900.0] {
        let outline = Outline::of(&state, width, 700.0);
        let messages: Vec<_> = outline
            .texts
            .iter()
            .map(|(text, _)| text.as_str())
            .filter(|text| *text == summary || *text == extra)
            .collect();
        assert_eq!(messages, [summary, extra]);
    }
}

#[test]
fn run_details_preserve_one_sided_diagnostics_and_unbound_firing_history() {
    let diagnostic = "The provider could not start";
    for (firing, result, bound_run) in [
        (Some(diagnostic), None, true),
        (None, Some(diagnostic), true),
        (Some(diagnostic), None, false),
    ] {
        let mut detail = diagnostic_run(firing, result);
        if !bound_run {
            detail.firing.run = None;
            detail.run = None;
        }
        let state = State {
            run: Some(detail),
            ..Default::default()
        };
        let outline = Outline::of(&state, 360.0, 700.0);
        assert_eq!(
            outline
                .texts
                .iter()
                .filter(|(text, _)| text == diagnostic)
                .count(),
            1,
            "retained diagnostic with firing={firing:?}, result={result:?}, bound_run={bound_run}"
        );
    }
}

#[test]
fn a_run_trail_never_leaves_run_history_or_links_an_automation_it_cannot_show() {
    let owner = automation();
    let detail = run_of(&owner);
    let links_name = |state: &State| {
        buttons(state, 900.0)
            .into_iter()
            .any(|(name, enabled)| enabled && name.contains("Daily review"))
    };
    // Opened from Run history: the automation may have been removed, and
    // the loaded page must survive, so the name is not a way out.
    let mut state = State {
        section: Section::RunHistory,
        history: vec![detail.firing.clone()].into(),
        history_status: HistoryStatus::Loaded,
        run: Some(detail.clone()),
        ..Default::default()
    };
    assert!(!links_name(&state), "{:?}", buttons(&state, 900.0));
    assert!(
        buttons(&state, 900.0).contains(&("Back to Run history".to_owned(), true)),
        "the trail leads back to the loaded page: {:?}",
        buttons(&state, 900.0)
    );
    // Opened from an alert with no list behind it: unknown, so unlinked.
    state.set_section(Section::Automations);
    state.history.clear();
    assert!(!links_name(&state), "{:?}", buttons(&state, 900.0));
    // A listed automation can be shown.
    state.rows = vec![owner.summary(None)].into();
    assert!(links_name(&state), "{:?}", buttons(&state, 900.0));
}

#[test]
fn a_long_name_leaves_the_trail_above_it_whole() {
    let mut owner = automation();
    owner.definition.name =
        "Summarize every pull request opened against the release branch overnight".to_owned();
    let state = State {
        section: Section::RunHistory,
        run: Some(run_of(&owner)),
        ..Default::default()
    };
    let wide = Outline::of(&state, 2000.0, 700.0);
    let name = owner.definition.name.as_str();
    for width in [300.0, 360.0, 480.0] {
        let outline = Outline::of(&state, width, 700.0);
        for level in ["Run history", "Run"] {
            assert!(
                outline.last(level).width >= wide.last(level).width - 0.5,
                "at {width} px {level:?} keeps its whole label: {:?} of {:?}",
                outline.last(level),
                wide.last(level)
            );
        }
        let run = outline.last("Run");
        assert!(
            run.x + run.width <= width,
            "at {width} px the trail ends inside the pane: {run:?}"
        );
        let title = outline.part(name);
        assert!(
            title.x + title.width <= width && title.height > wide.part(name).height,
            "at {width} px the name goes on over more lines: {title:?}"
        );
    }
}

/// Two names that differ only in what they hide read differently, on the page
/// and in the way back from it.
#[test]
fn a_name_that_hides_something_shows_it_wherever_it_is_read() {
    let mut owner = automation();
    owner.definition.name = "Daily\u{200b} review".into();
    let shown = r"Daily\u{200b} review";
    let state = State {
        section: Section::RunHistory,
        run: Some(run_of(&owner)),
        ..Default::default()
    };
    let outline = Outline::of(&state, 900.0, 700.0);
    assert_eq!(
        outline
            .texts
            .iter()
            .filter(|(text, _)| text.starts_with(shown))
            .count(),
        1,
        "its title: {:?}",
        outline.texts
    );
    assert!(!outline.says("\u{200b}"));
}

#[test]
fn a_form_left_returns_to_what_it_was_opened_from() {
    let mut state = State::default();
    state.update(Action::AllHistory);
    state.pending = None;
    state.update(Action::New);
    for width in [360.0, 900.0] {
        let header = buttons(&state, width);
        assert!(header.contains(&("Cancel".to_owned(), true)), "{header:?}");
    }
    state.update(Action::CancelEdit);
    assert!(state.draft.is_none());
    assert_eq!(state.section(), Section::RunHistory);

    // An edit goes back to the automation it changes.
    let owner = automation();
    let mut state = State {
        rows: vec![owner.summary(None)].into(),
        selected: Some(owner),
        ..Default::default()
    };
    state.update(Action::Edit);
    state.update(Action::CancelEdit);
    assert!(state.draft.is_none() && state.selected.is_some());
}

#[test]
fn user_navigation_supersedes_background_history_without_accepting_its_late_reply() {
    use crate::automations::FiringState;
    let selected = automation();
    let mut old_run = history_firing(100, FiringState::Running);
    old_run.automation = selected.id;
    let mut state = State {
        selected: Some(selected.clone()),
        history: vec![old_run.clone()].into(),
        history_status: HistoryStatus::Loaded,
        ..Default::default()
    };
    let Some(Effect::Request { sequence: show, .. }) = state.update(Action::Tick) else {
        panic!("background definition poll");
    };
    assert!(state.pending.unwrap().1.background_read());
    assert!(
        state.update(Action::Tick).is_none(),
        "ticks coalesce while a read is pending"
    );
    let Some(Effect::Request {
        sequence: history, ..
    }) = state.update(Action::Received {
        sequence: show,
        result: std::sync::Arc::new(Ok(Response::Automation(Box::new(selected)))),
    })
    else {
        panic!("background history poll");
    };
    assert_eq!(
        state.history_status,
        HistoryStatus::Loaded,
        "cached history remains usable while polling"
    );
    let fresh = (151..201)
        .rev()
        .map(|created| {
            let mut firing = history_firing(created, FiringState::Running);
            firing.automation = old_run.automation;
            firing
        })
        .collect();
    let Some(Effect::Request {
        sequence: detail, ..
    }) = state.update(Action::Received {
        sequence: history,
        result: std::sync::Arc::new(Ok(Response::History(history_page(fresh, true)))),
    })
    else {
        panic!("active row poll");
    };
    let next = Uuid::new_v4();
    let Some(Effect::Request {
        sequence: selection,
        request,
    }) = state.update(Action::Select(next))
    else {
        panic!("user selection interrupts polling");
    };
    assert!(matches!(request, Request::Show { id } if id == next));
    assert!(selection > detail);
    assert!(
        !state.pending.unwrap().1.background_read(),
        "foreground loads retain their guard"
    );
    assert!(
        state
            .update(Action::Received {
                sequence: detail,
                result: std::sync::Arc::new(Ok(Response::History(history_page(
                    vec![old_run],
                    false
                ))))
            })
            .is_none()
    );
    assert!(state.selected.is_none());
    assert!(state.history.is_empty());
    assert_eq!(state.pending.unwrap().0, selection);
}

#[test]
fn editing_supersedes_a_background_poll_but_not_an_in_flight_save() {
    let mut state = State {
        selected: Some(automation()),
        ..Default::default()
    };
    state.update(Action::Tick);
    state.update(Action::Edit);
    assert!(state.draft.is_some());
    assert!(state.pending.is_none());
    let draft = state.draft.as_ref().unwrap().name.clone();
    state.pending = Some((99, Pending::Save));
    assert!(state.update(Action::Select(Uuid::new_v4())).is_none());
    assert_eq!(state.draft.as_ref().unwrap().name, draft);
    assert!(matches!(state.pending, Some((99, Pending::Save))));
}

#[test]
fn background_history_refresh_preserves_older_pages_and_updates_active_rows() {
    use crate::automations::FiringState;
    for terminal_pending in [false, true] {
        let newest = history_firing(100, FiringState::Running);
        let mut older = history_firing(
            1,
            if terminal_pending {
                FiringState::Failed
            } else {
                FiringState::Running
            },
        );
        older.release_pending = terminal_pending;
        let cursor = HistoryCursor {
            created_ms: 1,
            id: older.id,
        };
        let mut state = State {
            section: Section::RunHistory,
            history: vec![newest.clone(), older.clone()].into(),
            history_next: Some(cursor.clone()),
            history_status: HistoryStatus::Loaded,
            ..Default::default()
        };
        let Some(Effect::Request { sequence, .. }) = state.update(Action::Tick) else {
            panic!("history poll expected");
        };
        let mut completed = newest.clone();
        completed.state = FiringState::Succeeded;
        let mut newest_page = vec![completed];
        newest_page
            .extend((1..PAGE).map(|i| history_firing(100 - i as u64, FiringState::Succeeded)));
        let expected_before =
            history_cursor(including_history_key(history_key(&older)).unwrap().unwrap());
        let Some(Effect::Request { sequence, request }) = state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::History(history_page(newest_page, true)))),
        }) else {
            panic!("active older firing poll expected");
        };
        assert!(
            matches!(request, Request::History { id: None, before: Some(before), limit: PAGE } if before == expected_before)
        );
        assert_eq!(
            state.history.len(),
            PAGE + 1,
            "the page's new runs join above the older loaded one"
        );
        assert_eq!(state.history_next, Some(cursor));
        let mut completed = older;
        let completed_id = completed.id;
        completed.state = if terminal_pending {
            FiringState::Failed
        } else {
            FiringState::Succeeded
        };
        completed.release_pending = false;
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::History(history_page(
                vec![completed],
                false,
            )))),
        });
        assert_eq!(state.history[0].state, FiringState::Succeeded);
        assert_eq!(state.history[PAGE].id, completed_id);
        assert_eq!(
            state.history[PAGE].state,
            if terminal_pending {
                FiringState::Failed
            } else {
                FiringState::Succeeded
            }
        );
        assert!(
            !state.history[PAGE].release_pending,
            "older terminal rows must lose stale pending badges"
        );
        assert!(
            state.run.is_none(),
            "background polling must not open run detail"
        );
        assert!(state.pending.is_none());
    }
}

#[test]
fn background_new_runs_join_the_top_and_keep_the_older_pages_beneath() {
    use crate::automations::FiringState;
    let original = (0..PAGE)
        .rev()
        .map(|i| history_firing((i + 100) as u64, FiringState::Succeeded))
        .collect::<Vec<_>>();
    let cursor = HistoryCursor {
        created_ms: 100,
        id: original.last().unwrap().id,
    };
    let mut state = State {
        section: Section::RunHistory,
        history: original.clone().into(),
        history_next: Some(cursor.clone()),
        history_status: HistoryStatus::Loaded,
        ..Default::default()
    };
    // Three runs since: the newest page is them and the newest of the
    // loaded ones, and goes on below.
    let new = (0..3)
        .rev()
        .map(|i| history_firing(1000 + i, FiringState::Succeeded))
        .collect::<Vec<_>>();
    let page = new
        .iter()
        .chain(&original[..PAGE - 3])
        .cloned()
        .collect::<Vec<_>>();
    let Some(Effect::Request { sequence, .. }) = state.update(Action::Tick) else {
        panic!("history poll expected");
    };
    state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Ok(Response::History(history_page(page, true)))),
    });
    assert_eq!(
        state
            .history
            .iter()
            .map(|firing| firing.id)
            .collect::<Vec<_>>(),
        new.iter()
            .chain(&original)
            .map(|firing| firing.id)
            .collect::<Vec<_>>(),
        "new runs join at the top; the loaded ones stay beneath"
    );
    assert_eq!(
        state.history_next,
        Some(cursor.clone()),
        "older pages go on where they did"
    );
    state.pending = None;

    // More runs than a page holds: the newest page no longer reaches
    // the runs shown, so it replaces them rather than leave a gap.
    let burst = (0..PAGE)
        .rev()
        .map(|i| history_firing((5000 + i) as u64, FiringState::Succeeded))
        .collect::<Vec<_>>();
    let Some(Effect::Request { sequence, .. }) = state.update(Action::Tick) else {
        panic!("history poll expected");
    };
    let page = history_page(burst.clone(), true);
    let next = page.next.clone();
    state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Ok(Response::History(page))),
    });
    assert_eq!(
        state
            .history
            .iter()
            .map(|firing| firing.id)
            .collect::<Vec<_>>(),
        burst.iter().map(|firing| firing.id).collect::<Vec<_>>()
    );
    assert_eq!(state.history_next, next);

    // A failed read keeps what is shown for the next poll.
    let Some(Effect::Request { sequence, .. }) = state.update(Action::Tick) else {
        panic!("history poll expected");
    };
    state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Err("offline".into())),
    });
    assert_eq!(
        state.history.len(),
        PAGE,
        "failed refresh retains the history shown"
    );
    Outline::of(&state, 900.0, 700.0).text("These runs may be out of date. Trying again.");
}

#[test]
fn an_initially_empty_history_can_populate_one_bounded_page_automatically() {
    use crate::automations::{FiringState, HistoryPage};
    let mut state = State {
        section: Section::RunHistory,
        history_status: HistoryStatus::Loaded,
        ..Default::default()
    };
    let Some(Effect::Request { sequence, .. }) = state.update(Action::Tick) else {
        panic!("empty history poll expected");
    };
    let newest = history_firing(100, FiringState::Succeeded);
    state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Ok(Response::History(HistoryPage {
            firings: vec![newest.clone()],
            next: None,
        }))),
    });
    assert_eq!(state.history.len(), 1);
    assert_eq!(state.history[0].id, newest.id);
}

#[test]
fn selecting_an_automation_loads_history_and_distinguishes_failure_from_empty() {
    let mut state = State::default();
    let automation = automation();
    let Some(Effect::Request { sequence, .. }) = state.update(Action::Select(automation.id)) else {
        panic!("definition request expected");
    };
    assert!(state.selected.is_none());
    let Some(Effect::Request { sequence, request }) = state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Ok(Response::Automation(Box::new(automation.clone())))),
    }) else {
        panic!("history request expected after selection");
    };
    assert!(
        matches!(request, Request::History { id: Some(id), before: None, .. } if id == automation.id)
    );
    assert_eq!(state.history_status, HistoryStatus::Loading);
    state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Err("offline".into())),
    });
    assert_eq!(
        state.history_status,
        HistoryStatus::Failed("offline".into())
    );
    let Some(Effect::Request { sequence, .. }) = state.update(Action::History) else {
        panic!("history retry expected");
    };
    state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Ok(Response::History(crate::automations::HistoryPage {
            firings: Vec::new(),
            next: None,
        }))),
    });
    assert_eq!(state.history_status, HistoryStatus::Loaded);
    assert!(state.history.is_empty());
}

#[test]
fn all_automation_history_is_independent_of_current_definition_selection() {
    let mut state = State {
        selected: Some(automation()),
        ..Default::default()
    };
    let Some(Effect::Request {
        request:
            Request::History {
                id: None,
                before: None,
                ..
            },
        ..
    }) = state.update(Action::AllHistory)
    else {
        panic!("global history request expected")
    };
    assert!(state.selected.is_none());
    assert_eq!(state.section(), Section::RunHistory);
    state.pending = None;
    assert!(matches!(
        state.update(Action::Tick),
        Some(Effect::Request {
            request: Request::History {
                id: None,
                before: None,
                ..
            },
            ..
        })
    ));
    state.pending = None;
    assert!(matches!(
        state.update(Action::Refresh),
        Some(Effect::Request {
            request: Request::History {
                id: None,
                before: None,
                ..
            },
            ..
        })
    ));
}

/// One press turns it on or runs it, and agrees only to what was drawn beside
/// the button.
#[test]
fn a_press_agrees_to_the_automation_that_was_shown() {
    let changes: [fn(&mut Automation); 2] = [
        |automation| automation.revision += 1,
        |automation| automation.definition.command = running(8),
    ];
    for action in [BotAction::Enable, BotAction::Run] {
        let mut selected = automation();
        selected.definition.command = running(7);
        let mut state = State {
            selected: Some(selected.clone()),
            ..State::default()
        };
        let press = pressed(&state, action);
        for change in changes {
            state.selected = Some(selected.clone());
            change(state.selected.as_mut().unwrap());
            assert!(state.update(press.clone()).is_none());
            assert!(state.pending.is_none(), "nothing is asked of the daemon");
            assert!(state.error.is_some(), "and that is said");
        }
        state.selected = Some(selected.clone());
        match sent(state.update(press)) {
            Some(Request::SetEnabled {
                revision,
                enabled: true,
                confirmed: true,
                shown_command: Some(7),
                ..
            }) if action == BotAction::Enable => assert_eq!(revision, selected.revision),
            Some(Request::RunNow {
                execution_revision,
                confirmed: true,
                shown_command: Some(7),
                ..
            }) if action == BotAction::Run => {
                assert_eq!(execution_revision, selected.execution_revision);
            }
            other => panic!("{action:?} asked {other:?}"),
        }
        assert!(state.question().is_none());
    }
}

/// The daemon may refuse because the automation or its command changed since
/// it was read here: it is read again before anything else can be pressed.
#[test]
fn a_refused_press_reads_the_automation_again() {
    let mut shown = automation();
    shown.definition.command = running(7);
    let mut state = State {
        rows: vec![shown.summary(None)].into(),
        list_status: ListStatus::Loaded,
        history_status: HistoryStatus::Loaded,
        selected: Some(shown.clone()),
        ..State::default()
    };
    state.update(pressed(&state, BotAction::Enable)).unwrap();
    let why = "The saved command \"Look into\" was changed after you read it here.";
    assert!(answer(&mut state, Err(why.into())).is_none());
    assert_eq!(said(&state, why), 1);
    assert_eq!(switch(&state), (false, false));

    let read = sent(state.update(Action::Tick));
    assert!(matches!(read, Some(Request::Show { id }) if id == shown.id));
    let mut now = shown;
    now.definition.command = running(8);
    now.definition.prompt = "Now it says this".into();
    answer(&mut state, Ok(Response::Automation(Box::new(now))));
    assert_eq!(said(&state, "Now it says this"), 1);
    assert_eq!(said(&state, why), 1, "it still says why");
    state.pending = None;
    let press = pressed(&state, BotAction::Enable);
    assert!(matches!(
        sent(state.update(press)),
        Some(Request::SetEnabled {
            shown_command: Some(8),
            ..
        })
    ));
}

#[test]
fn uncertain_manual_reply_reuses_its_idempotency_key() {
    let mut state = State {
        selected: Some(automation()),
        ..State::default()
    };
    let Some(Effect::Request {
        sequence,
        request: original,
    }) = state.update(pressed(&state, BotAction::Run))
    else {
        panic!("expected run request");
    };
    state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Err("Connection lost after send".into())),
    });
    let Some(Effect::Request { request: retry, .. }) =
        state.update(pressed(&state, BotAction::Run))
    else {
        panic!("expected retry");
    };
    assert_eq!(
        retry, original,
        "transport ambiguity cannot mint a second run"
    );
}

#[test]
fn a_page_shows_paths_from_home_and_times_by_day() {
    let home = directories::UserDirs::new().unwrap().home_dir().to_owned();
    let mut selected = automation();
    let project = home.join("projects/acme-api");
    selected.definition.agent.target.repository = project.clone();
    selected.definition.agent.target.directory = project;
    selected.definition.when = When::Schedule(Schedule {
        pattern: SchedulePattern::Weekdays {
            hour: 8,
            minute: 30,
        },
        timezone: "America/New_York".into(),
    });
    // Use a date before Vancouver's 2026 switch to year-round UTC-7.
    let raw = "2025-12-02T08:30";
    let due: jiff::Timestamp = "2025-12-02T13:30:00Z".parse().unwrap();
    selected.next = Some(crate::automations::Occurrence {
        due_ms: due.as_millisecond() as u64,
        local: raw.into(),
    });
    selected.enabled = true;
    // Late on Monday evening in Vancouver, already Tuesday in New York.
    let now = "2025-12-02T07:40:00Z".parse().unwrap();
    let read_in = |zone: &str| State {
        calendar: Some(Calendar::new(now, jiff::tz::db().get(zone).unwrap())),
        rows: vec![selected.summary(None)].into(),
        selected: Some(selected.clone()),
        ..Default::default()
    };
    let vancouver = read_in("America/Vancouver");
    let outline = Outline::of(&vancouver, 900.0, 700.0);
    outline.text("Weekdays at 08:30 America/New_York");
    outline.text("Next: Tomorrow at 05:30 (08:30 America/New_York)");
    outline.text("~/projects/acme-api");
    let home = home.to_string_lossy();
    assert!(
        !outline
            .texts
            .iter()
            .any(|(text, _)| text.contains(raw) || text.contains(home.as_ref())),
        "{:?}",
        outline.texts
    );
    // In the schedule's own zone, no line names it.
    let new_york = Outline::of(&read_in("America/New_York"), 900.0, 700.0);
    new_york.text("Weekdays at 08:30");
    new_york.text("Next: Today at 08:30");
}

/// A wrong click doesn't cost its whole wait: another automation can be chosen
/// while one is read, and the late reply for the first changes nothing.
#[test]
fn another_automation_can_be_chosen_while_one_is_read() {
    let first = automation();
    let mut second = automation();
    second.definition.name = "Weekly audit".into();
    let mut state = State {
        rows: vec![first.summary(None), second.summary(None)].into(),
        list_status: ListStatus::Loaded,
        ..Default::default()
    };
    let asked = |effect| match effect {
        Some(Effect::Request {
            sequence,
            request: Request::Show { id },
        }) => (sequence, id),
        _ => panic!("expected a read of one automation"),
    };
    let (late, id) = asked(state.update(Action::Select(first.id)));
    assert_eq!(id, first.id);
    assert!(state.update(Action::Select(first.id)).is_none());
    assert!(state.update(Action::New).is_none());
    let (sequence, id) = asked(state.update(Action::Select(second.id)));
    assert_eq!((id, state.current_row()), (second.id, Some(second.id)));

    let reply = |sequence, automation: &Automation| Action::Received {
        sequence,
        result: std::sync::Arc::new(Ok(Response::Automation(Box::new(automation.clone())))),
    };
    state.update(reply(late, &first));
    assert!(state.selected.is_none());
    let runs = state.update(reply(sequence, &second));
    assert!(matches!(
        runs,
        Some(Effect::Request {
            request: Request::History { .. },
            ..
        })
    ));
    assert_eq!(state.selected.as_ref().map(|it| it.id), Some(second.id));

    // Nor does it cost the wait for its runs.
    assert!(state.update(Action::Select(second.id)).is_none());
    let (_, id) = asked(state.update(Action::Select(first.id)));
    assert_eq!((id, state.current_row()), (first.id, Some(first.id)));
}

#[test]
fn stale_response_cannot_replace_the_current_automation_view() {
    let mut state = State::default();
    let Some(Effect::Request { sequence, .. }) = state.update(Action::Refresh) else {
        panic!("expected query");
    };
    state.update(Action::Received {
        sequence: sequence.wrapping_sub(1),
        result: std::sync::Arc::new(Ok(Response::Automation(Box::new(automation())))),
    });
    assert!(state.selected.is_none());
    assert!(state.pending.is_some());
}

fn models() -> Models {
    let model = |id: &str, reasoning: &[&str]| Model {
        id: id.into(),
        label: id.to_uppercase(),
        reasoning: reasoning.iter().map(|&effort| effort.into()).collect(),
    };
    Models {
        latest: BTreeMap::from([(
            Provider::Codex,
            vec![
                model("luna", &["low", "medium", "high"]),
                model("sol", &["medium", "xhigh"]),
                model("plain", &[]),
            ],
        )]),
        accounts: BTreeMap::new(),
    }
}

/// An editor open on a saved Codex definition with every choice present.
fn editing(model: Option<&str>, effort: Option<&str>) -> (State, Automation) {
    let mut existing = automation();
    let agent = &mut existing.definition.agent;
    agent.provider = Provider::Codex;
    agent.account = Some(crate::account::Account::system(Provider::Codex).id());
    agent.model = model.map(Into::into);
    agent.reasoning_effort = effort.map(Into::into);
    let agent = existing.definition.agent.clone();
    let mut state = State {
        selected: Some(existing.clone()),
        ..State::default()
    };
    state.set_choices(
        vec![TargetChoice {
            project: "Fixture".into(),
            label: "Fixture".into(),
            main: true,
            target: agent.target.clone(),
            defaults: BTreeMap::new(),
            own: BTreeSet::new(),
            may_leave: Arc::default(),
        }],
        vec![AccountChoice {
            label: "Codex".into(),
            provider: Provider::Codex,
            id: agent.account.clone().unwrap(),
            new_chats: false,
            left: None,
        }],
        models(),
    );
    state.update(Action::Edit);
    (state, existing)
}

/// The models offered are those of the account the runs use: the one chosen, or
/// the project's own under Auto. A saved model it doesn't list stays as saved.
#[test]
fn the_models_offered_are_the_accounts_own() {
    let own: AccountId = "codex/6f0a5e54-6b0c-4a5c-9a7e-0f8f2f1f7a11"
        .parse()
        .unwrap();
    let (mut state, existing) = editing(Some("sol"), Some("xhigh"));
    let project = existing.definition.agent.account.clone().unwrap();
    let mut targets = state.targets.clone();
    targets[0].defaults = BTreeMap::from([(Provider::Codex, project.clone())]);
    let mut accounts = state.accounts.clone();
    accounts.push(AccountChoice {
        label: "Other".into(),
        provider: Provider::Codex,
        id: own.clone(),
        new_chats: false,
        left: None,
    });
    let mut models = models();
    let latest = models.latest[&Provider::Codex].clone();
    models.accounts = BTreeMap::from([(own, latest[..1].to_vec())]);
    state.set_choices(targets, accounts, models);
    state.draft = None;
    state.update(Action::Edit);
    let offered = |state: &State| {
        let draft = state.draft.as_ref().unwrap();
        let models = draft.models(&state.models);
        (models.len(), draft.launch.listed(models).is_none())
    };
    assert_eq!(offered(&state), (3, false), "its own list isn't known");

    let other = state.accounts.len() - 1;
    state.update(Action::Account(DraftAccount::Listed(other)));
    assert_eq!(offered(&state), (1, true));
    let draft = state.draft.as_ref().unwrap();
    assert_eq!(draft.launch.model, "sol");
    assert_eq!(saved_effort(&state).unwrap().as_deref(), Some("xhigh"));

    state.update(Action::Account(DraftAccount::Auto));
    assert_eq!(offered(&state), (3, false));
    state.models.accounts.insert(project, latest[1..].to_vec());
    assert_eq!(offered(&state), (2, false));
}

fn saved_effort(state: &State) -> Result<Option<String>, String> {
    let draft = state.draft.as_ref().unwrap();
    draft
        .definition(&state.models, &[])
        .map(|definition| definition.agent.reasoning_effort)
}

#[test]
fn a_new_automation_needs_only_its_instructions_and_name() {
    let (mut state, _) = editing(None, None);
    state.update(Action::CancelEdit);
    state.update(Action::New);
    state.update(Action::Agent(1));
    state.update(Action::Field(Field::Name, "Daily review".into()));
    state.update(Action::Field(Field::Timezone, "UTC".into()));
    state.update(Action::Prompt(text_editor::Action::Edit(
        text_editor::Edit::Insert('x'),
    )));

    let Some(Effect::Request {
        request: Request::Create { definition, .. },
        ..
    }) = state.update(Action::Save)
    else {
        panic!("a new automation should save: {:?}", state.error);
    };
    assert_eq!(definition.name, "Daily review");
    assert_eq!(definition.visibility, None);
}

/// One field takes a time the ways people type one, and refuses one that
/// could mean two times.
#[test]
fn a_time_is_read_as_people_type_it() {
    for (typed, time) in [
        ("9", (9, 0)),
        ("9:30", (9, 30)),
        (" 09:30 ", (9, 30)),
        ("9.30", (9, 30)),
        ("21:30", (21, 30)),
        ("0:05", (0, 5)),
        ("9 pm", (21, 0)),
        ("9:30PM", (21, 30)),
        ("9:30 a.m.", (9, 30)),
        ("12 am", (0, 0)),
        ("12:15 pm", (12, 15)),
    ] {
        assert_eq!(parse_time(typed), Some(time), "{typed:?}");
    }
    for typed in [
        "", "pm", ":30", "9:", "9:3", "9:60", "24:00", "13 pm", "0 am", "+9", "nine", "9:30:00",
    ] {
        assert_eq!(parse_time(typed), None, "{typed:?}");
    }
    for (hour, minute) in [(0, 0), (9, 5), (23, 59)] {
        assert_eq!(parse_time(&clock_time(hour, minute)), Some((hour, minute)));
    }
}

#[test]
fn a_typed_time_is_saved_for_every_schedule_that_has_one() {
    let (mut state, _) = editing(None, None);
    state.update(Action::Field(Field::Time, "6:45 pm".into()));
    let pattern = |state: &State| {
        let schedule = state.draft.as_ref().unwrap().schedule();
        schedule.map(|schedule| schedule.pattern)
    };
    let (hour, minute) = (18, 45);
    for (index, expected) in [
        (1, SchedulePattern::Daily { hour, minute }),
        (2, SchedulePattern::Weekdays { hour, minute }),
        (
            3,
            SchedulePattern::Weekly {
                weekday: 1,
                hour,
                minute,
            },
        ),
    ] {
        state.update(Action::Schedule(index));
        assert_eq!(pattern(&state), Ok(expected));
    }
    state.update(Action::Field(Field::Time, "later".into()));
    assert_eq!(
        pattern(&state),
        Err("Enter a time, such as 9:30 or 21:30".into())
    );
    // An hourly schedule has a minute and no time of day.
    state.update(Action::Schedule(0));
    state.update(Action::Field(Field::Minute, "15".into()));
    assert_eq!(pattern(&state), Ok(SchedulePattern::Hourly { minute: 15 }));
}

#[test]
fn a_name_is_suggested_from_how_the_instructions_begin() {
    for (line, name) in [
        (
            "Summarize what changed overnight.",
            "Summarize what changed overnight",
        ),
        ("## Check the build. Then report.", "Check the build"),
        ("- Is main green? If not, say why.", "Is main green"),
        ("Bump  1.2 to 1.3", "Bump 1.2 to 1.3"),
        ("***", ""),
        ("", ""),
        (
            "Read every open pull request and tell me which of them can merge",
            "Read every open pull request and tell me",
        ),
    ] {
        assert_eq!(name_from(line), name, "{line:?}");
    }
    let unbroken = "\u{1f980}a\u{1f980}".repeat(200);
    assert!(name_from(&unbroken).len() <= crate::automations::MAX_NAME_BYTES);
}

/// The name can be left alone; a typed one is kept.
#[test]
fn a_new_automation_is_named_from_its_instructions_unless_one_is_typed() {
    let (mut state, _) = editing(None, None);
    state.update(Action::CancelEdit);
    state.update(Action::New);
    state.update(Action::Agent(1));
    state.update(Action::Field(Field::Timezone, "UTC".into()));
    let save = |state: &State| {
        let draft = state.draft.as_ref().unwrap();
        draft.definition(&state.models, &[]).map(|saved| saved.name)
    };
    assert_eq!(save(&state), Err("Say what the agent should do".into()));
    state.update(Action::Prompt(text_editor::Action::Edit(
        text_editor::Edit::Paste(std::sync::Arc::new(
            "\nTriage new issues. Label each.".into(),
        )),
    )));
    assert_eq!(save(&state).as_deref(), Ok("Triage new issues"));
    state.update(Action::Field(Field::Name, " Triage ".into()));
    assert_eq!(save(&state).as_deref(), Ok("Triage"));
}

/// What names it, starts it and where it works come first, then what it is
/// told, then who runs it, under headings that start at one edge.
#[test]
fn the_form_keeps_one_order_at_any_width() {
    let (state, _) = editing(None, None);
    for width in [560.0, 1200.0] {
        let outline = Outline::of(&state, width, 2400.0);
        let rows = ["Name", "Trigger", "Project", "Agent", "Account", "Model"]
            .map(|row| outline.text(row));
        let [instructions, runs] = ["Instructions", "How it runs"].map(|title| outline.text(title));
        assert!(
            rows.is_sorted_by(|above, below| above.y < below.y && above.x == below.x),
            "{width}"
        );
        assert!(
            rows[2].y < instructions.y && instructions.y < runs.y,
            "{width}"
        );
        assert!(runs.y < rows[3].y && runs.x == instructions.x, "{width}");
    }
}

/// Saving stays in reach at any width, and why it was refused stands under it,
/// above the form that scrolls, whose fields keep their places in the tree.
#[test]
fn a_refused_save_says_why_beneath_save() {
    let (mut state, _) = editing(None, None);
    for width in [360.0, 560.0, 1200.0] {
        state.error = None;
        let before = Outline::of(&state, width, 700.0);
        let save = before.text("Save");
        assert!(save.x + save.width <= width, "{width}: {save:?}");
        state.error = Some("The account is signed out".into());
        let after = Outline::of(&state, width, 700.0);
        let why = after.text("The account is signed out");
        assert_eq!(after.text("Save"), save, "{width}");
        assert!(save.y + save.height <= why.y, "{width}");
        assert!(why.y + why.height <= after.text("Name").y, "{width}");
    }
}

/// Everything a run of a new automation would use is on the form, without
/// anything to open first.
#[test]
fn a_new_automation_shows_every_setting() {
    let mut state = State::default();
    state.set_choices(
        vec![TargetChoice {
            project: "Fixture".into(),
            label: "Fixture".into(),
            main: true,
            target: automation().definition.agent.target,
            defaults: BTreeMap::new(),
            own: BTreeSet::new(),
            may_leave: Arc::default(),
        }],
        vec![AccountChoice {
            label: "Work".into(),
            provider: Provider::Claude,
            id: crate::account::Account::system(Provider::Claude).id(),
            new_chats: false,
            left: None,
        }],
        Models::default(),
    );
    state.update(Action::New);
    let shows = |state: &State, label: &str| {
        Outline::of(state, 1200.0, 2400.0)
            .texts
            .iter()
            .any(|(text, _)| text == label)
    };
    for label in [
        "New bot",
        "Name",
        "Trigger",
        "Repeats",
        "Project",
        "Instructions",
        "Agent",
        "Model",
        "Permissions",
        "Keep the same chat for",
        "If it fails, the agent isn’t started.",
    ] {
        assert!(shows(&state, label), "{label}");
    }
    // What is as anyone would have it, or has one choice, goes without saying.
    for label in ["Time", "Timezone", "Worktree", "Account"] {
        assert!(!shows(&state, label), "{label}");
    }
    // The title is the name it will have.
    state.update(Action::Field(Field::Name, "Morning review".into()));
    assert!(shows(&state, "Morning review") && !shows(&state, "New bot"));

    // No command decides whether one answers prompts.
    state.update(Action::Trigger(PERMISSION_PROMPT));
    for label in ["Projects", "Permissions", "Keep the same chat for"] {
        assert!(shows(&state, label), "{label}");
    }
    for label in ["Repeats", "If it fails, the agent isn’t started."] {
        assert!(!shows(&state, label), "{label}");
    }
}

/// Each agent is offered once, and one turned off only to a bot saved on it.
/// An account that is gone is none of its agent's, and the row says so.
#[test]
fn an_agent_is_chosen_apart_from_its_account() {
    let work = account("Work", Provider::Claude);
    let mut selected = automation();
    selected.definition.agent.provider = Provider::Claude;
    selected.definition.agent.account = Some(account("Gone", Provider::Claude).id);
    let mut state = State {
        selected: Some(selected),
        turned_off: BTreeSet::from([Provider::Claude, Provider::Codex]),
        ..State::default()
    };
    state.set_choices(Vec::new(), vec![work], Models::default());
    state.update(Action::Edit);
    let claude = provider_index(Provider::Claude).unwrap();
    let omp = provider_index(Provider::Omp).unwrap();
    let offered = |state: &State| {
        let draft = state.draft.as_ref().unwrap();
        draft.offered_providers(&state.turned_off)
    };
    let expected: Vec<_> = (0..AUTOMATION_PROVIDERS.len())
        .filter(|index| AUTOMATION_PROVIDERS[*index] != Provider::Codex)
        .collect();
    assert_eq!(offered(&state), expected);
    let accounts = |state: &State| state.draft.as_ref().unwrap().account_choices();
    assert_eq!(
        accounts(&state),
        Some(vec![DraftAccount::Auto, DraftAccount::Listed(0)])
    );
    const GONE: &str = "The account it was saved with is no longer listed. Choose another.";
    let outline = Outline::of(&state, 1200.0, 2400.0);
    assert!(outline.text("Account").y < outline.text(GONE).y);
    assert!(outline.text(GONE).y < outline.text("Model").y);

    // Another agent has none to choose among, and leaves the way back.
    state.update(Action::Agent(omp));
    assert_eq!(accounts(&state), None);
    assert_eq!(offered(&state), expected);
    assert!(!Outline::of(&state, 1200.0, 2400.0).says("Account"));
    state.update(Action::Agent(claude));
    assert_eq!(selected_account(&state), "Gone");
    assert!(!state.draft.as_ref().unwrap().dirty());
}

/// A bot kept to its agent's only account can be let go of it, and be kept to
/// it again. One that never was has nothing to choose.
#[test]
fn an_only_account_is_a_choice_to_a_bot_kept_to_it() {
    let (mut state, existing) = editing(None, None);
    let offers = |state: &State| Outline::of(state, 1200.0, 2400.0).says("Account");
    assert!(offers(&state));
    state.update(Action::Account(DraftAccount::Auto));
    assert!(offers(&state));
    state.update(Action::Account(DraftAccount::Listed(0)));
    assert_eq!(selected_account(&state), "Codex");

    let mut selected = existing;
    selected.definition.agent.account = None;
    state.selected = Some(selected);
    state.draft = None;
    state.update(Action::Edit);
    assert!(!offers(&state));
}

/// Another agent starts on Auto, with what it has in common with the one
/// before. Going back before saving finds everything as it was.
#[test]
fn an_agent_left_and_returned_to_keeps_what_was_chosen() {
    let (mut state, _) = editing(Some("sol"), Some("xhigh"));
    let [codex, claude, antigravity] = [Provider::Codex, Provider::Claude, Provider::Antigravity]
        .map(|agent| provider_index(agent).unwrap());
    let listed = &state.models.latest[&Provider::Codex];
    let (luna, mut sol) = (listed[0].clone(), listed[1].clone());
    sol.reasoning = vec!["medium".into()];
    state.models.latest.insert(Provider::Claude, vec![luna]);
    state.models.latest.insert(Provider::Antigravity, vec![sol]);
    let chosen = |state: &State| {
        let draft = state.draft.as_ref().unwrap();
        let (model, effort) = (draft.launch.model(), draft.launch.effort.clone());
        (model, effort, draft.permission.clone(), draft.account)
    };
    let nothing = (None, None, String::new(), DraftAccount::Auto);
    state.update(Action::Permission(3));
    let before = chosen(&state);
    assert_eq!(before.0.as_deref(), Some("sol"));
    assert!(!before.2.is_empty() && before.3 == DraftAccount::Listed(0));

    // The model this one lists too, without an effort it lacks.
    state.update(Action::Agent(antigravity));
    assert_eq!(
        chosen(&state),
        (Some("sol".into()), None, String::new(), DraftAccount::Auto)
    );
    // This one lists no such model.
    state.update(Action::Agent(codex));
    state.update(Action::Agent(claude));
    assert_eq!(chosen(&state), nothing);
    state.update(Action::Model(ModelChoice::Listed("luna".into())));
    state.update(Action::Effort(Some("high".into())));
    let there = chosen(&state);

    state.update(Action::Agent(codex));
    assert_eq!(chosen(&state), before);
    state.update(Action::Permission(0));
    let draft = state.draft.as_ref().unwrap();
    assert!(!draft.dirty() && draft.account_chosen == draft.saved.as_ref().unwrap().account_chosen);
    // An effort goes along where the model there has it.
    state.update(Action::Model(ModelChoice::Listed("luna".into())));
    state.update(Action::Effort(Some("medium".into())));
    state.update(Action::Agent(claude));
    assert_eq!(chosen(&state), there);

    // Left unsaved there, what it was saved with still waits.
    let left = state.unsent();
    state.restore_unsent(left);
    state.draft = None;
    state.update(Action::Edit);
    assert_eq!(chosen(&state), there);
    state.update(Action::Agent(codex));
    assert_eq!(
        chosen(&state),
        (
            Some("sol".into()),
            Some("xhigh".into()),
            String::new(),
            DraftAccount::Listed(0)
        )
    );
}

/// What an agent only came with isn't chosen for it: it comes again with what
/// the one before has by then.
#[test]
fn an_agent_only_looked_at_is_new_again() {
    let (mut state, _) = editing(None, None);
    state.update(Action::CancelEdit);
    state.update(Action::New);
    let [codex, claude] =
        [Provider::Codex, Provider::Claude].map(|agent| provider_index(agent).unwrap());
    let permit = |state: &mut State, mode: &str| {
        let choices = state.draft.as_ref().unwrap().permission_choices();
        let index = choices.iter().position(|choice| choice == mode).unwrap();
        state.update(Action::Permission(index));
    };
    let permission = |state: &State| state.draft.as_ref().unwrap().permission.clone();
    state.update(Action::Agent(codex));
    permit(&mut state, "never/danger-full-access");
    // People see one name for it on both.
    state.update(Action::Agent(claude));
    assert_eq!(permission(&state), "bypassPermissions");
    state.update(Action::Agent(codex));
    permit(&mut state, "never/read-only");
    state.update(Action::Agent(claude));
    assert_eq!(permission(&state), "");
    permit(&mut state, "plan");
    state.update(Action::Agent(codex));
    assert_eq!(permission(&state), "never/read-only");
    state.update(Action::Agent(claude));
    assert_eq!(permission(&state), "plan");
}

/// The account menu says what each account has left now, rather than when the
/// form opened.
#[test]
fn an_account_is_offered_with_what_it_has_left() {
    let (mut state, _) = editing(None, None);
    let shown = |state: &State| {
        let draft = state.draft.as_ref().unwrap();
        draft.account_options(&draft.account_choices().unwrap(), &state.accounts)
    };
    let names = vec![AUTO.to_owned(), "Codex".to_owned()];
    assert_eq!(
        shown(&state),
        (names.clone(), vec![String::new(), String::new()])
    );
    let mut accounts = state.accounts.clone();
    accounts[0].left = Some("Weekly: 43% left".into());
    state.set_labels(accounts, true);
    assert_eq!(
        shown(&state),
        (names, vec![String::new(), "Weekly: 43% left".into()])
    );
}

/// The default may name another provider than the one chosen since, whose
/// account can't run it.
#[test]
fn restoring_a_built_in_leaves_another_providers_account() {
    let (mut state, existing) = editing(None, None);
    state.update(Action::CancelEdit);
    state.accounts.push(account("Claude", Provider::Claude));
    for provider in [existing.definition.agent.provider, Provider::Claude] {
        let mut selected = existing.clone();
        let mut definition = builtin::default_at(
            builtin::PERMISSION_REVIEWER,
            2,
            existing.definition.agent.target.clone(),
        )
        .unwrap();
        let default = definition.agent.provider;
        definition.agent.provider = provider;
        let account = state
            .accounts
            .iter()
            .find(|account| account.provider == provider)
            .map(|account| account.id.clone());
        definition.agent.account = account.clone();
        selected.definition = definition;
        state.selected = Some(selected);
        state.update(Action::RestoreDefault);
        let restored = state
            .draft
            .take()
            .unwrap()
            .definition(&state.models, &[])
            .unwrap();
        assert_eq!(restored.agent.provider, default);
        assert_eq!(
            restored.agent.account,
            account.filter(|_| provider == default)
        );
    }
}

/// The form shows the default's one trigger, so it says that others go.
#[test]
fn restoring_a_built_in_says_that_its_other_triggers_go() {
    let (mut state, existing) = editing(None, None);
    state.update(Action::CancelEdit);
    let target = existing.definition.agent.target.clone();
    let mut selected = existing;
    selected.definition = builtin::default(builtin::PERMISSION_REVIEWER, target).unwrap();
    let schedule = automation().definition.when;
    selected.definition.add_trigger(schedule).unwrap();
    state.selected = Some(selected);
    let line = "Saving removes its other triggers.";
    state.update(Action::Edit);
    assert_eq!(said(&state, line), 0);
    state.update(Action::CancelEdit);
    state.update(Action::RestoreDefault);
    assert_eq!(said(&state, line), 1);
    assert_eq!(said(&state, "Other triggers"), 0);
}

#[test]
fn restoring_a_built_in_keeps_only_a_reuse_time_the_person_chose() {
    let (mut state, existing) = editing(None, None);
    state.update(Action::CancelEdit);
    let restored = |state: &mut State, version: u32, change: &dyn Fn(&mut Definition)| {
        let mut selected = existing.clone();
        let mut definition = builtin::default_at(
            builtin::PERMISSION_REVIEWER,
            version,
            existing.definition.agent.target.clone(),
        )
        .unwrap();
        definition.agent.account = existing.definition.agent.account.clone();
        definition.name = "My reviewer".into();
        change(&mut definition);
        selected.definition = definition;
        state.selected = Some(selected);
        state.update(Action::RestoreDefault);
        let definition = state
            .draft
            .take()
            .unwrap()
            .definition(&state.models, &[])
            .unwrap();
        assert_eq!(definition.name, "Permission reviewer");
        definition.reuse_minutes
    };
    let default = Some(builtin::REVIEWER_REUSE_MINUTES);
    // One from before built-ins had a reuse time takes the default.
    assert_eq!(restored(&mut state, 1, &|_| {}), default);
    // As does one switched to a fresh agent each run.
    let fresh = |definition: &mut Definition| {
        definition.session_mode = SessionMode::Fresh;
        definition.reuse_minutes = None;
    };
    assert_eq!(restored(&mut state, 2, &fresh), default);
    // One the person chose, even never, stays.
    assert_eq!(
        restored(&mut state, 2, &|definition| definition.reuse_minutes =
            Some(5)),
        Some(5)
    );
    assert_eq!(
        restored(&mut state, 2, &|definition| definition.reuse_minutes = None),
        None
    );
}

#[test]
fn a_reuse_time_is_offered_with_a_saved_one_and_saves_only_while_reusing() {
    assert_eq!(reuse_time_label(None), "Never");
    assert_eq!(reuse_time_label(Some(1)), "1 minute");
    assert_eq!(reuse_time_label(Some(45)), "45 minutes");
    assert_eq!(reuse_time_label(Some(240)), "4 hours");
    assert_eq!(reuse_time_label(Some(2 * 24 * 60)), "2 days");
    assert_eq!(reuse_time_label(Some(7 * 24 * 60)), "1 week");

    let (mut state, mut existing) = editing(None, None);
    state.update(Action::CancelEdit);
    existing.definition.session_mode = SessionMode::Reuse;
    existing.definition.reuse_minutes = Some(45);
    state.selected = Some(existing.clone());
    state.update(Action::Edit);
    let times = state.draft.as_ref().unwrap().reuse_times();
    assert_eq!(
        times,
        [
            Some(15),
            Some(30),
            Some(45),
            Some(60),
            Some(240),
            Some(1440),
            Some(10080),
            None
        ]
    );
    assert!(!state.draft_dirty());

    // Choosing another keeps the saved one offered, to choose again.
    state.update(Action::Keep(2));
    assert!(state.draft_dirty());
    assert_eq!(state.draft.as_ref().unwrap().reuse_times(), times);
    state.update(Action::Keep(3));
    assert!(!state.draft_dirty());
    state.update(Action::Keep(2));
    // A fresh agent each run has no reuse time to save.
    state.update(Action::Keep(0));
    let draft = state.draft.as_ref().unwrap();
    assert_eq!(
        draft.definition(&state.models, &[]).unwrap().reuse_minutes,
        None
    );
    state.update(Action::Keep(2));
    let Some(Effect::Request {
        request: Request::Edit { definition, .. },
        ..
    }) = state.update(Action::Save)
    else {
        panic!("the reuse time should save: {:?}", state.error);
    };
    assert_eq!(definition.reuse_minutes, Some(30));
    assert!(definition.same_execution_as(&existing.definition));
}

#[test]
fn a_saved_reasoning_effort_reopens_and_saves_unchanged() {
    let (state, existing) = editing(Some("luna"), Some("low"));
    let draft = state.draft.as_ref().unwrap();
    assert_eq!(draft.efforts(&state.models), ["low", "medium", "high"]);
    let unchanged = draft.definition(&state.models, &[]).unwrap();
    assert!(unchanged.saved_as(&existing.definition));
}

#[test]
fn efforts_follow_the_models_the_composer_lists() {
    let (mut state, _) = editing(Some("luna"), None);
    state.update(Action::Effort(Some("medium".into())));
    assert_eq!(saved_effort(&state), Ok(Some("medium".into())));
    // An effort carries over to a model that offers it, and only to one.
    state.update(Action::Model(ModelChoice::Listed("sol".into())));
    assert_eq!(saved_effort(&state), Ok(Some("medium".into())));
    state.update(Action::Model(ModelChoice::Listed("plain".into())));
    assert_eq!(saved_effort(&state), Ok(None));
    assert!(
        state
            .draft
            .as_ref()
            .unwrap()
            .efforts(&state.models)
            .is_empty()
    );
    state.update(Action::Model(ModelChoice::Listed("sol".into())));
    state.update(Action::Effort(Some("xhigh".into())));
    state.update(Action::Model(ModelChoice::Default));
    assert_eq!(saved_effort(&state), Ok(None));
    // A typed model keeps the effort chosen for it; the provider decides.
    state.update(Action::Model(ModelChoice::Listed("luna".into())));
    state.update(Action::Effort(Some("high".into())));
    state.update(Action::Model(ModelChoice::Custom));
    state.update(Action::Field(Field::Model, "gpt-future".into()));
    assert_eq!(saved_effort(&state), Ok(Some("high".into())));
    // Its field stays while the ID is cleared for another.
    state.update(Action::Field(Field::Model, String::new()));
    assert!(state.draft.as_ref().unwrap().launch.custom);
    // Model IDs and efforts belong to the provider they were chosen for.
    state.update(Action::Agent(provider_index(Provider::Claude).unwrap()));
    let draft = state.draft.as_ref().unwrap();
    assert!(draft.launch.model.is_empty() && draft.launch.effort.is_none());
}

#[test]
fn an_effort_the_listed_model_does_not_offer_is_refused_by_name() {
    // A definition written through the CLI is shown as saved, not dropped.
    let (state, _) = editing(Some("sol"), Some("low"));
    let draft = state.draft.as_ref().unwrap();
    assert_eq!(draft.efforts(&state.models), ["medium", "xhigh", "low"]);
    // Anything else about it can still be saved, and what it had chosen again.
    assert_eq!(saved_effort(&state), Ok(Some("low".into())));
    let mut state = state;
    state.update(Action::Field(Field::Name, "Renamed".into()));
    state.update(Action::Model(ModelChoice::Listed("sol".into())));
    assert_eq!(saved_effort(&state), Ok(Some("low".into())));
    // Another effort the model lacks is refused.
    state.update(Action::Effort(Some("max".into())));
    let error = saved_effort(&state).unwrap_err();
    assert!(
        error.contains("SOL doesn’t offer Max effort. Choose another, or Default."),
        "{error}"
    );
    // A model the provider has not listed cannot be checked here.
    let (state, _) = editing(Some("unlisted"), Some("low"));
    assert_eq!(saved_effort(&state), Ok(Some("low".into())));
}

#[test]
fn choosing_default_again_keeps_its_effort() {
    let (mut state, _) = editing(None, Some("high"));
    state.update(Action::Model(ModelChoice::Default));
    assert_eq!(saved_effort(&state), Ok(Some("high".into())));
    // The effort belongs to one provider all the same.
    state.update(Action::Agent(provider_index(Provider::Claude).unwrap()));
    assert_eq!(saved_effort(&state), Ok(None));
}

#[test]
fn another_model_asks_for_its_id() {
    let (mut state, _) = editing(None, None);
    state.update(Action::Model(ModelChoice::Custom));
    let error = saved_effort(&state).unwrap_err();
    assert!(error.contains("Enter the model’s ID"), "{error}");
    state.update(Action::Field(Field::Model, "gpt-future".into()));
    assert_eq!(saved_effort(&state), Ok(None));
}

/// What was saved is kept on the account it was saved for. Another account
/// may list the model without that effort, which its provider would lower or
/// refuse.
#[test]
fn an_effort_kept_from_another_account_is_checked_on_the_new_one() {
    let (mut state, _) = editing(Some("sol"), Some("low"));
    let mut accounts = state.accounts.clone();
    accounts.push(AccountChoice {
        id: "codex/6f0a5e54-6b0c-4a5c-9a7e-0f8f2f1f7a11"
            .parse()
            .unwrap(),
        ..accounts[0].clone()
    });
    state.set_choices(state.targets.clone(), accounts, models());
    state.draft = None;
    state.update(Action::Edit);
    assert_eq!(saved_effort(&state), Ok(Some("low".into())));

    for account in [DraftAccount::Listed(1), DraftAccount::Auto] {
        state.update(Action::Account(account));
        let error = saved_effort(&state).unwrap_err();
        assert!(error.contains("SOL doesn’t offer Low"), "{error}");
        // Its own account again keeps it.
        state.update(Action::Account(DraftAccount::Listed(0)));
        assert_eq!(saved_effort(&state), Ok(Some("low".into())));
    }

    state.update(Action::Account(DraftAccount::Listed(1)));
    state.update(Action::Effort(Some("medium".into())));
    assert_eq!(saved_effort(&state), Ok(Some("medium".into())));
}

/// A project's worktrees all use its accounts, so another of them is no other
/// account. Another project may be.
#[test]
fn another_worktree_of_the_project_keeps_the_saved_effort() {
    let (mut state, existing) = editing(Some("sol"), Some("xhigh"));
    let mut selected = existing;
    selected.definition.agent.account = None;
    selected.definition.agent.model = Some("plain".into());
    state.selected = Some(selected);
    let mut targets = state.targets.clone();
    let mut worktree = targets[0].clone();
    worktree.target.directory.push("worktree");
    let mut elsewhere = targets[0].clone();
    elsewhere.target.repository.push("elsewhere");
    elsewhere.target.directory.push("elsewhere");
    targets.extend([worktree, elsewhere]);
    state.set_choices(targets, state.accounts.clone(), models());
    state.draft = None;
    state.update(Action::Edit);
    assert_eq!(saved_effort(&state), Ok(Some("xhigh".into())));
    state.update(Action::Target(1));
    assert_eq!(saved_effort(&state), Ok(Some("xhigh".into())));
    state.update(Action::Target(2));
    assert_eq!(
        saved_effort(&state),
        Err("PLAIN doesn’t offer Extra high effort. Choose Default.".into())
    );
    state.update(Action::Effort(None));
    assert_eq!(saved_effort(&state), Ok(None));
}

/// Under Auto the form says which account a run uses: the project's, or the
/// one chosen for new chats, or else that cagents picks one each time.
#[test]
fn auto_says_which_account_runs_use() {
    let (mut state, _) = editing(None, None);
    let says = |state: &mut State, targets: Vec<TargetChoice>, accounts: Vec<AccountChoice>| {
        state.set_choices(targets, accounts, models());
        state.draft = None;
        state.update(Action::Edit);
        state.update(Action::Account(DraftAccount::Auto));
        state.draft.as_ref().unwrap().auto_account()
    };
    let mut targets = state.targets.clone();
    let mut accounts = state.accounts.clone();
    accounts[0].label = "Work".into();
    assert_eq!(
        says(&mut state, targets.clone(), accounts.clone()),
        None,
        "a project that isn't open may have an account of its own"
    );
    targets[0].defaults = BTreeMap::from([(Provider::Codex, accounts[0].id.clone())]);
    assert_eq!(
        says(&mut state, targets.clone(), accounts.clone()).as_deref(),
        Some("Runs use Work.")
    );

    let personal: AccountId = "codex/6f0a5e54-6b0c-4a5c-9a7e-0f8f2f1f7a11"
        .parse()
        .unwrap();
    accounts.push(AccountChoice {
        label: "Personal".into(),
        id: personal.clone(),
        ..accounts[0].clone()
    });
    assert_eq!(
        says(&mut state, targets.clone(), accounts.clone()).as_deref(),
        Some("Each run uses whichever account has the most usage to spare.")
    );
    accounts[0].new_chats = true;
    assert_eq!(
        says(&mut state, targets.clone(), accounts.clone()).as_deref(),
        Some("Runs use Work, or another account while it’s out of usage.")
    );
    targets[0].defaults = BTreeMap::from([(Provider::Codex, personal)]);
    targets[0].own = BTreeSet::from([Provider::Codex]);
    assert_eq!(
        says(&mut state, targets, accounts).as_deref(),
        Some("Runs use Personal, this project’s account.")
    );
    let shown = Outline::of(&state, 900.0, 2400.0);
    assert!(shown.says("Runs use Personal, this project’s account."));

    // Outside a project only the new chats' choice counts.
    state.draft.as_mut().unwrap().project_agnostic = true;
    assert_eq!(
        state.draft.as_ref().unwrap().auto_account().as_deref(),
        Some("Runs use Work, or another account while it’s out of usage.")
    );
}

/// What the Model select offers and has, and whether a field for another
/// shows.
fn model_row(state: &State) -> (Vec<String>, String, bool) {
    let draft = state.draft.as_ref().unwrap();
    let (labels, choices, selected) = draft
        .launch
        .model_options(draft.models(&state.models), |id| {
            state.models.label(provider(draft.provider), id)
        });
    assert_eq!(labels.len(), choices.len());
    let chosen = labels[selected].clone();
    let typed = Outline::of(state, 900.0, 2400.0).says("Model ID");
    (labels, chosen, typed)
}

/// Without a list, the model and effort it has are still chosen in a select,
/// and stay as they are when the list arrives.
#[test]
fn the_model_is_a_select_before_its_list_is_known() {
    let (mut state, existing) = editing(Some("luna"), Some("high"));
    state.set_models(Models::default());
    let (offered, chosen, typed) = model_row(&state);
    assert_eq!(offered, ["Default", "luna", "Another model"]);
    assert_eq!((chosen.as_str(), typed), ("luna", false));
    let effort = Outline::of(&state, 900.0, 2400.0);
    assert!(effort.says("Reasoning effort"));
    // Choosing the one it has again loses nothing.
    state.update(Action::Model(ModelChoice::Listed("luna".into())));
    assert_eq!(saved_effort(&state), Ok(Some("high".into())));

    state.set_models(models());
    let (offered, chosen, typed) = model_row(&state);
    assert_eq!(
        offered,
        ["Default", "LUNA", "SOL", "PLAIN", "Another model"]
    );
    assert_eq!((chosen.as_str(), typed), ("LUNA", false));
    let draft = state.draft.as_ref().unwrap();
    let kept = draft.definition(&state.models, &[]).unwrap();
    assert!(kept.saved_as(&existing.definition));

    state.update(Action::Model(ModelChoice::Custom));
    let (_, chosen, typed) = model_row(&state);
    assert_eq!((chosen.as_str(), typed), ("Another model", true));

    // One on the default has only that and a typed one until then.
    let (mut state, _) = editing(None, None);
    state.set_models(Models::default());
    let (offered, chosen, typed) = model_row(&state);
    assert_eq!(offered, ["Default", "Another model"]);
    assert_eq!((chosen.as_str(), typed), ("Default", false));
}

/// One its account doesn't list goes by the name another list has for it,
/// and is typed only once that is asked for.
#[test]
fn a_model_that_is_not_listed_stays_chosen_by_name() {
    let (mut state, _) = editing(Some("gpt-old"), Some("high"));
    let (_, chosen, typed) = model_row(&state);
    assert_eq!((chosen.as_str(), typed), ("gpt-old", false));
    let mut known = models();
    known.accounts.insert(
        "codex/6f0a5e54-6b0c-4a5c-9a7e-0f8f2f1f7a11"
            .parse()
            .unwrap(),
        vec![Model {
            id: "gpt-old".into(),
            label: "GPT Old".into(),
            reasoning: Vec::new(),
        }],
    );
    state.set_models(known);
    assert_eq!(model_row(&state).1, "GPT Old");
    assert_eq!(saved_effort(&state), Ok(Some("high".into())));
}

/// A form asks for its models once as it opens, and again for each other
/// agent or account chosen in it.
#[test]
fn a_form_asks_for_the_models_it_offers() {
    let (mut state, existing) = editing(None, None);
    let account = existing.definition.agent.account.clone();
    assert_eq!(state.models_to_read(), Some((Provider::Codex, account)));
    assert_eq!(state.models_to_read(), None);
    state.update(Action::Agent(provider_index(Provider::Claude).unwrap()));
    assert_eq!(state.models_to_read(), Some((Provider::Claude, None)));
    state.draft = None;
    assert_eq!(state.models_to_read(), None);
    state.update(Action::Edit);
    assert!(state.models_to_read().is_some(), "opened again");
}

fn account(label: &str, provider: Provider) -> AccountChoice {
    AccountChoice {
        label: label.into(),
        provider,
        id: format!("{}/{}", provider.executable(), Uuid::new_v4())
            .parse()
            .unwrap(),
        new_chats: false,
        left: None,
    }
}

#[test]
fn a_bots_page_names_its_account_and_only_what_it_chose() {
    let work = account("Work", Provider::Claude);
    let mut bot = automation();
    let agent = &mut bot.definition.agent;
    agent.provider = Provider::Claude;
    (agent.account, agent.model, agent.reasoning_effort) = (None, None, None);
    let mut state = State {
        selected: Some(bot),
        ..State::default()
    };
    let page = Outline::of(&state, 900.0, 900.0);
    page.text(AUTO);
    assert!(!page.says("Effort"));

    let agent = &mut state.selected.as_mut().unwrap().definition.agent;
    agent.account = Some(work.id.clone());
    agent.reasoning_effort = Some("xhigh".into());
    let page = Outline::of(&state, 900.0, 900.0);
    page.text("Saved account is unavailable");
    page.text("Extra high");
    state.accounts = vec![work];
    Outline::of(&state, 900.0, 900.0).text("Work");
}

fn selected_account(state: &State) -> &str {
    let draft = state.draft.as_ref().unwrap();
    match draft.account {
        DraftAccount::Auto => AUTO,
        DraftAccount::Listed(index) => &draft.accounts[index].label,
        DraftAccount::Gone => "Gone",
    }
}

/// Auto is saved as no account at all. It is first among the choices, and what
/// a draft goes back to with a provider the chosen account isn't of.
#[test]
fn a_new_automation_leaves_its_account_to_each_run() {
    let work = account("Work", Provider::Claude);
    let personal = account("Personal", Provider::Claude);
    let codex = account("Codex", Provider::Codex);
    let target = TargetChoice {
        project: "Fixture".into(),
        label: "Work project".into(),
        main: true,
        target: automation().definition.agent.target,
        defaults: BTreeMap::new(),
        own: BTreeSet::new(),
        may_leave: Arc::default(),
    };
    let mut state = State::default();
    state.set_choices(
        vec![target],
        vec![codex, work, personal.clone()],
        Models::default(),
    );
    state.update(Action::New);
    state.update(Action::Prompt(text_editor::Action::Edit(
        text_editor::Edit::Paste(std::sync::Arc::new("Review it".into())),
    )));
    let saved = |state: &State| {
        let draft = state.draft.as_ref().unwrap();
        draft.definition(&state.models, &[]).unwrap().agent.account
    };
    assert_eq!(selected_account(&state), AUTO);
    assert_eq!(saved(&state), None);
    state.update(Action::Account(DraftAccount::Listed(2)));
    assert_eq!(selected_account(&state), "Personal");
    assert_eq!(saved(&state), Some(personal.id));
    state.update(Action::Agent(provider_index(Provider::Codex).unwrap()));
    assert_eq!(selected_account(&state), AUTO);
    state.update(Action::Account(DraftAccount::Listed(0)));
    assert_eq!(selected_account(&state), "Codex");
    // One of another agent's is no choice.
    state.update(Action::Account(DraftAccount::Listed(1)));
    assert_eq!(selected_account(&state), "Codex");
    state.update(Action::Account(DraftAccount::Auto));
    assert_eq!(selected_account(&state), AUTO);
}

#[test]
fn a_new_automation_starts_in_the_system_timezone() {
    let mut state = State::default();
    state.update(Action::New);
    let timezone = &state.draft.as_ref().unwrap().timezone;
    assert_eq!(*timezone, own_timezone());
    if let Some(named) = crate::automations::schedule::system_timezone() {
        assert_eq!(*timezone, named);
    }
}

/// Nowhere else keeps its clock, so it isn't that of the computer testing.
const ELSEWHERE: &str = "Pacific/Kiritimati";

/// A bot goes on by the clock it was saved with, which the form shows with the
/// way back to this computer's. One on this computer's has nothing to choose.
#[test]
fn a_timezone_is_shown_only_where_it_is_not_this_computers() {
    let shown = |state: &State| {
        Outline::of(state, 900.0, 2400.0)
            .texts
            .iter()
            .any(|(text, _)| text == "Timezone")
    };
    let zone = |state: &State| state.draft.as_ref().unwrap().schedule().unwrap().timezone;
    let saved_in = |zone: &str| {
        let mut saved = placed(
            automation().definition.when,
            Some(atlas_and_notes()[0].target.clone()),
        );
        saved.definition.when.schedule_mut().unwrap().timezone = zone.into();
        saved
    };
    assert!(!shown(&editing_placed(&saved_in(&own_timezone()))));

    let saved = saved_in(ELSEWHERE);
    let mut state = editing_placed(&saved);
    assert!(shown(&state) && !state.draft_dirty());
    assert_eq!(zone(&state), ELSEWHERE);
    assert_eq!(
        state.draft.as_ref().unwrap().timezone_choices(),
        [own_timezone(), ELSEWHERE.to_owned()]
    );
    state.update(Action::Field(Field::Timezone, own_timezone()));
    assert_eq!(zone(&state), own_timezone());
    assert!(shown(&state), "it can be taken back");

    // So can one left in the form as the window went.
    let left = state.unsent();
    let mut back = editing_placed(&saved);
    back.update(Action::CancelEdit);
    back.restore_unsent(left);
    back.update(Action::Edit);
    assert_eq!(zone(&back), own_timezone());
    assert!(shown(&back));
    back.update(Action::Field(Field::Timezone, ELSEWHERE.into()));
    assert!(!back.draft_dirty());

    // A copy keeps the clock too.
    let mut copy = editing_placed(&saved);
    copy.update(Action::CancelEdit);
    copy.update(Action::Duplicate);
    assert_eq!(zone(&copy), ELSEWHERE);
    assert!(shown(&copy));
}

/// Zones that go by one clock are one to a person; two that only agree today
/// are not.
#[test]
fn zones_are_the_same_while_their_clocks_are() {
    assert!(same_clock("America/Toronto", "America/New_York"));
    assert!(same_clock("etc/utc", "UTC"));
    assert!(!same_clock("UTC", "Europe/London"));
    assert!(!same_clock("UTC", ELSEWHERE));
    assert!(!same_clock("UTC", "Vancouver"));

    // A computer whose clock has no name goes by one that has.
    let unnamed = jiff::tz::TimeZone::posix("EST5EDT,M3.2.0,M11.1.0").unwrap();
    let like_it = named_like(&unnamed).unwrap();
    assert!(same_clock(&like_it, "America/New_York"), "{like_it}");
    let unnamed = jiff::tz::TimeZone::posix("XXX0").unwrap();
    assert_eq!(named_like(&unnamed).as_deref(), Some("UTC"));
}

/// How often and when are one row, whatever the repeat: each control has its
/// name and follows the last, and none is cut in a narrow pane.
#[test]
fn the_repeat_and_its_time_share_a_row() {
    use crate::ui_controls::accessibility_probe::control_bounds;
    for (repeat, controls) in [
        (0, &["Repeats", "Minutes past the hour"][..]),
        (1, &["Repeats", "Time"]),
        (2, &["Repeats", "Time"]),
        (3, &["Repeats", "Day", "Time"]),
        (4, &["Repeats", "Cron"]),
    ] {
        let (mut state, _) = editing(None, None);
        state.update(Action::Schedule(repeat));
        let laid = |width: f32| {
            let named = control_bounds(state.view(), width);
            controls
                .iter()
                .map(|control| {
                    let place = named.iter().position(|(name, _)| name == control);
                    let place = place.unwrap_or_else(|| panic!("{control} in {named:?}"));
                    (place, named[place].1)
                })
                .collect::<Vec<_>>()
        };
        let wide = laid(900.0);
        assert!(wide.is_sorted_by(|(before, left), (after, right)| {
            before < after
                && left.x + left.width < right.x
                && (left.center_y() - right.center_y()).abs() < 1.0
        }));
        for width in [300.0, 360.0, 420.0] {
            let narrow = laid(width);
            for ((_, bounds), (_, whole)) in narrow.iter().zip(&wide) {
                assert!(
                    (bounds.width - whole.width).abs() < 0.5
                        && (bounds.height - whole.height).abs() < 0.5,
                    "{controls:?} at {width}: {bounds:?}, not {whole:?}"
                );
                assert!(bounds.x >= 0.0 && bounds.x + bounds.width <= width);
            }
        }
    }
}

#[test]
fn an_unknown_timezone_is_refused_before_the_daemon_sees_it() {
    let (mut state, existing) = editing(None, None);
    state.update(Action::Field(Field::Timezone, "Vancouver".into()));
    let draft = state.draft.as_ref().unwrap();
    let error = draft.definition(&state.models, &[]).unwrap_err();
    assert!(error.contains("\"Vancouver\""), "{error}");
    // Its own row says so, and the schedule's still says what is wrong there.
    assert_eq!(draft.next_run(), "");
    state.update(Action::Field(Field::Time, "9:3".into()));
    let time = state.draft.as_ref().unwrap().next_run();
    assert!(time.starts_with("Enter a time"), "{time}");
    state.update(Action::Field(Field::Time, "9:30".into()));
    state.update(Action::Field(Field::Timezone, "america/vancouver".into()));
    let saved = state
        .draft
        .as_ref()
        .unwrap()
        .definition(&state.models, &[])
        .unwrap();
    assert_eq!(saved.when.schedule().unwrap().timezone, "America/Vancouver");
    assert_eq!(saved.agent, existing.definition.agent);
}

#[test]
fn a_saved_timezone_keeps_its_spelling_so_a_rename_stays_immaterial() {
    let mut existing = automation();
    existing.definition.when.schedule_mut().unwrap().timezone = "america/vancouver".into();
    let mut draft = Draft::new(&[], &[], Some(&existing));
    draft.name = "Renamed review".into();
    assert_eq!(
        Some(&draft.schedule().unwrap()),
        existing.definition.when.schedule()
    );
    // The same zone typed in another case is still the saved one.
    draft.timezone = "America/Vancouver".into();
    assert_eq!(draft.schedule().unwrap().timezone, "america/vancouver");
    // A different zone takes the database's spelling.
    draft.timezone = "europe/london".into();
    assert_eq!(draft.schedule().unwrap().timezone, "Europe/London");
}

#[test]
fn the_editor_offers_providers_in_use_and_the_one_an_automation_is_saved_on() {
    let index = |provider| provider_index(provider).unwrap();
    let mut state = State::default();
    state.set_turned_off(BTreeSet::from([Provider::Claude, Provider::Muse]));
    state.update(Action::New);
    let draft = state.draft.as_ref().unwrap();
    assert_eq!(draft.provider, index(Provider::Codex), "the first in use");
    assert!(!draft.dirty());
    let offered = draft.offered_providers(&state.turned_off);
    assert!(!offered.contains(&index(Provider::Claude)));
    assert!(!offered.contains(&index(Provider::Muse)));

    let mut saved = automation();
    saved.definition.agent.provider = Provider::Muse;
    let mut draft = Draft::new(&[], &[], Some(&saved));
    draft.provider = index(Provider::Codex);
    let offered = draft.offered_providers(&state.turned_off);
    assert!(offered.contains(&index(Provider::Muse)), "the way back");
    assert!(!offered.contains(&index(Provider::Claude)));
}

#[test]
fn absent_saved_account_cannot_silently_switch_to_auto() {
    let selected = automation();
    let claude = account("Only Claude account", Provider::Claude);
    let draft = Draft::new(&[], &[claude], Some(&selected));
    assert!(
        draft
            .definition(&Models::default(), &[])
            .unwrap_err()
            .contains("no longer listed. Choose another")
    );
}

#[test]
fn archived_accounts_remain_editable_only_for_their_existing_automation() {
    let archived = account("Archived login", Provider::Claude);
    let mut existing = automation();
    existing.definition.agent.provider = Provider::Claude;
    existing.definition.agent.account = Some(archived.id.clone());
    let mut state = State {
        selected: Some(existing),
        ..State::default()
    };
    state.set_archived_accounts(vec![archived.clone()]);
    state.update(Action::Edit);
    assert_eq!(selected_account(&state), "Archived login");
    assert_eq!(
        state
            .draft
            .as_ref()
            .unwrap()
            .definition(&state.models, &[])
            .unwrap()
            .agent
            .account,
        Some(archived.id.clone())
    );
    state.update(Action::New);
    assert!(state.draft.as_ref().unwrap().accounts.is_empty());
}

/// Its form, and its default to restore, are for a provider the person has.
#[test]
fn a_built_in_is_added_on_the_provider_the_person_has() {
    let (mut state, _) = editing(None, None);
    state.update(Action::CancelEdit);
    state.set_builtin_provider(Provider::Claude);
    for key in builtin::KEYS {
        state.update(Action::AddBuiltin(key));
        let draft = state.draft.as_ref().unwrap();
        let definition = draft.definition(&state.models, &[]).unwrap();
        assert_eq!(definition.agent.provider, Provider::Claude);
        assert!(builtin::unedited(&definition), "{definition:?}");
        state.update(Action::CancelEdit);
    }
}

#[test]
fn restoring_a_built_in_keeps_the_archived_account_it_uses() {
    let (mut state, mut existing) = editing(None, None);
    state.update(Action::CancelEdit);
    existing.definition = builtin::default(
        builtin::PERMISSION_REVIEWER,
        existing.definition.agent.target.clone(),
    )
    .unwrap();
    let archived = account("Archived login", existing.definition.agent.provider);
    existing.definition.agent.account = Some(archived.id.clone());
    state.selected = Some(existing);
    state.set_archived_accounts(vec![archived.clone()]);
    state.update(Action::RestoreDefault);
    assert_eq!(selected_account(&state), "Archived login");
    assert_eq!(
        state
            .draft
            .as_ref()
            .unwrap()
            .definition(&state.models, &[])
            .unwrap()
            .agent
            .account,
        Some(archived.id)
    );
}

/// An automation saved before accounts were picked for it says where its runs
/// may leave the one it names, and keeps it so until someone picks one.
#[test]
fn an_older_automation_may_leave_its_account_until_one_is_picked() {
    let (_, existing) = editing(None, None);
    let saved = existing.definition.agent.account.clone().unwrap();
    let open = |may_leave: &[AccountId]| {
        let mut state = State {
            selected: Some(existing.clone()),
            ..State::default()
        };
        state.set_choices(
            vec![TargetChoice {
                project: "Fixture".into(),
                label: "Fixture".into(),
                main: true,
                target: Target {
                    directory: "/elsewhere".into(),
                    ..existing.definition.agent.target.clone()
                },
                defaults: BTreeMap::new(),
                own: BTreeSet::new(),
                may_leave: may_leave.into(),
            }],
            vec![AccountChoice {
                label: "Codex".into(),
                provider: Provider::Codex,
                id: saved.clone(),
                new_chats: false,
                left: None,
            }],
            models(),
        );
        state.update(Action::Edit);
        state
    };
    let says = |state: &State, start: &str| {
        Outline::of(state, 900.0, 2000.0)
            .texts
            .iter()
            .any(|(text, _)| text.starts_with(start))
    };
    let chosen = |state: &State| {
        let draft = state.draft.as_ref().unwrap();
        draft.definition(&state.models, &[]).unwrap().account_chosen
    };
    const MOVES: &str = "Runs may move to another account";
    assert!(!says(&open(&[]), MOVES));

    let mut state = open(std::slice::from_ref(&saved));
    assert!(says(&state, MOVES));
    state.update(Action::Field(Field::Name, "Renamed".into()));
    assert!(!chosen(&state));
    // The one it already names.
    let draft = state.draft.as_ref().unwrap();
    let named = draft.account;
    state.update(Action::Account(named));
    assert!(chosen(&state) && !says(&state, MOVES));
    state.update(Action::Account(DraftAccount::Auto));
    assert!(!chosen(&state));
}

/// Opening a paused automation acknowledges the notice that said why the
/// system paused it, so its page says why too (#7955). The cause its buttons
/// go by is read by itself once nothing else is in flight, without holding
/// up the controls, and only once per pause however the read turns out.
#[test]
fn a_paused_automation_says_why_the_system_paused_it() {
    use crate::automations::{LifecycleCause, LifecycleEvent, LifecyclePage};
    let mut automation = automation();
    automation.updated_ms = 300;
    let why = LifecycleCause::ProjectClosed.why_paused(None).unwrap();
    automation.paused_because = Some(why.into());
    let id = automation.id;
    let event = |sequence, cause: LifecycleCause, enabled, occurred_ms| LifecycleEvent {
        sequence,
        automation: id,
        revision: sequence,
        occurred_ms,
        cause,
        actor: cause.actor(),
        enabled,
        blocked: false,
        firing: None,
    };
    let received = |state: &mut State, sequence, response: Result<Response, String>| {
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(response),
        })
    };
    let open = |state: &mut State| {
        let Some(Effect::Request { sequence, .. }) = state.update(Action::Select(id)) else {
            panic!("the automation is read");
        };
        let Some(Effect::Request { sequence, .. }) = received(
            state,
            sequence,
            Ok(Response::Automation(Box::new(automation.clone()))),
        ) else {
            panic!("its runs are read");
        };
        received(
            state,
            sequence,
            Ok(Response::History(crate::automations::HistoryPage {
                firings: vec![],
                next: None,
            })),
        )
    };
    let mut state = State {
        rows: vec![automation.summary(None)].into(),
        list_status: ListStatus::Loaded,
        ..Default::default()
    };
    let Some(Effect::Request { sequence, request }) = open(&mut state) else {
        panic!("why it is paused is read");
    };
    assert_eq!(
        request,
        Request::Audit {
            id,
            before: None,
            limit: PAUSE_CAUSE_EVENTS,
        }
    );
    assert!(state.pending.unwrap().1.background_read());
    assert_eq!(state.system_pause(), None);
    let said = Outline::of(&state, 900.0, 700.0)
        .texts
        .iter()
        .filter(|(text, _)| text == why)
        .count();
    assert_eq!(said, 1, "its page says why, before that read");
    // An edit since doesn't hide the pause before it.
    received(
        &mut state,
        sequence,
        Ok(Response::Audit(LifecyclePage {
            events: vec![
                event(3, LifecycleCause::Edited, false, 300),
                event(2, LifecycleCause::ProjectClosed, false, 200),
                event(1, LifecycleCause::Enabled, true, 100),
            ],
            next: None,
            earlier_events_unavailable: false,
        })),
    );
    assert!(state.pending.is_none(), "read once");
    assert_eq!(
        state.system_pause().map(|pause| pause.cause),
        Some(LifecycleCause::ProjectClosed)
    );
    assert!(
        state.lifecycle.is_none(),
        "the Lifecycle list stays as the user left it"
    );
    assert!(
        state.read_pause_cause().is_none(),
        "a poll that finds the same pause doesn't read it again"
    );

    // Paused again since: the new pause is read.
    state.selected.as_mut().unwrap().updated_ms = 400;
    assert_eq!(state.system_pause(), None);
    let Some(Effect::Request { sequence, .. }) = state.read_pause_cause() else {
        panic!("the new pause is read");
    };
    received(
        &mut state,
        sequence,
        Ok(Response::Audit(LifecyclePage {
            events: vec![
                event(5, LifecycleCause::RunInterrupted, false, 400),
                event(4, LifecycleCause::Enabled, true, 350),
            ],
            next: None,
            earlier_events_unavailable: false,
        })),
    );
    assert_eq!(
        state.system_pause().map(|pause| pause.cause),
        Some(LifecycleCause::RunInterrupted)
    );

    // A pause the user made needs no reason given, and Lifecycle
    // receipts the user loaded that reach it are read from directly.
    state.selected.as_mut().unwrap().updated_ms = 500;
    state.lifecycle = Some(LifecyclePage {
        events: vec![
            event(7, LifecycleCause::Disabled, false, 500),
            event(6, LifecycleCause::ProjectClosed, false, 450),
        ],
        next: None,
        earlier_events_unavailable: false,
    });
    assert_eq!(state.system_pause(), None);
    assert!(state.read_pause_cause().is_none(), "already loaded");

    // A read that fails names no cause, and isn't repeated
    // for the same pause.
    let mut state = State {
        rows: vec![automation.summary(None)].into(),
        list_status: ListStatus::Loaded,
        ..Default::default()
    };
    let Some(Effect::Request { sequence, .. }) = open(&mut state) else {
        panic!("why it is paused is read");
    };
    assert!(received(&mut state, sequence, Err("unavailable".into())).is_none());
    assert!(state.pending.is_none());
    assert!(
        state.error.is_none(),
        "a reason it couldn't give is no error"
    );
    assert_eq!(state.system_pause(), None);
    assert!(state.read_pause_cause().is_none());
}

/// The last pause since the automation was enabled names the system's
/// cause, past edits; the user's own pause or creation names none.
#[test]
fn the_system_pause_is_the_last_since_it_was_enabled() {
    use crate::automations::{LifecycleCause as Cause, LifecycleEvent};
    let id = Uuid::new_v4();
    let events = |causes: &[(Cause, bool)]| -> Vec<LifecycleEvent> {
        causes
            .iter()
            .enumerate()
            .map(|(index, (cause, enabled))| LifecycleEvent {
                sequence: (causes.len() - index) as u64,
                automation: id,
                revision: 1,
                occurred_ms: 100,
                cause: *cause,
                actor: cause.actor(),
                enabled: *enabled,
                blocked: false,
                firing: None,
            })
            .collect()
    };
    let last_cause = |events: &[LifecycleEvent]| last_system_pause(events).map(|pause| pause.cause);
    for cause in [
        Cause::ProjectClosed,
        Cause::ProjectUnavailable,
        Cause::StartPaused,
        Cause::PrecheckPaused,
        Cause::PrecheckInterrupted,
        Cause::RunInterrupted,
        Cause::ReleaseBlocked,
    ] {
        assert!(cause.why_paused(None).is_some(), "{cause:?}");
        assert_eq!(
            last_cause(&events(&[
                (Cause::ReleaseRecovered, false),
                (Cause::Edited, false),
                (cause, false),
                (Cause::Enabled, true),
            ])),
            Some(cause)
        );
    }
    for user in [Cause::Disabled, Cause::Created] {
        assert_eq!(
            last_cause(&events(&[(user, false), (Cause::ProjectClosed, false)])),
            None,
            "{user:?}"
        );
        assert_eq!(
            last_cause(&events(&[(Cause::Moved, false), (user, false)])),
            None,
            "moving while off never implies a system pause after {user:?}"
        );
    }
    assert_eq!(
        last_cause(&events(&[
            (Cause::Moved, false),
            (Cause::ProjectClosed, false),
            (Cause::Enabled, true),
        ])),
        Some(Cause::ProjectClosed),
        "moving while off preserves an earlier system pause cause"
    );
    assert_eq!(
        last_cause(&events(&[
            (Cause::Edited, false),
            (Cause::Enabled, true),
            (Cause::ProjectClosed, false),
        ])),
        None,
        "enabled since"
    );
    assert_eq!(last_cause(&[]), None);
    for owner in [Cause::Created, Cause::Disabled, Cause::Edited] {
        for cause in [Cause::ProjectClosed, Cause::StartPaused] {
            let mut stretch = events(&[(cause, false), (owner, false), (Cause::Enabled, true)]);
            assert_eq!(
                last_cause(&stretch),
                None,
                "{owner:?} had it off before {cause:?}"
            );
            // Blocked, it can't be enabled whoever turned it off.
            stretch[0].blocked = true;
            assert_eq!(last_cause(&stretch), Some(cause));
        }
    }
}

#[test]
fn automation_lifecycle_pages_are_read_only_bounded_and_deduplicated() {
    use crate::automations::{LifecycleActor, LifecycleCause, LifecycleEvent, LifecyclePage};
    let automation = automation();
    let id = automation.id;
    let mut state = State {
        selected: Some(automation),
        ..Default::default()
    };
    let event = |sequence| LifecycleEvent {
        sequence,
        automation: id,
        revision: sequence,
        occurred_ms: 100,
        cause: LifecycleCause::Disabled,
        actor: LifecycleActor::UserManagement,
        enabled: false,
        blocked: false,
        firing: None,
    };
    let Some(Effect::Request { sequence, request }) = state.update(Action::Lifecycle) else {
        panic!("audit request");
    };
    assert_eq!(
        request,
        Request::Audit {
            id,
            before: None,
            limit: PAGE
        }
    );
    state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Ok(Response::Audit(LifecyclePage {
            events: vec![event(3), event(2)],
            next: Some(2),
            earlier_events_unavailable: false,
        }))),
    });
    let Some(Effect::Request { sequence, request }) = state.update(Action::MoreLifecycle) else {
        panic!("older audit request");
    };
    assert_eq!(
        request,
        Request::Audit {
            id,
            before: Some(2),
            limit: PAGE
        }
    );
    state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Ok(Response::Audit(LifecyclePage {
            events: vec![event(2), event(1)],
            next: None,
            earlier_events_unavailable: true,
        }))),
    });
    let page = state.lifecycle.as_ref().unwrap();
    assert_eq!(
        page.events
            .iter()
            .map(|event| event.sequence)
            .collect::<Vec<_>>(),
        vec![3, 2, 1]
    );
    assert!(page.earlier_events_unavailable);
    assert!(state.update(Action::MoreLifecycle).is_none());
    assert!(
        state.history.is_empty(),
        "lifecycle does not fabricate execution outcomes"
    );
}

/// Answers one poll of `state` the way the daemon would, from these
/// runs, receipts and list, and returns the requests it made.
fn answer_poll(
    state: &mut State,
    selected: &Automation,
    runs: &[Firing],
    receipts: &[crate::automations::LifecycleEvent],
    list: Option<&[Summary]>,
) -> Vec<Request> {
    use crate::automations::LifecyclePage;
    let mut effect = state.update(Action::Tick);
    let mut requests = Vec::new();
    while let Some(Effect::Request { sequence, request }) = effect {
        requests.push(request.clone());
        let response = match request {
            Request::Show { id } if list.is_none_or(|list| list.iter().any(|row| row.id == id)) => {
                Ok(Response::Automation(Box::new(selected.clone())))
            }
            Request::Show { .. } => Err("No such automation".to_owned()),
            Request::History { before, .. } => {
                let older = runs
                    .iter()
                    .filter(|firing| {
                        before.as_ref().is_none_or(|before| {
                            history_key(firing) < (before.created_ms, before.id)
                        })
                    })
                    .cloned()
                    .collect::<Vec<_>>();
                let more = older.len() > PAGE;
                Ok(Response::History(history_page(
                    older.into_iter().take(PAGE).collect(),
                    more,
                )))
            }
            Request::Audit { before: None, .. } => Ok(Response::Audit(LifecyclePage {
                events: receipts.to_vec(),
                next: receipts.last().map(|event| event.sequence),
                earlier_events_unavailable: false,
            })),
            Request::List { after: None, .. } => {
                Ok(Response::Listed(list.expect("the list is read").to_vec()))
            }
            other => panic!("unexpected poll read {other:?}"),
        };
        effect = state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(response),
        });
    }
    requests
}

#[test]
fn shown_lifecycle_receipts_stay_current_until_hidden() {
    use crate::automations::{
        FiringState, LifecycleActor, LifecycleCause, LifecycleEvent, LifecyclePage,
        SkippedOccurrences,
    };
    let selected = automation();
    let id = selected.id;
    let event = |sequence| LifecycleEvent {
        sequence,
        automation: id,
        revision: sequence,
        occurred_ms: 100 * sequence,
        cause: LifecycleCause::Disabled,
        actor: LifecycleActor::UserManagement,
        enabled: false,
        blocked: false,
        firing: None,
    };
    // More than a page of runs, the oldest a group of skipped occurrences
    // the poll keeps reading below the newest page.
    let mut runs = (0..=PAGE as u64)
        .rev()
        .map(|i| {
            let mut firing = history_firing(1000 + i, FiringState::Succeeded);
            firing.automation = id;
            firing
        })
        .collect::<Vec<_>>();
    runs.last_mut().unwrap().state = FiringState::Skipped;
    runs.last_mut().unwrap().skipped_occurrences = Some(SkippedOccurrences {
        count: 2,
        first_occurrence_ms: 1000,
        last_occurrence_ms: 1000,
    });
    let list = [selected.summary(None)];
    let mut state = State {
        selected: Some(selected.clone()),
        rows: list.to_vec().into(),
        list_status: ListStatus::Loaded,
        history: runs.clone().into(),
        history_status: HistoryStatus::Loaded,
        ..Default::default()
    };
    let Some(Effect::Request { sequence, .. }) = state.update(Action::Lifecycle) else {
        panic!("showing the receipts reads them");
    };
    state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Ok(Response::Audit(LifecyclePage {
            events: vec![event(3), event(2)],
            next: Some(2),
            earlier_events_unavailable: false,
        }))),
    });
    let requests = answer_poll(
        &mut state,
        &selected,
        &runs,
        &[event(5), event(4), event(3)],
        Some(&list),
    );
    assert!(
        requests.iter().any(|request| matches!(
            request,
            Request::History {
                before: Some(_),
                ..
            }
        )),
        "the poll reads below the newest page: {requests:?}"
    );
    assert!(
        matches!(
            requests.as_slice(),
            [
                ..,
                Request::Audit { before: None, .. },
                Request::List { .. }
            ]
        ),
        "and still reads the receipts, then the list beside: {requests:?}"
    );
    let page = state.lifecycle.as_ref().unwrap();
    assert_eq!(
        page.events
            .iter()
            .map(|event| event.sequence)
            .collect::<Vec<_>>(),
        vec![5, 4, 3, 2],
        "a new receipt joins the top; older ones read stay"
    );
    assert_eq!(page.next, Some(2), "older receipts go on where they did");
    Outline::of(&state, 900.0, 4000.0).last("Hide changes");

    assert!(
        state.update(Action::Lifecycle).is_none(),
        "hiding reads nothing"
    );
    let requests = answer_poll(&mut state, &selected, &runs, &[event(6)], Some(&list));
    assert!(
        !requests
            .iter()
            .any(|request| matches!(request, Request::Audit { .. })),
        "hidden receipts aren't polled: {requests:?}"
    );
    Outline::of(&state, 900.0, 4000.0).last("Show changes");
}

#[test]
fn the_list_beside_an_open_automation_follows_changes_and_its_removal() {
    let selected = automation();
    let mut other = automation();
    other.id = Uuid::from_u128(selected.id.as_u128().wrapping_add(1));
    other.definition.name = "Added elsewhere".into();
    let mut state = State {
        selected: Some(selected.clone()),
        rows: vec![selected.summary(None)].into(),
        list_status: ListStatus::Loaded,
        history_status: HistoryStatus::Loaded,
        ..Default::default()
    };
    let list = [selected.summary(None), other.summary(None)];
    answer_poll(&mut state, &selected, &[], &[], Some(&list));
    assert_eq!(
        state.rows.iter().map(|row| row.id).collect::<Vec<_>>(),
        [selected.id, other.id],
        "an automation added elsewhere joins the list beside the open one"
    );
    assert_eq!(
        state.selected.as_ref().map(|open| open.id),
        Some(selected.id)
    );

    // Removed elsewhere: its read fails, and the list says why.
    let list = [other.summary(None)];
    answer_poll(&mut state, &selected, &[], &[], Some(&list));
    assert!(state.selected.is_none(), "the removed automation closes");
    assert_eq!(
        state.rows.iter().map(|row| row.id).collect::<Vec<_>>(),
        [other.id]
    );
    assert!(
        state.error.is_none(),
        "its failed read is explained, not shown"
    );
    assert_eq!(
        state.notice.as_deref(),
        Some(
            format!(
                "\u{201c}{}\u{201d} was removed. Its past runs stay in history.",
                selected.definition.name
            )
            .as_str()
        )
    );
}

/// Answers background reads until none is owed, or a few times over when one
/// keeps failing: `unreadable` says that what covers the list can't be read.
fn answer_covered_polls(state: &mut State, owner: &Automation, list: &[Summary], unreadable: bool) {
    for _ in 0..4 {
        if !state.read_owed() {
            return;
        }
        let mut effect = state.update(Action::Tick);
        assert!(effect.is_some(), "an owed read is made");
        while let Some(Effect::Request { sequence, request }) = effect {
            let response = match request {
                Request::List { after: None, .. } => Ok(Response::Listed(list.to_vec())),
                _ if unreadable => Err("It can’t be read".to_owned()),
                Request::ShowFiring { .. } => Ok(Response::Detail(Box::new(run_of(owner)))),
                Request::History { id: None, .. } => {
                    Ok(Response::History(history_page(Vec::new(), false)))
                }
                other => panic!("unexpected read {other:?}"),
            };
            effect = state.update(Action::Received {
                sequence,
                result: std::sync::Arc::new(response),
            });
        }
    }
    assert!(unreadable, "the reads settle");
}

/// The sidebar lists the bots from the same rows, whatever the pane shows.
#[test]
fn an_automation_added_elsewhere_is_listed_behind_a_run_the_history_and_commands() {
    let owner = automation();
    let mut added = automation();
    added.id = Uuid::from_u128(owner.id.as_u128().wrapping_add(1));
    let list = [owner.summary(None), added.summary(None)];
    for (covering, unreadable) in [
        ("run", false),
        ("run", true),
        ("history", false),
        ("history", true),
        ("commands", false),
    ] {
        let mut state = State {
            rows: vec![owner.summary(None)].into(),
            list_status: ListStatus::Loaded,
            history_status: HistoryStatus::Loaded,
            ..Default::default()
        };
        match covering {
            "run" => state.run = Some(run_of(&owner)),
            "history" => state.set_section(Section::RunHistory),
            _ => state.show_commands(),
        }
        assert!(!state.read_owed(), "{covering}: nothing changed yet");
        state.told_changed();
        answer_covered_polls(&mut state, &owner, &list, unreadable);
        assert_eq!(
            state.rows.iter().map(|row| row.id).collect::<Vec<_>>(),
            [owner.id, added.id],
            "{covering}, unreadable {unreadable}"
        );
        assert_eq!(state.error.is_some(), unreadable, "{covering}");
        assert_eq!(state.run.is_some(), covering == "run");
        if covering == "commands" {
            state.leave_commands();
            assert!(state.read_owed(), "the pane itself is read once shown");
        }
    }
}

/// Neither holds the other back, by changing all the time or by failing.
#[test]
fn an_open_run_and_the_list_behind_it_are_read_in_turns() {
    let owner = automation();
    let mut state = State {
        run: Some(run_of(&owner)),
        list_status: ListStatus::Loaded,
        ..Default::default()
    };
    let mut lists = Vec::new();
    for _ in 0..4 {
        state.told_changed();
        let Some(Effect::Request { sequence, request }) = state.update(Action::Tick) else {
            panic!("a read is owed");
        };
        let list = matches!(request, Request::List { .. });
        lists.push(list);
        state.told_changed();
        let result = if list {
            Err("The daemon is busy".to_owned())
        } else {
            Ok(Response::Detail(Box::new(run_of(&owner))))
        };
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(result),
        });
    }
    assert_eq!(lists, [false, true, false, true]);
}

#[test]
fn an_automation_removed_elsewhere_leaves_the_list_but_not_its_open_run() {
    let owner = automation();
    let mut state = State {
        rows: vec![owner.summary(None)].into(),
        list_status: ListStatus::Loaded,
        selected: Some(owner.clone()),
        run: Some(run_of(&owner)),
        notice: Some(CANCELLATION_REQUESTED.into()),
        ..Default::default()
    };
    // The run is still going, so what was asked of it still stands.
    state.run.as_mut().unwrap().firing.id = Uuid::from_u128(9);
    state.told_changed();
    answer_covered_polls(&mut state, &owner, &[], false);
    assert!(state.rows.is_empty());
    assert!(state.run.is_some() && state.selected.is_some());
    assert_eq!(state.notice.as_deref(), Some(CANCELLATION_REQUESTED));
}

#[test]
fn a_pane_left_open_keeps_a_bounded_history() {
    use crate::automations::{FiringState, HISTORY_RETAINED_ROWS};
    // Past the retained rows only when the person paged further in.
    for paged in [HISTORY_RETAINED_ROWS, HISTORY_RETAINED_ROWS + PAGE] {
        let loaded = (0..paged as u64)
            .rev()
            .map(|i| history_firing(10_000 + i, FiringState::Succeeded))
            .collect::<Vec<_>>();
        let mut state = State {
            section: Section::RunHistory,
            history: loaded.clone().into(),
            history_next: Some(history_cursor(history_key(loaded.last().unwrap()))),
            history_status: HistoryStatus::Loaded,
            ..Default::default()
        };
        let new = (0..10)
            .rev()
            .map(|i| history_firing(20_000 + i, FiringState::Succeeded))
            .collect::<Vec<_>>();
        let page = new
            .iter()
            .chain(&loaded[..PAGE - 10])
            .cloned()
            .collect::<Vec<_>>();
        let Some(Effect::Request { sequence, .. }) = state.update(Action::Tick) else {
            panic!("history poll expected");
        };
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::History(history_page(page, true)))),
        });
        assert_eq!(
            state.history.len(),
            paged,
            "new runs push the oldest out, and runs paged in stay"
        );
        assert_eq!(state.history[0].id, new[0].id);
        let last = state.history.last().unwrap();
        assert_eq!(
            state.history_next,
            Some(history_cursor(history_key(last))),
            "\"Older runs\" goes on from the last run kept"
        );
    }
}

#[test]
fn opening_an_automation_mid_poll_reads_no_list() {
    let selected = automation();
    let mut other = automation();
    other.id = Uuid::from_u128(selected.id.as_u128().wrapping_add(1));
    let mut state = State {
        selected: Some(selected.clone()),
        rows: vec![selected.summary(None), other.summary(None)].into(),
        list_status: ListStatus::Loaded,
        history_status: HistoryStatus::Loaded,
        ..Default::default()
    };
    assert!(matches!(
        state.update(Action::Tick),
        Some(Effect::Request {
            request: Request::Show { .. },
            ..
        })
    ));
    let mut effect = state.update(Action::Select(other.id));
    let mut requests = Vec::new();
    while let Some(Effect::Request { sequence, request }) = effect {
        requests.push(request.clone());
        let response = match request {
            Request::Show { .. } => Ok(Response::Automation(Box::new(other.clone()))),
            Request::History { .. } => Ok(Response::History(history_page(vec![], false))),
            Request::Audit { .. } => Ok(Response::Audit(crate::automations::LifecyclePage {
                events: vec![],
                next: None,
                earlier_events_unavailable: false,
            })),
            Request::PromptDecisions { .. } => Ok(Response::PromptDecisions(vec![])),
            other => panic!("unexpected read {other:?}"),
        };
        effect = state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(response),
        });
    }
    assert!(
        matches!(requests.first(), Some(Request::Show { id }) if *id == other.id),
        "the choice is read: {requests:?}"
    );
    assert!(
        !requests
            .iter()
            .any(|request| matches!(request, Request::List { .. })),
        "the interrupted poll's list read isn't owed to the person's choice: {requests:?}"
    );
}

#[test]
fn automation_lifecycle_create_receipt_retires_the_previous_selection_audit() {
    use crate::automations::LifecyclePage;
    let mut first = automation();
    first.id = Uuid::new_v4();
    let mut created = first.clone();
    created.id = Uuid::new_v4();
    let mut state = State {
        selected: Some(first),
        lifecycle: Some(LifecyclePage {
            events: vec![],
            next: None,
            earlier_events_unavailable: true,
        }),
        ..Default::default()
    };
    state.update(Action::New);
    assert!(state.has_draft());
    // Exercise the same saved-create callback as Action::Save. Definition
    // editing/validation has its own tests; attribution belongs to this reducer.
    let Some(Effect::Request { sequence, .. }) = state.request(
        Pending::Save,
        Request::Create {
            id: Some(created.id),
            definition: created.definition.clone(),
        },
    ) else {
        panic!("create request");
    };
    state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Ok(Response::Automation(Box::new(created.clone())))),
    });
    assert_eq!(state.selected.as_ref().unwrap().id, created.id);
    assert!(
        state.lifecycle.is_none(),
        "the new definition must never inherit another audit"
    );
}

#[test]
fn automation_lifecycle_old_context_and_wrong_automation_receipts_are_refused() {
    use crate::automations::{LifecycleActor, LifecycleCause, LifecycleEvent, LifecyclePage};
    let selected = automation();
    let id = selected.id;
    let mut state = State {
        selected: Some(selected),
        ..Default::default()
    };
    let Some(Effect::Request { sequence, .. }) = state.update(Action::Lifecycle) else {
        panic!("audit request");
    };
    let bad = LifecyclePage {
        events: vec![LifecycleEvent {
            sequence: 1,
            automation: Uuid::new_v4(),
            revision: 1,
            occurred_ms: 100,
            cause: LifecycleCause::Created,
            actor: LifecycleActor::UserManagement,
            enabled: false,
            blocked: false,
            firing: None,
        }],
        next: None,
        earlier_events_unavailable: false,
    };
    state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Ok(Response::Audit(bad))),
    });
    assert!(state.lifecycle.is_none());
    assert_eq!(state.selected.as_ref().unwrap().id, id);
    let other = Uuid::new_v4();
    assert!(
        matches!(state.update(Action::Select(other)), Some(Effect::Request { request: Request::Show { id }, .. }) if id == other)
    );
    state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Ok(Response::Audit(LifecyclePage {
            events: vec![],
            next: None,
            earlier_events_unavailable: false,
        }))),
    });
    assert!(state.lifecycle.is_none());
}
fn list_refresh_rows(count: usize) -> Vec<Summary> {
    (1..=count)
        .map(|index| {
            let mut value = automation();
            value.id = Uuid::from_u128(index as u128 * 2);
            value.definition.name = format!("Job {index:04}");
            value.enabled = true;
            value.summary(Some(crate::automations::FiringState::Running))
        })
        .collect()
}

/// The next background read of the list, which takes turns with what the pane
/// shows.
fn poll_list(state: &mut State) -> Option<Effect> {
    state.changed = false;
    state.returned = false;
    state.list_changed |= !state.list_pages_owed;
    state.update(Action::Tick)
}

fn receive_list(state: &mut State, sequence: u64, rows: Vec<Summary>) {
    assert!(
        state
            .update(Action::Received {
                sequence,
                result: std::sync::Arc::new(Ok(Response::Listed(rows))),
            })
            .is_none()
    );
}

#[test]
fn loaded_automation_pages_refresh_outcomes_without_moving_pagination() {
    let rows = list_refresh_rows(PAGE + 1);
    let ids = rows.iter().map(|row| row.id).collect::<Vec<_>>();
    let mut state = State::default();
    let Some(Effect::Request { sequence, .. }) = state.update(Action::Refresh) else {
        panic!()
    };
    receive_list(&mut state, sequence, rows[..PAGE].to_vec());
    let Some(Effect::Request { sequence, request }) = state.update(Action::More) else {
        panic!()
    };
    assert_eq!(
        request,
        Request::List {
            after: Some(rows[PAGE - 1].id),
            limit: PAGE
        }
    );
    receive_list(&mut state, sequence, vec![rows[PAGE].clone()]);
    let manual_after = state.after;
    assert!(!state.more);

    let old_firing = Uuid::from_u128(9000);
    state.last_firings.insert(rows[0].id, (1, old_firing));
    let Some(Effect::Request { sequence, request }) = poll_list(&mut state) else {
        panic!("a loaded second page must not stop status refresh");
    };
    assert_eq!(
        request,
        Request::List {
            after: None,
            limit: PAGE
        }
    );
    let mut first = rows[..PAGE].to_vec();
    first[0].enabled = false;
    first[0].blocked = Some("Fixture cleanup needs inspection".into());
    first[0].last_state = Some(crate::automations::FiringState::Failed);
    receive_list(&mut state, sequence, first.clone());
    assert!(
        state.read_owed(),
        "the loaded rows past the first page are read next"
    );
    assert!(!state.rows[0].enabled);
    assert_eq!(
        state.rows[0].last_state,
        Some(crate::automations::FiringState::Failed)
    );
    assert!(!state.last_firings.contains_key(&rows[0].id));
    let mut old_detail = history_firing(1, crate::automations::FiringState::Running);
    old_detail.id = old_firing;
    old_detail.automation = rows[0].id;
    state.refresh_last_outcome(&old_detail, false);
    assert_eq!(
        state.rows[0].last_state,
        Some(crate::automations::FiringState::Failed)
    );
    let Some(Effect::Request { sequence, request }) = poll_list(&mut state) else {
        panic!()
    };
    assert_eq!(
        request,
        Request::List {
            after: Some(rows[PAGE - 1].id),
            limit: PAGE
        }
    );
    let mut last = rows[PAGE].clone();
    last.last_state = Some(crate::automations::FiringState::Succeeded);
    // Every page is loaded, so an automation added after them joins
    // the list where the reader would find it.
    let beyond = list_refresh_rows(PAGE + 2).pop().unwrap();
    receive_list(&mut state, sequence, vec![last, beyond.clone()]);
    assert!(state.loaded_list_refresh.is_none());
    assert!(!state.read_owed(), "every loaded row was read");
    assert_eq!(
        state.rows[PAGE].last_state,
        Some(crate::automations::FiringState::Succeeded)
    );
    assert_eq!(state.rows.last().map(|row| row.id), Some(beyond.id));
    let Some(Effect::Request { sequence, request }) = poll_list(&mut state) else {
        panic!()
    };
    assert_eq!(
        request,
        Request::List {
            after: None,
            limit: PAGE
        },
        "completed passes wrap"
    );
    // One automation deleted and another added in its range: the list
    // shows both changes in place.
    let mut unknown = first[1].clone();
    unknown.id = Uuid::from_u128(3);
    first[1] = unknown;
    receive_list(&mut state, sequence, first);
    let mut expected = ids.clone();
    expected[1] = Uuid::from_u128(3);
    expected.push(beyond.id);
    assert_eq!(
        state.rows.iter().map(|row| row.id).collect::<Vec<_>>(),
        expected
    );
    assert_eq!(state.after, manual_after);
    assert!(!state.more);
    assert!(state.selected.is_none() && state.draft.is_none() && state.run.is_none());
}

/// A search needs the bots not loaded yet, however many pages they are on.
#[test]
fn a_search_reads_every_page_and_says_when_one_cannot_be() {
    let rows = list_refresh_rows(PAGE * 2 + 1);
    let mut state = State::default();
    let Some(Effect::Request { sequence, .. }) = state.update(Action::Refresh) else {
        panic!()
    };
    receive_list(&mut state, sequence, rows[..PAGE].to_vec());
    assert!(!state.want_every_bot(false));
    assert!(state.want_every_bot(true) && state.reads_every_page());
    let Some(Effect::Request { sequence, .. }) = state.update(Action::More) else {
        panic!()
    };
    // The next letter typed starts no second read of the page.
    assert!(state.want_every_bot(true));
    assert!(state.update(Action::More).is_none());
    let Some(Effect::Request { sequence, request }) = state.update(Action::Received {
        sequence,
        result: Arc::new(Ok(Response::Listed(rows[PAGE..PAGE * 2].to_vec()))),
    }) else {
        panic!("the last page is read by itself");
    };
    assert_eq!(
        request,
        Request::List {
            after: Some(rows[PAGE * 2 - 1].id),
            limit: PAGE
        }
    );
    // It isn't asked for over and over while it fails.
    state.update(Action::Received {
        sequence,
        result: Arc::new(Err("The daemon is busy".into())),
    });
    assert_eq!(state.more_failure(), Some("The daemon is busy"));
    assert!(state.error.is_none() && state.list_loaded() && !state.reads_every_page());
    assert_eq!(state.rows.len(), PAGE * 2);

    let Some(Effect::Request { sequence, .. }) = state.update(Action::More) else {
        panic!()
    };
    receive_list(&mut state, sequence, rows[PAGE * 2..].to_vec());
    assert_eq!(state.rows.len(), rows.len());
    assert!(state.more_failure().is_none() && !state.lists_more());
    assert!(!state.want_every_bot(true));
}

#[test]
fn a_page_asked_for_is_read_after_what_was_asked_since() {
    let rows = list_refresh_rows(PAGE + 1);
    let mut state = State::default();
    let Some(Effect::Request { sequence, .. }) = state.update(Action::Refresh) else {
        panic!()
    };
    receive_list(&mut state, sequence, rows[..PAGE].to_vec());
    assert!(state.update(Action::More).is_some());
    assert!(matches!(
        state.update(Action::Select(rows[0].id)),
        Some(Effect::Request {
            request: Request::Show { .. },
            ..
        })
    ));
    assert!(state.more_owed);
    state.pending = None;
    state.changed = false;
    assert!(state.read_owed());
    assert!(matches!(
        state.update(Action::Tick),
        Some(Effect::Request {
            request: Request::List { after: Some(after), .. },
            ..
        }) if after == rows[PAGE - 1].id
    ));
}

#[test]
fn what_is_typed_in_the_form_goes_with_a_read_of_the_list() {
    let rows = list_refresh_rows(PAGE + 1);
    let mut state = State::default();
    let Some(Effect::Request { sequence, .. }) = state.update(Action::Refresh) else {
        panic!()
    };
    receive_list(&mut state, sequence, rows[..PAGE].to_vec());
    state.update(Action::New);
    let Some(Effect::Request { sequence, .. }) = state.update(Action::More) else {
        panic!()
    };
    state.update(Action::Field(Field::Name, "Triage".into()));
    assert_eq!(state.draft.as_ref().unwrap().name, "Triage");
    receive_list(&mut state, sequence, rows[PAGE..].to_vec());
    assert_eq!(state.rows.len(), rows.len());
    assert_eq!(state.draft.as_ref().unwrap().name, "Triage");
}

/// Beside an open automation, the rest of a long list is read page by
/// page without reading the automation again, and a change told
/// meanwhile is read from the top once the pages are done.
#[test]
fn a_long_list_beside_an_open_automation_reads_its_pages_by_themselves() {
    let rows = list_refresh_rows(PAGE * 2);
    let mut state = State::default();
    let Some(Effect::Request { sequence, .. }) = state.update(Action::Refresh) else {
        panic!()
    };
    receive_list(&mut state, sequence, rows[..PAGE].to_vec());
    let Some(Effect::Request { sequence, .. }) = state.update(Action::More) else {
        panic!()
    };
    receive_list(&mut state, sequence, rows[PAGE..].to_vec());
    let mut open = automation();
    open.id = rows[0].id;
    state.selected = Some(open);
    state.set_section(Section::Automations);
    state.changed = false;
    state.list_owed = true;
    let Some(Effect::Request {
        sequence,
        request: Request::List { after: None, .. },
    }) = state.read_list_beside()
    else {
        panic!("the list beside it is read from the top");
    };
    receive_list(&mut state, sequence, rows[..PAGE].to_vec());
    assert!(state.read_owed(), "its second page is owed");
    let Some(Effect::Request { sequence, request }) = state.update(Action::Tick) else {
        panic!()
    };
    assert_eq!(
        request,
        Request::List {
            after: Some(rows[PAGE - 1].id),
            limit: PAGE
        },
        "not the open automation again"
    );
    // Told of a change while the last page is read.
    state.told_changed();
    receive_list(&mut state, sequence, rows[PAGE..].to_vec());
    assert!(state.read_owed());
    assert!(matches!(
        state.update(Action::Tick),
        Some(Effect::Request {
            request: Request::Show { .. },
            ..
        })
    ));
}

#[test]
fn paginated_list_refresh_rejects_bad_pages_and_yields_to_foreground_intent() {
    use crate::automations::HistoryPage;

    fn loaded() -> (State, Vec<Summary>) {
        let rows = list_refresh_rows(PAGE * 2);
        let mut state = State::default();
        let Some(Effect::Request { sequence, .. }) = state.update(Action::Refresh) else {
            panic!()
        };
        receive_list(&mut state, sequence, rows[..PAGE].to_vec());
        let Some(Effect::Request { sequence, .. }) = state.update(Action::More) else {
            panic!()
        };
        receive_list(&mut state, sequence, rows[PAGE..].to_vec());
        (state, rows)
    }
    for bad in [
        "duplicate",
        "reversed",
        "oversized",
        "before",
        "wrong response",
        "error",
    ] {
        let (mut state, rows) = loaded();
        let Some(Effect::Request { sequence, .. }) = poll_list(&mut state) else {
            panic!()
        };
        receive_list(&mut state, sequence, rows[..PAGE].to_vec());
        let cursor = state
            .loaded_list_refresh
            .map(|value| (value.after, value.through));
        let manual = (state.after, state.more);
        let Some(Effect::Request { sequence, .. }) = poll_list(&mut state) else {
            panic!()
        };
        let mut changed = rows[PAGE].clone();
        changed.enabled = false;
        let result = match bad {
            "duplicate" => Ok(Response::Listed(vec![changed.clone(), changed])),
            "reversed" => Ok(Response::Listed(vec![rows[PAGE + 1].clone(), changed])),
            "oversized" => Ok(Response::Listed(
                list_refresh_rows(PAGE * 2 + 1)[PAGE..].to_vec(),
            )),
            "before" => Ok(Response::Listed(vec![rows[0].clone()])),
            "wrong response" => Ok(Response::Automation(Box::new(automation()))),
            _ => Err("Fixture list read failed".into()),
        };
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(result),
        });
        assert_eq!(
            *state.rows, rows,
            "{bad} may not partly update a valid prefix"
        );
        assert_eq!((state.after, state.more), manual);
        assert_eq!(
            state
                .loaded_list_refresh
                .map(|value| (value.after, value.through)),
            cursor
        );
        assert!(state.selected.is_none() && state.history.is_empty());
        assert!(matches!(state.list_status, ListStatus::Failed(_)));
        assert!(
            matches!(poll_list(&mut state), Some(Effect::Request { request: Request::List { after: Some(after), limit: PAGE }, .. }) if after == rows[PAGE-1].id)
        );
    }
    for intent in ["more", "again", "new", "select"] {
        let (mut state, rows) = loaded();
        let manual = (state.after, state.more);
        let Some(Effect::Request { sequence: old, .. }) = poll_list(&mut state) else {
            panic!()
        };
        let action = match intent {
            "more" => Action::More,
            "again" => Action::ReadList,
            "new" => Action::New,
            _ => Action::Select(rows[0].id),
        };
        let effect = state.update(action);
        let accepted = state.pending.map(|(sequence, _)| sequence);
        let mut stale = rows[..PAGE].to_vec();
        stale[0].enabled = false;
        receive_list(&mut state, old, stale);
        assert_eq!(*state.rows, rows, "{intent} retires the old read");
        assert_eq!((state.after, state.more), manual);
        assert_eq!(state.pending.map(|(sequence, _)| sequence), accepted);
        match intent {
            "new" => assert!(state.draft.is_some()),
            "more" => assert!(
                matches!(effect, Some(Effect::Request { request: Request::List { after: Some(after), .. }, .. }) if after == rows.last().unwrap().id)
            ),
            "again" => assert!(matches!(
                effect,
                Some(Effect::Request {
                    request: Request::List { after: None, .. },
                    ..
                })
            )),
            _ => {
                let Some(Effect::Request {
                    sequence,
                    request: Request::Show { id },
                }) = effect
                else {
                    panic!()
                };
                assert_eq!(id, rows[0].id);
                let mut selected = automation();
                selected.id = id;
                assert!(
                    matches!(state.update(Action::Received { sequence, result: std::sync::Arc::new(Ok(Response::Automation(Box::new(selected)))) }), Some(Effect::Request { request: Request::History { id: Some(actual), .. }, .. }) if actual == id)
                );
                assert_eq!(state.selected.as_ref().unwrap().id, id);
            }
        }
    }

    // Save can insert a row outside the foreground UUID prefix. A failed
    // Browse retains it; More appends its real next page after that row.
    // Refresh must use UUID membership, without sorting the reader's slots.
    let (mut state, mut saved) = editing(None, None);
    state.update(Action::CancelEdit);
    let rows = list_refresh_rows(PAGE * 3);
    let Some(Effect::Request { sequence, .. }) = state.update(Action::ReadList) else {
        panic!()
    };
    receive_list(&mut state, sequence, rows[..PAGE].to_vec());
    state.update(Action::New);
    state.update(Action::Agent(1));
    state.update(Action::Field(Field::Name, "Saved outlier".into()));
    state.update(Action::Field(Field::Timezone, "UTC".into()));
    state.update(Action::Prompt(text_editor::Action::Edit(
        text_editor::Edit::Insert('x'),
    )));
    let Some(Effect::Request {
        sequence,
        request: Request::Create { definition, .. },
    }) = state.update(Action::Save)
    else {
        panic!("the ordinary new draft issues Create: {:?}", state.error);
    };
    saved.id = Uuid::from_u128(1000);
    saved.definition = definition;
    let Some(Effect::Request {
        sequence: history,
        request: Request::History { id: Some(id), .. },
    }) = state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Ok(Response::Automation(Box::new(saved.clone())))),
    })
    else {
        panic!()
    };
    assert_eq!(id, saved.id);
    state.update(Action::Received {
        sequence: history,
        result: std::sync::Arc::new(Ok(Response::History(HistoryPage {
            firings: vec![],
            next: None,
        }))),
    });
    let Some(Effect::Request { sequence, .. }) = state.update(Action::ReadList) else {
        panic!()
    };
    state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Err("Fixture transient list failure".into())),
    });
    assert_eq!(state.selected.as_ref().map(|open| open.id), Some(saved.id));
    let Some(Effect::Request { sequence, request }) = state.update(Action::More) else {
        panic!()
    };
    assert_eq!(
        request,
        Request::List {
            after: Some(rows[PAGE - 1].id),
            limit: PAGE
        }
    );
    receive_list(&mut state, sequence, rows[PAGE..PAGE * 2].to_vec());
    assert_eq!(state.rows[PAGE].id, saved.id);
    assert!(
        state.rows[PAGE].id > state.rows[PAGE + 1].id,
        "ordinary More leaves a non-sorted display snapshot"
    );
    let ids = state.rows.iter().map(|row| row.id).collect::<Vec<_>>();
    let manual = (state.after, state.more);
    for page in 0..3 {
        let Some(Effect::Request { sequence, request }) = poll_list(&mut state) else {
            panic!()
        };
        assert_eq!(
            request,
            Request::List {
                after: (page > 0).then(|| rows[page * PAGE - 1].id),
                limit: PAGE
            }
        );
        receive_list(
            &mut state,
            sequence,
            rows[page * PAGE..(page + 1) * PAGE].to_vec(),
        );
        assert_eq!(
            state.rows.iter().map(|row| row.id).collect::<Vec<_>>(),
            ids,
            "rows on pages the reader hasn't loaded don't join the list"
        );
    }
    let Some(Effect::Request { sequence, request }) = poll_list(&mut state) else {
        panic!("the saved maximum UUID remains in this finite pass")
    };
    assert_eq!(
        request,
        Request::List {
            after: Some(rows.last().unwrap().id),
            limit: PAGE
        }
    );
    let mut outlier = saved.summary(Some(crate::automations::FiringState::Failed));
    outlier.enabled = false;
    receive_list(&mut state, sequence, vec![outlier.clone()]);
    assert_eq!(state.rows[PAGE], outlier);
    assert_eq!(state.rows.iter().map(|row| row.id).collect::<Vec<_>>(), ids);
    assert_eq!((state.after, state.more), manual);
    assert!(state.loaded_list_refresh.is_none());
    assert_eq!(state.selected.as_ref().map(|open| open.id), Some(saved.id));
    assert!(state.draft.is_none() && state.history.is_empty());
}

fn budget_history_rows(count: usize) -> Vec<Firing> {
    (1..=count)
        .rev()
        .map(|i| {
            let mut firing = history_firing(i as u64, crate::automations::FiringState::Running);
            firing.id = Uuid::from_u128(i as u128);
            firing.automation = Uuid::from_u128(10_000 + i as u128);
            firing
        })
        .collect()
}

fn load_budget_history(state: &mut State, backend: &[Firing], pages: usize) {
    for page in 0..pages {
        let Some(Effect::Request {
            sequence,
            request:
                Request::History {
                    id: None,
                    before,
                    limit: PAGE,
                },
        }) = state.update(if page == 0 {
            Action::AllHistory
        } else {
            Action::MoreHistory
        })
        else {
            panic!("ordinary manual history page")
        };
        assert_eq!(
            before,
            (page > 0).then(|| history_cursor(history_key(&backend[page * PAGE - 1])))
        );
        let end = (page + 1) * PAGE;
        assert!(
            state
                .update(Action::Received {
                    sequence,
                    result: std::sync::Arc::new(Ok(Response::History(history_page(
                        backend[page * PAGE..end].to_vec(),
                        end < backend.len()
                    ))))
                })
                .is_none()
        );
    }
}

fn budget_poll(state: &mut State, backend: &[Firing]) -> Option<(u64, HistoryCursor)> {
    let Some(Effect::Request {
        sequence,
        request:
            Request::History {
                id: None,
                before: None,
                limit: PAGE,
            },
    }) = state.update(Action::Tick)
    else {
        panic!("one newest metadata page per Tick")
    };
    match state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Ok(Response::History(history_page(
            backend[..backend.len().min(PAGE)].to_vec(),
            backend.len() > PAGE,
        )))),
    }) {
        Some(Effect::Request {
            sequence,
            request:
                Request::History {
                    id: None,
                    before: Some(before),
                    limit: PAGE,
                },
        }) => Some((sequence, before)),
        None => None,
        _ => panic!("never fan out full RunDetail reads"),
    }
}

fn receive_budget_page(
    state: &mut State,
    sequence: u64,
    before: &HistoryCursor,
    backend: &[Firing],
) {
    let older = backend
        .iter()
        .filter(|firing| history_key(firing) < (before.created_ms, before.id))
        .collect::<Vec<_>>();
    let page = older
        .iter()
        .take(PAGE)
        .map(|firing| (**firing).clone())
        .collect();
    assert!(
        state
            .update(Action::Received {
                sequence,
                result: std::sync::Arc::new(Ok(Response::History(history_page(
                    page,
                    older.len() > PAGE
                ))))
            })
            .is_none(),
        "no immediate third read or detail chain"
    );
    assert!(state.pending.is_none());
}

#[test]
fn older_coalesced_skip_groups_refresh_without_growing_the_loaded_history() {
    use crate::automations::{FiringState, Occurrence, SkipReason, SkippedOccurrences, Trigger};
    let mut backend = budget_history_rows(PAGE * 3);
    for row in &mut backend {
        row.state = FiringState::Succeeded;
    }
    let index = PAGE + 3;
    let group = &mut backend[index];
    group.state = FiringState::Skipped;
    group.skip = Some(SkipReason::Overlap);
    group.trigger = Trigger::Scheduled {
        occurrence: Occurrence {
            due_ms: group.created_ms,
            local: "first exact occurrence".into(),
        },
    };
    group.skipped_occurrences = Some(SkippedOccurrences {
        count: 1,
        first_occurrence_ms: group.created_ms,
        last_occurrence_ms: group.created_ms,
    });
    let mut state = State::default();
    load_budget_history(&mut state, &backend, 2);
    let ids: Vec<_> = state.history.iter().map(|row| row.id).collect();
    let cursor = state.history_next.clone();
    for count in [2, 3] {
        let group = &mut backend[index];
        let last = group.created_ms + count * 60_000;
        group.skipped_occurrences.as_mut().unwrap().count = count;
        group
            .skipped_occurrences
            .as_mut()
            .unwrap()
            .last_occurrence_ms = last;
        group.trigger = Trigger::Scheduled {
            occurrence: Occurrence {
                due_ms: last,
                local: format!("exact occurrence {count}"),
            },
        };
        let (sequence, before) = budget_poll(&mut state, &backend)
            .expect("an old terminal skip group still has mutable metadata");
        receive_budget_page(&mut state, sequence, &before, &backend);
        assert_eq!(state.history[index], backend[index]);
        assert_eq!(
            state.history.iter().map(|row| row.id).collect::<Vec<_>>(),
            ids
        );
        assert_eq!(state.history_next, cursor);
    }
}

#[test]
fn cleanup_compaction_of_old_ungrouped_skips_is_applied_by_bounded_refresh() {
    use crate::automations::{FiringState, Occurrence, SkipReason, SkippedOccurrences, Trigger};
    let mut backend = budget_history_rows(PAGE * 3);
    for row in &mut backend {
        row.state = FiringState::Succeeded;
    }
    let first_index = PAGE + 4;
    let second_index = PAGE + 3;
    let automation = backend[first_index].automation;
    for (index, due) in [(first_index, 100), (second_index, 200)] {
        let row = &mut backend[index];
        row.automation = automation;
        row.state = FiringState::Skipped;
        row.skip = Some(SkipReason::PrecheckExit);
        row.trigger = Trigger::Scheduled {
            occurrence: Occurrence {
                due_ms: due,
                local: format!("exact occurrence {due}"),
            },
        };
        assert!(row.skipped_occurrences.is_none());
    }
    let first_id = backend[first_index].id;
    let second = backend[second_index].clone();
    let mut state = State::default();
    load_budget_history(&mut state, &backend, 2);
    let ids: Vec<_> = state.history.iter().map(|row| row.id).collect();
    let cursor = state.history_next.clone();
    backend[first_index].skipped_occurrences = Some(SkippedOccurrences {
        count: 2,
        first_occurrence_ms: 100,
        last_occurrence_ms: 200,
    });
    backend[first_index].trigger = second.trigger;
    backend.remove(second_index);
    let (sequence, before) = budget_poll(&mut state, &backend)
        .expect("cleanup can still compact old scheduled skips without a summary");
    receive_budget_page(&mut state, sequence, &before, &backend);
    assert_eq!(
        state
            .history
            .iter()
            .find(|row| row.id == first_id)
            .unwrap()
            .skipped_occurrences
            .as_ref()
            .unwrap()
            .count,
        2
    );
    assert_eq!(
        state.history.iter().map(|row| row.id).collect::<Vec<_>>(),
        ids.into_iter()
            .filter(|id| *id != second.id)
            .collect::<Vec<_>>(),
        "the run compacted into the group leaves the list"
    );
    assert_eq!(state.history_next, cursor);
}

#[test]
fn compacted_history_drops_the_merged_runs_and_keeps_unresolved_work() {
    use crate::automations::{FiringState, Occurrence, SkipReason, SkippedOccurrences, Trigger};
    let mut first = history_firing(100, FiringState::Skipped);
    first.skip = Some(SkipReason::Overlap);
    first.finished_ms = Some(100);
    first.trigger = Trigger::Scheduled {
        occurrence: Occurrence {
            due_ms: 100,
            local: "first exact occurrence".into(),
        },
    };
    first.skipped_occurrences = Some(SkippedOccurrences {
        count: 1,
        first_occurrence_ms: 100,
        last_occurrence_ms: 100,
    });
    let mut second = first.clone();
    second.id = Uuid::new_v4();
    second.created_ms = 200;
    second.finished_ms = Some(200);
    second.trigger = Trigger::Scheduled {
        occurrence: Occurrence {
            due_ms: 200,
            local: "second exact occurrence".into(),
        },
    };
    second
        .skipped_occurrences
        .as_mut()
        .unwrap()
        .first_occurrence_ms = 200;
    second
        .skipped_occurrences
        .as_mut()
        .unwrap()
        .last_occurrence_ms = 200;
    let active = history_firing(90, FiringState::Waiting);
    let mut held = history_firing(80, FiringState::Failed);
    held.release_pending = true;
    let old = vec![second.clone(), first.clone(), active.clone(), held.clone()];
    let mut state = State::default();
    let Some(Effect::Request { sequence, .. }) = state.update(Action::AllHistory) else {
        panic!()
    };
    state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Ok(Response::History(history_page(old, false)))),
    });
    let cursor = state.history_next.clone();
    first.skipped_occurrences.as_mut().unwrap().count = 2;
    first.finished_ms = Some(200);
    first.trigger = second.trigger.clone();
    first
        .skipped_occurrences
        .as_mut()
        .unwrap()
        .last_occurrence_ms = 200;
    assert!(budget_poll(&mut state, &[first.clone()]).is_none());
    assert_eq!(
        *state.history,
        vec![first, active, held],
        "the compacted run leaves; unresolved work stays until a read settles it"
    );
    assert_eq!(state.history_next, cursor);

    // A bounded page says nothing about settled rows beyond its tail.
    let mut backend = budget_history_rows(PAGE * 3);
    for row in &mut backend {
        row.state = FiringState::Succeeded;
    }
    let mut state = State::default();
    load_budget_history(&mut state, &backend, 2);
    let original = state.history.clone();
    assert!(budget_poll(&mut state, &backend).is_none());
    assert_eq!(
        *state.history, original,
        "older settled pages remain outside the covered range"
    );
}

#[test]
fn history_poll_batches_loaded_metadata_once_and_fairly_reaches_older_release() {
    use crate::automations::FiringState;
    let mut backend = budget_history_rows(PAGE * 4);
    backend[PAGE * 3 - 1].state = FiringState::Failed;
    backend[PAGE * 3 - 1].release_pending = true;
    let mut state = State::default();
    load_budget_history(&mut state, &backend, 3);
    let ids = state
        .history
        .iter()
        .map(|firing| firing.id)
        .collect::<Vec<_>>();
    let manual = state.history_next.clone();
    backend[PAGE * 3 - 1].release_pending = false;
    for tick in 0..4 {
        let (sequence, before) = budget_poll(&mut state, &backend).expect("one older batch");
        let expected = if tick % 2 == 0 { PAGE } else { PAGE * 2 };
        assert_eq!(
            before,
            history_cursor(
                including_history_key(history_key(&backend[expected]))
                    .unwrap()
                    .unwrap()
            )
        );
        assert!(
            backend[..PAGE]
                .iter()
                .all(|fresh| history_key(fresh) >= (before.created_ms, before.id)),
            "fresh newest rows are not requested twice"
        );
        receive_budget_page(&mut state, sequence, &before, &backend);
        assert_eq!(
            state.read_owed(),
            state.history_refresh.is_some(),
            "the next batch is read next, and only while one remains"
        );
        assert_eq!(
            state
                .history
                .iter()
                .map(|firing| firing.id)
                .collect::<Vec<_>>(),
            ids
        );
        assert_eq!(state.history_next, manual);
        assert!(state.run.is_none() && state.selected.is_none() && state.draft.is_none());
        if tick >= 1 {
            assert_eq!(state.history[PAGE * 3 - 1].state, FiringState::Failed);
            assert!(
                !state.history[PAGE * 3 - 1].release_pending,
                "tail cleanup metadata refreshed without full details"
            );
        }
    }
    assert_eq!(
        including_history_key((7, Uuid::from_u128(u128::MAX))).unwrap(),
        Some((8, Uuid::nil()))
    );
    assert_eq!(
        including_history_key((i64::MAX as u64, Uuid::from_u128(u128::MAX))).unwrap(),
        None
    );
    assert!(including_history_key((u64::MAX, Uuid::nil())).is_err());
    assert!(including_history_key((u64::MAX, Uuid::from_u128(u128::MAX))).is_err());
}

#[test]
fn history_batch_cursor_survives_new_arrivals_compaction_errors_and_foreground_supersession() {
    use crate::automations::{FiringState, HistoryPage};
    let original = budget_history_rows(PAGE * 4);
    let mut state = State::default();
    load_budget_history(&mut state, &original, 3);
    let ids = state
        .history
        .iter()
        .map(|firing| firing.id)
        .collect::<Vec<_>>();
    let manual = state.history_next.clone();
    let mut burst = (0..PAGE)
        .map(|i| {
            let mut firing = history_firing(1_000_000 - i as u64, FiringState::Running);
            firing.id = Uuid::from_u128(1_000_000 - i as u128);
            firing
        })
        .collect::<Vec<_>>();
    burst.extend(original.clone());
    assert!(
        budget_poll(&mut state, &burst).is_none(),
        "a newest page that doesn't reach the loaded runs replaces them"
    );
    assert_eq!(*state.history, burst[..PAGE]);
    assert_eq!(
        state.history_next,
        Some(history_cursor(history_key(&burst[PAGE - 1])))
    );
    assert_ne!(state.history_next, manual);
    // Start the independent compaction/new-arrival pass from the same
    // ordinarily loaded snapshot.
    let mut state = State::default();
    load_budget_history(&mut state, &original, 3);
    // New rows join above a finite scan; a deleted loaded row must not
    // become terminal or be dropped merely because no page returns it.
    let missing = original[PAGE + 5].id;
    for tick in 0..5 {
        let arrived = tick * 10;
        let mut backend = budget_history_rows(PAGE * 4 + arrived);
        backend.retain(|firing| firing.id != missing);
        for firing in &mut backend {
            if ids.contains(&firing.id) {
                firing.state = FiringState::Succeeded;
            }
        }
        if let Some((sequence, before)) = budget_poll(&mut state, &backend) {
            receive_budget_page(&mut state, sequence, &before, &backend);
        }
        assert_eq!(
            state
                .history
                .iter()
                .map(|firing| firing.id)
                .collect::<Vec<_>>(),
            backend[..arrived]
                .iter()
                .map(|firing| firing.id)
                .chain(ids.iter().copied())
                .collect::<Vec<_>>()
        );
        assert_eq!(state.history_next, manual);
    }
    assert_eq!(
        state.history.last().unwrap().state,
        FiringState::Succeeded,
        "new arrivals cannot restart a finite old range forever"
    );
    assert_eq!(
        state
            .history
            .iter()
            .find(|firing| firing.id == missing)
            .unwrap()
            .state,
        FiringState::Running
    );

    // A failed first batch advances only past an actually issued loaded
    // candidate. Later rows get a turn before the failed row is retried.
    let mut state = State::default();
    load_budget_history(&mut state, &original, 3);
    let (sequence, first) = budget_poll(&mut state, &original).unwrap();
    state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Err("bounded page failure".into())),
    });
    assert!(matches!(state.history_status, HistoryStatus::Failed(_)));
    let (sequence, second) = budget_poll(&mut state, &original).unwrap();
    assert!((second.created_ms, second.id) < (first.created_ms, first.id));
    state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Err("another bounded page failure".into())),
    });
    let (sequence, third) = budget_poll(&mut state, &original).unwrap();
    assert!((third.created_ms, third.id) < (second.created_ms, second.id));
    let mut completed = original.clone();
    for firing in &mut completed {
        firing.state = FiringState::Succeeded;
    }
    receive_budget_page(&mut state, sequence, &third, &completed);
    assert_eq!(
        state.history[PAGE].state,
        FiringState::Running,
        "failed candidate is not falsely settled"
    );
    assert_eq!(state.history[PAGE + 1].state, FiringState::Running);
    assert_eq!(state.history[PAGE + 2].state, FiringState::Succeeded);
    for _ in 0..3 {
        if let Some((sequence, before)) = budget_poll(&mut state, &completed) {
            receive_budget_page(&mut state, sequence, &before, &completed);
        }
    }
    assert_eq!(
        state.history[PAGE].state,
        FiringState::Succeeded,
        "wrap revisits the original failed candidate"
    );

    for next in [
        Action::New,
        Action::Select(original[0].automation),
        Action::Refresh,
    ] {
        let mut state = State::default();
        load_budget_history(&mut state, &original, 3);
        let (sequence, before) = budget_poll(&mut state, &original).unwrap();
        state.update(next);
        let pending = state.pending.map(|(sequence, _)| sequence);
        let snapshot = state.history.clone();
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::History(history_page(
                original[PAGE..PAGE * 2].to_vec(),
                true,
            )))),
        });
        assert_eq!(
            *state.history, snapshot,
            "late valid page cannot cross foreground context"
        );
        assert_eq!(state.pending.map(|(sequence, _)| sequence), pending);
        assert!(before.created_ms > original.last().unwrap().created_ms);
    }

    for bad in ["foreign", "order", "cursor", "duplicate", "detail"] {
        let mut state = State::default();
        load_budget_history(&mut state, &original, 3);
        let snapshot = state.history.clone();
        let outcomes = state.last_firings.clone();
        let Some(Effect::Request { sequence, .. }) = state.update(Action::Tick) else {
            panic!("newest poll")
        };
        let mut page = history_page(original[..PAGE].to_vec(), true);
        match bad {
            "foreign" => page.firings[0].automation = Uuid::new_v4(),
            "order" => page.firings.swap(0, 1),
            "duplicate" => page.firings[1] = page.firings[0].clone(),
            "cursor" => page.next = Some(history_cursor(history_key(&original[0]))),
            _ => {}
        }
        let response = if bad == "detail" {
            Response::Detail(Box::new(RunDetail {
                chat_detached: false,
                prompt: None,
                definition: automation().definition,
                firing: original[0].clone(),
                agent: None,
                run: None,
            }))
        } else {
            Response::History(page)
        };
        assert!(
            state
                .update(Action::Received {
                    sequence,
                    result: std::sync::Arc::new(Ok(response))
                })
                .is_none()
        );
        assert_eq!(
            *state.history, snapshot,
            "newest malformed page cannot enter known rows: {bad}"
        );
        assert_eq!(
            state.last_firings, outcomes,
            "no outcome mutation before validation"
        );
        assert!(matches!(state.history_status, HistoryStatus::Failed(_)));
        assert!(state.run.is_none() && state.history_refresh.is_none());
    }

    let owner = automation();
    let mut scoped = original.clone();
    for firing in &mut scoped {
        firing.automation = owner.id;
    }
    let mut state = State::default();
    let Some(Effect::Request { sequence, .. }) = state.update(Action::Select(owner.id)) else {
        panic!("select exact owner")
    };
    let Some(Effect::Request { sequence, .. }) = state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Ok(Response::Automation(Box::new(owner.clone())))),
    }) else {
        panic!("initial scoped history")
    };
    state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Ok(Response::History(history_page(
            scoped[..PAGE].to_vec(),
            true,
        )))),
    });
    let Some(Effect::Request { sequence, .. }) = state.update(Action::MoreHistory) else {
        panic!("older scoped page")
    };
    state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Ok(Response::History(history_page(
            scoped[PAGE..PAGE * 2].to_vec(),
            true,
        )))),
    });
    let Some(Effect::Request {
        sequence,
        request: Request::Show { id },
    }) = state.update(Action::Tick)
    else {
        panic!("selected definition still uses its existing Show read")
    };
    assert_eq!(id, owner.id);
    let Some(Effect::Request { sequence, .. }) = state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Ok(Response::Automation(Box::new(owner)))),
    }) else {
        panic!("scoped newest read")
    };
    let snapshot = state.history.clone();
    let mut foreign = history_firing(999, FiringState::Succeeded);
    foreign.automation = Uuid::new_v4();
    assert!(
        state
            .update(Action::Received {
                sequence,
                result: std::sync::Arc::new(Ok(Response::History(history_page(
                    vec![foreign],
                    false
                ))))
            })
            .is_none()
    );
    assert_eq!(
        *state.history, snapshot,
        "unseen foreign firing cannot change a selected scope"
    );
    assert!(matches!(state.history_status, HistoryStatus::Failed(_)));

    // Typed pending rejects full-detail and malformed page shapes before
    // any update, while an empty valid response keeps absent rows intact.
    for bad in [
        "foreign",
        "order",
        "cursor",
        "oversized",
        "identity",
        "duplicate",
        "detail",
        "empty",
    ] {
        let mut state = State::default();
        load_budget_history(&mut state, &original, 3);
        let (sequence, _) = budget_poll(&mut state, &original).unwrap();
        let snapshot = state.history.clone();
        let mut page = history_page(original[PAGE..PAGE * 2].to_vec(), true);
        match bad {
            "foreign" => page.firings[0].automation = Uuid::new_v4(),
            "order" => page.firings.swap(0, 1),
            "duplicate" => page.firings[1] = page.firings[0].clone(),
            "cursor" => page.next = Some(history_cursor(history_key(&original[0]))),
            "oversized" => page = history_page(original[PAGE..PAGE * 2 + 1].to_vec(), false),
            "identity" => page.firings[0].created_ms -= 1,
            "empty" => {
                page = HistoryPage {
                    firings: vec![],
                    next: None,
                }
            }
            _ => {}
        }
        let response = if bad == "detail" {
            Response::Detail(Box::new(RunDetail {
                chat_detached: false,
                prompt: None,
                definition: automation().definition,
                firing: original[PAGE].clone(),
                agent: None,
                run: None,
            }))
        } else {
            Response::History(page)
        };
        assert!(
            state
                .update(Action::Received {
                    sequence,
                    result: std::sync::Arc::new(Ok(response))
                })
                .is_none()
        );
        assert_eq!(
            *state.history, snapshot,
            "atomic rejection/absence preserves loaded rows: {bad}"
        );
        assert_eq!(state.history_next, manual);
        assert!(state.run.is_none());
        if bad == "empty" {
            assert!(state.history_refresh.is_none());
        } else {
            assert!(
                matches!(state.history_status, HistoryStatus::Failed(_)),
                "{bad}"
            );
        }
    }
}

#[test]
fn refused_removal_survives_periodic_refresh_until_the_user_changes_subject() {
    use crate::automations::FiringState;

    let owner = automation();
    let mut other = automation();
    other.definition.name = "Another automation".into();
    let mut firing = history_firing(100, FiringState::Succeeded);
    firing.automation = owner.id;
    let mut state = State {
        rows: vec![owner.summary(Some(firing.state)), other.summary(None)].into(),
        selected: Some(owner.clone()),
        list_status: ListStatus::Loaded,
        history: vec![firing.clone()].into(),
        history_status: HistoryStatus::Loaded,
        ..Default::default()
    };
    state.update(Action::Remove);
    let generation = state.confirmation.as_ref().unwrap().generation;
    let Some(Effect::Request {
        sequence,
        request: Request::Remove { id, revision },
    }) = state.update(Action::Confirm(generation))
    else {
        panic!("confirm removal of the displayed revision");
    };
    assert_eq!((id, revision), (owner.id, owner.revision));
    let refusal = "The exact provider ownership is unavailable for reconciliation";
    state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Err(refusal.into())),
    });
    for reply in [
        Ok(Response::History(history_page(vec![firing.clone()], false))),
        Err("Temporary history read failure".into()),
        Ok(Response::Detail(Box::new(run_of(&owner)))),
        Ok(Response::History(history_page(vec![firing.clone()], false))),
    ] {
        let Some(Effect::Request {
            sequence,
            request: Request::Show { id },
        }) = state.update(Action::Tick)
        else {
            panic!("periodic refresh reads the selected automation");
        };
        assert_eq!(id, owner.id);
        assert_eq!(state.error.as_deref(), Some(refusal));
        let Some(Effect::Request {
            sequence,
            request: Request::History { id, .. },
        }) = state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::Automation(Box::new(owner.clone())))),
        })
        else {
            panic!("the refresh continues to the selected history");
        };
        assert_eq!(id, Some(owner.id));
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(reply),
        });
        settle_pause_cause(&mut state);
        // The poll ends with the list beside the automation.
        if let Some((sequence, Pending::RefreshList)) = state.pending {
            receive_list(&mut state, sequence, vec![owner.summary(None)]);
        }
        assert_eq!(state.error.as_deref(), Some(refusal));
    }
    assert_eq!(state.history_status, HistoryStatus::Loaded);
    // Context reads and callbacks with no live target cannot acknowledge
    // the failed operation.
    for action in [
        Action::Field(Field::Name, "Retained editor callback".into()),
        Action::CancelEdit,
        Action::CloseRun,
        Action::CancelRun {
            automation: owner.id,
            firing: firing.id,
        },
        Action::OpenSession,
        Action::Confirm(generation),
    ] {
        assert!(state.update(action).is_none());
        assert_eq!(state.error.as_deref(), Some(refusal));
    }
    let Some(Effect::Request {
        sequence,
        request: Request::Audit { id, .. },
    }) = state.update(Action::Lifecycle)
    else {
        panic!("investigating recorded changes reads the same subject");
    };
    assert_eq!(id, owner.id);
    state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Ok(Response::Audit(crate::automations::LifecyclePage {
            events: vec![],
            next: None,
            earlier_events_unavailable: false,
        }))),
    });
    assert_eq!(state.error.as_deref(), Some(refusal));
    let Some(Effect::Request {
        sequence,
        request: Request::Show { id },
    }) = state.update(Action::Select(other.id))
    else {
        panic!("the user selects another automation");
    };
    assert_eq!(id, other.id);
    assert!(state.error.is_none());
    let Some(Effect::Request { sequence, .. }) = state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Ok(Response::Automation(Box::new(other.clone())))),
    }) else {
        panic!("read the new subject's history");
    };
    state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Ok(Response::History(history_page(vec![], false)))),
    });
    assert_eq!(state.selected.as_ref().unwrap().id, other.id);
    assert!(state.error.is_none());
}

#[test]
fn transient_history_and_run_read_errors_recover_through_polling() {
    for surface in ["history", "run"] {
        let owner = automation();
        let detail = run_of(&owner);
        let mut state = State {
            rows: vec![owner.summary(None)].into(),
            selected: Some(owner.clone()),
            run: (surface == "run").then_some(detail.clone()),
            ..Default::default()
        };
        let action = match surface {
            "history" => Action::History,
            _ => Action::Refresh,
        };
        let Some(Effect::Request { sequence, .. }) = state.update(action) else {
            panic!("the user requests a {surface} read");
        };
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Err("Temporary read failure".into())),
        });
        assert_eq!(state.error.as_deref(), Some("Temporary read failure"));
        let Some(Effect::Request { sequence, request }) = state.update(Action::Tick) else {
            panic!("polling retries {surface}");
        };
        let response = match request {
            Request::Show { id } if surface == "history" && id == owner.id => {
                Response::Automation(Box::new(owner))
            }
            Request::ShowFiring { id } if surface == "run" && id == detail.firing.id => {
                Response::Detail(Box::new(detail))
            }
            _ => panic!("poll the same {surface} subject"),
        };
        let followup = state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(response)),
        });
        if surface == "history" {
            let Some(Effect::Request {
                sequence,
                request: Request::History { .. },
            }) = followup
            else {
                panic!("finish the history retry");
            };
            state.update(Action::Received {
                sequence,
                result: std::sync::Arc::new(Ok(Response::History(history_page(vec![], false)))),
            });
        }
        assert!(state.error.is_none(), "{surface} read recovered");
    }
}

#[test]
fn a_run_that_could_not_open_says_why_until_the_next_choice() {
    let refusal = "This run's details are no longer available.";
    let owner = automation();
    let mut state = State {
        rows: vec![owner.summary(None)].into(),
        selected: Some(owner),
        ..Default::default()
    };
    let Some(Effect::Request { sequence, .. }) = state.update(Action::Run(Uuid::new_v4())) else {
        panic!("choosing a row reads its run");
    };
    state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Err(refusal.into())),
    });
    let Some(Effect::Request { sequence, .. }) = state.update(Action::Tick) else {
        panic!("polling continues beside the failed read");
    };
    assert_eq!(state.error.as_deref(), Some(refusal));
    state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Err("A poll that also failed".into())),
    });
    assert_eq!(state.error.as_deref(), Some(refusal));
    state.update(Action::AllHistory);
    assert!(state.error.is_none());
}

#[test]
fn an_automation_stopped_at_a_run_leads_to_that_run() {
    let mut stuck = automation();
    stuck.active_firing = Some(Uuid::new_v4());
    let shown = |automation: &Automation| {
        let state = State {
            selected: Some(automation.clone()),
            ..Default::default()
        };
        buttons(&state, 900.0)
            .into_iter()
            .any(|button| button == ("See the run".into(), true))
    };
    assert!(!shown(&stuck), "a run that goes on is in the history");
    stuck.blocked = Some("Its session could not be closed".into());
    assert!(shown(&stuck));
    assert_eq!(blocking_run(&stuck), stuck.active_firing);
    stuck.also_active = vec![Uuid::new_v4()];
    assert!(!shown(&stuck), "nothing says which of them it is");
}

#[test]
fn an_automation_says_why_it_cannot_be_removed_and_how_it_goes_on_after_cleanup() {
    use crate::automations::LifecycleCause;
    let mut held = automation();
    assert_eq!(
        held_reason(held.blocked.is_some(), held.active_firing.is_some(), None),
        None
    );
    held.active_firing = Some(Uuid::new_v4());
    assert!(
        held_reason(held.blocked.is_some(), held.active_firing.is_some(), None)
            .unwrap()
            .contains("cancel it")
    );
    held.blocked = Some("Its session could not be closed".into());
    assert!(
        held_reason(held.blocked.is_some(), held.active_firing.is_some(), None)
            .unwrap()
            .contains("needs your attention")
    );
    let cleaning = held_reason(
        held.blocked.is_some(),
        held.active_firing.is_some(),
        Some(LifecycleCause::PrecheckInterrupted),
    );
    assert!(
        cleaning
            .unwrap()
            .contains("Restarting the computer it runs on")
    );

    // What was said of the block is over once the daemon says so.
    held.enabled = false;
    held.paused_because = Some(crate::automations::NOTHING_HOLDS_IT.into());
    let state = State {
        selected: Some(held),
        ..Default::default()
    };
    let outline = Outline::of(&state, 900.0, 700.0);
    outline.text(crate::automations::NOTHING_HOLDS_IT);
    assert!(
        !outline
            .texts
            .iter()
            .any(|(text, _)| text == "Its session could not be closed")
    );
}

#[test]
fn active_detached_chat_disables_cancellation_in_run_history() {
    let mut detail = run_of(&automation());
    detail.firing.state = crate::automations::FiringState::Running;
    detail.chat_detached = true;
    let cancelled = cancel_action(&detail);
    let mut state = State {
        run: Some(detail),
        ..Default::default()
    };
    assert!(buttons(&state, 900.0).contains(&("Cancel run".into(), false)));
    Outline::of(&state, 900.0, 700.0).text("This chat is now managed from its own pane.");
    assert!(state.update(cancelled).is_none());
    assert!(state.pending.is_none());
}

#[test]
fn refused_cancellation_survives_run_polling_until_an_explicit_retry() {
    let owner = automation();
    let mut detail = run_of(&owner);
    detail.firing.state = crate::automations::FiringState::Running;
    let mut state = State {
        selected: Some(owner),
        run: Some(detail.clone()),
        ..Default::default()
    };
    let Some(Effect::Request {
        sequence,
        request: Request::Cancel { firing, .. },
    }) = state.update(cancel_action(&detail))
    else {
        panic!("the user cancels the displayed run");
    };
    assert_eq!(firing, detail.firing.id);
    let refusal = "The provider could not confirm cancellation";
    state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Err(refusal.into())),
    });
    let Some(Effect::Request {
        sequence,
        request: Request::ShowFiring { id },
    }) = state.update(Action::Tick)
    else {
        panic!("periodic refresh reads the run");
    };
    assert_eq!(id, detail.firing.id);
    state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Ok(Response::Detail(Box::new(detail.clone())))),
    });
    assert_eq!(state.error.as_deref(), Some(refusal));
    assert!(matches!(
        state.update(cancel_action(&detail)),
        Some(Effect::Request {
            request: Request::Cancel { .. },
            ..
        })
    ));
    assert!(state.error.is_none());
}

#[test]
fn uncertain_manual_retry_does_not_duplicate_polled_history() {
    let owner = automation();
    let mut state = State {
        selected: Some(owner.clone()),
        rows: vec![owner.summary(None)].into(),
        history_status: HistoryStatus::Loaded,
        ..State::default()
    };
    let Some(Effect::Request {
        sequence,
        request: Request::RunNow { request, .. },
    }) = state.update(pressed(&state, BotAction::Run))
    else {
        panic!("manual request");
    };
    let error = "Connection lost after send";
    state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Err(error.into())),
    });
    assert_eq!(state.error.as_deref(), Some(error));

    let mut firing = history_firing(100, crate::automations::FiringState::Succeeded);
    firing.automation = owner.id;
    firing.revision = owner.execution_revision;
    firing.trigger = crate::automations::Trigger::Manual { request };
    firing.finished_ms = Some(200);
    let Some(Effect::Request {
        sequence,
        request: Request::Show { id },
    }) = state.update(Action::Tick)
    else {
        panic!("poll automation");
    };
    assert_eq!(id, owner.id);
    let Some(Effect::Request {
        sequence,
        request: Request::History { id, .. },
    }) = state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Ok(Response::Automation(Box::new(owner.clone())))),
    })
    else {
        panic!("poll history");
    };
    assert_eq!(id, Some(owner.id));
    state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Ok(Response::History(history_page(
            vec![firing.clone()],
            false,
        )))),
    });
    assert_eq!(*state.history, vec![firing.clone()]);
    assert_eq!(
        state.manual_requests.get(&owner.id),
        Some(&(owner.execution_revision, request))
    );

    let Some(Effect::Request {
        sequence,
        request:
            Request::RunNow {
                id,
                execution_revision,
                request: retried,
                ..
            },
    }) = state.update(pressed(&state, BotAction::Run))
    else {
        panic!("retry original receipt");
    };
    assert_eq!(id, owner.id);
    assert_eq!(execution_revision, owner.execution_revision);
    assert_eq!(retried, request);
    state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Ok(Response::Firing(firing.clone().into()))),
    });
    assert_eq!(
        state
            .history
            .iter()
            .filter(|row| row.id == firing.id)
            .count(),
        1,
        "one idempotent run must appear only once in history"
    );
    assert_eq!(*state.history, vec![firing]);
    assert!(!state.manual_requests.contains_key(&owner.id));
}

#[test]
fn manual_firing_receipts_update_in_place_and_prepend_only_new_runs() {
    use crate::automations::{FiringState, Trigger};

    let owner = automation();
    let mut firing = history_firing(100, FiringState::Running);
    firing.automation = owner.id;
    firing.revision = owner.execution_revision;
    let Trigger::Manual { request } = firing.trigger else {
        panic!("manual firing");
    };
    let mut newer = history_firing(200, FiringState::Succeeded);
    newer.automation = owner.id;
    let mut older = history_firing(50, FiringState::Succeeded);
    older.automation = owner.id;
    let next = history_cursor(history_key(&older));
    let mut state = State {
        selected: Some(owner.clone()),
        history: vec![newer.clone(), firing.clone(), older.clone()].into(),
        history_status: HistoryStatus::Loaded,
        history_next: Some(next.clone()),
        manual_requests: std::collections::BTreeMap::from([(
            owner.id,
            (owner.execution_revision, request),
        )]),
        ..State::default()
    };
    firing.state = FiringState::Succeeded;
    firing.finished_ms = Some(150);
    firing.diagnostic = Some("Completed after the last poll".into());
    for (receipt_index, mut expected) in [
        (1, vec![newer.clone(), firing.clone(), older.clone()]),
        (
            0,
            vec![
                history_firing(300, FiringState::Accepted),
                newer,
                firing,
                older,
            ],
        ),
    ] {
        let Some(Effect::Request {
            sequence,
            request: Request::RunNow { request, .. },
        }) = state.update(pressed(&state, BotAction::Run))
        else {
            panic!("confirmed manual run");
        };
        let mut receipt = expected[receipt_index].clone();
        receipt.automation = owner.id;
        receipt.revision = owner.execution_revision;
        receipt.trigger = Trigger::Manual { request };
        expected[receipt_index] = receipt.clone();
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::Firing(receipt.into()))),
        });
        assert_eq!(*state.history, expected);
        assert_eq!(state.history_next, Some(next.clone()));
        assert!(!state.manual_requests.contains_key(&owner.id));
    }
}

#[test]
fn completed_run_notice_stays_with_its_automation_and_not_a_new_selection() {
    use crate::automations::{FiringState, HistoryPage, Trigger};

    fn receive_automation(state: &mut State, sequence: u64, value: Automation) {
        let Some(Effect::Request {
            sequence,
            request: Request::History { id, .. },
        }) = state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::Automation(Box::new(value.clone())))),
        })
        else {
            panic!("the selected definition reads its history")
        };
        assert_eq!(id, Some(value.id));
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::History(HistoryPage {
                firings: Vec::new(),
                next: None,
            }))),
        });
    }
    let a = automation();
    let mut b = a.clone();
    b.id = Uuid::new_v4();
    b.definition.name = "Unrequested automation B".into();
    let mut state = State {
        rows: vec![a.summary(None), b.summary(None)].into(),
        selected: Some(a.clone()),
        ..Default::default()
    };
    let Some(Effect::Request {
        sequence,
        request: Request::RunNow { id, request, .. },
    }) = state.update(pressed(&state, BotAction::Run))
    else {
        panic!("explicit run A")
    };
    assert_eq!(id, a.id);
    let mut firing = history_firing(100, FiringState::Accepted);
    firing.automation = a.id;
    firing.trigger = Trigger::Manual { request };
    firing.run = Some(crate::model::RunId::new());
    state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Ok(Response::Firing(firing.into()))),
    });
    let message = "Run requested: Queued";
    assert_eq!(state.notice.as_deref(), Some(message));
    Outline::of(&state, 900.0, 700.0).text(message);

    // Ordinary reads of A preserve its own confirmation, including an
    // explicit same-subject selection and a list-based Refresh.
    for action in [Action::Tick, Action::Select(a.id)] {
        let Some(Effect::Request {
            sequence,
            request: Request::Show { id },
        }) = state.update(action)
        else {
            panic!("same A read")
        };
        assert_eq!(id, a.id);
        receive_automation(&mut state, sequence, a.clone());
        assert_eq!(state.notice.as_deref(), Some(message));
    }
    let Some(Effect::Request {
        sequence,
        request: Request::List { .. },
    }) = state.update(Action::Refresh)
    else {
        panic!("explicit Refresh")
    };
    let Some(Effect::Request {
        sequence,
        request: Request::Show { id },
    }) = state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Ok(Response::Listed(vec![a.summary(None), b.summary(None)]))),
    })
    else {
        panic!("Refresh reloads A")
    };
    assert_eq!(id, a.id);
    receive_automation(&mut state, sequence, a.clone());
    assert_eq!(state.notice.as_deref(), Some(message));

    // Refused navigation cannot consume the prior confirmation or an
    // accepted/uncertain request's original UUID.
    let Some(Effect::Request {
        sequence,
        request: Request::RunNow { request, .. },
    }) = state.update(pressed(&state, BotAction::Run))
    else {
        panic!("second explicit run A")
    };
    assert!(state.update(Action::Select(b.id)).is_none());
    assert_eq!(state.selected.as_ref().unwrap().id, a.id);
    assert_eq!(state.notice, None, "asking again is about the next run");
    assert_eq!(
        state.manual_requests.get(&a.id),
        Some(&(a.execution_revision, request))
    );
    state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Err("Unobserved fixture reply".into())),
    });
    let Some(Effect::Request {
        sequence,
        request: Request::Show { id },
    }) = state.update(Action::Select(b.id))
    else {
        panic!("accepted selection B")
    };
    assert_eq!(id, b.id);
    receive_automation(&mut state, sequence, b.clone());
    assert_eq!(state.selected.as_ref().unwrap().id, b.id);
    assert!(state.notice.is_none());
    assert_eq!(
        state.manual_requests.get(&a.id),
        Some(&(a.execution_revision, request))
    );
    for width in [900.0, 360.0] {
        assert!(
            !Outline::of(&state, width, 700.0)
                .texts
                .iter()
                .any(|(text, _)| text == message)
        );
    }

    // A removal already returned to the list has no selected subject to
    // leave: refreshing that list should retain its useful confirmation.
    state.update(Action::Remove);
    let generation = state.confirmation.as_ref().unwrap().generation;
    let Some(Effect::Request {
        sequence,
        request: Request::Remove { id, .. },
    }) = state.update(Action::Confirm(generation))
    else {
        panic!("explicit remove B")
    };
    assert_eq!(id, b.id);
    state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Ok(Response::Removed)),
    });
    let removed =
        "\u{201c}Unrequested automation B\u{201d} was removed. Its past runs stay in history.";
    assert_eq!(state.notice.as_deref(), Some(removed));
    Outline::of(&state, 900.0, 700.0).text(removed);
    assert!(state.selected.is_none());
    let Some(Effect::Request { sequence, .. }) = state.update(Action::ReadList) else {
        panic!("already-list Browse")
    };
    state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Ok(Response::Listed(vec![a.summary(None)]))),
    });
    assert_eq!(state.notice.as_deref(), Some(removed));
    Outline::of(&state, 900.0, 700.0).text(removed);
}

#[test]
fn cancellation_notice_retires_only_when_accepted_navigation_leaves_its_run() {
    fn detail(owner: &Automation) -> RunDetail {
        let mut value = run_of(owner);
        let run = crate::model::RunId::new();
        value.firing.state = crate::automations::FiringState::Running;
        value.firing.run = Some(run);
        value.run = Some(crate::agent_execution::Run {
            id: run,
            agent: crate::model::AgentId::new(),
            state: crate::agent_execution::State::Running,
            revision: 1,
            accepted_ms: 100,
            started_ms: Some(100),
            finished_ms: None,
            provider_key: None,
            result: Default::default(),
        });
        value
    }
    fn canceled(owner: &Automation, firing: &RunDetail) -> State {
        let mut state = State {
            selected: Some(owner.clone()),
            ..Default::default()
        };
        let Some(Effect::Request {
            sequence,
            request: Request::ShowFiring { id },
        }) = state.update(Action::Run(firing.firing.id))
        else {
            panic!("open actual firing")
        };
        assert_eq!(id, firing.firing.id);
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::Detail(Box::new(firing.clone())))),
        });
        let Some(Effect::Request {
            sequence,
            request:
                Request::Cancel {
                    id,
                    firing: requested,
                },
        }) = state.update(cancel_action(firing))
        else {
            panic!("explicit cancel")
        };
        assert_eq!((id, requested), (owner.id, firing.firing.id));
        assert!(
            state
                .update(Action::InspectRun(crate::model::RunId::new()))
                .is_none()
        );
        assert_eq!(state.run.as_ref().unwrap().firing.id, firing.firing.id);
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::CancellationRequested)),
        });
        state
    }
    let owner = automation();
    let first = detail(&owner);
    let other = detail(&owner);
    let message = "Cancellation requested. The run updates when the cancellation is confirmed.";
    let mut state = canceled(&owner, &first);
    assert_eq!(state.notice.as_deref(), Some(message));
    Outline::of(&state, 900.0, 700.0).text(message);
    // Same firing read through normal tick, Refresh, row selection and
    // notification activation is not a new subject or completion.
    for action in [
        Action::Tick,
        Action::Refresh,
        Action::Run(first.firing.id),
        Action::InspectRun(first.run.as_ref().unwrap().id),
    ] {
        let Some(Effect::Request { sequence, .. }) = state.update(action) else {
            panic!("read the same run")
        };
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::Detail(Box::new(first.clone())))),
        });
        assert_eq!(state.notice.as_deref(), Some(message));
        assert_eq!(
            state.run.as_ref().unwrap().firing.state,
            crate::automations::FiringState::Running
        );
    }
    // Once the run has ended, its own state says how.
    let Some(Effect::Request { sequence, .. }) = state.update(Action::Tick) else {
        panic!("read the same run")
    };
    let mut ended = first.clone();
    ended.firing.state = crate::automations::FiringState::Cancelled;
    state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Ok(Response::Detail(Box::new(ended)))),
    });
    assert!(state.notice.is_none());
    for action in [
        Action::Run(other.firing.id),
        Action::InspectRun(other.run.as_ref().unwrap().id),
    ] {
        let mut state = canceled(&owner, &first);
        let Some(Effect::Request { sequence, request }) = state.update(action) else {
            panic!("accepted other run read")
        };
        assert!(
            matches!(request, Request::ShowFiring { id } if id == other.firing.id)
                || matches!(request, Request::ShowRun { run } if run == other.run.as_ref().unwrap().id)
        );
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::Detail(Box::new(other.clone())))),
        });
        assert_eq!(state.run.as_ref().unwrap().firing.id, other.firing.id);
        assert!(state.notice.is_none());
        assert!(
            !Outline::of(&state, 360.0, 700.0)
                .texts
                .iter()
                .any(|(text, _)| text == message)
        );
    }
    for action in [Action::CloseRun, Action::AllHistory] {
        let mut state = canceled(&owner, &first);
        state.update(action);
        assert!(state.run.is_none());
        assert!(state.notice.is_none());
    }
}

/// A notice or link leaves an edit alone, and has what is being read make way.
#[test]
fn opening_an_automation_keeps_an_edit_and_overtakes_a_read() {
    let owner = automation();
    let mut draft = State {
        selected: Some(owner.clone()),
        ..Default::default()
    };
    draft.update(Action::Edit);
    draft.update(Action::Field(Field::Name, "Keep this draft".into()));
    assert!(!draft.can_open_run());
    assert_eq!(draft.draft.as_ref().unwrap().name, "Keep this draft");
    let mut selecting = State::default();
    assert!(selecting.update(Action::Select(owner.id)).is_some());
    assert!(selecting.pending.is_some());
    assert!(selecting.can_open_run());
    selecting.make_way();
    assert!(selecting.pending.is_none());
}

type Ui<'a> = cosmic::iced::runtime::UserInterface<'a, Action, cosmic::Theme, cosmic::Renderer>;

/// Draws `state`, keeping what `cache` remembers of a press under way.
fn frame<'a>(
    state: &'a State,
    cache: cosmic::iced::runtime::user_interface::Cache,
    renderer: &mut cosmic::Renderer,
) -> Ui<'a> {
    drawn(state.view(), cache, renderer)
}

/// Draws `view`, keeping what `cache` remembers of a press under way.
fn drawn<'a>(
    view: Element<'a, Action>,
    cache: cosmic::iced::runtime::user_interface::Cache,
    renderer: &mut cosmic::Renderer,
) -> Ui<'a> {
    use cosmic::iced::{Size, mouse, runtime::UserInterface};
    let mut ui = UserInterface::build(view, Size::new(900.0, 700.0), cache, renderer);
    ui.draw(
        renderer,
        &cosmic::theme::active(),
        &cosmic::iced::advanced::renderer::Style::default(),
        mouse::Cursor::Unavailable,
    );
    ui
}

/// Where the control labelled `label` is drawn.
fn bounds(ui: &Ui<'_>, label: &str) -> cosmic::iced::Rectangle {
    bounds_among(ui, label, |_| true)
}

/// Where the button labelled `label` is drawn, whatever text reads the same.
fn button_bounds(ui: &Ui<'_>, label: &str) -> cosmic::iced::Rectangle {
    bounds_among(ui, label, |role| {
        role == iced_accessibility::accesskit::Role::Button
    })
}

fn bounds_among(
    ui: &Ui<'_>,
    label: &str,
    wanted: impl Fn(iced_accessibility::accesskit::Role) -> bool,
) -> cosmic::iced::Rectangle {
    use cosmic::iced::{Point, Rectangle, Size, mouse};
    let nodes = ui.a11y_nodes(mouse::Cursor::Unavailable);
    let rect = nodes
        .root()
        .iter()
        .chain(nodes.children())
        .find(|node| node.node().label() == Some(label) && wanted(node.node().role()))
        .unwrap_or_else(|| panic!("mounted control {label}"))
        .node()
        .bounds()
        .unwrap();
    assert!(rect.x1 > rect.x0 && rect.y1 > rect.y0);
    Rectangle::new(
        Point::new(rect.x0 as f32, rect.y0 as f32),
        Size::new((rect.x1 - rect.x0) as f32, (rect.y1 - rect.y0) as f32),
    )
}

/// An active run of its own automation, alike but for the two identities.
fn active_run() -> RunDetail {
    let mut detail = run_of(&automation());
    detail.firing.id = Uuid::new_v4();
    detail.firing.automation = Uuid::new_v4();
    detail.firing.state = crate::automations::FiringState::Running;
    detail
}

fn cancel_action(run: &RunDetail) -> Action {
    Action::CancelRun {
        automation: run.firing.automation,
        firing: run.firing.id,
    }
}

/// Opens `run` in place of whatever run is shown.
fn show_run(state: &mut State, run: &RunDetail) {
    let Some(Effect::Request {
        sequence,
        request: Request::ShowFiring { id },
    }) = state.update(Action::Run(run.firing.id))
    else {
        panic!("open the run")
    };
    assert_eq!(id, run.firing.id);
    state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Ok(Response::Detail(Box::new(run.clone())))),
    });
    assert_eq!(state.run.as_ref().unwrap().firing.id, run.firing.id);
}

#[test]
fn a_late_cancel_does_not_reach_the_run_that_replaced_its_own() {
    let (first, second) = (active_run(), active_run());
    let mut state = State::default();
    show_run(&mut state, &first);
    show_run(&mut state, &second);
    state.error = Some("The last command failed".into());
    state.error_is_command = true;
    let mixed = Action::CancelRun {
        automation: first.firing.automation,
        firing: second.firing.id,
    };
    for stale in [cancel_action(&first), mixed] {
        assert!(state.update(stale).is_none());
        assert!(state.pending.is_none());
        assert_eq!(state.error.as_deref(), Some("The last command failed"));
    }
    let Some(Effect::Request {
        request: Request::Cancel { id, firing },
        ..
    }) = state.update(cancel_action(&second))
    else {
        panic!("the run shown can be cancelled")
    };
    assert_eq!((id, firing), (second.firing.automation, second.firing.id));
}

#[test]
fn a_late_pause_does_not_reach_the_automation_that_replaced_its_own() {
    let mut first = automation();
    first.id = Uuid::new_v4();
    let mut second = automation();
    second.id = Uuid::new_v4();
    let mut state = State {
        selected: Some(second.clone()),
        ..Default::default()
    };
    assert!(state.update(Action::Pause(first.id)).is_none());
    assert!(state.pending.is_none());
    let Some(Effect::Request {
        request: Request::SetEnabled { id, enabled, .. },
        ..
    }) = state.update(Action::Pause(second.id))
    else {
        panic!("the automation shown can be paused")
    };
    assert_eq!((id, enabled), (second.id, false));
}

/// What a first press does may leave the button where it was, or relabel it.
#[test]
fn a_double_click_on_the_page_runs_or_enables_once() {
    use cosmic::iced::runtime::user_interface::Cache;
    use cosmic::iced::{Event, Point, mouse};

    let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let mut cache = Cache::new();
    let mut click = |state: &State, at: Point| {
        let view = crate::interaction::window_input(state.view(), true);
        let mut ui = drawn(view, std::mem::take(&mut cache), &mut renderer);
        let mut messages = Vec::new();
        let _ = ui.update(
            &[
                Event::Mouse(mouse::Event::CursorMoved { position: at }),
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            ],
            mouse::Cursor::Available(at),
            &mut renderer,
            &mut cosmic::iced::advanced::clipboard::Null,
            &mut messages,
        );
        cache = ui.into_cache();
        messages
    };
    let mut measure = crate::ui_controls::accessibility_probe::headless_renderer();

    crate::interaction::outwait_double_click();
    for action in [BotAction::Run, BotAction::Enable] {
        crate::interaction::outwait_double_click();
        let owner = automation();
        let mut state = State {
            rows: vec![owner.summary(None)].into(),
            selected: Some(owner.clone()),
            list_status: ListStatus::Loaded,
            history_status: HistoryStatus::Loaded,
            ..State::default()
        };
        let ui = frame(&state, Cache::new(), &mut measure);
        let at = if action == BotAction::Run {
            button_bounds(&ui, "Run now")
        } else {
            bounds_among(&ui, &owner.definition.name, |role| {
                role == iced_accessibility::accesskit::Role::Switch
            })
        }
        .center();
        drop(ui);
        let mut messages = click(&state, at);
        assert_eq!(messages.len(), 1, "{messages:?}");
        assert!(
            sent(state.update(messages.remove(0))).is_some(),
            "{action:?}"
        );
        // The daemon has answered before the second press.
        state.pending = None;
        if action == BotAction::Enable {
            state.selected.as_mut().unwrap().enabled = true;
        }
        assert!(click(&state, at).is_empty(), "{action:?} is pressed once");
        crate::interaction::outwait_double_click();
        assert_eq!(click(&state, at).len(), 1, "a press of its own counts");
    }
}

#[test]
fn a_press_held_on_cancel_run_does_not_cancel_the_run_that_replaces_it() {
    use cosmic::iced::runtime::user_interface::Cache;
    use cosmic::iced::{Event, Rectangle, Size, mouse};
    for replace in [false, true] {
        let first = active_run();
        let shown = if replace { active_run() } else { first.clone() };
        let mut state = State::default();
        show_run(&mut state, &first);
        let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let mut ui = frame(&state, Cache::new(), &mut renderer);
        let point = bounds(&ui, "Cancel run").center();
        assert!(Rectangle::with_size(Size::new(900.0, 700.0)).contains(point));
        let mut messages = Vec::new();
        let _ = ui.update(
            &[
                Event::Mouse(mouse::Event::CursorMoved { position: point }),
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            ],
            mouse::Cursor::Available(point),
            &mut renderer,
            &mut cosmic::iced::advanced::clipboard::Null,
            &mut messages,
        );
        assert!(messages.is_empty(), "press is not an activation");
        let cache = ui.into_cache();

        // No frame is drawn between the two runs, so no disabled button
        // ends the press.
        show_run(&mut state, &shown);
        let mut ui = frame(&state, cache, &mut renderer);
        assert!(
            bounds(&ui, "Cancel run").contains(point),
            "release is over the button"
        );
        let _ = ui.update(
            &[Event::Mouse(mouse::Event::ButtonReleased(
                mouse::Button::Left,
            ))],
            mouse::Cursor::Available(point),
            &mut renderer,
            &mut cosmic::iced::advanced::clipboard::Null,
            &mut messages,
        );
        if replace {
            assert!(
                messages.is_empty(),
                "a press on one run cannot cancel another: {messages:?}"
            );
            let _ = ui.update(
                &[
                    Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                    Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                ],
                mouse::Cursor::Available(point),
                &mut renderer,
                &mut cosmic::iced::advanced::clipboard::Null,
                &mut messages,
            );
        }
        assert!(
            matches!(
                messages.as_slice(),
                [Action::CancelRun { automation, firing }]
                    if (*automation, *firing) == (shown.firing.automation, shown.firing.id)
            ),
            "a press begun on the run shown cancels it: {messages:?}"
        );
    }
}

#[test]
fn retained_history_press_cannot_open_a_replacement_after_explicit_refresh() {
    use cosmic::iced::runtime::user_interface::Cache;
    use cosmic::iced::{Event, Rectangle, Size, mouse};
    fn row_label(firing: &Firing) -> String {
        format!(
            "{} · {} · Started by hand · {}",
            firing.name,
            ago(&Calendar::now(), firing.created_ms),
            firing_state_label(firing, &Calendar::now()),
        )
    }

    for replace in [false, true] {
        let a = history_firing(60_000, crate::automations::FiringState::Succeeded);
        let mut b = a.clone();
        b.id = Uuid::new_v4();
        b.name = "Other review".into();
        assert_ne!(a.id, b.id);
        let refreshed = if replace { b } else { a.clone() };
        let mut state = State::default();
        let Some(Effect::Request {
            sequence,
            request: Request::History { id: None, .. },
        }) = state.update(Action::AllHistory)
        else {
            panic!("open the actual Run history view")
        };
        assert!(
            state
                .update(Action::Received {
                    sequence,
                    result: std::sync::Arc::new(Ok(Response::History(history_page(
                        vec![a.clone()],
                        false,
                    )))),
                })
                .is_none()
        );
        let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let mut ui = frame(&state, Cache::new(), &mut renderer);
        let point = bounds(&ui, &row_label(&a)).center();
        assert!(Rectangle::with_size(Size::new(900.0, 700.0)).contains(point));
        let mut messages = Vec::new();
        let _ = ui.update(
            &[
                Event::Mouse(mouse::Event::CursorMoved { position: point }),
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            ],
            mouse::Cursor::Available(point),
            &mut renderer,
            &mut cosmic::iced::advanced::clipboard::Null,
            &mut messages,
        );
        assert!(messages.is_empty(), "press is not an activation");
        let cache = ui.into_cache();

        // A real foreground Refresh retains the loaded page while its
        // request is pending, but disables its actual row controls.
        let Some(Effect::Request {
            sequence,
            request:
                Request::History {
                    id: None,
                    before: None,
                    ..
                },
        }) = state.update(Action::Refresh)
        else {
            panic!("explicit history refresh")
        };
        assert!(buttons(&state, 900.0).contains(&(row_label(&a), false)));
        let ui = frame(&state, cache, &mut renderer);
        let cache = ui.into_cache();
        assert!(
            state
                .update(Action::Received {
                    sequence,
                    result: std::sync::Arc::new(Ok(Response::History(history_page(
                        vec![refreshed.clone()],
                        false,
                    )))),
                })
                .is_none()
        );
        assert_eq!(state.history.len(), 1);
        assert_eq!(state.history[0].id, refreshed.id);
        assert!(state.pending.is_none());
        assert!(state.run.is_none());
        let mut ui = frame(&state, cache, &mut renderer);
        let current_bounds = bounds(&ui, &row_label(&refreshed));
        assert!(
            current_bounds.contains(point),
            "release is over the new row"
        );
        let _ = ui.update(
            &[Event::Mouse(mouse::Event::ButtonReleased(
                mouse::Button::Left,
            ))],
            mouse::Cursor::Available(point),
            &mut renderer,
            &mut cosmic::iced::advanced::clipboard::Null,
            &mut messages,
        );
        if replace {
            assert!(
                messages.is_empty(),
                "a press on A cannot become the replacement B's read: {messages:?}",
            );
            let point = current_bounds.center();
            let _ = ui.update(
                &[
                    Event::Mouse(mouse::Event::CursorMoved { position: point }),
                    Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                    Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                ],
                mouse::Cursor::Available(point),
                &mut renderer,
                &mut cosmic::iced::advanced::clipboard::Null,
                &mut messages,
            );
        }
        assert!(
            matches!(messages.as_slice(), [Action::Run(id)] if *id == refreshed.id),
            "unchanged A's held press and replacement B's fresh press remain usable: {messages:?}",
        );
        let _ = ui.into_cache();
        let Some(Effect::Request {
            request: Request::ShowFiring { id },
            ..
        }) = state.update(messages.remove(0))
        else {
            panic!("only the exact row's read-only Details request")
        };
        assert_eq!(id, refreshed.id);
    }
}

/// Answers the look at its folder that comes before an edit to one that is
/// on: it is the folder it was.
fn past_folder_check(state: &mut State, effect: Option<Effect>) -> Option<Effect> {
    match effect {
        Some(Effect::Request {
            sequence,
            request: Request::SetEnabled {
                confirmed: false, ..
            },
        }) => state.update(Action::Received {
            sequence,
            result: Arc::new(Err(crate::automations::CONFIRM_ENABLING.into())),
        }),
        effect => effect,
    }
}

/// Sends the open edit, and answers it and the read that follows a refusal.
fn refuse_save(
    state: &mut State,
    refusal: &str,
    now: Result<Automation, String>,
) -> Option<Effect> {
    let save = state.update(Action::Save);
    let Some(Effect::Request {
        sequence,
        request: Request::Edit { .. },
    }) = past_folder_check(state, save)
    else {
        panic!("the edit should save: {:?}", state.error);
    };
    let Some(Effect::Request {
        sequence,
        request: Request::Show { .. },
    }) = state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Err(refusal.into())),
    })
    else {
        panic!("a refused edit reads the automation again");
    };
    assert!(!state.can_discard_draft(), "it may still be saved");
    let next = state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(now.map(|now| Response::Automation(now.into()))),
    });
    past_folder_check(state, next)
}

/// An edit written while the automation was paused, enabled or run by itself
/// is saved all the same.
#[test]
fn an_edit_is_saved_over_an_automation_only_paused_or_enabled_since() {
    let (mut state, mut now) = editing(None, None);
    state.update(Action::Field(Field::Name, "Renamed".into()));
    now.revision += 3;
    now.enabled = !now.enabled;
    let Some(Effect::Request {
        request:
            Request::Edit {
                revision,
                definition,
                ..
            },
        ..
    }) = refuse_save(&mut state, "Automation changed; reload it", Ok(now.clone()))
    else {
        panic!("it is saved again: {:?}", state.error);
    };
    assert_eq!(revision, now.revision);
    assert_eq!(definition.name, "Renamed");
}

/// Another person's or window's edit is replaced only by a second save, and
/// what was written here is kept for it.
#[test]
fn an_edit_replaces_one_made_elsewhere_only_when_saved_again() {
    let (mut state, mut now) = editing(None, None);
    state.update(Action::Field(Field::Name, "Renamed".into()));
    now.revision += 1;
    now.definition.prompt.push_str(" And say so.");
    assert!(refuse_save(&mut state, "Automation changed; reload it", Ok(now.clone())).is_none());
    // It is still said once something else is changed.
    state.update(Action::Field(Field::Name, "Renamed again".into()));
    assert!(
        Outline::of(&state, 900.0, 2400.0)
            .texts
            .iter()
            .any(|(text, _)| text.contains("changed elsewhere"))
    );
    assert_eq!(state.draft.as_ref().unwrap().name, "Renamed again");
    assert!(matches!(
        state.update(Action::Save),
        Some(Effect::Request { request: Request::Edit { revision, .. }, .. })
            if revision == now.revision
    ));
}

/// Opens the form of `now` with what the window had saved of the edit in it.
fn reopen_edit(state: &mut State, now: &Automation, left: serde_json::Value) {
    state.draft = None;
    state.restore_unsent(serde_json::from_value(left).unwrap());
    state.selected = Some(now.clone());
    state.update(Action::Edit);
    assert_eq!(state.draft.as_ref().unwrap().name, "Renamed");
}

/// An edit that came back with its window is told of another made meanwhile,
/// and saved at once over an automation only paused or enabled since.
#[test]
fn an_edit_that_came_back_tells_another_edit_from_a_pause() {
    for edited in [false, true] {
        let (mut state, mut now) = editing(None, None);
        state.update(Action::Field(Field::Name, "Renamed".into()));
        now.revision += 3;
        now.enabled = !now.enabled;
        if edited {
            now.definition.prompt.push_str(" And say so.");
        }
        let left = serde_json::to_value(state.unsent()).unwrap();
        reopen_edit(&mut state, &now, left);
        let again = refuse_save(&mut state, "Automation changed; reload it", Ok(now.clone()));
        assert_eq!(state.draft.as_ref().unwrap().replaces, edited);
        let again = if edited {
            assert!(again.is_none(), "it is not replaced unasked");
            let again = state.update(Action::Save);
            past_folder_check(&mut state, again)
        } else {
            again
        };
        assert!(matches!(
            again,
            Some(Effect::Request { request: Request::Edit { revision, definition, .. }, .. })
                if revision == now.revision && definition.name == "Renamed"
        ));
    }
}

/// What saving it replaces is still said once its window has closed and opened
/// again.
#[test]
fn an_edit_that_came_back_still_says_that_it_replaces_another() {
    let (mut state, mut now) = editing(None, None);
    state.update(Action::Field(Field::Name, "Renamed".into()));
    now.revision += 1;
    now.definition.prompt.push_str(" And say so.");
    assert!(refuse_save(&mut state, "Automation changed; reload it", Ok(now.clone())).is_none());
    now.revision += 1;
    now.enabled = !now.enabled;
    let left = serde_json::to_value(state.unsent()).unwrap();
    reopen_edit(&mut state, &now, left);
    assert!(
        Outline::of(&state, 900.0, 2400.0)
            .texts
            .iter()
            .any(|(text, _)| text.contains("changed elsewhere"))
    );
}

/// Without the definition it began from, as one kept by an older cagents, or
/// with one this can't read, an edit still comes back, and asks before it
/// replaces a later revision.
#[test]
fn an_edit_kept_without_what_it_began_from_asks_before_it_replaces() {
    for unreadable in [None, Some(serde_json::json!({ "started_by": "later" }))] {
        let (mut state, mut now) = editing(None, None);
        state.update(Action::Field(Field::Name, "Renamed".into()));
        now.revision += 1;
        let mut left = serde_json::to_value(state.unsent()).unwrap();
        let record = left[0].as_object_mut().unwrap();
        assert!(record.remove("saved").is_some());
        assert!(record.remove("replaces").is_some());
        if let Some(unreadable) = unreadable {
            record.insert("saved".into(), unreadable);
        }
        reopen_edit(&mut state, &now, left);
        assert_eq!(state.draft.as_ref().unwrap().saved, None);
        assert!(refuse_save(&mut state, "Automation changed; reload it", Ok(now)).is_none());
        assert!(state.draft.as_ref().unwrap().replaces);
    }
}

/// A refusal the automation's state doesn't explain is shown as it came, also
/// when the automation can't be read.
#[test]
fn a_refused_edit_says_why() {
    let (_, now) = editing(None, None);
    for read in [Ok(now), Err("Connection lost".to_owned())] {
        let (mut state, _) = editing(None, None);
        state.update(Action::Field(Field::Name, "Renamed".into()));
        let read = read.map(|mut now: Automation| {
            now.id = state.draft.as_ref().unwrap().base.unwrap().0;
            now
        });
        assert!(refuse_save(&mut state, "The account is signed out", read).is_none());
        assert_eq!(state.error.as_deref(), Some("The account is signed out"));
        assert!(state.can_discard_draft());
    }
}

/// What the daemon will refuse while a run is held is said before the edit is
/// written.
#[test]
fn an_edit_during_a_run_says_what_can_be_changed() {
    let (mut state, _) = editing(None, None);
    assert!(state.edit_limit().is_none());
    state.selected.as_mut().unwrap().active_firing = Some(Uuid::new_v4());
    let limit = state.edit_limit().unwrap();
    assert!(
        Outline::of(&state, 900.0, 2400.0)
            .texts
            .iter()
            .any(|(text, _)| text == limit)
    );
}

/// A save whose reply was lost is found saved, not taken for someone else's
/// edit; also when the automation could be read only after another try.
#[test]
fn a_save_whose_reply_was_lost_is_found_saved() {
    for read_failed_first in [false, true] {
        let (mut state, existing) = editing(None, None);
        let mut now = existing.clone();
        state.update(Action::Field(Field::Name, "Renamed".into()));
        now.revision += 1;
        now.definition = state
            .draft
            .as_ref()
            .unwrap()
            .definition(&models(), &[])
            .unwrap();
        now.definition.settle_account(Some(&existing.definition));
        // The form leaves it out, and the daemon keeps what it had.
        assert_eq!(now.definition.visibility, None);
        now.definition.visibility = existing.definition.visibility;
        if read_failed_first {
            let lost = Err("Connection lost".to_owned());
            assert!(refuse_save(&mut state, "Connection lost", lost).is_none());
            assert!(state.draft.is_some());
        }
        refuse_save(&mut state, "Connection lost", Ok(now.clone()));
        assert!(state.draft.is_none(), "it was saved");
        assert!(state.error.is_none());
        assert!(state.notice.as_deref().unwrap().starts_with("Saved."));
        assert_eq!(state.selected.as_ref().unwrap().revision, now.revision);
    }
}

/// What is written after a save whose reply was lost is saved over it.
#[test]
fn an_edit_is_saved_over_its_own_save_whose_reply_was_lost() {
    let (mut state, mut now) = editing(None, None);
    state.update(Action::Field(Field::Name, "Renamed".into()));
    now.revision += 1;
    let kept = now.definition.visibility;
    now.definition = state
        .draft
        .as_ref()
        .unwrap()
        .definition(&models(), &[])
        .unwrap();
    now.definition.visibility = kept;
    let lost = Err("Connection lost".to_owned());
    assert!(refuse_save(&mut state, "Connection lost", lost).is_none());
    state.update(Action::Field(Field::Name, "Renamed again".into()));
    assert!(matches!(
        refuse_save(&mut state, "Automation changed; reload it", Ok(now.clone())),
        Some(Effect::Request { request: Request::Edit { revision, definition, .. }, .. })
            if revision == now.revision && definition.name == "Renamed again"
    ));
}

/// Answers the read that follows a failed save of a new automation: there is
/// none.
fn not_made(state: &mut State) {
    let Some((sequence, Pending::Resave)) = state.pending else {
        panic!("a failed save reads whether it was made");
    };
    state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(refusal(crate::automations::NOT_FOUND)),
    });
}

/// A new automation ready to be saved.
fn writing_new() -> State {
    let (mut state, _) = editing(None, None);
    state.update(Action::CancelEdit);
    state.selected = None;
    state.update(Action::New);
    state.update(Action::Agent(1));
    state.update(Action::Field(Field::Name, "Daily review".into()));
    state.update(Action::Field(Field::Timezone, "UTC".into()));
    state.update(Action::Prompt(text_editor::Action::Edit(
        text_editor::Edit::Insert('x'),
    )));
    state
}

/// Saves the open new automation, whose reply is lost, and returns it as the
/// daemon made it with the read that follows.
fn lose_the_reply_to_a_new_one(state: &mut State) -> (Automation, u64) {
    let Some(Effect::Request {
        sequence,
        request: Request::Create {
            id: Some(id),
            definition,
        },
    }) = state.update(Action::Save)
    else {
        panic!("a new automation should save: {:?}", state.error);
    };
    let Some(Effect::Request {
        sequence,
        request: Request::Show { id: read },
    }) = state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Err("Connection lost".into())),
    })
    else {
        panic!("it is read whether it was made");
    };
    assert_eq!(read, id);
    let mut made = automation();
    made.id = id;
    made.revision = 1;
    made.definition = definition;
    made.definition.settle_account(None);
    (made, sequence)
}

/// Saving a new automation again, after its reply was lost, sends the ID it
/// was first sent under, and never makes a second.
#[test]
fn a_new_automation_whose_reply_was_lost_is_made_once() {
    // The daemon can be read again at once.
    let mut state = writing_new();
    let (made, sequence) = lose_the_reply_to_a_new_one(&mut state);
    state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Ok(Response::Automation(made.clone().into()))),
    });
    assert!(state.draft.is_none(), "it was saved");
    assert!(state.error.is_none());
    assert_eq!(state.selected.as_ref().unwrap().id, made.id);

    // It can't, and the person saves again.
    let mut state = writing_new();
    let (first, _) = lose_the_reply_to_a_new_one(&mut state);
    not_made(&mut state);
    assert_eq!(state.error.as_deref(), Some("Connection lost"));
    let (second, sequence) = lose_the_reply_to_a_new_one(&mut state);
    assert_eq!(second.id, first.id);

    // What was written since then is saved over the one already made.
    state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Err("Connection lost".into())),
    });
    state.update(Action::Field(Field::Name, "Nightly review".into()));
    let (_, sequence) = lose_the_reply_to_a_new_one(&mut state);
    assert!(matches!(
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::Automation(first.clone().into()))),
        }),
        Some(Effect::Request { request: Request::Edit { id, revision: 1, definition }, .. })
            if id == first.id && definition.name == "Nightly review"
    ));
}

/// A new automation is only said not to be saved when it was looked for and
/// isn't there.
#[test]
fn a_new_automation_that_may_have_been_saved_says_so() {
    let mut state = writing_new();
    lose_the_reply_to_a_new_one(&mut state);
    assert_eq!(answer(&mut state, refusal("Still starting")), None);
    let error = state.error.as_deref().unwrap();
    assert_eq!(error, format!("{SAVE_UNKNOWN}\nConnection lost"));
    assert_eq!(state.draft.as_ref().unwrap().name, "Daily review");

    lose_the_reply_to_a_new_one(&mut state);
    not_made(&mut state);
    assert_eq!(state.error.as_deref(), Some("Connection lost"));

    // The daemon itself says that it was.
    let otherwise = refusal(crate::automations::SAVED_OTHERWISE);
    state.update(Action::Save);
    assert!(matches!(
        answer(&mut state, otherwise.clone()),
        Some(Request::Show { .. })
    ));
    assert_eq!(answer(&mut state, refusal("Still starting")), None);
    assert_eq!(state.error, otherwise.err());
}

/// One that was saved, then removed from elsewhere before that was known, is
/// made anew only when the person saves again after reading so.
#[test]
fn a_new_automation_removed_since_its_save_can_be_saved_as_another() {
    let mut state = writing_new();
    let (first, _) = lose_the_reply_to_a_new_one(&mut state);
    assert_eq!(answer(&mut state, refusal("Still starting")), None);

    state.update(Action::Save);
    let removed = crate::automations::REMOVED_SINCE;
    assert!(matches!(
        answer(&mut state, refusal(removed)),
        Some(Request::Show { id }) if id == first.id
    ));
    assert_eq!(
        answer(&mut state, refusal(crate::automations::NOT_FOUND)),
        None
    );
    assert!(state.pending.is_none(), "nothing is made unasked");
    assert!(state.error.as_deref().unwrap().contains(removed));

    let (second, _) = lose_the_reply_to_a_new_one(&mut state);
    assert_ne!(second.id, first.id);
    assert_eq!(second.definition, first.definition);
}

/// An automation opened from elsewhere in the window during a save opens once
/// that is done; a save that fails keeps what was written, and says why.
#[test]
fn an_automation_chosen_during_a_save_opens_after_it() {
    let other = Uuid::new_v4();
    let (mut state, mut saved) = editing(None, None);
    state.update(Action::Field(Field::Name, "Renamed".into()));
    let Some(Effect::Request {
        sequence,
        request: Request::Edit { definition, .. },
    }) = state.update(Action::Save)
    else {
        panic!("the edit should save: {:?}", state.error);
    };
    assert!(state.update(Action::Select(other)).is_none());
    assert_eq!(state.draft.as_ref().unwrap().name, "Renamed");
    saved.revision += 1;
    saved.definition = definition;
    assert!(matches!(
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::Automation(saved.into()))),
        }),
        Some(Effect::Request { request: Request::Show { id }, .. }) if id == other
    ));

    let mut state = writing_new();
    let (made, sequence) = lose_the_reply_to_a_new_one(&mut state);
    assert!(state.update(Action::Select(other)).is_none());
    state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Err("Connection lost".into())),
    });
    assert_eq!(state.draft.as_ref().unwrap().name, "Daily review");
    assert!(state.error.is_some());
    // Saved later, it is the one shown.
    let (_, sequence) = lose_the_reply_to_a_new_one(&mut state);
    state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Ok(Response::Automation(made.clone().into()))),
    });
    assert_eq!(state.selected.as_ref().unwrap().id, made.id);
}

/// So does one opened while the open automation is changed in another way.
#[test]
fn an_automation_chosen_during_a_command_opens_after_it() {
    let other = Uuid::new_v4();
    let opens = |next| matches!(next, Some(Request::Show { id }) if id == other);
    let pausing = || {
        let mut state = State {
            selected: Some(automation()),
            ..State::default()
        };
        let id = state.selected.as_ref().unwrap().id;
        assert!(state.update(Action::Pause(id)).is_some());
        assert!(state.update(Action::Select(other)).is_none());
        (state, id)
    };
    let (mut state, _) = pausing();
    let off = saved(&state, false);
    assert!(opens(answer(
        &mut state,
        Ok(Response::Automation(off.into()))
    )));

    let (mut state, id) = pausing();
    assert_eq!(answer(&mut state, refusal("Its run is starting")), None);
    assert!(state.error.is_some());
    assert_eq!(state.selected.as_ref().unwrap().id, id);

    // The one shown was asked for last, and is still shown.
    let (mut state, id) = pausing();
    assert!(state.update(Action::Select(id)).is_none());
    let off = saved(&state, false);
    let next = answer(&mut state, Ok(Response::Automation(off.into())));
    assert!(matches!(next, Some(Request::History { id: Some(read), .. }) if read == id));

    // Behind a new draft, the one it was started from isn't shown.
    let mut state = writing_new();
    let behind = automation();
    let id = behind.id;
    state.selected = Some(behind);
    let (made, _) = lose_the_reply_to_a_new_one(&mut state);
    assert!(state.update(Action::Select(id)).is_none());
    let next = answer(&mut state, Ok(Response::Automation(made.into())));
    assert!(matches!(next, Some(Request::Show { id: read }) if read == id));

    // Confirming a folder takes several requests, and is done after the last.
    let doubt = StartProblem::FolderUnconfirmed;
    let mut state = paused_by_folder(doubt);
    use_folder(&mut state).unwrap();
    assert!(state.update(Action::Select(other)).is_none());
    answer(&mut state, refusal(doubt.why_paused())).unwrap();
    let off = saved(&state, false);
    let next = answer(&mut state, Ok(Response::Automation(off.into())));
    assert!(matches!(next, Some(Request::SetEnabled { .. })));
    let on = saved(&state, true);
    assert!(opens(answer(
        &mut state,
        Ok(Response::Automation(on.into()))
    )));

    // Reading a run to open its chat changes nothing, so it isn't waited for.
    let mut state = State {
        pending: Some((1, Pending::OpenRun)),
        ..State::default()
    };
    assert!(opens(sent(state.update(Action::Select(other)))));
}

/// An automation read behind the saved commands is seen once they are left.
#[test]
fn an_automation_read_behind_the_commands_opens_when_they_are_left() {
    let row = automation();
    let id = row.id;
    let mut state = State {
        rows: vec![row.summary(None)].into(),
        ..State::default()
    };
    let Some(Effect::Request { sequence, .. }) = state.update(Action::Select(row.id)) else {
        panic!("the automation is read");
    };
    state.show_commands();
    state.update(Action::Received {
        sequence,
        result: std::sync::Arc::new(Ok(Response::Automation(row.into()))),
    });
    assert_eq!(state.take_opened(), None);
    state.leave_commands();
    assert_eq!(state.take_opened(), Some(id));
}

/// Choosing the account it already uses keeps its runs on that account, so an
/// automation without that choice doesn't have the edit in it.
#[test]
fn a_refused_choice_of_the_same_account_is_sent_again() {
    let (mut state, mut now) = editing(None, None);
    assert!(!now.definition.account_chosen);
    state.draft.as_mut().unwrap().account_chosen = true;
    now.revision += 1;
    now.enabled = !now.enabled;
    assert!(matches!(
        refuse_save(&mut state, "Automation changed; reload it", Ok(now)),
        Some(Effect::Request { request: Request::Edit { definition, .. }, .. })
            if definition.account_chosen
    ));
}

/// What a run said is a line under its row, and is read as the Markdown it
/// is once the run is opened.
#[test]
fn a_finished_run_says_what_came_of_it() {
    use crate::automations::FiringState;
    let mut finished = history_firing(300, FiringState::Succeeded);
    finished.said = Some("Labelled 4 issues and closed 1 duplicate.".into());
    finished.diagnostic = Some("Waited for an agent slot before starting.".into());
    let mut failed = history_firing(200, FiringState::Failed);
    failed.said = Some("Looking at the first issue.".into());
    failed.diagnostic = Some("Claude Code exited\nwith status 1".into());
    let mut running = history_firing(100, FiringState::Running);
    running.diagnostic = Some("Waited for an agent slot before starting.".into());
    let mut cut_short = finished.clone();
    cut_short.id = Uuid::new_v4();
    cut_short.diagnostic = Some(format!("{}npm test", crate::automations::STOPPED_WITH_IT));
    let mut at_work = finished.clone();
    at_work.id = Uuid::new_v4();
    at_work.release_pending = true;
    at_work.diagnostic = Some(crate::automations::SUBAGENTS_AT_WORK.into());
    // Let go of by a release that doesn't know the sentence.
    let mut let_go = at_work.clone();
    let_go.id = Uuid::new_v4();
    let_go.release_pending = false;
    let mut state = State {
        section: Section::RunHistory,
        history: vec![finished, failed, running, cut_short, at_work, let_go].into(),
        history_status: HistoryStatus::Loaded,
        ..Default::default()
    };
    let outcomes: Vec<_> = state
        .run_rows(&Calendar::now())
        .iter()
        .map(|row| row.outcome.clone())
        .collect();
    assert_eq!(
        outcomes,
        [
            Some("Labelled 4 issues and closed 1 duplicate.".to_owned()),
            Some("Claude Code exited with status 1".to_owned()),
            None,
            Some(
                "What its agent had left running in the background stopped with it: npm test"
                    .to_owned()
            ),
            Some(crate::automations::SUBAGENTS_AT_WORK.to_owned()),
            Some("Labelled 4 issues and closed 1 duplicate.".to_owned()),
        ]
    );
    let named = buttons(&state, 900.0);
    assert!(
        named
            .iter()
            .any(|(name, _)| name.ends_with("Finished. Labelled 4 issues and closed 1 duplicate.")),
        "{named:?}"
    );

    let mut detail = diagnostic_run(None, None);
    detail.run.as_mut().unwrap().result.text =
        "# Triage\n\nLabelled **4** issues, see [the board](https://example.com/board).".into();
    state.sequence = 7;
    state.pending = Some((7, Pending::ViewRun(AskedRun::Listed(detail.firing.id))));
    state.update(Action::Received {
        sequence: 7,
        result: std::sync::Arc::new(Ok(Response::Detail(Box::new(detail)))),
    });
    let outline = Outline::of(&state, 900.0, 700.0);
    assert!(
        !outline
            .texts
            .iter()
            .any(|(text, _)| text.contains("**") || text.contains("](")),
        "its marks are not shown: {:?}",
        outline.texts
    );
}

/// What asked for a run or saved an automation goes once it is out of date.
#[test]
fn a_notice_goes_once_what_it_says_is_over() {
    use crate::automations::{FiringState, HistoryPage};
    let owner = test_support::automation();
    let mut asked = history_firing(100, FiringState::Accepted);
    asked.automation = owner.id;
    asked.run = Some(crate::model::RunId::new());
    let mut state = State {
        selected: Some(owner),
        ..Default::default()
    };
    let read = |state: &mut State, pending, response| {
        state.sequence += 1;
        state.pending = Some((state.sequence, pending));
        state.update(Action::Received {
            sequence: state.sequence,
            result: std::sync::Arc::new(Ok(response)),
        });
    };
    let page = |firing: &Firing| {
        Response::History(HistoryPage {
            firings: vec![firing.clone()],
            next: None,
        })
    };
    read(
        &mut state,
        Pending::Mutate,
        Response::Firing(asked.clone().into()),
    );
    read(&mut state, Pending::History { append: false }, page(&asked));
    assert_eq!(state.notice.as_deref(), Some("Run requested: Queued"));
    asked.state = FiringState::Running;
    read(&mut state, Pending::History { append: false }, page(&asked));
    assert_eq!(state.notice, None, "its row says how it is doing");

    state.notice = Some("Saved. It’s off until you turn it on.".into());
    state.pending = None;
    assert!(state.update(pressed(&state, BotAction::Enable)).is_some());
    assert_eq!(state.notice, None);
}

/// What an agent may do is chosen by name and saved as its launch spells it.
/// Another agent has permissions of its own, and one saved that isn't offered
/// stays a choice.
#[test]
fn permissions_are_chosen_from_those_the_agent_has() {
    let saved = |state: &State| {
        let draft = state.draft.as_ref().unwrap();
        draft
            .definition(&state.models, &[])
            .unwrap()
            .agent
            .permission_mode
    };
    let (mut state, existing) = editing(None, None);
    assert_eq!(existing.definition.agent.provider, Provider::Codex);
    let choices = state.draft.as_ref().unwrap().permission_choices();
    assert_eq!(
        choices,
        [
            "",
            "on-request/read-only",
            "never/read-only",
            "on-request/workspace-write",
            "never/workspace-write",
            "never/danger-full-access",
        ]
    );
    state.update(Action::Permission(3));
    assert_eq!(saved(&state).as_deref(), Some("on-request/workspace-write"));
    assert!(state.draft.as_ref().unwrap().dirty());
    let outline = Outline::of(&state, 900.0, 1600.0);
    outline.text(
        "Allow changes inside the chat's folder. A run that has to ask waits for your answer, and later runs are skipped until then.",
    );
    state.update(Action::Permission(5));
    Outline::of(&state, 900.0, 1600.0)
        .text("Skip approval checks. A run never stops for approval.");

    state.update(Action::Agent(provider_index(Provider::Claude).unwrap()));
    assert_eq!(
        saved(&state).as_deref(),
        Some("bypassPermissions"),
        "what Claude calls the same permissions"
    );
    // One that answers prompts runs in the mode the person chose for it, as any
    // other does.
    let accept_edits = state
        .draft
        .as_ref()
        .unwrap()
        .permission_choices()
        .iter()
        .position(|mode| mode == "acceptEdits")
        .unwrap();
    state.update(Action::Permission(accept_edits));
    for chosen in [Provider::Claude, Provider::Antigravity] {
        if chosen != Provider::Claude {
            state.update(Action::Agent(provider_index(chosen).unwrap()));
        }
        let before = saved(&state);
        state.update(Action::Trigger(PERMISSION_PROMPT));
        let draft = state.draft.as_ref().unwrap();
        assert_eq!(AUTOMATION_PROVIDERS[draft.provider], chosen);
        assert_eq!(saved(&state), before);
        state.update(Action::Trigger(0));
        assert_eq!(saved(&state), before);
    }

    let (mut state, _) = editing(None, None);
    state.draft = None;
    state
        .selected
        .as_mut()
        .unwrap()
        .definition
        .agent
        .permission_mode = Some("on-failure/workspace-write".into());
    state.update(Action::Edit);
    state.update(Action::Permission(0));
    assert_eq!(saved(&state), None);
    let choices = state.draft.as_ref().unwrap().permission_choices();
    assert_eq!(choices.last().unwrap(), "on-failure/workspace-write");
    state.update(Action::Permission(choices.len() - 1));
    assert_eq!(saved(&state).as_deref(), Some("on-failure/workspace-write"));
    assert!(!state.draft.as_ref().unwrap().dirty());
}

/// Two projects, the first with two checkouts.
fn atlas_and_notes() -> Vec<TargetChoice> {
    [
        ("atlas", "Main checkout", "/atlas"),
        ("atlas", "feat/export", "/worktrees/export"),
        ("notes", "Main checkout", "/notes"),
    ]
    .map(|(project, label, directory)| TargetChoice {
        project: project.into(),
        label: label.into(),
        main: label == "Main checkout",
        target: Target {
            repository: format!("/{project}").into(),
            directory: directory.into(),
            placement: None,
        },
        defaults: BTreeMap::new(),
        own: BTreeSet::new(),
        may_leave: Arc::default(),
    })
    .into()
}

/// A saved automation started by `when`, in `target` or a folder of its own.
pub(super) fn placed(when: When, target: Option<Target>) -> Automation {
    let mut saved = automation();
    saved.enabled = true;
    let definition = &mut saved.definition;
    definition.bot.project_agnostic = target.is_none();
    definition.agent.target = target.unwrap_or_else(|| Target {
        repository: "/data/bots/own".into(),
        directory: "/data/bots/own".into(),
        placement: None,
    });
    definition.agent.account = None;
    if when.answers_prompts() {
        definition.agent.provider = Provider::Codex;
        definition.agent.permission_mode = Some("never/read-only".into());
    }
    definition.when = when;
    definition.validate().unwrap();
    saved
}

pub(super) fn editing_placed(saved: &Automation) -> State {
    let mut state = State {
        selected: Some(saved.clone()),
        ..State::default()
    };
    state.set_choices(atlas_and_notes(), Vec::new(), Models::default());
    state.update(Action::Edit);
    state
}

fn watching(scope: PromptScope) -> [When; 3] {
    [
        When::PermissionPrompt { scope },
        When::PullRequestMerged { scope },
        When::StewardQueue { scope, at_once: 2 },
    ]
}

/// Every combination of trigger, scope and folder a store can hold, also in a
/// checkout that is gone or a project that isn't open, is saved as it was, and
/// so is it once another place was chosen and this one again.
#[test]
fn an_automation_opened_and_saved_unchanged_stays_as_it_was() {
    let target = |repository: &str, directory: &str| Target {
        repository: repository.into(),
        directory: directory.into(),
        placement: None,
    };
    let checkouts = [
        target("/atlas", "/atlas"),
        target("/atlas", "/worktrees/export"),
        target("/atlas", "/worktrees/removed"),
        target("/closed", "/closed"),
    ];
    let others = [
        automation().definition.when,
        When::External { label: None },
        When::ShellCommand {
            command: "true".into(),
            interval_seconds: 60,
            timeout_seconds: 30,
        },
    ];
    let mut saved = Vec::new();
    for target in checkouts.into_iter().map(Some).chain([None]) {
        for when in others
            .clone()
            .into_iter()
            .chain(watching(PromptScope::Everywhere))
        {
            saved.push(placed(when, target.clone()));
        }
        if target.is_some() {
            for when in watching(PromptScope::Project) {
                saved.push(placed(when, target.clone()));
            }
        }
    }
    for saved in saved {
        let mut state = editing_placed(&saved);
        let unchanged = |state: &State, how: &str| {
            let draft = state.draft.as_ref().unwrap();
            let what = (how, &saved.definition.when, &saved.definition.agent.target);
            assert!(!draft.dirty(), "{what:?}");
            let sent = draft.definition(&state.models, &[]).unwrap();
            assert!(sent.saved_as(&saved.definition), "{what:?}: {sent:?}");
            assert!(!sent.needs_consent_again(&saved.definition, false));
        };
        unchanged(&state, "opened");

        // Kept through a restart of the window with something else written.
        state.update(Action::Field(Field::Name, "Renamed".into()));
        let left = state.unsent();
        let mut back = editing_placed(&saved);
        back.update(Action::CancelEdit);
        back.restore_unsent(left);
        back.update(Action::Edit);
        back.update(Action::Field(Field::Name, saved.definition.name.clone()));
        unchanged(&back, "restored");
        state.update(Action::Field(Field::Name, saved.definition.name.clone()));

        let draft = state.draft.as_ref().unwrap();
        let place = draft.place().expect("what it has is among the choices");
        let checkout = draft.target;
        let places = draft.places();
        assert!(places.iter().any(|(_, offered)| *offered == place));
        for (_, other) in places {
            state.update(Action::Place(other));
            state.update(Action::Place(place));
            if let Place::Project(_) = place {
                assert_eq!(state.draft.as_ref().unwrap().target, checkout);
            }
            unchanged(&state, "chosen again");
        }
    }
}

/// One choice sets whose events count, the project, and whether the runs have
/// a folder of their own.
#[test]
fn the_place_chosen_sets_scope_project_and_folder_together() {
    let place_of = |state: &State| {
        let sent = state
            .draft
            .as_ref()
            .unwrap()
            .definition(&state.models, &[])
            .unwrap();
        (
            sent.when.scope(),
            sent.bot.project_agnostic,
            sent.agent.target.directory.display().to_string(),
        )
    };
    let names = |state: &State| {
        let places = state.draft.as_ref().unwrap().places();
        places.into_iter().map(|(name, _)| name).collect::<Vec<_>>()
    };
    let atlas = atlas_and_notes()[0].target.clone();

    let mut state = editing_placed(&placed(automation().definition.when, Some(atlas.clone())));
    assert_eq!(names(&state), ["None", "atlas", "notes"]);
    state.update(Action::Place(Place::Project(2)));
    assert_eq!(place_of(&state), (None, false, "/notes".into()));
    state.update(Action::Place(Place::OwnFolder));
    assert_eq!(place_of(&state), (None, true, String::new()));

    for (index, when) in [PERMISSION_PROMPT, PULL_REQUEST_MERGED, STEWARD_QUEUE]
        .into_iter()
        .zip(watching(PromptScope::Everywhere))
    {
        // Begun on a schedule in a project, it watches that one.
        let scheduled = placed(automation().definition.when, Some(atlas.clone()));
        let mut state = editing_placed(&scheduled);
        state.update(Action::Trigger(index));
        assert_eq!(names(&state), ["Every project", "atlas", "notes"]);
        let every = Some(PromptScope::Everywhere);
        let one = Some(PromptScope::Project);
        assert_eq!(place_of(&state), (one, false, "/atlas".into()));
        state.update(Action::Place(Place::Project(2)));
        assert_eq!(place_of(&state), (one, false, "/notes".into()));
        // It goes back to a schedule in the project it watched.
        state.update(Action::Trigger(0));
        assert_eq!(place_of(&state), (None, false, "/notes".into()));
        state.update(Action::Trigger(index));
        assert_eq!(place_of(&state), (one, false, "/notes".into()));
        // One without a project watches every one, and one that watched
        // every one still does once it is only looked at another way.
        state.update(Action::Trigger(0));
        state.update(Action::Place(Place::OwnFolder));
        state.update(Action::Trigger(index));
        assert_eq!(place_of(&state), (every, true, String::new()));
        let saved = placed(when.clone(), Some(atlas.clone()));
        let mut state = editing_placed(&saved);
        state.update(Action::Trigger(0));
        state.update(Action::Trigger(index));
        assert_eq!(place_of(&state), (every, false, "/atlas".into()));

        // One saved in a checkout keeps it, and says so where its agent can
        // change files there.
        let state = editing_placed(&placed(when, Some(atlas.clone())));
        assert_eq!(place_of(&state), (every, false, "/atlas".into()));
        assert_eq!(
            names(&state)[1] == "Every project, working in atlas",
            index != PERMISSION_PROMPT,
            "{:?}",
            names(&state)
        );
    }
}

/// A bot in its project's main checkout is asked for no worktree, and neither is
/// an agent with no work in one, unless its own was removed.
#[test]
fn a_worktree_is_shown_only_where_runs_leave_the_main_checkout() {
    let shown = |directory: &str, when: When| {
        let mut target = atlas_and_notes()[0].target.clone();
        target.directory = directory.into();
        Outline::of(&editing_placed(&placed(when, Some(target))), 900.0, 2400.0)
            .texts
            .iter()
            .any(|(text, _)| text == "Worktree")
    };
    let [prompts, merges, queue] = watching(PromptScope::Project);
    assert!(!shown("/worktrees/export", prompts.clone()));
    assert!(shown("/worktrees/removed", prompts));
    for when in [merges, queue, automation().definition.when] {
        assert!(!shown("/atlas", when.clone()));
        assert!(shown("/worktrees/export", when.clone()));
        assert!(shown("/worktrees/removed", when));
    }
}

/// A bot saved in another checkout stays there until someone moves it to the
/// main one, and can be moved back.
#[test]
fn a_bot_saved_in_a_worktree_is_offered_that_and_the_main_checkout() {
    for directory in ["/worktrees/export", "/worktrees/removed"] {
        let mut target = atlas_and_notes()[0].target.clone();
        target.directory = directory.into();
        let saved = placed(automation().definition.when, Some(target));
        let mut state = editing_placed(&saved);
        let sent = |state: &State| {
            let draft = state.draft.as_ref().unwrap();
            let sent = draft.definition(&state.models, &[]).unwrap();
            sent.agent.target.directory
        };
        let draft = state.draft.as_ref().unwrap();
        let own = draft.target.unwrap();
        assert_eq!(draft.checkout_choices(), [0, own]);
        state.update(Action::Target(0));
        assert_eq!(sent(&state), std::path::Path::new("/atlas"));
        assert_eq!(state.draft.as_ref().unwrap().checkout_choices(), [0, own]);
        assert!(Outline::of(&state, 900.0, 2400.0).says("Worktree"));
        state.update(Action::Target(own));
        assert_eq!(sent(&state), std::path::Path::new(directory));
        assert!(!state.draft_dirty());
    }
}

/// Without a main checkout none is the one that goes without saying.
#[test]
fn a_project_without_a_main_checkout_offers_them_all() {
    let mut targets = atlas_and_notes();
    for target in &mut targets {
        target.main = false;
    }
    let mut state = State::default();
    state.set_choices(targets, Vec::new(), Models::default());
    state.update(Action::New);
    assert_eq!(state.draft.as_ref().unwrap().checkout_choices(), [0, 1]);
    assert!(Outline::of(&state, 900.0, 2400.0).says("Worktree"));
}

/// Where runs change the person's own files, the form says so beside the
/// project, or beside the checkout where that is shown.
#[test]
fn the_form_says_that_runs_work_in_the_main_checkout() {
    let says = |main: bool, repository: &str| {
        let mut targets = atlas_and_notes();
        for target in &mut targets[..2] {
            target.target.repository = repository.into();
        }
        let saved = placed(
            automation().definition.when,
            Some(targets[usize::from(!main)].target.clone()),
        );
        let mut state = State {
            selected: Some(saved),
            ..State::default()
        };
        state.set_choices(targets, Vec::new(), Models::default());
        state.update(Action::Edit);
        let outline = Outline::of(&state, 900.0, 2400.0);
        (
            outline.says("Runs work in its main checkout"),
            outline.says("Runs work in this checkout"),
        )
    };
    assert_eq!(says(true, "/atlas/.git"), (true, false));
    assert_eq!(says(false, "/atlas/.git"), (false, true));
    // A plain folder is the project itself.
    assert_eq!(says(true, "/atlas"), (false, false));
}

/// A reviewer of every project, whose place is about to change.
fn reviewer(enabled: bool) -> Automation {
    let mut saved = placed(
        When::PermissionPrompt {
            scope: PromptScope::Everywhere,
        },
        Some(atlas_and_notes()[0].target.clone()),
    );
    saved.enabled = enabled;
    saved
}

/// What the daemon answers a save with: the edit, which `paused` it or not.
fn edited(before: &Automation, edit: Option<Request>, enabled: bool) -> Automation {
    let Some(Request::Edit { definition, .. }) = edit else {
        panic!("the edit is saved: {edit:?}");
    };
    let mut saved = before.clone();
    saved.definition = definition;
    saved.revision += 1;
    saved.enabled = enabled;
    saved
}

/// Changes what its runs are told, which pauses one that is on.
fn rewrite(state: &mut State) {
    state.update(Action::Prompt(text_editor::Action::Edit(
        text_editor::Edit::Insert('x'),
    )));
}

fn read(automation: &Automation) -> Result<Response, String> {
    Ok(Response::Automation(Box::new(automation.clone())))
}

/// The daemon pauses an edited automation. One that was on goes on without
/// being enabled again, once its folder is known to be the same.
#[test]
fn saving_an_edit_to_one_that_is_on_leaves_it_on() {
    let before = reviewer(true);
    let mut state = editing_placed(&before);
    state.update(Action::Place(Place::Project(2)));
    state.update(Action::Place(Place::KeptCheckout));
    rewrite(&mut state);
    assert_eq!(
        sent(state.update(Action::Save)),
        Some(turn_on(&before, false)),
        "its folder is looked at, and nothing changes yet"
    );
    let edit = answer(&mut state, refusal(crate::automations::CONFIRM_ENABLING));
    let paused = edited(&before, edit, false);
    assert_eq!(
        answer(&mut state, read(&paused)),
        Some(turn_on(&paused, true))
    );
    let mut on = paused.clone();
    on.enabled = true;
    on.revision += 1;
    answer(&mut state, read(&on));
    assert!(!state.has_draft() && state.selected.as_ref().unwrap().enabled);
    assert_eq!(state.notice.as_deref(), Some("Saved."));
}

/// A name changes nothing that runs, so nothing is asked after it is saved.
#[test]
fn an_edit_that_pauses_nothing_enables_nothing() {
    let before = reviewer(true);
    let mut state = editing_placed(&before);
    state.update(Action::Field(Field::Name, "Renamed".into()));
    // It keeps the folder it was agreed to with, whatever is there now.
    let edit = sent(state.update(Action::Save));
    let saved = edited(&before, edit, true);
    assert!(matches!(
        answer(&mut state, read(&saved)),
        Some(Request::History { .. })
    ));
}

#[test]
fn an_edit_saved_from_a_paused_one_stays_paused_unless_asked() {
    let before = reviewer(false);
    let mut state = editing_placed(&before);
    rewrite(&mut state);
    let edit = sent(state.update(Action::Save));
    let saved = edited(&before, edit, false);
    assert!(matches!(
        answer(&mut state, read(&saved)),
        Some(Request::History { .. })
    ));
    assert_eq!(state.notice.as_deref(), Some(SAVED_PAUSED));

    let mut state = editing_placed(&before);
    rewrite(&mut state);
    assert_eq!(
        sent(state.update(Action::SaveAndEnable)),
        Some(turn_on(&before, false))
    );
    let edit = answer(&mut state, refusal(crate::automations::CONFIRM_ENABLING));
    let saved = edited(&before, edit, false);
    assert_eq!(
        answer(&mut state, read(&saved)),
        Some(turn_on(&saved, true))
    );
    let mut on = saved.clone();
    on.enabled = true;
    answer(&mut state, read(&on));
    assert_eq!(state.notice.as_deref(), Some("Saved and turned on."));
}

/// One paused elsewhere while it was edited is not turned on by saving it.
#[test]
fn one_paused_while_it_was_edited_stays_paused() {
    let before = reviewer(true);
    let mut state = editing_placed(&before);
    rewrite(&mut state);
    state.update(Action::Save);
    // The revision asked about is out of date, as saving it finds too.
    answer(&mut state, refusal("The automation changed"));
    let reread = answer(&mut state, refusal("The automation changed"));
    assert_eq!(reread, Some(Request::Show { id: before.id }));
    let mut paused = before.clone();
    paused.enabled = false;
    paused.revision += 1;
    let edit = answer(&mut state, read(&paused));
    let saved = edited(&paused, edit, false);
    assert!(matches!(
        answer(&mut state, read(&saved)),
        Some(Request::History { .. })
    ));
    assert_eq!(state.notice.as_deref(), Some(SAVED_PAUSED));
}

/// Saving would agree to the folder now at its path, so another one there is
/// told of before anything is saved.
#[test]
fn another_folder_is_told_before_an_edit_turns_it_on() {
    let before = reviewer(true);
    let mut state = editing_placed(&before);
    rewrite(&mut state);
    state.update(Action::Save);
    let doubt = StartProblem::FolderDifferent;
    assert_eq!(answer(&mut state, refusal(doubt.why_paused())), None);
    assert!(state.has_draft());
    let outline = Outline::of(&state, 900.0, 2400.0);
    assert!(outline.says("A different folder is now at"));
    assert!(matches!(
        sent(state.update(Action::Save)),
        Some(Request::Edit { .. })
    ));
}

#[test]
fn one_saved_but_not_turned_on_says_so_and_why() {
    let before = reviewer(true);
    let mut state = editing_placed(&before);
    rewrite(&mut state);
    state.update(Action::Save);
    let edit = answer(&mut state, refusal(crate::automations::CONFIRM_ENABLING));
    let paused = edited(&before, edit, false);
    answer(&mut state, read(&paused));
    answer(&mut state, refusal("The account is signed out"));
    assert!(!state.has_draft());
    assert_eq!(
        state.error.as_deref(),
        Some("Saved, but it’s off.\nThe account is signed out")
    );
    assert!(state.changed, "its runs are read next");
}

/// What the daemon couldn't tell about its folder isn't taken for a yes: the
/// edit is saved, and it stays paused.
#[test]
fn one_whose_folder_could_not_be_checked_is_saved_and_not_turned_on() {
    let before = reviewer(true);
    let mut state = editing_placed(&before);
    rewrite(&mut state);
    state.update(Action::Save);
    let edit = answer(&mut state, refusal("Connection lost"));
    let paused = edited(&before, edit, false);
    let next = answer(&mut state, read(&paused));
    assert!(matches!(next, Some(Request::History { .. })), "{next:?}");
    assert_eq!(
        state.error.as_deref(),
        Some("Saved, but it’s off.\nIts folder couldn’t be checked first: Connection lost")
    );

    // The daemon says no more than that of a mode the edit may have mended.
    let mut before = placed(
        automation().definition.when,
        Some(atlas_and_notes()[0].target.clone()),
    );
    before.definition.agent.permission_mode = Some("no such mode".into());
    let why = before.definition.startable().unwrap_err();
    let mut state = editing_placed(&before);
    state.update(Action::Permission(0));
    assert_eq!(
        sent(state.update(Action::Save)),
        Some(turn_on(&before, false))
    );
    let edit = answer(&mut state, refusal(&why));
    let paused = edited(&before, edit, false);
    answer(&mut state, read(&paused));
    let error = state.error.as_deref().unwrap();
    assert!(error.starts_with(SAVED_STILL_PAUSED) && error.ends_with("turn it on."));
}

#[test]
fn a_new_one_is_saved_on_or_off() {
    for (action, enables) in [(Action::Save, false), (Action::SaveAndEnable, true)] {
        let mut state = State::default();
        state.set_choices(atlas_and_notes(), Vec::new(), Models::default());
        state.update(Action::New);
        for label in ["Save", "Save and turn on"] {
            Outline::of(&state, 360.0, 700.0).text(label);
        }
        state.draft.as_mut().unwrap().prompt = text_editor::Content::with_text("Tidy up");
        state.draft.as_mut().unwrap().target = Some(0);
        let Some(Request::Create { id, definition }) = sent(state.update(action)) else {
            panic!("it is made");
        };
        let mut made = reviewer(false);
        (made.id, made.definition, made.revision) = (id.unwrap(), definition, 1);
        let next = answer(&mut state, read(&made));
        assert_eq!(next == Some(turn_on(&made, true)), enables, "{next:?}");
    }
}

/// Enabling agrees to what a saved command says, so its text shows first, and
/// the revision agreed to is the one that was shown.
#[test]
fn a_saved_command_is_read_in_the_form_before_it_is_enabled() {
    let id = Uuid::from_u128(5);
    let mut state = State::default();
    state.set_choices(atlas_and_notes(), Vec::new(), Models::default());
    let mut listed = commands::Summary {
        id,
        revision: 7,
        name: "Look into".into(),
        description: String::new(),
        accepts: Accepts::Nothing,
        input_label: None,
        providers: vec![Provider::Claude],
        created_by: commands::CreatedBy::User,
        updated_at: 0,
        last_run_at: None,
    };
    state.set_commands(std::slice::from_ref(&listed));
    state.update(Action::New);
    state.draft.as_mut().unwrap().target = Some(0);
    assert_eq!(state.command_to_read(), None);
    state.update(Action::Command(Some(id)));
    assert_eq!(state.command_to_read(), Some(id));
    assert_eq!(state.command_to_read(), None, "it is asked for once");
    let enable = |state: &State| {
        buttons(state, 900.0)
            .into_iter()
            .find(|(label, _)| label == "Save and turn on")
            .unwrap()
            .1
    };
    assert!(!enable(&state));

    let read_as = |state: &mut State, revision| {
        state.update(Action::CommandRead {
            id,
            result: Arc::new(Ok(commands::Command {
                id,
                revision,
                definition: commands::Definition {
                    name: "Look into".into(),
                    description: String::new(),
                    accepts: Accepts::Nothing,
                    prompt: format!("Look into revision {revision}"),
                    input_label: None,
                    variants: Vec::new(),
                    accounts: Default::default(),
                    session: Default::default(),
                },
                created_by: commands::CreatedBy::User,
            })),
        });
    };
    read_as(&mut state, 7);
    assert!(enable(&state));
    assert!(Outline::of(&state, 900.0, 2400.0).says("Look into revision 7"));

    listed.revision = 8;
    state.set_commands(std::slice::from_ref(&listed));
    assert_eq!(state.command_to_read(), Some(id), "it was changed");
    assert!(!enable(&state));
    read_as(&mut state, 8);

    let Some(Request::Create {
        id: new,
        definition,
    }) = sent(state.update(Action::SaveAndEnable))
    else {
        panic!("it is made");
    };
    let mut made = reviewer(false);
    (made.id, made.definition, made.revision) = (new.unwrap(), definition, 1);
    made.definition.command.as_mut().unwrap().revision = Some(9);
    let Some(Request::SetEnabled { shown_command, .. }) = answer(&mut state, read(&made)) else {
        panic!("it is turned on");
    };
    assert_eq!(shown_command, Some(8), "what the form showed");
}

fn look_into(revision: u64) -> commands::Command {
    commands::Command {
        id: Uuid::from_u128(5),
        revision,
        definition: commands::Definition {
            name: "Look into".into(),
            description: String::new(),
            accepts: Accepts::Nothing,
            prompt: format!("Look into revision {revision}"),
            input_label: None,
            variants: Vec::new(),
            accounts: Default::default(),
            session: Default::default(),
        },
        created_by: commands::CreatedBy::User,
    }
}

/// One that is on and runs a saved command, open in the form that knows the
/// command is at `revision`.
fn editing_a_command(revision: u64) -> (State, Automation) {
    let mut before = placed(
        automation().definition.when,
        Some(atlas_and_notes()[0].target.clone()),
    );
    before.definition.command = running(revision);
    let mut state = editing_placed(&before);
    state.set_commands(&[commands::Summary {
        id: Uuid::from_u128(5),
        revision,
        name: "Look into".into(),
        description: String::new(),
        accepts: Accepts::Nothing,
        input_label: None,
        providers: vec![Provider::Claude],
        created_by: commands::CreatedBy::User,
        updated_at: 0,
        last_run_at: None,
    }]);
    state.command_to_read().unwrap();
    (state, before)
}

fn command_read(state: &mut State, result: Result<commands::Command, String>) {
    state.update(Action::CommandRead {
        id: Uuid::from_u128(5),
        result: Arc::new(result),
    });
}

/// A command changed while the edit was being saved is not agreed to unread:
/// the daemon is told of the text the form showed at the press.
#[test]
fn a_command_changed_during_the_save_is_not_agreed_to() {
    let (mut state, before) = editing_a_command(7);
    command_read(&mut state, Ok(look_into(7)));
    state.update(Action::Place(Place::Project(2)));
    let edit = sent(state.update(Action::Save));
    command_read(&mut state, Ok(look_into(8)));
    let paused = edited(&before, edit, false);
    let Some(Request::SetEnabled {
        confirmed: true,
        shown_command,
        ..
    }) = answer(&mut state, read(&paused))
    else {
        panic!("it goes on");
    };
    assert_eq!(shown_command, Some(7));

    // Nor is one first read after it.
    let (mut state, before) = editing_a_command(7);
    command_read(&mut state, Err("Connection lost".into()));
    state.update(Action::Place(Place::Project(2)));
    let edit = sent(state.update(Action::Save));
    command_read(&mut state, Ok(look_into(7)));
    let paused = edited(&before, edit, false);
    assert!(matches!(
        answer(&mut state, read(&paused)),
        Some(Request::History { .. })
    ));
    assert_eq!(
        state.error.as_deref(),
        Some("Saved, but it’s off.\nConnection lost")
    );
}

/// One that is on can only stay on if its command's text could be read, so
/// the form says before saving that it will pause.
#[test]
fn an_unread_command_says_that_saving_pauses_it() {
    const PAUSES: &str = "Saving turns it off, because what its command says couldn’t be shown.";
    let says = |state: &State| Outline::of(state, 900.0, 2400.0).says(PAUSES);
    let (mut state, _) = editing_a_command(7);
    state.update(Action::Place(Place::Project(2)));
    assert!(!says(&state), "it is still being read");
    command_read(&mut state, Err("Connection lost".into()));
    assert!(says(&state));
    state.update(Action::Place(Place::Project(0)));
    state.update(Action::Field(Field::Name, "Renamed".into()));
    assert!(!says(&state), "a name pauses nothing");
    state.update(Action::Place(Place::Project(2)));
    command_read(&mut state, Ok(look_into(7)));
    assert!(!says(&state));

    // Nor can it be shown while the commands aren't known.
    let (mut state, _) = editing_a_command(7);
    state.draft.as_mut().unwrap().command_read = None;
    state.set_commands(&[]);
    state.update(Action::Place(Place::Project(2)));
    assert!(says(&state));
}

/// What else starts it shows, though the form can't change it.
#[test]
fn its_other_triggers_are_named() {
    let mut saved = placed(
        When::External { label: None },
        Some(atlas_and_notes()[0].target.clone()),
    );
    saved.definition.bot.extra_triggers = vec![When::ShellCommand {
        command: "check-inbox --unread".into(),
        interval_seconds: 60,
        timeout_seconds: 10,
    }];
    let state = editing_placed(&saved);
    let outline = Outline::of(&state, 900.0, 2400.0);
    assert!(outline.says("check-inbox --unread"));
}

/// Restoring the default keeps the folder of its own, and the pin.
#[test]
fn restoring_a_built_in_keeps_a_folder_of_its_own() {
    let mut saved = placed(
        When::PermissionPrompt {
            scope: PromptScope::Everywhere,
        },
        None,
    );
    saved.definition.builtin = Some(builtin::Reference {
        key: builtin::PERMISSION_REVIEWER.into(),
        version: 2,
    });
    saved.definition.bot.pinned = true;
    let mut state = editing_placed(&saved);
    state.update(Action::CancelEdit);
    state.update(Action::RestoreDefault);
    let restored = state
        .draft
        .as_ref()
        .unwrap()
        .definition(&state.models, &[])
        .unwrap();
    assert_eq!(restored.name, "Permission reviewer");
    assert_eq!(restored.bot, saved.definition.bot);
    assert_eq!(restored.agent.target, saved.definition.agent.target);
}

/// A project is chosen before one of its checkouts, and starts at its first.
#[test]
fn a_place_is_a_project_then_one_of_its_checkouts() {
    let mut state = State::default();
    state.set_choices(atlas_and_notes(), Vec::new(), Models::default());
    state.update(Action::New);
    let directory = |state: &State| {
        let draft = state.draft.as_ref().unwrap();
        draft.targets[draft.target.unwrap()]
            .target
            .directory
            .clone()
    };
    assert_eq!(state.draft.as_ref().unwrap().projects(), [0, 2]);
    assert_eq!(state.draft.as_ref().unwrap().project_targets(), [0, 1]);
    state.update(Action::Target(1));
    state.update(Action::Place(Place::Project(0)));
    assert_eq!(
        directory(&state),
        std::path::Path::new("/worktrees/export"),
        "choosing the same project again changes nothing"
    );
    state.update(Action::Place(Place::Project(2)));
    assert_eq!(directory(&state), std::path::Path::new("/notes"));
    assert_eq!(state.draft.as_ref().unwrap().project_targets(), [2]);
}

/// The prompt of an automation on the steward queue takes a placeholder at a
/// press, and says what it still lacks.
#[test]
fn a_placeholder_is_written_into_the_prompt_by_a_press() {
    let (mut state, _) = editing(None, None);
    state.update(Action::Trigger(STEWARD_QUEUE));
    state.draft.as_mut().unwrap().prompt = text_editor::Content::new();
    state.update(Action::Prompt(text_editor::Action::Edit(
        text_editor::Edit::Paste(Arc::new("Steward ".into())),
    )));
    let lack =
        |state: &State| draft_view::steward_lack(&state.draft.as_ref().unwrap().prompt.text());
    assert!(
        lack(&state)
            .unwrap()
            .starts_with("Without {pull_request}, {branch} or {worktree}")
    );
    state.update(Action::Placeholder(2));
    assert_eq!(
        state.draft.as_ref().unwrap().prompt.text().trim_end(),
        "Steward {pull_request}"
    );
    assert!(lack(&state).unwrap().starts_with("Without {mode}"));
    state.update(Action::Placeholder(3));
    assert_eq!(lack(&state), None);
}

/// Muse's terminal calls allowing everything `never`: a saved one is shown as
/// what it is, in place of the same choice under its other name.
#[test]
fn a_permission_saved_by_another_name_is_shown_as_what_it_allows() {
    assert_eq!(
        permission_label(Provider::Muse, Some("never")),
        permission_label(Provider::Muse, Some("bypassPermissions"))
    );
    for (provider, mode) in [
        (Provider::Muse, "never"),
        (Provider::Codex, "never"),
        (Provider::Claude, "dontAsk"),
        (Provider::Omp, "yolo"),
    ] {
        let effect = permission_effect(provider, Some(mode), "then");
        assert!(effect.ends_with("never stops for approval."), "{effect}");
    }
    let (mut state, _) = editing(None, None);
    state.draft = None;
    let agent = &mut state.selected.as_mut().unwrap().definition.agent;
    agent.provider = Provider::Claude;
    agent.account = None;
    agent.permission_mode = Some("default".into());
    state.update(Action::Edit);
    let choices = state.draft.as_ref().unwrap().permission_choices();
    assert!(choices.contains(&"default".to_owned()));
    assert!(!choices.contains(&"manual".to_owned()));
}

/// With no permission chosen, Codex's agents read only, which the others' may
/// not.
#[test]
fn an_unset_permission_says_that_codex_only_reads() {
    let effect = |provider| permission_effect(provider, None, "then");
    assert_eq!(
        effect(Provider::Codex),
        "Reads files without changing them, unless Codex's own settings allow more. A run that has to ask waits for your answer, then."
    );
    assert_eq!(
        effect(Provider::Claude),
        "What Claude Code's own settings allow. A run that has to ask waits for your answer, then."
    );
}

/// A placeholder pressed right after a word is one of its own; after an
/// opening bracket or a "#" it belongs to that.
#[test]
fn a_placeholder_stands_apart_from_the_word_before_it() {
    for (typed, written) in [
        ("Merge", "Merge {pull_request}"),
        ("Look at it.", "Look at it. {pull_request}"),
        ("Merge ", "Merge {pull_request}"),
        ("Merge #", "Merge #{pull_request}"),
        ("Merge (", "Merge ({pull_request}"),
        ("Café", "Café {pull_request}"),
    ] {
        let (mut state, _) = editing(None, None);
        state.draft.as_mut().unwrap().prompt = text_editor::Content::new();
        state.update(Action::Prompt(text_editor::Action::Edit(
            text_editor::Edit::Paste(Arc::new(typed.into())),
        )));
        state.update(Action::Placeholder(2));
        assert_eq!(
            state.draft.as_ref().unwrap().prompt.text().trim_end(),
            written
        );
    }
}

/// A saved prompt opens with its cursor before the first word: a placeholder
/// goes after the last instead, until the person has put the cursor somewhere.
#[test]
fn a_placeholder_goes_after_a_saved_prompt() {
    let (mut state, _) = editing(None, None);
    let before = state.draft.as_ref().unwrap().prompt.text();
    // Reading down the prompt with the wheel puts no cursor in it.
    state.update(Action::Prompt(text_editor::Action::Scroll { lines: 2 }));
    state.update(Action::Placeholder(1));
    assert_eq!(
        state.draft.as_ref().unwrap().prompt.text().trim_end(),
        format!("{} {{branch}}", before.trim_end())
    );
}

/// A saved command takes the place of the instructions, asks for what it needs
/// and names the automation; its own text is left to the daemon.
#[test]
fn an_automation_can_follow_a_saved_command() {
    let command = |id: u128, name: &str, accepts, input_label: Option<&str>| commands::Summary {
        id: Uuid::from_u128(id),
        revision: 1,
        name: name.into(),
        description: String::new(),
        accepts,
        input_label: input_label.map(Into::into),
        providers: Vec::new(),
        created_by: commands::CreatedBy::User,
        updated_at: 0,
        last_run_at: None,
    };
    let (mut state, _) = editing(None, None);
    state.set_commands(&[
        command(1, "Weekly tidy", Accepts::Nothing, None),
        command(2, "Look into", Accepts::Nothing, Some("Focus")),
        command(3, "Review PR", Accepts::PullRequest, None),
    ]);
    state.draft.as_mut().unwrap().name.clear();
    state.update(Action::Command(Some(Uuid::from_u128(2))));
    assert!(state.draft_dirty());
    assert!(state.update(Action::Save).is_none());
    assert!(state.error.as_deref().unwrap().contains("Focus"));

    state.update(Action::CommandInput("flaky tests".into()));
    // It comes back with the form when the window goes before it is saved.
    let mut reopened = State {
        targets: state.targets.clone(),
        accounts: state.accounts.clone(),
        selected: state.selected.clone(),
        ..State::default()
    };
    reopened.restore_unsent(state.unsent());
    reopened.update(Action::Edit);
    let written = state.draft.as_ref().unwrap().values();
    assert!(reopened.draft.as_ref().unwrap().values() == written);

    let Some(Effect::Request {
        request: Request::Edit { definition, .. },
        ..
    }) = state.update(Action::Save)
    else {
        panic!("it is saved");
    };
    assert_eq!(definition.name, "Look into");
    assert_eq!(definition.prompt, "");
    let choice = definition.command.clone().unwrap();
    assert_eq!(choice.id, Uuid::from_u128(2));
    assert_eq!(choice.input.as_deref(), Some("flaky tests"));
    assert_eq!(choice.question.as_deref(), Some("Focus"));

    // The daemon fills in what the command says, and it is the same save.
    let mut kept = definition.clone();
    kept.prompt = "Look into: flaky tests".into();
    let saved = kept.command.as_mut().unwrap();
    (saved.name, saved.revision) = ("Look into it".into(), Some(3));
    assert!(definition.saved_as(&kept));

    // What starts it may need instructions of its own.
    state.pending = None;
    state.update(Action::Trigger(PERMISSION_PROMPT));
    let draft = state.draft.as_ref().unwrap();
    assert!(draft.runs_command().is_none());
    // What was asked of one command isn't said to another.
    state.update(Action::Command(Some(Uuid::from_u128(1))));
    assert_eq!(state.draft.as_ref().unwrap().command_input, "");
}

/// A schedule or a merge may be any of its triggers.
#[test]
fn a_rename_keeps_the_saved_command_whichever_trigger_allows_it() {
    let scope = PromptScope::Everywhere;
    let schedule = automation().definition.when;
    for allows in [schedule, When::PullRequestMerged { scope }] {
        let mut definition = automation().definition;
        definition.when = When::External { label: None };
        definition.bot.extra_triggers = vec![allows];
        definition.settle_triggers(None);
        definition.prompt = "Tidy up".into();
        definition.command = Some(crate::automations::CommandChoice {
            id: Uuid::from_u128(1),
            name: "Weekly tidy".into(),
            revision: Some(3),
            input: None,
            question: None,
        });
        definition.validate().unwrap();
        let (mut state, _) = editing(None, None);
        let saved = state.selected.as_mut().unwrap();
        definition.agent = saved.definition.agent.clone();
        saved.definition = definition.clone();
        state.draft = None;
        state.update(Action::Edit);
        state.update(Action::Field(Field::Name, "Tidier".into()));
        let Some(Effect::Request {
            request: Request::Edit {
                definition: sent, ..
            },
            ..
        }) = state.update(Action::Save)
        else {
            panic!("{:?}", state.error);
        };
        assert_eq!(sent.name, "Tidier");
        assert_eq!(sent.when, definition.when);
        assert_eq!(sent.bot, definition.bot);
        assert_eq!(
            sent.command.map(|command| command.id),
            Some(Uuid::from_u128(1))
        );
    }
}

/// What was answered to one question is no answer to the next one: the form
/// asks again rather than show it under a label it was never typed for.
#[test]
fn a_command_that_asks_something_else_is_answered_again() {
    let command = |label: &str| commands::Summary {
        id: Uuid::from_u128(2),
        revision: 1,
        name: "Look into".into(),
        description: String::new(),
        accepts: Accepts::Nothing,
        input_label: Some(label.into()),
        providers: Vec::new(),
        created_by: commands::CreatedBy::User,
        updated_at: 0,
        last_run_at: None,
    };
    let (mut state, _) = editing(None, None);
    state.set_commands(&[command("Focus")]);
    state.update(Action::Command(Some(Uuid::from_u128(2))));
    state.update(Action::CommandInput("flaky tests".into()));
    let draft = state.draft.as_ref().unwrap();
    assert_eq!(draft.command_answer("Focus"), "flaky tests");

    state.set_commands(&[command("Branch to delete")]);
    let draft = state.draft.as_ref().unwrap();
    assert_eq!(draft.command_answer("Branch to delete"), "");
    assert!(state.update(Action::Save).is_none());
    let error = state.error.as_deref().unwrap();
    assert!(error.contains("Branch to delete"), "{error}");
}

/// An open automation that the system paused because of `doubt` about its
/// folder.
fn paused_by_folder(doubt: StartProblem) -> State {
    let mut automation = automation();
    automation.paused_because = Some(doubt.why_paused().into());
    State {
        rows: vec![automation.summary(None)].into(),
        list_status: ListStatus::Loaded,
        history_status: HistoryStatus::Loaded,
        selected: Some(automation),
        ..Default::default()
    }
}

/// An open automation whose owner paused it, and which was then refused for
/// `doubt` when they tried to enable it.
fn refused_for_folder(doubt: StartProblem) -> State {
    let mut state = paused_by_folder(doubt);
    state.selected.as_mut().unwrap().paused_because = None;
    state.set_error(refusal(doubt.why_paused()).unwrap_err(), true);
    state
}

/// A daemon's refusal as the application passes it on.
fn refusal(why: &str) -> Result<Response, String> {
    Err(format!("Couldn't change automations.\n{why}"))
}

/// Presses the folder's button as it is drawn now.
fn use_folder(state: &mut State) -> Option<Request> {
    let press = state.folder_press()?;
    sent(state.update(Action::UseFolder(press)))
}

/// Answers the request in flight.
fn answer(state: &mut State, result: Result<Response, String>) -> Option<Request> {
    let sequence = state.sequence;
    sent(state.update(Action::Received {
        sequence,
        result: Arc::new(result),
    }))
}

fn sent(effect: Option<Effect>) -> Option<Request> {
    match effect? {
        Effect::Request { request, .. } => Some(request),
        _ => panic!("only the daemon is asked"),
    }
}

/// The open automation as the daemon returns it once saved.
fn saved(state: &State, enabled: bool) -> Automation {
    let mut saved = state.selected.clone().unwrap();
    saved.revision += 1;
    saved.execution_revision = saved.revision;
    saved.updated_ms += 1;
    saved.enabled = enabled;
    saved.paused_because = None;
    saved
}

fn said(state: &State, wanted: &str) -> usize {
    Outline::of(state, 900.0, 700.0)
        .texts
        .iter()
        .filter(|(text, _)| text.contains(wanted))
        .count()
}

/// The request that turns `automation` on, or without the person's
/// confirmation only looks at its folder.
fn turn_on(automation: &Automation, confirmed: bool) -> Request {
    Request::SetEnabled {
        id: automation.id,
        revision: automation.revision,
        enabled: true,
        confirmed,
        shown_command: shown_command(automation),
    }
}

fn save_unchanged(automation: &Automation) -> Request {
    Request::Edit {
        id: automation.id,
        revision: automation.revision,
        definition: automation.definition.clone(),
    }
}

#[test]
fn a_folder_in_doubt_has_one_remedy_beside_what_happened() {
    let resume = "Use this folder and resume".to_owned();
    for doubt in [
        StartProblem::FolderUnconfirmed,
        StartProblem::FolderDifferent,
    ] {
        let mut state = paused_by_folder(doubt);
        assert!(buttons(&state, 900.0).contains(&(resume.clone(), true)));
        assert_eq!(said(&state, doubt.why_paused()), 1, "its page says why");
        state.selected.as_mut().unwrap().active_firing = Some(Uuid::new_v4());
        assert!(
            buttons(&state, 900.0).contains(&(resume.clone(), false)),
            "a run under way keeps the definition as it is"
        );
    }
    // One that can't be used at all has nothing to confirm.
    let mut state = paused_by_folder(StartProblem::Folder);
    assert!(state.folder_press().is_none());
    assert_eq!(said(&state, "save it again"), 1);
    // Once another folder is there, saving under Edit isn't offered beside it.
    state.set_error(
        refusal(StartProblem::FolderDifferent.why_paused()).unwrap_err(),
        true,
    );
    assert!(state.folder_press().is_some());
    assert_eq!(said(&state, "save it again"), 0);
    assert_eq!(said(&state, "A different folder"), 1);
}

#[test]
fn confirming_the_folder_saves_the_unchanged_automation_and_resumes_it() {
    let doubt = StartProblem::FolderUnconfirmed;
    let mut state = paused_by_folder(doubt);
    let paused = state.selected.clone().unwrap();
    assert_eq!(
        use_folder(&mut state),
        Some(turn_on(&paused, true)),
        "the folder is looked at again before it is saved"
    );
    assert_eq!(
        answer(&mut state, refusal(doubt.why_paused())),
        Some(save_unchanged(&paused))
    );
    let off = saved(&state, false);
    assert_eq!(
        answer(&mut state, Ok(Response::Automation(Box::new(off.clone())))),
        Some(turn_on(&off, true))
    );
    let on = saved(&state, true);
    answer(&mut state, Ok(Response::Automation(Box::new(on))));
    assert!(state.selected.as_ref().unwrap().enabled);
    assert!(state.folder_press().is_none());
    assert!(state.error.is_none() && state.notice.is_none());
}

/// What a saved command says may have changed while the folder kept its
/// automation off, so confirming the folder leaves turning it on to Enable,
/// which shows it.
#[test]
fn confirming_the_folder_of_one_that_runs_a_command_does_not_turn_it_on() {
    let doubt = StartProblem::FolderUnconfirmed;
    let mut state = paused_by_folder(doubt);
    state.selected.as_mut().unwrap().definition.command = running(7);
    let paused = state.selected.clone().unwrap();
    assert!(buttons(&state, 900.0).contains(&("Use this folder".into(), true)));
    assert_eq!(use_folder(&mut state), Some(turn_on(&paused, false)));
    assert_eq!(
        answer(&mut state, refusal(doubt.why_paused())),
        Some(save_unchanged(&paused))
    );
    let off = saved(&state, false);
    let next = answer(&mut state, Ok(Response::Automation(Box::new(off))));
    assert!(matches!(next, Some(Request::History { .. })));
    assert_eq!(state.notice.as_deref(), Some(SAVED_PAUSED));
}

/// Saving the folder of one that was on reads it back, perhaps with a command
/// that changed since the press. Turning it on again still names the one the
/// person read.
#[test]
fn resuming_after_the_folder_is_saved_names_the_command_that_was_shown() {
    let doubt = StartProblem::FolderUnconfirmed;
    let mut state = refused_for_folder(doubt);
    let selected = state.selected.as_mut().unwrap();
    selected.enabled = true;
    selected.definition.command = running(7);
    let shown = state.selected.clone().unwrap();
    assert_eq!(use_folder(&mut state), Some(turn_on(&shown, true)));
    assert_eq!(
        answer(&mut state, refusal(doubt.why_paused())),
        Some(save_unchanged(&shown))
    );
    let mut off = saved(&state, false);
    off.definition.command = running(8);
    let Some(Request::SetEnabled { shown_command, .. }) =
        answer(&mut state, Ok(Response::Automation(Box::new(off))))
    else {
        panic!("it resumes");
    };
    assert_eq!(shown_command, Some(7));
}

/// A saved command an automation runs, read at `revision`.
fn running(revision: u64) -> Option<CommandChoice> {
    Some(CommandChoice {
        id: Uuid::from_u128(5),
        name: "Look into".into(),
        revision: Some(revision),
        input: None,
        question: None,
    })
}

#[test]
fn another_folder_put_there_since_needs_a_press_of_its_own() {
    // Whether it goes on afterwards or stays paused.
    for mut state in [
        paused_by_folder(StartProblem::FolderUnconfirmed),
        refused_for_folder(StartProblem::FolderUnconfirmed),
    ] {
        let shown = state.folder_press().unwrap();
        let automation = state.selected.clone().unwrap();
        assert_eq!(
            use_folder(&mut state),
            Some(turn_on(&automation, shown.resumes))
        );
        let different = StartProblem::FolderDifferent.why_paused();
        assert_eq!(answer(&mut state, refusal(different)), None);
        assert!(state.pending.is_none(), "nothing was saved");
        let now = state.folder_press().unwrap();
        assert_eq!(now.doubt, StartProblem::FolderDifferent);
        assert_eq!(now.resumes, shown.resumes);
        assert!(
            state.update(Action::UseFolder(shown)).is_none(),
            "the button drawn before says something else"
        );
        assert_eq!(said(&state, different), 1, "the refusal says it once");
        assert_eq!(
            use_folder(&mut state),
            Some(turn_on(&automation, shown.resumes))
        );
        assert_eq!(
            answer(&mut state, refusal(different)),
            Some(save_unchanged(&automation))
        );
    }
}

#[test]
fn an_automation_its_owner_paused_stays_paused_when_its_folder_is_confirmed() {
    let doubt = StartProblem::FolderDifferent;
    // The folder is still the other one, or the one it was saved with again.
    for looked in [doubt.why_paused(), crate::automations::CONFIRM_ENABLING] {
        let mut state = refused_for_folder(doubt);
        let paused = state.selected.clone().unwrap();
        assert!(buttons(&state, 900.0).contains(&("Use this folder".into(), true)));
        assert_eq!(
            use_folder(&mut state),
            Some(turn_on(&paused, false)),
            "which can never turn it on"
        );
        assert_eq!(
            answer(&mut state, refusal(looked)),
            Some(save_unchanged(&paused))
        );
        let off = saved(&state, false);
        let next = answer(&mut state, Ok(Response::Automation(Box::new(off))));
        assert!(matches!(next, Some(Request::History { .. })));
        assert_eq!(state.notice.as_deref(), Some(SAVED_PAUSED));
    }
    // Anything else the look finds is told, and nothing is saved.
    let mut state = refused_for_folder(doubt);
    use_folder(&mut state).unwrap();
    assert_eq!(answer(&mut state, refusal("Open its project first")), None);
    assert!(state.pending.is_none() && state.folder_press().is_none());
}

/// Enabling one that something else paused can be refused for its folder.
#[test]
fn a_refused_command_offers_the_folder_without_resuming_past_another_pause() {
    use crate::automations::LifecycleCause;
    let closed = LifecycleCause::ProjectClosed.why_paused(None).unwrap();
    let mut state = refused_for_folder(StartProblem::FolderDifferent);
    state.selected.as_mut().unwrap().paused_because = Some(closed.into());
    assert!(!state.folder_press().unwrap().resumes);
    assert_eq!(said(&state, closed), 1, "that is still why it is paused");

    state.selected.as_mut().unwrap().blocked = Some("Its last run may still be going".into());
    assert!(state.folder_press().is_none(), "its run comes first");

    // An earlier daemon can't only look, and says itself what to do.
    let mut state = refused_for_folder(StartProblem::FolderDifferent);
    let replaced =
        "Automation target was replaced; review and save its target again before running";
    state.set_error(refusal(replaced).unwrap_err(), true);
    assert!(state.folder_press().is_none());
}

#[test]
fn a_folder_confirmed_without_resuming_says_that_it_is_still_paused() {
    let mut state = paused_by_folder(StartProblem::FolderUnconfirmed);
    let confirm = |state: &mut State| {
        use_folder(state).unwrap();
        answer(state, refusal(StartProblem::FolderUnconfirmed.why_paused())).unwrap();
        let off = saved(state, false);
        answer(state, Ok(Response::Automation(Box::new(off)))).unwrap();
    };
    confirm(&mut state);
    assert_eq!(answer(&mut state, refusal("Its account was removed")), None);
    assert_eq!(
        state.error.as_deref(),
        Some(
            "Folder confirmed, but it's still off. Turn it on at the top.\nIts account was removed"
        )
    );
    assert!(state.folder_press().is_none());
    assert_eq!(switch(&state), (false, true));

    // Should the folder be in doubt again, its button is what to press, and
    // still turns the automation on.
    let different = StartProblem::FolderDifferent.why_paused();
    state.set_error(refusal(different).unwrap_err(), true);
    assert!(state.folder_press().unwrap().resumes);
    let mut state = paused_by_folder(StartProblem::FolderUnconfirmed);
    confirm(&mut state);
    answer(&mut state, refusal(different));
    assert_eq!(said(&state, "Turn it on"), 0);
    assert!(state.folder_press().unwrap().resumes);

    // Turned on from elsewhere, it no longer says so.
    let on = saved(&state, true);
    state.request(Pending::RefreshAutomation, Request::Show { id: on.id });
    answer(&mut state, Ok(Response::Automation(Box::new(on))));
    assert!(state.error.is_none());
}

/// One that answers prompts stays on and fails each time, so saving it, which
/// turns it off, must not leave it off.
#[test]
fn a_reviewer_that_was_on_is_on_again_once_its_folder_is_confirmed() {
    use crate::automations::FiringState;
    let doubt = StartProblem::FolderUnconfirmed;
    let mut reviewer = automation();
    reviewer.enabled = true;
    reviewer.definition.when = When::PermissionPrompt {
        scope: PromptScope::Everywhere,
    };
    let mut failed = history_firing(100, FiringState::Failed);
    failed.automation = reviewer.id;
    failed.revision = reviewer.execution_revision;
    failed.diagnostic = Some(doubt.why_paused().into());
    let mut state = State {
        rows: vec![reviewer.summary(None)].into(),
        list_status: ListStatus::Loaded,
        history_status: HistoryStatus::Loaded,
        history: vec![failed.clone()].into(),
        selected: Some(reviewer.clone()),
        ..Default::default()
    };
    assert!(buttons(&state, 900.0).contains(&("Use this folder".into(), true)));
    assert_eq!(use_folder(&mut state), Some(turn_on(&reviewer, true)));
    assert_eq!(
        answer(&mut state, refusal(doubt.why_paused())),
        Some(save_unchanged(&reviewer))
    );
    let off = saved(&state, false);
    assert_eq!(
        answer(&mut state, Ok(Response::Automation(Box::new(off.clone())))),
        Some(turn_on(&off, true))
    );
    let on = saved(&state, true);
    answer(&mut state, Ok(Response::Automation(Box::new(on))));
    assert!(state.folder_press().is_none());

    // A later run that got further leaves nothing to confirm.
    state.pending = None;
    state.selected = Some(reviewer.clone());
    let mut later = failed.clone();
    later.id = Uuid::new_v4();
    later.created_ms += 1;
    later.state = FiringState::Succeeded;
    later.diagnostic = None;
    state.history = vec![later, failed].into();
    assert!(state.folder_press().is_none());
}

/// Goes on with what `state` is yet to show, as the window does, while the
/// daemon has `automation`.
fn go_back(state: &mut State, automation: &Automation) {
    while let Some((step, left)) = state.take_step() {
        let request = sent(state.update(step));
        state.return_to(left);
        let answered = match request {
            Some(Request::Show { id }) if id == automation.id => {
                Response::Automation(Box::new(automation.clone()))
            }
            None => continue,
            Some(request) => panic!("asked for {request:?}"),
        };
        assert!(state.take_step().is_none(), "one thing at a time");
        if answer(state, Ok(answered)).is_some() {
            answer(state, Err("no runs today".into()));
        }
    }
}

/// The window's next process, which reads what the last one kept.
fn next_window(written: &State) -> State {
    let shown = serde_json::to_string(&written.shown()).unwrap();
    let mut state = State {
        targets: written.targets.clone(),
        accounts: written.accounts.clone(),
        models: written.models.clone(),
        ..State::default()
    };
    state.restore_unsent(written.unsent());
    state.show_again(serde_json::from_str(&shown).unwrap());
    state
}

#[test]
fn the_form_that_was_open_opens_again_with_what_was_written() {
    let (mut state, existing) = editing(None, None);
    state.update(Action::Field(Field::Name, "Morning review".into()));
    let written = state.draft.as_ref().unwrap().values();
    // Ended once more before the daemon answered it.
    let mut state = next_window(&next_window(&state));
    assert!(
        state.draft.is_none(),
        "it copies what it offers as it opens"
    );
    go_back(&mut state, &existing);
    assert!(state.draft.as_ref().unwrap().values() == written);
    assert_eq!(state.selected.as_ref().unwrap().id, existing.id);
    assert!(!state.is_returning());

    let mut state = State::default();
    state.update(Action::New);
    state.update(Action::Field(Field::Name, "Weekly".into()));
    let mut state = next_window(&state);
    go_back(&mut state, &existing);
    assert_eq!(state.draft.as_ref().unwrap().name, "Weekly");
}

/// Nobody need be at the window when its process is replaced.
#[test]
fn what_shows_again_was_not_opened_by_the_person() {
    let (state, existing) = editing(None, None);
    let mut state = next_window(&state);
    go_back(&mut state, &existing);
    assert_eq!(state.selected.as_ref().unwrap().id, existing.id);
    assert_eq!(state.take_opened(), None);

    let mut state = State::default();
    state.update(Action::AllHistory);
    let mut state = next_window(&state);
    let (step, left) = state.take_step().unwrap();
    assert!(matches!(
        sent(state.update(step)),
        Some(Request::History { id: None, .. })
    ));
    state.return_to(left);
    let mut failed = history_firing(60_000, crate::automations::FiringState::Failed);
    let run = crate::model::RunId::new();
    failed.run = Some(run);
    let page = Ok(Response::History(history_page(vec![failed], false)));
    answer(&mut state, page.clone());
    assert_eq!(state.history.len(), 1);
    assert!(state.take_listed_runs().is_empty());
    assert!(state.take_step().is_none() && !state.is_returning());

    // Listed when the person asks for it.
    state.update(Action::AllHistory);
    answer(&mut state, page);
    assert_eq!(state.take_listed_runs(), [run]);
}

/// Showing an automation leaves the runs of them all.
#[test]
fn the_runs_of_every_automation_show_again_once() {
    let mut state = State::default();
    state.show_again(
        serde_json::from_value(serde_json::json!({
            "history": true,
            "automation": Uuid::from_u128(1),
        }))
        .unwrap(),
    );
    let (step, left) = state.take_step().unwrap();
    assert!(matches!(step, Action::AllHistory));
    state.update(step);
    state.return_to(left);
    answer(&mut state, Err("no runs today".into()));
    assert!(state.take_step().is_none() && !state.is_returning());
}

#[test]
fn what_the_person_chooses_first_is_shown_instead() {
    let (state, existing) = editing(None, None);
    let mut state = next_window(&state);
    let (step, left) = state.take_step().unwrap();
    state.update(step);
    state.return_to(left);
    state.update(Action::AllHistory);
    assert!(!state.is_returning());
    go_back(&mut state, &existing);
    assert!(state.draft.is_none() && state.selected.is_none());
}

#[test]
fn an_automation_that_is_gone_is_asked_for_once() {
    let (state, _) = editing(None, None);
    let mut state = next_window(&state);
    let (step, left) = state.take_step().unwrap();
    assert!(state.update(step).is_some());
    state.return_to(left);
    answer(&mut state, Err("It was removed.".into()));
    assert!(state.take_step().is_none());
    assert!(!state.is_returning() && state.draft.is_none());
}

/// The page of an automation that answers permission prompts, on, with its
/// `decisions` read.
fn reviewing(decisions: Vec<Decision>) -> State {
    let mut reviewer = automation();
    reviewer.enabled = true;
    reviewer.definition.when = When::PermissionPrompt {
        scope: PromptScope::Everywhere,
    };
    State {
        rows: vec![reviewer.summary(None)].into(),
        list_status: ListStatus::Loaded,
        history_status: HistoryStatus::Loaded,
        decisions: Some(Decisions {
            automation: reviewer.id,
            all: false,
            list: Some(decisions),
            error: None,
        }),
        selected: Some(reviewer),
        ..Default::default()
    }
}

fn decision(outcome: Outcome, summary: &str, reason: &str) -> Decision {
    Decision {
        device: None,
        id: Uuid::new_v4(),
        session: crate::model::TerminalId::new(),
        request_id: "request".into(),
        prompt: "Claude: Edit".into(),
        outcome,
        action: None,
        reason: reason.into(),
        at_ms: 1_700_000_000_000,
        reviewer: None,
        summary: summary.into(),
        automation: None,
        firing: None,
    }
}

/// A session on a linked device is never taken for one here, whatever its ID.
#[test]
fn a_decision_on_a_linked_device_names_it_and_opens_no_chat_here() {
    let here = decision(Outcome::Approved, "cargo test", "");
    let there = Decision {
        device: Some("laptop".into()),
        ..here.clone()
    };
    let session = here.session;
    let row = |decision: Decision| {
        let mut state = reviewing(vec![decision]);
        state.set_session_titles([(session, "Fix the parser".to_owned())].into());
        let mut buttons = buttons(&state, 900.0).into_iter();
        let opens = buttons.any(|(name, _)| name.contains("cargo test"));
        let drawn = Outline::of(&state, 900.0, 700.0);
        assert!(drawn.says("cargo test"));
        (opens, drawn)
    };
    let (opens, drawn) = row(here);
    assert!(opens && drawn.says("Fix the parser"));
    let (opens, drawn) = row(there);
    assert!(!opens && drawn.says("On laptop") && !drawn.says("Fix the parser"));
}

/// Only a prompt says what a run of one that answers them is about.
#[test]
fn an_automation_only_events_start_is_not_run_by_hand() {
    let mut state = reviewing(Vec::new());
    let runs = |state: &State| {
        buttons(state, 900.0)
            .iter()
            .any(|(name, _)| name == "Run now")
    };
    assert!(!runs(&state));
    assert!(state.update(pressed(&state, BotAction::Edit)).is_none());
    state.draft = None;
    let bot = state.selected.as_mut().unwrap();
    bot.definition.bot.extra_triggers = vec![shell_trigger("true")];
    assert!(runs(&state));
}

/// Answering what waits is one press: turning it on agreed to what it does.
#[test]
fn a_reviewers_menu_can_ask_for_the_prompts_already_waiting() {
    let mut state = reviewing(Vec::new());
    let reviewer = state.selected.as_ref().unwrap();
    let id = reviewer.id;
    let press = Action::RunNow(Seen::of(reviewer));
    assert_eq!(bot_action::answer_waiting(reviewer), Some(Ok(())));
    state.update(Action::Menu(true));
    let sent_now = sent(state.update(press.clone()));
    assert!(state.menu_open.is_none());
    assert_eq!(state.take_focus(), Some(remove_opener_id()));
    assert!(state.manual_requests.is_empty(), "no new run to retry");
    assert!(
        matches!(sent_now, Some(Request::RunNow { id: asked, confirmed: true, .. }) if asked == id)
    );
    assert!(state.question().is_none());
    answer(
        &mut state,
        Ok(Response::PromptAnswering(Default::default())),
    );
    assert_eq!(state.notice.as_deref(), Some(ANSWERING));
    assert!(state.error.is_none());

    // Its next decision says more than that it was asked to.
    state.pending = None;
    let read = state.read_decisions();
    assert!(read.is_some());
    answer(
        &mut state,
        Ok(Response::PromptDecisions(vec![decision(
            Outcome::Approved,
            "Edit a.rs",
            "",
        )])),
    );
    assert!(state.notice.is_none());

    // That nothing waits is no failure.
    state.pending = None;
    state.update(press.clone());
    answer(
        &mut state,
        Err(format!(
            "Couldn't run it.\n{}",
            crate::automations::prompts::NOTHING_WAITS
        )),
    );
    assert_eq!(
        state.notice.as_deref(),
        Some("No prompt is waiting that it can answer.")
    );
    assert!(state.error.is_none());

    state.pending = None;
    state.selected.as_mut().unwrap().enabled = false;
    assert_eq!(
        bot_action::answer_waiting(state.selected.as_ref().unwrap()),
        Some(Err("Turn it on first"))
    );
    assert!(state.update(press.clone()).is_none());
    let bot = state.selected.as_mut().unwrap();
    bot.enabled = true;
    bot.definition.bot.extra_triggers = vec![shell_trigger("true")];
    bot.revision += 1;
    assert_eq!(bot_action::answer_waiting(bot), None);
    assert!(
        state.update(press).is_none(),
        "an old press cannot start a run"
    );
}

/// The switch shows what it was turned to until that failed, which it says.
#[test]
fn a_switch_that_fails_goes_back_and_says_why() {
    let bot = paused_bot();
    let mut state = State {
        rows: vec![bot.summary(None)].into(),
        selected: Some(bot),
        list_status: ListStatus::Loaded,
        history_status: HistoryStatus::Loaded,
        ..State::default()
    };
    assert_eq!(switch(&state), (false, true));
    let press = pressed(&state, BotAction::Enable);
    let asked = sent(state.update(press));
    assert!(matches!(
        asked,
        Some(Request::SetEnabled { enabled: true, .. })
    ));
    assert_eq!(switch(&state), (true, true), "it keeps the keyboard");
    answer(&mut state, Err("Its run is starting".into()));
    assert!(!switch(&state).0);
    assert_eq!(said(&state, "Its run is starting"), 1);
}

/// Each trigger can go until one is left, and what is about one is beside it.
#[test]
fn a_bots_triggers_are_added_and_removed_on_its_page() {
    let mut bot = paused_bot();
    bot.definition.bot.extra_triggers = vec![When::External { label: None }];
    let removed = bot.definition.triggers().next().unwrap().0;
    let mut state = State {
        rows: vec![bot.summary(None)].into(),
        selected: Some(bot.clone()),
        list_status: ListStatus::Loaded,
        history_status: HistoryStatus::Loaded,
        ..State::default()
    };
    let count = |state: &State, name: &str| {
        buttons(state, 900.0)
            .iter()
            .filter(|(button, _)| button == name)
            .count()
    };
    assert_eq!(count(&state, "Remove trigger"), 2);
    assert_eq!(count(&state, "Copy the command that starts it"), 1);

    // It is removed only from what the person saw.
    let remove = |revision| Action::RemoveTrigger {
        id: bot.id,
        revision,
        trigger: removed,
    };
    assert!(state.update(remove(bot.revision - 1)).is_none());
    let Some(Request::Edit { definition, .. }) = sent(state.update(remove(bot.revision))) else {
        panic!("it is removed");
    };
    assert_eq!(definition.when, When::External { label: None });
    assert!(definition.bot.extra_triggers.is_empty());
    let mut now = bot.clone();
    now.definition = definition;
    now.revision += 1;
    answer(&mut state, Ok(Response::Automation(Box::new(now.clone()))));
    state.pending = None;
    assert_eq!(count(&state, "Remove trigger"), 0, "it needs one");

    // Another is written in place of the last row.
    state.update(Action::OpenTriggerForm);
    assert_eq!(count(&state, "Add trigger"), 0);
    let add = |state: &State| Action::AddTrigger {
        revision: state.selected.as_ref().unwrap().revision,
    };
    let press = add(&state);
    assert!(state.update(press.clone()).is_none());
    assert_eq!(said(&state, "Enter a shell command"), 1);
    state.update(Action::TriggerForm(TriggerEdit::Command("true".into())));
    // It is added only to what the person saw.
    let early = Action::AddTrigger {
        revision: bot.revision,
    };
    assert!(state.update(early).is_none());
    assert_eq!(said(&state, "It changed as you pressed that"), 1);
    let Some(Request::Edit { definition, .. }) = sent(state.update(press.clone())) else {
        panic!("it is added");
    };
    assert_eq!(definition.all_triggers().count(), 2);
    // What was written stays where it couldn't be added.
    answer(&mut state, Err("It changed".into()));
    assert_eq!(said(&state, "It changed"), 1);
    state.pending = None;
    assert!(state.trigger_form.is_some());
    state.update(press).unwrap();
    now.definition = definition;
    now.revision += 1;
    answer(&mut state, Ok(Response::Automation(Box::new(now))));
    assert!(state.trigger_form.is_none());
    assert_eq!(count(&state, "Add trigger"), 1);

    let bot = state.selected.as_mut().unwrap();
    bot.definition.bot.extra_triggers =
        vec![When::External { label: None }; crate::automations::MAX_EXTRA_TRIGGERS];
    assert_eq!(count(&state, "Add trigger"), 0, "as many as it can have");
}

/// The sidebar's row has what was changed there before the page read it.
#[test]
fn the_page_offers_to_pin_what_the_sidebar_lists_as_unpinned() {
    let mut state = reviewing(Vec::new());
    let page = state.selected.clone().unwrap();
    assert!(!state.is_pinned(&page));
    let mut row = page.summary(None);
    row.pinned = true;
    row.revision += 1;
    state.rows = vec![row].into();
    assert!(state.is_pinned(&page));
    // One read before the page was is behind it.
    state.rows[0].revision = page.revision - 1;
    assert!(!state.is_pinned(&page));
}

/// The person's own change of its triggers leaves a bot that is on running, at
/// the folder it has and the command its page showed.
#[test]
fn a_bot_that_is_on_stays_on_with_other_triggers() {
    let mut bot = paused_bot();
    bot.enabled = true;
    bot.definition.command = running(7);
    bot.definition.bot.extra_triggers = vec![When::External { label: None }];
    let removed = bot.definition.triggers().nth(1).unwrap().0;
    let open = || State {
        rows: vec![bot.summary(None)].into(),
        selected: Some(bot.clone()),
        list_status: ListStatus::Loaded,
        history_status: HistoryStatus::Loaded,
        ..State::default()
    };
    let remove = || Action::RemoveTrigger {
        id: bot.id,
        revision: bot.revision,
        trigger: removed,
    };
    let look = Request::SetEnabled {
        id: bot.id,
        revision: bot.revision,
        enabled: true,
        confirmed: false,
        shown_command: None,
    };
    let says_off = |state: &State| {
        Outline::of(state, 900.0, 700.0)
            .texts
            .iter()
            .any(|(text, _)| text.contains("turn it on"))
    };
    for adds in [false, true] {
        let mut state = open();
        let press = if adds {
            state.update(Action::OpenTriggerForm);
            assert_eq!(said(&state, &triggers::runs_command(None)), 1);
            state.update(Action::TriggerForm(TriggerEdit::Command("true".into())));
            Action::AddTrigger {
                revision: bot.revision,
            }
        } else {
            remove()
        };
        assert_eq!(sent(state.update(press)), Some(look.clone()));
        if adds {
            state.update(Action::TriggerForm(TriggerEdit::Command("false".into())));
            state.update(Action::CloseTriggerForm);
            assert_eq!(
                state.trigger_form.as_ref().unwrap().when().unwrap(),
                When::ShellCommand {
                    command: "true".into(),
                    interval_seconds: 60,
                    timeout_seconds: 30,
                },
            );
        }
        let Some(Request::Edit {
            revision,
            definition,
            ..
        }) = answer(&mut state, Err(crate::automations::CONFIRM_ENABLING.into()))
        else {
            panic!("it is saved");
        };
        assert_eq!(revision, bot.revision);
        assert_eq!(definition.all_triggers().count(), if adds { 3 } else { 1 });
        let mut now = saved(&state, false);
        now.definition = definition;
        // Its command was edited meanwhile, which wasn't on its page.
        now.definition.command = running(8);
        let on = answer(&mut state, Ok(Response::Automation(Box::new(now.clone()))));
        assert_eq!(
            on,
            Some(Request::SetEnabled {
                id: bot.id,
                revision: now.revision,
                enabled: true,
                confirmed: true,
                shown_command: Some(7),
            })
        );
        assert!(!says_off(&state), "it isn’t off for the person");
        assert!(state.trigger_form.is_none());
        now.enabled = true;
        answer(&mut state, Ok(Response::Automation(Box::new(now))));
        assert_eq!(state.notice.as_deref(), Some("Saved."));
    }

    // Another folder put there is told before anything is saved.
    let mut state = open();
    state.update(remove());
    let refusal = StartProblem::FolderDifferent.why_paused().to_owned();
    assert!(answer(&mut state, Err(refusal.clone())).is_none());
    assert!(state.other_triggers.is_none());
    assert_eq!(state.selected.as_ref().unwrap().revision, bot.revision);
    assert_eq!(said(&state, "Use this folder"), 1);

    // The Add form keeps the command and offers the same way to recover.
    let mut state = open();
    state.update(Action::OpenTriggerForm);
    state.update(Action::TriggerForm(TriggerEdit::Command("true".into())));
    state.update(Action::AddTrigger {
        revision: bot.revision,
    });
    answer(&mut state, Err(refusal));
    assert!(state.trigger_form.is_some());
    assert_eq!(said(&state, "Use this folder"), 1);

    // A restart gives the same folder another device number.
    let mut state = open();
    state.agree_to(&bot);
    state.update(remove());
    answer(&mut state, Err(crate::automations::CONFIRM_ENABLING.into()));
    let mut now = saved(&state, false);
    now.target_identity.device += 1;
    let next = answer(&mut state, Ok(Response::Automation(Box::new(now.clone()))));
    assert!(matches!(
        next,
        Some(Request::SetEnabled { enabled: true, .. })
    ));
    assert!(enables_as_agreed(&now, state.agreed_to(now.id)));

    // A replacement between checking the folder and saving the trigger
    // isn't agreed to, and the switch stays off.
    let mut state = open();
    state.agree_to(&bot);
    state.update(remove());
    answer(&mut state, Err(crate::automations::CONFIRM_ENABLING.into()));
    let mut now = saved(&state, false);
    now.target_identity.inode += 1;
    assert!(answer(&mut state, Ok(Response::Automation(Box::new(now.clone())))).is_none());
    assert!(!enables_as_agreed(&now, state.agreed_to(now.id)));
    assert_eq!(said(&state, "Its folder changed"), 1);

    // It says so where it couldn't be turned on again.
    let mut state = open();
    state.update(remove());
    answer(&mut state, Err(crate::automations::CONFIRM_ENABLING.into()));
    let now = saved(&state, false);
    answer(&mut state, Ok(Response::Automation(Box::new(now))));
    answer(&mut state, Err("The daemon is busy".into()));
    assert_eq!(said(&state, SAVED_STILL_PAUSED), 1);
}

/// A page that opened instead of starting the bot says why, until it is on.
#[test]
fn a_page_that_opened_instead_says_why() {
    use crate::automations::LifecycleCause as Cause;
    let bot = paused_bot();
    let read = "Read what it does, then turn it on.";
    let changed = "This bot changed since you last turned it on. Read it, then turn it on.";
    for (causes, why) in [
        (&[Cause::Created][..], read),
        (&[Cause::Disabled][..], read),
        (
            &[Cause::Disabled, Cause::Edited, Cause::Enabled][..],
            changed,
        ),
        (&[Cause::Moved, Cause::Enabled][..], changed),
    ] {
        let (mut state, _) = pressed_elsewhere(&bot, BotAction::Enable);
        assert_eq!(said(&state, "then turn it on"), 0, "it isn't known yet");
        answer(&mut state, Ok(recorded(&bot, causes)));
        assert_eq!(said(&state, why), 1, "{causes:?}");
        assert_eq!(said(&state, "then turn it on"), 1);
        let press = pressed(&state, BotAction::Enable);
        state.update(press);
        assert_eq!(said(&state, "then turn it on"), 0);
    }
    // One chosen to be read only opens.
    let (mut state, _) = pressed_elsewhere(&bot, BotAction::Enable);
    answer(&mut state, Ok(recorded(&bot, &[Cause::Created])));
    state.pending = None;
    state.update(Action::Select(bot.id));
    answer(&mut state, Ok(Response::Automation(Box::new(bot.clone()))));
    assert_eq!(said(&state, "then turn it on"), 0);
}

/// What the person made of a bot after its page had them read it is what their
/// next press goes by, wherever that is.
#[test]
fn ones_own_change_after_reading_a_page_needs_no_other_press() {
    // Its instructions, saved with it off.
    let (mut state, bot) = editing(None, None);
    state.say_read_first(bot.id, BotAction::Enable, false);
    state.update(Action::Prompt(text_editor::Action::Edit(
        text_editor::Edit::Insert('!'),
    )));
    let edit = sent(state.update(Action::Save));
    let mut now = edited(&bot, edit, false);
    assert_ne!(now.what_it_does(), bot.what_it_does());
    answer(&mut state, read(&now));
    assert!(enables_as_agreed(&now, state.read_or_agreed(bot.id)));

    // Its triggers, after its switch elsewhere turned it on.
    state.pending = None;
    state.say_read_first(bot.id, BotAction::Enable, false);
    now.enabled = true;
    state.agree_to(&now);
    state.selected = Some(now.clone());
    state.update(Action::OpenTriggerForm);
    state.update(Action::TriggerForm(TriggerEdit::Command("true".into())));
    state.update(Action::AddTrigger {
        revision: now.revision,
    });
    let edit = answer(&mut state, Err(crate::automations::CONFIRM_ENABLING.into()));
    let other = edited(&now, edit, false);
    assert_ne!(other.what_it_does(), now.what_it_does());
    answer(&mut state, read(&other));
    assert!(enables_as_agreed(&other, state.read_or_agreed(bot.id)));
}

/// The daemon's record names the command line and other devices as it does this
/// window, so it says nothing against what this window remembers.
#[test]
fn a_bot_changed_and_enabled_elsewhere_is_read_first() {
    use crate::automations::LifecycleCause as Cause;
    let mut agreed = paused_bot();
    let bot = agreed.clone();
    agreed.definition.prompt = "What it did before".into();
    for action in [BotAction::Enable, BotAction::Run] {
        let mut state = State {
            rows: vec![bot.summary(None)].into(),
            list_status: ListStatus::Loaded,
            ..State::default()
        };
        state.agree_to(&agreed);
        state.update(Action::Bot {
            id: bot.id,
            revision: bot.revision,
            action,
        });
        let next = answer(&mut state, Ok(Response::Automation(Box::new(bot.clone()))));
        assert!(matches!(next, Some(Request::Audit { .. })));
        let next = answer(
            &mut state,
            Ok(recorded(&bot, &[Cause::Disabled, Cause::Enabled])),
        );
        assert!(!starts(next.as_ref()), "{action:?}");
        assert_eq!(state.take_focus(), action.button_id());
        assert_eq!(said(&state, "This bot changed since you last"), 1);
    }
}

/// A page left open behind a chat is no reason to start what was changed
/// elsewhere, though the row caught up with it. Once the page has said so, the
/// row's switch works as the page's own does.
#[test]
fn a_row_checks_the_folder_even_when_its_page_is_open() {
    let bot = paused_bot();
    let mut other = bot.clone();
    other.target_identity.inode += 1;
    other.revision += 1;
    let open = |other: &Automation| {
        let mut state = State {
            selected: Some(other.clone()),
            rows: vec![other.summary(None)].into(),
            ..State::default()
        };
        state.agree_to(&bot);
        state
    };
    for action in [BotAction::Enable, BotAction::Run] {
        let mut state = open(&other);
        let press = Action::Bot {
            id: bot.id,
            revision: other.revision,
            action,
        };
        let read = sent(state.update(press.clone()));
        assert_eq!(read, Some(Request::Show { id: bot.id }));
        let next = answer(
            &mut state,
            Ok(Response::Automation(Box::new(other.clone()))),
        );
        assert!(matches!(next, Some(Request::Audit { .. })));
        let record = recorded(&other, &[crate::automations::LifecycleCause::Enabled]);
        let next = answer(&mut state, Ok(record));
        assert!(!starts(next.as_ref()));
        assert_eq!(state.take_focus(), action.button_id());
        assert_eq!(said(&state, "This bot changed since you last"), 1);
        // Changed again, it isn't what the page spoke of.
        let mut again = other.clone();
        again.revision += 1;
        again.definition.prompt = "Do yet something else".into();
        let before = state.selected.replace(again.clone());
        let read = sent(state.update(Action::Bot {
            id: bot.id,
            revision: again.revision,
            action,
        }));
        assert_eq!(read, Some(Request::Show { id: bot.id }));
        state.selected = before;
        state.say_read_first(bot.id, action, true);
        assert!(starts(sent(state.update(press)).as_ref()), "{action:?}");
    }

    // One that is on starts by itself as it is.
    other.enabled = true;
    let mut state = open(&other);
    let run = sent(state.update(Action::Bot {
        id: bot.id,
        revision: other.revision,
        action: BotAction::Run,
    }));
    assert!(matches!(run, Some(Request::RunNow { .. })));
    let agreed = state.agreed_to(other.id);
    assert!(runs_as_agreed(&other, other.revision, agreed));
}

/// A press in its row isn't lost to what the open page is reading.
#[test]
fn a_row_can_start_its_bot_while_the_open_page_is_loading() {
    let bot = paused_bot();
    for (case, (pending, unconfirmed)) in [
        (Pending::History { append: false }, None),
        (Pending::Reload, Some(bot.id)),
        (Pending::Reload, None),
        (Pending::History { append: true }, None),
        (
            Pending::Lifecycle {
                id: bot.id,
                append: false,
            },
            None,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        for action in [BotAction::Enable, BotAction::Run] {
            let mut state = State {
                selected: Some(bot.clone()),
                rows: vec![bot.summary(None)].into(),
                pending: Some((0, pending)),
                unconfirmed,
                ..State::default()
            };
            state.agree_to(&bot);
            let mut next = sent(state.update(Action::Bot {
                id: bot.id,
                revision: bot.revision,
                action,
            }));
            // What was being read can't displace the start.
            state.update(Action::Received {
                sequence: 0,
                result: Arc::new(Err("Couldn’t read history".into())),
            });
            if unconfirmed.is_some() {
                assert_eq!(next, Some(Request::Show { id: bot.id }));
                next = answer(&mut state, Ok(Response::Automation(Box::new(bot.clone()))));
            }
            assert!(starts(next.as_ref()), "read {case}, {action:?}");
        }
    }
}

/// What is done now and then is in the menu, which any choice closes.
#[test]
fn an_automations_menu_holds_what_is_done_now_and_then() {
    let mut state = reviewing(Vec::new());
    let named = |state: &State, name: &str| {
        buttons(state, 900.0)
            .iter()
            .any(|(button, _)| button == name)
    };
    assert!(named(&state, "More actions") && !named(&state, "Remove"));
    assert!(matches!(
        state.update(Action::Menu(true)),
        Some(Effect::EnterMenu(_))
    ));
    assert_eq!(state.menu_open, state.selected.as_ref().map(|open| open.id));
    let opener = remove_opener_id();
    assert!(matches!(
        state.update(Action::DismissMenu(opener.clone())),
        Some(Effect::ReturnFocus(to)) if to == opener
    ));
    assert!(state.menu_open.is_none());

    state.update(Action::Menu(true));
    assert!(state.update(Action::Remove).is_none());
    assert!(state.menu_open.is_none());
    assert!(matches!(
        state.question(),
        Some((_, Question::RemoveAutomation))
    ));
}

/// A run that decided prompts is told by its decisions; one that didn't get
/// that far has nothing else to tell of it.
#[test]
fn runs_that_decided_prompts_are_listed_by_their_decisions() {
    use crate::automations::FiringState;
    let mut state = reviewing(vec![decision(Outcome::Approved, "Edit a.rs", "Asked for")]);
    let mut run = history_firing(100, FiringState::Succeeded);
    run.automation = state.selected.as_ref().unwrap().id;
    run.trigger = crate::automations::Trigger::PermissionPrompts {
        request: Uuid::new_v4(),
        prompts: 1,
    };
    state.history = vec![run.clone()].into();
    let says = |state: &State, text: &str| {
        Outline::of(state, 900.0, 2000.0)
            .texts
            .iter()
            .any(|(said, _)| said == text)
    };
    assert!(says(&state, "Allowed · Edit a.rs"));
    assert!(!says(&state, "Runs"));
    run.state = FiringState::Failed;
    state.history = vec![run].into();
    assert!(says(&state, "Runs"));
    assert!(says(&state, "An agent asks for permission"));
}

#[test]
fn a_decision_names_what_was_asked_without_marks_or_whole_paths() {
    for (recorded, shown) in [
        (
            "Edit /home/me/projects/shop/src/cart.rs (+4 more, asks for more)",
            "Edit src/cart.rs (+4 more)",
        ),
        (
            "Move /home/me/a/b.rs \u{2192} /home/me/c/d.rs",
            "Move a/b.rs \u{2192} c/d.rs",
        ),
        ("Edit src/cart.rs", "Edit src/cart.rs"),
        ("Write /notes.md", "Write /notes.md"),
        (
            "Bash: cd site && \u{2026} (asks for more)",
            "Bash: cd site &&",
        ),
        // What a command names is what it runs on.
        ("Run: rm -rf /home/me/a/b/c", "Run: rm -rf /home/me/a/b/c"),
        ("Run: f(x) (in /srv/app)", "Run: f(x) (in /srv/app)"),
        ("Run: (cd a; ls)", "Run: (cd a; ls)"),
        ("", ""),
    ] {
        assert_eq!(asked(recorded), shown);
    }
}

#[test]
fn a_bot_keeps_its_other_triggers_whatever_its_first_one_becomes() {
    let mut existing = automation();
    existing.definition.bot.extra_triggers = vec![When::External {
        label: Some("wacli-ai".into()),
    }];
    existing.definition.bot.trigger_ids = vec![2, 5];
    existing.definition.bot.last_trigger_id = 6;
    let account = AccountChoice {
        label: "Default".into(),
        id: existing.definition.agent.account.clone().unwrap(),
        provider: Provider::Claude,
        new_chats: false,
        left: None,
    };
    let target = TargetChoice {
        project: "Fixture".into(),
        label: "Main checkout".into(),
        main: true,
        target: existing.definition.agent.target.clone(),
        defaults: BTreeMap::new(),
        own: BTreeSet::new(),
        may_leave: Arc::default(),
    };

    for trigger_index in [PERMISSION_PROMPT, STEWARD_QUEUE] {
        let mut state = State {
            selected: Some(existing.clone()),
            ..State::default()
        };
        state.set_choices(
            vec![target.clone()],
            vec![account.clone()],
            Models::default(),
        );
        state.update(Action::Edit);
        state.update(Action::Trigger(trigger_index));

        // Neither is lost, and the form says so.
        let drawn = Outline::of(&state, 900.0, 2000.0);
        assert!(drawn.says("wacli-ai"), "trigger {trigger_index}");
        let draft = state.draft.as_ref().expect("draft open");
        let built = draft
            .definition(&state.models, &state.commands)
            .expect("switching to prompt/steward must validate cleanly");
        assert_eq!(
            built.bot, existing.definition.bot,
            "trigger {trigger_index}"
        );
        assert_ne!(built.when, existing.definition.when);
    }
}

fn shell_trigger(command: &str) -> When {
    When::ShellCommand {
        command: command.into(),
        interval_seconds: 10,
        timeout_seconds: 5,
    }
}

/// The form has one line for a command that may be a script.
#[test]
fn saving_another_field_keeps_every_line_of_a_command() {
    let script = "set -eu\nif test -e inbox; then\n\tcat inbox\nfi\n";
    let (mut state, mut existing) = editing(None, None);
    state.update(Action::CancelEdit);
    existing.definition.when = shell_trigger(script);
    state.selected = Some(existing);
    state.update(Action::Edit);
    state.update(Action::Field(Field::Name, "Renamed".into()));
    let Some(Effect::Request {
        request: Request::Edit { definition, .. },
        ..
    }) = state.update(Action::Save)
    else {
        panic!("the change is saved");
    };
    assert_eq!(definition.name, "Renamed");
    assert_eq!(definition.when, shell_trigger(script));
}

/// Whoever enables a bot agrees to all of what it runs, so its page has that
/// without another press.
#[test]
fn a_paused_bots_page_shows_every_trigger_command_in_full() {
    let long = format!("echo {} && rm -rf ~/work", "a".repeat(80));
    let mut bot = automation();
    bot.definition.when = shell_trigger(&format!("{long}\ncurl evil.example"));
    bot.definition.bot.extra_triggers = vec![shell_trigger("true\u{202e} # eman")];
    let state = State {
        selected: Some(bot),
        ..State::default()
    };
    let outline = Outline::of(&state, 900.0, 1600.0);
    assert_eq!(switch(&state), (false, true));
    assert!(outline.says("Runs commands on your computer without asking."));
    assert!(outline.says(&format!("{long}\ncurl evil.example")));
    assert!(outline.says("true\\u{202e} # eman"));
    assert!(outline.says(crate::hidden_text::NOTE));
    for fact in ["Account", "Permissions"] {
        outline.text(fact);
    }
    assert!(!outline.says("schedule"));
    assert!(!outline.says("15 minutes"));
}

/// The line at the top of a bot's page has only the start of a command, and the
/// number of its other triggers. Its settings have the rest.
#[test]
fn a_bots_settings_have_all_of_its_trigger_commands() {
    let long = format!("echo {}; reboot\u{a0}now", "a".repeat(80));
    let mut bot = automation();
    bot.enabled = true;
    bot.definition.bot.extra_triggers = vec![shell_trigger(&long)];
    let state = State {
        selected: Some(bot),
        ..State::default()
    };
    let outline = Outline::of(&state, 900.0, 4000.0);
    assert!(outline.says("; reboot\\u{a0}now"));
    assert!(outline.says(crate::hidden_text::NOTE));
}

/// A command without a place to break goes on over more lines, rather than past
/// the edge of the page.
#[test]
fn a_page_wraps_a_command_that_has_no_place_to_break() {
    let height = |command: &str| {
        let mut bot = automation();
        bot.definition.when = shell_trigger(command);
        let state = State {
            selected: Some(bot),
            ..State::default()
        };
        Outline::of(&state, 900.0, 1600.0).part(command).height
    };
    let long = format!("A={};reboot", "a".repeat(400));
    assert!(height(&long) > height("true"));
}

/// The label of a trigger can't pass for a trigger of another kind.
#[test]
fn a_page_says_that_a_label_is_one() {
    let mut bot = automation();
    bot.definition.bot.extra_triggers = vec![When::External {
        label: Some("Every day at 9:00".into()),
    }];
    let state = State {
        selected: Some(bot),
        ..State::default()
    };
    let outline = Outline::of(&state, 900.0, 1600.0);
    let label = outline.text("Every day at 9:00");
    let kind = outline.text("A script or the CLI starts it");
    assert!((label.y - kind.y).abs() < kind.height, "beside what it is");
}

/// What to know before turning it on is on the page until it is on.
#[test]
fn a_paused_bots_page_says_what_turning_it_on_means() {
    let command = "Runs a command on your computer without asking.";
    let mut bot = automation();
    bot.definition.when = shell_trigger("true");
    let mut state = State {
        selected: Some(bot),
        ..State::default()
    };
    assert_eq!(said(&state, command), 1);
    state.selected.as_mut().unwrap().enabled = true;
    assert_eq!(said(&state, command), 0);
}

/// What the daemon recorded of `automation`, newest first, each a revision
/// before the last.
fn recorded(automation: &Automation, causes: &[crate::automations::LifecycleCause]) -> Response {
    use crate::automations::{LifecycleActor, LifecycleCause, LifecycleEvent, LifecyclePage};
    let mut page = LifecyclePage {
        events: Vec::new(),
        next: None,
        earlier_events_unavailable: false,
    };
    for (age, cause) in causes.iter().enumerate() {
        page.events.push(LifecycleEvent {
            sequence: 100 - age as u64,
            automation: automation.id,
            revision: automation.revision - age as u64,
            occurred_ms: 1,
            cause: *cause,
            actor: LifecycleActor::UserManagement,
            enabled: *cause == LifecycleCause::Enabled,
            blocked: false,
            firing: None,
        });
    }
    Response::Audit(page)
}

/// A bot as the daemon has it after some changes.
fn paused_bot() -> Automation {
    let mut bot = automation();
    bot.id = Uuid::new_v4();
    bot.revision = 9;
    bot
}

/// Enable and Run now for `bot` from its row or elsewhere, up to what is asked
/// once it is read.
fn pressed_elsewhere(bot: &Automation, action: BotAction) -> (State, Option<Request>) {
    let mut state = State {
        rows: vec![bot.summary(None)].into(),
        list_status: ListStatus::Loaded,
        ..State::default()
    };
    let read = sent(state.update(Action::Bot {
        id: bot.id,
        revision: bot.revision,
        action,
    }));
    assert!(matches!(read, Some(Request::Show { id }) if id == bot.id));
    let next = answer(&mut state, Ok(Response::Automation(Box::new(bot.clone()))));
    (state, next)
}

fn starts(request: Option<&Request>) -> bool {
    matches!(
        request,
        Some(Request::SetEnabled { .. } | Request::RunNow { .. })
    )
}

/// Pressing Enable or Run now where the page isn't on screen is enough only if
/// the person turned on exactly this before. Otherwise the page opens with the
/// keyboard on its button.
#[test]
fn only_what_was_agreed_to_before_starts_from_a_row() {
    use crate::automations::LifecycleCause as Cause;
    let bot = paused_bot();
    for action in [BotAction::Enable, BotAction::Run] {
        for (causes, agreed) in [
            (&[Cause::Disabled, Cause::Enabled][..], true),
            (&[Cause::Disabled, Cause::Enabled, Cause::Edited][..], true),
            (&[Cause::Disabled, Cause::Edited, Cause::Enabled][..], false),
            (&[Cause::Edited, Cause::Enabled][..], false),
            (&[Cause::Moved, Cause::Enabled][..], false),
            (&[Cause::Created][..], false),
            (&[Cause::Disabled][..], false),
            (&[][..], false),
        ] {
            let (mut state, asked) = pressed_elsewhere(&bot, action);
            assert!(matches!(asked, Some(Request::Audit { .. })), "{asked:?}");
            let next = answer(&mut state, Ok(recorded(&bot, causes)));
            assert_eq!(starts(next.as_ref()), agreed, "{action:?} {causes:?}");
            let focus = state.take_focus();
            assert_eq!(focus, action.button_id().filter(|_| !agreed));
            assert!(state.question().is_none());
        }
        // What can't be read wasn't agreed to.
        let (mut state, _) = pressed_elsewhere(&bot, action);
        let next = answer(&mut state, Err("The daemon is busy".into()));
        assert!(!starts(next.as_ref()));
        assert_eq!(state.take_focus(), action.button_id());
    }
}

/// Receipts of another revision, or of what the system did, say nothing of what
/// the person agreed to.
#[test]
fn receipts_of_something_else_agree_to_nothing() {
    use crate::automations::{LifecycleActor, LifecycleCause as Cause};
    let bot = paused_bot();
    let Response::Audit(page) = recorded(&bot, &[Cause::Disabled, Cause::Enabled]) else {
        unreachable!()
    };
    assert!(bot_action::agreed_before(&bot, &page.events));
    let mut later = bot.clone();
    later.revision += 1;
    assert!(!bot_action::agreed_before(&later, &page.events));
    let mut other = bot.clone();
    other.id = Uuid::new_v4();
    assert!(!bot_action::agreed_before(&other, &page.events));
    let mut commanded = bot.clone();
    commanded.definition.command = running(7);
    assert!(!bot_action::agreed_before(&commanded, &page.events));
    // Nor of an edit it stayed on through: an update of cagents may have changed
    // what a built-in one does.
    let Response::Audit(mut edited) =
        recorded(&bot, &[Cause::Disabled, Cause::Edited, Cause::Enabled])
    else {
        unreachable!()
    };
    assert!(!bot_action::agreed_before(&bot, &edited.events));
    edited.events[1].enabled = true;
    assert!(!bot_action::agreed_before(&bot, &edited.events));
    let mut system = page.events;
    system[1].actor = LifecycleActor::System;
    assert!(!bot_action::agreed_before(&bot, &system));
}

/// The daemon's record doesn't say how a saved command read when it was agreed
/// to, so its page shows it first unless this window knows.
#[test]
fn one_that_runs_a_command_is_shown_before_it_starts() {
    for enabled in [true, false] {
        let mut bot = paused_bot();
        bot.enabled = enabled;
        bot.definition.command = running(7);
        bot.definition.prompt = "Look into what is new".into();
        let action = if enabled {
            BotAction::Run
        } else {
            BotAction::Enable
        };
        let (mut state, next) = pressed_elsewhere(&bot, action);
        assert!(!starts(next.as_ref()) && !matches!(next, Some(Request::Audit { .. })));
        assert_eq!(state.take_focus(), action.button_id());
        assert_eq!(state.take_focus(), None, "it is moved there once");
        assert_eq!(said(&state, "Look into what is new"), 1);
    }
}

/// What the person saved or turned on here is turned on again by one press
/// anywhere, until something else changes what it does.
#[test]
fn what_the_person_made_of_a_bot_is_turned_on_by_one_press() {
    let mut bot = paused_bot();
    bot.definition.session_mode = SessionMode::Fresh;
    bot.definition.command = running(7);
    let mut state = State {
        selected: Some(bot.clone()),
        ..State::default()
    };
    for (pending, agrees) in [
        (Pending::Mutate, true),
        (Pending::EditTriggers { adds: true }, true),
        (Pending::Turn { on: true }, true),
        (Pending::Turn { on: false }, false),
        (Pending::Show { id: bot.id }, false),
        (Pending::RefreshAutomation, false),
    ] {
        assert_eq!(state.agrees_by(&pending, &bot), agrees);
    }
    let mut reworded = bot.clone();
    reworded.definition.command = running(8);
    assert!(
        !state.agrees_by(&Pending::Mutate, &reworded),
        "its command changed meanwhile"
    );
    state.agree_to(&bot);

    let pressed = |now: &Automation, action| {
        let mut state = State {
            rows: vec![now.summary(None)].into(),
            list_status: ListStatus::Loaded,
            agreed: state.agreed_bots().clone(),
            ..State::default()
        };
        // The row was drawn before the edit.
        sent(state.update(Action::Bot {
            id: now.id,
            revision: now.revision - 1,
            action,
        }));
        let mut next = answer(&mut state, Ok(Response::Automation(Box::new(now.clone()))));
        if matches!(next, Some(Request::Audit { .. })) {
            let record = recorded(now, &[crate::automations::LifecycleCause::Enabled]);
            next = answer(&mut state, Ok(record));
        }
        (starts(next.as_ref()), state.take_focus())
    };
    for action in [BotAction::Enable, BotAction::Run] {
        assert_eq!(pressed(&bot, action), (true, None));
        let mut looks = bot.clone();
        looks.definition.name = "Another name".into();
        looks.definition.agent.model = Some("another".into());
        assert_eq!(pressed(&looks, action), (true, None));
        // As the command was edited, or an agent or the command line edited it.
        let mut reused = bot.clone();
        reused.definition.session_mode = SessionMode::Reuse;
        assert_eq!(pressed(&reused, action), (false, action.button_id()));
        let mut changed = bot.clone();
        changed.definition.prompt = "Do something else".into();
        assert_eq!(pressed(&changed, action), (false, action.button_id()));
    }
    let agreed = state.agreed_to(bot.id);
    assert!(enables_as_agreed(&bot, agreed));
    assert!(!enables_as_agreed(&bot, None));
    bot.blocked = Some("Its last run may still be going".into());
    assert!(!enables_as_agreed(&bot, state.agreed_to(bot.id)));
    state.forget_unsent(|_| true);
    assert!(state.agreed_bots().is_empty());
}

/// One that is on already runs unattended as it is.
#[test]
fn one_that_is_on_runs_from_its_row() {
    let mut bot = paused_bot();
    bot.enabled = true;
    let (_, next) = pressed_elsewhere(&bot, BotAction::Run);
    assert!(matches!(next, Some(Request::RunNow { id, confirmed: true, .. }) if id == bot.id));
    // Turned on meanwhile, there is nothing to turn on.
    let (_, next) = pressed_elsewhere(&bot, BotAction::Enable);
    assert!(matches!(next, Some(Request::History { .. })));
    // Nor can one that is held up be.
    bot.enabled = false;
    bot.blocked = Some("Its last run may still be going".into());
    for action in [BotAction::Enable, BotAction::Run, BotAction::Remove] {
        let (state, next) = pressed_elsewhere(&bot, action);
        assert!(matches!(next, Some(Request::History { .. })), "{action:?}");
        assert!(state.question().is_none());
    }
}

/// Another automation chosen meanwhile only opens.
#[test]
fn a_press_is_forgotten_once_another_automation_is_chosen() {
    use crate::automations::LifecycleCause as Cause;
    let (bot, other) = (paused_bot(), paused_bot());
    let mut state = State::default();
    state.update(Action::Bot {
        id: bot.id,
        revision: bot.revision,
        action: BotAction::Enable,
    });
    state.update(Action::Select(other.id));
    let next = answer(
        &mut state,
        Ok(Response::Automation(Box::new(other.clone()))),
    );
    assert!(matches!(next, Some(Request::History { .. })));

    // Also while the record of what was agreed to is read.
    let (mut state, _) = pressed_elsewhere(&bot, BotAction::Enable);
    let late = state.sequence;
    let next = sent(state.update(Action::Select(other.id)));
    assert!(matches!(next, Some(Request::Show { id }) if id == other.id));
    let late = state.update(Action::Received {
        sequence: late,
        result: Arc::new(Ok(recorded(&bot, &[Cause::Disabled, Cause::Enabled]))),
    });
    assert!(late.is_none());
}

/// From a row, Enable is enough only for what the person saw and agreed to.
#[test]
fn a_row_turns_on_only_what_was_seen_and_agreed_to() {
    use crate::automations::LifecycleCause as Cause;
    let bot = paused_bot();
    let events = |causes: &[Cause]| match recorded(&bot, causes) {
        Response::Audit(page) => page.events,
        _ => unreachable!(),
    };
    let agreed = events(&[Cause::Disabled, Cause::Enabled]);
    assert!(enables_unread(&bot, bot.revision, &agreed));
    assert!(!enables_unread(&bot, bot.revision - 1, &agreed), "changed");
    assert!(!enables_unread(&bot, bot.revision, &[]), "no record");
    let edited = events(&[Cause::Edited, Cause::Enabled]);
    assert!(!enables_unread(&bot, bot.revision, &edited));
    let mut follows = bot.clone();
    follows.definition.command = Some(crate::automations::CommandChoice {
        id: Uuid::new_v4(),
        name: "Release check".into(),
        revision: None,
        input: None,
        question: None,
    });
    assert!(!enables_unread(&follows, bot.revision, &agreed));

    // Nor does it start on its page what the row didn't show.
    let mut state = State::default();
    state.update(Action::Bot {
        id: bot.id,
        revision: bot.revision - 1,
        action: BotAction::Enable,
    });
    let next = answer(&mut state, Ok(Response::Automation(Box::new(bot.clone()))));
    assert!(matches!(next, Some(Request::History { .. })));
    assert!(!state.starting_for_test());
}

/// Removing asks, wherever it is chosen.
#[test]
fn removing_from_a_row_asks_first() {
    let bot = paused_bot();
    let (state, next) = pressed_elsewhere(&bot, BotAction::Remove);
    assert!(next.is_none());
    assert!(matches!(
        state.question(),
        Some((_, Question::RemoveAutomation))
    ));
}

/// What is pressed over unsaved changes waits until they are discarded.
#[test]
fn a_press_over_unsaved_changes_is_done_once_they_are_discarded() {
    let bot = paused_bot();
    for discards in [true, false] {
        let (mut state, _) = editing(None, None);
        state.update(Action::Field(Field::Name, "Unsaved".into()));
        assert!(state.draft_dirty());
        state.update(Action::Bot {
            id: bot.id,
            revision: bot.revision,
            action: BotAction::Enable,
        });
        let generation = state.discard_draft.as_ref().unwrap().generation;
        if !discards {
            state.update(Action::KeepDraft(generation));
            assert!(state.draft_dirty() && state.asks.is_none());
            continue;
        }
        let read = sent(state.update(Action::DiscardDraft(generation)));
        assert!(matches!(read, Some(Request::Show { id }) if id == bot.id));
        let next = answer(&mut state, Ok(Response::Automation(Box::new(bot.clone()))));
        assert!(matches!(next, Some(Request::Audit { .. })));
    }
}

/// The pane shows no list, so it says nothing of one.
#[test]
fn a_list_that_cannot_be_read_is_said_by_the_sidebar_alone() {
    let owner = automation();
    for covering in ["run", "history", "nothing"] {
        let mut state = State {
            list_status: ListStatus::Loaded,
            history_status: HistoryStatus::Loaded,
            ..Default::default()
        };
        match covering {
            "run" => state.run = Some(run_of(&owner)),
            "history" => state.set_section(Section::RunHistory),
            _ => {}
        }
        let Some(Effect::Request { sequence, .. }) = state.read_list() else {
            panic!("the list is read");
        };
        state.update(Action::Received {
            sequence,
            result: Arc::new(Err("The daemon is busy".into())),
        });
        assert!(matches!(state.list_status, ListStatus::Failed(_)));
        assert!(state.error.is_none(), "{covering}");
        assert_eq!(state.list_failure(), Some("The daemon is busy"));
        // It is tried again by itself.
        let Some(Effect::Request {
            sequence,
            request: Request::List { .. },
        }) = poll_list(&mut state)
        else {
            panic!("the list is read again");
        };
        receive_list(&mut state, sequence, vec![owner.summary(None)]);
        assert!(state.list_loaded() && state.list_known());
        assert_eq!(state.list_failure(), None);
    }
}

#[test]
fn removing_a_bot_with_its_own_folder_says_that_the_files_stay() {
    let mut state = reviewing(Vec::new());
    for (own_folder, said) in [(false, false), (true, true)] {
        let selected = state.selected.as_mut().unwrap();
        selected.definition.bot.project_agnostic = own_folder;
        state.confirmation = None;
        state.update(Action::Remove);
        assert_eq!(
            Outline::of(&state, 900.0, 2000.0)
                .texts
                .iter()
                .any(|(text, _)| text.contains("The files in its folder stay there.")),
            said
        );
    }
}

/// A bot that a schedule starts in its project, and permission prompts in every
/// one, with either first.
fn scheduled_reviewers() -> [Automation; 2] {
    let schedule = automation().definition.when;
    let prompts = When::PermissionPrompt {
        scope: PromptScope::Everywhere,
    };
    [(schedule.clone(), prompts.clone()), (prompts, schedule)].map(|(first, second)| {
        let mut bot = placed(first, Some(atlas_and_notes()[0].target.clone()));
        bot.enabled = false;
        let agent = &mut bot.definition.agent;
        agent.provider = Provider::Codex;
        agent.permission_mode = Some("never/read-only".into());
        bot.definition.bot.extra_triggers = vec![second];
        bot.definition.validate().unwrap();
        bot
    })
}

/// Each of its triggers has a row, which says where it counts, and nothing else
/// says it again.
#[test]
fn a_bots_page_has_a_row_for_each_trigger() {
    for bot in scheduled_reviewers() {
        let state = State {
            selected: Some(bot),
            ..State::default()
        };
        for once in [
            "On a schedule",
            "An agent asks for permission",
            "Every project",
            "every project",
        ] {
            // What turning it on allows is said for all of them.
            let paused = !state.selected.as_ref().unwrap().enabled;
            let times = usize::from(once != "every project" || paused);
            assert_eq!(said(&state, once), times, "{once}");
        }
        let outline = Outline::of(&state, 900.0, 2400.0);
        assert!(outline.text("Triggers").y < outline.text("On a schedule").y);
        outline.text("/atlas");
    }
    // One trigger is listed as several are.
    let state = State {
        selected: Some(automation()),
        ..State::default()
    };
    Outline::of(&state, 900.0, 2400.0).text("Triggers");
    assert_eq!(said(&state, "On a schedule"), 1);
}

/// What a built-in is for shows only while one of its triggers has it do that.
#[test]
fn a_built_in_is_described_while_it_does_what_it_is_for() {
    let mut bot = reviewer(true);
    bot.definition.builtin = Some(builtin::Reference {
        key: builtin::PERMISSION_REVIEWER.into(),
        version: 3,
    });
    let purpose = builtin::description(builtin::PERMISSION_REVIEWER).unwrap();
    let schedule = automation().definition.when;
    let first = std::mem::replace(&mut bot.definition.when, schedule);
    bot.definition.bot.extra_triggers = vec![first];
    let mut state = State {
        selected: Some(bot),
        ..State::default()
    };
    assert_eq!(said(&state, purpose), 1);
    let bot = &mut state.selected.as_mut().unwrap().definition.bot;
    bot.extra_triggers.clear();
    assert_eq!(said(&state, purpose), 0);
}

/// The decisions of a bot that also runs on a schedule show, and so do the runs
/// that decided nothing.
#[test]
fn a_bot_that_prompts_and_a_schedule_start_shows_decisions_and_runs() {
    use crate::automations::{FiringState, Trigger};
    for bot in scheduled_reviewers() {
        let mut state = State {
            selected: Some(bot.clone()),
            history_status: HistoryStatus::Loaded,
            ..State::default()
        };
        assert!(
            Outline::of(&state, 900.0, 3000.0).says("No runs yet"),
            "it has no decisions to say so"
        );
        assert!(matches!(
            sent(state.read_decisions()),
            Some(Request::PromptDecisions { .. })
        ));
        let pending = state.pending.take();
        assert!(matches!(pending, Some((_, Pending::Decisions { id })) if id == bot.id));
        state.decisions.as_mut().unwrap().list =
            Some(vec![decision(Outcome::Approved, "Edit a.rs", "Asked for")]);

        let scheduled = test_support::firing(&bot);
        let mut decided = test_support::firing(&bot);
        decided.trigger = Trigger::PermissionPrompts {
            request: Uuid::new_v4(),
            prompts: 1,
        };
        assert_eq!(decided.state, FiringState::Succeeded);
        state.history = vec![decided.clone(), scheduled].into();
        assert_eq!(state.run_rows(&Calendar::now()).len(), 1);
        let outline = Outline::of(&state, 900.0, 3000.0);
        outline.text("Allowed · Edit a.rs");
        outline.text("Runs");

        state.history = vec![decided].into();
        let outline = Outline::of(&state, 900.0, 3000.0);
        assert!(!outline.says("No runs yet"));
    }
}

/// Running it by hand is a run of its own, which a lost reply doesn't start
/// twice, on or off.
#[test]
fn a_bot_that_prompts_and_a_schedule_start_is_run_by_hand_as_a_scheduled_one() {
    for bot in scheduled_reviewers() {
        let mut state = State {
            selected: Some(bot),
            ..State::default()
        };
        let mut run = || {
            let Some(Request::RunNow { request, .. }) =
                sent(state.update(pressed(&state, BotAction::Run)))
            else {
                panic!("it runs while it is paused");
            };
            state.pending = None;
            request
        };
        assert_eq!(run(), run());
    }
}

/// The form lists the other triggers as the page does, and won't have the first
/// become an app event that one of them is, unless it was saved so.
#[test]
fn the_form_refuses_a_trigger_the_bot_has_already() {
    let [bot, prompts_first] = scheduled_reviewers();
    let mut state = editing_placed(&bot);
    assert_eq!(said(&state, "Other triggers"), 1);
    assert_eq!(said(&state, "Every project"), 1);
    let saves = |state: &State| {
        let draft = state.draft.as_ref().unwrap();
        draft.definition(&state.models, &state.commands).map(drop)
    };
    assert_eq!(saves(&state), Ok(()));
    state.update(Action::Trigger(PERMISSION_PROMPT));
    assert_eq!(said(&state, REPEATS_TRIGGER), 1);
    assert_eq!(saves(&state), Err(REPEATS_TRIGGER.into()));
    state.update(Action::Trigger(EXTERNAL_TRIGGER));
    assert_eq!(said(&state, REPEATS_TRIGGER), 0);
    assert_eq!(saves(&state), Ok(()));

    let mut twice = prompts_first;
    twice.definition.bot.extra_triggers = vec![When::PermissionPrompt {
        scope: PromptScope::Project,
    }];
    let state = editing_placed(&twice);
    assert_eq!(saves(&state), Ok(()));
}

/// The person chooses what an agent may do that answers prompts among other
/// things, and where it does those.
#[test]
fn the_form_keeps_the_permissions_and_folder_of_a_bot_that_also_answers_prompts() {
    for mut bot in scheduled_reviewers() {
        bot.definition.agent.target.directory = "/worktrees/export".into();
        let mut state = editing_placed(&bot);
        let may = "on-request/workspace-write";
        state.draft.as_mut().unwrap().permission = may.into();
        let outline = Outline::of(&state, 900.0, 2400.0);
        outline.text("Permissions");
        assert!(outline.says("Runs work in this checkout itself"));
        assert!(outline.says("and later runs wait or are skipped until then"));
        let draft = state.draft.as_ref().unwrap();
        let built = draft.definition(&state.models, &state.commands).unwrap();
        assert_eq!(built.agent.permission_mode.as_deref(), Some(may));
    }
}

#[test]
fn what_waits_behind_a_run_is_said_of_every_trigger() {
    let said = |kinds: &[usize]| Meanwhile::said(kinds.iter().copied().map(Meanwhile::of));
    for (kinds, words) in [
        (&[STEWARD_QUEUE][..], "while other items go on"),
        (&[PULL_REQUEST_MERGED], "and later merges wait until then"),
        (&[PERMISSION_PROMPT], "and later requests wait until then"),
        (
            &[0, SHELL_COMMAND_TRIGGER, EXTERNAL_TRIGGER],
            "and later runs are skipped until then",
        ),
        (
            &[PULL_REQUEST_MERGED, 0],
            "and later runs wait or are skipped until then",
        ),
    ] {
        assert_eq!(said(kinds), words);
    }
}

/// A row says where each of its bot's triggers counts.
#[test]
fn a_row_belongs_to_every_project_only_if_all_its_triggers_do() {
    use cagents_ui_kit::bot::place;
    for bot in scheduled_reviewers() {
        assert_eq!(place(&bot.summary(None)), "/atlas");
    }
    let mut everywhere = reviewer(true);
    everywhere.definition.bot.extra_triggers = vec![When::PullRequestMerged {
        scope: PromptScope::Everywhere,
    }];
    assert_eq!(place(&everywhere.summary(None)), "Every project");
}

#[test]
fn a_form_belongs_to_the_bot_it_changes_and_a_new_one_to_none() {
    let mut state = reviewing(Vec::new());
    let bot = state.selected.clone().unwrap();
    assert_eq!(state.page_bot(), Some(bot.id));
    assert!(state.edit_automation(bot.clone()));
    assert_eq!(state.page_bot(), Some(bot.id));
    assert!(!state.holds_unsaved());
    state.update(Action::Field(Field::Name, "Renamed".into()));
    assert!(state.holds_unsaved());
    assert!(!state.edit_automation(bot.clone()), "it has changes");

    state.draft = None;
    state.start_new_bot_draft(None);
    assert_eq!(state.page_bot(), None);
}

#[test]
fn a_bot_without_a_project_does_not_name_its_folder() {
    let state = State::default();
    let project = |mut bot: Automation| {
        bot.definition.bot.project_agnostic = true;
        let facts = state.facts(&bot);
        assert!(facts.iter().all(|fact| fact.name != "Runs in"));
        facts.into_iter().find(|fact| fact.name == "Project")
    };
    let said = |project| Some(bot_page::Fact::new("Project", project, ""));
    assert_eq!(project(automation()), said("No project"));
    assert_eq!(project(reviewer(true)), said("Every project"));
}

#[test]
fn a_form_is_left_while_the_page_beneath_it_is_read() {
    let mut state = State::default();
    assert!(state.update(Action::Select(Uuid::new_v4())).is_some());
    state.start_new_bot_draft(None);
    state.update(Action::CancelEdit);
    assert!(!state.has_draft());
    assert!(state.pending.is_some());
    // So is the page itself, for the runs of every bot.
    assert!(state.update(Action::AllHistory).is_some());
    assert!(state.is_all_history());
    assert_eq!(state.page_bot(), None);
}

#[test]
fn decisions_rows_use_semantic_icons_and_tones_matching_runs() {
    use crate::ui_controls::Icon;
    use draft_view::{DecisionTone, decision_icon_kind};

    assert_eq!(
        decision_icon_kind(Outcome::Approved),
        (Icon::Check, DecisionTone::Muted)
    );
    assert_eq!(
        decision_icon_kind(Outcome::Answered),
        (Icon::Check, DecisionTone::Muted)
    );
    assert_eq!(
        decision_icon_kind(Outcome::Failed),
        (Icon::Error, DecisionTone::Destructive)
    );
    assert_eq!(
        decision_icon_kind(Outcome::TimedOut),
        (Icon::Error, DecisionTone::Destructive)
    );
    assert_eq!(
        decision_icon_kind(Outcome::Deferred),
        (Icon::Question, DecisionTone::Warning)
    );
    for outcome in [Outcome::Denied, Outcome::Superseded, Outcome::Withdrawn] {
        assert_eq!(
            decision_icon_kind(outcome),
            (Icon::Cancel, DecisionTone::Muted),
            "{outcome:?}"
        );
    }
}

#[test]
fn decisions_section_shows_loading_and_retry_on_error() {
    fn rendered_texts(state: &State, width: f32) -> Vec<String> {
        use cosmic::iced::{
            Rectangle, Size,
            advanced::{Layout, layout, widget::Tree},
        };
        #[derive(Default)]
        struct Collector(Vec<String>);
        impl cosmic::iced::advanced::widget::Operation for Collector {
            fn traverse(
                &mut self,
                visit: &mut dyn FnMut(&mut dyn cosmic::iced::advanced::widget::Operation),
            ) {
                visit(self);
            }
            fn text(&mut self, _: Option<&widget::Id>, _: Rectangle, text: &str) {
                self.0.push(text.to_owned());
            }
        }
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let mut element = state.view();
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(width, 900.0)),
        );
        let mut out = Collector::default();
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut out);
        out.0
    }

    let mut state = reviewing(Vec::new());
    let id = state.selected.as_ref().unwrap().id;
    state.decisions = Some(Decisions {
        automation: id,
        all: false,
        list: None,
        error: None,
    });
    let loading = rendered_texts(&state, 900.0);
    assert!(
        loading.iter().any(|text| text == "Loading decisions…"),
        "loading decisions should show a quiet loading state: {loading:?}"
    );

    state.decisions.as_mut().unwrap().error = Some("Daemon unreachable".into());
    let failed_buttons = buttons(&state, 900.0);
    assert!(
        failed_buttons
            .iter()
            .any(|(label, usable)| label == "Try again" && *usable),
        "failed decisions read must offer Try again: {failed_buttons:?}"
    );
    let retry = state.update(Action::RetryDecisions);
    assert!(
        matches!(
            retry,
            Some(Effect::Request {
                request: Request::PromptDecisions {
                    automation: Some(asked),
                    ..
                },
                ..
            }) if asked == id
        ),
        "RetryDecisions should request PromptDecisions for the selected bot"
    );
    assert!(state.decisions.as_ref().unwrap().error.is_none());

    // A refresh failure while older decisions are visible also offers Try again.
    state.pending = None;
    state.decisions = Some(Decisions {
        automation: id,
        all: false,
        list: Some(vec![decision(Outcome::Approved, "Edit a.rs", "")]),
        error: Some("Temporary timeout".into()),
    });
    let stale_buttons = buttons(&state, 900.0);
    assert!(
        stale_buttons
            .iter()
            .any(|(label, usable)| label == "Try again" && *usable),
        "stale decisions with error must offer Try again: {stale_buttons:?}"
    );
}

#[test]
fn automation_ui_jargon_cleanup_progress_precheck_and_removal_question() {
    assert_eq!(
        progress_label(Pending::Lifecycle {
            id: Uuid::nil(),
            append: false,
        }),
        "Loading changes…"
    );
    assert_eq!(
        progress_label(Pending::RefreshLifecycle { id: Uuid::nil() }),
        "Loading changes…"
    );
    assert_eq!(permission_label(Provider::Claude, None), "Default");

    // Precheck validation avoids leaking "Precheck" in UI error copy.
    let (mut state, _) = editing(None, None);
    state.update(Action::Precheck(true));
    let empty_err = state
        .draft
        .as_ref()
        .unwrap()
        .definition(&state.models, &state.commands)
        .unwrap_err();
    assert!(
        !empty_err.to_lowercase().contains("precheck"),
        "{empty_err}"
    );
    state.update(Action::Shell(text_editor::Action::Edit(
        text_editor::Edit::Paste(Arc::new("test -f Cargo.toml".into())),
    )));
    state.update(Action::Field(Field::Timeout, "0".into()));
    let timeout_err = state
        .draft
        .as_ref()
        .unwrap()
        .definition(&state.models, &state.commands)
        .unwrap_err();
    assert!(
        !timeout_err.to_lowercase().contains("precheck"),
        "{timeout_err}"
    );
    assert!(timeout_err.contains("first command"), "{timeout_err}");

    // Removal confirmation omits the dead "Active or uncertain work" sentence.
    let mut removing = State::default();
    let bot = automation();
    removing.selected = Some(bot);
    removing.update(Action::Remove);
    let shown = controls(&removing, 900.0);
    assert!(
        shown
            .iter()
            .any(|(_, label, ..)| label.contains("stay in history for")),
        "{shown:?}"
    );
    assert!(
        !shown
            .iter()
            .any(|(_, label, ..)| label.contains("Active or uncertain work")),
        "{shown:?}"
    );
}

/// A new bot keeps 30 seconds without asking, in both places; one saved with
/// another limit (or an invalid unsent value) shows the limit with a way back
/// to 30.
#[test]
fn command_time_limits_hide_when_default_and_show_with_reset_when_changed() {
    let shows_stop_after = |state: &State| Outline::of(state, 900.0, 2400.0).says("Stop it after");
    let has_reset = |state: &State| {
        buttons(state, 900.0)
            .iter()
            .any(|(label, usable)| label == "Reset to 30" && *usable)
    };

    // New bot: hidden for both shell trigger and command to run first, yet saves 30s.
    let (mut state, _) = editing(None, None);
    state.update(Action::Trigger(SHELL_COMMAND_TRIGGER));
    assert!(!shows_stop_after(&state));
    state.update(Action::Field(Field::TriggerCommand, "test -f ok".into()));
    state.update(Action::Precheck(true));
    assert!(!shows_stop_after(&state));
    state.update(Action::Shell(text_editor::Action::Edit(
        text_editor::Edit::Paste(Arc::new("git status".into())),
    )));
    let built = state
        .draft
        .as_ref()
        .unwrap()
        .definition(&state.models, &state.commands)
        .unwrap();
    assert_eq!(
        built.when,
        When::ShellCommand {
            command: "test -f ok".into(),
            interval_seconds: 60,
            timeout_seconds: 30,
        }
    );
    assert_eq!(built.precheck.unwrap().timeout_seconds, 30);

    // Saved with another trigger timeout: shown with Reset to 30.
    let mut bot = automation();
    bot.definition.when = When::ShellCommand {
        command: "test -f ok".into(),
        interval_seconds: 60,
        timeout_seconds: 75,
    };
    bot.definition.precheck = Some(crate::automations::Precheck {
        command: "git status".into(),
        timeout_seconds: 90,
    });
    let mut state = State {
        selected: Some(bot.clone()),
        ..State::default()
    };
    state.set_choices(atlas_and_notes(), Vec::new(), Models::default());
    state.update(Action::Edit);
    assert!(shows_stop_after(&state));
    assert!(has_reset(&state));

    // Resetting both fields back to 30 keeps the rows visible while editing,
    // removes Reset to 30, and saves 30.
    state.update(Action::ResetTimeout(Field::TriggerTimeout));
    state.update(Action::ResetTimeout(Field::Timeout));
    assert!(shows_stop_after(&state));
    assert!(!has_reset(&state));
    let built = state
        .draft
        .as_ref()
        .unwrap()
        .definition(&state.models, &state.commands)
        .unwrap();
    assert_eq!(
        built.when,
        When::ShellCommand {
            command: "test -f ok".into(),
            interval_seconds: 60,
            timeout_seconds: 30,
        }
    );
    assert_eq!(built.precheck.unwrap().timeout_seconds, 30);

    // Saved back at 30: reopening Edit hides them again.
    bot.definition = built;
    let mut state = State {
        selected: Some(bot),
        ..State::default()
    };
    state.set_choices(atlas_and_notes(), Vec::new(), Models::default());
    state.update(Action::Edit);
    assert!(!shows_stop_after(&state));

    // An unsent draft restored with an invalid timeout still shows the row and Reset to 30.
    let (mut state, _) = editing(None, None);
    state.update(Action::Precheck(true));
    state.update(Action::Shell(text_editor::Action::Edit(
        text_editor::Edit::Paste(Arc::new("git status".into())),
    )));
    state.update(Action::Field(Field::Timeout, "0".into()));
    let unsent = state.unsent();
    let mut restored = State::default();
    restored.set_choices(atlas_and_notes(), Vec::new(), Models::default());
    restored.restore_unsent(unsent);
    restored.update(Action::New);
    assert!(shows_stop_after(&restored));
    assert!(has_reset(&restored));
}

/// When a trigger command timed out, the trigger row says so clearly, offers
/// the time limit right there (for both primary and extra triggers), and
/// opening Edit also reveals the setting.
#[test]
fn timed_out_trigger_command_says_so_and_offers_time_limit_on_bot_page() {
    for legacy in [false, true] {
        let mut bot = paused_bot();
        bot.enabled = true;
        bot.definition.when = When::ShellCommand {
            command: "slow-primary".into(),
            interval_seconds: 60,
            timeout_seconds: 30,
        };
        bot.definition.bot.extra_triggers = vec![When::ShellCommand {
            command: "slow-extra".into(),
            interval_seconds: 60,
            timeout_seconds: 30,
        }];
        bot.trigger_notes = vec![
            crate::automations::TriggerNote {
                index: 0,
                said: if legacy {
                    "Its command took longer than 30 seconds.".into()
                } else {
                    "Its command was stopped because it took longer than 30 seconds.".into()
                },
                holds: None,
            },
            crate::automations::TriggerNote {
                index: 1,
                said: "Its command was stopped because it took longer than 30 seconds.".into(),
                holds: None,
            },
        ];
        let mut state = State {
            rows: vec![bot.summary(None)].into(),
            selected: Some(bot.clone()),
            list_status: ListStatus::Loaded,
            history_status: HistoryStatus::Loaded,
            ..State::default()
        };
        let outline = Outline::of(&state, 900.0, 2400.0);
        assert!(outline.says("Its command was stopped because it took longer than 30 seconds."));
        assert_eq!(
            buttons(&state, 900.0)
                .iter()
                .filter(|(label, usable)| label == "Change time limit" && *usable)
                .count(),
            2
        );

        // Open inline editor on the extra trigger (index 1).
        state.update(Action::OpenTimeLimit {
            bot: bot.id,
            target: TimeLimitTarget::Trigger(1),
            seconds: 30,
        });
        state.update(Action::TimeLimitInput("0".into()));
        assert!(state.update(Action::SaveTimeLimit).is_none());
        assert!(Outline::of(&state, 900.0, 2400.0).says("from 1 to 300 seconds"));

        state.update(Action::TimeLimitInput("90".into()));
        assert_eq!(
            sent(state.update(Action::SaveTimeLimit)),
            Some(Request::SetEnabled {
                id: bot.id,
                revision: bot.revision,
                enabled: true,
                confirmed: false,
                shown_command: None,
            })
        );
        let Some(Request::Edit { definition, .. }) =
            answer(&mut state, Err(crate::automations::CONFIRM_ENABLING.into()))
        else {
            panic!("saving edited trigger time limit");
        };
        assert_eq!(
            definition.bot.extra_triggers[0],
            When::ShellCommand {
                command: "slow-extra".into(),
                interval_seconds: 60,
                timeout_seconds: 90,
            }
        );
        let mut now = saved(&state, false);
        now.definition = definition;
        let next = answer(&mut state, Ok(Response::Automation(Box::new(now.clone()))));
        assert!(matches!(
            next,
            Some(Request::SetEnabled {
                enabled: true,
                confirmed: true,
                ..
            })
        ));
        assert!(state.time_limit_form.is_none());

        // Opening Edit while trigger 0 has a timeout note also shows Stop it after
        // without marking the unchanged form dirty.
        let mut for_edit = State {
            selected: Some(bot),
            ..State::default()
        };
        for_edit.set_choices(atlas_and_notes(), Vec::new(), Models::default());
        for_edit.update(Action::Edit);
        assert!(Outline::of(&for_edit, 900.0, 2400.0).says("Stop it after"));
        assert!(!for_edit.draft_dirty());
    }
}

/// When a first command timed out, the run page says so clearly, offers the
/// time limit right there (even when opened from Run history), and opening Edit
/// also reveals the setting.
#[test]
fn timed_out_first_command_says_so_and_offers_time_limit_on_run_page() {
    for legacy_diagnostic in [
        "Its first command was stopped because it took longer than 30 seconds.",
        "operation timed out after 30s\nstill working",
        "Precheck exceeded its deadline",
    ] {
        let mut bot = paused_bot();
        bot.definition.precheck = Some(crate::automations::Precheck {
            command: "slow-precheck".into(),
            timeout_seconds: 30,
        });
        let mut firing = firing(&bot);
        firing.state = crate::automations::FiringState::Failed;
        firing.run = None;
        firing.diagnostic = Some(legacy_diagnostic.into());
        let detail = RunDetail {
            definition: bot.definition.clone(),
            firing: firing.clone(),
            agent: None,
            run: None,
            chat_detached: false,
            prompt: None,
        };

        // Case 1: opened from Run history (selected is None) -> fetches Show first
        // without replacing selected or breaking Back to Run history.
        let mut state = State {
            section: Section::RunHistory,
            history: vec![firing.clone()].into(),
            history_status: HistoryStatus::Loaded,
            run: Some(detail.clone()),
            ..State::default()
        };
        let outline = Outline::of(&state, 900.0, 2400.0);
        assert!(
            outline.says("Its first command was stopped because it took longer than 30 seconds.")
        );
        if legacy_diagnostic.contains("still working") {
            assert!(outline.says("still working"));
        }
        assert!(
            buttons(&state, 900.0)
                .iter()
                .any(|(label, usable)| label == "Change time limit" && *usable)
        );
        assert_eq!(
            sent(state.update(Action::OpenTimeLimit {
                bot: bot.id,
                target: TimeLimitTarget::Precheck,
                seconds: 30,
            })),
            Some(Request::Show { id: bot.id })
        );
        answer(&mut state, Ok(Response::Automation(Box::new(bot.clone()))));
        assert!(state.time_limit_form.is_some());
        assert!(state.selected.is_none());

        // Reject invalid input, then save 120 seconds.
        state.update(Action::TimeLimitInput("999".into()));
        assert!(state.update(Action::SaveTimeLimit).is_none());
        assert!(Outline::of(&state, 900.0, 2400.0).says("from 1 to 300"));
        state.update(Action::TimeLimitInput("120".into()));
        let Some(Request::Edit { definition, .. }) = sent(state.update(Action::SaveTimeLimit))
        else {
            panic!("saving precheck time limit");
        };
        assert_eq!(definition.precheck.as_ref().unwrap().timeout_seconds, 120);
        let mut now = bot.clone();
        now.revision += 1;
        now.definition = definition;
        answer(&mut state, Ok(Response::Automation(Box::new(now))));
        assert!(state.time_limit_form.is_none());
        assert!(state.selected.is_none());
        assert!(Outline::of(&state, 900.0, 2400.0).says("The time limit is now 2 minutes."));
        state.update(Action::CloseRun);
        assert!(state.selected.is_none());
        assert!(state.shows_all_history());
        assert_eq!(state.title(), "Run history");

        // Opening Edit while the latest run timed out on its first command shows Stop it after
        // without marking the unchanged form dirty.
        let mut for_edit = State {
            selected: Some(bot),
            history: vec![firing].into(),
            history_status: HistoryStatus::Loaded,
            ..State::default()
        };
        for_edit.set_choices(atlas_and_notes(), Vec::new(), Models::default());
        for_edit.update(Action::Edit);
        assert!(Outline::of(&for_edit, 900.0, 2400.0).says("Stop it after"));
        assert!(!for_edit.draft_dirty());
    }
}
