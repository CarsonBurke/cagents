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
        link: None,
        joined: None,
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

/// The projects under a header of their own, as computers, folded, and
/// channel titles.
fn shown(model: &SidebarModel, state: &SidebarState) -> Vec<(String, bool, Vec<String>)> {
    Blocks::of(&model.elsewhere, &model.projects, &state.nav, false)
        .rest
        .iter()
        .map(|block| {
            (
                block.computers(),
                block.folded,
                block
                    .rows
                    .iter()
                    .flat_map(|row| titles(&row.channels))
                    .collect(),
            )
        })
        .collect()
}

fn titles(channels: &[&ElsewhereChannel]) -> Vec<String> {
    channels
        .iter()
        .map(|channel| channel.title.clone())
        .collect()
}

/// The copies listed under this window's first project, as computer and
/// channel titles, or `None` for one the list leaves out.
fn beneath(
    model: &SidebarModel,
    state: &SidebarState,
    compact: bool,
) -> Vec<(String, Option<Vec<String>>)> {
    Blocks::of(&model.elsewhere, &model.projects, &state.nav, compact)
        .take(model.projects[0].id)
        .into_iter()
        .map(|copy| {
            (
                copy.project.device.clone(),
                copy.channels.as_deref().map(titles),
            )
        })
        .collect()
}

/// A project of this window's at the path every other computer has it at too.
fn own(name: &str) -> SidebarProject {
    SidebarProject::new(
        ProjectId::new(),
        RepositoryId(uuid::Uuid::new_v4()),
        name.into(),
        "/home/user/cagents".into(),
        Vec::new(),
        Vec::new(),
    )
}

fn device_id(number: u128) -> DeviceId {
    uuid::Uuid::from_u128(number).to_string().parse().unwrap()
}

/// `projects`, each linked with the others and with this window's project at
/// `here`.
fn linked(here: Option<&str>, mut projects: Vec<ElsewhereProject>) -> Vec<ElsewhereProject> {
    let first = projects[0].key();
    let shared = projects.len() > 1;
    for (index, project) in projects.iter_mut().enumerate() {
        project.link = Some(device_id(index as u128 + 1));
        project.joined = Some(ElsewhereJoin {
            here: here.map(Into::into),
            first: first.clone(),
            shared,
        });
    }
    projects
}

