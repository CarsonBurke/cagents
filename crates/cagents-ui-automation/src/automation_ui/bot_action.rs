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
            // The daemon's record doesn't say how the command read then.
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

/// Whether `automation` answers permission prompts of every project, and so may
/// answer those on linked devices.
pub fn answers_every_project(automation: &Automation) -> bool {
    let mut triggers = automation.definition.all_triggers();
    triggers.any(When::answers_every_project)
}

impl Asked {
    /// Whether it starts `automation`, which is off, for devices that may not
    /// be those agreed to.
    pub(super) fn starts_devices(self, automation: &Automation) -> bool {
        matches!(self.action, BotAction::Run | BotAction::Enable)
            && !automation.enabled
            && answers_every_project(automation)
    }

    /// `agreed` is what the automation did as the person last agreed to it here.
    /// Without a `seen` revision, its page was asked for to be read.
    pub(super) fn agreement(self, automation: &Automation, agreed: Option<&str>) -> Agreement {
        let starts = matches!(self.action, BotAction::Run | BotAction::Enable);
        if starts && self.seen.is_some() && does_as_agreed(automation, agreed) {
            Agreement::Given
        } else if starts && self.seen.is_some() && agreed.is_some() && !automation.enabled {
            // It does something else since, which its page says.
            Agreement::OnRecord
        } else if starts && self.seen != Some(automation.revision) {
            Agreement::Wanted
        } else {
            self.action.agreement(automation)
        }
    }
}

/// Whether a run of `automation` makes sense when a person asks for one:
/// `None` where only an event says what a run is about, else whether it can
/// now, or why not.
pub fn run_by_hand(
    automation: &Automation,
    paused_by: Option<crate::automations::LifecycleCause>,
) -> Option<Result<(), &'static str>> {
    automation.definition.starts_without_app_event().then(|| {
        held_reason(
            automation.blocked.is_some(),
            automation.active_firing.is_some(),
            paused_by.or_else(|| interrupted(automation.paused_because.as_deref())),
        )
        .map_or(Ok(()), Err)
    })
}

/// Why a bot's page opened where a press away from it was to start the bot: the
/// person is to read it first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ReadFirst {
    automation: Uuid,
    action: BotAction,
    /// It changed since they last turned it on.
    changed: bool,
}

impl ReadFirst {
    /// Whether it is still so of `shown`.
    pub(super) fn of(self, shown: &Automation) -> bool {
        self.automation == shown.id && (self.action == BotAction::Run || !shown.enabled)
    }

    pub(super) fn says(self) -> &'static str {
        match (self.changed, self.action) {
            (true, BotAction::Run) => {
                "This bot changed since you last turned it on. Read it, then run it."
            }
            (false, BotAction::Run) => "Read what it does, then run it.",
            (true, _) => "This bot changed since you last turned it on. Read it, then turn it on.",
            (false, _) => "Read what it does, then turn it on.",
        }
    }
}

/// Whether `automation`, which doesn't do what the person `agreed` to here,
/// changed since they last turned it on, as far as its newest lifecycle
/// `events` tell.
pub fn changed_since_on(
    automation: &Automation,
    agreed: Option<&str>,
    events: &[crate::automations::LifecycleEvent],
) -> bool {
    use crate::automations::{LifecycleActor, LifecycleCause as Cause};
    let last_on = events.iter().position(|event| {
        event.automation == automation.id
            && event.cause == Cause::Enabled
            && event.actor == LifecycleActor::UserManagement
    });
    last_on.is_some_and(|last_on| {
        agreed.is_some_and(|agreed| agreed != automation.definition.what_it_does())
            || events[..last_on].iter().any(|event| match event.cause {
                Cause::Edited => !event.enabled,
                cause => cause == Cause::Moved,
            })
    })
}

/// Whether `automation`, as it is shown, does what it did as the person last
/// `agreed` to it. A new name or model is no change to that.
fn does_as_agreed(automation: &Automation, agreed: Option<&str>) -> bool {
    agreed.is_some_and(|agreed| agreed == automation.definition.what_it_does())
}

/// Whether `automation` can be turned on wherever the person is, because it
/// does what they last [`agreed`](State::agreed_to) to.
pub fn enables_as_agreed(automation: &Automation, agreed: Option<&str>) -> bool {
    BotAction::Enable.on_page(automation).is_some() && does_as_agreed(automation, agreed)
}

/// Whether `automation`, which the person `saw` at that revision, can be run
/// wherever they are: it is on, so it starts by itself as it is.
pub fn runs_as_agreed(automation: &Automation, saw: u64, agreed: Option<&str>) -> bool {
    let asked = Asked {
        action: BotAction::Run,
        seen: Some(saw),
    };
    automation.enabled
        && BotAction::Run.on_page(automation).is_some()
        && asked.agreement(automation, agreed) == Agreement::Given
}

/// How many of the newest lifecycle events say whether something was agreed to.
pub const AGREEMENT_EVENTS: usize = PAUSE_CAUSE_EVENTS;

