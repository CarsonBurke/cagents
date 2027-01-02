//! Confirm one explicit group action, then reuse each row's existing lifecycle.
use super::*;
use crate::{
    app::group_question::{self, Fate},
    interaction::{Ends, ListStep},
    model::WorktreeId,
    sidebar::{SelectionIntent, SelectionRow},
};

#[derive(Debug, Default)]
pub(super) struct State {
    pub(super) dialog: Option<Dialog>,
    /// A confirmed deletion, and the rows it takes, waiting while the unsaved
    /// editors it named are saved or discarded.
    pub(super) resolving: Option<(Dialog, Vec<SelectionRow>)>,
}

#[cfg(test)]
pub(in crate::app) mod tests {
    use super::*;
    use crate::model::{ChannelId, ProjectChannel};

    pub(in crate::app) fn fixture() -> (Cagents, ProjectId, [ChannelId; 3]) {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let project = ProjectId::new();
        app.sidebar_model.projects.push(SidebarProject::new(
            project,
            RepositoryId::new(),
            "Selected project".into(),
            "/selection-project".into(),
            Vec::new(),
            Vec::new(),
        ));
        let channels = [ChannelId::new(), ChannelId::new(), ChannelId::new()];
        let durable = Arc::make_mut(&mut app.durable);
        for (index, id) in channels.iter().enumerate() {
            durable.channels.push(ProjectChannel {
                title_source: Default::default(),
                id: *id,
                project_id: project,
                title: format!("Channel {index}"),
                ordinal: index as u32,
                shared: false,
                cards: Vec::new(),
                focused: None,
                checkout: None,
            });
        }
        durable.active_channel = Some(channels[2]);
        app.refresh_sidebar_channels();
        (app, project, channels)
    }

    pub(in crate::app) fn select(app: &mut Cagents, ids: &[ChannelId]) {
        for id in ids {
            app.select_sidebar_rows(SelectionRow::Channel(*id), SelectionIntent::Toggle);
        }
    }

    /// How many rows the open question says stay.
    fn staying(app: &Cagents) -> usize {
        let dialog = app.sidebar_selection_ui.dialog.as_ref().unwrap();
        let fates = app.selection_fates(dialog);
        fates.iter().filter(|fate| !fate.may_go()).count()
    }

    fn rows_named(app: &Cagents) -> Vec<SelectionRow> {
        let dialog = app.sidebar_selection_ui.dialog.as_ref().unwrap();
        dialog.targets.iter().map(|target| target.row).collect()
    }

    /// Two linked worktrees of one project, selected together.
    pub(in crate::app) fn select_worktrees() -> (Cagents, tempfile::TempDir) {
        use crate::sidebar::SidebarWorktree;
        let worktree = |path: &str| {
            SidebarWorktree::from_durable(crate::model::WorktreeId::new(), path.into(), None)
        };
        let [first, second] = ["/repo/first", "/repo/second"].map(worktree);
        let (mut app, directory, project) =
            project_ui::tests::deletable_app(Path::new("/repo/.git"), &first, &worktree("/repo"));
        app.sidebar_model.projects[0].worktrees.push(second.clone());
        app.sidebar_state
            .set_sidebar_worktrees(settings::SidebarWorktrees::Expanded);
        for id in [first.id, second.id] {
            app.select_sidebar_rows(SelectionRow::Worktree(project, id), SelectionIntent::Toggle);
        }
        (app, directory)
    }

    /// Selects, too, the worktree of a second project, whose folder has gone.
    /// Its channel keeps what it last read listed.
    pub(in crate::app) fn select_a_gone_worktree(app: &mut Cagents) -> SelectionRow {
        use crate::sidebar::SidebarWorktree;
        let [main, linked] = ["/gone", "/gone/linked"].map(|path| {
            SidebarWorktree::from_durable(crate::model::WorktreeId::new(), path.into(), None)
        });
        let project = ProjectId::new();
        let row = SelectionRow::Worktree(project, linked.id);
        app.sidebar_model.projects.push(SidebarProject::new(
            project,
            RepositoryId::new(),
            "gone".into(),
            "/gone/.git".into(),
            vec![main, linked],
            Vec::new(),
        ));
        Arc::make_mut(&mut app.durable)
            .channels
            .push(ProjectChannel {
                title_source: Default::default(),
                id: ChannelId::new(),
                project_id: project,
                title: "Planning".into(),
                ordinal: 0,
                shared: false,
                cards: Vec::new(),
                focused: None,
                checkout: None,
            });
        app.refresh_sidebar_channels();
        app.select_sidebar_rows(row, SelectionIntent::Toggle);
        app.sidebar_model.projects[1].unreachable = Some("No folder found at /gone".into());
        assert!(app.visible_sidebar_rows().contains(&row));
        row
    }

    /// A worktree whose project's folder is missing stays, and the rest of a
    /// selection still goes.
    #[test]
    fn a_worktree_of_an_unreadable_project_stays_when_its_group_goes() {
        let (mut app, _directory) = select_worktrees();
        let healthy = app.sidebar_state.selected_rows(&app.visible_sidebar_rows());
        assert_eq!(healthy.len(), 2);
        let gone = select_a_gone_worktree(&mut app);
        drop(app.begin_sidebar_group_delete());
        assert!(rows_named(&app).contains(&gone));
        assert_eq!((rows_named(&app).len(), staying(&app)), (3, 1));
        app.sidebar_selection_ui.dialog = None;

        // With one of them left, it is asked about as it is alone.
        app.select_sidebar_rows(healthy[0], SelectionIntent::Toggle);
        drop(app.begin_sidebar_group_delete());
        assert!(app.sidebar_selection_ui.dialog.is_none());
        assert!(app.project_ui.modal_open());
        drop(app.handle_project_action(project_ui::Action::Dismiss));
        assert!(!app.project_ui.modal_open());

        // With none, both ways to delete it say why nothing happens.
        app.select_sidebar_rows(healthy[1], SelectionIntent::Toggle);
        for delete in [
            SidebarAction::DeleteSelectedRows,
            SidebarAction::DeleteRow(gone),
        ] {
            app.status = None;
            app.notices.clear();
            drop(app.update(Message::Sidebar(delete)));
            let said = &app
                .notices
                .entries
                .back()
                .expect("unreadable deletion notice")
                .notice
                .message;
            assert!(said.contains("couldn't be read"), "{said}");
            assert!(app.sidebar_selection_ui.dialog.is_none());
            assert!(!app.project_ui.modal_open());
        }
    }

    /// A main checkout selected with worktrees stays, and they still go.
    #[test]
    fn a_main_checkout_stays_when_its_group_goes() {
        let (mut app, _directory) = select_worktrees();
        let linked = app.sidebar_state.selected_rows(&app.visible_sidebar_rows());
        let project = &app.sidebar_model.projects[0];
        let main = SelectionRow::Worktree(project.id, project.worktrees[0].id);
        app.select_sidebar_rows(main, SelectionIntent::Toggle);
        drop(app.begin_sidebar_group_delete());
        assert!(rows_named(&app).contains(&main));
        let SelectionRow::Worktree(_, id) = main else {
            unreachable!()
        };
        assert_eq!(app.project_ui.deletion_answer(id), None);
        let said = super::super::chat_ui::tests::texts(
            app.sidebar_selection_dialog().unwrap(),
            iced::Size::new(1200.0, 800.0),
        );
        for text in ["Delete 2 worktrees?", MAIN_CHECKOUT_STAYS] {
            assert!(said.iter().any(|said| said == text), "{text}: {said:?}");
        }
        for row in &linked {
            if let SelectionRow::Worktree(_, id) = *row {
                let clean = worktree_deletion::Answer::clean();
                app.project_ui.answer_deletion_check(id, clean);
            }
        }
        drop(app.update_sidebar_selection(Action::Confirm(linked.clone())));
        assert!(app.sidebar_selection_ui.dialog.is_none());
        assert!(!app.project_ui.is_deleting(id));
        for row in &linked {
            let SelectionRow::Worktree(_, id) = *row else {
                unreachable!()
            };
            assert!(app.project_ui.is_deleting(id));
        }
    }

    /// Rows already on their way out are not asked about again.
    #[test]
    fn a_selection_passes_over_the_rows_already_being_deleted() {
        let (mut app, project, _) = fixture();
        let others = [ProjectId::new(), ProjectId::new()];
        for (at, id) in others.into_iter().enumerate() {
            app.sidebar_model.projects.push(SidebarProject::new(
                id,
                RepositoryId::new(),
                format!("Other {at}"),
                format!("/other-{at}").into(),
                Vec::new(),
                Vec::new(),
            ));
        }
        for id in others.into_iter().chain([project]) {
            app.select_sidebar_rows(SelectionRow::Project(id), SelectionIntent::Toggle);
        }
        app.project_ui
            .removing
            .insert("/selection-project".into(), Vec::new());
        drop(app.begin_sidebar_group_delete());
        assert_eq!(rows_named(&app).len(), 2);
        assert!(!rows_named(&app).contains(&SelectionRow::Project(project)));
        app.sidebar_selection_ui.dialog = None;

        for path in ["/other-0", "/other-1"] {
            app.project_ui.removing.insert(path.into(), Vec::new());
        }
        drop(app.begin_sidebar_group_delete());
        assert!(app.sidebar_selection_ui.dialog.is_none());
        let said = &app.status.as_ref().unwrap().message;
        assert_eq!(said, "Project removal is already in progress.");
    }

    #[test]
    fn a_main_checkout_selected_alone_says_that_it_stays() {
        let (mut app, _directory) = select_worktrees();
        let linked = app.sidebar_state.selected_rows(&app.visible_sidebar_rows());
        let project = &app.sidebar_model.projects[0];
        let main = SelectionRow::Worktree(project.id, project.worktrees[0].id);
        app.select_sidebar_rows(main, SelectionIntent::Toggle);

        for row in linked {
            app.select_sidebar_rows(row, SelectionIntent::Toggle);
        }
        drop(app.begin_sidebar_group_delete());
        assert_eq!(app.status.as_ref().unwrap().message, MAIN_CHECKOUT_STAYS);
        assert!(app.sidebar_selection_ui.dialog.is_none());
        assert!(!app.project_ui.modal_open());
    }

