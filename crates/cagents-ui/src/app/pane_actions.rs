//! What a person can do to a pane, wherever they ask: its tab's menu, its row
//! in the sidebar or the command palette. [`Cagents::pane_offer`] alone says
//! whether an action does anything, so that none of them lists one that
//! doesn't.
use super::*;
use crate::{interaction::menu_shortcuts, sidebar::SelectionRow, ui_controls::Icon};
use cosmic::widget::menu;
use workspace_widget::{FocusedPane, GlobalShortcut};

/// What a copy of a chat is called.
pub(super) const NEW_CHAT_LIKE_THIS: &str = "New chat like this one";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PaneAction {
    Rename,
    Duplicate,
    Fork(chat_ui::Target),
    CopyPath,
    ShowInSidebar,
    Switch,
    ReviewChanges(chat_ui::Target),
    MoveBack(crate::model::ProjectId),
    MoveTo(crate::model::ChannelId),
    MoveToAnotherProject,
    MoveToChannel,
    OpenInNewSlot,
    ChooseAnother,
    OpenInChannel,
    RemoveFromWorkspace,
    MarkDone,
    CloseOthers,
    CloseToRight,
    Close,
    EndChat,
}

/// Whether an action does anything to a pane.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Offer {
    /// It doesn't apply, so nothing lists it.
    Absent,
    /// It applies, and this is why it can't be done yet.
    Later(Cow<'static, str>),
    Now,
}

impl Offer {
    const fn when(applies: bool) -> Self {
        if applies { Self::Now } else { Self::Absent }
    }
}

/// Where a pane's menu opens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MenuFrom {
    Tab,
    Sidebar,
}

/// What a menu entry or a palette row does to a pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OnPane {
    pub(super) card: CardId,
    pub(super) action: PaneAction,
    /// The action opens something in the pane, which isn't on screen.
    in_pane: bool,
}

impl OnPane {
    pub(super) const fn new(card: CardId, action: PaneAction) -> Self {
        Self {
            card,
            action,
            in_pane: false,
        }
    }
}

impl menu::Action for OnPane {
    type Message = Message;

    fn message(&self) -> Message {
        use chrome_ui::Action;
        let card = self.card;
        if self.in_pane {
            return Message::ChromeUi(Action::InPane(Self {
                in_pane: false,
                ..*self
            }));
        }
        match self.action {
            PaneAction::Rename => Message::ChromeUi(Action::Rename(card)),
            PaneAction::Duplicate => Message::ChromeUi(Action::Clone(card)),
            PaneAction::CopyPath => Message::ChromeUi(Action::CopyPath(card)),
            PaneAction::ShowInSidebar => Message::ChromeUi(Action::Reveal(card)),
            PaneAction::CloseOthers => Message::ChromeUi(Action::CloseOthers(card)),
            PaneAction::CloseToRight => Message::ChromeUi(Action::CloseToRight(card)),
            PaneAction::Close => Message::CloseCard(card),
            PaneAction::EndChat => Message::EndCard(card),
            PaneAction::Fork(target) => {
                Message::ChatUi(chat_ui::Action::BranchPicker(target, true))
            }
            PaneAction::Switch => Message::ChatUi(chat_ui::Action::Switch(card)),
            PaneAction::ReviewChanges(target) => {
                Message::ChatUi(chat_ui::Action::ChangesPicker(target, true))
            }
            PaneAction::MoveBack(project) => Message::MovePaneBack { card, project },
            PaneAction::MoveTo(channel) => Message::MovePaneToChannel { card, channel },
            PaneAction::MoveToAnotherProject => {
                Message::Palette(palette_ui::Action::MovePaneElsewhere(card))
            }
            PaneAction::MoveToChannel => Message::Palette(palette_ui::Action::MovePane(card)),
            PaneAction::OpenInNewSlot => {
                Message::Sidebar(SidebarAction::OpenInNewSlot(SelectionRow::Card(card)))
            }
            PaneAction::MarkDone => {
                Message::Sidebar(SidebarAction::MarkDone(SelectionRow::Card(card)))
            }
            PaneAction::ChooseAnother => {
                Message::Slots(slots::Action::Pick(slots::Pick::Replace(card)))
            }
            PaneAction::OpenInChannel => Message::Slots(slots::Action::OpenInChannel(card)),
            PaneAction::RemoveFromWorkspace => Message::Slots(slots::Action::Remove(card)),
        }
    }
}

