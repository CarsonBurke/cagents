//! The pane's checkout actions at the top of its inspector: a terminal in
//! its folder, an editor on it, its files, and, for a chat, its changes in
//! an editor beside it.
//!
//! They have a line of their own beneath the inspector's title, which every
//! width an inspector takes has room for. The menu at the line's end holds
//! what is wanted now and then: the other editors found, the file manager,
//! copying the branch, and the folder's details where the title names the
//! branch.
//!
//! A chat's inspector holds what its agent is doing, not the checkout's
//! lists, so View changes opens them in the editor, where they are reviewed
//! and committed, or, with none to review, the editor's source control,
//! where the branch is pulled, pushed and published. Every other pane's
//! inspector lists its checkout's changes and files itself, so it doesn't
//! repeat the changes with an action, and Show files turns to its own list.

use std::borrow::Cow;

use super::*;

const MENU_WIDTH: f32 = 240.0;

/// The most icons a checkout's bar holds: the folder's three, search, an
/// arrow or the file filter, and the menu.
const MOST_ICONS: f32 = 6.0;

/// A menu of an inspector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Menu {
    /// The bar's, about where the pane works.
    Inspector(CardId),
    /// That of the checkout's section, where it has a header of its own
    /// because it isn't what the card's header names.
    Checkout(CardId),
}

impl Menu {
    pub(super) const fn card(self) -> CardId {
        match self {
            Self::Inspector(card) | Self::Checkout(card) => card,
        }
    }

    const fn name(self) -> &'static str {
        match self {
            Self::Inspector(_) => "inspector.menu",
            Self::Checkout(_) => "inspector.checkout-menu",
        }
    }

    /// The ID of the button that opens it.
    pub(super) fn opener(self) -> widget::Id {
        card_control_id(self.card(), self.name())
    }

    /// The ID of its items, which take the keyboard as it opens.
    fn items(self) -> widget::Id {
        card_control_id(self.card(), &format!("{}.items", self.name()))
    }
}

/// `control` under a name of its own in its row, so it keeps the keyboard
/// and its open menu as controls before it come and go.
pub(super) fn keeps_state<'a>(
    card: CardId,
    name: &str,
    control: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    widget::id_container(control, card_control_id(card, &format!("{name}.place"))).into()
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
    /// The pane's folder among the files of its checkout, on this computer
    /// or a device alike: in the pane's own inspector where it lists them,
    /// else in an editor beside the pane. See
    /// [`Cagents::show_folder_files`].
    ShowFiles(CardId),
    /// The pane's folder in this computer's file manager, which reaches no
    /// device's.
    ShowInFileManager(CardId),
    /// The changes in the worktree the pane's conversation works in, else
    /// in its folder, in the editor beside it, from the first the
    /// conversation made, else the first uncommitted, else the first its
    /// branch made.
    ViewChanges(CardId),
    /// Copies the branch checked out in the pane's folder.
    CopyBranch(CardId),
    /// Shows or hides the pane's project, folder and branch beneath the
    /// inspector's header.
    ToggleDetails,
    /// Shows one of the checkout's Git views, whichever `action` picks, in
    /// place of its files or a search of them.
    GitView {
        card: CardId,
        action: sidebar::SidebarAction,
    },
    /// Something the view of the checkout has in the menu, such as Fetch.
    Command {
        card: CardId,
        action: sidebar::SidebarAction,
    },
    /// Opens the menu, or closes it.
    Menu(Menu),
    CloseMenu,
    /// Closes the menu for Escape, returning the keyboard to its opener.
    DismissMenu(widget::Id),
}

/// The actions on the pane's folder, in the order they show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    NewTerminal,
    OpenInEditor,
    ShowFiles,
    ViewChanges,
}

/// Every action, in order; a pane whose inspector lists its changes itself
/// has all but View changes.
pub(super) const ORDER: [Kind; 4] = [
    Kind::NewTerminal,
    Kind::OpenInEditor,
    Kind::ShowFiles,
    Kind::ViewChanges,
];

const NO_FOLDER: &str = "This pane has no folder.";
const NO_EDITOR: &str = "No supported editor was found on this computer.";
const NO_REMOTE_EDITOR: &str =
    "No editor on this computer that opens files over SSH: VS Code, VSCodium, Cursor or Zed.";
