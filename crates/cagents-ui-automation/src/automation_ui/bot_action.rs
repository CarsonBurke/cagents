//! What a row in the sidebar offers to do with its automation: what the
//! automation's own page does. A row says little of it, so it is read first,
//! and what the person hasn't agreed to before is shown there to be agreed to.

use super::*;

/// What a page does for a [`BotAction`].
pub(super) trait OnPage {
    fn opens_form(self) -> bool;
    fn on_page(self, automation: &Automation) -> Option<Action>;
    fn agreement(self, automation: &Automation) -> Agreement;
    fn button_id(self) -> Option<widget::Id>;
}

impl OnPage for BotAction {
    fn opens_form(self) -> bool {
        matches!(self, Self::Edit | Self::Duplicate)
    }

    /// What the page of `automation` does for this, unless its control there
    /// can't be pressed.
    fn on_page(self, automation: &Automation) -> Option<Action> {
        let blocked = automation.blocked.is_some();
        let active = automation.active_firing.is_some();
        match self {
            Self::Run => matches!(run_by_hand(automation, None), Some(Ok(())))
                .then(|| Action::RunNow(Seen::of(automation))),
            Self::Enable => {
                (!blocked && !automation.enabled).then(|| Action::Enable(Seen::of(automation)))
            }
            Self::Pause => automation.enabled.then_some(Action::Pause(automation.id)),
            Self::Edit => Some(Action::Edit),
            Self::Duplicate => Some(Action::Duplicate),
            Self::Export => Some(Action::Export(automation.id)),
            Self::Remove => held_reason(blocked, active, None)
                .is_none()
                .then_some(Action::Remove),
        }
    }

    fn agreement(self, automation: &Automation) -> Agreement {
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
    fn button_id(self) -> Option<widget::Id> {
        match self {
            Self::Run => Some(run_button_id()),
            Self::Enable => Some(enable_button_id()),
            _ => None,
        }
    }
}

/// What is done with an automation once it is read, and at which revision the
/// person saw it. What they haven't seen, they haven't agreed to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Asked {
    pub(super) action: BotAction,
    pub(super) seen: Option<u64>,
}

impl Asked {
    pub(super) fn agreement(self, automation: &Automation) -> Agreement {
        let starts = matches!(self.action, BotAction::Run | BotAction::Enable);
        if starts && self.seen != Some(automation.revision) {
            Agreement::Wanted
        } else {
            self.action.agreement(automation)
        }
    }
}

/// Whether `automation` runs when asked to: `None` where only what starts it
/// says what a run is about, else whether it can now, or why not.
pub fn run_by_hand(
    automation: &Automation,
    paused_by: Option<crate::automations::LifecycleCause>,
) -> Option<Result<(), &'static str>> {
    let blocked = automation.blocked.is_some();
    let held = held_reason(
        blocked,
        automation.active_firing.is_some(),
        paused_by.or_else(|| interrupted(automation.paused_because.as_deref())),
    );
    let refused = if automation.definition.answers_when_run() {
        held.filter(|_| blocked)
            .or((!automation.enabled).then_some("Enable it first"))
    } else if automation.definition.can_run_manually() {
        held
    } else {
        return None;
    };
    Some(refused.map_or(Ok(()), Err))
}

/// How many of the newest lifecycle events say whether something was agreed to.
pub const AGREEMENT_EVENTS: usize = PAUSE_CAUSE_EVENTS;

/// Whether pressing Enable is enough to turn `automation` on, where the person
/// `saw` what it runs: it is still that, and it says all of it.
pub fn enables_as_shown(automation: &Automation, saw: u64) -> bool {
    let asked = Asked {
        action: BotAction::Enable,
        seen: Some(saw),
    };
    BotAction::Enable.on_page(automation).is_some()
        && asked.agreement(automation) == Agreement::OnRecord
}

/// Whether `automation` can be turned on where little of it is shown: it is
/// what the person `saw`, and by its newest `events` they agreed to just that
/// before.
pub fn enables_unread(
    automation: &Automation,
    saw: u64,
    events: &[crate::automations::LifecycleEvent],
) -> bool {
    enables_as_shown(automation, saw) && agreed_before(automation, events)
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

impl State {
    /// Does `action` with the automation `id` at once where its page is
    /// open, and otherwise opens that and does it once it is read.
    pub(super) fn act_on(&mut self, id: Uuid, revision: u64, action: BotAction) -> Option<Effect> {
        let open = self
            .selected
            .as_ref()
            .filter(|open| open.id == id)
            .filter(|_| self.draft.is_none() && self.run.is_none() && !self.selected_unconfirmed());
        let Some(open) = open else {
            let read = self.apply(Action::Select(id));
            self.do_once_read(id, action, Some(revision));
            return read;
        };
        let pressed = action.on_page(open)?;
        let starts = matches!(action, BotAction::Run | BotAction::Enable);
        if starts && open.revision != revision {
            // The page may show what the menu was drawn too early to know of.
            self.focus = action.button_id();
            return None;
        }
        self.apply(pressed)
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
        let request = if automation.definition.answers_when_run() {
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
    use cagents_ui_kit::bot::Offers;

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
            BotAction::Export,
            BotAction::Remove,
        ];
        let prompts = When::PermissionPrompt {
            scope: crate::automations::PromptScope::Everywhere,
        };
        let scheduled = automation().definition.when;
        let merges = When::PullRequestMerged {
            scope: crate::automations::PromptScope::Project,
        };
        for (when, extra) in [
            (scheduled.clone(), None),
            (When::External { label: None }, None),
            (prompts.clone(), None),
            (scheduled.clone(), Some(prompts.clone())),
            (prompts.clone(), Some(scheduled)),
            (merges.clone(), Some(prompts.clone())),
            (prompts, Some(merges)),
        ] {
            for (enabled, active, blocked) in [
                (true, false, false),
                (false, false, false),
                (true, true, false),
                (false, true, true),
            ] {
                let mut automation = automation();
                automation.definition.when = when.clone();
                automation.definition.bot.extra_triggers = extra.iter().cloned().collect();
                automation.enabled = enabled;
                automation.active_firing = active.then(Uuid::new_v4);
                automation.blocked = blocked.then(|| "Its run may still go on".into());
                let offered: Vec<_> = Offers::of(&automation.summary(None)).listed().collect();
                assert_eq!(offered.len(), 6, "{offered:?}");
                for action in actions {
                    let listed = offered.iter().find(|(listed, _)| *listed == action);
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
}