/// Whether `automation` can be turned on where little of it is shown: it is
/// what the person `saw`, and by its newest `events` they agreed to just that
/// before.
pub fn enables_unread(
    automation: &Automation,
    saw: u64,
    events: &[crate::automations::LifecycleEvent],
) -> bool {
    let asked = Asked {
        action: BotAction::Enable,
        seen: Some(saw),
    };
    BotAction::Enable.on_page(automation).is_some()
        && asked.agreement(automation, None) == Agreement::OnRecord
        && agreed_before(automation, events)
}

/// Whether pressing for it away from the automation's page is enough to do it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Agreement {
    /// It starts nothing, or what already runs unattended.
    Given,
    /// The daemon's record says whether the person agreed to exactly this
    /// before, where nothing is remembered here, or since when it changed.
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
    /// Whether the reply to `pending` is what the person made of the automation
    /// here, or turned on. One whose saved command changed since they read it
    /// says something they haven't seen.
    pub(super) fn agrees_by(&self, pending: &Pending, reply: &Automation) -> bool {
        let shown = match pending {
            Pending::Save => self
                .draft
                .as_ref()
                .and_then(|draft| draft.agreed_command.clone().ok()),
            Pending::Mutate
            | Pending::EditTriggers { .. }
            | Pending::Turn { on: true }
            | Pending::SaveFolder(_)
            | Pending::ResumeFolder(_) => self
                .selected
                .as_ref()
                .filter(|shown| shown.id == reply.id)
                .map(shown_command),
            _ => None,
        };
        shown == Some(shown_command(reply))
    }

    /// The person saved `automation` or turned it on, as it is here. Until it
    /// does something else, turning it on again takes one press anywhere.
    pub fn agree_to(&mut self, automation: &Automation) {
        let id = automation.id;
        let does = automation.definition.what_it_does();
        self.agreed.insert(
            id,
            crate::automations::AgreedBot {
                does,
                devices: None,
            },
        );
        if answers_every_project(automation) {
            self.agree_to_devices(id);
        }
    }

    /// The devices that the automation `id` answers now are agreed to with it,
    /// once they are read.
    pub(super) fn agree_to_devices(&mut self, id: Uuid) {
        self.forget_answers(id);
        if self.agreed.contains_key(&id) {
            self.agreed_devices_due.insert(id);
        }
    }

    /// Does `action` with the open automation `id` if the devices it answers
    /// are `covered` by what the person agreed to. Otherwise its page has been
    /// opened for them to be read.
    pub(super) fn act_as_covered(
        &mut self,
        id: Uuid,
        action: BotAction,
        covered: bool,
    ) -> Option<Effect> {
        let read = self
            .selected
            .as_ref()
            .filter(|read| read.id == id)
            .filter(|_| self.pending.is_none() && self.draft.is_none() && self.run.is_none())?;
        if covered {
            let asked = action.on_page(read)?;
            return self.apply(asked);
        }
        // It is agreed to again only once it is read.
        if let Some(agreed) = self.agreed.get_mut(&id) {
            agreed.does.clear();
        }
        self.request(
            Pending::Agreed { id, action },
            Request::Audit {
                id,
                before: None,
                limit: PAUSE_CAUSE_EVENTS,
            },
        )
    }

    /// Has the page of the automation `id` say why it opened instead of doing
    /// `action`, until that is done or another is chosen.
    pub fn say_read_first(&mut self, id: Uuid, action: BotAction, changed: bool) {
        self.read_first = Some(ReadFirst {
            automation: id,
            action,
            changed,
        });
    }

    /// What the automation `id` did as the person last agreed to it here.
    pub fn agreed_to(&self, id: Uuid) -> Option<&str> {
        self.agreed.get(&id).map(|agreed| agreed.does.as_str())
    }

    /// The same with the devices it answered.
    pub fn agreed_bot(&self, id: Uuid) -> Option<&crate::automations::AgreedBot> {
        self.agreed.get(&id)
    }

    pub fn agreed_bots(&self) -> &BTreeMap<Uuid, crate::automations::AgreedBot> {
        &self.agreed
    }

    pub fn restore_agreed(&mut self, agreed: BTreeMap<Uuid, crate::automations::AgreedBot>) {
        self.agreed = agreed;
    }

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
        if starts && open.revision != revision && !does_as_agreed(open, self.agreed_to(id)) {
            // The page may show what the menu was drawn too early to know of.
            self.focus = action.button_id();
            self.say_read_first(id, action, false);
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
        self.read_first = None;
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
            return self.request(Pending::Turn { on: true }, request);
        }
        let (id, execution_revision) = (automation.id, automation.execution_revision);
        let request = self.manual_request(id, execution_revision);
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
pub(super) const CHANGED_MEANWHILE: &str =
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
                let by_hand = usize::from(automation.definition.starts_without_app_event());
                assert_eq!(offered.len(), 5 + by_hand, "{offered:?}");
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
