//! The pane's checkout actions at the top of its inspector: a terminal in
//! its folder, an editor on it, the file manager at it, and, for a chat,
//! its changes in an editor beside it.
//!
//! Each is an icon in the inspector's bar while the bar has room for it, and
//! an item of the menu beside the toggle once it hasn't. The menu also holds
//! what is wanted now and then: the other editors found, copying the
//! branch, and the folder's details where the bar names the branch.
//!
//! A chat's inspector holds what its agent is doing, not the checkout's
//! lists, so View changes opens them in the editor, where they are reviewed
//! and committed, or, with none to review, the editor's source control,
//! where the branch is pulled, pushed and published. Every other pane's inspector lists its checkout's changes
//! and files itself, so it doesn't repeat them with an action.

use std::borrow::Cow;

use super::*;

/// Where the menu's items are, which take the keyboard as it opens.
const ITEMS: &str = "inspector.menu.items";
const MENU_WIDTH: f32 = 240.0;

/// The ID of the button that opens `card`'s inspector's menu.
pub(super) fn menu_id(card: CardId) -> widget::Id {
    card_control_id(card, "inspector.menu")
}

/// The ID of `kind`'s icon in `card`'s inspector's bar.
pub(super) fn action_id(card: CardId, kind: Kind) -> widget::Id {
    card_control_id(card, &format!("inspector.action.{kind:?}"))
}

/// What the bar and its menu do. Each names its pane rather than a folder,
/// so it acts on where the pane works when it is pressed.
#[derive(Debug, Clone)]
pub enum Action {
    /// A new terminal in the pane's folder, as a checkout's New terminal
    /// does in Projects.
    NewTerminal(CardId),
    /// The pane's folder in the editor `editor` names, as a checkout's Open
    /// in editor does in Projects.
    OpenInEditor {
        card: CardId,
        editor: String,
    },
    /// The pane's folder in the file manager, or a device's own files in a
    /// device window.
    ShowFolder(CardId),
    /// The changes in the worktree the pane's conversation works in, else
    /// in its folder, in the editor beside it, from the first the
    /// conversation made, else the first uncommitted, else the first its
    /// branch made.
    ViewChanges(CardId),
    /// Copies the branch checked out in the pane's folder.
    CopyBranch(CardId),
    /// Shows or hides the pane's project, folder and branch beneath the
    /// inspector's header.
    ToggleDetails(CardId),
    /// Opens the pane's menu, or closes it.
    Menu(CardId),
    CloseMenu,
    /// Closes the menu for Escape, returning the keyboard to its opener.
    DismissMenu(widget::Id),
}

/// The actions on the pane's folder, in the order they show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    NewTerminal,
    OpenInEditor,
    ShowFolder,
    ViewChanges,
}

/// Every action, in order; a pane whose inspector lists its changes itself
/// has all but View changes.
pub(super) const ORDER: [Kind; 4] = [
    Kind::NewTerminal,
    Kind::OpenInEditor,
    Kind::ShowFolder,
    Kind::ViewChanges,
];

const NO_FOLDER: &str = "This pane has no folder.";
const NO_EDITOR: &str = "No supported editor was found on this computer.";
const NO_REMOTE_EDITOR: &str =
    "No editor on this computer that opens files over SSH: VS Code, VSCodium, Cursor or Zed.";
const NOT_LISTED: &str = "This folder isn't in Projects.";
const NOT_GIT: &str = "This folder isn't a Git repository.";

/// One action on the pane's folder.
pub(super) struct Entry {
    pub(super) kind: Kind,
    icon: widget::icon::Handle,
    pub(super) title: String,
    /// What it runs, or why it can't run now.
    pub(super) press: Result<Action, Cow<'static, str>>,
    /// Every editor found, for the editor action, each an item of its own
    /// in the menu.
    editors: Vec<(String, String, widget::icon::Handle)>,
    /// Whether what it asked for is still under way, as View changes waits
    /// for a read.
    pub(super) busy: bool,
}