    /// A folder that goes missing while the question is open keeps its
    /// worktree. One that goes as Delete is pressed stops that press, for the
    /// list no longer says what it did. Asking anew lists the worktree as staying.
    #[test]
    fn a_project_that_goes_under_a_group_question_keeps_its_worktree() {
        let (mut app, _directory) = select_worktrees();
        select_a_gone_worktree(&mut app);
        app.sidebar_model.projects[1].unreachable = None;
        drop(app.begin_sidebar_group_delete());
        let ids = app
            .sidebar_selection_ui
            .dialog
            .as_ref()
            .unwrap()
            .worktrees()
            .map(|(_, worktree, _)| worktree)
            .collect::<Vec<_>>();
        assert_eq!(ids.len(), 3);
        for id in &ids {
            app.project_ui
                .answer_deletion_check(*id, worktree_deletion::Answer::clean());
        }
        let drawn = rows_named(&app);
        app.sidebar_model.projects[1].unreachable = Some("No folder found at /gone".into());
        drop(app.update_sidebar_selection(Action::Confirm(drawn)));
        let error = |app: &Cagents| {
            let dialog = app.sidebar_selection_ui.dialog.as_ref().unwrap();
            dialog.error.clone()
        };
        assert_eq!(error(&app).as_deref(), Some(group_question::CHANGED));
        assert_eq!(app.sidebar_selection_focus(), Some(close_focus_id()));
        assert_eq!(staying(&app), 1);
        assert!(!app.project_ui.deletion_running());

        drop(app.update_sidebar_selection(Action::Dismiss));
        drop(app.begin_sidebar_group_delete());
        assert_eq!((rows_named(&app).len(), staying(&app)), (3, 1));
    }

    /// Only the worktrees listed as going are deleted: not one that stays, nor
    /// one whose reason to stay cleared between the frame and the press.
    #[test]
    fn only_the_worktrees_listed_as_going_are_deleted() {
        let (mut app, _directory) = select_worktrees();
        drop(app.begin_sidebar_group_delete());
        let rows = rows_named(&app);
        let [first, second] = [0, 1].map(|at| match rows[at] {
            SelectionRow::Worktree(_, id) => id,
            _ => unreachable!(),
        });
        let running = |app: &Cagents| [first, second].map(|id| app.project_ui.is_deleting(id));
        let answer =
            |app: &mut Cagents, id, answer| app.project_ui.answer_deletion_check(id, answer);
        answer(&mut app, first, worktree_deletion::Answer::clean());
        let locked = || worktree_deletion::Answer::Refused("It is locked.".into());
        answer(&mut app, second, locked());
        assert_eq!(staying(&app), 1);
        let said = super::super::chat_ui::tests::texts(
            app.sidebar_selection_dialog().unwrap(),
            iced::Size::new(1200.0, 800.0),
        );
        for text in [
            "Delete 1 worktree?",
            "Won't be deleted",
            "It is locked.",
            "1 other won't be deleted.",
            "Delete 1 worktree",
        ] {
            assert!(said.iter().any(|said| said == text), "{text}: {said:?}");
        }

        // It clears as Delete is pressed: it was listed as staying.
        answer(&mut app, second, worktree_deletion::Answer::clean());
        drop(app.update_sidebar_selection(Action::Confirm(vec![rows[0]])));
        assert_eq!(running(&app), [false; 2]);
        assert!(app.sidebar_selection_ui.dialog.is_some());

        // Nor does a list that names it delete it once it stays again.
        answer(&mut app, second, locked());
        drop(app.update_sidebar_selection(Action::Confirm(rows.clone())));
        assert_eq!(running(&app), [false; 2]);

        drop(app.update_sidebar_selection(Action::Confirm(vec![rows[0]])));
        assert_eq!(running(&app), [true, false]);
        assert!(app.sidebar_selection_ui.dialog.is_none());
    }

    /// Selected channels in creation order, whatever order the sidebar
    /// lists them in.
    fn selected(app: &Cagents) -> Vec<ChannelId> {
        let mut ids = app
            .sidebar_state
            .selected_rows(&app.visible_sidebar_rows())
            .into_iter()
            .filter_map(|row| match row {
                SelectionRow::Channel(id) => Some(id),
                _ => None,
            })
            .collect::<Vec<_>>();
        ids.sort_by_key(|id| {
            app.durable
                .channels
                .iter()
                .position(|channel| channel.id == *id)
        });
        ids
    }

    #[test]
    fn the_keyboard_goes_on_to_the_row_beside_a_deleted_channel() {
        let (app, project, _) = fixture();
        let rows = app.visible_sidebar_rows();
        let channels: Vec<ChannelId> = rows
            .iter()
            .filter_map(|row| match row {
                SelectionRow::Channel(id) => Some(*id),
                _ => None,
            })
            .collect();
        assert_eq!(channels.len(), 3);
        let beside = |ids: &[ChannelId]| {
            let leaving: Vec<_> = ids.iter().copied().map(SelectionRow::Channel).collect();
            app.sidebar_row_beside(&leaving)
        };
        assert_eq!(
            beside(&channels[..1]),
            Some(SelectionRow::Channel(channels[1])),
            "the next one"
        );
        assert_eq!(
            beside(&channels[..2]),
            Some(SelectionRow::Channel(channels[2])),
            "past those that go with it"
        );
        assert_eq!(
            beside(&channels[2..]),
            Some(SelectionRow::Channel(channels[1])),
            "from the last, the one before"
        );
        assert_eq!(
            beside(&channels),
            Some(SelectionRow::Project(project)),
            "from the only ones, their project"
        );
        assert_eq!(beside(&[ChannelId::new()]), None, "one not listed");
    }

    /// The row beside them takes the keyboard from the row of a worktree that
    /// goes with others.
    #[test]
    fn worktrees_deleted_together_hand_the_keyboard_to_the_row_beside_them() {
        let (mut app, _directory) = select_worktrees();
        let rows = app.sidebar_state.selected_rows(&app.visible_sidebar_rows());
        assert_eq!(rows.len(), 2);
        let beside = app.sidebar_row_beside(&rows).expect("the project stays");
        let mut window = super::super::tests::Keyboard::new(&mut app);
        window.press(keyboard::key::Named::Shift);
        window.focus(&sidebar::selection_row_focus_id(rows[1]));
        drop(window.app.begin_sidebar_group_delete());
        for row in &rows {
            let SelectionRow::Worktree(_, id) = *row else {
                panic!("{row:?} is not a worktree");
            };
            window
                .app
                .project_ui
                .answer_deletion_check(id, worktree_deletion::Answer::clean());
        }
        let dialog = window
            .app
            .sidebar_selection_ui
            .dialog
            .take()
            .expect("the question");
        let (deletions, focus) = window.app.delete_confirmed_rows(dialog);
        drop(deletions);
        assert!(window.app.project_ui.deletion_running());
        window.run(focus);
        assert_eq!(
            window.focused(),
            Some(sidebar::selection_row_focus_id(beside))
        );
    }

    /// It goes on from the row that leaves, or from nowhere, and never from
    /// where it was moved meanwhile.
    #[test]
    fn a_leaving_row_hands_on_only_the_keyboard_it_has() {
        let (leaving, next) = (ChannelId::new(), SelectionRow::Channel(ChannelId::new()));
        let row = sidebar::selection_row_focus_id(SelectionRow::Channel(leaving));
        let beside = sidebar::selection_row_focus_id(next);
        let composer = widget::Id::new("composer");
        for (holder, expected) in [
            (Some(&row), &beside),
            (None, &beside),
            (Some(&composer), &composer),
        ] {
            let controls = [&row, &beside, &composer]
                .map(|id| widget::text_input("", "").id(id.clone()).into());
            let holds = holder.map_or_else(Task::none, |id| {
                iced::widget::operation::focus(id.clone()).map(cosmic::Action::App)
            });
            let task = holds.chain(
                sidebar::hand_on_from_rows([SelectionRow::Channel(leaving)], next)
                    .map(cosmic::Action::App),
            );
            assert_eq!(
                super::super::tests::focused_element(
                    widget::column::with_children(Vec::from(controls)).into(),
                    task,
                ),
                Some(expected.clone()),
                "from {holder:?}"
            );
        }
    }

    #[test]
    fn compact_keyboard_navigation_skips_idle_children_and_stale_focus() {
        use keyboard::key::Named;
        let (mut app, project, ids) = fixture();
        let next = ProjectId::new();
        app.sidebar_model.projects.push(SidebarProject::new(
            next,
            RepositoryId::new(),
            "Next project".into(),
            "/next-project".into(),
            Vec::new(),
            Vec::new(),
        ));
        let header = SelectionRow::Project(project);
        let active = SelectionRow::Channel(ids[2]);
        let idle = SelectionRow::Channel(ids[1]);
        assert_eq!(
            app.sidebar_keyboard_neighbor(active, Named::ArrowDown),
            Some(idle)
        );
        app.chrome_ui.projects_collapsed = true;
        assert_eq!(
            app.sidebar_keyboard_neighbor(header, Named::ArrowDown),
            Some(active)
        );
        assert_eq!(
            app.sidebar_keyboard_neighbor(active, Named::ArrowDown),
            Some(SelectionRow::Project(next))
        );
        let outside = app.sidebar_model.other_folders.last().unwrap().id;
        assert_eq!(
            app.sidebar_keyboard_neighbor(active, Named::End),
            Some(SelectionRow::Card(outside)),
            "the panes outside every project come last"
        );
        assert_eq!(
            app.sidebar_keyboard_neighbor(active, Named::Home),
            Some(header)
        );
        assert_eq!(app.sidebar_keyboard_neighbor(idle, Named::ArrowDown), None);
        assert_eq!(
            app.sidebar_row_heading(active),
            Some(sidebar::selection_row_focus_id(header))
        );
        assert_eq!(app.sidebar_row_heading(idle), None, "one not drawn");
        app.sidebar_state
            .apply(&SidebarAction::ToggleProject(project));
        assert_eq!(
            app.sidebar_keyboard_neighbor(header, Named::ArrowDown),
            Some(SelectionRow::Project(next))
        );
    }