const NOT_LISTED: &str = "This folder isn't in Projects.";
const NOT_GIT: &str = "This folder isn't a Git repository.";

/// What the checkout's view adds to the bar where one header serves both.
#[derive(Default)]
pub(super) struct Extras<'a> {
    /// Icons after the folder's own actions. Those that come and go are last.
    pub(super) controls: Vec<Element<'a, Message>>,
    /// Items that lead the menu.
    pub(super) commands: Vec<sidebar::PanelCommand>,
}

/// One action on the pane's folder.
pub(super) struct Entry {
    pub(super) kind: Kind,
    icon: widget::icon::Handle,
    pub(super) title: String,
    /// What it runs, or why it can't run now.
    pub(super) press: Result<Action, Cow<'static, str>>,
    /// How many editors were found, for the editor action. The menu lists
    /// all but the first.
    editors: usize,
    /// Whether what it asked for is still under way, as View changes waits
    /// for a read.
    pub(super) busy: bool,
}

impl Cagents {
    /// The line of the checkout's actions beneath the title of `card`'s
    /// inspector, and at its end the menu while it holds anything: the other
    /// editors found, Copy branch, and, while `details` is given, whether
    /// the pane's project, folder and branch show beneath the header, where
    /// the header itself doesn't open them. `extras` are the shown view's own.
    pub(super) fn inspector_bar<'a>(
        &'a self,
        card: CardId,
        details: Option<bool>,
        extras: Extras<'a>,
    ) -> Element<'a, Message> {
        let modal = self.modal_is_open();
        let mut entries = self.inspector_toolbar_entries(card, crate::device::is_remote());
        let short = self.bar_is_short(card);
        if short {
            entries.retain(|entry| entry.kind != Kind::ShowFiles);
        }
        let menu = details.is_some()
            || short
            || self.file_manager_shows(card, crate::device::is_remote())
            || !extras.commands.is_empty()
            || self.pane_place(card).branch.is_some()
            || entries.iter().any(holds_other_editors);
        let mut bar: Vec<Element<'_, Message>> =
            Vec::with_capacity(entries.len() + extras.controls.len() + 2);
        for entry in entries {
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
        bar.extend(extras.controls);
        if menu {
            bar.push(iced::widget::Space::new().width(Length::Fill).into());
            bar.push(self.inspector_menu(card, details, extras.commands));
        }
        // The title above ends in the same inset, so the menu stands in the
        // toggle's column.
        widget::container(
            widget::row::with_children(bar)
                .spacing(space::XXS)
                .align_y(Alignment::Center)
                .width(Length::Fill),
        )
        .padding(
            Padding::ZERO
                .horizontal(super::pane_inspector::CARD_PADDING)
                .bottom(space::XS),
        )
        .width(Length::Fill)
        .into()
    }

    /// Whether `card`'s bar is too narrow for every icon it may hold, so Show
    /// files is in its menu instead. That goes by the width alone: nothing
    /// moves as an arrow comes and goes.
    fn bar_is_short(&self, card: CardId) -> bool {
        const NEEDED: f32 = MOST_ICONS * (design::PRIMARY_CONTROL_SIZE + space::XXS)
            + 2.0 * (super::pane_inspector::CARD_GAP + super::pane_inspector::CARD_PADDING);
        self.pane_inspector_width(card) < NEEDED
    }

    /// The button at the end of the bar that opens `card`'s inspector's
    /// menu, and the menu.
    fn inspector_menu(
        &self,
        card: CardId,
        details: Option<bool>,
        commands: Vec<sidebar::PanelCommand>,
    ) -> Element<'_, Message> {
        let menu = Menu::Inspector(card);
        keeps_state(
            card,
            menu.name(),
            self.menu_button(
                menu,
                crate::ui_controls::icon_button(Icon::More, "More actions"),
                || self.inspector_menu_items(card, details, commands),
            ),
        )
    }

    /// The button in the header of `card`'s checkout section that opens the
    /// section's menu of `commands`, and the menu.
    pub(super) fn checkout_menu(
        &self,
        card: CardId,
        commands: Vec<sidebar::PanelCommand>,
    ) -> Element<'_, Message> {
        let menu = Menu::Checkout(card);
        keeps_state(
            card,
            menu.name(),
            self.menu_button(
                menu,
                crate::ui_controls::icon_button(Icon::More, "More worktree actions").dense(),
                || menu_list(menu, command_items(card, commands).collect()),
            ),
        )
    }

    /// `button` opening `menu`, whose list `items` draws while it is open.
    fn menu_button<'a>(
        &self,
        menu: Menu,
        button: crate::ui_controls::IconButton<'a, Message>,
        items: impl FnOnce() -> Element<'a, Message>,
    ) -> Element<'a, Message> {
        let modal = self.modal_is_open();
        let open = !modal && self.pane_inspectors.menu() == Some(menu);
        crate::ui_controls::popover(
            button
                .id(menu.opener())
                .focus_stop()
                .selected(open)
                .on_press_maybe((!modal).then_some(Message::InspectorToolbar(Action::Menu(menu)))),
            open.then(items),
            widget::popover::Position::Bottom,
            crate::ui_controls::Close::new(
                Message::InspectorToolbar(Action::CloseMenu),
                menu.opener(),
                |opener| Message::InspectorToolbar(Action::DismissMenu(opener)),
            ),
        )
    }

    /// The menu's items: the shown view's `commands`, each editor found by
    /// name but the one the bar's icon opens, Show files where the bar has no
    /// room for it, the file manager on this computer, then Copy branch and
    /// the folder's details.
    fn inspector_menu_items(
        &self,
        card: CardId,
        details: Option<bool>,
        commands: Vec<sidebar::PanelCommand>,
    ) -> Element<'_, Message> {
        let mut items: Vec<Element<'_, Message>> = command_items(card, commands).collect();
        let entries = self.inspector_toolbar_entries(card, crate::device::is_remote());
        if entries.iter().any(holds_other_editors) {
            items.extend(
                self.sidebar_model
                    .external_editors
                    .iter()
                    .skip(1)
                    .map(|editor| {
                        menu_item(
                            crate::external_editor::icon(editor),
                            format!("Open in {}", editor.name),
                            Action::OpenInEditor {
                                card,
                                editor: editor.id.clone(),
                            },
                        )
                    }),
            );
        }
        if self.bar_is_short(card)
            && let Some(files) = entries
                .into_iter()
                .find(|entry| entry.kind == Kind::ShowFiles)
        {
            items.push(match files.press {
                Ok(action) => menu_item(files.icon, files.title, action),
                Err(reason) => unavailable_item(files.icon, files.title, reason),
            });
        }
        if self.file_manager_shows(card, crate::device::is_remote()) {
            items.push(menu_item(
                CommonAction::ShowInFileManager.icon().handle(),
                CommonAction::ShowInFileManager.label().to_owned(),
                Action::ShowInFileManager(card),
            ));
        }
        if self.pane_place(card).branch.is_some() {
            items.push(menu_item(
                CommonAction::CopyBranch.icon().handle(),
                CommonAction::CopyBranch.label().to_owned(),
                Action::CopyBranch(card),
            ));
        }
        if let Some(shown) = details {
            items.push(menu_item(
                Icon::Folder.handle(),
                if shown {
                    "Hide folder details"
                } else {
                    "Show folder details"
                }
                .to_owned(),
                Action::ToggleDetails,
            ));
        }
        menu_list(Menu::Inspector(card), items)
    }

    /// Whether this computer's file manager can show `card`'s folder: not one
    /// on a device, in a device's window (`remote`) or out of it.
    fn file_manager_shows(&self, card: CardId, remote: bool) -> bool {
        !remote
            && self.card_elsewhere_device(card).is_none()
            && self.quick_action_directory(card).is_some()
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
                    editors: 0,
                    busy: false,
                },
                Kind::OpenInEditor => {
                    let editors = &self.sidebar_model.external_editors;
                    let first = editors.first();
                    Entry {
                        kind,
                        icon: Icon::Edit.handle(),
                        title: first.map_or_else(
                            || "Open in editor".to_owned(),
                            |editor| format!("Open in {}", editor.name),
                        ),
                        press: match first {
                            Some(editor) => folder(Action::OpenInEditor {
                                card,
                                editor: editor.id.clone(),
                            }),
                            None if remote => Err(Cow::Borrowed(NO_REMOTE_EDITOR)),
                            None => Err(Cow::Borrowed(NO_EDITOR)),
                        },
                        editors: editors.len(),
                        busy: false,
                    }
                }
                Kind::ShowFiles => Entry {
                    kind,
                    icon: Icon::OpenFolder.handle(),
                    title: "Show files".to_owned(),
                    press: folder(Action::ShowFiles(card)),
                    editors: 0,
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
                                .worktree_at(directory)
                                .ok_or(Cow::Borrowed(NOT_LISTED))?;
                            if self.folder_scope(&worktree) {
                                Err(Cow::Borrowed(NOT_GIT))
                            } else {
                                Ok(Action::ViewChanges(card))
                            }
                        },
                    ),
                    editors: 0,
                    busy: self.pull_request_inspector.awaits_review_for(card),
                },
            })
            .map(|mut entry| {
                if let Some(reason) = &elsewhere {
                    entry.press = Err(Cow::Owned(reason.clone()));
                    entry.editors = 0;
                }
                entry
            })
            .collect()
    }

    pub(super) fn handle_inspector_toolbar(&mut self, action: Action) -> Task<Message> {
        match action {
            Action::Menu(menu) => {
                if self.pane_inspectors.toggle_menu(menu) {
                    crate::ui_controls::enter_popover(menu.items()).map(cosmic::Action::App)
                } else {
                    Task::none()
                }
            }
            Action::CloseMenu => {
                self.pane_inspectors.close_menu();
                Task::none()
            }
            Action::DismissMenu(opener) => {
                if self.pane_inspectors.close_menu().is_none() {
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
                None => self.leave_inspector_menu(),
            },
            Action::OpenInEditor { card, editor } => {
                let focus = self.leave_inspector_menu();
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
            Action::ShowFiles(card) => {
                let menu = self.pane_inspectors.close_menu();
                let Some(directory) = self.quick_action_target(card) else {
                    return return_to_menu(menu);
                };
                let show = self.show_folder_files(card, &directory);
                // An editor that opens beside the pane takes the keyboard.
                if self.workspace.focused() == Some(card) {
                    Task::batch([show, return_to_menu(menu)])
                } else {
                    show
                }
            }
            Action::ShowInFileManager(card) => {
                let focus = self.leave_inspector_menu();
                match self.quick_action_target(card) {
                    Some(directory) if !crate::device::is_remote() => {
                        Task::batch([focus, self.open_folder(directory)])
                    }
                    _ => focus,
                }
            }
            Action::ViewChanges(card) => {
                let menu = self.pane_inspectors.close_menu();
                let Some((directory, _)) = (!self.refuse_card_elsewhere(card))
                    .then(|| self.changes_target(card))
                    .flatten()
                else {
                    return return_to_menu(menu);
                };
                let open = self.open_worktree_changes(card, directory);
                // The editor that opens beside the pane takes the keyboard;
                // while the changes are read, or with none opened, the
                // menu's button keeps it.
                if self.workspace.focused() == Some(card) {
                    Task::batch([open, return_to_menu(menu)])
                } else {
                    open
                }
            }
            Action::GitView { card, action } => {
                let show = self.handle_context_section(context_sections::Action::ShowIn {
                    card,
                    view: context_sections::WorkspaceView::SourceControl,
                });
                Task::batch([show, self.dispatch(Message::InspectorSidebar(card, action))])
            }
            Action::Command { card, action } => {
                let menu = self.pane_inspectors.close_menu();
                let focus = match &action {
                    // The message to amend is what comes next.
                    sidebar::SidebarAction::AmendChanged { key, amend: true }
                        if !crate::interaction::pointer_pressed_last() =>
                    {
                        let scope = sidebar::PanelScope::Pane(card);
                        iced::widget::operation::focus(sidebar::commit_message_focus_id_for(
                            scope, key,
                        ))
                        .map(cosmic::Action::App)
                    }
                    _ => return_to_menu(menu),
                };
                Task::batch([
                    self.dispatch(Message::InspectorSidebar(card, action)),
                    focus,
                ])
            }
            Action::CopyBranch(card) => {
                let focus = self.leave_inspector_menu();
                let Some(branch) = self.pane_place(card).branch else {
                    return focus;
                };
                let copy = self.handle_pull_request_ui(pull_request_ui::Action::Copy {
                    notice: format!("Copied branch {branch}"),
                    text: branch,
                });
                Task::batch([focus, copy])
            }
            Action::ToggleDetails => {
                let focus = self.leave_inspector_menu();
                Task::batch([
                    focus,
                    self.handle_context_section(context_sections::Action::Toggle(
                        context_sections::Section::Environment,
                    )),
                ])
            }
        }
    }

    /// Closes the open menu for an item pressed in it, giving the keyboard
    /// back to the button that opened it.
    fn leave_inspector_menu(&mut self) -> Task<Message> {
        return_to_menu(self.pane_inspectors.close_menu())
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

/// Gives the keyboard back to the button of `menu`, just closed for an item
/// pressed in it.
fn return_to_menu(menu: Option<Menu>) -> Task<Message> {
    menu.map_or_else(Task::none, |menu| {
        crate::ui_controls::return_focus(menu.opener()).map(cosmic::Action::App)
    })
}

fn menu_item<'a>(
    icon: widget::icon::Handle,
    title: String,
    action: Action,
) -> Element<'a, Message> {
    crate::interaction::keyboard_list_row(crate::ui_controls::popover_item(
        icon,
        title,
        "",
        Message::InspectorToolbar(action),
    ))
}

fn unavailable_item<'a>(
    icon: widget::icon::Handle,
    title: impl Into<Cow<'a, str>>,
    reason: Cow<'static, str>,
) -> Element<'a, Message> {
    crate::interaction::keyboard_list_row(crate::ui_controls::popover_item_unavailable(
        icon, title, reason,
    ))
}

