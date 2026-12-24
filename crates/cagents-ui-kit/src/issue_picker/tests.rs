use super::*;
use crate::github::OpenIssue;

fn atlas() -> GitHubRepoKey {
    GitHubRepoKey::new("github.com", None, "octo-org", "atlas").unwrap()
}

fn issue(number: u64, title: &str, labels: &[&str]) -> OpenIssue {
    OpenIssue {
        number,
        title: title.into(),
        url: format!("https://github.com/octo-org/atlas/issues/{number}"),
        labels: labels.iter().map(|label| (*label).to_owned()).collect(),
        taken_by: None,
    }
}

fn taken(number: u64, by: u64, author: Option<&str>) -> OpenIssue {
    OpenIssue {
        taken_by: Some(LinkedPullRequest {
            number: by,
            url: format!("https://github.com/octo-org/atlas/pull/{by}"),
            author: author.map(str::to_owned),
        }),
        ..issue(number, "Taken", &[])
    }
}

fn page(issues: Vec<OpenIssue>, next: Option<&str>) -> OpenIssuePage {
    OpenIssuePage {
        issues,
        next_cursor: next.map(str::to_owned),
    }
}

/// Five issues, one of them taken, on one page.
fn picker() -> State {
    let mut state = State::new(atlas(), "test".into(), None);
    let issues = vec![
        issue(844, "Search is slow", &["performance"]),
        taken(843, 1301, Some("ada-example")),
        issue(842, "The legend is empty", &["bug"]),
        issue(841, "Search forgets its words", &["bug"]),
        issue(97, "Tags", &[]),
    ];
    assert_eq!(state.add(page(issues, None), |_| None), None);
    state
}

fn shown(state: &State) -> Vec<u64> {
    let number = |place: &usize| state.rows[*place].issue.number;
    state.shown.iter().map(number).collect()
}