    /// Page Down goes as far as still shows the row it left, whatever the rows'
    /// heights.
    #[test]
    fn a_page_goes_by_the_rows_as_they_are_drawn() {
        use keyboard::key::Named;
        let (mut app, ..) = fixture();
        let rows = app.visible_sidebar_rows();
        let [first, .., last] = rows[..] else {
            panic!("the fixture lists rows: {rows:?}");
        };
        assert!(rows.len() > 3);
        let mut land = |from, key| {
            let holds = iced::widget::operation::focus(sidebar::selection_row_focus_id(from))
                .map(cosmic::Action::App);
            let page = app.update(Message::Sidebar(SidebarAction::NavigateRow {
                row: from,
                key,
            }));
            // The first row is twice as tall as the others, and the view holds
            // it and one more.
            let drawn = rows.iter().enumerate().map(|(index, row)| {
                widget::button::custom(iced::widget::Space::new())
                    .id(sidebar::selection_row_focus_id(*row))
                    .on_press(Message::Sidebar(SidebarAction::MarkAllRead))
                    .height(if index == 0 { 80.0 } else { 40.0 })
                    .into()
            });
            super::super::tests::focused_element(
                widget::scrollable(widget::column::with_children(drawn.collect::<Vec<_>>()))
                    .height(120.0)
                    .into(),
                holds.chain(page),
            )
        };
        let id = |row| Some(sidebar::selection_row_focus_id(row));
        assert_eq!(land(first, Named::PageDown), id(rows[1]));
        assert_eq!(land(rows[1], Named::PageDown), id(rows[3]));
        assert_eq!(land(rows[1], Named::PageUp), id(first));
        assert_eq!(land(last, Named::PageDown), id(last));
    }

    #[test]
    fn enter_on_a_projects_heading_opens_its_page_or_reads_it_again() {
        let (mut app, project, _) = fixture();
        let enter = || {
            Message::Sidebar(SidebarAction::NavigateRow {
                row: SelectionRow::Project(project),
                key: keyboard::key::Named::Enter,
            })
        };
        let expanded = app.sidebar_state.project_expanded(project);
        for kind in [ProjectKind::Folder, ProjectKind::Git] {
            app.sidebar_model.projects[0].kind = kind;
            drop(app.update(enter()));
            assert_eq!(app.project_page.project(), Some(project));
            drop(app.open_utility_card(CardKind::Settings));
            assert_eq!(app.project_page.project(), None);
        }
        // Unreadable, it still has a page, which says so.
        app.sidebar_model.projects[0].unreachable = Some("Missing folder".into());
        drop(app.update(enter()));
        assert_eq!(app.project_page.project(), Some(project));
        drop(app.open_utility_card(CardKind::Settings));
        assert!(!app.sidebar_model.projects[0].reloading);
        // With no rows left, it reads the project again.
        let durable = Arc::make_mut(&mut app.durable);
        durable.channels.clear();
        durable.active_channel = None;
        app.refresh_sidebar_channels();
        drop(app.update(enter()));
        assert!(app.sidebar_model.projects[0].reloading);
        drop(app.update(enter()));
        assert_eq!(app.project_page.project(), None);
        assert_eq!(app.sidebar_state.project_expanded(project), expanded);
    }