/// An action a pane offers, as a menu or the palette names it.
pub(super) struct Entry {
    pub(super) label: Cow<'static, str>,
    pub(super) icon: Option<Icon>,
    /// Why it can't be done yet.
    pub(super) refusal: Option<Cow<'static, str>>,
    pub(super) does: OnPane,
}

/// The shortcuts a pane's menu names: those that act on the pane, which only
/// the focused one, `focused`, has, and that the pane leaves to the
/// application, as a terminal doesn't leave the keys shells use.
///
/// In the workspace, the close shortcut takes the pane's slot away.
pub(super) fn bindings(
    card: CardId,
    focused: Option<FocusedPane>,
    workspace_slot: bool,
    shortcuts: &crate::settings::KeyboardShortcuts,
) -> HashMap<menu::KeyBind, OnPane> {
    let Some(focused) = focused else {
        return HashMap::new();
    };
    let close = if workspace_slot {
        PaneAction::RemoveFromWorkspace
    } else {
        PaneAction::Close
    };
    let keys = [
        (GlobalShortcut::RenamePane, PaneAction::Rename),
        (GlobalShortcut::ClonePane, PaneAction::Duplicate),
        (GlobalShortcut::CloseFocusedCard, close),
    ]
    .map(|(shortcut, action)| {
        let chords = workspace_widget::shortcut_keys_in(shortcut, shortcuts, focused);
        (chords, action)
    });
    menu_shortcuts(
        keys.iter()
            .map(|(chords, action)| (&**chords, OnPane::new(card, *action))),
    )
}

impl Cagents {
    /// Whether `action` does anything to pane `card` now.
    pub(super) fn pane_offer(&self, card: CardId, action: PaneAction) -> Offer {
        let Some(state) = self
            .card_state(card)
            .filter(|state| state.existence.is_open())
        else {
            return Offer::Absent;
        };
        // An application page, such as Settings, is one per window and
        // belongs to no folder.
        let page = state.kind.is_utility();
        let slot = self.is_workspace_slot(card);
        match action {
            PaneAction::Rename => Offer::Now,
            PaneAction::ShowInSidebar => Offer::when(!page),
            PaneAction::Duplicate => Offer::when(
                !page
                    && !matches!(&state.kind, CardKind::Terminal(session)
                        if terminal_launch::runs_errand(&session.launch)),
            ),
            PaneAction::CopyPath => Offer::when(!page && self.pane_path(card).is_some()),
            PaneAction::Fork(_) => match self.chat_fork(card) {
                Some(Ok(_)) => Offer::Now,
                Some(Err(reason)) => Offer::Later(reason.into()),
                None => Offer::Absent,
            },
            PaneAction::Switch if !self.chat_switch_available(card) => Offer::Absent,
            PaneAction::Switch => self
                .chat_switch_blocker(card)
                .map_or(Offer::Now, Offer::Later),
            PaneAction::ReviewChanges(_) => Offer::when(self.chat_changes_target(card).is_some()),
            // Listed only for the places it can go to now.
            PaneAction::MoveBack(_)
            | PaneAction::MoveTo(_)
            | PaneAction::MoveToAnotherProject
            | PaneAction::MoveToChannel => Offer::Now,
            PaneAction::OpenInNewSlot => Offer::when(!page && self.slots_shown() && !slot),
            PaneAction::ChooseAnother | PaneAction::RemoveFromWorkspace => Offer::when(slot),
            PaneAction::OpenInChannel => Offer::when(slot && self.slot_home_label(card).is_some()),
            PaneAction::MarkDone => Offer::when(self.can_mark_done(card)),
            // In the workspace, the other panes belong to other places:
            // closing them all from here would end sessions this pane has
            // nothing to do with.
            PaneAction::CloseOthers => {
                Offer::when(!slot && self.strip_place(card).is_some_and(|(_, shown)| shown > 1))
            }
            PaneAction::CloseToRight => Offer::when(
                !slot
                    && self
                        .strip_place(card)
                        .is_some_and(|(position, shown)| position + 1 < shown),
            ),
            // The tab of a chat that goes on without one is closed already.
            PaneAction::Close => Offer::when(!self.only_ending_closes(card)),
            PaneAction::EndChat => Offer::when(self.holds_agent(card)),
        }
    }

