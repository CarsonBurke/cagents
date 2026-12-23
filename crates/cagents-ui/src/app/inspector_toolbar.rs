//! The row at the top of a pane's inspector: quick actions on the pane's
//! checkout, which the inspector's toggle ends.
//!
//! Each action leaves the inspector for the pane's folder: a terminal in it,
//! an editor on it, or the file manager at it. Its changes and files are the
//! inspector's own sections, so the row doesn't repeat their switch. Every
//! action's tooltip says where it acts, the pane's branch and project and
//! its full path, which nothing else beside the pane names together.

use std::borrow::Cow;

use super::*;
use crate::interaction::RichTip;

/// What a toolbar button runs. Each names its pane rather than a folder, so
/// it acts on where the pane works when it is pressed.
#[derive(Debug, Clone)]
pub enum Action {
    /// A new terminal in the pane's folder, as a checkout's New terminal
    /// does in Projects.
    NewTerminal(CardId),
    /// The pane's folder in the editor `editor` names, as a checkout's Open
    /// in editor does in Projects.
    OpenInEditor { card: CardId, editor: String },
    /// The pane's folder in the file manager, or a device's own files in a
    /// device window.
    ShowFolder(CardId),
}

/// The toolbar's actions, in the order they show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    NewTerminal,
    OpenInEditor,
    ShowFolder,
}

impl Kind {
    /// The button's widget ID within its pane, so focus and tests find it.
    const fn control(self) -> &'static str {
        match self {
            Self::NewTerminal => "inspector.new-terminal",
            Self::OpenInEditor => "inspector.open-in-editor",
            Self::ShowFolder => "inspector.show-folder",
        }
    }
}

pub(super) const ORDER: [Kind; 3] = [Kind::NewTerminal, Kind::OpenInEditor, Kind::ShowFolder];

const NO_FOLDER: &str = "This pane has no folder.";
const NO_EDITOR: &str = "No supported editor was found on this computer.";

/// One button as the toolbar draws it.
pub(super) struct Entry {
    pub(super) kind: Kind,
    icon: widget::icon::Handle,
    /// Its tooltip's title and its accessible name.
    pub(super) title: String,
    /// What it runs, or why it can't run now.
    pub(super) press: Result<Action, Cow<'static, str>>,
    /// The other editors a right click offers, for the editor button.
    editors: Vec<(String, String, widget::icon::Handle)>,
}