    /// Enter on a search that finds only a project goes to the project, as a
    /// search finding a pane goes to the pane.
    #[test]
    fn entering_a_search_that_finds_only_a_folder_opens_its_page() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let folder = ProjectId::new();
        app.sidebar_model.projects.push(
            SidebarProject::new(
                folder,
                RepositoryId::new(),
                "fieldnotes".into(),
                "/fieldnotes".into(),
                Vec::new(),
                Vec::new(),
            )
            .with_kind(ProjectKind::Folder),
        );
        drop(app.update(Message::Sidebar(SidebarAction::SearchChanged(
            "fieldnotes".into(),
        ))));
        assert_eq!(app.visible_sidebar_rows(), [SelectionRow::Project(folder)]);
        drop(app.update(Message::Sidebar(SidebarAction::OpenFirstSearchResult)));
        assert_eq!(app.project_page.project(), Some(folder));
        assert_eq!(
            app.active_workspace.as_deref(),
            Some(Path::new("/fieldnotes"))
        );
        assert!(app.durable.channels.is_empty(), "looking starts nothing");
    }

    /// Left and Right fold and unfold a project, which a search shows open
    /// either way: a press there would fold it behind the person's back.
    #[test]
    fn arrows_on_a_searched_project_leave_its_fold_alone() {
        use keyboard::key::Named;
        let (mut app, project, _) = fixture();
        drop(app.update(Message::Sidebar(SidebarAction::ToggleControls)));
        drop(app.update(Message::Sidebar(SidebarAction::SearchChanged(
            "channel".into(),
        ))));
        let row = SelectionRow::Project(project);
        assert!(app.visible_sidebar_rows().contains(&row));
        let expanded = app.sidebar_state.project_expanded(project);
        for key in [Named::ArrowLeft, Named::ArrowRight] {
            drop(app.update(Message::Sidebar(SidebarAction::NavigateRow { row, key })));
            assert_eq!(app.sidebar_state.project_expanded(project), expanded);
        }
        drop(app.update(Message::Sidebar(
            SidebarAction::SearchChanged(String::new()),
        )));
        drop(app.update(Message::Sidebar(SidebarAction::NavigateRow {
            row,
            key: Named::ArrowLeft,
        })));
        assert!(!app.sidebar_state.project_expanded(project));
    }

    #[test]
    fn closing_search_clears_query_and_restores_toggle_focus_in_both_densities() {
        for compact in [false, true] {
            let (mut app, _, _) = fixture();
            app.chrome_ui.projects_collapsed = compact;
            drop(app.update(Message::Sidebar(SidebarAction::ToggleControls)));
            drop(app.update(Message::Sidebar(SidebarAction::SearchChanged(
                "channel".into(),
            ))));
            let task = app.update(Message::Sidebar(SidebarAction::ToggleControls));
            assert!(!app.sidebar_state.controls_expanded());
            assert_eq!(app.sidebar_state.query(), "");
            assert_eq!(
                super::super::tests::focused(&app, task),
                Some(sidebar::search_toggle_focus_id())
            );
        }
    }

    #[test]
    fn group_confirmation_names_all_targets_and_preserves_unrelated_active_channel() {
        let (mut app, _, ids) = fixture();
        select(&mut app, &ids[..2]);
        let opening = app.begin_sidebar_group_delete();
        assert_eq!(
            super::super::tests::focused_element(app.sidebar_selection_dialog().unwrap(), opening),
            Some(focus_id())
        );
        let dialog = app.sidebar_selection_ui.dialog.as_ref().unwrap();
        assert_eq!(dialog.targets.len(), 2);
        assert!(
            dialog
                .targets
                .iter()
                .any(|target| target.label == "Channel 0")
        );
        assert!(app.modal_is_open());
        assert!(app.sidebar_selection_dialog().is_some());
        let focused = app.workspace.focused();
        drop(app.confirm_sidebar_selection());
        assert!(
            !app.durable
                .channels
                .iter()
                .any(|channel| ids[..2].contains(&channel.id))
        );
        assert!(!app.channel_ui.is_deleting(ids[2]));
        assert_eq!(app.durable.active_channel, Some(ids[2]));
        assert_eq!(app.workspace.focused(), focused);
        assert!(!app.modal_is_open(), "no per-member confirmation");
    }

    /// Deleting several channels, projects, or worktrees at once always asks
    /// and never offers "Don't ask again", and worktree reviews move focus to
    /// Cancel when a finding turns up.
    #[test]
    fn group_deletion_always_confirms_without_dont_ask_again() {
        assert_eq!(
            dialog_ui::Question::DeleteSidebarSelection.consequence(),
            crate::question::Consequence::Requested
        );
        assert_eq!(
            dialog_ui::Question::DeleteSidebarSelection.skippable(),
            None
        );

        let (mut app, _, ids) = fixture();
        select(&mut app, &ids[..2]);
        drop(app.begin_sidebar_group_delete());
        assert!(app.sidebar_selection_ui.dialog.is_some());
        let mut dialog = app
            .sidebar_selection_dialog()
            .expect("sidebar selection confirmation dialog");
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let nodes = super::super::tests::accessible_nodes(
            &mut dialog,
            &renderer,
            iced::Size::new(900.0, 700.0),
        );
        assert!(
            !nodes
                .iter()
                .any(|node| node.node().label() == Some("Don't ask again")),
            "irreversible group deletion must not offer Don't ask again"
        );

        use crate::worktree_deletion::SessionKind;
        let clean = worktree_deletion::Answer::clean;
        for (answer, focus) in [
            (clean(), focus_id()),
            (
                project_ui::tests::losing_a_nested_repository(),
                close_focus_id(),
            ),
            (
                project_ui::tests::hosting(SessionKind::Terminal),
                close_focus_id(),
            ),
        ] {
            let (mut app, _directory) = select_worktrees();
            drop(app.begin_sidebar_group_delete());
            assert!(app.sidebar_selection_ui.dialog.is_some());
            // Delete waits for the reviews with the keyboard.
            assert_eq!(app.sidebar_selection_focus(), Some(focus_id()));
            let ids = app.sidebar_model.projects[0]
                .worktrees
                .iter()
                .map(|worktree| worktree.id)
                .collect::<Vec<_>>();
            let [.., first, second] = ids.as_slice() else {
                panic!("two linked worktrees")
            };
            app.project_ui.answer_deletion_check(*first, clean());
            app.project_ui.answer_deletion_check(*second, answer);
            assert_eq!(app.sidebar_selection_focus(), Some(focus));
        }
    }

    /// One answer covers every project in the group, whether or not removing
    /// a single project is asked about.
    #[test]
    fn a_confirmed_project_group_removes_every_member() {
        let (mut app, project, _) = fixture();
        let other = ProjectId::new();
        app.sidebar_model.projects.push(SidebarProject::new(
            other,
            RepositoryId::new(),
            "Other project".into(),
            "/other-project".into(),
            Vec::new(),
            Vec::new(),
        ));
        for id in [project, other] {
            app.select_sidebar_rows(SelectionRow::Project(id), SelectionIntent::Toggle);
        }
        drop(app.begin_sidebar_group_delete());
        drop(app.confirm_sidebar_selection());
        for path in ["/selection-project", "/other-project"] {
            assert!(app.project_ui.removing.contains_key(Path::new(path)));
        }
        assert!(!app.modal_is_open());
    }

    /// A channel that goes as Delete is pressed stops that press. The next one
    /// deletes the rest.
    #[test]
    fn a_target_that_goes_as_it_is_confirmed_stops_the_group_once() {
        let (mut app, _, ids) = fixture();
        select(&mut app, &ids[..2]);
        drop(app.begin_sidebar_group_delete());
        let drawn = rows_named(&app);
        Arc::make_mut(&mut app.durable)
            .channels
            .retain(|channel| channel.id != ids[1]);
        drop(app.update_sidebar_selection(Action::Confirm(drawn)));
        assert!(!app.channel_ui.deletion_running());
        assert!(
            app.sidebar_selection_ui
                .dialog
                .as_ref()
                .unwrap()
                .error
                .is_some()
        );
        drop(app.confirm_sidebar_selection());
        assert!(app.sidebar_selection_ui.dialog.is_none());
        assert!(app.channel_deletion_started(ids[0]));
    }

    /// Cancelling a group's deletion gives the keyboard to the dialog that
    /// waited beneath it, and not to the first row, which that one covers.
    #[test]
    fn a_cancelled_group_deletion_returns_to_the_form_it_covered() {
        use super::super::tests::{Keyboard, pull_request_test_dialog};
        use keyboard::key::Named;
        for escape in [true, false] {
            let (mut app, _, ids) = fixture();
            let form = pull_request_test_dialog();
            app.dialogs.pull_request = Some(form.clone());
            select(&mut app, &ids[..2]);
            drop(app.begin_sidebar_group_delete());
            let first = app.sidebar_selection_ui.dialog.as_ref().unwrap().targets[0].row;
            assert!(app.visible_sidebar_rows().contains(&first));

            let mut window = Keyboard::new(&mut app);
            window.focus(&close_focus_id());
            window.press(if escape { Named::Escape } else { Named::Enter });
            assert!(window.app.sidebar_selection_ui.dialog.is_none());
            assert!(!window.app.channel_ui.deletion_running());
            assert_eq!(window.app.dialogs.pull_request, Some(form));
            assert_eq!(window.focused(), Some(pull_request_dialog_focus_id()));
            window.press(Named::Escape);
            assert!(!window.app.modal_is_open(), "the next one closes the form");
        }
    }

    #[test]
    fn mixed_selection_cannot_delete_and_hidden_rows_are_pruned() {
        let (mut app, project, ids) = fixture();
        select(&mut app, &ids[..2]);
        app.select_sidebar_rows(SelectionRow::Project(project), SelectionIntent::Toggle);
        drop(app.begin_sidebar_group_delete());
        assert!(app.sidebar_selection_ui.dialog.is_none());
        assert!(!app.channel_ui.deletion_running());
        app.sidebar_state
            .apply(&SidebarAction::ToggleProject(project));
        app.prune_sidebar_row_selection();
        assert_eq!(
            app.sidebar_state.selected_rows(&app.visible_sidebar_rows()),
            vec![SelectionRow::Project(project)]
        );
    }

    fn channel_activation(app: &Cagents, channel: ChannelId) -> SidebarAction {
        use sidebar::navigation::{Activation, Current};
        let current = Current::find(&app.sidebar_model, SelectionRow::Channel(channel)).unwrap();
        SidebarAction::ActivateRow(Activation::open(current))
    }

    #[test]
    fn an_approved_click_and_legacy_enter_clear_selection_and_anchor_the_range() {
        for keyboard in [false, true] {
            let (mut app, _, ids) = fixture();
            select(&mut app, &ids[1..]);
            let action = if keyboard {
                SidebarAction::NavigateRow {
                    row: SelectionRow::Channel(ids[0]),
                    key: keyboard::key::Named::Enter,
                }
            } else {
                channel_activation(&app, ids[0])
            };
            drop(app.update(Message::Sidebar(action)));
            assert_eq!(app.durable.active_channel, Some(ids[0]));
            assert!(!app.sidebar_state.has_row_selection());
            drop(app.update(Message::Sidebar(SidebarAction::SelectRows {
                row: SelectionRow::Channel(ids[1]),
                intent: SelectionIntent::Range { extend: false },
            })));
            assert_eq!(selected(&app), [ids[0], ids[1]]);
        }
    }

    #[test]
    fn a_queued_channel_click_requires_the_same_checkout_after_projection() {
        for project_refreshed in [false, true] {
            let (mut app, _, ids) = fixture();
            let old_click = channel_activation(&app, ids[0]);
            select(&mut app, &ids[1..]);
            let channel = &mut Arc::make_mut(&mut app.durable).channels[0];
            channel.checkout = Some("/selection-project/new-checkout".into());
            if project_refreshed {
                app.refresh_sidebar_channels();
            }
            drop(app.update(Message::Sidebar(old_click)));
            assert_eq!(app.durable.active_channel, Some(ids[2]));
            assert_eq!(selected(&app), ids[1..]);
        }
    }

    #[test]
    fn a_queued_channel_click_opens_the_same_checkout_after_a_title_refresh() {
        let (mut app, _, ids) = fixture();
        let click = channel_activation(&app, ids[0]);
        Arc::make_mut(&mut app.durable).channels[0].title = "New title".into();
        app.refresh_sidebar_channels();

        drop(app.update(Message::Sidebar(click)));

        assert_eq!(app.durable.active_channel, Some(ids[0]));
    }

    #[test]
    fn deleting_a_focused_row_outside_the_selection_targets_only_that_row() {
        let (mut app, _, ids) = fixture();
        select(&mut app, &ids[..2]);
        drop(app.update(Message::Sidebar(SidebarAction::DeleteRow(
            SelectionRow::Channel(ids[2]),
        ))));
        assert!(app.sidebar_selection_ui.dialog.is_none());
        assert!(
            app.channel_ui.modal_open(),
            "a keystroke asks first, even for an empty channel"
        );
        drop(app.handle_channel_ui(channel_ui::Action::ConfirmDelete));
        let remaining = app
            .durable
            .channels
            .iter()
            .map(|channel| channel.id)
            .collect::<Vec<_>>();
        assert_eq!(remaining, ids[..2]);
        assert_eq!(
            selected(&app),
            [ids[0], ids[1]],
            "the untouched selection survives"
        );
    }

    /// At the minimum 900x600 window with 150% interface scale, a long group
    /// scrolls, and both of its actions stay whole and inside the window
    /// rather than being squeezed below their labels.
    #[test]
    fn group_actions_stay_in_reach_at_the_scaled_minimum_window() {
        let (mut app, project, _) = fixture();
        let more = (3..30).map(|_| ChannelId::new()).collect::<Vec<_>>();
        let durable = Arc::make_mut(&mut app.durable);
        for (index, id) in more.iter().enumerate() {
            durable.channels.push(ProjectChannel {
                title_source: Default::default(),
                id: *id,
                project_id: project,
                title: format!("Channel {}", index + 3),
                ordinal: index as u32 + 3,
                shared: false,
                cards: Vec::new(),
                focused: None,
                checkout: None,
            });
        }
        app.refresh_sidebar_channels();
        select(&mut app, &more);
        drop(app.begin_sidebar_group_delete());
        // The dialog's own recovery message, after a member changed.
        app.sidebar_selection_ui.dialog.as_mut().unwrap().error = Some(
            "A selected channel changed while this was open. Review it and confirm again.".into(),
        );
        for id in [close_focus_id(), focus_id()] {
            let geometry = |window| {
                super::super::dialog_ui::tests::action_geometry(
                    app.sidebar_selection_dialog().unwrap(),
                    window,
                    &id,
                )
            };
            let (_, _, _, natural) = geometry(iced::Size::new(1200.0, 900.0));
            let (window, _, _, control) = geometry(iced::Size::new(600.0, 400.0));
            assert!(
                control.height == natural.height
                    && control.y >= 0.0
                    && control.y + control.height <= window.height,
                "{id:?} must stay whole and inside the window: {control:?}, not {natural:?}"
            );
        }
    }

    #[test]
    fn a_selection_of_one_uses_that_rows_own_confirmation() {
        let (mut app, project, _) = fixture();
        app.select_sidebar_rows(SelectionRow::Project(project), SelectionIntent::Toggle);
        drop(app.begin_sidebar_group_delete());
        assert!(app.sidebar_selection_ui.dialog.is_none());
        assert!(
            app.project_ui.modal_open(),
            "the project's own Remove confirmation, with its cascade, opens"
        );
    }

    #[test]
    fn a_blocked_member_stays_while_the_others_go() {
        let (mut app, project, _) = fixture();
        let other = ProjectId::new();
        app.sidebar_model.projects.push(SidebarProject::new(
            other,
            RepositoryId::new(),
            "Other project".into(),
            "/other-project".into(),
            Vec::new(),
            Vec::new(),
        ));
        app.select_sidebar_rows(SelectionRow::Project(project), SelectionIntent::Toggle);
        app.select_sidebar_rows(SelectionRow::Project(other), SelectionIntent::Toggle);
        drop(app.begin_sidebar_group_delete());
        app.project_ui
            .removing
            .insert("/selection-project".into(), Vec::new());
        assert_eq!(staying(&app), 1, "the blocker is shown, not toasted");
        let said = super::super::chat_ui::tests::texts(
            app.sidebar_selection_dialog().unwrap(),
            iced::Size::new(1200.0, 800.0),
        );
        for text in ["Remove 1 project from cagents?", "Won't be removed"] {
            assert!(said.iter().any(|said| said == text), "{text}: {said:?}");
        }
        drop(app.confirm_sidebar_selection());
        assert!(app.sidebar_selection_ui.dialog.is_none());
        assert!(
            app.project_ui
                .removing
                .contains_key(Path::new("/other-project"))
        );
        assert!(!app.project_ui.closing.contains_key(&project));
    }

    /// With nothing that can go, there is nothing to confirm. What keeps the
    /// rows clears in the background, and the open question notices.
    #[test]
    fn a_group_that_stays_whole_waits_for_a_row_that_can_go() {
        let (mut app, project, _) = fixture();
        let other = ProjectId::new();
        app.sidebar_model.projects.push(SidebarProject::new(
            other,
            RepositoryId::new(),
            "Other project".into(),
            "/other-project".into(),
            Vec::new(),
            Vec::new(),
        ));
        app.select_sidebar_rows(SelectionRow::Project(project), SelectionIntent::Toggle);
        app.select_sidebar_rows(SelectionRow::Project(other), SelectionIntent::Toggle);
        drop(app.begin_sidebar_group_delete());
        for path in ["/selection-project", "/other-project"] {
            app.project_ui.removing.insert(path.into(), Vec::new());
        }
        assert_eq!(staying(&app), 2);
        assert_eq!(app.sidebar_selection_focus(), Some(close_focus_id()));
        drop(app.confirm_sidebar_selection());
        assert!(app.sidebar_selection_ui.dialog.is_some());

        app.project_ui.removing.remove(Path::new("/other-project"));
        assert_eq!(staying(&app), 1);
        drop(app.confirm_sidebar_selection());
        assert!(app.sidebar_selection_ui.dialog.is_none());
        assert!(
            app.project_ui
                .removing
                .contains_key(Path::new("/other-project"))
        );
    }

    /// The open dialog reads its blockers live on every frame. With many
    /// worktrees, drawing it must not resolve any of their paths on disk. The
    /// unsaved editor and the review checkout are filed by their repository
    /// or channel, and the one session filed only by its directory blocks
    /// nothing, so neither check needs a project's directory scope.
    #[test]
    fn drawing_a_project_group_dialog_resolves_no_paths_on_disk() {
        let (mut app, project, channels) = fixture();
        let worktrees = |name: &str| {
            (0..200)
                .map(|index| {
                    crate::sidebar::SidebarWorktree::new(
                        crate::model::WorktreeId::new(),
                        PathBuf::from(format!("/{name}-wt/wt-{index}")),
                        Some(format!("feature/wt-{index}")),
                        false,
                        false,
                        None,
                        None,
                        None,
                    )
                })
                .collect::<Vec<_>>()
        };
        app.sidebar_model.projects[0].worktrees = worktrees("selection-project").into();
        let [reviewing, idle] = [ProjectId::new(), ProjectId::new()];
        for (id, name) in [(reviewing, "reviewing-project"), (idle, "idle-project")] {
            app.sidebar_model.projects.push(SidebarProject::new(
                id,
                RepositoryId::new(),
                name.into(),
                format!("/{name}").into(),
                worktrees(name),
                Vec::new(),
            ));
        }
        let review_channel = ChannelId::new();
        Arc::make_mut(&mut app.durable)
            .channels
            .push(ProjectChannel {
                title_source: Default::default(),
                id: review_channel,
                project_id: reviewing,
                title: "Review".into(),
                ordinal: 0,
                shared: false,
                cards: Vec::new(),
                focused: None,
                checkout: None,
            });
        app.refresh_sidebar_channels();

        // The selected project has an unsaved editor and sessions in its
        // channel.
        drop(app.add_terminal("/selection-project-wt/wt-3/src".into()));
        drop(
            app.add_repository_card(
                project,
                "/selection-project".into(),
                "/selection-project-wt/wt-1".into(),
                None,
            )
            .1,
        );
        let editor = app.workspace.focused().unwrap();
        app.cards.insert(
            editor,
            CardRuntime::Repository(Box::new(RepositoryRuntime::dirty_fixture(editor))),
        );
        // Another project's review is reconciling its checkout.
        Arc::make_mut(&mut app.durable).active_channel = Some(review_channel);
        let (review, _) = app.add_pull_requests_card("/reviewing-project".into());
        let Some(CardRuntime::PullRequests(pane)) = app.cards.get_mut(&review) else {
            panic!("pull request pane")
        };
        pane.review.fixture_existing_checkout_pending();
        drop(app.add_terminal("/reviewing-project-wt/wt-7".into()));
        // A session outside every channel is filed only by its directory.
        // Nothing about it blocks, so neither check asks who owns it.
        Arc::make_mut(&mut app.durable).active_channel = None;
        drop(app.add_terminal("/idle-project-wt/wt-9".into()));
        let unfiled = app.workspace.focused().unwrap();
        assert!(
            app.durable
                .channels
                .iter()
                .all(|channel| !channel.cards.contains(&unfiled))
        );
        Arc::make_mut(&mut app.durable).active_channel = Some(channels[2]);

        for id in [project, reviewing, idle] {
            app.select_sidebar_rows(SelectionRow::Project(id), SelectionIntent::Toggle);
        }
        drop(app.begin_sidebar_group_delete());

        let before = super::super::project_ui::scope_resolutions();
        for _ in 0..3 {
            assert!(app.sidebar_selection_dialog().is_some());
        }
        assert_eq!(
            super::super::project_ui::scope_resolutions(),
            before,
            "drawing the dialog resolved paths on disk"
        );
        // The live blockers still reach the frame without that work.
        assert_eq!(staying(&app), 2);
        assert_eq!(
            app.selected_project_removal_blocker(project).as_deref(),
            Some("Save or close the files with unsaved changes in this project first.")
        );
        let review_blocker = app
            .selected_project_removal_blocker(reviewing)
            .expect("PR checkout reconciliation blocks project removal");
        assert!(
            review_blocker.contains("A pull request is still being checked out."),
            "{review_blocker}"
        );
        assert_eq!(app.selected_project_removal_blocker(idle), None);
        // Only the one nothing keeps is removed.
        drop(app.confirm_sidebar_selection());
        assert!(app.sidebar_selection_ui.dialog.is_none());
        for (path, goes) in [
            ("/selection-project", false),
            ("/reviewing-project", false),
            ("/idle-project", true),
        ] {
            assert_eq!(
                app.project_ui.removing.contains_key(Path::new(path)),
                goes,
                "{path}"
            );
        }
    }

    /// A group confirmation holds each channel to the panes it counted. One
    /// that gains a pane meanwhile is shown again rather than deleted.
    #[test]
    fn a_channel_that_gains_a_pane_holds_the_group_until_confirmed_again() {
        let (mut app, _, ids) = fixture();
        select(&mut app, &ids[..2]);
        drop(app.begin_sidebar_group_delete());
        let counted = |app: &Cagents| {
            app.sidebar_selection_ui
                .dialog
                .as_ref()
                .unwrap()
                .targets
                .iter()
                .find(|target| target.row == SelectionRow::Channel(ids[0]))
                .and_then(|target| target.consent.as_ref())
                .map(|consent| consent.chats() + consent.terminals())
        };
        assert_eq!(counted(&app), Some(0));

        let durable = Arc::make_mut(&mut app.durable);
        let arrival = durable.cards[0].id;
        durable.channels[0].cards.push(arrival);
        drop(app.confirm_sidebar_selection());
        let dialog = app
            .sidebar_selection_ui
            .dialog
            .as_ref()
            .expect("the group is shown again");
        assert!(dialog.error.is_some());
        assert_eq!(counted(&app), Some(1));
        assert!(ids[..2].iter().all(|id| !app.channel_ui.is_deleting(*id)));
        assert!(
            app.durable
                .channels
                .iter()
                .any(|channel| channel.id == ids[1])
        );

        drop(app.confirm_sidebar_selection());
        assert!(app.sidebar_selection_ui.dialog.is_none());
        assert!(app.channel_ui.is_deleting(ids[0]));
    }

    /// #2876: a group with unsaved editors asks about each, as deleting one
    /// channel does, and goes on or stays whole with the answers.
    #[test]
    fn unsaved_editors_are_resolved_before_the_group_goes() {
        for discard in [true, false] {
            let (mut app, _, ids) = fixture();
            let durable = Arc::make_mut(&mut app.durable);
            let template = durable.cards[0].clone();
            let editors = [CardId::new(), CardId::new()];
            for (index, editor) in editors.into_iter().enumerate() {
                let mut state = template.clone();
                state.id = editor;
                durable.cards.push(state);
                durable.channels[index].cards.push(editor);
                app.cards.insert(
                    editor,
                    CardRuntime::Repository(Box::new(RepositoryRuntime::dirty_fixture(editor))),
                );
            }
            select(&mut app, &ids[..2]);
            drop(app.begin_sidebar_group_delete());
            assert_eq!(staying(&app), 0, "unsaved editors are offered, not refused");
            drop(app.confirm_sidebar_selection());
            let asked = |app: &Cagents| {
                app.dialogs
                    .dirty_repository_close
                    .as_ref()
                    .map(|close| close.card)
            };
            let first = asked(&app).expect("the first editor is asked about");
            assert!(ids[..2].iter().all(|id| !app.channel_ui.is_deleting(*id)));
            drop(app.update(Message::DiscardAndCloseRepository(first)));
            let second = asked(&app).expect("then the second");
            assert_ne!(first, second);
            assert!(ids[..2].iter().all(|id| !app.channel_ui.is_deleting(*id)));
            if discard {
                drop(app.update(Message::DiscardAndCloseRepository(second)));
            } else {
                drop(app.update(Message::CancelRepositoryClose));
            }
            assert_eq!(asked(&app), None);
            assert!(app.sidebar_selection_ui.dialog.is_none());
            assert!(app.sidebar_selection_ui.resolving.is_none());
            for id in &ids[..2] {
                assert_eq!(app.channel_deletion_started(*id), discard);
            }
            assert_eq!(app.editor_holds_unsaved_work(second), !discard);
        }
    }

    /// A row that stays, and could go by the time the last editor is resolved,
    /// still stays: the person confirmed without it.
    #[test]
    fn a_row_that_clears_while_an_editor_is_resolved_still_stays() {
        let (mut app, _, ids) = fixture();
        let durable = Arc::make_mut(&mut app.durable);
        let template = durable.cards[0].clone();
        let [editor, moving] = [CardId::new(), CardId::new()];
        for (index, card) in [(0, editor), (2, moving)] {
            let mut state = template.clone();
            state.id = card;
            durable.cards.push(state);
            durable.channels[index].cards.push(card);
        }
        app.cards.insert(
            editor,
            CardRuntime::Repository(Box::new(RepositoryRuntime::dirty_fixture(editor))),
        );
        app.mark_pane_moving(moving);
        select(&mut app, &ids[..3]);
        drop(app.begin_sidebar_group_delete());
        assert_eq!(staying(&app), 1);
        drop(app.confirm_sidebar_selection());
        assert!(app.dialogs.dirty_repository_close.is_some());

        app.shared_views.requested_transfers.clear();
        drop(app.update(Message::DiscardAndCloseRepository(editor)));

        assert!(app.sidebar_selection_ui.dialog.is_none());
        assert!(app.sidebar_selection_ui.resolving.is_none());
        assert!(app.channel_deletion_started(ids[0]));
        assert!(app.channel_deletion_started(ids[1]));
        assert!(!app.channel_deletion_started(ids[2]));
        assert!(
            (app.durable.channels.iter()).any(|channel| channel.id == ids[2]),
            "it was listed as staying"
        );
    }

    #[test]
    fn model_refresh_prunes_removed_rows_without_another_sidebar_click() {
        let (mut app, _, ids) = fixture();
        select(&mut app, &ids[..2]);
        Arc::make_mut(&mut app.durable)
            .channels
            .retain(|channel| channel.id != ids[0]);
        drop(app.update(Message::GitUi(git_ui::Action::Changed)));
        assert_eq!(
            app.sidebar_state.selected_rows(&app.visible_sidebar_rows()),
            vec![SelectionRow::Channel(ids[1])]
        );
    }
}

