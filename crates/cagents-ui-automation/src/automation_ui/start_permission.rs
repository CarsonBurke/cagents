//! The permissions a new bot is filled in with, and what the agent's own
//! settings come to where a bot names none.

use super::*;
use crate::{agent_execution::permission::nearest_stricter, chat::permission_mode};
use std::path::PathBuf;

/// What an agent is started as, to read the permissions it then has from the
/// files of the computer it runs on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartsAs {
    pub provider: Provider,
    /// None means the one its provider's work would start on.
    pub account: Option<AccountId>,
    pub directory: PathBuf,
    /// The mode new chats start in, to check against policy. Without one, what
    /// the agent's own settings say.
    pub chosen: Option<String>,
}

/// The last such read, and its answer once there is one.
#[derive(Default)]
pub(super) struct Starts {
    of: Option<StartsAs>,
    answered: bool,
    mode: Option<String>,
}

impl Starts {
    /// What is to be read for `now`, which hasn't been asked yet.
    fn ask(&mut self, now: Option<StartsAs>) -> Option<StartsAs> {
        if self.of == now {
            return None;
        }
        self.mode = None;
        self.answered = false;
        self.of.clone_from(&now);
        now
    }

    /// Takes `mode` if it is what was asked last.
    fn answer(&mut self, of: &StartsAs, mode: Option<&str>) -> bool {
        let asked = self.of.as_ref() == Some(of);
        if asked {
            self.answered = true;
            self.mode = mode.map(str::to_owned);
        }
        asked
    }

    /// Whether policy may still change the mode the form is filled in with.
    pub(super) fn checks_policy(&self) -> bool {
        !self.answered && (self.of.as_ref()).is_some_and(|of| of.chosen.is_some())
    }

    /// The mode that the settings of `provider` itself start an agent in, as a
    /// definition names it.
    pub(super) fn own(&self, provider: Provider) -> Option<&str> {
        let of = self.of.as_ref()?;
        (of.provider == provider && of.chosen.is_none())
            .then_some(self.mode.as_deref())
            .flatten()
            .map(|mode| permission_mode::spec_mode(provider, mode))
    }
}

/// How a definition of `provider` names `mode`, in which its new chats start,
/// or the nearest stricter one where a bot can't have that.
fn as_new_chats(provider: Provider, mode: &str) -> String {
    let mode = permission_mode::spec_mode(provider, mode);
    if provider.check_permission_mode(mode).is_ok() {
        return mode.to_owned();
    }
    let offered = permission_mode::unattended_modes(provider);
    nearest_stricter(provider, mode, &offered).map_or_else(|| strictest(provider), str::to_owned)
}

/// What stands in for a mode where nothing is known to be as strict. The
/// agent's own settings don't: they can allow more.
fn strictest(provider: Provider) -> String {
    permission_mode::unattended_modes(provider)
        .into_iter()
        .next()
        .unwrap_or_default()
}

impl Draft {
    /// What the agent it has is given while nobody picks its permissions.
    pub(super) fn starting_permission(&self) -> String {
        let provider = provider(self.provider);
        self.new_chats
            .get(&provider)
            .map(|mode| as_new_chats(provider, mode))
            .unwrap_or_default()
    }

    /// What is to be read to say what its agent may do.
    fn starts_as(&self) -> Option<StartsAs> {
        let provider = provider(self.provider);
        let chosen = (!self.permission_picked)
            .then(|| self.new_chats.get(&provider).cloned())
            .flatten();
        let asks = match chosen {
            // The others have no policy to go by.
            Some(_) => matches!(provider, Provider::Claude | Provider::Codex),
            None => self.permission.is_empty(),
        };
        if !asks {
            return None;
        }
        let directory = self
            .working_target()
            .and_then(|index| self.targets.get(index))
            .map(|choice| &choice.target)
            .or_else(|| self.saved.as_ref().map(|saved| &saved.agent.target))
            .map(|target| target.directory.clone())
            .unwrap_or_default();
        Some(StartsAs {
            provider,
            account: self.models_account().cloned(),
            directory,
            chosen,
        })
    }

    /// Takes what policy leaves of the mode its new chats start in, which is
    /// no change of the person's. Where nothing it leaves is as strict, or that
    /// can't be told, it has the strictest until they choose.
    fn take_start(&mut self, mode: Option<String>) {
        let provider = provider(self.provider);
        let mode = mode.map_or_else(|| strictest(provider), |mode| as_new_chats(provider, &mode));
        let before = std::mem::replace(&mut self.permission, mode);
        if let Some(came_with) = &mut self.came_with
            && came_with.permission == before
        {
            came_with.permission.clone_from(&self.permission);
        }
        if let Some(baseline) = &mut self.baseline
            && baseline.provider == self.provider
            && baseline.permission == before
        {
            baseline.permission.clone_from(&self.permission);
        }
    }
}

impl State {
    /// The modes new chats start in here, which a bot made from now on is
    /// filled in with.
    pub fn set_new_chat_permissions(&mut self, modes: BTreeMap<Provider, String>) {
        self.new_chats = modes;
    }

    /// A form for a new bot, on the first agent still in use.
    pub(super) fn new_draft(&self) -> Draft {
        let mut draft = Draft::new(&self.targets, &self.accounts, None);
        draft.new_chats.clone_from(&self.new_chats);
        draft.provider = AUTOMATION_PROVIDERS
            .iter()
            .position(|provider| !self.turned_off.contains(provider))
            .unwrap_or_default();
        draft.permission = draft.starting_permission();
        draft.came_with = Some(draft.agent_settings());
        draft.baseline = Some(draft.values());
        draft
    }

    /// What is to be read to say what the agent in the open form may do, or
    /// else that of the bot shown, where that wasn't asked yet. The answer is
    /// an [`Action::StartsIn`].
    pub fn start_to_read(&mut self) -> Option<StartsAs> {
        if let Some(draft) = &mut self.draft {
            let now = draft.starts_as();
            return draft.starts.ask(now);
        }
        let now = self.selected.as_ref().and_then(|selected| {
            let agent = &selected.definition.agent;
            agent.permission_mode.is_none().then(|| StartsAs {
                provider: agent.provider,
                account: agent.account.clone(),
                directory: agent.target.directory.clone(),
                chosen: None,
            })
        });
        self.starts.ask(now)
    }

    pub(super) fn start_read(&mut self, of: &StartsAs, mode: Option<String>) {
        // The form may have opened from the page while that waited for it.
        self.starts.answer(of, mode.as_deref());
        if let Some(draft) = &mut self.draft
            && draft.starts.answer(of, mode.as_deref())
            && of.chosen.is_some()
            && !draft.permission_picked
        {
            draft.take_start(mode);
        }
    }
}