impl Cagents {
    /// The checkout's actions in `card`'s inspector's bar, as many as `room`
    /// controls hold, then the menu while it holds anything: the actions the
    /// bar has no room for, the other editors found, Copy branch, and,
    /// while `details` is given, whether the pane's project, folder and
    /// branch show beneath the header, where the header itself doesn't
    /// open them.
    pub(super) fn inspector_bar(
        &self,
        card: CardId,
        details: Option<bool>,
        room: usize,
    ) -> Vec<Element<'_, Message>> {
        let modal = self.modal_is_open();
        let entries = self.inspector_toolbar_entries(card, crate::device::is_remote());
        let (shown, menu) = bar_layout(
            &entries,
            room,
            self.pane_place(card).branch.is_some() || details.is_some(),
        );
        let mut bar: Vec<Element<'_, Message>> = Vec::with_capacity(shown + 1);
        for entry in entries.into_iter().take(shown) {
            let button = if entry.busy {
                crate::ui_controls::activity_button(design::activity_color, entry.title)
            } else {
                crate::ui_controls::icon_button(entry.icon, entry.title)
            }
            .id(action_id(card, entry.kind))
            .focus_stop();
            bar.push(
                match entry.press {
                    Ok(action) => {
                        button.on_press_maybe((!modal).then_some(Message::InspectorToolbar(action)))
                    }
                    Err(reason) => button.disabled_reason(reason),
                }
                .into(),
            );
        }
        if menu {
            bar.push(self.inspector_menu(card, details, shown));
        }
        bar
    }

    /// The button beside the toggle that opens `card`'s inspector's menu,
    /// and the menu, which lists what the bar doesn't show of the actions
    /// past its first `shown`.
    fn inspector_menu(
        &self,
        card: CardId,
        details: Option<bool>,
        shown: usize,
    ) -> Element<'_, Message> {
        let modal = self.modal_is_open();
        let open = !modal && self.pane_inspectors.menu() == Some(card);
        let button = crate::ui_controls::icon_button(Icon::More, "More actions")
            .id(menu_id(card))
            .focus_stop()
            .selected(open)
            .on_press_maybe((!modal).then_some(Message::InspectorToolbar(Action::Menu(card))));
        crate::ui_controls::popover(
            button,
            open.then(|| self.inspector_menu_items(card, details, shown)),
            widget::popover::Position::Bottom,
            crate::ui_controls::Close::new(
                Message::InspectorToolbar(Action::CloseMenu),
                menu_id(card),
                |opener| Message::InspectorToolbar(Action::DismissMenu(opener)),
            ),
        )
    }

    /// The menu's items: the actions the bar has no room for, each editor
    /// found by name, then Copy branch and the folder's details. An action
    /// that cannot run now is disabled and says why. The editor whose icon
    /// the bar shows isn't listed again.
    fn inspector_menu_items(
        &self,
        card: CardId,
        details: Option<bool>,
        shown: usize,
    ) -> Element<'_, Message> {
        let item = |icon: widget::icon::Handle,
                    title: String,
                    press: Result<Action, Cow<'static, str>>|
         -> Element<'_, Message> {
            crate::interaction::keyboard_list_row(match press {
                Ok(action) => crate::ui_controls::popover_item(
                    icon,
                    title,
                    "",
                    Message::InspectorToolbar(action),
                ),
                Err(reason) => crate::ui_controls::popover_item_unavailable(icon, title, reason),
            })
        };
        let mut items = Vec::new();
        let entries = self.inspector_toolbar_entries(card, crate::device::is_remote());
        for (index, entry) in entries.into_iter().enumerate() {
            let in_bar = index < shown;
            if entry.kind == Kind::OpenInEditor && entry.press.is_ok() {
                let skip = usize::from(in_bar);
                items.extend(
                    entry
                        .editors
                        .into_iter()
                        .skip(skip)
                        .map(|(editor, name, icon)| {
                            item(
                                icon,
                                format!("Open in {name}"),
                                Ok(Action::OpenInEditor { card, editor }),
                            )
                        }),
                );
            } else if !in_bar {
                items.push(item(entry.icon, entry.title, entry.press));
            }
        }
        if self.pane_place(card).branch.is_some() {
            items.push(item(
                Icon::Branch.handle(),
                "Copy branch".to_owned(),
                Ok(Action::CopyBranch(card)),
            ));
        }
        if let Some(shown) = details {
            items.push(item(
                Icon::Folder.handle(),
                if shown {
                    "Hide folder details"
                } else {
                    "Show folder details"
                }
                .to_owned(),
                Ok(Action::ToggleDetails(card)),
            ));
        }
        widget::container(crate::ui_controls::pointer_moves_focus(
            crate::interaction::keyboard_list(
                widget::column::with_children(items)
                    .spacing(space::XXS)
                    .width(Length::Fill),
                true,
            ),
        ))
        .id(card_control_id(card, ITEMS))
        .width(MENU_WIDTH)
        .into()
    }

    /// The folder `card`'s quick actions act in: the pane's own, or, for a
    /// browser, which names none, the worktree its inspector shows.
    pub(super) fn quick_action_directory(&self, card: CardId) -> Option<&Path> {
        let state = self.card_state(card)?;
        match &state.kind {
            CardKind::Browser(_) => self
                .sidebar_state
                .active_worktree()
                .map(|key| key.canonical_path.as_path()),
            _ => super::worktree_ui::card_directory(state),
        }
    }

    /// What each of `card`'s quick actions is and whether it can run, in
    /// the bar's order. `remote` is whether this is a device window,
    /// whose folders are on the device.
    pub(super) fn inspector_toolbar_entries(&self, card: CardId, remote: bool) -> Vec<Entry> {
        // Each acts with this computer's shell, editor or file manager.
        let elsewhere = self
            .card_elsewhere_device(card)
            .map(super::device_refusals::elsewhere_notice);
        let directory = self.quick_action_directory(card);
        let folder = |action: Action| directory.map(|_| action).ok_or(Cow::Borrowed(NO_FOLDER));
        // Only a chat views its changes elsewhere: every other pane's
        // inspector lists them.
        let views_changes = !self.inspects_checkout(card);
        let changes = views_changes.then(|| self.changes_target(card)).flatten();
        ORDER
            .into_iter()
            .filter(|kind| *kind != Kind::ViewChanges || views_changes)
            .map(|kind| match kind {
                Kind::NewTerminal => Entry {
                    kind,
                    icon: Icon::Terminal.handle(),
                    title: "New terminal here".to_owned(),
                    press: folder(Action::NewTerminal(card)).and_then(|action| {
                        let directory = directory.expect("a folder to start in");
                        match self
                            .workspace_write_hold_reason()
                            .or_else(|| self.deleting_worktree_reason(directory))
                        {
                            Some(reason) => Err(Cow::Borrowed(reason)),
                            None => Ok(action),
                        }
                    }),
                    editors: Vec::new(),
                    busy: false,
                },
                Kind::OpenInEditor => {
                    let editors: Vec<_> = self
                        .sidebar_model
                        .external_editors
                        .iter()
                        .map(|editor| {
                            (
                                editor.id.clone(),
                                editor.name.clone(),
                                crate::external_editor::icon(editor),
                            )
                        })
                        .collect();
                    let first = editors.first();
                    Entry {
                        kind,
                        icon: first
                            .map_or_else(|| Icon::Edit.handle(), |(_, _, icon)| icon.clone()),
                        title: first.map_or_else(
                            || "Open in editor".to_owned(),
                            |(_, name, _)| format!("Open in {name}"),
                        ),
                        press: match first {
                            Some((id, _, _)) => folder(Action::OpenInEditor {
                                card,
                                editor: id.clone(),
                            }),
                            None if remote => Err(Cow::Borrowed(NO_REMOTE_EDITOR)),
                            None => Err(Cow::Borrowed(NO_EDITOR)),
                        },
                        editors,
                        busy: false,
                    }
                }
                Kind::ShowFolder => Entry {
                    kind,
                    icon: Icon::OpenFolder.handle(),
                    title: if remote {
                        "Show in device files"
                    } else {
                        "Show in file manager"
                    }
                    .to_owned(),
                    press: folder(Action::ShowFolder(card)),
                    editors: Vec::new(),
                    busy: false,
                },
                Kind::ViewChanges => Entry {
                    kind,
                    icon: Icon::Diff.handle(),
                    title: match changes.as_ref().and_then(|(_, named)| named.as_deref()) {
                        Some(name) => format!("View changes in {name}"),
                        None => "View changes".to_owned(),
                    },
                    press: changes.as_ref().ok_or(Cow::Borrowed(NO_FOLDER)).and_then(
                        |(directory, _)| {
                            let worktree = self
                                .sidebar_model
                                .worktree_at(directory)
                                .ok_or(Cow::Borrowed(NOT_LISTED))?;
                            if self.folder_scope(&worktree) {
                                Err(Cow::Borrowed(NOT_GIT))
                            } else {
                                Ok(Action::ViewChanges(card))
                            }
                        },
                    ),
                    editors: Vec::new(),
                    busy: self.pull_request_inspector.awaits_review_for(card),
                },
            })
            .map(|mut entry| {
                if let Some(reason) = &elsewhere {
                    entry.press = Err(Cow::Owned(reason.clone()));
                    entry.editors.clear();
                }
                entry
            })
            .collect()
    }

    pub(super) fn handle_inspector_toolbar(&mut self, action: Action) -> Task<Message> {
        match action {
            Action::Menu(card) => {
                if self.pane_inspectors.toggle_menu(card) {
                    crate::ui_controls::enter_popover(card_control_id(card, ITEMS))
                        .map(cosmic::Action::App)
                } else {
                    Task::none()
                }
            }
            Action::CloseMenu => {
                self.pane_inspectors.close_menu();
                Task::none()
            }
            Action::DismissMenu(opener) => {
                if !self.pane_inspectors.close_menu() {
                    return Task::none();
                }
                // Escape closed the menu, not the inspector under it too.
                self.input_focus.escape_answered = true;
                crate::ui_controls::return_focus(opener).map(cosmic::Action::App)
            }
            Action::NewTerminal(card) => match self.quick_action_target(card) {
                // The new pane takes the keyboard. A device window's
                // terminals run on the device, in its folders.
                Some(directory) => {
                    self.pane_inspectors.close_menu();
                    self.add_terminal(directory)
                }
                None => self.leave_inspector_menu(card),
            },
            Action::OpenInEditor { card, editor } => {
                let focus = self.leave_inspector_menu(card);
                let Some(directory) = self.quick_action_target(card) else {
                    return focus;
                };
                Task::batch([
                    focus,
                    self.open_file_in_editor(
                        directory,
                        crate::external_editor::Item::Folder,
                        editor,
                    ),
                ])
            }
            Action::ShowFolder(card) => {
                let focus = self.leave_inspector_menu(card);
                let Some(directory) = self.quick_action_target(card) else {
                    return focus;
                };
                Task::batch([
                    focus,
                    self.handle_pull_request_ui(pull_request_ui::Action::OpenFolder(directory)),
                ])
            }
            Action::ViewChanges(card) => {
                let from_menu = self.pane_inspectors.close_menu();
                let Some((directory, _)) = (!self.refuse_card_elsewhere(card))
                    .then(|| self.changes_target(card))
                    .flatten()
                else {
                    return self.return_to_menu(card, from_menu);
                };
                let open = self.open_worktree_changes(card, directory);
                // The editor that opens beside the pane takes the keyboard;
                // while the changes are read, or with none opened, the
                // menu's button keeps it.
                if self.workspace.focused() == Some(card) {
                    Task::batch([open, self.return_to_menu(card, from_menu)])
                } else {
                    open
                }
            }
            Action::CopyBranch(card) => {
                let focus = self.leave_inspector_menu(card);
                let Some(branch) = self.pane_place(card).branch else {
                    return focus;
                };
                let copy = self.handle_pull_request_ui(pull_request_ui::Action::Copy {
                    notice: format!("Copied branch {branch}"),
                    text: branch,
                });
                Task::batch([focus, copy])
            }
            Action::ToggleDetails(card) => {
                let focus = self.leave_inspector_menu(card);
                Task::batch([
                    focus,
                    self.handle_context_section(context_sections::Action::Toggle(
                        context_sections::Section::Environment,
                    )),
                ])
            }
        }
    }

    /// Closes `card`'s menu for an item pressed in it, giving the keyboard
    /// back to the button that opened it.
    fn leave_inspector_menu(&mut self, card: CardId) -> Task<Message> {
        let from_menu = self.pane_inspectors.close_menu();
        self.return_to_menu(card, from_menu)
    }

    /// Gives the keyboard back to `card`'s menu button when an item of its
    /// menu, now closed, was pressed.
    fn return_to_menu(&self, card: CardId, from_menu: bool) -> Task<Message> {
        if !from_menu {
            return Task::none();
        }
        crate::ui_controls::return_focus(menu_id(card)).map(cosmic::Action::App)
    }

    /// Where `card` works now, which may have changed since the menu was
    /// drawn. `None`, having said why, on another device: a quick action would
    /// use this computer's editor, file manager or shell at that one's path.
    fn quick_action_target(&mut self, card: CardId) -> Option<PathBuf> {
        if self.refuse_card_elsewhere(card) {
            return None;
        }
        self.quick_action_directory(card).map(Path::to_path_buf)
    }
}

