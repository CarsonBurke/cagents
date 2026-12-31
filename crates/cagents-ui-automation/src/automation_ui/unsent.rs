//! Keeping what a person writes in an automation's form until it is saved or
//! discarded, however the window went.

use super::*;
use crate::{
    automations::{UnsentAutomation, UnsentTrigger},
    commands::UnsentAgent,
};

/// What each of [`KINDS`] is kept as, which other versions read.
const TRIGGERS_KEPT: [&str; KINDS.len()] = [
    "On a schedule",
    "When an agent asks for permission",
    "When a pull request merges",
    "When triggered externally (CLI)",
    "When a command trigger succeeds",
    "When the steward queue has items",
    "When there are new candidates",
];

/// Whether JSON, which keeps what is unsent, can name `target`'s paths.
fn can_be_kept(target: &Target) -> bool {
    [&target.repository, &target.directory]
        .into_iter()
        .all(|path| path.to_str().is_some())
}

/// The place of `name` among `names`.
fn place(names: &[&str], name: &str) -> Option<usize> {
    names.iter().position(|its| *its == name)
}

impl TriggerDraft {
    fn unsent(&self) -> UnsentTrigger {
        let typed = self.typed.clone();
        UnsentTrigger {
            id: self.id,
            trigger: TRIGGERS_KEPT[typed.kind].into(),
            schedule: SCHEDULES[typed.schedule].into(),
            scope: typed.scope,
            at_once: typed.at_once,
            timezone: typed.timezone,
            time: typed.time,
            minute: typed.minute,
            cron: typed.cron,
            weekday: typed.weekday,
            label: typed.label,
            command: typed.command,
            interval: typed.interval,
            timeout: typed.timeout,
        }
    }

    /// `kept` as it was typed, unless this version has no such trigger.
    fn written(kept: UnsentTrigger) -> Option<Self> {
        Some(Self::new(
            kept.id,
            Typed {
                kind: place(&TRIGGERS_KEPT, &kept.trigger)?,
                scope: kept.scope,
                at_once: kept.at_once.clamp(1, MAX_AT_ONCE),
                label: kept.label,
                command: kept.command,
                interval: kept.interval,
                timeout: kept.timeout,
                schedule: place(&SCHEDULES, &kept.schedule)?,
                weekday: Some(kept.weekday).filter(|day| *day < WEEKDAYS.len())?,
                time: kept.time,
                minute: kept.minute,
                cron: kept.cron,
                timezone: kept.timezone,
            },
        ))
    }
}

/// Triggers as versions up to 0.2.25 keep them: the first one as it was typed,
/// and the others only as they can be saved.
#[derive(PartialEq, Eq)]
struct FirstAndOthers {
    first: UnsentTrigger,
    others: Vec<When>,
    /// The first one's and then the others'.
    ids: Vec<TriggerId>,
}

impl FirstAndOthers {
    /// `triggers`, where one that can't be saved as typed is still the one that
    /// `saved` has. Without any, they are those of `saved`, or of a new bot.
    fn of(triggers: &[TriggerDraft], saved: Option<&Definition>) -> Self {
        let was = |id| saved.and_then(|saved| saved.trigger(id));
        let Some((first, rest)) = triggers.split_first() else {
            let triggers = saved.map_or_else(
                || vec![TriggerDraft::new(1, Typed::new(SCHEDULE))],
                trigger_drafts::drafts,
            );
            return Self::of(&triggers, saved);
        };
        let (rest, others): (Vec<_>, Vec<_>) = rest
            .iter()
            .filter_map(|one| {
                let when = one.typed.when(was(one.id)).ok();
                Some((one.id, when.or_else(|| was(one.id).cloned())?))
            })
            .unzip();
        Self {
            first: first.unsent(),
            others,
            ids: std::iter::once(first.id).chain(rest).collect(),
        }
    }

    /// What `unsent`, an edit of `saved`, says of them besides its list.
    fn kept(unsent: &UnsentAutomation, saved: Option<&Definition>) -> Self {
        let mut kept = Self {
            first: UnsentTrigger {
                id: 1,
                trigger: unsent.trigger.clone(),
                schedule: unsent.schedule.clone(),
                scope: unsent.scope,
                at_once: unsent.at_once,
                timezone: unsent.timezone.clone(),
                time: unsent.time.clone(),
                minute: unsent.minute.clone(),
                cron: unsent.cron.clone(),
                weekday: unsent.weekday,
                label: unsent.trigger_label.clone(),
                command: unsent.trigger_command.clone(),
                interval: unsent.trigger_interval.clone(),
                timeout: unsent.trigger_timeout.clone(),
            },
            others: unsent.extra_triggers.clone(),
            ids: unsent.trigger_ids.clone(),
        };
        if kept.ids.len() != 1 + kept.others.len() {
            kept.ids = kept.settled(saved);
        }
        kept.first.id = kept.ids[0];
        kept
    }

