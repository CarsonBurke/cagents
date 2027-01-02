//! A new automation that begins as a copy of another. Nothing is saved until
//! its form is, and what only suits the original stays with it.

use super::*;

impl State {
    pub(super) fn duplicate_of(&self, original: &Definition) -> Draft {
        let copy = original.duplicate(|name| self.rows.iter().any(|row| row.name == name));
        Draft::duplicate(&self.targets, &self.accounts, &copy)
    }
}

impl Draft {
    /// A form for `copy`, which [`Definition::duplicate`] made.
    fn duplicate(targets: &[TargetChoice], accounts: &[AccountChoice], copy: &Definition) -> Self {
        let mut draft = Self::new(targets, accounts, None);
        draft.fill(copy);
        // Only a saved automation keeps a folder or an account that is no
        // longer offered: here the person chooses another.
        if draft.targets.len() > targets.len() {
            draft.targets.truncate(targets.len());
            draft.target = None;
            draft.kept_checkout = None;
            draft.loaded_checkout = None;
            draft.gone_checkout = None;
        }
        if draft.account == DraftAccount::Gone {
            draft.unlisted_account = copy.agent.account.clone();
        }
        draft.baseline = Some(draft.values());
        draft
    }
}

#[cfg(test)]
mod tests {
    use super::{super::test_support::automation, *};
    use crate::automations::CommandChoice;

    fn choices(of: &Definition) -> (Vec<TargetChoice>, Vec<AccountChoice>) {
        let mut target = of.agent.target.clone();
        target.placement = None;
        (
            vec![TargetChoice {
                project: "Fixture".into(),
                label: "Fixture".into(),
                main: true,
                target,
                defaults: BTreeMap::new(),
                own: BTreeSet::new(),
                may_leave: Arc::default(),
            }],
            vec![AccountChoice {
                label: "Account".into(),
                provider: of.agent.provider,
                id: of.agent.account.clone().unwrap(),
                new_chats: false,
                left: None,
            }],
        )
    }

    fn opened(original: Automation, offered: bool) -> State {
        let mut state = State {
            rows: vec![original.summary(None)].into(),
            selected: Some(original.clone()),
            ..State::default()
        };
        let (targets, accounts) = if offered {
            choices(&original.definition)
        } else {
            Default::default()
        };
        state.set_choices(targets, accounts, Models::default());
        state
    }

    /// A copy says what the original does and leaves what only suits that:
    /// its place, its pin, the built-in it began as, its history and its ID.
    /// Nothing is made until it is saved, and then it is paused.
    #[test]
    fn duplicating_fills_a_new_automation_and_saves_nothing() {
        let mut original = automation();
        original.enabled = true;
        original.definition.account_chosen = true;
        original.definition.bot.pinned = true;
        original.definition.bot.extra_triggers = vec![When::External { label: None }];
        original.definition.precheck = Some(crate::automations::Precheck {
            command: "test -e notes".into(),
            timeout_seconds: 30,
        });
        let mut state = opened(original.clone(), true);
        assert!(
            state.update(Action::Duplicate).is_none(),
            "nothing is saved"
        );
        assert!(!state.draft_dirty(), "and closing it loses nothing");

        let sent = state.update(Action::Save);
        let Some(Effect::Request { request, .. }) = sent else {
            panic!("it saves: {:?}", state.error);
        };
        let Request::Create { definition, .. } = request else {
            panic!("a new one is made, not {request:?}");
        };
        let mut expected = original.definition.clone();
        expected.name = "Daily review copy".into();
        // Only versions before this one read it, and the daemon fills it in.
        expected.visibility = None;
        expected.builtin = None;
        expected.bot.pinned = false;
        expected.agent.target.placement = None;
        assert_eq!(definition, expected);
    }

    #[test]
    fn a_folder_or_account_that_is_gone_is_left_to_choose() {
        let mut original = automation();
        original.definition.account_chosen = true;
        let mut state = opened(original, false);
        state.update(Action::Duplicate);
        let draft = state.draft.as_ref().unwrap();
        assert!(draft.target.is_none() && draft.targets.is_empty());
        assert!(draft.account == DraftAccount::Gone);
        assert!(state.update(Action::Save).is_none(), "one has to be chosen");
        assert!(state.error.is_some());
    }

    /// As a built-in's is, when its folder has been removed.
    #[test]
    fn a_copy_that_watches_every_project_from_a_folder_that_is_gone_can_choose_another() {
        for when in [
            When::PermissionPrompt {
                scope: PromptScope::Everywhere,
            },
            When::PullRequestMerged {
                scope: PromptScope::Everywhere,
            },
        ] {
            let mut original = automation();
            original.definition.when = when;
            let (_, accounts) = choices(&original.definition);
            let mut state = opened(original, false);
            state.set_choices(Vec::new(), accounts, Models::default());
            state.update(Action::Duplicate);
            let _ = state.view();
            let draft = state.draft.as_ref().unwrap();
            assert!(draft.place().is_none());
            assert!(matches!(
                draft.places().as_slice(),
                [(name, Place::OwnFolder)] if name == "Every project"
            ));
            assert!(state.update(Action::Save).is_none(), "one has to be chosen");
            state.update(Action::Place(Place::OwnFolder));
            assert!(state.draft.as_ref().unwrap().place() == Some(Place::OwnFolder));
        }
    }

    #[test]
    fn a_copy_follows_the_same_saved_command() {
        let mut original = automation();
        original.definition.command = Some(CommandChoice {
            id: Uuid::from_u128(5),
            name: "Look into".into(),
            revision: Some(7),
            input: Some("flaky tests".into()),
            question: Some("Focus".into()),
        });
        let mut state = opened(original, true);
        state.update(Action::Duplicate);
        let draft = state.draft.as_ref().unwrap();
        assert_eq!(draft.command_answer("Focus"), "flaky tests");
    }
}
