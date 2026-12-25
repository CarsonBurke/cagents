use super::*;
use crate::agent::ActivityState;

fn channel(title: &str, attention: AttentionSummary) -> ElsewhereChannel {
    ElsewhereChannel {
        id: ChannelId::new(),
        title: title.into(),
        open: true,
        attention,
    }
}

fn project(device: &str, channels: Vec<ElsewhereChannel>) -> ElsewhereProject {
    ElsewhereProject {
        device: device.into(),
        computer: ElsewhereComputer {
            target: device.into(),
            device_id: None,
        },
        repository: "/home/user/cagents".into(),
        name: "cagents".into(),
        channels,
        away: None,
    }
}

fn waiting() -> AttentionSummary {
    AttentionSummary::card(Some(ActivityState::Question), false, None)
}

fn working() -> AttentionSummary {
    AttentionSummary::card(Some(ActivityState::Working), false, None)
}

fn model(projects: Vec<ElsewhereProject>) -> SidebarModel {
    let mut model = SidebarModel::ready(SidebarMode::Expanded, Vec::new());
    model.elsewhere = projects.into_iter().map(Arc::new).collect();
    model
}

/// The listed projects, as computer, folded, and channel titles.
fn shown(model: &SidebarModel, state: &SidebarState) -> Vec<(String, bool, Vec<String>)> {
    listed(&model.elsewhere, &state.nav, false)
        .into_iter()
        .map(|row| {
            (
                row.project.device.clone(),
                row.folded,
                row.channels
                    .iter()
                    .map(|channel| channel.title.clone())
                    .collect(),
            )
        })
        .collect()
}

fn search(state: &mut SidebarState, query: &str) {
    if !state.nav.controls_expanded {
        state.apply(&SidebarAction::ToggleControls);
    }
    state.apply(&SidebarAction::SearchChanged(query.into()));
}

/// The same path and name on two computers are two projects: each keeps its
/// own channels, its own fold and its own way there.
#[test]
fn the_same_folder_on_two_computers_is_two_projects() {
    let mut attic = project("attic", vec![channel("fix the build", working())]);
    attic.computer.device_id = Some("b6fee368-3b3e-415a-b33b-5c271ed98ba6".parse().unwrap());
    let model = model(vec![
        project("studio", vec![channel("fix the build", working())]),
        attic,
    ]);
    let mut state = SidebarState::default();
    state.apply(&SidebarAction::ToggleElsewhere(model.elsewhere[0].key()));
    let title = || vec!["fix the build".to_owned()];
    assert_eq!(
        shown(&model, &state),
        [
            ("studio".to_owned(), true, title()),
            ("attic".to_owned(), false, title())
        ]
    );

    // A search shows what it finds, folded or not, and Enter opens the
    // first of them on the computer it is on.
    search(&mut state, "attic");
    assert_eq!(
        shown(&model, &state),
        [("attic".to_owned(), false, title())]
    );
    assert_eq!(
        first_elsewhere_result(&model, &state, false),
        Some((
            model.elsewhere[1].computer.clone(),
            model.elsewhere[1].channels[0].id
        )),
        "with the computer's identity, not its name alone"
    );
    search(&mut state, "build");
    assert_eq!(shown(&model, &state).len(), 2);
    search(&mut state, "nothing like it");
    assert!(shown(&model, &state).is_empty());
    assert_eq!(first_elsewhere_result(&model, &state, false), None);
    search(&mut state, "");
    assert_eq!(first_elsewhere_result(&model, &state, false), None);
}

/// Attention lists only the channels that need the user. Those of a computer
/// that can't be asked whether they still do stay, and a list left empty says
/// that it couldn't be.
#[test]
fn attention_lists_what_needs_the_user_there() {
    let mut model = model(vec![project(
        "studio",
        vec![channel("asks", waiting()), channel("works", working())],
    )]);
    let mut state = SidebarState::default();
    state.apply(&SidebarAction::SetFilter(SidebarFilter::Attention));
    assert_eq!(
        shown(&model, &state),
        [("studio".to_owned(), false, vec!["asks".to_owned()])]
    );

    Arc::make_mut(&mut model.elsewhere[0]).away = Some("studio isn’t answering.".into());
    assert_eq!(shown(&model, &state)[0].2, ["asks"]);
    assert!(unasked(&model.elsewhere).unwrap().contains("studio"));
    state.apply(&SidebarAction::SetFilter(SidebarFilter::All));
    assert_eq!(
        shown(&model, &state)[0].2.len(),
        2,
        "its rows stay in the whole list"
    );
}