#[derive(Debug, Clone)]
pub enum Action {
    /// Ask again what deleting the worktrees would lose.
    CheckAgain,
    /// Delete these, the rows the question listed as going. Confirming takes
    /// them from the list as it was drawn, so that what cleared or came up
    /// since can't add a row or drop one unsaid.
    Confirm(Vec<SelectionRow>),
    Dismiss,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Target {
    row: SelectionRow,
    directory: PathBuf,
    label: String,
    /// Where the row lives: a path for projects and worktrees, the project
    /// for a channel. Labels alone repeat across projects.
    detail: String,
    /// Why this member can't go now. It stays, and the others still go.
    blocker: Option<String>,
    /// For a channel, what deleting it closes, as the dialog reports it.
    /// Confirm deletes it only while this still covers the channel.
    consent: Option<channel_ui::Consent>,
}

#[derive(Debug)]
pub(super) struct Dialog {
    targets: Vec<Target>,
    error: Option<String>,
    /// Ends the checks of its worktrees with the dialog.
    _checks: Vec<iced::task::Handle>,
}

/// The selected worktrees that stay as the only other one is asked about
/// alone. A question about several lists them instead.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct LeftOut {
    /// Their projects can't be read.
    unreadable: usize,
    /// They are main checkouts.
    main: usize,
}

