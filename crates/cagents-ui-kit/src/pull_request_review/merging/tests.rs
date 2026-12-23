use super::super::test_support::*;
use super::super::tests::{element_texts, press_named, settle};
use super::*;
use crate::github::{ChecksOutcome, PullRequestFilePage, RemoteValue};

const READY: Mergeability = Mergeability {
    status: MergeStatus::Ready,
    checks: Some(ChecksOutcome::Passed),
    method: MergeMethod::Squash,
    permitted: true,
};

fn with(status: MergeStatus, checks: Option<ChecksOutcome>) -> Mergeability {
    Mergeability {
        status,
        checks,
        ..READY
    }
}

/// A review of #1 which GitHub said `merge` of, and says again when asked.
fn reviewing(merge: Mergeability) -> (State, Arc<ScriptedApi>) {
    let (mut state, api) = state();
    let loaded = Loaded {
        merge: Some(merge),
        ..loaded(Vec::new(), Vec::new())
    };
    let context = loaded.context.clone();
    *api.page.lock().unwrap() = Some(PullRequestFilePage {
        files: Vec::new(),
        next_cursor: None,
        pull_request_id: context.pull_request_id.clone(),
        head_oid: context.head_oid.clone(),
        base_oid: context.base_oid.clone(),
        viewer: context.viewer.clone(),
    });
    *api.context.lock().unwrap() = Some(context);
    *api.refreshed.lock().unwrap() = [(pull_request(1), merge)].into();
    drop(state.update(super::super::Action::Open(target(1))));
    finish_load(&mut state, loaded);
    (state, api)
}

fn press(state: &mut State) {
    let pressed = press_named(|| state.summary(false), "Merge").expect("Merge is there");
    assert!(!pressed.is_empty(), "Merge can be pressed");
    for action in pressed {
        let task = state.update_inner(action);
        settle(state, task);
    }
}

/// Whether the control named `name` is there and does something.
fn can_press(state: &State, name: &str) -> bool {
    press_named(|| state.summary(false), name).is_some_and(|pressed| !pressed.is_empty())
}

fn said(state: &State) -> Vec<String> {
    element_texts(state.notice(false))
}

#[test]
fn a_press_merges_the_commit_that_is_shown() {
    let (mut state, api) = reviewing(READY);
    assert!(state.merge_reason().is_none());
    press(&mut state);
    assert_eq!(
        *api.merges.lock().unwrap(),
        [("a".repeat(40), MergeMethod::Squash)]
    );
    assert_eq!(
        state.target().unwrap().pull_request.state.0,
        "MERGED",
        "the page says so without waiting to be read again"
    );
    assert!(said(&state).contains(&"Merged into main.".to_owned()));
    assert!(state.merge_control(false).is_none());
}

#[test]
fn a_second_press_sends_nothing_while_the_first_is_under_way() {
    let (mut state, api) = reviewing(READY);
    let first = state.update_merging(Action::Merge);
    assert!(element_texts(state.summary(false)).contains(&"Merging…".to_owned()));
    assert!(!can_press(&state, "Merging…"));
    let second = state.update_merging(Action::Merge);
    settle(&mut state, second);
    assert!(api.merges.lock().unwrap().is_empty());
    settle(&mut state, first);
    assert_eq!(api.merges.lock().unwrap().len(), 1);
}

/// What the page shows can be out of date. Everything it relies on is asked
/// for again, and nothing is sent once that no longer holds.
#[test]
fn a_press_sends_nothing_once_it_is_no_longer_ready() {
    let failed = with(MergeStatus::ChecksUnmet, Some(ChecksOutcome::Failed));
    let unsettled = with(MergeStatus::Unknown, Some(ChecksOutcome::Running));
    let mut merged = pull_request(1);
    merged.state = RemoteValue("MERGED".into());
    let mut elsewhere = pull_request(1);
    elsewhere.base_ref_name = "release".into();
    for (now, says) in [
        (
            (pull_request(1), failed),
            "#1 wasn't merged: a check failed.",
        ),
        (
            (pull_request(1), unsettled),
            "#1 wasn't merged: checks are still running.",
        ),
        (
            (merged, with(MergeStatus::Unknown, None)),
            "#1 wasn't merged: it had already been merged.",
        ),
        (
            (elsewhere, READY),
            "#1 wasn't merged: it goes into release by now, not main.",
        ),
    ] {
        let (mut state, api) = reviewing(READY);
        *api.refreshed.lock().unwrap() = [now].into();
        press(&mut state);
        assert!(api.merges.lock().unwrap().is_empty(), "{says}");
        assert!(
            said(&state).contains(&says.to_owned()),
            "{:?}",
            said(&state)
        );
    }

    let (mut state, api) = reviewing(READY);
    api.context.lock().unwrap().as_mut().unwrap().head_oid = "d".repeat(40);
    press(&mut state);
    assert!(api.merges.lock().unwrap().is_empty());
    assert!(
        said(&state)[0].contains("new commits"),
        "{:?}",
        said(&state)
    );
}

/// Merging one pull request leaves GitHub working out the next one's state,
/// which a press waits a moment for.
#[test]
fn a_moved_base_alone_does_not_stop_a_merge() {
    let unsettled = with(MergeStatus::Unknown, Some(ChecksOutcome::Passed));
    let (mut state, api) = reviewing(READY);
    *api.refreshed.lock().unwrap() =
        [(pull_request(1), unsettled), (pull_request(1), READY)].into();
    press(&mut state);
    assert_eq!(api.merges.lock().unwrap().len(), 1);
}