    /// The IDs they had in `saved`, of a writer that knows none, as versions up
    /// to 0.2.24.
    fn settled(&self, saved: Option<&Definition>) -> Vec<TriggerId> {
        let Some(saved) = saved else {
            return (1..).take(1 + self.others.len()).collect();
        };
        let mut settled = saved.clone();
        let first = TriggerDraft::written(self.first.clone());
        if let Some(when) = first.and_then(|first| first.typed.when(None).ok()) {
            settled.when = when;
        }
        settled.bot.extra_triggers.clone_from(&self.others);
        settled.bot.trigger_ids.clear();
        settled.settle_triggers(Some(saved));
        settled.triggers().map(|(id, _)| id).collect()
    }

    /// Them in the form. A first one that this version can't read is as `saved`
    /// has it, or none.
    fn drafts(self, saved: Option<&Definition>) -> Vec<TriggerDraft> {
        let was = || {
            let id = self.first.id;
            Some(TriggerDraft::new(id, Typed::of(saved?.trigger(id)?)))
        };
        let first = TriggerDraft::written(self.first.clone()).or_else(was);
        let mut ids = self.ids.into_iter().skip(1);
        let others = self.others.iter().zip(&mut ids);
        let others = others.map(|(when, id)| TriggerDraft::new(id, Typed::of(when)));
        let others: Vec<_> = others.collect();
        first.into_iter().chain(others).collect()
    }
}

/// The triggers left in `unsent`: its list, unless what else it says of them
/// was written since by a version that doesn't know that.
fn triggers_left(unsent: &UnsentAutomation, saved: Option<&Definition>) -> Vec<TriggerDraft> {
    let kept = FirstAndOthers::kept(unsent, saved);
    let list = unsent.triggers.as_ref().and_then(|list| {
        let read = list.iter().cloned().map(TriggerDraft::written);
        read.collect::<Option<Vec<_>>>()
    });
    match list {
        Some(list) if FirstAndOthers::of(&list, saved) == kept => list,
        _ => kept.drafts(saved),
    }
}

impl Draft {
    fn unsent(&self) -> UnsentAutomation {
        let FirstAndOthers { first, others, ids } =
            FirstAndOthers::of(&self.triggers, self.saved.as_deref());
        let (mode, reuse_minutes) = self.keeps.mode_and_minutes();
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
                .target
                .and_then(|index| self.targets.get(index))
                .map(|choice| &choice.target)
                .filter(|target| can_be_kept(target))
                .cloned(),
            triggers: Some(self.triggers.iter().map(TriggerDraft::unsent).collect()),
            trigger: first.trigger,
            schedule: first.schedule,
            scope: first.scope,
            at_once: first.at_once,
            timezone: first.timezone,
            time: first.time,
            minute: first.minute,
            cron: first.cron,
            weekday: first.weekday,
            visibility: Default::default(),
            reuse: mode == SessionMode::Reuse,
            reuse_minutes,
            until_cache_expires: Some(self.keeps == KeepsChat::UntilCacheExpires),
            precheck: self.precheck,
            shell: self.shell.text(),
            timeout: self.timeout.clone(),
            pinned: self.pinned,
            project_agnostic: self.project_agnostic,
            extra_triggers: others,
            trigger_ids: ids,
            last_trigger_id: self.last_trigger_id,
            trigger_label: first.label,
            trigger_command: first.command,
            trigger_interval: first.interval,
            trigger_timeout: first.timeout,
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
            self.saved.clone_from(&unsent.saved);
        }
        self.triggers = triggers_left(&unsent, self.saved.as_deref());
        let ids = self.triggers.iter().map(|one| one.id);
        self.last_trigger_id = ids
            .chain([self.last_trigger_id, unsent.last_trigger_id])
            .max()
            .unwrap_or_default();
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
        self.keeps = KeepsChat::new(
            if unsent.reuse {
                SessionMode::Reuse
            } else {
                SessionMode::Fresh
            },
            unsent.reuse_minutes,
            unsent
                .until_cache_expires
                .unwrap_or_else(|| builtin::keeps_chat_until_cache_expires(self.builtin.as_ref())),
        );
        self.precheck = unsent.precheck;
        self.shell = text_editor::Content::with_text(&unsent.shell);
        self.timeout = unsent.timeout;
        self.pinned = unsent.pinned;
        self.project_agnostic = unsent.project_agnostic;
        self.keep_checkout();
        self.devices.put_back(unsent.devices);
    }
}

