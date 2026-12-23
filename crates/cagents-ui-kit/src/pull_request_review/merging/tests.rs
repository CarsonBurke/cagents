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
    *api.refreshed.lock().unwrap() = Some((pull_request(1), merge));
    drop(state.update(super::super::Action::Open(target(1))));
    finish_load(&mut state, loaded);
    (state, api)
}

fn act(state: &mut State, pressed: Option<Vec<super::super::Action>>, name: &str) {
    let pressed = pressed.unwrap_or_else(|| panic!("{name} is there"));
    assert!(!pressed.is_empty(), "{name} can be pressed");
    for action in pressed {
        let task = state.update_inner(action);
        settle(state, task);
    }
}

fn ask(state: &mut State) {
    let pressed = press_named(|| state.summary(false), "Merge");
    act(state, pressed, "Merge");
}

/// Presses the control named `name` in the question.
fn answer(state: &mut State, name: &str) {
    let pressed = press_named(|| state.merge_question().expect("it asks"), name);
    act(state, pressed, name);
}

/// Merges, by the question it asks first.
fn press(state: &mut State) {
    ask(state);
    answer(state, "Squash and merge");
}

/// Sends the merge that was asked for and gives its answer, still to come.
fn send(state: &mut State) -> ActionTask {
    ask(state);
    let head = state.asked_message().expect("it asks").head.clone();
    state.update_merging(Action::Confirm { head })
}

fn says(title: &str, body: &str) -> Option<MergeMessage> {
    Some(MergeMessage {
        title: title.into(),
        body: body.into(),
    })
}

fn asked(state: &State) -> Vec<String> {
    element_texts(state.merge_question().expect("it asks"))
}

fn typed(text: &str) -> Action {
    Action::Body(text_editor::Action::Edit(text_editor::Edit::Paste(
        Arc::new(text.to_owned()),
    )))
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
        [("a".repeat(40), MergeMethod::Squash, None)]
    );
    assert_eq!(
        state.target().unwrap().pull_request.state.0,
        "MERGED",
        "the page says so without waiting to be read again"
    );
    assert!(said(&state).contains(&"Merged into main.".to_owned()));
    assert!(state.merge_control(false).is_none());
}

/// What the person is shown is what is sent: GitHub's message without the
/// lines that credit an AI, which they can put back, and with their changes.
#[test]
fn the_question_shows_the_message_that_is_sent() {
    let credit = "Co-authored-by: Claude <claude@example.com>";
    let proposed = format!("* Turn them\n\nCo-authored-by: Ann <ann@example.com>\n{credit}");
    let kept = "* Turn them\n\nCo-authored-by: Ann <ann@example.com>";
    let title = "Keep labels upright (#1)";
    let asking = || {
        let (mut state, api) = reviewing(READY);
        *api.merge_message.lock().unwrap() = Ok(says(title, &proposed));
        ask(&mut state);
        assert!(api.merges.lock().unwrap().is_empty(), "it asks first");
        (state, api)
    };
    let sent = |api: &ScriptedApi| api.merges.lock().unwrap()[0].2.clone();

    let (mut state, api) = asking();
    assert!(asked(&state).contains(&"Left out 1 line crediting an AI.".to_owned()));
    answer(&mut state, "Squash and merge");
    assert_eq!(sent(&api), says(title, kept));
    assert!(state.merge_question().is_none());

    let (mut state, api) = asking();
    answer(&mut state, "Put back");
    assert!(press_named(|| state.merge_question().unwrap(), "Put back").is_none());
    answer(&mut state, "Squash and merge");
    assert_eq!(sent(&api), says(title, &proposed));

    let (mut state, api) = asking();
    drop(state.update_merging(Action::Title("  Upright labels ".into())));
    drop(state.update_merging(Action::Body(text_editor::Action::SelectAll)));
    drop(state.update_merging(typed("Mine")));
    answer(&mut state, "Squash and merge");
    assert_eq!(sent(&api), says("Upright labels", "Mine"));

    let (mut state, api) = asking();
    drop(state.update_merging(Action::Title(" ".into())));
    let head = "a".repeat(40);
    drop(state.update_merging(Action::Confirm { head }));
    assert!(api.merges.lock().unwrap().is_empty(), "it needs a title");
}

