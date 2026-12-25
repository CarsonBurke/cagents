//! The open pull request in the steward queue: its state there, and marking
//! it for an agent to take on. The shell changes the queue and hands the
//! review each newer one.

use super::*;
use crate::{
    candidates::{
        items::ItemRef,
        steward::{Entry, Queue},
    },
    interaction::tooltip,
    steward_ui,
    ui_controls::{Close, popover},
};

impl State {
    /// Takes the steward queue as it is now, for a shell that carries out
    /// [`Effect::Steward`]; `None` hides all there is of it here.
    pub fn set_steward(&mut self, queue: steward_ui::Shared) {
        let read = self.steward.is_some() && queue.is_some();
        let was_there = self.stewarded().is_some();
        self.steward = queue;
        // It was added or taken out since, so why that failed is no longer so.
        if read
            && self.stewarded().is_some() != was_there
            && self.failed_press() == Some(&Pressed::Steward)
        {
            self.notice = None;
        }
    }

    pub fn report_steward_error(&mut self, what: &str, error: &str) {
        self.keep_notice(
            Pressed::Steward,
            format!("{what} {}", design::failure_cause(error)),
        );
    }

    fn queue_item(&self) -> Option<ItemRef> {
        let pull_request = &self.target.as_ref()?.pull_request;
        Some(ItemRef::of_pull_request(
            pull_request.url.to_string(),
            &pull_request.head_ref_name,
        ))
    }

    /// The queue with its entry of this pull request.
    fn stewarded(&self) -> Option<(&Queue, &Entry)> {
        let queue = self.steward.as_deref()?;
        Some((queue, queue.of(&self.queue_item()?)?))
    }

    fn is_merged(&self) -> Option<bool> {
        Some(self.target.as_ref()?.pull_request.state.0 == "MERGED")
    }

    /// Whether there is something to do with it in the queue: while it is
    /// open, or still there.
    pub(super) fn offers_stewarding(&self) -> bool {
        self.steward.is_some()
            && self.target.as_ref().is_some_and(|target| {
                target.pull_request.state.0 == "OPEN" || self.stewarded().is_some()
            })
    }

    /// Opens or closes the menu, which belongs to the pull request shown.
    pub(super) fn show_steward_menu(&mut self, open: bool) {
        self.steward_menu = open.then_some(self.generation);
    }

    pub(super) fn steward_control(&self, modal_open: bool) -> Option<Element<'_, Action>> {
        if !self.offers_stewarding() {
            return None;
        }
        let queue = self.steward.as_deref()?;
        let open = self.steward_menu == Some(self.generation);
        let label = match self.stewarded() {
            Some((queue, entry)) => steward_ui::line(queue, entry, self.is_merged()),
            None => "Steward".to_owned(),
        };
        let id = self.question_ids.steward.clone();
        let anchor = icon_button(Icon::Agent, label)
            .id(id.clone())
            .on_press_maybe((!modal_open).then_some(Action::StewardMenu(!open)));
        let content = (open && !modal_open)
            .then(|| self.queue_item())
            .flatten()
            .map(|item| {
                steward_ui::popover_choices(steward_ui::choices(queue, &item), Action::Steward)
            });
        Some(popover(
            anchor,
            content,
            widget::popover::Position::Bottom,
            Close::new(Action::StewardMenu(false), id, Action::DismissStewardMenu),
        ))
    }

    /// Its state in the queue, under what else is known of it.
    pub(super) fn steward_note(&self) -> Option<Element<'_, Action>> {
        let (queue, entry) = self.stewarded()?;
        let merged = self.is_merged();
        // A note the state needs is said here, where there is room for it.
        let state = steward_ui::state_text(steward_ui::line(queue, entry, merged), entry, merged);
        Some(match &entry.note {
            Some(note) => widget::column::with_children(vec![
                state,
                tooltip(
                    crate::ui_controls::FadeText::caption(note.as_str()).width(Length::Fill),
                    note.as_str(),
                ),
            ])
            .into(),
            None => state,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{super::test_support, *};
    use crate::{
        candidates::steward::{Mode, Request, State as Stage},
        steward_ui::Command,
    };

    fn reviewing() -> State {
        let mut state = test_support::state().0;
        drop(state.update(Action::Open(test_support::target(1))));
        test_support::finish_load(&mut state, test_support::loaded(Vec::new(), Vec::new()));
        drop(state.take_effects());
        state
    }

    #[test]
    fn only_a_shell_with_a_queue_offers_it() {
        let mut state = reviewing();
        assert!(state.steward_control(false).is_none());
        state.set_steward(Some(Arc::default()));
        assert!(state.steward_control(false).is_some());
        assert!(state.steward_note().is_none());
        state.set_steward(None);
        assert!(state.steward_control(false).is_none());
    }

    #[test]
    fn a_choice_closes_the_menu_and_goes_to_the_shell() {
        let mut state = reviewing();
        state.set_steward(Some(Arc::default()));
        drop(state.update(Action::StewardMenu(true)));
        assert_eq!(state.steward_menu, Some(state.generation));
        let mark = Command::Ask(Request::Mark {
            items: vec![state.queue_item().unwrap()],
            mode: Mode::Merge,
        });
        drop(state.update(Action::Steward(mark.clone())));
        assert_eq!(state.steward_menu, None);
        assert_eq!(state.take_effects(), [Effect::Steward(mark)]);
    }

    /// Added elsewhere, or by the change whose answer was lost.
    #[test]
    fn why_it_was_not_added_goes_once_it_is_in_the_queue() {
        let mut state = reviewing();
        state.set_steward(Some(Arc::default()));
        state.report_steward_error("It couldn’t be added.", "No answer.");
        assert!(state.notice.is_some());
        state.set_steward(Some(Arc::default()));
        assert!(state.notice.is_some(), "it still isn't there");
        let item = state.queue_item().unwrap();
        state.set_steward(Some(Arc::new(Queue {
            entries: vec![steward_ui::test_support::entry(item, Stage::Done)],
        })));
        assert_eq!(state.notice, None);
    }

    #[test]
    fn a_closed_one_shows_what_became_of_it_and_is_not_offered_anew() {
        let mut state = reviewing();
        state.set_steward(Some(Arc::default()));
        let target = state.target.as_mut().unwrap();
        Arc::make_mut(&mut target.pull_request).state.0 = "MERGED".into();
        assert!(!state.offers_stewarding());
        let item = state.queue_item().unwrap();
        state.set_steward(Some(Arc::new(Queue {
            entries: vec![steward_ui::test_support::entry(item, Stage::Done)],
        })));
        assert!(state.offers_stewarding());
        assert!(state.steward_note().is_some());
    }
}
