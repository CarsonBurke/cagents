//! Keeping what a person writes in an automation's form until it is saved or
//! discarded, however the window went.

use super::*;
use crate::{automations::UnsentAutomation, commands::UnsentAgent};

/// What each of [`KINDS`] is kept as, which other versions read.
const TRIGGERS_KEPT: [&str; KINDS.len()] = [
    "On a schedule",
    "When an agent asks for permission",
    "When a pull request merges",
    "When triggered externally (CLI)",
    "When a command trigger succeeds",
    "When the steward queue has items",
];

/// Whether JSON, which keeps what is unsent, can name `target`'s paths.
fn can_be_kept(target: &Target) -> bool {
    [&target.repository, &target.directory]
        .into_iter()
        .all(|path| path.to_str().is_some())
}

impl Draft {
    fn unsent(&self) -> UnsentAutomation {
        UnsentAutomation {
            base: self.base,
            saved: self
                .saved
                .clone()
                .filter(|saved| can_be_kept(&saved.agent.target)),
            replaces: self.replaces,
            builtin: self.builtin.clone(),
            name: self.name.clone(),
            prompt: self.prompt.text(),
            command: self.command.map(|id| CommandChoice {
                id,
                name: self.command_name.clone(),
                revision: None,
                input: (!self.command_input.is_empty()).then(|| self.command_input.clone()),
                question: self.command_question.clone(),
            }),
            agent: UnsentAgent {
                provider: provider(self.provider),
                model: self.launch.model.clone(),
                custom_model: self.launch.custom,
                effort: self.launch.effort.clone(),
                permission: self.permission.clone(),
            },
            account: match self.account {
                DraftAccount::Auto => None,
                DraftAccount::Listed(index) => {
                    self.accounts.get(index).map(|account| account.id.clone())
                }
                DraftAccount::Gone => self.unlisted_account.clone().or_else(|| {
                    self.saved
                        .as_ref()
                        .and_then(|saved| saved.agent.account.clone())
                }),
            },
            account_chosen: self.account_chosen,
            target: self
                .working_target()
                .or(self.target)
                .and_then(|index| self.targets.get(index))
                .map(|choice| &choice.target)
                .filter(|target| can_be_kept(target))
                .cloned(),
            trigger: TRIGGERS_KEPT[self.trigger].into(),
            schedule: SCHEDULES[self.schedule].into(),
            scope: self.scope,
            at_once: self.at_once,
            timezone: self.timezone.clone(),
            time: self.time.clone(),
            minute: self.minute.clone(),
            cron: self.cron.clone(),
            weekday: self.weekday,
            visibility: Default::default(),
            reuse: self.reuse,
            reuse_minutes: self.reuse_minutes,
            precheck: self.precheck,
            shell: self.shell.text(),
            timeout: self.timeout.clone(),
            pinned: self.pinned,
            project_agnostic: self.has_own_folder(),
            extra_triggers: self.extra_triggers.clone(),
            trigger_ids: self.trigger_ids.clone(),
            last_trigger_id: self.last_trigger_id,
            trigger_label: self.trigger_label.clone(),
            trigger_command: self.trigger_command.clone(),
            trigger_interval: self.trigger_interval.clone(),
            trigger_timeout: self.trigger_timeout.clone(),
            devices: self.devices.unsent(),
        }
    }

    /// Whether `unsent` was written in this form: that of the same automation,
    /// or of a new one begun the same way.
    fn takes_back(&self, unsent: &UnsentAutomation) -> bool {
        match (self.base, unsent.base) {
            (Some((id, _)), Some((written, _))) => id == written,
            (None, None) => {
                self.builtin.as_ref().map(|builtin| &builtin.key)
                    == unsent.builtin.as_ref().map(|builtin| &builtin.key)
            }
            _ => false,
        }
    }

