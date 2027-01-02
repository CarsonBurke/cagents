//! A project's bots, as rows of it.

use super::*;

fn bot_of(project: Option<ProjectId>, id: u128, name: &str) -> SidebarBot {
    SidebarBot {
        id: Uuid::from_u128(id),
        project,
        name: name.into(),
        pinned: true,
        enabled: true,
        ..SidebarBot::default()
    }
}

/// [`display_project`] with a bot that waits for the person, one with nothing
/// to say and, outside it, one of no project.
fn project_bots() -> (SidebarModel, SidebarState, [SelectionRow; 2]) {
    let entry = display_project();
    let asks = SidebarBot {
        end: Some(crate::bot::End::Asks(AttentionState::Waiting)),
        ..bot_of(Some(entry.id), 50, "Asks")
    };
    let quiet = bot_of(Some(entry.id), 51, "Quiet");
    let rows = [asks.id, quiet.id].map(SelectionRow::Bot);
    let mut model = SidebarModel::ready(SidebarMode::Expanded, vec![entry]);
    model.set_bots(vec![asks, bot_of(None, 52, "General"), quiet]);
    let mut state = SidebarState::default();
    state.set_project_bots(&model.bots);
    (model, state, rows)
}

#[test]
fn a_projects_bots_are_rows_over_its_channels_and_in_no_other_list() {
    let (model, mut state, [asks, quiet]) = project_bots();
    let project = SelectionRow::Project(model.projects[0].id);
    let rows = visible_selection_rows(&model, &state, false);
    assert_eq!(rows[..3], [project, asks, quiet]);
    assert!(matches!(rows[3], SelectionRow::Channel(_)), "{rows:?}");
    assert_eq!(drawn_rows(&model, &state, false), rows);

    let texts = bot_mode_texts(&model, &state);
    for name in ["Asks", "Quiet", "General"] {
        assert_eq!(texts.iter().filter(|text| *text == name).count(), 1);
    }
    let place = |name: &str| texts.iter().position(|text| text == name).unwrap();
    assert!(place("General") < place("Projects"), "{texts:?}");
    assert!(place("Projects") < place("Asks"), "{texts:?}");
    // The section counts what it has itself.
    assert!(texts.iter().any(|text| text == "All bots"), "{texts:?}");

    // One that loses its project, as when that is closed, is among the others.
    let mut model = model;
    let bots = model
        .bots
        .iter()
        .cloned()
        .map(|bot| SidebarBot {
            project: None,
            ..bot
        })
        .collect::<Vec<_>>();
    state.set_project_bots(&bots);
    model.set_bots(bots);
    let texts = bot_mode_texts(&model, &state);
    let place = |name: &str| texts.iter().position(|text| text == name).unwrap();
    assert!(place("Asks") < place("Projects"), "{texts:?}");
    assert!(!visible_selection_rows(&model, &state, false).contains(&asks));
}

#[test]
fn a_project_with_bots_alone_folds_and_says_what_they_need() {
    let (mut model, mut state, rows) = project_bots();
    let entry = &mut model.projects[0];
    entry.channels.clear();
    entry.worktrees.clear();
    entry.kind = ProjectKind::Folder;
    let id = entry.id;
    let names = |model: &SidebarModel, state: &SidebarState, compact| {
        accessible_names(
            &headless_renderer(),
            project_list(model, state, compact, false),
        )
    };
    let looks = |names: &[String]| names.iter().any(|name| name.contains("1 bot needs a look"));
    assert!(!looks(&names(&model, &state, false)));
    state.apply(&SidebarAction::ToggleProject(id));
    for compact in [false, true] {
        let listed = visible_selection_rows(&model, &state, compact);
        assert!(!listed.contains(&rows[0]), "{listed:?}");
        let names = names(&model, &state, compact);
        assert!(looks(&names), "{names:?}");
    }
    let names = names(&model, &state, false);
    assert!(
        names.iter().any(|name| name.contains("2 bots")),
        "{names:?}"
    );
}

