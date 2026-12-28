//! What a row in the list offers to do with its automation: what the
//! automation's own page does. A row says little of it, so it is read first,
//! and what the person hasn't agreed to before is shown there to be agreed to.

use super::*;
use cosmic::widget::menu::{self, Item};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BotAction {
    Run,
    Enable,
    Pause,
    Edit,
    Duplicate,
    Remove,
}

impl BotAction {
    /// What its control says.
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Run => "Run now",
            Self::Enable => "Enable",
            Self::Pause => "Pause",
            Self::Edit => "Edit",
            Self::Duplicate => "Duplicate",
            Self::Remove => "Remove…",
        }
    }

    pub(super) fn opens_form(self) -> bool {
        matches!(self, Self::Edit | Self::Duplicate)
    }

    /// What the page of `automation` does for this, unless its control there
    /// can't be pressed.
    pub(super) fn on_page(self, automation: &Automation) -> Option<Action> {
        let definition = &automation.definition;
        let blocked = automation.blocked.is_some();
        let active = automation.active_firing.is_some();
        match self {
            Self::Run => (!blocked
                && if definition.when.answers_prompts() {
                    automation.enabled
                } else {
                    definition.can_run_manually() && !active
                })
            .then(|| Action::RunNow(Seen::of(automation))),
            Self::Enable => {
                (!blocked && !automation.enabled).then(|| Action::Enable(Seen::of(automation)))
            }
            Self::Pause => automation.enabled.then_some(Action::Pause(automation.id)),
            Self::Edit => Some(Action::Edit),
            Self::Duplicate => Some(Action::Duplicate),
            Self::Remove => held_reason(blocked, active, None)
                .is_none()
                .then_some(Action::Remove),
        }
    }
}

/// Whether pressing for it away from the automation's page is enough to do it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Agreement {
    /// It starts nothing, or what already runs unattended.
    Given,
    /// The person may have agreed to exactly this before.
    OnRecord,
    /// The person has to see it first.
    Wanted,
}

impl BotAction {
    pub(super) fn agreement(self, automation: &Automation) -> Agreement {
        if !matches!(self, Self::Run | Self::Enable) {
            Agreement::Given
        } else if automation.definition.command.is_some() {
            // Nothing on record says how the command read then.
            Agreement::Wanted
        } else if automation.enabled {
            Agreement::Given
        } else {
            Agreement::OnRecord
        }
    }

    /// Its button on the page, if what it starts is agreed to there.
    pub(super) fn button_id(self) -> Option<widget::Id> {
        match self {
            Self::Run => Some(run_button_id()),
            Self::Enable => Some(enable_button_id()),
            _ => None,
        }
    }
}

/// Whether a person turned `automation` on as it is now, by its newest
/// lifecycle `events`: it has only been paused and turned on since.
pub(super) fn agreed_before(
    automation: &Automation,
    events: &[crate::automations::LifecycleEvent],
) -> bool {
    use crate::automations::{LifecycleActor, LifecycleCause as Cause};
    automation.definition.command.is_none()
        && events.iter().all(|event| event.automation == automation.id)
        && events
            .first()
            .is_some_and(|newest| newest.revision == automation.revision)
        && events
            .iter()
            .find(|event| {
                matches!(
                    event.cause,
                    Cause::Enabled | Cause::Edited | Cause::Moved | Cause::Created
                )
            })
            .is_some_and(|event| {
                event.cause == Cause::Enabled && event.actor == LifecycleActor::UserManagement
            })
}

/// What a press agrees to: the automation as it was drawn beside the button,
/// and the revision of the saved command it runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Seen {
    automation: Uuid,
    revision: u64,
    command: Option<u64>,
}

impl Seen {
    pub fn of(automation: &Automation) -> Self {
        Self {
            automation: automation.id,
            revision: automation.revision,
            command: shown_command(automation),
        }
    }
}