    /// A project or account no longer offered has to be chosen again: nothing
    /// takes its place unasked.
    fn put_back(&mut self, unsent: UnsentAutomation) {
        if self.base != unsent.base {
            // An edit made elsewhere since is not replaced unasked. Without
            // the definition this one began from, any change may be one.
            self.base = unsent.base;
            self.saved = unsent.saved;
        }
        self.replaces = unsent.replaces;
        self.builtin = unsent.builtin;
        self.name = unsent.name;
        self.prompt = text_editor::Content::with_text(&unsent.prompt);
        self.command = unsent.command.as_ref().map(|command| command.id);
        (self.command_name, self.command_input, self.command_question) = unsent
            .command
            .map(|command| {
                (
                    command.name,
                    command.input.unwrap_or_default(),
                    command.question,
                )
            })
            .unwrap_or_default();
        if let Some(index) = provider_index(unsent.agent.provider) {
            self.provider = index;
            self.launch = std::mem::take(&mut self.launch).resumed(
                unsent.agent.model,
                unsent.agent.custom_model,
                unsent.agent.effort,
            );
            self.permission = unsent.agent.permission;
            self.account = unsent
                .account
                .as_ref()
                .map_or(DraftAccount::Auto, |written| {
                    self.accounts
                        .iter()
                        .position(|account| account.id == *written)
                        .map_or(DraftAccount::Gone, DraftAccount::Listed)
                });
            self.unlisted_account = unsent.account;
            self.account_chosen = unsent.account_chosen;
        }
        self.target = unsent.target.and_then(|written| {
            self.targets
                .iter()
                .position(|choice| choice.target == written)
        });
        if let Some(index) = TRIGGERS_KEPT
            .iter()
            .position(|name| *name == unsent.trigger)
        {
            self.trigger = index;
        }
        if let Some(index) = SCHEDULES.iter().position(|name| *name == unsent.schedule) {
            self.schedule = index;
        }
        if unsent.weekday < WEEKDAYS.len() {
            self.weekday = unsent.weekday;
        }
        self.scope = unsent.scope;
        self.at_once = unsent.at_once.clamp(1, MAX_AT_ONCE);
        self.timezone = unsent.timezone;
        self.time = unsent.time;
        self.minute = unsent.minute;
        self.cron = unsent.cron;
        self.reuse = unsent.reuse;
        self.reuse_minutes = unsent.reuse_minutes;
        self.precheck = unsent.precheck;
        self.shell = text_editor::Content::with_text(&unsent.shell);
        self.timeout = unsent.timeout;
        self.pinned = unsent.pinned;
        self.project_agnostic = unsent.project_agnostic;
        if self.watches_every_project() {
            self.in_kept_checkout = !unsent.project_agnostic;
            if self.in_kept_checkout {
                self.kept_checkout = self.target;
            }
        }
        self.extra_triggers = unsent.extra_triggers;
        self.trigger_ids = unsent.trigger_ids;
        self.last_trigger_id = unsent.last_trigger_id;
        self.trigger_label = unsent.trigger_label;
        self.trigger_command = unsent.trigger_command;
        self.trigger_interval = unsent.trigger_interval;
        self.trigger_timeout = unsent.trigger_timeout;
        self.devices.put_back(unsent.devices);
        self.refresh_timezone_matches();
    }
}

impl State {
    /// What is written and not saved: in the open form, unless it was given up
    /// with the window, and in any the person has not opened again since the
    /// window came back.
    pub fn unsent(&self) -> Vec<UnsentAutomation> {
        let open = self.draft.as_ref().filter(|draft| draft.dirty());
        self.unsent
            .iter()
            .cloned()
            .chain(
                open.map(Draft::unsent)
                    .filter(|open| self.given_up.as_ref() != Some(open)),
            )
            .collect()
    }

    /// Why the window can't close yet. A form that was given up holds it again
    /// once it is written on.
    pub fn close_blocker(&self) -> Option<&'static str> {
        self.save_blocker().or_else(|| {
            self.draft_close_blocker().filter(|_| {
                self.given_up.is_none() || self.draft.as_ref().map(Draft::unsent) != self.given_up
            })
        })
    }

    /// The person closes the window without what the open form holds, which is
    /// still there if the window stays. False where it is being saved.
    pub fn give_up_draft(&mut self) -> bool {
        if !self.can_discard_draft() {
            return false;
        }
        self.given_up = self.draft.as_ref().map(Draft::unsent);
        true
    }

    /// The window stays after all, so the next close asks about it again.
    pub fn keep_draft(&mut self) {
        self.given_up = None;
    }

    pub fn restore_unsent(&mut self, unsent: Vec<UnsentAutomation>) {
        self.unsent = unsent;
    }

    /// Opens a form, with what was left in it.
    pub(super) fn open_draft(&mut self, mut draft: Draft) {
        if let Some(index) = self.unsent.iter().position(|left| draft.takes_back(left)) {
            draft.put_back(self.unsent.remove(index));
        }
        self.draft = Some(draft);
    }

    /// Whether changes to the automation `id` wait for its form to open.
    pub(super) fn left_unsent(&self, id: Uuid) -> bool {
        self.unsent
            .iter()
            .any(|left| left.base.is_some_and(|(written, _)| written == id))
    }

    /// Forgets what was written in the forms of automations that are gone, and
    /// what was agreed to of them.
    pub(super) fn forget_unsent(&mut self, gone: impl Fn(Uuid) -> bool) {
        self.unsent
            .retain(|left| left.base.is_none_or(|(id, _)| !gone(id)));
        self.agreed.retain(|id, _| !gone(*id));
    }
}