#[test]
fn a_folded_project_shows_the_most_pressing_mark() {
    use crate::bot::End;
    use rail::{Badges, News};
    let held_up = SidebarBot {
        warning: Some(BotWarning {
            reason: "Paused after 3 failures".into(),
            failed: false,
        }),
        ..SidebarBot::default()
    };
    let asks = SidebarBot {
        end: Some(End::Asks(AttentionState::Waiting)),
        ..SidebarBot::default()
    };
    let waiting = News::Agent(AttentionState::Waiting);
    let chats = |news| Badges {
        news,
        activity: None,
    };
    let all = [&held_up, &asks];
    assert_eq!(bots::folded_news(&all, chats(None)), Some(waiting));
    assert_eq!(bots::folded_news(&all, chats(Some(waiting))), None);
    assert_eq!(
        bots::folded_news(&all[..1], chats(Some(News::Unread))),
        Some(News::Warning)
    );
    assert_eq!(
        bots::folded_news(
            &all[..1],
            chats(Some(News::Agent(AttentionState::Approval)))
        ),
        None
    );
    // News of a bot leaves the mark of a chat that was cut off.
    let cut_off = chats(Some(News::Agent(AttentionState::Unconfirmed)));
    let told = SidebarBot {
        unread: true,
        ..SidebarBot::default()
    };
    assert_eq!(bots::folded_news(&[&told], chats(None)), Some(News::Unread));
    assert_eq!(bots::folded_news(&[&told], cut_off), None);
    assert_eq!(bots::folded_news(&all, cut_off), Some(waiting));
    // What a chat left unfinished or running hides no bot that failed, and
    // what goes on by itself hides no news at all.
    let failed = SidebarBot {
        warning: Some(BotWarning {
            reason: "The last run failed".into(),
            failed: true,
        }),
        ..SidebarBot::default()
    };
    let failure = News::Agent(AttentionState::Failed);
    assert_eq!(bots::folded_news(&[&failed], cut_off), Some(failure));
    for state in [AttentionState::Background, AttentionState::UsageWait] {
        let goes_on = chats(Some(News::Agent(state)));
        assert_eq!(bots::folded_news(&[&failed], goes_on), Some(failure));
        assert_eq!(bots::folded_news(&[&told], goes_on), Some(News::Unread));
    }
    assert_eq!(bots::folded_news(&[], chats(None)), None);
    assert_eq!(
        bots::folded_need(&all).as_deref(),
        Some("2 bots need a look")
    );
}

/// A chat cut off is marked by the header though no count says so, and a bot
/// with news must not take that mark's place.
#[test]
fn a_folded_projects_cut_off_chat_keeps_its_mark_beside_a_bots_news() {
    let left = left_words("start refused", None);
    let nothing = AttentionSummary::default();
    let marks = project_list::header_marks(left.as_ref(), nothing);
    assert_eq!(
        marks.news,
        Some(rail::News::Agent(AttentionState::Unconfirmed))
    );
    assert_eq!(project_list::header_marks(None, nothing).news, None);
    let told = SidebarBot {
        unread: true,
        ..SidebarBot::default()
    };
    assert_eq!(bots::folded_news(&[&told], marks), None);
}

#[test]
fn filters_and_searches_list_a_projects_bots_under_it() {
    let (model, mut state, [asks, quiet]) = project_bots();
    let project = SelectionRow::Project(model.projects[0].id);
    state.apply(&SidebarAction::SetFilter(SidebarFilter::Attention));
    assert_eq!(
        visible_selection_rows(&model, &state, false),
        [project, asks]
    );
    assert_eq!(drawn_rows(&model, &state, false), [project, asks]);
    state.apply(&SidebarAction::SetFilter(SidebarFilter::All));

    state.apply(&SidebarAction::ToggleControls);
    state.apply(&SidebarAction::SearchChanged("quiet".into()));
    assert_eq!(
        visible_selection_rows(&model, &state, false),
        [project, quiet]
    );
    assert_eq!(drawn_rows(&model, &state, false), [project, quiet]);
    // A project found by its name lists its work first.
    state.apply(&SidebarAction::SearchChanged("cagents".into()));
    let rows = visible_selection_rows(&model, &state, false);
    assert!(matches!(rows[1], SelectionRow::Channel(_)), "{rows:?}");
    assert_eq!(rows[4..6], [asks, quiet], "{rows:?}");
}

