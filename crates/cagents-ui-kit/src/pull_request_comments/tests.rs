use super::*;
use crate::candidates::items::Given;

fn about(number: u64) -> About {
    About::new(
        format!("https://github.com/o/r/pull/{number}"),
        Some("branch"),
        Some(&"a".repeat(40)),
    )
    .unwrap()
}

fn typed(state: &mut State, about: &About, text: &str) {
    for letter in text.chars() {
        state.update(
            about,
            Action::Edit(text_editor::Action::Edit(text_editor::Edit::Insert(letter))),
            Instant::now(),
        );
    }
}

fn texts(state: &State, about: &About) -> Vec<String> {
    state.pages[about.key()]
        .shown()
        .into_iter()
        .map(|shown| shown.text.to_owned())
        .collect()
}

fn comment(id: Uuid, text: &str, revision: u32) -> Comment {
    Comment {
        id,
        at_unix_ms: 1,
        text: text.to_owned(),
        revision,
        place: None,
        head: None,
        pull_request: None,
        given: None,
    }
}

fn record(comments: Vec<Comment>) -> Result<Option<Vec<ItemRecord>>, String> {
    Ok(Some(vec![ItemRecord {
        comments,
        ..ItemRecord::default()
    }]))
}

/// What the daemon is asked, as it would then have it.
fn sent(request: Option<ItemRequest>) -> (Uuid, String) {
    match request {
        Some(ItemRequest::Comment { id, text, .. } | ItemRequest::Reword { id, text, .. }) => {
            (id, text)
        }
        request => panic!("not a comment: {request:?}"),
    }
}

/// A page whose comments were read, holding `text` as its only one.
fn with_comment(text: &str) -> (State, About, Uuid) {
    let (mut state, about, id) = (State::default(), about(7), Uuid::new_v4());
    assert!(matches!(state.read(&about), Some(ItemRequest::Read { .. })));
    state.answered(about.key(), record(vec![comment(id, text, 0)]));
    (state, about, id)
}

#[test]
fn a_comment_shows_at_once_and_stays_until_the_daemon_has_it() {
    let (mut state, about) = (State::default(), about(7));
    typed(&mut state, &about, "  Looks right ");
    let effects = state.update(&about, Action::Keep, Instant::now());
    assert_eq!(effects, [Effect::Save, Effect::Leave]);
    assert_eq!(texts(&state, &about), ["Looks right"]);
    assert_eq!(state.pages[about.key()].written(), "");

    let request = state.read(&about);
    assert!(
        matches!(&request, Some(ItemRequest::Comment { item, head, .. })
        if item.pull_request.as_deref() == Some("https://github.com/o/r/pull/7")
            && head.as_deref() == Some("a".repeat(40).as_str()))
    );
    let (id, text) = sent(request);
    assert_eq!(state.read(&about), None, "one request at a time");
    assert!(!state.drafts().is_empty());

    assert_eq!(
        state.answered(about.key(), record(vec![comment(id, &text, 0)])),
        None
    );
    assert_eq!(texts(&state, &about), ["Looks right"]);
    assert!(state.drafts().is_empty(), "the daemon has it all");
}

#[test]
fn nothing_is_kept_of_an_empty_field_or_one_that_is_too_long() {
    let (mut state, about) = (State::default(), about(7));
    typed(&mut state, &about, "  ");
    assert!(
        state
            .update(&about, Action::Keep, Instant::now())
            .is_empty()
    );

    state
        .pages
        .get_mut(about.key())
        .unwrap()
        .put(&"x".repeat(MAX_TEXT_BYTES + 1));
    for action in [Action::Keep, Action::Step(1)] {
        assert!(state.update(&about, action, Instant::now()).is_empty());
        assert_eq!(state.pages[about.key()].refusal, Some(TOO_LONG));
    }
    assert!(state.pages[about.key()].writes.is_empty());
}