impl LeftOut {
    /// What the confirmation says of them.
    pub(super) fn notes(self) -> impl Iterator<Item = String> {
        let unreadable = match self.unreadable {
            0 => None,
            1 => Some(
                "Another selected worktree stays, because its project couldn't be read.".to_owned(),
            ),
            count => Some(format!(
                "{count} other selected worktrees stay, because their projects couldn't be read."
            )),
        };
        let main = match self.main {
            0 => None,
            1 => Some("The selected main checkout stays, because it can't be deleted.".to_owned()),
            count => Some(format!(
                "{count} selected main checkouts stay, because they can't be deleted."
            )),
        };
        unreadable.into_iter().chain(main)
    }
}

const MAIN_CHECKOUT_STAYS: &str = "The main checkout can't be deleted.";

impl Dialog {
    fn kind(&self) -> SelectionRow {
        self.targets[0].row
    }

    /// Deleting worktrees deletes files, so it is always asked about.
    fn question(&self) -> dialog_ui::Question {
        match self.kind() {
            SelectionRow::Worktree(..) => dialog_ui::Question::DeleteSelectedWorktrees,
            SelectionRow::Project(_)
            | SelectionRow::Channel(_)
            | SelectionRow::Card(_)
            | SelectionRow::Bot(_) => dialog_ui::Question::DeleteSidebarSelection,
        }
    }

    fn worktrees(&self) -> impl Iterator<Item = (ProjectId, WorktreeId, &Path)> {
        worktrees_of(&self.targets)
    }

    /// The rows that go, or may, by `fates`.
    fn going(&self, fates: &[Fate]) -> Vec<&Target> {
        self.targets
            .iter()
            .zip(fates)
            .filter(|(_, fate)| fate.may_go())
            .map(|(target, _)| target)
            .collect()
    }
}

/// Those of `targets` that are worktrees.
fn worktrees_of<'a>(
    targets: impl IntoIterator<Item = &'a (impl std::borrow::Borrow<Target> + 'a)>,
) -> impl Iterator<Item = (ProjectId, WorktreeId, &'a Path)> {
    targets.into_iter().filter_map(|target| {
        let target = target.borrow();
        match target.row {
            SelectionRow::Worktree(project, worktree) => {
                Some((project, worktree, target.directory.as_path()))
            }
            _ => None,
        }
    })
}

/// The panes the channels among `targets` close.
fn cards_of<'a>(
    targets: impl IntoIterator<Item = &'a (impl std::borrow::Borrow<Target> + 'a)>,
) -> impl Iterator<Item = CardId> {
    targets
        .into_iter()
        .filter_map(|target| target.borrow().consent.as_ref())
        .flat_map(channel_ui::Consent::cards)
}

pub(super) fn focus_id() -> widget::Id {
    widget::Id::new("dialog.sidebar-selection.confirm")
}

pub(super) fn close_focus_id() -> widget::Id {
    widget::Id::new("dialog.sidebar-selection.close")
}

impl Cagents {
    pub(super) fn visible_sidebar_rows(&self) -> Vec<SelectionRow> {
        sidebar::visible_selection_rows(
            &self.sidebar_model,
            &self.sidebar_state,
            matches!(self.projects_sidebar_mode(), SidebarMode::Compact),
        )
    }

    /// The row an arrow, Home or End leads to from `row`, among the rendered
    /// rows, which in the compact rail are not all. A stale focus is no longer
    /// a source.
    pub(super) fn sidebar_keyboard_neighbor(
        &self,
        row: SelectionRow,
        key: keyboard::key::Named,
    ) -> Option<SelectionRow> {
        let step = ListStep::named(key)?;
        let rows = self.visible_sidebar_rows();
        let index = rows.iter().position(|candidate| *candidate == row)?;
        step.target(Some(index), rows.len(), Ends::Stop, |_| true, |_, _| false)
            .map(|target| rows[target])
    }

    /// The control of the heading `row` is listed under: its project's, or that
    /// of the Attention list's Working section. A pane outside every project has
    /// none to go to.
    pub(super) fn sidebar_row_heading(&self, row: SelectionRow) -> Option<widget::Id> {
        let rows = self.visible_sidebar_rows();
        let index = rows.iter().position(|candidate| *candidate == row)?;
        let place = sidebar::pane_row_place(
            &self.sidebar_model,
            &self.sidebar_state,
            self.projects_sidebar_mode() == SidebarMode::Compact,
            row,
        );
        match place {
            Some(sidebar::PaneRowPlace::InProgress) => {
                return Some(sidebar::in_progress_focus_id());
            }
            Some(sidebar::PaneRowPlace::OtherFolders) => return None,
            Some(sidebar::PaneRowPlace::Project(_)) | None => {}
        }
        rows[..index]
            .iter()
            .rev()
            .find(|row| matches!(row, SelectionRow::Project(_)))
            .map(|project| sidebar::selection_row_focus_id(*project))
    }

    /// The row the keyboard goes on to as the rows `leaving` leave the
    /// sidebar: the one after them, or else the one before.
    pub(super) fn sidebar_row_beside(&self, leaving: &[SelectionRow]) -> Option<SelectionRow> {
        let stays = |row: &&SelectionRow| {
            !leaving.contains(*row)
                && match **row {
                    SelectionRow::Channel(id) => !self.channel_ui.is_deleting(id),
                    SelectionRow::Card(_) | SelectionRow::Bot(_) => false,
                    SelectionRow::Project(_) | SelectionRow::Worktree(..) => true,
                }
        };
        let rows = self.visible_sidebar_rows();
        let first = rows.iter().position(|row| leaving.contains(row))?;
        rows[first..]
            .iter()
            .find(stays)
            .or_else(|| rows[..first].iter().rev().find(stays))
            .copied()
    }

    /// The rows that leave the sidebar with `project`: its heading and those
    /// listed under it.
    pub(super) fn sidebar_rows_of_project(&self, project: ProjectId) -> Vec<SelectionRow> {
        let heading = SelectionRow::Project(project);
        let mut rows = self
            .visible_sidebar_rows()
            .into_iter()
            .skip_while(|row| *row != heading);
        rows.next()
            .into_iter()
            .chain(rows.take_while(|row| !matches!(row, SelectionRow::Project(_))))
            .collect()
    }

    /// Takes the keyboard on to `next`, the row beside `leaving`, as those rows
    /// go; see [`sidebar::hand_on_from_rows`]. A reader on the pointer had no
    /// keyboard there to lose.
    pub(super) fn hand_on_from_sidebar_rows(
        leaving: impl IntoIterator<Item = SelectionRow>,
        next: Option<SelectionRow>,
    ) -> Task<Message> {
        next.filter(|_| !crate::interaction::pointer_pressed_last())
            .map_or_else(Task::none, |next| {
                sidebar::hand_on_from_rows(leaving, next).map(cosmic::Action::App)
            })
    }

    pub(super) fn select_sidebar_rows(&mut self, row: SelectionRow, intent: SelectionIntent) {
        // Navigation only moves the anchor, so a plain click never pays for
        // the filtered row order.
        let visible = if intent == SelectionIntent::Navigate {
            Vec::new()
        } else {
            self.visible_sidebar_rows()
        };
        self.sidebar_state.select_rows(row, intent, &visible);
    }

    /// Drops selected rows a filter, collapse, or reload hid. Free while
    /// nothing is selected, which is the ordinary state.
    pub(super) fn prune_sidebar_row_selection(&mut self) {
        if !self.sidebar_state.has_row_selection() {
            return;
        }
        let visible = self.visible_sidebar_rows();
        self.sidebar_state.prune_row_selection(&visible);
    }

    /// Deletes one row through the confirmation its context menu opens, so a
    /// keyboard Delete and the menu can never ask different questions.
    pub(super) fn delete_sidebar_row(&mut self, row: SelectionRow) -> Task<Message> {
        match row {
            SelectionRow::Project(project_id) => {
                self.handle_project_action(project_ui::Action::Command {
                    project_id,
                    worktree_id: None,
                    command: sidebar::ProjectCommand::Remove,
                })
            }
            SelectionRow::Worktree(project_id, worktree_id)
                if self.is_main_checkout(project_id, worktree_id) =>
            {
                self.status = Some(TransientNotice::warning(Raised::Asked, MAIN_CHECKOUT_STAYS));
                Task::none()
            }
            SelectionRow::Worktree(project_id, worktree_id) => {
                self.handle_project_action(project_ui::Action::Command {
                    project_id,
                    worktree_id: Some(worktree_id),
                    command: sidebar::ProjectCommand::Delete,
                })
            }
            SelectionRow::Channel(id) => {
                self.handle_channel_ui(channel_ui::Action::RequestDelete(id))
            }
            // A pane row only points at a pane; the sidebar never closes it.
            // A bot is removed from its page, which its menu opens.
            SelectionRow::Card(_) | SelectionRow::Bot(_) => Task::none(),
        }
    }

    fn is_main_checkout(&self, project: ProjectId, worktree: WorktreeId) -> bool {
        self.sidebar_model.project(project).is_some_and(|project| {
            project
                .worktrees
                .iter()
                .any(|row| row.id == worktree && project.is_primary_worktree(&row.path))
        })
    }