/// Whether `entry` is the editor action with more editors than the one its
/// icon opens, which the menu lists by name.
fn holds_other_editors(entry: &Entry) -> bool {
    entry.kind == Kind::OpenInEditor && entry.press.is_ok() && entry.editors.len() > 1
}

/// How many of `entries` the bar shows in `room` controls, and whether it
/// shows the menu too: always while `extras` are for it, else while it holds
/// an action or an editor the bar doesn't. The menu takes the last action's
/// place where there is no room for both.
fn bar_layout(entries: &[Entry], room: usize, extras: bool) -> (usize, bool) {
    let total = entries.len();
    let mut shown = total.min(room);
    let menu = extras || shown < total || entries[..shown].iter().any(holds_other_editors);
    if menu && shown == room {
        shown = room.saturating_sub(1);
    }
    (shown, menu)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(entries: &[Entry]) -> Vec<Kind> {
        entries.iter().map(|entry| entry.kind).collect()
    }

    fn reasons(entries: &[Entry]) -> Vec<Option<String>> {
        entries
            .iter()
            .map(|entry| entry.press.as_ref().err().map(ToString::to_string))
            .collect()
    }

    #[test]
    fn the_bar_shows_the_same_actions_in_every_state_and_says_why_one_cant_run() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();

        // A terminal with a folder and no editor found: the editor alone
        // can't run, and says why.
        let entries = app.inspector_toolbar_entries(card, false);
        assert_eq!(kinds(&entries), ORDER[..3]);
        assert_eq!(reasons(&entries), [None, Some(NO_EDITOR.to_owned()), None]);

        // Once editors are found, the first one opens the folder.
        app.sidebar_model.external_editors = vec![
            sidebar::SidebarEditor {
                id: "code".into(),
                name: "VS Code".into(),
                icon: "code".into(),
            },
            sidebar::SidebarEditor {
                id: "zed".into(),
                name: "Zed".into(),
                icon: "zed".into(),
            },
        ]
        .into();
        let entries = app.inspector_toolbar_entries(card, false);
        assert_eq!(kinds(&entries), ORDER[..3]);
        assert_eq!(reasons(&entries), [None, None, None]);
        assert_eq!(entries[1].title, "Open in VS Code");
        assert!(matches!(
            &entries[1].press,
            Ok(Action::OpenInEditor { editor, .. }) if editor == "code"
        ));

        // In a device window the folder opens in the device's files, and an
        // editor that reaches the device opens it there.
        let entries = app.inspector_toolbar_entries(card, true);
        assert_eq!(kinds(&entries), ORDER[..3]);
        assert_eq!(reasons(&entries), [None, None, None]);
        assert_eq!(entries[1].title, "Open in VS Code");
        assert_eq!(entries[2].title, "Show in device files");
        let editors = std::mem::take(&mut app.sidebar_model.external_editors);
        assert_eq!(
            reasons(&app.inspector_toolbar_entries(card, true)),
            [None, Some(NO_REMOTE_EDITOR.to_owned()), None]
        );
        app.sidebar_model.external_editors = editors;

        // A pane that is gone has no folder: every action stays, disabled.
        let gone = CardId::new();
        let entries = app.inspector_toolbar_entries(gone, false);
        assert_eq!(kinds(&entries), ORDER[..3]);
        assert_eq!(reasons(&entries), vec![Some(NO_FOLDER.to_owned()); 3]);
    }

    /// The menu lists the actions the bar has no room for, every editor the
    /// bar's icon doesn't open by name, and closes for whatever is pressed
    /// in it.
    #[test]
    fn the_menu_holds_the_folders_actions_and_closes_once_used() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        app.sidebar_model = sidebar::test_support::panel_model();
        app.sidebar_state = sidebar::test_support::panel_state(&app.sidebar_model);
        app.sidebar_model.external_editors = [("code", "VS Code"), ("zed", "Zed")]
            .map(|(id, name)| sidebar::SidebarEditor {
                id: id.into(),
                name: name.into(),
                icon: id.into(),
            })
            .to_vec()
            .into();
        let card = app.workspace.focused().unwrap();
        let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
            unreachable!("the test app's pane is a terminal")
        };
        session.launch.working_directory = "/repo/main".into();
        app.workspace.resize_viewport(1400.0);
        app.open_pane_inspector_now(card);
        let listed = |app: &Cagents, shown: usize| {
            let every = [
                "New terminal here",
                "Open in VS Code",
                "Open in Zed",
                "Show in file manager",
                "Copy branch",
                "Show folder details",
            ];
            let names = context_sections::tests::names_in(app.inspector_menu_items(
                card,
                Some(false),
                shown,
            ));
            // Each item is a button, and its label a text inside it.
            let mut listed: Vec<&'static str> = Vec::new();
            for name in names.iter().map(String::as_str) {
                if let Some(&known) = every.iter().find(|known| **known == name)
                    && !listed.contains(&known)
                {
                    listed.push(known);
                }
            }
            listed
        };
        assert_eq!(
            listed(&app, 0),
            [
                "New terminal here",
                "Open in VS Code",
                "Open in Zed",
                "Show in file manager",
                "Copy branch",
                "Show folder details",
            ]
        );
        assert_eq!(
            listed(&app, 3),
            ["Open in Zed", "Copy branch", "Show folder details"],
            "what the bar shows isn't listed again"
        );

        let press = |app: &mut Cagents, action| drop(app.update(Message::InspectorToolbar(action)));
        press(&mut app, Action::Menu(card));
        assert_eq!(app.pane_inspectors.menu(), Some(card));
        press(&mut app, Action::Menu(card));
        assert_eq!(app.pane_inspectors.menu(), None, "its button closes it");

        press(&mut app, Action::Menu(card));
        press(&mut app, Action::CopyBranch(card));
        assert_eq!(app.pane_inspectors.menu(), None);
        let logged = app.notices.recent().next().expect("the copy is confirmed");
        assert_eq!(logged.notice.message, "Copied branch main");

        let environment = context_sections::Section::Environment;
        let before = app.context_sections.is_open(environment);
        press(&mut app, Action::Menu(card));
        press(&mut app, Action::ToggleDetails(card));
        assert_eq!(app.pane_inspectors.menu(), None);
        assert_ne!(app.context_sections.is_open(environment), before);

        // Escape closes the menu alone, and the inspector takes its menu
        // with it.
        press(&mut app, Action::Menu(card));
        press(&mut app, Action::DismissMenu(menu_id(card)));
        assert_eq!(app.pane_inspectors.menu(), None);
        assert!(app.pane_inspectors.is_open(card));
        assert!(app.input_focus.escape_answered);
        press(&mut app, Action::Menu(card));
        drop(app.set_pane_inspector_open(card, false));
        drop(app.set_pane_inspector_open(card, true));
        assert_eq!(app.pane_inspectors.menu(), None);
    }

    /// The arrows step through the menu, over an item that can't run too.
    #[test]
    fn the_arrows_step_through_the_menu() {
        use iced::{
            Event, Rectangle, Size,
            advanced::{
                Layout, Shell, clipboard, layout,
                widget::{Operation, Tree, operation},
            },
            keyboard::{self, key::Named},
            mouse,
        };
        let app = super::super::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        // The first item can run, and the editor, of which none is found,
        // can't.
        let mut menu = app.inspector_menu_items(card, Some(false), 0);
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let mut tree = Tree::new(menu.as_widget());
        let bounds = Rectangle::with_size(Size::new(MENU_WIDTH, 600.0));
        let node = menu.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, bounds.size()),
        );
        let mut step: Option<Box<dyn Operation>> =
            Some(Box::new(operation::focusable::focus_next()));
        while let Some(mut operation) = step.take() {
            menu.as_widget_mut().operate(
                &mut tree,
                Layout::new(&node),
                &renderer,
                operation.as_mut(),
            );
            if let operation::Outcome::Chain(next) = operation.finish() {
                step = Some(next);
            }
        }
        let mut stops = Vec::new();
        for key in [
            None,
            Some(Named::ArrowDown),
            Some(Named::End),
            Some(Named::Home),
        ] {
            if let Some(key) = key {
                menu.as_widget_mut().update(
                    &mut tree,
                    &Event::Keyboard(keyboard::Event::KeyPressed {
                        key: keyboard::Key::Named(key),
                        modified_key: keyboard::Key::Named(key),
                        physical_key: keyboard::key::Physical::Unidentified(
                            keyboard::key::NativeCode::Unidentified,
                        ),
                        location: keyboard::Location::Standard,
                        modifiers: keyboard::Modifiers::empty(),
                        text: None,
                        repeat: false,
                    }),
                    Layout::new(&node),
                    mouse::Cursor::Unavailable,
                    &renderer,
                    &mut clipboard::Null,
                    &mut Shell::new(&mut Vec::new()),
                    &bounds,
                );
            }
            let mut find = operation::focusable::find_focused();
            menu.as_widget_mut().operate(
                &mut tree,
                Layout::new(&node),
                &renderer,
                &mut operation::black_box(&mut find),
            );
            let operation::Outcome::Some(focused) = find.finish() else {
                panic!("{key:?} dropped the keyboard");
            };
            stops.push(focused);
        }
        assert_ne!(stops[0], stops[1], "Down");
        assert_ne!(stops[1], stops[2], "End");
        assert_ne!(stops[0], stops[2], "End");
        assert_eq!(stops[0], stops[3], "Home");
    }

    /// A browser names no folder of its own; its actions act in the
    /// worktree its inspector shows, and only while it shows one.
    #[test]
    fn a_browsers_menu_acts_in_the_worktree_its_inspector_shows() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        let url = Url::parse("https://example.test/").unwrap();
        app.card_state_mut(card).unwrap().kind = CardKind::Browser(crate::model::BrowserSession {
            id: crate::model::BrowserId::new(),
            current_url: url.clone(),
            history: vec![url],
            history_index: 0,
            scroll_x: 0.0,
            scroll_y: 0.0,
            fidelity: crate::model::BrowserRestoreFidelity::HistoryAndScroll,
        });
        app.sidebar_state = sidebar::SidebarState::default();
        assert_eq!(app.quick_action_directory(card), None);
        let entries = app.inspector_toolbar_entries(card, true);
        assert_eq!(reasons(&entries)[0], Some(NO_FOLDER.to_owned()));

        app.sidebar_model = sidebar::test_support::panel_model();
        app.sidebar_state = sidebar::test_support::panel_state(&app.sidebar_model);
        let bound = app
            .sidebar_state
            .active_worktree()
            .unwrap()
            .canonical_path
            .clone();
        assert_eq!(app.quick_action_directory(card), Some(bound.as_path()));
        let entries = app.inspector_toolbar_entries(card, true);
        assert!(matches!(entries[0].press, Ok(Action::NewTerminal(id)) if id == card));
        assert!(matches!(entries[2].press, Ok(Action::ShowFolder(id)) if id == card));
    }

    /// The bar shows the actions while it has room for them, and the menu
    /// beside them only while the menu holds something; short of room, the
    /// menu takes the last action's place.
    #[test]
    fn the_bar_shows_what_fits_and_the_menu_takes_the_rest() {
        let entry = |kind, editors: usize| Entry {
            kind,
            icon: Icon::Terminal.handle(),
            title: String::new(),
            press: Ok(Action::CloseMenu),
            editors: (0..editors)
                .map(|index| (index.to_string(), index.to_string(), Icon::Edit.handle()))
                .collect(),
            busy: false,
        };
        let four = || {
            ORDER
                .map(|kind| entry(kind, 1))
                .into_iter()
                .collect::<Vec<_>>()
        };
        assert_eq!(bar_layout(&four(), 5, false), (4, false), "room for all");
        assert_eq!(
            bar_layout(&four(), 5, true),
            (4, true),
            "the branch to copy"
        );
        assert_eq!(bar_layout(&four(), 4, false), (4, false));
        assert_eq!(bar_layout(&four(), 4, true), (3, true));
        assert_eq!(bar_layout(&four(), 2, false), (1, true));
        assert_eq!(bar_layout(&four(), 1, false), (0, true), "the menu alone");
        let mut editors = four();
        editors[1] = entry(Kind::OpenInEditor, 2);
        assert_eq!(
            bar_layout(&editors, 5, false),
            (4, true),
            "the other editor"
        );
        assert_eq!(bar_layout(&editors, 1, false), (0, true));
    }
}