/// What was typed, or kept while the daemon was away, is there after the
/// window was closed.
#[test]
fn an_unfinished_comment_survives_a_restart() {
    let (seven, eight) = (about(7), about(8));
    let mut state = State::default();
    typed(&mut state, &seven, "not yet");
    typed(&mut state, &eight, "kept");
    state.update(&eight, Action::Keep, Instant::now());
    sent(state.read(&eight));
    let unkept = state
        .answered(eight.key(), Err("no daemon".to_owned()))
        .expect("it isn't kept");
    assert_eq!(unkept.notice, "Your comment on #8 in r isn't saved yet.");

    let saved = serde_json::to_string(&state.drafts()).unwrap();
    let mut state = State::restored(&serde_json::from_str(&saved).unwrap());
    assert_eq!(state.pages[seven.key()].written(), "not yet");
    assert_eq!(texts(&state, &eight), ["kept"]);
    assert_eq!(state.reconnected(), [eight.key().clone()]);
    assert_eq!(sent(state.write(eight.key())).1, "kept");
}

/// A comment whose answer was lost is not kept twice.
#[test]
fn a_lost_answer_is_settled_by_the_next_read() {
    let (mut state, about) = (State::default(), about(7));
    typed(&mut state, &about, "once");
    state.update(&about, Action::Keep, Instant::now());
    let (id, _) = sent(state.read(&about));
    assert!(
        state
            .answered(about.key(), Err("lost".to_owned()))
            .is_some()
    );
    assert!(matches!(state.read(&about), Some(ItemRequest::Read { .. })));
    state.answered(about.key(), record(vec![comment(id, "once", 0)]));
    assert_eq!(texts(&state, &about), ["once"]);
    assert!(state.drafts().is_empty());
    assert_eq!(state.read(&about), None);
}

#[test]
fn a_comment_that_cant_be_kept_waits_for_try_again() {
    let (mut state, about) = (State::default(), about(7));
    typed(&mut state, &about, "later");
    state.update(&about, Action::Keep, Instant::now());
    sent(state.read(&about));
    state.answered(about.key(), Ok(None));
    assert!(matches!(state.read(&about), Some(ItemRequest::Read { .. })));
    state.answered(about.key(), Ok(None));
    assert_eq!(state.read(&about), None, "it doesn't ask over and over");
    assert!(!state.wants_read(&about));
    assert!(matches!(
        state.pages[about.key()].shown()[0].standing,
        Standing::Failed(OUTDATED)
    ));

    state.update(&about, Action::Again, Instant::now());
    assert_eq!(sent(state.read(&about)).1, "later");
}

/// Changing a comment leaves what was being written for afterwards.
#[test]
fn rewording_gives_the_field_back_as_it_was() {
    let (mut state, about, id) = with_comment("first");
    typed(&mut state, &about, "half");
    let effects = state.update(&about, Action::Reword(id), Instant::now());
    assert_eq!(effects, [Effect::Save, Effect::Focus]);
    assert_eq!(state.pages[about.key()].written(), "first");
    typed(&mut state, &about, "!");
    state.update(&about, Action::Keep, Instant::now());
    assert_eq!(texts(&state, &about), ["first!"]);
    assert_eq!(state.pages[about.key()].written(), "half");
    assert!(matches!(
        state.read(&about),
        Some(ItemRequest::Reword { id: changed, revision: 0, text, .. })
            if changed == id && text == "first!"
    ));

    state.answered(about.key(), record(vec![comment(id, "first!", 1)]));
    state.update(&about, Action::Reword(id), Instant::now());
    typed(&mut state, &about, "?");
    state.update(&about, Action::StopRewording, Instant::now());
    assert_eq!(texts(&state, &about), ["first!"]);
    assert_eq!(state.pages[about.key()].written(), "half");
    assert_eq!(state.read(&about), None);
}