/// What the view of `card`'s checkout has in a menu. A dialog closes the
/// menu, so a command is off here only for a reason of its own.
fn command_items<'a>(
    card: CardId,
    commands: Vec<sidebar::PanelCommand>,
) -> impl Iterator<Item = Element<'a, Message>> {
    commands
        .into_iter()
        .filter_map(move |command| match command.press {
            Ok(action) => action.map(|action| {
                menu_item(
                    command.icon.handle(),
                    command.label.into_owned(),
                    Action::Command { card, action },
                )
            }),
            Err(reason) => Some(unavailable_item(
                command.icon.handle(),
                command.label,
                reason,
            )),
        })
}

/// `items` as the list `menu` opens, which the arrows step through.
fn menu_list(menu: Menu, items: Vec<Element<'_, Message>>) -> Element<'_, Message> {
    widget::container(crate::ui_controls::pointer_moves_focus(
        crate::interaction::keyboard_list(
            widget::column::with_children(items).width(Length::Fill),
            true,
        ),
    ))
    .id(menu.items())
    .width(MENU_WIDTH)
    .into()
}

/// Whether `entry` is the editor action with more editors than the one its
/// icon opens, which the menu lists by name.
fn holds_other_editors(entry: &Entry) -> bool {
    entry.kind == Kind::OpenInEditor && entry.press.is_ok() && entry.editors > 1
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

        // In a device window the folder's files show as they do here, and an
        // editor that reaches the device opens it there.
        let entries = app.inspector_toolbar_entries(card, true);
        assert_eq!(kinds(&entries), ORDER[..3]);
        assert_eq!(reasons(&entries), [None, None, None]);
        assert_eq!(entries[1].title, "Open in VS Code");
        assert_eq!(entries[2].title, "Show files");
        assert!(app.file_manager_shows(card, false));
        assert!(!app.file_manager_shows(card, true));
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

    /// The menu lists what the bar doesn't show, every editor the bar's icon
    /// doesn't open by name, and closes for whatever is pressed in it.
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
        let listed = |app: &Cagents| {
            let every = [
                "New terminal here",
                "Open in VS Code",
                "Open in Zed",
                "Show files",
                "Show in file manager",
                "Copy branch",
                "Show folder details",
            ];
            let names = context_sections::tests::names_in(app.inspector_menu_items(
                card,
                Some(false),
                Vec::new(),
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
            listed(&app),
            [
                "Open in Zed",
                "Show in file manager",
                "Copy branch",
                "Show folder details"
            ],
            "what the bar shows isn't listed again"
        );

        let press = |app: &mut Cagents, action| drop(app.update(Message::InspectorToolbar(action)));
        press(&mut app, Action::Menu(Menu::Inspector(card)));
        assert_eq!(app.pane_inspectors.menu(), Some(Menu::Inspector(card)));
        press(&mut app, Action::Menu(Menu::Inspector(card)));
        assert_eq!(app.pane_inspectors.menu(), None, "its button closes it");

        press(&mut app, Action::Menu(Menu::Inspector(card)));
        press(&mut app, Action::CopyBranch(card));
        assert_eq!(app.pane_inspectors.menu(), None);
        let logged = app.notices.recent().next().expect("the copy is confirmed");
        assert_eq!(logged.notice.message, "Copied branch main");

        let environment = context_sections::Section::Environment;
        let before = app.context_sections.is_open(environment);
        press(&mut app, Action::Menu(Menu::Inspector(card)));
        press(&mut app, Action::ToggleDetails);
        assert_eq!(app.pane_inspectors.menu(), None);
        assert_ne!(app.context_sections.is_open(environment), before);

        // Escape closes the menu alone, and the inspector takes its menu
        // with it.
        press(&mut app, Action::Menu(Menu::Inspector(card)));
        press(
            &mut app,
            Action::DismissMenu(Menu::Inspector(card).opener()),
        );
        assert_eq!(app.pane_inspectors.menu(), None);
        assert!(app.pane_inspectors.is_open(card));
        assert!(app.input_focus.escape_answered);
        press(&mut app, Action::Menu(Menu::Inspector(card)));
        drop(app.set_pane_inspector_open(card, false));
        drop(app.set_pane_inspector_open(card, true));
        assert_eq!(app.pane_inspectors.menu(), None);
    }

    /// The arrows step through the menu.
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
        let mut app = super::super::tests::context_inspector_test_app(true);
        app.sidebar_model.external_editors = ["code", "zed", "cursor"]
            .map(|id| sidebar::SidebarEditor {
                id: id.into(),
                name: id.into(),
                icon: id.into(),
            })
            .to_vec()
            .into();
        let card = app.workspace.focused().unwrap();
        // Two editors, the file manager, then the folder's details.
        let mut menu = app.inspector_menu_items(card, Some(false), Vec::new());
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
        assert!(matches!(entries[2].press, Ok(Action::ShowFiles(id)) if id == card));
    }

    #[test]
    fn editor_toolbar_button_uses_monochrome_symbolic_icon() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        app.sidebar_model.external_editors = vec![sidebar::SidebarEditor {
            id: "code".into(),
            name: "VS Code".into(),
            icon: "visual-studio-code".into(),
        }]
        .into();
        let card = app.workspace.focused().unwrap();
        let entries = app.inspector_toolbar_entries(card, false);
        let editor = entries
            .iter()
            .find(|entry| entry.kind == Kind::OpenInEditor)
            .expect("editor action is present");
        assert!(
            editor.icon.symbolic,
            "toolbar OpenInEditor icon must stay monochrome symbolic"
        );
        assert_eq!(
            format!("{:?}", editor.icon),
            format!("{:?}", Icon::Edit.handle())
        );
    }

    #[test]
    fn narrow_chat_pane_overflows_show_files_into_more_menu() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        let recipe = crate::model::LaunchRecipe {
            program: "/bin/sh".into(),
            arguments: Vec::new(),
            working_directory: PathBuf::from("/repo/main"),
            environment: Default::default(),
            unset_environment: Default::default(),
        };
        app.card_state_mut(card).unwrap().kind = CardKind::Chat(crate::chat::Session {
            id: TerminalId::new(),
            launch: crate::chat::Launch {
                provider: crate::agent::Provider::Omp,
                recipe,
                session_id: None,
                draft_model: None,
            },
            proof: None,
            terminal: None,
            owned_codex_listener: None,
            native_continuity: Default::default(),
        });
        assert!(!app.inspects_checkout(card));
        app.settings.inspector_width = design::INSPECTOR_MIN_WIDTH;
        drop(app.workspace.resize_viewport(1400.0));
        app.open_pane_inspector_now(card);

        assert!(
            app.bar_is_short(card),
            "narrow chat inspector must overflow ShowFiles into More"
        );
        let menu_names =
            context_sections::tests::names_in(app.inspector_menu_items(card, None, Vec::new()));
        assert!(
            menu_names.iter().any(|name| name == "Show files"),
            "{menu_names:?}"
        );
    }
}