/// The rail draws the channels worth a glance, and its header still counts
/// the rest.
#[test]
fn the_rail_draws_only_news() {
    let mut channels = vec![channel("asks", waiting()), channel("works", working())];
    channels.extend((0..300).map(|_| channel("idle", AttentionSummary::default())));
    let model = model(vec![project("studio", channels)]);
    let mut state = SidebarState::default();
    let row = |state: &SidebarState| {
        let row = listed(&model.elsewhere, &state.nav, true).remove(0);
        (row.channels.len(), row.matching)
    };
    assert_eq!(row(&state), (2, 302));
    assert_eq!(shown(&model, &state)[0].2.len(), 302, "the open list");
    search(&mut state, "idle");
    assert_eq!(row(&state), (300, 300), "a search shows its matches");
}

/// Rows hold still under the pointer as this window's own do: one that no
/// longer needs the user stays, and only a request joins.
#[test]
fn rows_hold_still_under_the_pointer() {
    for compact in [false, true] {
        let mut model = model(vec![project(
            "studio",
            vec![
                channel("first", waiting()),
                channel("second", AttentionSummary::default()),
                channel("third", waiting()),
            ],
        )]);
        let mut state = SidebarState::default();
        if !compact {
            state.apply(&SidebarAction::SetFilter(SidebarFilter::Attention));
        }
        let titles = |model: &SidebarModel, state: &SidebarState| -> Vec<String> {
            listed(&model.elsewhere, &state.nav, compact)
                .into_iter()
                .flat_map(|row| row.channels)
                .map(|channel| channel.title.clone())
                .collect()
        };
        let say = |model: &mut SidebarModel, index: usize, attention| {
            Arc::make_mut(&mut model.elsewhere[0]).channels[index].attention = attention;
        };
        state.hover_list(&model, compact, true);
        say(&mut model, 0, AttentionSummary::default());
        assert_eq!(titles(&model, &state), ["first", "third"]);
        // Not a request, so it waits for the pointer to leave.
        let failed = AttentionSummary::card(None, true, Some(UpdateConcern::Failed));
        say(&mut model, 1, failed);
        assert_eq!(titles(&model, &state), ["first", "third"]);
        say(&mut model, 1, waiting());
        state.follow_list(&model, compact);
        say(&mut model, 1, AttentionSummary::default());
        assert_eq!(titles(&model, &state), ["first", "second", "third"]);
        state.hover_list(&model, compact, false);
        assert_eq!(titles(&model, &state), ["third"]);
    }
}

/// Folds are kept with the window's view, and a view saved before there
/// were any still opens.
#[test]
fn a_fold_is_kept_with_the_view() {
    let project = project("studio", vec![channel("works", working())]);
    let mut state = SidebarState::default();
    let before = serde_json::to_value(state.saved_view()).unwrap();
    assert!(
        before.get("folded_elsewhere").is_none(),
        "one computer's view is saved as it was"
    );
    state.apply(&SidebarAction::ToggleElsewhere(project.key()));
    let saved = serde_json::to_string(&state.saved_view()).unwrap();
    let mut restored = SidebarState::default();
    restored.restore_view(serde_json::from_str(&saved).unwrap());
    let model = model(vec![project]);
    assert!(shown(&model, &restored)[0].1);
    restored.restore_view(serde_json::from_value(before).unwrap());
    assert!(!shown(&model, &restored)[0].1);
}

/// Another computer's rows are no project of this window's: a window with
/// none of its own still offers to open one.
#[test]
fn another_computers_rows_are_not_this_windows() {
    let model = model(vec![project("studio", Vec::new())]);
    assert!(model.has_rows());
    assert!(!model.has_project_rows());
    assert!(model.listed_repositories().is_empty());
}