impl State {
    /// What is written and not saved: in the open form, and in any the person
    /// has not opened again since the window came back.
    pub fn unsent(&self) -> Vec<UnsentAutomation> {
        let open = self.draft.as_ref().filter(|draft| draft.dirty());
        self.unsent
            .iter()
            .cloned()
            .chain(open.map(Draft::unsent))
            .collect()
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

#[cfg(test)]
mod tests {
    use super::super::tests::{edit_first, editing_placed, placed};
    use super::*;
    use serde_json::{Value, json};

    const CHECK: &str = "check-inbox";

    /// A bot in a project, started at nine and by a command, with IDs of its
    /// own for both.
    fn bot() -> Automation {
        let target = Target {
            repository: "/atlas".into(),
            directory: "/atlas".into(),
            placement: None,
        };
        let daily = When::Schedule(Schedule {
            pattern: SchedulePattern::Daily { hour: 9, minute: 0 },
            timezone: "UTC".into(),
        });
        let mut bot = placed(daily, Some(target));
        bot.id = Uuid::from_u128(7);
        bot.revision = 4;
        let options = &mut bot.definition.bot;
        options.extra_triggers = vec![When::ShellCommand {
            command: CHECK.into(),
            interval_seconds: 60,
            timeout_seconds: 10,
        }];
        options.trigger_ids = vec![2, 5];
        options.last_trigger_id = 6;
        bot
    }

    /// What 0.2.24 keeps of the form of [`bot`], renamed.
    fn from_0_2_24() -> Value {
        json!({
            "base": ["00000000-0000-0000-0000-000000000007", 4],
            "replaces": false,
            "builtin": null,
            "name": "Renamed",
            "prompt": "Look into it",
            "command": null,
            "agent": {
                "provider": "Codex",
                "model": "",
                "custom_model": false,
                "effort": null,
                "permission": ""
            },
            "account": null,
            "account_chosen": false,
            "target": {"repository": "/atlas", "directory": "/atlas", "placement": null},
            "trigger": "On a schedule",
            "schedule": "Every day",
            "scope": "everywhere",
            "at_once": 1,
            "timezone": "UTC",
            "time": "09:00",
            "minute": "0",
            "cron": "0 9 * * 1-5",
            "weekday": 0,
            "visibility": "headfull",
            "reuse": false,
            "reuse_minutes": null,
            "precheck": false,
            "shell": "",
            "timeout": "30",
            "pinned": false,
            "project_agnostic": false,
            "extra_triggers": [{"shell_command": {
                "command": "check-inbox", "interval_seconds": 60, "timeout_seconds": 10
            }}],
            "trigger_label": "",
            "trigger_command": "",
            "trigger_interval": "60",
            "trigger_timeout": "30"
        })
    }

    /// What this version adds to that where the command is half cleared, a
    /// schedule was added, and another one has no time yet.
    fn from_this_version() -> Value {
        let one = |id: u32, trigger: &str| {
            json!({
                "id": id,
                "trigger": trigger,
                "schedule": "Every day",
                "scope": "everywhere",
                "at_once": 1,
                "timezone": "UTC",
                "time": "09:00",
                "minute": "0",
                "cron": "0 9 * * 1-5",
                "weekday": 0,
                "label": "",
                "command": "",
                "interval": "60",
                "timeout": "30"
            })
        };
        let mut written = from_0_2_24();
        written["until_cache_expires"] = false.into();
        let mut triggers = [
            one(2, "On a schedule"),
            one(5, "When a command trigger succeeds"),
            one(7, "On a schedule"),
            one(8, "On a schedule"),
        ];
        triggers[1]["timeout"] = "10".into();
        triggers[2]["time"] = "17:45".into();
        triggers[3]["time"] = "".into();
        written["triggers"] = triggers.to_vec().into();
        let evening = json!({"schedule": {
            "pattern": {"daily": {"hour": 17, "minute": 45}}, "timezone": "UTC"
        }});
        written["extra_triggers"]
            .as_array_mut()
            .unwrap()
            .push(evening);
        written["trigger_ids"] = json!([2, 5, 7]);
        written["last_trigger_id"] = 8.into();
        written
    }

    fn back(written: Value) -> State {
        let mut state = editing_placed(&bot());
        state.update(Action::CancelEdit);
        state.restore_unsent(vec![serde_json::from_value(written).unwrap()]);
        state.update(Action::Edit);
        state
    }

    /// The ID, the kind and the command of each trigger in the form.
    fn triggers(state: &State) -> Vec<(TriggerId, usize, &str)> {
        let draft = state.draft.as_ref().unwrap();
        let its = draft.triggers.iter();
        its.map(|one| (one.id, one.typed.kind, one.typed.command.as_str()))
            .collect()
    }

    #[test]
    fn triggers_come_back_as_they_were_typed() {
        let state = back(from_this_version());
        assert_eq!(
            triggers(&state),
            [
                (2, SCHEDULE, ""),
                (5, SHELL_COMMAND_TRIGGER, ""),
                (7, SCHEDULE, ""),
                (8, SCHEDULE, "")
            ]
        );
        let draft = state.draft.as_ref().unwrap();
        assert_eq!(draft.triggers[2].typed.time, "17:45");
        assert_eq!(draft.triggers[3].typed.time, "");
        assert_eq!(draft.last_trigger_id, 8);
        // It is written again the same way.
        let mut left = serde_json::to_value(&state.unsent()[0]).unwrap();
        for unsaid in ["saved", "devices"] {
            left.as_object_mut().unwrap().remove(unsaid);
        }
        assert_eq!(left, from_this_version());
    }

    #[test]
    fn what_0_2_24_kept_comes_back_with_the_ids_of_the_bot() {
        let state = back(from_0_2_24());
        assert_eq!(
            triggers(&state),
            [(2, SCHEDULE, ""), (5, SHELL_COMMAND_TRIGGER, CHECK)]
        );
        let draft = state.draft.as_ref().unwrap();
        let saved = draft.definition(&state.models, &[]).unwrap();
        assert_eq!(saved.bot, bot().definition.bot);

        // It could make the first one another kind, and take the others along.
        let mut external = from_0_2_24();
        external["trigger"] = "When triggered externally (CLI)".into();
        external["trigger_label"] = "deploy".into();
        assert_eq!(
            triggers(&back(external)),
            [(2, EXTERNAL_TRIGGER, ""), (5, SHELL_COMMAND_TRIGGER, CHECK)]
        );
    }

    /// 0.2.24 leaves out what it doesn't know of a record it read and wrote
    /// again. No saved trigger is lost by that, or there twice.
    #[test]
    fn a_form_kept_again_by_0_2_24_has_every_saved_trigger_once() {
        let mut kept = from_this_version();
        for unknown in ["triggers", "trigger_ids", "last_trigger_id"] {
            kept.as_object_mut().unwrap().remove(unknown);
        }
        // The half-cleared command is as it was saved.
        let expected = [
            (2, SCHEDULE, ""),
            (5, SHELL_COMMAND_TRIGGER, CHECK),
            (7, SCHEDULE, ""),
        ];
        let state = back(kept.clone());
        assert_eq!(triggers(&state), expected);
        let draft = state.draft.as_ref().unwrap();
        assert!(draft.definition(&state.models, &[]).is_ok());

        // Had it left the list as it was, what it changed would count.
        kept["triggers"] = from_this_version()["triggers"].clone();
        kept["trigger_ids"] = json!([2, 5, 7]);
        kept["time"] = "10:15".into();
        let state = back(kept);
        assert_eq!(triggers(&state), expected);
        let draft = state.draft.as_ref().unwrap();
        assert_eq!(draft.triggers[0].typed.time, "10:15");
    }

    #[test]
    fn how_new_candidates_start_it_comes_back() {
        for schedule in [AS_THEY_APPEAR, 1] {
            let mut state = editing_placed(&bot());
            state.update(Action::AddTrigger(NEW_CANDIDATES));
            let draft = state.draft.as_ref().unwrap();
            let added = draft.triggers.last().unwrap().id;
            let edit = TriggerEdit::Schedule(schedule);
            state.update(Action::EditTrigger(added, edit));
            let left = serde_json::to_value(&state.unsent()[0]).unwrap();
            let state = back(left);
            let last = state.draft.as_ref().unwrap().triggers.last().unwrap();
            assert_eq!(last.id, added);
            assert_eq!(last.typed.kind, NEW_CANDIDATES);
            assert_eq!(last.typed.schedule, schedule);
        }
    }

    /// A later version's list may have what this one can't read.
    #[test]
    fn a_trigger_of_a_later_version_leaves_the_others() {
        for (field, value) in [
            ("trigger", json!("At sunset")),
            ("weekday", json!("Friday")),
        ] {
            let mut later = from_this_version();
            later["triggers"][3][field] = value;
            let state = back(later);
            assert_eq!(triggers(&state).len(), 3, "{field}");
        }
        // One it can't read in the first place is the one that was saved.
        let mut later = from_0_2_24();
        later["trigger"] = "At sunset".into();
        assert_eq!(triggers(&back(later))[0], (2, SCHEDULE, ""));
    }

    #[test]
    fn a_form_without_triggers_comes_back_without_any() {
        let mut state = editing_placed(&bot());
        edit_first(&mut state, TriggerEdit::Remove);
        edit_first(&mut state, TriggerEdit::Remove);
        let left = serde_json::to_value(&state.unsent()[0]).unwrap();
        assert!(triggers(&back(left.clone())).is_empty());
        // To 0.2.24 they are as saved.
        let ids: Vec<_> = {
            let mut left = left;
            left.as_object_mut().unwrap().remove("triggers");
            triggers(&back(left)).iter().map(|one| one.0).collect()
        };
        assert_eq!(ids, [2, 5]);
    }
}