/// What a listed automation's menu offers, as far as the list knows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Offers {
    id: Uuid,
    enabled: bool,
    blocked: bool,
    /// Whether a run can be started by hand, unless it is blocked.
    runs: Runs,
    /// Why it can't be run by hand or removed now.
    held: Option<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Runs {
    ByHand,
    /// One that answers prompts looks for them, once it is on.
    WhileOn,
    /// Only what starts it says what a run is about.
    No,
}

impl Offers {
    pub(super) fn of(row: &Summary) -> Self {
        use crate::automations::LifecycleCause::PrecheckInterrupted;
        let blocked = row.blocked.is_some();
        let interrupted = row.paused_because.is_some()
            && row.paused_because.as_deref() == PrecheckInterrupted.why_paused(None);
        let runs = match &row.event {
            Some(When::PermissionPrompt { .. }) => Runs::WhileOn,
            // One that an event starts may have a schedule beside that.
            Some(When::PullRequestMerged { .. } | When::StewardQueue { .. })
                if row.next.is_none() =>
            {
                Runs::No
            }
            _ => Runs::ByHand,
        };
        Self {
            id: row.id,
            enabled: row.enabled,
            blocked,
            runs,
            held: held_reason(
                blocked,
                row.active_firing.is_some(),
                interrupted.then_some(PrecheckInterrupted),
            ),
        }
    }

    /// Why it can't be turned on.
    pub(super) fn enable_refused(self) -> Option<&'static str> {
        self.held.filter(|_| self.blocked)
    }

    /// Its menu. While `busy`, nothing in it can be chosen.
    pub(super) fn menu(self, busy: bool) -> Vec<menu::Tree<Action>> {
        menu::items(&HashMap::new(), self.items(busy))
    }

    fn items(self, busy: bool) -> Vec<Item<Choice, &'static str>> {
        let item = |action: BotAction, offered: bool| {
            let choice = Choice(self.id, action);
            if offered && !busy {
                Item::Button(action.label(), None, choice)
            } else {
                Item::ButtonDisabled(action.label(), None, choice)
            }
        };
        let mut items = Vec::with_capacity(7);
        match self.runs {
            Runs::ByHand => items.push(item(BotAction::Run, self.held.is_none())),
            Runs::WhileOn => items.push(item(BotAction::Run, self.enabled && !self.blocked)),
            Runs::No => {}
        }
        items.push(if self.enabled {
            item(BotAction::Pause, true)
        } else {
            item(BotAction::Enable, !self.blocked)
        });
        items.extend([
            item(BotAction::Edit, true),
            item(BotAction::Duplicate, true),
            Item::Divider,
            item(BotAction::Remove, self.held.is_none()),
        ]);
        items
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Choice(Uuid, BotAction);

impl menu::Action for Choice {
    type Message = Action;

    fn message(&self) -> Action {
        Action::Bot(self.0, self.1)
    }
}

impl State {
    /// Does `action` with the automation `id` at once where its page is
    /// open, and otherwise opens that and does it once it is read.
    pub(super) fn act_on(&mut self, id: Uuid, action: BotAction) -> Option<Effect> {
        let open = self
            .selected
            .as_ref()
            .filter(|open| open.id == id)
            .filter(|_| self.draft.is_none() && self.run.is_none() && !self.selected_unconfirmed());
        let Some(open) = open else {
            let read = self.apply(Action::Select(id));
            self.do_once_read(id, action);
            return read;
        };
        // What it would start is on that page.
        let asked = action.on_page(open)?;
        self.apply(asked)
    }