/// A window with its own project `cagents`, linked with `projects`.
fn beside_own(projects: Vec<ElsewhereProject>) -> SidebarModel {
    let mut model = SidebarModel::ready(SidebarMode::Expanded, vec![own("cagents")]);
    model.elsewhere = linked(Some("/home/user/cagents"), projects)
        .into_iter()
        .map(Arc::new)
        .collect();
    model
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
        let row = listed(&model.elsewhere, &model.projects, &state.nav, true).remove(0);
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
            listed(&model.elsewhere, &model.projects, &state.nav, compact)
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

/// A linked copy is listed under this window's header and nowhere else, and
/// a window that doesn't list its own copy lists the others' as before.
#[test]
fn a_linked_project_is_under_this_windows_header() {
    let mut model = beside_own(vec![
        project("fw16", vec![channel("fix the build", waiting())]),
        project("studio", vec![channel("tidy up", working())]),
    ]);
    let state = SidebarState::default();
    let title = |title: &str| Some(vec![title.to_owned()]);
    assert_eq!(
        beneath(&model, &state, false),
        [
            ("fw16".to_owned(), title("fix the build")),
            ("studio".to_owned(), title("tidy up")),
        ]
    );
    assert!(shown(&model, &state).is_empty());

    // Closed here, the other two still go together, under the first.
    SharedRevisioned::set(&mut model.projects, Vec::new());
    assert_eq!(
        shown(&model, &state),
        [(
            "fw16, studio".to_owned(),
            false,
            vec!["fix the build".to_owned(), "tidy up".to_owned()]
        )]
    );
    // The same path alone never joins two projects.
    let mut unlinked = project("fw16", Vec::new());
    unlinked.link = Some(device_id(1));
    let mut model = SidebarModel::ready(SidebarMode::Expanded, vec![own("cagents")]);
    model.elsewhere = vec![Arc::new(unlinked)].into();
    assert!(beneath(&model, &state, false).is_empty());
    assert_eq!(shown(&model, &state).len(), 1);
}

/// Two computers' copies with none here fold as one, whichever the search
/// leaves, and are only ever separated: neither is linked further from there.
#[test]
fn two_other_computers_share_one_header() {
    let copies = linked(
        None,
        vec![
            project("studio", vec![channel("tidy up", working())]),
            project("fw16", vec![channel("fix the build", waiting())]),
        ],
    );
    let mut model = model(copies);
    let mut state = SidebarState::default();
    state.apply(&SidebarAction::ToggleElsewhere(model.elsewhere[0].key()));
    let both = vec!["tidy up".to_owned(), "fix the build".to_owned()];
    assert_eq!(
        shown(&model, &state),
        [("studio, fw16".to_owned(), true, both)]
    );
    search(&mut state, "fix");
    assert_eq!(
        shown(&model, &state),
        [(
            "studio, fw16".to_owned(),
            false,
            vec!["fix the build".to_owned()]
        )]
    );
    search(&mut state, "");

    // One that doesn't answer keeps its place and its rows.
    Arc::make_mut(&mut model.elsewhere[0]).away = Some("studio isn’t answering.".into());
    assert_eq!(shown(&model, &state)[0].2.len(), 2);
    let separations: Vec<_> = model
        .elsewhere
        .iter()
        .map(|project| project.separation(true).unwrap())
        .collect();
    assert_eq!(separations[0].0, "List studio’s copy separately");
    assert_eq!(
        separations[1].1,
        SidebarAction::SeparateElsewhere(Location {
            device: device_id(2),
            path: "/home/user/cagents".into(),
        })
    );
}

/// The folded header sums up what the answering computers' agents do, and
/// says of each where it is.
#[test]
fn a_folded_header_counts_only_computers_that_answer() {
    let mut model = beside_own(vec![
        project("fw16", vec![channel("asks", waiting())]),
        project("studio", vec![channel("asks too", waiting())]),
    ]);
    let state = SidebarState::default();
    let copies = |model: &SidebarModel| {
        let copies = Blocks::of(&model.elsewhere, &model.projects, &state.nav, false)
            .take(model.projects[0].id);
        (news(&copies), described(&copies, true))
    };
    let mut two = waiting();
    two.add(waiting());
    assert_eq!(copies(&model).0, two);
    Arc::make_mut(&mut model.elsewhere[1]).away = Some("studio isn’t answering.".into());
    let (sum, lines) = copies(&model);
    assert_eq!(sum, waiting());
    assert!(lines[0].starts_with("Also on fw16: 1 channel, 1 agent "));
    assert_eq!(
        lines[1],
        "Also on studio: 1 channel. studio isn’t answering."
    );
    assert_eq!(
        beneath(&model, &state, false)[1],
        ("studio".to_owned(), Some(vec!["asks too".to_owned()])),
        "its rows keep their place"
    );
}

/// A search that finds only another computer's channel keeps this window's
/// header above it, and Enter opens that channel rather than the header's
/// project. One that finds the project by name shows the whole block.
#[test]
fn a_search_keeps_the_header_of_what_it_finds() {
    let mut model = beside_own(vec![project(
        "fw16",
        vec![
            channel("fix the build", waiting()),
            channel("tidy up", working()),
        ],
    )]);
    // Two names for one project, which a link by hand allows.
    SharedRevisioned::set(&mut model.projects, vec![own("console")]);
    let id = model.projects[0].id;
    let mut state = SidebarState::default();
    search(&mut state, "build");
    assert_eq!(
        visible_selection_rows(&model, &state, false),
        [SelectionRow::Project(id)]
    );
    assert!(listed_for_elsewhere(&model, &state, false, id));
    assert_eq!(
        first_elsewhere_result(&model, &state, false),
        Some((
            model.elsewhere[0].computer.clone(),
            model.elsewhere[0].channels[0].id
        ))
    );
    search(&mut state, "console");
    assert!(!listed_for_elsewhere(&model, &state, false, id));
    assert_eq!(
        beneath(&model, &state, false)[0].1.as_ref().unwrap().len(),
        2
    );
    search(&mut state, "nothing like it");
    assert!(visible_selection_rows(&model, &state, false).is_empty());
    assert_eq!(beneath(&model, &state, false)[0].1, None);
}

/// Two computers can have a channel of one ID, as copied state would: what
/// the pointer holds is one computer's.
#[test]
fn a_held_row_is_one_computers() {
    let shared = channel("asks", waiting());
    let quiet = ElsewhereChannel {
        attention: AttentionSummary::default(),
        ..shared.clone()
    };
    let mut model = model(vec![
        project("studio", vec![shared.clone()]),
        project("fw16", vec![quiet]),
    ]);
    let mut state = SidebarState::default();
    state.apply(&SidebarAction::SetFilter(SidebarFilter::Attention));
    state.hover_list(&model, false, true);
    Arc::make_mut(&mut model.elsewhere[0]).channels[0].attention = AttentionSummary::default();
    let computers: Vec<_> = shown(&model, &state)
        .into_iter()
        .map(|(computer, ..)| computer)
        .collect();
    assert_eq!(computers, ["studio"]);
}

/// A request that joins under the pointer goes below the rows its project
/// already shows, so none of those moves.
#[test]
fn a_request_joins_below_the_rows_it_would_push() {
    let mut model = beside_own(vec![project(
        "fw16",
        vec![
            channel("quiet", AttentionSummary::default()),
            channel("asks", waiting()),
        ],
    )]);
    let mut state = SidebarState::default();
    state.apply(&SidebarAction::SetFilter(SidebarFilter::Attention));
    state.hover_list(&model, false, true);
    Arc::make_mut(&mut model.elsewhere[0]).channels[0].attention = waiting();
    state.follow_list(&model, false);
    let titles = |state: &SidebarState| beneath(&model, state, false)[0].1.clone().unwrap();
    assert_eq!(titles(&state), ["asks", "quiet"]);
    state.hover_list(&model, false, false);
    assert_eq!(titles(&state), ["quiet", "asks"]);
}

/// A project here that already shows a copy from the computer isn't offered,
/// and the one called the same comes first.
#[test]
fn a_link_is_offered_with_projects_that_have_room_for_it() {
    let offer = |name: &str, path: &str, taken: &[u128]| Offer {
        name: name.into(),
        repository: path.into(),
        taken: taken.iter().copied().map(device_id).collect(),
    };
    let offers = [
        offer("site", "/a", &[]),
        offer("app", "/b", &[2]),
        offer("app", "/c", &[]),
        offer("app", "/d", &[1]),
    ];
    let location = Location {
        device: device_id(1),
        path: "/srv/app".into(),
    };
    let offered = choices(&offers, "app", &location);
    let labels: Vec<_> = offered.iter().map(|(label, _)| label.as_str()).collect();
    assert_eq!(labels, ["app (/b)", "app (/c)", "site"]);
    assert_eq!(
        offered[2].1,
        SidebarAction::LinkElsewhere {
            location,
            project: "/a".into(),
        }
    );
}