    /// Whether `action` on `card` does something now.
    pub(super) fn can_do(&self, card: CardId, action: PaneAction) -> bool {
        self.pane_offer(card, action) == Offer::Now
    }

    /// Where `card` is among the panes on screen, and how many there are.
    pub(super) fn strip_place(&self, card: CardId) -> Option<(usize, usize)> {
        let position = self.workspace.shown().position(|shown| shown == card)?;
        Some((position, self.workspace.shown().count()))
    }

    fn pane_action_look(&self, card: CardId, action: PaneAction) -> (&'static str, Option<Icon>) {
        match action {
            PaneAction::Rename => ("Rename", Some(Icon::Rename)),
            PaneAction::Duplicate if self.copies_as_new_chat(card) => {
                (NEW_CHAT_LIKE_THIS, Some(Icon::Chat))
            }
            PaneAction::Duplicate => ("Clone pane", Some(Icon::Copy)),
            PaneAction::Fork(_) => ("Fork chat", Some(Icon::Branch)),
            PaneAction::CopyPath => ("Copy path", Some(Icon::CopyPath)),
            PaneAction::ShowInSidebar => ("Show in sidebar", Some(Icon::Sidebar)),
            PaneAction::Switch => (
                self.chat_switch_label(card),
                Some(if self.is_chat_card(card) {
                    Icon::Terminal
                } else {
                    Icon::Chat
                }),
            ),
            PaneAction::ReviewChanges(_) => ("Review file changes", Some(Icon::Changes)),
            // Named for where they go, with `named`.
            PaneAction::MoveBack(_) => ("Move back", None),
            PaneAction::MoveTo(_) | PaneAction::MoveToChannel => ("Move to channel", None),
            PaneAction::MoveToAnotherProject => ("Move to another project's channel", None),
            PaneAction::OpenInNewSlot => (sidebar::NEW_SLOT_LABEL, Some(Icon::Grid)),
            PaneAction::ChooseAnother => ("Choose another pane", Some(Icon::Repeat)),
            PaneAction::OpenInChannel => (
                self.slot_home_label(card).unwrap_or("Open in its channel"),
                Some(Icon::Open),
            ),
            PaneAction::RemoveFromWorkspace => ("Remove from workspace", Some(Icon::Minus)),
            PaneAction::MarkDone => (sidebar::MARK_DONE_LABEL, Some(Icon::CompletedIssue)),
            PaneAction::CloseOthers => ("Close other panes", Some(Icon::Close)),
            PaneAction::CloseToRight => ("Close panes to the right", Some(Icon::Close)),
            PaneAction::Close => ("Close pane", Some(Icon::Close)),
            PaneAction::EndChat => ("End chat", Some(Icon::Stop)),
        }
    }

    /// Whether a copy of `card` is a new, empty chat with the same agent in
    /// the same folder.
    pub(super) fn copies_as_new_chat(&self, card: CardId) -> bool {
        self.card_state(card)
            .is_some_and(|state| matches!(state.kind, CardKind::Chat(_)))
    }

    /// `action` as pane `card` offers it, or nothing where it doesn't apply.
    pub(super) fn pane_entry(&self, card: CardId, action: PaneAction) -> Option<Entry> {
        let refusal = match self.pane_offer(card, action) {
            Offer::Absent => return None,
            Offer::Later(reason) => Some(reason),
            Offer::Now => None,
        };
        let (label, icon) = self.pane_action_look(card, action);
        let in_pane = matches!(
            action,
            PaneAction::Fork(_) | PaneAction::Switch | PaneAction::ReviewChanges(_)
        ) && self.strip_place(card).is_none();
        Some(Entry {
            label: label.into(),
            icon,
            refusal,
            does: OnPane {
                card,
                action,
                in_pane,
            },
        })
    }