/// The person presses Merge and goes on to the next pull request.
#[test]
fn a_merge_goes_on_and_is_answered_for_after_the_person_moves_on() {
    let failure = |message: &str| crate::repository::ProcessFailure {
        kind: crate::process::ProcessFailureKind::Io,
        program: "gh".into(),
        exit_code: Some(1),
        signal: None,
        stdout: Vec::new(),
        stderr: Vec::new(),
        message: message.into(),
        started: true,
    };
    for (outcome, says) in [
        (
            ReviewMutationOutcome::NotApplied {
                failure: failure("GitHub refused: Pull Request is not mergeable"),
            },
            "#1 wasn't merged: Pull Request is not mergeable.",
        ),
        (
            ReviewMutationOutcome::OutcomeUnknown {
                failure: failure("GitHub did not confirm the change: timed out"),
            },
            "GitHub didn't confirm merging #1. Open it to see whether it did.",
        ),
    ] {
        let (mut state, api) = reviewing(READY);
        *api.merge_outcome.lock().unwrap() = outcome;
        let merging = state.update_merging(Action::Merge);
        drop(state.update(super::super::Action::Open(target(2))));
        settle(&mut state, merging);
        assert_eq!(
            api.merges.lock().unwrap().len(),
            1,
            "sent once, never again"
        );
        assert_eq!(state.target().unwrap().pull_request.state.0, "OPEN");
        assert!(
            said(&state).contains(&says.to_owned()),
            "{:?}",
            said(&state)
        );

        drop(state.update(super::super::Action::Open(target(3))));
        assert!(
            said(&state).contains(&says.to_owned()),
            "it stays until read"
        );
        for action in press_named(|| state.notice(false), "Dismiss").unwrap() {
            drop(state.update(action));
        }
        assert!(!said(&state).contains(&says.to_owned()));
    }
}

#[test]
fn a_pull_request_that_is_not_ready_says_why() {
    use ChecksOutcome::{Failed, Running};
    use MergeStatus::*;
    let plain = pull_request(1);
    let decided = |decision: &str| {
        let mut pull_request = pull_request(1);
        pull_request.review_decision = Some(RemoteValue(decision.into()));
        pull_request
    };
    let mut draft = pull_request(1);
    draft.is_draft = true;
    let refused = Mergeability {
        permitted: false,
        ..READY
    };
    for (pull_request, merge, says) in [
        (&plain, with(ChecksUnmet, Some(Failed)), "a check failed"),
        (
            &plain,
            with(ChecksUnmet, Some(Running)),
            "checks are still running",
        ),
        (&plain, with(Conflicts, None), "it conflicts with main"),
        (
            &plain,
            with(Behind, None),
            "it has to be updated with main first",
        ),
        (
            &plain,
            with(Blocked, None),
            "the rules for main don't allow it yet",
        ),
        (
            &decided("REVIEW_REQUIRED"),
            with(Blocked, None),
            "it needs an approving review",
        ),
        (
            &decided("CHANGES_REQUESTED"),
            with(Blocked, Some(Running)),
            "a reviewer asked for changes",
        ),
        (
            &plain,
            with(Unknown, None),
            "GitHub is still working out whether it can be",
        ),
        (&plain, with(Unknown, Some(Failed)), "a check failed"),
        (&draft, READY, "it's still a draft"),
        (&plain, refused, "your GitHub account isn't allowed to"),
    ] {
        assert_eq!(merge.held_back(pull_request).as_deref(), Some(says));
    }

    let (mut state, api) = reviewing(with(ChecksUnmet, Some(Failed)));
    let texts = element_texts(state.summary(false));
    assert!(
        texts.contains(&"Can't merge: a check failed.".to_owned()),
        "{texts:?}"
    );
    assert!(!can_press(&state, "Merge"));
    let sent = state.update_merging(Action::Merge);
    settle(&mut state, sent);
    assert!(api.merges.lock().unwrap().is_empty());
}

#[test]
fn a_device_window_says_where_to_merge() {
    let (mut state, _) = reviewing(READY);
    state.set_checkout_device(Some("studio".into()));
    let texts = element_texts(state.summary(false));
    assert!(
        texts.iter().any(|text| text.contains("Merge it on studio")),
        "{texts:?}"
    );
    assert!(!can_press(&state, "Merge"));
}

/// GitHub starts working it out when it is asked, so the answer is worth a
/// few early reads and no more.
#[test]
fn a_review_is_read_again_soon_while_github_works_it_out() {
    let mut merging = Merging::default();
    let answered = |merge| Loaded {
        merge,
        ..loaded(Vec::new(), Vec::new())
    };
    merging.observe(&answered(None));
    assert_eq!(merging.reread_after(), REVIEW_REFRESH_INTERVAL);
    let unknown = answered(Some(with(MergeStatus::Unknown, None)));
    for _ in 0..SETTLING_READS {
        merging.observe(&unknown);
        assert_eq!(merging.reread_after(), SETTLING_INTERVAL);
    }
    merging.observe(&unknown);
    assert_eq!(merging.reread_after(), REVIEW_REFRESH_INTERVAL);
    merging.observe(&answered(Some(READY)));
    merging.observe(&unknown);
    assert_eq!(merging.reread_after(), SETTLING_INTERVAL);
    // One that has merged stays unknown for good.
    let mut closed = unknown;
    closed.pull_request.state = RemoteValue("MERGED".into());
    merging.observe(&closed);
    assert_eq!(merging.reread_after(), REVIEW_REFRESH_INTERVAL);
}