    fn selected_row_target(&self, row: SelectionRow) -> Result<Target, String> {
        match row {
            SelectionRow::Project(id) => {
                let project = self
                    .sidebar_model
                    .project(id)
                    .ok_or("The selected project is no longer open.")?;
                Ok(Target {
                    row,
                    directory: project.repository.clone(),
                    label: project.name.clone(),
                    detail: super::display_path(project.folder()).into_owned(),
                    blocker: self.selected_project_removal_blocker(id),
                    consent: None,
                })
            }
            SelectionRow::Worktree(project, id) => {
                let gone = "The selected worktree is no longer open.";
                let project = self.sidebar_model.project(project).ok_or(gone)?;
                let worktree = project.worktrees.iter().find(|worktree| worktree.id == id);
                let worktree = worktree.ok_or(gone)?;
                Ok(Target {
                    row,
                    directory: worktree.path.clone(),
                    label: worktree.label().to_owned(),
                    detail: super::display_path(&worktree.path).into_owned(),
                    blocker: if self.is_main_checkout(project.id, id) {
                        Some(MAIN_CHECKOUT_STAYS.into())
                    } else {
                        self.group_deletion_blocker(project.id, id)
                    },
                    consent: None,
                })
            }
            SelectionRow::Channel(id) => {
                let channel = self
                    .durable
                    .channels
                    .iter()
                    .find(|channel| channel.id == id)
                    .ok_or("The selected channel is no longer open.")?;
                let project = self
                    .sidebar_model
                    .project(channel.project_id)
                    .ok_or("The selected channel's project is no longer open.")?;
                let blocker = if let Some(reason) = self.workspace_write_hold_reason() {
                    Some(reason.into())
                } else if self.channel_ui.is_deleting(id) {
                    Some("Channel deletion is already in progress.".into())
                } else {
                    self.channel_move_blocker(&channel.cards).map(str::to_owned)
                };
                Ok(Target {
                    row,
                    directory: project.repository.clone(),
                    label: channel_ui::channel_display_title(
                        channel,
                        self.sidebar_model.project(channel.project_id),
                    )
                    .into_owned(),
                    detail: project.name.clone(),
                    blocker,
                    consent: Some(self.channel_deletion_consent(channel)),
                })
            }
            SelectionRow::Card(_) => Err("Panes cannot be closed from the sidebar.".into()),
            SelectionRow::Bot(_) => Err("Bots are removed on their pages.".into()),
        }
    }

    /// What the open question says of each of its rows. What keeps one can
    /// clear or come up in the background, as an editor saves, so it is read
    /// live, as Confirm does.
    fn selection_fates(&self, dialog: &Dialog) -> Vec<Fate> {
        dialog
            .targets
            .iter()
            .map(|target| match self.selected_row_target(target.row) {
                Err(gone) => Fate::Stays(gone),
                Ok(now) if now.directory != target.directory => {
                    Fate::Stays("It moved while this was open.".to_owned())
                }
                Ok(Target {
                    blocker: Some(blocker),
                    ..
                }) => Fate::Stays(blocker),
                Ok(_) => match target.row {
                    SelectionRow::Worktree(_, worktree)
                        if self.worktree_deletion_consent(worktree).is_none() =>
                    {
                        Fate::Checking
                    }
                    _ => Fate::Goes,
                },
            })
            .collect()
    }

    /// Confirms the open question as it reads now.
    #[cfg(test)]
    pub(super) fn confirm_sidebar_selection(&mut self) -> Task<Message> {
        let Some(dialog) = &self.sidebar_selection_ui.dialog else {
            return Task::none();
        };
        let going = dialog.going(&self.selection_fates(dialog));
        let going = going.iter().map(|target| target.row).collect();
        self.update_sidebar_selection(Action::Confirm(going))
    }

    /// Where the open group question takes the keyboard: its deletion, or
    /// Cancel where that would delete nothing, changed under the last answer or
    /// as a review kept a row, or would lose uncommitted work or close a
    /// terminal.
    pub(super) fn sidebar_selection_focus(&self) -> Option<widget::Id> {
        let dialog = self.sidebar_selection_ui.dialog.as_ref()?;
        let going = dialog.going(&self.selection_fates(dialog));
        let ready = dialog.error.is_none()
            && !going.is_empty()
            && !self.worktree_deletion_refused(dialog.worktrees().map(|(_, id, _)| id))
            && self.group_deletion_expected(
                &worktrees_of(&going)
                    .map(|(_, worktree, path)| (worktree, path))
                    .collect::<Vec<_>>(),
            );
        Some(
            dialog
                .question()
                .initial_focus_if(ready, close_focus_id(), focus_id()),
        )
    }

    fn focus_sidebar_selection(&self) -> Task<Message> {
        self.sidebar_selection_focus()
            .map_or_else(Task::none, |focus| {
                iced::widget::operation::focus(focus).map(cosmic::Action::App)
            })
    }