/// As a channel the person dealt with, until they hide it.
#[test]
fn a_bot_dealt_with_keeps_its_row_in_the_attention_list() {
    let (mut model, mut state, [asks, quiet]) = project_bots();
    let project = SelectionRow::Project(model.projects[0].id);
    let answer = |model: &mut SidebarModel, state: &mut SidebarState| {
        let mut bots = (*model.bots).clone();
        for bot in &mut bots {
            bot.end = None;
        }
        state.settle_project_bots(model, &bots, false);
        state.set_project_bots(&bots);
        model.set_bots(bots);
        state.prune_retained_attention(model);
    };
    let (mut elsewhere, mut all) = (model.clone(), state.clone());
    state.apply(&SidebarAction::SetFilter(SidebarFilter::Attention));
    answer(&mut model, &mut state);
    assert_eq!(
        visible_selection_rows(&model, &state, false),
        [project, asks]
    );
    for compact in [false, true] {
        let names = accessible_names(
            &headless_renderer(),
            project_list(&model, &state, compact, false),
        );
        assert!(
            names.iter().any(|name| name == "Asks, handled"),
            "{names:?}"
        );
        assert!(names.iter().any(|name| name == "Hide handled"));
    }
    state.apply(&SidebarAction::HideReadAttention);
    assert!(!visible_selection_rows(&model, &state, false).contains(&asks));

    // Nothing is kept of what was dealt with before the filter was chosen.
    answer(&mut elsewhere, &mut all);
    all.apply(&SidebarAction::SetFilter(SidebarFilter::Attention));
    let rows = visible_selection_rows(&elsewhere, &all, false);
    assert!(!rows.contains(&asks) && !rows.contains(&quiet), "{rows:?}");
}

/// The list of all bots has no headings that tell two of one name apart.
#[test]
fn bots_of_one_name_say_which_project_each_works_in() {
    let (mut model, mut state, _) = project_bots();
    let (id, name) = (model.projects[0].id, model.projects[0].name.clone());
    state.apply(&SidebarAction::EnterBotMode);
    let says = |model: &SidebarModel, state: &SidebarState| {
        bot_mode_texts(model, state)
            .iter()
            .filter(|text| **text == name)
            .count()
    };
    assert_eq!(says(&model, &state), 0);
    model.set_bots(vec![
        bot_of(None, 50, "Triage"),
        bot_of(Some(id), 51, "Triage"),
        bot_of(Some(id), 52, "Releases"),
    ]);
    assert_eq!(says(&model, &state), 1);
}

#[test]
fn the_rail_draws_a_projects_bots_with_news_and_the_one_in_front() {
    let (mut model, mut state, [asks, quiet]) = project_bots();
    let listed = |model: &SidebarModel, state: &SidebarState| {
        let rows = visible_selection_rows(model, state, true);
        assert_eq!(drawn_rows(model, state, true), rows);
        rows
    };
    let rows = listed(&model, &state);
    assert!(rows.contains(&asks) && !rows.contains(&quiet), "{rows:?}");
    let mut bots = (*model.bots).clone();
    for bot in &mut bots {
        bot.selected = SelectionRow::Bot(bot.id) == quiet;
    }
    state.set_project_bots(&bots);
    model.set_bots(bots);
    let rows = listed(&model, &state);
    assert!(rows.contains(&asks) && rows.contains(&quiet), "{rows:?}");
}

#[test]
fn a_project_that_cant_be_read_keeps_its_bots() {
    let (mut model, mut state, [asks, quiet]) = project_bots();
    let entry = &mut model.projects[0];
    entry.channels.clear();
    entry.worktrees.clear();
    entry.unreachable = Some("gone".into());
    let id = entry.id;
    assert!(entry.stand_in().is_some());
    state.apply(&SidebarAction::ToggleProject(id));
    let project = SelectionRow::Project(id);
    let rows = visible_selection_rows(&model, &state, false);
    assert_eq!(rows, [project, asks, quiet]);
    let texts = bot_mode_texts(&model, &state);
    assert!(texts.iter().any(|text| text == "Quiet"), "{texts:?}");
}

#[test]
fn a_project_makes_a_bot_from_its_own_menu() {
    let offered = |worktree, device| {
        project_menu_commands(
            project_id(1),
            worktree,
            true,
            GitHubOffer::Ready,
            ProjectMenus {
                device,
                ..ProjectMenus::default()
            },
            Some(1),
        )
        .iter()
        .any(|(_, _, command)| *command == ProjectCommand::NewBot)
    };
    assert!(offered(None, None));
    assert!(offered(None, Some("studio")));
    let worktree = Some(WorktreeId::from_uuid(Uuid::from_u128(2)));
    assert!(!offered(worktree, None));
    assert!(!offered(worktree, Some("studio")));
}
