//! Confirm one explicit group action, then reuse each row's existing lifecycle.
use super::*;
use crate::{
    interaction::{Ends, ListStep},
    model::WorktreeId,
    sidebar::{SelectionIntent, SelectionRow},
};

#[derive(Debug, Default)]
pub(super) struct State {
    pub(super) dialog: Option<Dialog>,
    /// A confirmed deletion waiting while the unsaved editors it named are
    /// saved or discarded.
    pub(super) resolving: Option<Dialog>,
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

    /// A worktree whose project's folder is missing never reaches a deletion
    /// dialog. The rest of a selection still goes, and only it is counted.
    #[test]
    fn a_worktree_of_an_unreadable_project_is_left_out_of_a_group() {
        let (mut app, _directory) = select_worktrees();
        let healthy = app.sidebar_state.selected_rows(&app.visible_sidebar_rows());
        assert_eq!(healthy.len(), 2);
        let gone = select_a_gone_worktree(&mut app);
        drop(app.begin_sidebar_group_delete());
        let dialog = app.sidebar_selection_ui.dialog.take().unwrap();
        let named = dialog.targets.iter().map(|target| target.row);
        assert_eq!(named.collect::<Vec<_>>(), healthy);
        assert_eq!((dialog.blocked(), dialog.left_out.unreadable), (0, 1));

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
    fn a_main_checkout_is_left_out_of_a_group() {
        let (mut app, _directory) = select_worktrees();
        let linked = app.sidebar_state.selected_rows(&app.visible_sidebar_rows());
        let project = &app.sidebar_model.projects[0];
        let main = SelectionRow::Worktree(project.id, project.worktrees[0].id);
        app.select_sidebar_rows(main, SelectionIntent::Toggle);
        drop(app.begin_sidebar_group_delete());
        let dialog = app.sidebar_selection_ui.dialog.take().unwrap();
        let named = dialog.targets.iter().map(|target| target.row);
        assert_eq!(named.collect::<Vec<_>>(), linked);
        assert_eq!((dialog.blocked(), dialog.left_out.main), (0, 1));

        for row in linked {
            app.select_sidebar_rows(row, SelectionIntent::Toggle);
        }
        drop(app.begin_sidebar_group_delete());
        assert_eq!(app.status.as_ref().unwrap().message, MAIN_CHECKOUT_STAYS);
        assert!(app.sidebar_selection_ui.dialog.is_none());
        assert!(!app.project_ui.modal_open());
    }

    /// A folder that goes missing while the question is open holds the group,
    /// and asking again leaves its worktree out.
    #[test]
    fn a_project_that_goes_under_a_group_question_holds_it() {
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
        app.sidebar_model.projects[1].unreachable = Some("No folder found at /gone".into());
        drop(app.update_sidebar_selection(Action::Confirm));
        let dialog = app.sidebar_selection_ui.dialog.as_ref().unwrap();
        assert_eq!(dialog.blocked(), 1);
        assert!(!app.project_ui.deletion_running());

        drop(app.update_sidebar_selection(Action::Dismiss));
        drop(app.begin_sidebar_group_delete());
        let dialog = app.sidebar_selection_ui.dialog.as_ref().unwrap();
        assert_eq!((dialog.targets.len(), dialog.left_out.unreadable), (2, 1));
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
        let (deletions, focus) = window.app.delete_confirmed_rows(dialog, None);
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
    fn project_keyboard_activation_folds_or_retries_the_current_heading() {
        let (mut app, project, _) = fixture();
        let enter = || {
            Message::Sidebar(SidebarAction::NavigateRow {
                row: SelectionRow::Project(project),
                key: keyboard::key::Named::Enter,
            })
        };
        for kind in [ProjectKind::Folder, ProjectKind::Git] {
            app.sidebar_model.projects[0].kind = kind;
            let expanded = app.sidebar_state.project_expanded(project);
            drop(app.update(enter()));
            assert_eq!(app.sidebar_state.project_expanded(project), !expanded);
        }
        // Unreadable, it still folds the rows it lists.
        app.sidebar_model.projects[0].unreachable = Some("Missing folder".into());
        let expanded = app.sidebar_state.project_expanded(project);
        drop(app.update(enter()));
        assert_eq!(app.sidebar_state.project_expanded(project), !expanded);
        assert!(!app.sidebar_model.projects[0].reloading);
        // With no rows left, it reads the project again.
        let durable = Arc::make_mut(&mut app.durable);
        durable.channels.clear();
        durable.active_channel = None;
        app.refresh_sidebar_channels();
        let expanded = app.sidebar_state.project_expanded(project);
        drop(app.update(enter()));
        assert_eq!(app.sidebar_state.project_expanded(project), expanded);
        assert!(app.sidebar_model.projects[0].reloading);
        drop(app.update(enter()));
        assert_eq!(app.sidebar_state.project_expanded(project), expanded);
    }

    /// Enter on a search that finds only an empty folder goes into the
    /// folder, as a search finding a pane goes to the pane: with nothing
    /// under its heading, there is nothing to fold.
    #[test]
    fn entering_a_search_that_finds_only_a_folder_opens_it() {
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
        let expanded = app.sidebar_state.project_expanded(folder);
        drop(app.update(Message::Sidebar(SidebarAction::OpenFirstSearchResult)));
        assert_eq!(app.sidebar_state.project_expanded(folder), expanded);
        assert_eq!(
            app.sidebar_state
                .active_worktree()
                .map(|key| key.canonical_path.clone()),
            Some("/fieldnotes".into()),
            "the folder's root is where the user now works"
        );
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
        drop(app.update_sidebar_selection(Action::Confirm));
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

    /// Skipping the group question deletes the group at once, except where it
    /// has something to say, and never for files on disk.
    #[test]
    fn a_skipped_group_goes_at_once_unless_blocked_or_worktrees() {
        let skip = settings::Confirmation::DeleteSidebarSelection;
        for blocked in [false, true] {
            let (mut app, project, _) = fixture();
            app.settings.set_asks(skip, false);
            let other = ProjectId::new();
            app.sidebar_model.projects.push(SidebarProject::new(
                other,
                RepositoryId::new(),
                "Other project".into(),
                "/other-project".into(),
                Vec::new(),
                Vec::new(),
            ));
            if blocked {
                app.project_ui
                    .removing
                    .insert("/selection-project".into(), Vec::new());
            }
            for id in [project, other] {
                app.select_sidebar_rows(SelectionRow::Project(id), SelectionIntent::Toggle);
            }
            drop(app.begin_sidebar_group_delete());
            assert_eq!(app.sidebar_selection_ui.dialog.is_some(), blocked);
            assert_eq!(
                app.project_ui
                    .removing
                    .contains_key(Path::new("/other-project")),
                !blocked
            );
            assert_eq!(app.sidebar_selection_focus(), blocked.then(close_focus_id));
        }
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
            app.settings.set_asks(skip, false);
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

    /// A tick counts once the group goes, and not when it was held back.
    #[test]
    fn a_group_tick_is_remembered_only_when_the_group_goes() {
        let kind = settings::Confirmation::DeleteSidebarSelection;
        let (mut app, _, ids) = fixture();
        select(&mut app, &ids[..2]);
        drop(app.begin_sidebar_group_delete());
        drop(app.update(Message::DontAskAgain(kind, true)));
        app.set_workspace_reopening(Some(shared_views::WorkspaceReopening::Unverified));
        drop(app.update_sidebar_selection(Action::Confirm));
        app.set_workspace_reopening(None);
        assert!(app.sidebar_selection_ui.dialog.is_some(), "still asked");
        assert!(app.settings.asks(kind));

        drop(app.update(Message::DontAskAgain(kind, true)));
        drop(app.update_sidebar_selection(Action::Confirm));
        assert!(app.sidebar_selection_ui.dialog.is_none());
        assert!(!app.settings.asks(kind));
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
        drop(app.update_sidebar_selection(Action::Confirm));
        for path in ["/selection-project", "/other-project"] {
            assert!(app.project_ui.removing.contains_key(Path::new(path)));
        }
        assert!(!app.modal_is_open());
    }

    #[test]
    fn changed_target_aborts_the_entire_confirmed_group_before_deletion() {
        let (mut app, _, ids) = fixture();
        select(&mut app, &ids[..2]);
        drop(app.begin_sidebar_group_delete());
        Arc::make_mut(&mut app.durable)
            .channels
            .retain(|channel| channel.id != ids[1]);
        drop(app.update_sidebar_selection(Action::Confirm));
        assert!(!app.channel_ui.deletion_running());
        assert!(
            app.sidebar_selection_ui
                .dialog
                .as_ref()
                .unwrap()
                .error
                .is_some()
        );
        drop(app.update_sidebar_selection(Action::Dismiss));
        assert!(!app.modal_is_open());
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
    fn a_blocked_member_holds_the_whole_group_inside_the_dialog() {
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
        app.project_ui
            .removing
            .insert("/selection-project".into(), Vec::new());
        app.select_sidebar_rows(SelectionRow::Project(project), SelectionIntent::Toggle);
        app.select_sidebar_rows(SelectionRow::Project(other), SelectionIntent::Toggle);
        drop(app.begin_sidebar_group_delete());
        let dialog = app.sidebar_selection_ui.dialog.as_ref().unwrap();
        assert_eq!(dialog.blocked(), 1, "the blocker is shown, not toasted");
        assert!(app.sidebar_selection_dialog().is_some());
        drop(app.update_sidebar_selection(Action::Confirm));
        assert!(
            !app.project_ui
                .removing
                .contains_key(Path::new("/other-project")),
            "no member of a blocked group is removed"
        );
        assert!(app.sidebar_selection_ui.dialog.is_some());

        // The blocker clears in the background; the open dialog notices
        // without being reopened, and one Confirm removes the whole group.
        app.project_ui
            .removing
            .remove(Path::new("/selection-project"));
        drop(app.update_sidebar_selection(Action::Confirm));
        assert!(app.sidebar_selection_ui.dialog.is_none());
        assert!(
            app.project_ui
                .removing
                .contains_key(Path::new("/other-project")),
            "the confirmed group proceeds once nothing blocks it"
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
        assert_eq!(
            app.sidebar_selection_ui.dialog.as_ref().unwrap().blocked(),
            2
        );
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
        // A blocked member still holds the whole group.
        drop(app.update_sidebar_selection(Action::Confirm));
        assert!(app.project_ui.removing.is_empty());
        assert!(app.sidebar_selection_ui.dialog.is_some());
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
        drop(app.update_sidebar_selection(Action::Confirm));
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

        drop(app.update_sidebar_selection(Action::Confirm));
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
            let dialog = app.sidebar_selection_ui.dialog.as_ref().unwrap();
            assert_eq!(
                dialog.blocked(),
                0,
                "unsaved editors are offered, not refused"
            );
            drop(app.update_sidebar_selection(Action::Confirm));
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
    Confirm,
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
    /// Why this member cannot go yet. Any blocker holds the whole group, so
    /// the confirmation never deletes a subset the user did not choose.
    blocker: Option<String>,
    /// For a channel, what deleting it closes, as the dialog reports it.
    /// Confirm deletes it only while this still covers the channel.
    consent: Option<channel_ui::Consent>,
}

#[derive(Debug)]
pub(super) struct Dialog {
    targets: Vec<Target>,
    left_out: LeftOut,
    error: Option<String>,
    /// Ends the checks of its worktrees with the dialog.
    _checks: Vec<iced::task::Handle>,
}

/// The selected worktrees a deletion leaves alone, holding up none of the
/// others.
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
        self.targets.iter().filter_map(|target| match target.row {
            SelectionRow::Worktree(project, worktree) => {
                Some((project, worktree, target.directory.as_path()))
            }
            _ => None,
        })
    }

    fn blocked(&self) -> usize {
        self.targets
            .iter()
            .filter(|target| target.blocker.is_some())
            .count()
    }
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
                let worktree = self
                    .sidebar_model
                    .project(project)
                    .and_then(|project| project.worktrees.iter().find(|worktree| worktree.id == id))
                    .ok_or("The selected worktree is no longer open.")?;
                Ok(Target {
                    row,
                    directory: worktree.path.clone(),
                    label: worktree.label().to_owned(),
                    detail: super::display_path(&worktree.path).into_owned(),
                    blocker: self.group_deletion_blocker(project, id),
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

    /// Where the open group question takes the keyboard: its deletion, or
    /// Cancel while something blocks that, changed under the last answer, or
    /// would lose uncommitted work or close a terminal. Blockers clear in the
    /// background, so they are read afresh, as the dialog reads them.
    pub(super) fn sidebar_selection_focus(&self) -> Option<widget::Id> {
        let dialog = self.sidebar_selection_ui.dialog.as_ref()?;
        let ready = dialog.error.is_none()
            && dialog.targets.iter().all(|target| {
                self.selected_row_target(target.row)
                    .is_ok_and(|current| current.blocker.is_none())
            })
            && self.group_deletion_expected(
                &dialog
                    .worktrees()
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
        // As the row's menu counts them.
        let mut left_out = LeftOut::default();
        let mut refusal = None;
        selected.retain(|row| {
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
        match selected.as_slice() {
            [] => {
                self.status = refusal.map(|reason| TransientNotice::warning(Raised::Asked, reason));
                return Task::none();
            }
            [only] => {
                let ask = self.delete_sidebar_row(*only);
                self.project_ui.leave_out(left_out);
                return ask;
            }
            _ => {}
        }
        let (check, checks) = self.check_worktree_deletions(
            selected.iter().filter_map(|row| match row {
                SelectionRow::Worktree(project, worktree) => Some((*project, *worktree)),
                _ => None,
            }),
            &worktree_deletion::Cause::Chosen,
        );
        match selected
            .into_iter()
            .map(|row| self.selected_row_target(row))
            .collect::<Result<Vec<_>, _>>()
        {
            Ok(targets) => {
                let dialog = Dialog {
                    targets,
                    left_out,
                    error: None,
                    _checks: checks,
                };
                let confirmation = dialog.question().skippable();
                self.sidebar_selection_ui.resolving = None;
                self.sidebar_selection_ui.dialog = Some(dialog);
                if let Some(confirmation) = confirmation {
                    self.dismiss_confirmation(confirmation);
                    // Skipping the question skips none of its checks: what
                    // Confirm refuses still shows the dialog, saying why.
                    if !self.asks(confirmation) {
                        return self.update_sidebar_selection(Action::Confirm);
                    }
                }
                Task::batch([self.focus_sidebar_selection(), check])
            }
            Err(error) => {
                self.status = Some(TransientNotice::warning(Raised::Asked, error));
                Task::none()
            }
        }
    }

    /// The unsaved editors of a confirmed group are saved or discarded: goes
    /// on as Confirm does, which checks every member again.
    pub(super) fn resume_sidebar_group_delete(&mut self) -> Task<Message> {
        self.sidebar_selection_ui.dialog = self.sidebar_selection_ui.resolving.take();
        self.update_sidebar_selection(Action::Confirm)
    }

    pub(super) fn update_sidebar_selection(&mut self, action: Action) -> Task<Message> {
        let Some(mut dialog) = self.sidebar_selection_ui.dialog.take() else {
            return Task::none();
        };
        let confirmation = dialog.question().skippable();
        if matches!(action, Action::Dismiss) {
            if let Some(confirmation) = confirmation {
                self.dismiss_confirmation(confirmation);
            }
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
            let (check, checks) = self.check_worktree_deletions(
                dialog
                    .worktrees()
                    .map(|(project, worktree, _)| (project, worktree)),
                &worktree_deletion::Cause::Chosen,
            );
            dialog._checks = checks;
            self.sidebar_selection_ui.dialog = Some(dialog);
            let focus = iced::widget::operation::focus(close_focus_id());
            return Task::batch([focus.map(cosmic::Action::App), check]);
        }
        // Revalidate every target before starting any operation. A reload may
        // have changed a path, removed a row, or dirtied a worktree while
        // confirmation was open.
        dialog.error = None;
        let mut unsaved = VecDeque::new();
        for target in &mut dialog.targets {
            match self.selected_row_target(target.row) {
                Ok(current) if current.directory == target.directory => {
                    target.blocker = current.blocker;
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
                Ok(_) => {
                    dialog.error = Some(
                        "A selected row changed location. Cancel and select it again.".to_owned(),
                    );
                }
                Err(error) => dialog.error = Some(error),
            }
        }
        if dialog.error.is_some() || dialog.blocked() > 0 || self.deletion_waits(&dialog) {
            self.sidebar_selection_ui.dialog = Some(dialog);
            // A tick is made to the question as it was, not as it is now.
            if let Some(confirmation) = confirmation {
                self.dismiss_confirmation(confirmation);
            }
            return self.focus_sidebar_selection();
        }
        if !unsaved.is_empty() {
            // Each unsaved editor is offered Save first, as deleting its
            // channel alone would; the group goes on once all are resolved.
            self.sidebar_selection_ui.resolving = Some(dialog);
            return self.begin_dirty_close(DirtyCloseIntent::SelectedChannels, unsaved);
        }
        let (deletions, focus) = self.delete_confirmed_rows(dialog, confirmation);
        // First, so a deletion that asks something keeps the keyboard.
        Task::batch([focus, deletions])
    }

    /// Deletes every member of `dialog`, and with that returns where the
    /// keyboard goes from there.
    fn delete_confirmed_rows(
        &mut self,
        dialog: Dialog,
        confirmation: Option<settings::Confirmation>,
    ) -> (Task<Message>, Task<Message>) {
        let mut tasks = Vec::new();
        let mut started = false;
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
            started |= match target.row {
                SelectionRow::Channel(id) => self.channel_deletion_started(id),
                SelectionRow::Project(_) => {
                    self.project_ui.removing.contains_key(&target.directory)
                }
                SelectionRow::Worktree(..) | SelectionRow::Card(_) | SelectionRow::Bot(_) => false,
            };
        }
        // A tick is a choice only once something it covers goes ahead.
        if let Some(confirmation) = confirmation {
            if started {
                tasks.push(self.commit_confirmation(confirmation));
            } else {
                self.dismiss_confirmation(confirmation);
            }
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

    /// Whether a selected worktree's review is still due or refused, so there
    /// is nothing to confirm.
    fn deletion_waits(&self, dialog: &Dialog) -> bool {
        dialog
            .worktrees()
            .any(|(_, worktree, _)| self.worktree_deletion_consent(worktree).is_none())
    }

    /// The consequences of the whole group, in the terms each kind's own
    /// confirmation uses: what else closes, and what stays on disk.
    fn group_cascade(&self, dialog: &Dialog) -> (Option<String>, Option<String>) {
        match dialog.kind() {
            SelectionRow::Project(_) => {
                let internal = self.internal_channels();
                let channels = dialog
                    .targets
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
                    Some(project_ui::removal_note(dialog.targets.len(), channels)),
                    Some(format!(
                        "Repositories, folders, worktrees, and branches stay {}.",
                        project_ui::files_stay()
                    )),
                )
            }
            SelectionRow::Channel(_) => {
                let total = |count: fn(&channel_ui::Consent) -> usize| {
                    dialog
                        .targets
                        .iter()
                        .filter_map(|target| target.consent.as_ref())
                        .map(count)
                        .sum::<usize>()
                };
                (
                    Some(channel_ui::closing_note(
                        dialog.targets.len(),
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
        let count = dialog.targets.len();
        let title = match kind {
            SelectionRow::Project(_) => format!("Remove {count} projects from cagents?"),
            _ => format!("{}?", kind.deletion_label(count)),
        };
        // Blockers clear in the background (a removal finishes, a buffer is
        // saved), so read them live rather than from when the dialog opened.
        // Confirm revalidates again before anything is deleted.
        let blockers = dialog
            .targets
            .iter()
            .map(|target| match self.selected_row_target(target.row) {
                Ok(current) => current.blocker,
                Err(_) => target.blocker.clone(),
            })
            .collect::<Vec<_>>();
        let members = widget::column::with_children(
            dialog
                .targets
                .iter()
                .zip(blockers.iter().cloned())
                .map(|(target, blocker)| {
                    let worktree = match target.row {
                        SelectionRow::Worktree(_, worktree) => {
                            Some((worktree, target.directory.as_path()))
                        }
                        _ => None,
                    };
                    self.group_member_view(&target.label, &target.detail, blocker, worktree)
                })
                .collect::<Vec<_>>(),
        )
        .spacing(space::S);
        let mut rows: Vec<Element<'_, Message>> = vec![design::title(title).into()];
        if let SelectionRow::Worktree(..) = kind {
            rows.push(super::notice_detail(worktree_deletion::branches_stay(
                count > 1,
            )));
        }
        // What stops the deletion comes before the members, so a short window
        // that scrolls the rest still shows why Delete is unavailable.
        let blocked = blockers.iter().filter(|blocker| blocker.is_some()).count();
        if blocked > 0 {
            let verb = match kind {
                SelectionRow::Project(_) => "removed",
                _ => "deleted",
            };
            rows.push(super::notice_body(if blocked == 1 {
                format!("One of these can't be {verb} yet. Cancel, resolve or deselect it, and try again.")
            } else {
                format!(
                    "{blocked} of these can't be {verb} yet. Cancel, resolve or deselect them, and try again."
                )
            }));
        }
        if let Some(error) = &dialog.error {
            rows.push(super::notice_body(error.as_str()));
        }
        rows.push(dialog_ui::scrolled_region(members, 240.0));
        rows.extend(dialog.left_out.notes().map(super::notice_detail));
        let refused =
            self.worktree_deletion_refused(dialog.worktrees().map(|(_, worktree, _)| worktree));
        if refused {
            rows.push(project_ui::check_again_control(Message::SidebarSelection(
                Action::CheckAgain,
            )));
        }
        if let SelectionRow::Worktree(..) = kind {
            // What a deletion would lose says nothing while it cannot run.
            if blocked == 0 {
                let worktrees = dialog
                    .worktrees()
                    .map(|(_, worktree, path)| (worktree, path))
                    .collect::<Vec<_>>();
                rows.extend(self.listed_worktree_deletion_rows(&worktrees, count, count));
            }
        } else {
            let working = dialog
                .targets
                .iter()
                .filter_map(|target| target.consent.as_ref())
                .flat_map(|consent| consent.working_agents(&self.sidebar_state))
                .collect::<Vec<_>>();
            rows.extend(self.stopped_cards(&working).map(super::notice_warning));
            rows.extend(
                channel_ui::unsaved_editors_notice(
                    dialog
                        .targets
                        .iter()
                        .filter_map(|target| target.consent.as_ref())
                        .flat_map(|consent| &consent.unsaved),
                    dialog.targets.len(),
                )
                .map(super::notice_warning),
            );
            let (cascade, note) = self.group_cascade(dialog);
            rows.extend(cascade.map(super::notice_body));
            if matches!(kind, SelectionRow::Project(_)) {
                let closing_repos: Vec<&std::path::Path> = dialog
                    .targets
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
        let checking =
            self.worktree_deletion_checking(dialog.worktrees().map(|(_, worktree, _)| worktree));
        let actions = super::dialog_ui::confirmation_actions_beside(
            question
                .skippable()
                .filter(|kind| self.asks(*kind))
                .map(|confirmation| self.dont_ask_again_control(confirmation, true)),
            crate::ui_controls::button::secondary("Cancel")
                .id(close_focus_id())
                .on_press(Message::SidebarSelection(Action::Dismiss)),
            crate::ui_controls::button::destructive(kind.deletion_label(count))
                .id(focus_id())
                .on_press_maybe(
                    (blocked == 0 && !self.deletion_waits(dialog))
                        .then_some(Message::SidebarSelection(Action::Confirm)),
                )
                .focus_stop(blocked == 0 && checking),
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
