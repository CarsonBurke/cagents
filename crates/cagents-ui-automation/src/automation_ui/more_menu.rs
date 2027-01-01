//! What is done with an automation now and then, named in a menu beside its
//! controls.

use super::*;
use crate::{
    interaction::{keyboard_list, keyboard_list_row},
    steward_ui::MENU_WIDTH,
    ui_controls::{
        Close, Icon, icon_button, pointer_moves_focus, popover, popover_item,
        popover_item_unavailable,
    },
};

/// The open menu's content.
pub(super) fn content_id() -> widget::Id {
    widget::Id::new("automation.more.content")
}

impl State {
    /// The button that opens `selected`'s menu, and the menu while it is open.
    /// `held` is why it can't be removed now.
    pub(super) fn more_control<'a>(
        &'a self,
        selected: &'a Automation,
        held: Option<&'static str>,
        busy: bool,
    ) -> Element<'a, Action> {
        // The question whether to remove it returns the keyboard here.
        let id = remove_opener_id();
        let open = self.menu_open == Some(selected.id) && !busy;
        let anchor = icon_button(Icon::More, "More actions")
            .id(id.clone())
            .selected(open)
            .on_press_maybe((!busy).then_some(Action::Menu(!open)));
        popover(
            anchor,
            open.then(|| {
                let has_chat = self.history.iter().any(|run| run.agent.is_some());
                widget::container(more_choices(
                    selected,
                    (!self.listed_in_projects.contains(&selected.id))
                        .then(|| self.is_pinned(selected)),
                    held,
                    has_chat,
                ))
                .id(content_id())
                .into()
            }),
            widget::popover::Position::Bottom,
            Close::new(Action::Menu(false), id, Action::DismissMenu),
        )
    }

    /// Whether the sidebar lists `selected` among the pinned ones. Its row
    /// follows a change made there before what the page read does.
    pub(super) fn is_pinned(&self, selected: &Automation) -> bool {
        self.rows
            .iter()
            .find(|row| row.id == selected.id && row.revision >= selected.revision)
            .map_or(selected.definition.bot.pinned, |row| row.pinned)
    }
}

/// What the menu of `selected` offers. `pinned` is whether the sidebar lists it
/// among the pinned ones, if it can.
fn more_choices<'a>(
    selected: &Automation,
    pinned: Option<bool>,
    held: Option<&'static str>,
    has_chat: bool,
) -> Element<'a, Action> {
    let mut choices: Vec<Element<'a, Action>> = Vec::with_capacity(7);
    if let Some(allowed) = bot_action::answer_waiting(selected) {
        let icon = Icon::Permission.handle();
        let label = "Answer waiting prompts";
        choices.push(keyboard_list_row(match allowed {
            Ok(()) => popover_item(icon, label, "", Action::RunNow(Seen::of(selected))),
            Err(why) => popover_item_unavailable(icon, label, why),
        }));
    }
    if has_chat {
        choices.push(keyboard_list_row(popover_item(
            Icon::Chat.handle(),
            "Open chat",
            "",
            Action::OpenChat(selected.id),
        )));
    }
    if let Some(pinned) = pinned {
        choices.push(keyboard_list_row(popover_item(
            Icon::Pin.handle(),
            if pinned { "Unpin" } else { "Pin" },
            "",
            Action::Pin {
                id: selected.id,
                pinned: !pinned,
            },
        )));
    }
    choices.push(keyboard_list_row(popover_item(
        Icon::Copy.handle(),
        BotAction::Duplicate.label(),
        "",
        Action::Duplicate,
    )));
    choices.push(keyboard_list_row(popover_item(
        Icon::Export.handle(),
        BotAction::Export.label(),
        "",
        Action::Export(selected.id),
    )));
    if selected.definition.builtin.is_some() && !builtin::unedited(&selected.definition) {
        choices.push(keyboard_list_row(popover_item(
            Icon::Undo.handle(),
            "Restore default",
            "Review it before it replaces your changes",
            Action::RestoreDefault,
        )));
    }
    let (icon, title) = (Icon::Delete.handle(), BotAction::Remove.label());
    choices.push(keyboard_list_row(match held {
        Some(reason) => popover_item_unavailable(icon, title, reason),
        None => popover_item(icon, title, "Its past runs stay in history", Action::Remove),
    }));
    pointer_moves_focus(keyboard_list(
        widget::column::with_children(choices).width(MENU_WIDTH),
        true,
    ))
}