    /// The menu of pane `card`, in groups.
    pub(super) fn pane_menu_entries(&self, card: CardId, from: MenuFrom) -> [Vec<Entry>; 5] {
        let chat = match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) => Some(runtime.target),
            _ => None,
        };
        let listed = |actions: &[Option<PaneAction>]| -> Vec<Entry> {
            actions
                .iter()
                .flatten()
                .filter_map(|action| self.pane_entry(card, *action))
                .collect()
        };
        [
            listed(&[
                Some(PaneAction::Rename),
                Some(PaneAction::Duplicate),
                chat.map(PaneAction::Fork),
            ]),
            listed(&[
                Some(PaneAction::CopyPath),
                (from == MenuFrom::Tab).then_some(PaneAction::ShowInSidebar),
                Some(PaneAction::Switch),
                chat.map(PaneAction::ReviewChanges),
            ]),
            self.pane_move_entries(card),
            listed(&[
                Some(PaneAction::OpenInNewSlot),
                Some(PaneAction::ChooseAnother),
                Some(PaneAction::OpenInChannel),
                Some(PaneAction::RemoveFromWorkspace),
                Some(PaneAction::MarkDone),
            ]),
            // End chat is below the closes, which leave a chat at work running.
            listed(&[
                Some(PaneAction::CloseOthers),
                Some(PaneAction::CloseToRight),
                Some(PaneAction::Close),
                Some(PaneAction::EndChat),
            ]),
        ]
    }

    /// The places pane `card` can move to. The project it is shown in keeps
    /// its channels at hand; other projects' channels are one picker away
    /// rather than lengthening the menu with every project's.
    fn pane_move_entries(&self, card: CardId) -> Vec<Entry> {
        let named = |action, label: Option<String>| {
            let entry = self.pane_entry(card, action)?;
            Some(Entry {
                label: label.map_or(entry.label, Cow::Owned),
                ..entry
            })
        };
        // A pane shown away from the project it works in can always go back,
        // even when that project has no channel left to take it.
        let back = self.pane_move_back_project(card).and_then(|project| {
            let name = &self.sidebar_model.project(project)?.name;
            named(
                PaneAction::MoveBack(project),
                Some(format!("Move back to {name}")),
            )
        });
        let shown_in = self.pane_move_shown_in(card);
        let (here, elsewhere): (Vec<_>, Vec<_>) = self
            .pane_move_labeled_destinations(card, false)
            .into_iter()
            .partition(|(channel, _)| Some(channel.repository.as_path()) == shown_in);
        let mut entries: Vec<_> = back.into_iter().collect();
        if here.len() > 5 {
            entries.extend(named(PaneAction::MoveToChannel, None));
            return entries;
        }
        entries.extend(here.into_iter().filter_map(|(channel, label)| {
            named(
                PaneAction::MoveTo(channel.id),
                Some(format!("Move to {label}")),
            )
        }));
        if !elsewhere.is_empty() {
            entries.extend(named(PaneAction::MoveToAnotherProject, None));
        }
        entries
    }

    /// The menu of pane `card`, built as it opens. Nothing opens beneath a
    /// dialog.
    pub(super) fn pane_menu(&self, card: CardId, from: MenuFrom) -> Vec<menu::Tree<Message>> {
        if self.modal_is_open() {
            return Vec::new();
        }
        let keys = bindings(
            card,
            (self.workspace.focused() == Some(card)).then(|| self.focused_pane()),
            self.is_workspace_slot(card),
            &self.settings.keyboard_shortcuts,
        );
        let mut items = Vec::new();
        let mut refused = Vec::new();
        for group in self.pane_menu_entries(card, from) {
            if !group.is_empty() && !items.is_empty() {
                items.push(menu::Item::Divider);
            }
            for entry in group {
                let icon = entry.icon.map(Icon::handle);
                if let Some(reason) = entry.refusal {
                    refused.push((items.len(), entry.label.clone(), reason, icon.clone()));
                }
                items.push(menu::Item::Button(
                    entry.label.into_owned(),
                    icon,
                    entry.does,
                ));
            }
        }
        let mut trees = menu::items(&keys, items);
        for (index, label, reason, icon) in refused {
            trees[index] = crate::repository_widget::diff_menu::refused_entry(label, reason, icon);
        }
        trees
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::chat_ui::tests::{draft_chat, live_chat, set_forkable, working_chat};
    use crate::app::tests::context_inspector_test_app;

    fn labels(app: &Cagents, card: CardId, from: MenuFrom) -> Vec<String> {
        app.pane_menu_entries(card, from)
            .into_iter()
            .flatten()
            .map(|entry| entry.label.into_owned())
            .collect()
    }

    /// The row's menu is the tab's, without what shows the row itself.
    #[test]
    fn a_loose_pane_offers_at_its_row_what_its_tab_offers() {
        let mut app = context_inspector_test_app(true);
        let terminal = app.workspace.focused().unwrap();
        let chat = draft_chat(&mut app);
        for card in [terminal, chat] {
            let mut tab = labels(&app, card, MenuFrom::Tab);
            assert!(tab.contains(&"Rename".to_owned()), "{tab:?}");
            assert!(tab.contains(&"Close pane".to_owned()), "{tab:?}");
            tab.retain(|label| label != "Show in sidebar");
            assert_eq!(labels(&app, card, MenuFrom::Sidebar), tab);
            assert!(!app.pane_menu(card, MenuFrom::Sidebar).is_empty());
        }
    }

    /// Closing others takes others to close, and a copy of a chat is called
    /// the new chat it is.
    #[test]
    fn a_pane_offers_nothing_that_would_do_nothing() {
        let mut app = context_inspector_test_app(true);
        let first = app.workspace.focused().unwrap();
        for action in [PaneAction::CloseOthers, PaneAction::CloseToRight] {
            assert_eq!(app.pane_offer(first, action), Offer::Absent, "{action:?}");
        }
        let chat = draft_chat(&mut app);
        let order: Vec<_> = app.workspace.shown().collect();
        assert_eq!(order, [first, chat]);
        assert!(app.can_do(first, PaneAction::CloseToRight));
        assert!(app.can_do(first, PaneAction::CloseOthers));
        assert!(app.can_do(chat, PaneAction::CloseOthers));
        assert!(!app.can_do(chat, PaneAction::CloseToRight));

        assert!(labels(&app, first, MenuFrom::Tab).contains(&"Clone pane".to_owned()));
        let of_chat = labels(&app, chat, MenuFrom::Tab);
        assert!(of_chat.contains(&NEW_CHAT_LIKE_THIS.to_owned()));
        assert!(!of_chat.contains(&"Clone pane".to_owned()), "{of_chat:?}");
    }

    /// A chat in the middle of its turn says why it can't be forked, rather
    /// than hiding that it can be.
    #[test]
    fn a_chat_at_work_says_when_it_can_be_forked() {
        let mut app = context_inspector_test_app(false);
        let chat = draft_chat(&mut app);
        let fork = |app: &Cagents| {
            app.pane_menu_entries(chat, MenuFrom::Tab)
                .into_iter()
                .flatten()
                .find(|entry| entry.label == "Fork chat")
                .map(|entry| entry.refusal.is_none())
        };
        set_forkable(&mut app, chat, true);
        assert_eq!(fork(&app), Some(false));
        let trees = app.pane_menu(chat, MenuFrom::Tab);
        assert!(!trees.is_empty());
        set_forkable(&mut app, chat, false);
        assert_eq!(fork(&app), Some(true));
    }

    /// A chat that goes on without a tab has none to close: its row ends it.
    #[test]
    fn a_chat_without_a_tab_offers_to_end_and_not_to_close() {
        let mut app = context_inspector_test_app(false);
        let working = working_chat(&mut app, "working");
        live_chat(&mut app, Some("kept"));
        assert!(app.can_do(working, PaneAction::Close));
        drop(app.update(Message::CloseCard(working)));
        assert!(app.is_put_away(working));
        assert!(!app.can_do(working, PaneAction::Close));
        assert!(app.can_do(working, PaneAction::EndChat));
        assert!(!app.can_do(working, PaneAction::CloseOthers));
        // What opens in the pane goes to it first.
        let switch = app.pane_entry(working, PaneAction::Switch).unwrap();
        assert!(matches!(
            menu::Action::message(&switch.does),
            Message::ChromeUi(chrome_ui::Action::InPane(wanted)) if wanted.card == working
        ));
    }
}