/// A message the person changed is there again after another pull request, and
/// one they didn't is read anew.
#[test]
fn a_changed_message_waits_until_its_pull_request_is_merged() {
    let (mut state, api) = reviewing(READY);
    *api.merge_message.lock().unwrap() = Ok(says("One (#1)", ""));
    ask(&mut state);
    drop(state.update_merging(Action::Close));
    assert!(state.merge_question().is_none());
    assert!(state.merging.messages.is_empty());

    ask(&mut state);
    drop(state.update_merging(typed("Why")));
    drop(state.update(super::super::Action::Open(target(2))));
    assert!(state.merge_question().is_none(), "it isn't asked of #2");
    drop(state.update_merging(typed("Lost?")));
    drop(state.update(super::super::Action::Open(target(1))));
    finish_load(
        &mut state,
        Loaded {
            merge: Some(READY),
            ..loaded(Vec::new(), Vec::new())
        },
    );
    assert!(state.merge_question().is_none(), "nor again by itself");
    press(&mut state);
    assert_eq!(api.merges.lock().unwrap()[0].2, says("One (#1)", "Why"));
    assert!(state.merging.messages.is_empty());
}

#[test]
fn a_message_that_could_not_be_read_can_be_asked_for_again() {
    let (mut state, api) = reviewing(READY);
    *api.merge_message.lock().unwrap() = Err("offline".into());
    ask(&mut state);
    assert!(asked(&state).iter().any(|text| text.contains("offline")));
    let head = "a".repeat(40);
    drop(state.update_merging(Action::Confirm { head }));
    assert!(api.merges.lock().unwrap().is_empty());

    *api.merge_message.lock().unwrap() = Ok(says("One (#1)", ""));
    answer(&mut state, "Try again");
    answer(&mut state, "Squash and merge");
    assert_eq!(api.merges.lock().unwrap()[0].2, says("One (#1)", ""));
}

/// The question names a commit, and merges no other.
#[test]
fn commits_that_arrive_while_it_asks_are_not_merged() {
    let (mut state, api) = reviewing(READY);
    ask(&mut state);
    state.context.as_mut().unwrap().head_oid = "d".repeat(40);
    assert!(
        asked(&state)
            .iter()
            .any(|text| text.contains("new commits"))
    );
    for head in ["a", "d"] {
        let head = head.repeat(40);
        drop(state.update_merging(Action::Confirm { head }));
    }
    assert!(api.merges.lock().unwrap().is_empty());
}

#[test]
fn escape_and_cancel_put_the_question_away() {
    let (mut state, _) = reviewing(READY);
    assert!(state.review_escape().is_none());
    ask(&mut state);
    let escape = state.review_escape().expect("Escape answers it");
    drop(state.update(escape));
    assert!(state.merge_question().is_none());
    assert!(state.review_escape().is_none());
    ask(&mut state);
    answer(&mut state, "Cancel");
    assert!(state.merge_question().is_none());
}

#[test]
fn a_second_press_sends_nothing_while_the_first_is_under_way() {
    let (mut state, api) = reviewing(READY);
    let first = send(&mut state);
    assert!(element_texts(state.summary(false)).contains(&"Merging…".to_owned()));
    assert!(!can_press(&state, "Merging…"));
    let second = state.update_merging(Action::Ask);
    settle(&mut state, second);
    assert!(state.merge_question().is_none());
    assert!(api.merges.lock().unwrap().is_empty());
    settle(&mut state, first);
    assert_eq!(api.merges.lock().unwrap().len(), 1);
}

/// What the page shows can be out of date. Everything it relies on is asked
/// for again, and nothing is sent once that no longer holds.
///
/// Merging one pull request leaves GitHub working out the next one's state. It
/// may let an administrator past the branch's rules, so that isn't sent either.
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
            (pull_request(1), with(MergeStatus::Unknown, None)),
            "#1 wasn't merged: GitHub is still working out whether it can be.",
        ),
        (
            (
                pull_request(1),
                with(MergeStatus::Unknown, Some(ChecksOutcome::Passed)),
            ),
            "#1 wasn't merged: GitHub is still working out whether it can be.",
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
        *api.refreshed.lock().unwrap() = Some(now);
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
        let merging = send(&mut state);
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
    let asked = state.update_merging(Action::Ask);
    settle(&mut state, asked);
    assert!(state.merge_question().is_none());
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