/// A comment that was changed after its answer was lost becomes a change to
/// the one the daemon turns out to have.
#[test]
fn a_comment_changed_after_a_lost_answer_is_changed_there() {
    let (mut state, about) = (State::default(), about(7));
    typed(&mut state, &about, "a");
    state.update(&about, Action::Keep, Instant::now());
    let (id, _) = sent(state.read(&about));
    state.answered(about.key(), Err("lost".to_owned()));
    state.update(&about, Action::Reword(id), Instant::now());
    typed(&mut state, &about, "b");
    state.update(&about, Action::Keep, Instant::now());
    assert_eq!(sent(state.read(&about)), (id, "ab".to_owned()));
    let refused = Err("another comment has this ID".to_owned());
    assert!(state.answered(about.key(), refused).is_some());
    assert!(matches!(state.read(&about), Some(ItemRequest::Read { .. })));
    state.answered(about.key(), record(vec![comment(id, "a", 0)]));
    assert_eq!(texts(&state, &about), ["ab"]);
    assert!(matches!(
        state.read(&about),
        Some(ItemRequest::Reword { id: changed, revision: 0, text, .. })
            if changed == id && text == "ab"
    ));
    state.answered(about.key(), record(vec![comment(id, "ab", 1)]));
    assert_eq!(texts(&state, &about), ["ab"]);
    assert!(state.drafts().is_empty());
}

#[test]
fn a_removed_comment_is_gone_at_once_and_back_if_it_wasnt_removed() {
    let (mut state, about, id) = with_comment("wrong");
    state.update(&about, Action::Remove(id), Instant::now());
    assert!(texts(&state, &about).is_empty());
    assert!(matches!(
        state.read(&about),
        Some(ItemRequest::Remove { id: gone, revision: 0, .. }) if gone == id
    ));
    let unkept = state
        .answered(about.key(), Err("no daemon".to_owned()))
        .unwrap();
    assert_eq!(unkept.notice, "Your comment on #7 in r isn't deleted yet.");
    assert_eq!(texts(&state, &about), ["wrong"]);

    state.update(&about, Action::Again, Instant::now());
    assert!(matches!(
        state.read(&about),
        Some(ItemRequest::Remove { .. })
    ));
    state.answered(about.key(), record(Vec::new()));
    assert!(texts(&state, &about).is_empty());
    assert!(state.drafts().is_empty());
}

/// The arrows move through the lines of a comment and leave it from its
/// first and last, where a held arrow stops.
#[test]
fn an_arrow_leaves_the_field_from_its_first_or_last_line() {
    let (mut state, about) = (State::default(), about(7));
    let start = Instant::now();
    assert_eq!(
        state.update(&about, Action::Step(1), start),
        [Effect::Walk(1)],
        "an empty field is in nobody's way"
    );
    state.pages.get_mut(about.key()).unwrap().put("one\ntwo");
    let step = |state: &mut State, step, after| {
        state.update(
            &about,
            Action::Step(step),
            start + Duration::from_millis(after),
        )
    };
    assert!(step(&mut state, -1, 0).is_empty(), "up to the first line");
    assert!(step(&mut state, -1, 100).is_empty(), "still held");
    assert!(step(&mut state, -1, 200).is_empty(), "still held");
    assert_eq!(step(&mut state, -1, 600), [Effect::Walk(-1)]);
    assert!(step(&mut state, 1, 1_000).is_empty(), "down to the last");
    assert_eq!(step(&mut state, 1, 1_400), [Effect::Walk(1)]);
}

#[test]
fn a_page_is_read_again_only_after_something_changed() {
    let (mut state, about, _) = with_comment("first");
    assert!(!state.wants_read(&about));
    assert_eq!(state.read(&about), None);
    state.changed();
    assert!(state.wants_read(&about));
    let other = Uuid::new_v4();
    assert!(matches!(state.read(&about), Some(ItemRequest::Read { .. })));
    assert!(!state.wants_read(&about));
    let mut given = comment(other, "second", 1);
    given.given = Some(Given {
        revision: 1,
        at_unix_ms: 2,
        session: None,
    });
    state.answered(about.key(), record(vec![given]));
    assert_eq!(texts(&state, &about), ["second"]);
}

/// One pull request has one page, however its address is written, and one
/// that is still opening has it too.
#[test]
fn a_pull_request_has_one_page_whatever_its_address() {
    let loaded = About::new("https://github.com/O/R/pull/7".into(), Some("b"), None).unwrap();
    let opening = About::new("https://github.com/o/r/pull/7/".into(), None, Some("short")).unwrap();
    assert_eq!(loaded.key(), opening.key());
    assert_eq!(opening.head, None);
    assert_eq!(opening.branch, "pull/7");
    assert_eq!(
        About::new("https://github.com/o/r/issues/7".into(), None, None),
        None
    );
}