    /// Turns the open automation on, or runs it once, as it was `shown`.
    pub(super) fn start(&mut self, shown: Seen, enable: bool) -> Option<Effect> {
        let action = if enable {
            BotAction::Enable
        } else {
            BotAction::Run
        };
        let automation = self
            .selected
            .as_ref()
            .filter(|open| open.id == shown.automation)
            .filter(|open| action.on_page(open).is_some())?;
        // It is about what the person has gone on from.
        self.notice = None;
        if Seen::of(automation) != shown {
            self.set_error(CHANGED_MEANWHILE.into(), true);
            return None;
        }
        if enable {
            let request = Request::SetEnabled {
                id: automation.id,
                revision: shown.revision,
                enabled: true,
                confirmed: true,
                shown_command: shown.command,
            };
            return self.request(Pending::Mutate, request);
        }
        let (id, execution_revision) = (automation.id, automation.execution_revision);
        let request = if automation.definition.when.answers_prompts() {
            Uuid::new_v4()
        } else {
            // One whose reply was lost is asked for again rather than twice.
            let request = self
                .manual_requests
                .get(&id)
                .filter(|(revision, _)| *revision == execution_revision)
                .map_or_else(Uuid::new_v4, |(_, request)| *request);
            self.manual_requests
                .insert(id, (execution_revision, request));
            request
        };
        self.request(
            Pending::Mutate,
            Request::RunNow {
                id,
                execution_revision,
                request,
                confirmed: true,
                shown_command: shown.command,
                external: None,
            },
        )
    }

    /// `button`, which a double click or a held Enter presses once: what it
    /// does relabels it, or puts another where it was.
    pub(super) fn pressed_once<'a>(&self, button: Element<'a, Action>) -> Element<'a, Action> {
        crate::interaction::closes_whole(
            widget::Id::new(format!("automation.page-press.{}", self.sequence)),
            crate::interaction::presses_once(button),
        )
    }

    /// The control the keyboard goes to now, once.
    pub fn take_focus(&mut self) -> Option<widget::Id> {
        self.focus.take()
    }
}

/// Said where a press agreed to something other than what the page shows now.
const CHANGED_MEANWHILE: &str =
    "It changed as you pressed that, so nothing was done. Read what it says now, then try again.";

#[cfg(test)]
mod tests {
    use super::{super::test_support::automation, *};

    /// What `automation`'s menu offers, and whether each can be chosen.
    fn offered(automation: &Automation) -> Vec<(&'static str, bool)> {
        Offers::of(&automation.summary(None))
            .items(false)
            .into_iter()
            .filter_map(|item| match item {
                Item::Button(label, _, choice) => {
                    assert_eq!((choice.0, choice.1.label()), (automation.id, label));
                    Some((label, true))
                }
                Item::ButtonDisabled(label, ..) => Some((label, false)),
                _ => None,
            })
            .collect()
    }

    /// Whatever a row offers, the page does, and what it holds back, the page
    /// does too.
    #[test]
    fn a_rows_menu_offers_what_its_page_does() {
        let actions = [
            BotAction::Run,
            BotAction::Enable,
            BotAction::Pause,
            BotAction::Edit,
            BotAction::Duplicate,
            BotAction::Remove,
        ];
        let prompts = When::PermissionPrompt {
            scope: crate::automations::PromptScope::Everywhere,
        };
        for when in [
            automation().definition.when,
            When::External { label: None },
            prompts,
        ] {
            for (enabled, active, blocked) in [
                (true, false, false),
                (false, false, false),
                (true, true, false),
                (false, true, true),
            ] {
                let mut automation = automation();
                automation.definition.when = when.clone();
                automation.enabled = enabled;
                automation.active_firing = active.then(Uuid::new_v4);
                automation.blocked = blocked.then(|| "Its run may still go on".into());
                let offered = offered(&automation);
                assert_eq!(offered.len(), 5, "{offered:?}");
                for action in actions {
                    let listed = offered.iter().find(|(label, _)| *label == action.label());
                    let page = action.on_page(&automation).is_some();
                    assert_eq!(
                        listed.is_some_and(|(_, on)| *on),
                        page,
                        "{action:?} {offered:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn nothing_in_a_rows_menu_can_be_chosen_while_the_pane_is_busy() {
        let items = Offers::of(&automation().summary(None)).items(true);
        assert!(!items.iter().any(|item| matches!(item, Item::Button(..))));
    }
}