impl Cagents {
    /// `card`'s quick actions, in their fixed order, as toolbar icon buttons.
    /// The same actions show in every state; one that cannot run now is
    /// disabled, with the reason in its tooltip, so the row never moves.
    pub(super) fn inspector_toolbar_actions(&self, card: CardId) -> Vec<Element<'_, Message>> {
        let place = self.pane_place(card);
        let modal = self.modal_is_open();
        self.inspector_toolbar_entries(card, crate::device::is_remote())
            .into_iter()
            .map(|entry| {
                let mut tip = RichTip::new(entry.title.clone());
                if let Err(reason) = &entry.press {
                    tip = tip.note(reason.clone());
                } else if entry.editors.len() > 1 {
                    tip = tip.note("Right-click for other editors.");
                }
                if !place.path.is_empty() {
                    tip = tip.note(place.label.clone()).note(place.path.clone());
                }
                // Toolbar controls, the size of the toggle that ends the row.
                let button = crate::ui_controls::icon_button(entry.icon, tip)
                    .id(card_control_id(card, entry.kind.control()))
                    .focus_stop()
                    .on_press_maybe(
                        entry
                            .press
                            .ok()
                            .filter(|_| !modal)
                            .map(Message::InspectorToolbar),
                    );
                // A dialog refuses the menu's choice as it does the button's.
                if entry.editors.len() > 1 {
                    let editors = entry.editors;
                    crate::interaction::context_menu_lazy(button, move || {
                        widget::menu::items(
                            &HashMap::new(),
                            editors
                                .iter()
                                .map(|(id, name, icon)| {
                                    widget::menu::Item::Button(
                                        name.clone(),
                                        Some(icon.clone()),
                                        EditorChoice(card, id),
                                    )
                                })
                                .collect(),
                        )
                    })
                } else {
                    button.into()
                }
            })
            .collect()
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
    /// the toolbar's order. `remote` is whether this is a device window,
    /// whose folders are on the device.
    pub(super) fn inspector_toolbar_entries(&self, card: CardId, remote: bool) -> Vec<Entry> {
        // Each acts with this computer's shell, editor or file manager.
        let elsewhere = self
            .card_elsewhere_device(card)
            .map(super::device_refusals::elsewhere_notice);
        let directory = self.quick_action_directory(card);
        let folder = |action: Action| directory.map(|_| action).ok_or(Cow::Borrowed(NO_FOLDER));
        ORDER
            .into_iter()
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
                },
                Kind::OpenInEditor => {
                    // A device window discovers no editors: they run here.
                    let editors: Vec<_> = self
                        .sidebar_model
                        .external_editors
                        .iter()
                        .map(|editor| (editor.id.clone(), editor.name.clone(), editor_icon(editor)))
                        .collect();
                    let first = editors.first().filter(|_| !remote);
                    Entry {
                        kind,
                        icon: first
                            .map_or_else(|| Icon::Edit.handle(), |(_, _, icon)| icon.clone()),
                        title: first.map_or_else(
                            || "Open in editor".to_owned(),
                            |(_, name, _)| format!("Open in {name}"),
                        ),
                        press: if remote {
                            Err(Cow::Borrowed(device_ui::EXTERNAL_EDITORS_ARE_LOCAL))
                        } else {
                            match first {
                                Some((id, _, _)) => folder(Action::OpenInEditor {
                                    card,
                                    editor: id.clone(),
                                }),
                                None => Err(Cow::Borrowed(NO_EDITOR)),
                            }
                        },
                        editors: if remote { Vec::new() } else { editors },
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
        let card = match &action {
            Action::NewTerminal(card)
            | Action::OpenInEditor { card, .. }
            | Action::ShowFolder(card) => *card,
        };
        // Each would act with this computer's editor, file manager or shell
        // at the other device's path.
        if self.refuse_card_elsewhere(card) {
            return Task::none();
        }
        // Where the pane works now, which may have changed since it drew.
        let Some(directory) = self.quick_action_directory(card).map(Path::to_path_buf) else {
            return Task::none();
        };
        match action {
            // A device window's terminals run on the device, in its folders.
            Action::NewTerminal(_) => self.add_terminal(directory),
            Action::OpenInEditor { .. } if crate::device::is_remote() => {
                self.status = Some(TransientNotice::warning(
                    Raised::Asked,
                    device_ui::EXTERNAL_EDITORS_ARE_LOCAL,
                ));
                Task::none()
            }
            Action::OpenInEditor { editor, .. } => {
                self.open_file_in_editor(directory, None, editor)
            }
            Action::ShowFolder(_) => {
                self.handle_pull_request_ui(pull_request_ui::Action::OpenFolder(directory))
            }
        }
    }
}

/// An editor a right click on the editor button offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EditorChoice<'a>(CardId, &'a str);

impl widget::menu::Action for EditorChoice<'_> {
    type Message = Message;

    fn message(&self) -> Message {
        Message::InspectorToolbar(Action::OpenInEditor {
            card: self.0,
            editor: self.1.to_owned(),
        })
    }
}

fn editor_icon(editor: &sidebar::SidebarEditor) -> widget::icon::Handle {
    if Path::new(&editor.icon).is_absolute() {
        widget::icon::from_path(PathBuf::from(&editor.icon))
    } else {
        widget::icon::from_name(editor.icon.as_str()).handle()
    }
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
    fn the_toolbar_shows_the_same_actions_in_every_state_and_says_why_one_cant_run() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();

        // A terminal with a folder and no editor found: the editor alone
        // can't run, and says why.
        let entries = app.inspector_toolbar_entries(card, false);
        assert_eq!(kinds(&entries), ORDER);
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
        assert_eq!(kinds(&entries), ORDER);
        assert_eq!(reasons(&entries), [None, None, None]);
        assert_eq!(entries[1].title, "Open in VS Code");
        assert!(matches!(
            &entries[1].press,
            Ok(Action::OpenInEditor { editor, .. }) if editor == "code"
        ));

        // In a device window, editors run on this computer, so that one says
        // so, and the folder opens in the device's files.
        let entries = app.inspector_toolbar_entries(card, true);
        assert_eq!(kinds(&entries), ORDER);
        assert_eq!(
            reasons(&entries),
            [
                None,
                Some(device_ui::EXTERNAL_EDITORS_ARE_LOCAL.to_owned()),
                None
            ]
        );
        assert_eq!(entries[1].title, "Open in editor");
        assert_eq!(entries[2].title, "Show in device files");

        // A pane that is gone has no folder: every action stays, disabled.
        let gone = CardId::new();
        let entries = app.inspector_toolbar_entries(gone, false);
        assert_eq!(kinds(&entries), ORDER);
        assert_eq!(reasons(&entries), vec![Some(NO_FOLDER.to_owned()); 3]);
    }

    /// A browser names no folder of its own; its actions act in the
    /// worktree its inspector shows, and only while it shows one.
    #[test]
    fn a_browsers_toolbar_acts_in_the_worktree_its_inspector_shows() {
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
}
