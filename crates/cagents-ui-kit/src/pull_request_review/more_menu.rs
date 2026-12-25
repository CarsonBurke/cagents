//! What a review's header names in its menu rather than drawing an icon for:
//! what is done now and then with the pull request as a whole.

use super::*;
use crate::{
    steward_ui,
    ui_controls::{Close, pointer_moves_focus, popover, popover_item},
};

impl State {
    pub(super) fn more_menu_open(&self) -> bool {
        self.more_menu == Some(self.generation) && self.target.is_some()
    }

    /// Opens or closes the menu, which belongs to the pull request shown.
    pub(super) fn show_more_menu(&mut self, open: bool) -> ActionTask {
        self.more_menu = open.then_some(self.generation);
        if open {
            crate::ui_controls::enter_popover(self.question_ids.more_content.clone())
        } else {
            ActionTask::none()
        }
    }

    /// Closes the menu after a choice in it that leaves the reader here, with
    /// the keyboard back on what opened it.
    pub(super) fn leave_more_menu(&mut self) -> ActionTask {
        if self.more_menu.take().is_some() {
            crate::ui_controls::return_focus(self.question_ids.more.clone())
        } else {
            ActionTask::none()
        }
    }

    /// The button that opens the menu, which starts with the description's
    /// folds where `with_sections`.
    pub(super) fn more_control(
        &self,
        with_sections: bool,
        modal_open: bool,
        preparing_checkout: bool,
    ) -> Element<'_, Action> {
        let id = self.question_ids.more.clone();
        let open = self.more_menu_open() && !modal_open;
        let anchor = icon_button(Icon::More, "More pull request actions")
            .id(id.clone())
            .selected(open)
            .on_press_maybe(
                (!modal_open && self.target.is_some()).then_some(Action::MoreMenu(!open)),
            );
        popover(
            anchor,
            open.then(|| {
                widget::container(self.more_choices(with_sections, preparing_checkout))
                    .id(self.question_ids.more_content.clone())
                    .into()
            }),
            widget::popover::Position::Bottom,
            Close::new(Action::MoreMenu(false), id, Action::DismissMoreMenu),
        )
    }

    pub(super) fn more_choices(
        &self,
        with_sections: bool,
        preparing_checkout: bool,
    ) -> Element<'_, Action> {
        let mut choices: Vec<Element<'_, Action>> = Vec::with_capacity(4);
        if with_sections && let Some(open) = self.sections_open() {
            let (icon, label) = description::sections_label(open);
            choices.push(
                popover_item(
                    icon.handle(),
                    label,
                    "In this and every description",
                    Action::SetDescriptionsOpen(!open),
                )
                .into(),
            );
        }
        let ready = !preparing_checkout
            && !self.is_reading()
            && !self.existing_checkout.busy()
            && self.context.is_some()
            && self.range.is_some();
        let checkout = self.fenced(Action::Checkout);
        choices.push(
            popover_item(
                Icon::Branch.handle(),
                "Check out pull request",
                // The menu may open before the pull request is read, so the
                // item says why it can't be pressed yet.
                if self.is_reading() {
                    CHECKOUT_WAITS
                } else {
                    "Work on its branch in a worktree"
                },
                checkout.clone(),
            )
            .on_press_maybe(ready.then_some(checkout))
            .into(),
        );
        if let Some(steward) = self.steward_choices() {
            choices.push(design::horizontal_rule());
            choices.extend(steward);
        }
        pointer_moves_focus(widget::column::with_children(choices).width(steward_ui::MENU_WIDTH))
    }
}

#[cfg(test)]
mod tests {
    use super::{super::test_support, super::tests::element_texts, *};

    fn reviewing() -> State {
        let mut state = test_support::state().0.with_descriptions(false);
        drop(state.update(Action::Open(test_support::target(1))));
        test_support::finish_load(&mut state, test_support::loaded(Vec::new(), Vec::new()));
        state.describe_now("Reads it once.\n\n## Testing\n\n```sh\nmise run test\n```");
        state
    }

    #[test]
    fn the_menu_names_what_the_header_has_no_icon_for() {
        let mut state = reviewing();
        let says = |state: &State, sections| element_texts(state.more_choices(sections, false));
        let has = |texts: &[String], label: &str| texts.iter().any(|text| text == label);
        let texts = says(&state, true);
        assert!(has(&texts, "Expand all sections"), "{texts:?}");
        assert!(has(&texts, "Check out pull request"), "{texts:?}");
        assert!(!has(&texts, "Steward"), "there is no queue: {texts:?}");
        assert!(
            !has(&says(&state, false), "Expand all sections"),
            "the description's own toolbar has it"
        );
        state.set_steward(Some(Arc::default()));
        assert!(has(&says(&state, true), "Steward"));
    }

    #[test]
    fn checking_out_says_that_it_waits_while_the_pull_request_is_read() {
        let mut state = reviewing();
        let waits = |state: &State| {
            element_texts(state.more_choices(false, false))
                .iter()
                .any(|text| text == CHECKOUT_WAITS)
        };
        assert!(!waits(&state));
        state.refreshing = true;
        assert!(waits(&state));
    }

    #[test]
    fn a_choice_that_stays_here_closes_the_menu_and_gives_the_keyboard_back() {
        use crate::ui_controls::focuses;
        let mut state = reviewing();
        let more = state.question_ids.more.clone();
        for choice in [Action::SetDescriptionsOpen(true), Action::Checkout] {
            drop(state.update(Action::MoreMenu(true)));
            assert!(state.more_menu_open());
            assert!(focuses(state.update(choice), &more));
            assert!(!state.more_menu_open());
        }
        assert!(
            !focuses(state.update(Action::SetDescriptionsOpen(false)), &more),
            "it wasn't chosen in the menu"
        );

        drop(state.update(Action::MoreMenu(true)));
        assert!(focuses(
            state.update(Action::DismissMoreMenu(more.clone())),
            &more
        ));
        assert!(!state.more_menu_open());
    }

    #[test]
    fn the_menu_closes_with_its_pull_request() {
        let mut state = reviewing();
        drop(state.update(Action::MoreMenu(true)));
        drop(state.update(Action::Open(test_support::target(2))));
        assert!(!state.more_menu_open());
    }
}