    /// Deletes the explicit selection. One member is simply that row, so it
    /// gets that row's own confirmation; several get one group confirmation
    /// that names every member and what goes with them.
    pub(super) fn begin_sidebar_group_delete(&mut self) -> Task<Message> {
        let visible = self.visible_sidebar_rows();
        self.sidebar_state.prune_row_selection(&visible);
        let mut selected = self.sidebar_state.selected_rows(&visible);
        let Some(&first) = selected.first() else {
            return Task::none();
        };
        if selected
            .iter()
            .any(|row| std::mem::discriminant(row) != std::mem::discriminant(&first))
        {
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
                "Select only projects, worktrees, or channels to delete together.",
            ));
            return Task::none();
        }
        let mut refusal = None;
        selected.retain(|row| {
            let leaving = self.sidebar_row_leaving(*row);
            if let Some(leaving) = leaving {
                refusal.get_or_insert(leaving);
            }
            leaving.is_none()
        });
        // As the row's menu counts them.
        let mut left_out = LeftOut::default();
        let mut can_go = selected.iter().copied().filter(|row| {
            let SelectionRow::Worktree(project, worktree) = *row else {
                return true;
            };
            let reason = if let Some(reason) = self.unreadable_deletion_blocker(project) {
                left_out.unreadable += 1;
                reason
            } else if self.is_main_checkout(project, worktree) {
                left_out.main += 1;
                MAIN_CHECKOUT_STAYS
            } else {
                return true;
            };
            refusal.get_or_insert(reason);
            false
        });
        let first = can_go.next();
        let several = can_go.next().is_some();
        // To the end, so that it counts all of them.
        can_go.for_each(drop);
        match first {
            None => {
                self.status = refusal.map(|reason| TransientNotice::warning(Raised::Asked, reason));
                return Task::none();
            }
            Some(only) if !several => {
                let ask = self.delete_sidebar_row(only);
                self.project_ui.leave_out(left_out);
                return ask;
            }
            Some(_) => {}
        }
        let (check, checks) = self.check_selected_worktrees(&selected);
        match selected
            .into_iter()
            .map(|row| self.selected_row_target(row))
            .collect::<Result<Vec<_>, _>>()
        {
            Ok(targets) => {
                let dialog = Dialog {
                    targets,
                    error: None,
                    _checks: checks,
                };
                let running = self.read_terminals_running(cards_of(&dialog.targets));
                self.sidebar_selection_ui.resolving = None;
                self.sidebar_selection_ui.dialog = Some(dialog);
                Task::batch([self.focus_sidebar_selection(), check, running])
            }
            Err(error) => {
                self.status = Some(TransientNotice::warning(Raised::Asked, error));
                Task::none()
            }
        }
    }

    /// Why `row` needs no deleting: that is under way.
    fn sidebar_row_leaving(&self, row: SelectionRow) -> Option<&'static str> {
        match row {
            SelectionRow::Project(id) => self
                .project_closing(self.sidebar_model.project(id)?)
                .then_some("Project removal is already in progress."),
            SelectionRow::Worktree(_, id) => self
                .project_ui
                .is_deleting(id)
                .then_some("Worktree deletion is already in progress."),
            SelectionRow::Channel(id) => self
                .channel_ui
                .is_deleting(id)
                .then_some("Channel deletion is already in progress."),
            SelectionRow::Card(_) | SelectionRow::Bot(_) => None,
        }
    }

    /// Asks what deleting the worktrees among `rows` would lose, but for main
    /// checkouts, which stay whatever is in them.
    fn check_selected_worktrees(
        &mut self,
        rows: &[SelectionRow],
    ) -> (Task<Message>, Vec<iced::task::Handle>) {
        let worktrees: Vec<_> = rows
            .iter()
            .filter_map(|row| match *row {
                SelectionRow::Worktree(project, worktree) => Some((project, worktree)),
                _ => None,
            })
            .filter(|(project, worktree)| !self.is_main_checkout(*project, *worktree))
            .collect();
        self.check_worktree_deletions(worktrees, &worktree_deletion::Cause::Chosen)
    }

    /// The unsaved editors of a confirmed group are saved or discarded: goes
    /// on as Confirm does, which checks every member again.
    pub(super) fn resume_sidebar_group_delete(&mut self) -> Task<Message> {
        let Some((dialog, rows)) = self.sidebar_selection_ui.resolving.take() else {
            return Task::none();
        };
        self.sidebar_selection_ui.dialog = Some(dialog);
        self.update_sidebar_selection(Action::Confirm(rows))
    }

    pub(super) fn update_sidebar_selection(&mut self, action: Action) -> Task<Message> {
        let Some(mut dialog) = self.sidebar_selection_ui.dialog.take() else {
            return Task::none();
        };
        let listed = match action {
            Action::Confirm(ref listed) => listed.as_slice(),
            _ => &[],
        };
        if matches!(action, Action::Dismiss) {
            let visible = self.visible_sidebar_rows();
            return match dialog.targets.first().map(|target| target.row) {
                // A dialog this one covered has the keyboard before the row.
                Some(row) if visible.contains(&row) && !self.modal_is_open() => {
                    iced::widget::operation::focus(sidebar::selection_row_focus_id(row))
                        .map(cosmic::Action::App)
                }
                _ => self.focus_after_dialog(),
            };
        }
        if matches!(action, Action::CheckAgain) {
            let rows: Vec<_> = dialog.targets.iter().map(|target| target.row).collect();
            let (check, checks) = self.check_selected_worktrees(&rows);
            dialog._checks = checks;
            dialog.error = None;
            self.sidebar_selection_ui.dialog = Some(dialog);
            let focus = iced::widget::operation::focus(close_focus_id());
            return Task::batch([focus.map(cosmic::Action::App), check]);
        }
        // Every row is looked at again before any goes. A reload may have
        // moved or removed one, or dirtied a worktree, since the list the
        // person confirmed was drawn. Only if it still reads the same do its
        // rows go, and never one it said would stay.
        dialog.error = None;
        let fates = self.selection_fates(&dialog);
        let checking = fates.contains(&Fate::Checking);
        let same = dialog
            .going(&fates)
            .iter()
            .map(|target| target.row)
            .eq(listed.iter().copied());
        if !same {
            dialog.error = Some(group_question::CHANGED.to_owned());
        }
        let mut unsaved = VecDeque::new();
        for (target, _) in (dialog.targets.iter_mut().zip(&fates)).filter(|(_, fate)| fate.may_go())
        {
            let Ok(current) = self.selected_row_target(target.row) else {
                continue;
            };
            unsaved.extend(
                current
                    .consent
                    .iter()
                    .flat_map(|consent| consent.unsaved.iter().map(|(card, _)| *card)),
            );
            if let (Some(shown), Some(now)) = (&target.consent, &current.consent)
                && !shown.covers(now)
            {
                // Shown afresh: the next Confirm consents to it.
                target.consent = current.consent;
                dialog.error = Some(
                    "A selected channel changed while this was open. Review it and confirm again."
                        .to_owned(),
                );
            }
        }
        if dialog.error.is_some() || checking || listed.is_empty() {
            self.sidebar_selection_ui.dialog = Some(dialog);
            return self.focus_sidebar_selection();
        }
        if !unsaved.is_empty() {
            // Each unsaved editor is offered Save first, as deleting its
            // channel alone would; the group goes on once all are resolved.
            // What the question listed as staying has no more say in it: it
            // stays, also if what kept it clears meanwhile.
            dialog.targets.retain(|target| listed.contains(&target.row));
            self.sidebar_selection_ui.resolving = Some((dialog, listed.to_vec()));
            return self.begin_dirty_close(DirtyCloseIntent::SelectedChannels, unsaved);
        }
        dialog.targets.retain(|target| listed.contains(&target.row));
        let (deletions, focus) = self.delete_confirmed_rows(dialog);
        // First, so a deletion that asks something keeps the keyboard.
        Task::batch([focus, deletions])
    }

    /// Deletes every row left in `dialog`, and with that returns where the
    /// keyboard goes from there.
    fn delete_confirmed_rows(&mut self, dialog: Dialog) -> (Task<Message>, Task<Message>) {
        let mut tasks = Vec::new();
        // Channels hand the keyboard on themselves, and a project does once it
        // has gone.
        let worktrees = dialog
            .worktrees()
            .map(|(project, worktree, _)| SelectionRow::Worktree(project, worktree))
            .collect::<Vec<_>>();
        let beside = self.sidebar_row_beside(&worktrees);
        for target in dialog.targets {
            tasks.push(match target.row {
                SelectionRow::Channel(id) => self.delete_channel(id),
                SelectionRow::Worktree(project, id) => self
                    .worktree_deletion_consent(id)
                    .map_or_else(Task::none, |consent| {
                        self.delete_selected_worktree(
                            project,
                            id,
                            consent,
                            worktree_deletion::Cause::Chosen,
                        )
                    }),
                SelectionRow::Card(_) | SelectionRow::Bot(_) => Task::none(),
                SelectionRow::Project(project_id) => {
                    // The group's answer covers each member.
                    self.remove_project(project_id, false)
                }
            });
        }
        self.sidebar_state.clear_row_selection();
        let next = if self.modal_is_open() {
            Task::none()
        } else {
            Self::hand_on_from_sidebar_rows(
                worktrees.into_iter().filter(|row| {
                    matches!(row, SelectionRow::Worktree(_, id) if self.project_ui.is_deleting(*id))
                }),
                beside,
            )
        };
        (Task::batch(tasks), self.focus_after_dialog().chain(next))
    }

    /// The consequences of deleting `going`, in the terms each kind's own
    /// confirmation uses: what else closes, and what stays on disk.
    fn group_cascade(
        &self,
        kind: SelectionRow,
        going: &[&Target],
    ) -> (Option<String>, Option<String>) {
        match kind {
            SelectionRow::Project(_) => {
                let internal = self.internal_channels();
                let channels = going
                    .iter()
                    .filter_map(|target| match target.row {
                        SelectionRow::Project(id) => Some(id),
                        _ => None,
                    })
                    .map(|id| {
                        self.durable
                            .channels
                            .iter()
                            .filter(|channel| {
                                channel.project_id == id && !internal.contains(&channel.id)
                            })
                            .count()
                    })
                    .sum::<usize>();
                (
                    Some(project_ui::removal_note(going.len(), channels)),
                    Some(format!(
                        "Repositories, folders, worktrees, and branches stay {}.",
                        project_ui::files_stay()
                    )),
                )
            }
            SelectionRow::Channel(_) => {
                let total = |count: fn(&channel_ui::Consent) -> usize| {
                    going
                        .iter()
                        .filter_map(|target| target.consent.as_ref())
                        .map(count)
                        .sum::<usize>()
                };
                (
                    Some(channel_ui::closing_note(
                        going.len(),
                        total(channel_ui::Consent::chats),
                        total(channel_ui::Consent::terminals),
                    )),
                    None,
                )
            }
            // Worktrees say theirs from their reviews; panes and bots are never
            // selected.
            SelectionRow::Worktree(..) | SelectionRow::Card(_) | SelectionRow::Bot(_) => {
                (None, None)
            }
        }
    }

    pub(super) fn sidebar_selection_dialog(&self) -> Option<Element<'_, Message>> {
        let dialog = self.sidebar_selection_ui.dialog.as_ref()?;
        let kind = dialog.kind();
        let (verb, done) = match kind {
            SelectionRow::Project(_) => ("removed", "Won't be removed"),
            _ => ("deleted", "Won't be deleted"),
        };
        let fates = self.selection_fates(dialog);
        let checking = fates.contains(&Fate::Checking);
        let going = dialog.going(&fates);
        let rows_going: Vec<_> = going.iter().map(|target| target.row).collect();
        let stays = dialog.targets.len() - going.len();
        let title = match (kind, going.len()) {
            (_, 0) => format!("None of these can be {verb}"),
            (SelectionRow::Project(_), 1) => "Remove 1 project from cagents?".to_owned(),
            (SelectionRow::Project(_), count) => format!("Remove {count} projects from cagents?"),
            (kind, count) => format!("{}?", kind.deletion_label(count)),
        };
        let worktrees: Vec<_> = worktrees_of(&going)
            .map(|(_, worktree, path)| (worktree, path))
            .collect();
        let closing = self.closing_terminals(&worktrees);
        let loses = |worktree: &WorktreeId| {
            self.project_ui.deletion_loses(*worktree) || closing.contains(worktree)
        };
        let losing = worktrees.iter().filter(|(id, _)| loses(id)).count();
        let lines = group_question::lines(
            fates,
            checking,
            |at| matches!(dialog.targets[at].row, SelectionRow::Worktree(_, id) if loses(&id)),
        );
        let members = group_question::list(lines, done, 240.0, move |at, stays| {
            let target = &dialog.targets[at];
            let worktree = match target.row {
                SelectionRow::Worktree(_, worktree) => Some((worktree, target.directory.as_path())),
                _ => None,
            };
            match stays {
                Some(why) => {
                    project_ui::staying_member_view(&target.label, &target.detail, why.to_owned())
                }
                None => self.group_member_view(&target.label, &target.detail, worktree),
            }
        });
        let mut rows: Vec<Element<'_, Message>> = vec![design::title(title).into()];
        if matches!(kind, SelectionRow::Worktree(..)) && !going.is_empty() {
            rows.push(super::notice_detail(worktree_deletion::branches_stay(
                going.len() > 1,
            )));
        }
        // What changed comes before the members, so a short window that
        // scrolls the rest still shows why nothing was deleted.
        if let Some(error) = dialog.error.as_ref().filter(|_| !going.is_empty()) {
            rows.push(super::notice_body(error.as_str()));
        }
        rows.push(members);
        let again = self
            .worktree_deletion_refused(dialog.worktrees().map(|(_, worktree, _)| worktree))
            .then(|| {
                project_ui::check_again_control(Message::SidebarSelection(Action::CheckAgain))
            });
        rows.extend(group_question::staying_note(
            stays,
            going.len(),
            verb,
            again,
        ));
        if going.is_empty() {
            // What a deletion would take says nothing while none can run.
        } else if let SelectionRow::Worktree(..) = kind {
            rows.extend(self.listed_worktree_deletion_rows(&worktrees, losing));
        } else {
            let working = going
                .iter()
                .filter_map(|target| target.consent.as_ref())
                .flat_map(|consent| consent.working_agents(&self.sidebar_state))
                .collect::<Vec<_>>();
            rows.extend(self.stopped_cards(&working).map(super::notice_warning));
            rows.extend(self.terminals_running_row(cards_of(&going), &working));
            rows.extend(
                channel_ui::unsaved_editors_notice(
                    going
                        .iter()
                        .filter_map(|target| target.consent.as_ref())
                        .flat_map(|consent| &consent.unsaved),
                    going.len(),
                )
                .map(super::notice_warning),
            );
            let (cascade, note) = self.group_cascade(kind, &going);
            rows.extend(cascade.map(super::notice_body));
            if matches!(kind, SelectionRow::Project(_)) {
                let closing_repos: Vec<&std::path::Path> = going
                    .iter()
                    .filter_map(|target| match target.row {
                        SelectionRow::Project(id) => self
                            .sidebar_model
                            .project(id)
                            .map(|project| project.repository.as_path()),
                        _ => None,
                    })
                    .collect();
                let kept_elsewhere = self.agents_kept_in_other_projects(&closing_repos);
                rows.extend(self.kept_elsewhere_rows(&kept_elsewhere, None));
            }
            rows.extend(note.map(super::notice_detail));
        }
        let question = dialog.question();
        let sure = !checking && !going.is_empty();
        let actions = dialog_ui::confirmation_actions(
            crate::ui_controls::button::secondary("Cancel")
                .id(close_focus_id())
                .on_press(Message::SidebarSelection(Action::Dismiss)),
            crate::ui_controls::button::destructive(kind.deletion_label(going.len().max(1)))
                .id(focus_id())
                .on_press_maybe(
                    sure.then_some(Message::SidebarSelection(Action::Confirm(rows_going))),
                )
                .focus_stop(checking),
        );
        // A short window scrolls the members and notes; Cancel and the
        // deletion stay in reach.
        Some(dialog_ui::confirmation_surface(
            question,
            widget::column::with_children(rows).spacing(space::M),
            actions,
            500.0,
        ))
    }
}