fn attached(state: &mut State) -> Vec<u64> {
    match state.update(Action::Attach) {
        Some(Effect::Attach(attached)) => {
            assert_eq!(attached.repository, "octo-org/atlas");
            attached.issues.iter().map(|issue| issue.number).collect()
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn issues_can_be_ticked_while_the_rest_are_read() {
    let mut state = State::new(atlas(), "test".into(), None);
    assert_eq!(
        state.add(page(vec![issue(3, "C", &[])], Some("next")), |_| None),
        Some(Effect::Read(Some("next".into())))
    );
    state.update(Action::Toggle(3));
    state.fail(Some("next".into()), "Offline.".into());
    assert_eq!(
        state.update(Action::Retry),
        Some(Effect::Read(Some("next".into())))
    );
    assert_eq!(state.update(Action::Retry), None);
    state.add(
        page(vec![issue(2, "B", &[]), issue(3, "C", &[])], None),
        |_| None,
    );
    assert_eq!(shown(&state), [3, 2]);
    assert_eq!(attached(&mut state), [3]);
}

#[test]
fn the_search_finds_numbers_titles_and_labels() {
    let mut state = picker();
    for (query, found) in [
        ("", vec![844, 843, 842, 841, 97]),
        ("search", vec![844, 841]),
        ("SEARCH bug", vec![841]),
        ("#84", vec![844, 843, 842, 841]),
        ("842", vec![842]),
        ("bug", vec![842, 841]),
        ("nothing", vec![]),
    ] {
        state.update(Action::Search(query.into()));
        assert_eq!(shown(&state), found, "{query}");
    }
}

#[test]
fn enter_ticks_the_first_match_and_then_attaches() {
    let mut state = picker();
    // Nothing is chosen, so there is nothing to attach.
    assert_eq!(state.update(Action::Submit), None);
    for query in ["841", "tags", "843"] {
        state.update(Action::Search(query.into()));
        assert_eq!(state.update(Action::Submit), None);
    }
    // The taken one is not a match Enter can take.
    assert_eq!(state.query, "843");
    state.update(Action::Search(String::new()));
    assert!(matches!(
        state.update(Action::Submit),
        Some(Effect::Attach(_))
    ));
    assert_eq!(attached(&mut state), [841, 97]);
    // Ticking leaves the rows where they were.
    assert_eq!(shown(&state), [844, 843, 842, 841, 97]);
    state.update(Action::Type("s".into()));
    assert_eq!(state.query, "s");
}

#[test]
fn an_issue_somebody_has_says_who_and_cannot_be_ticked() {
    let mut state = State::new(atlas(), "test".into(), None);
    let issues = vec![
        taken(1, 11, Some("ada-example")),
        taken(2, 12, Some("ada-example")),
        taken(3, 13, None),
    ];
    state.add(page(issues, None), |linked| {
        (linked.number == 12).then(|| "Fix the legend".to_owned())
    });
    let says: Vec<_> = state
        .rows
        .iter()
        .filter_map(|row| row.taken.as_deref())
        .collect();
    assert_eq!(
        says,
        [
            "ada-example has it in #11",
            "“Fix the legend” has it in #12",
            "Taken by #13"
        ]
    );
    state.update(Action::Toggle(1));
    assert!(state.ticked.is_empty() && state.stop().is_none());
}

#[test]
fn a_pasted_list_is_ticked_and_says_what_was_left_out() {
    let mut state = picker();
    state.update(Action::Search("legend".into()));
    state.update(Action::Paste(
        "#97\n#844\n#843\n#5\nocto-org/other#6\nOcto-Org/atlas#841".into(),
    ));
    assert_eq!(state.ticked, [97, 844, 841]);
    assert_eq!(shown(&state), [97, 844, 841, 843, 842]);
    assert_eq!(
        state.left_out(),
        ["Not open here: octo-org/other#6, #5", "Already taken: #843"]
    );
    // A second paste adds to what is chosen, and speaks for itself.
    state.update(Action::Search("842, 841".into()));
    state.update(Action::Submit);
    assert_eq!(state.ticked, [97, 844, 841, 842]);
    assert!(state.left_out().is_empty() && state.query.is_empty());
    state.update(Action::Paste("1 2 3 4 5 6 7".into()));
    assert_eq!(
        state.left_out(),
        ["Not open here: #1, #2, #3, #4, #5 and 2 more"]
    );
}

#[test]
fn a_paste_waits_for_the_pages_its_issues_may_be_on() {
    let mut state = State::new(atlas(), "test".into(), None);
    state.add(page(vec![issue(9, "I", &[])], Some("next")), |_| None);
    state.update(Action::Paste("9 8 7".into()));
    assert!(state.left_out().is_empty());
    assert_eq!(state.update(Action::Attach), None);
    state.add(page(vec![issue(8, "H", &[])], None), |_| None);
    assert_eq!(state.left_out(), ["Not open here: #7"]);
    assert_eq!(attached(&mut state), [9, 8]);
}

#[test]
fn a_paste_names_what_a_page_that_failed_kept_from_it() {
    let mut state = State::new(atlas(), "test".into(), None);
    state.add(page(vec![issue(9, "I", &[])], Some("next")), |_| None);
    state.update(Action::Paste("9 8 7 octo-org/other#6".into()));
    state.fail(Some("next".into()), "Offline.".into());
    assert_eq!(
        state.left_out(),
        ["Not open here: octo-org/other#6", "Couldn't read: #8, #7"]
    );
    // What was read can go without them, now that it says so.
    assert!(state.can_attach());
    state.update(Action::Retry);
    assert!(!state.can_attach());
    state.add(
        page(vec![issue(8, "H", &[]), issue(7, "G", &[])], None),
        |_| None,
    );
    assert_eq!(state.left_out(), ["Not open here: octo-org/other#6"]);
    assert_eq!(attached(&mut state), [9, 8, 7]);
}

#[test]
fn choosing_again_starts_from_what_is_attached() {
    let mut state = picker();
    state.update(Action::Toggle(97));
    state.update(Action::Toggle(841));
    let Some(Effect::Attach(before)) = state.update(Action::Attach) else {
        panic!("two issues are chosen");
    };
    let mut again = State::new(atlas(), "test".into(), Some(&before));
    assert_eq!(shown(&again), [97, 841]);
    // One of them was taken meanwhile. It stays until it is unticked.
    let issues = vec![
        issue(842, "The legend is empty", &[]),
        taken(841, 1302, None),
    ];
    again.add(page(issues, None), |_| None);
    assert_eq!(shown(&again), [97, 841, 842]);
    assert_eq!(attached(&mut again), [97, 841]);
    again.update(Action::Toggle(841));
    again.update(Action::Toggle(841));
    assert_eq!(attached(&mut again), [97]);
}
