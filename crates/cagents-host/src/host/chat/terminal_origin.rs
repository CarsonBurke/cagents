//! A conversation may come back through a provider listing, with a new pane
//! and no terminal descriptor. Keep the evidence at the host that runs it.
//! Only a live daemon can have the terminal's actual environment.

use super::{ProtocolError, SharedHost, chat, retryable_unavailable};
use crate::host::{
    model::{Registry, TerminalAccount},
    state::{TerminalConversationKey, TerminalConversationOrigin, conversation_root_variables},
};
use crate::{agent::Provider, model::agent_recovery::terminal_account_setting};
use std::collections::BTreeMap;

fn with_registry<T: Default>(
    host: &SharedHost,
    operation: impl FnOnce(&Registry) -> Result<T, String>,
) -> Result<T, ProtocolError> {
    let unavailable = || {
        retryable_unavailable(
            "Cannot check which account this conversation came from. Try again when the workspace is available.",
        )
    };
    let Some(registry) = host
        .services()
        .workspace_registry()
        .or_else(|| host.services().execution_registry())
    else {
        // Isolated unit hosts with no installed store have no earlier boots.
        if cfg!(test)
            && host
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .model_path()
                .is_none()
        {
            return Ok(T::default());
        }
        return Err(unavailable());
    };
    let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    operation(&registry).map_err(|error| {
        tracing::warn!(%error, "cannot access terminal conversation origins");
        unavailable()
    })
}

type Environment = BTreeMap<String, String>;

/// One private comparison per setting. A setting from another conversation
/// (or another variable) cannot stand in for the one the terminal used.
struct Account {
    settings: TerminalAccount,
    key: [u8; 32],
}

impl Account {
    fn new(registry: &Registry, id: &[u8; 32], settings: TerminalAccount) -> Result<Self, String> {
        let key = blake3::derive_key(
            "cagents terminal conversation account v1",
            &registry.mailbox_key()?,
        );
        Ok(Self {
            settings,
            key: blake3::keyed_hash(&key, id).into(),
        })
    }

    fn tag(&self, name: &str, value: &str) -> blake3::Hash {
        let mut hash = blake3::Hasher::new_keyed(&self.key);
        hash.update(name.as_bytes());
        hash.update(&[0]);
        hash.update(value.as_bytes());
        hash.finalize()
    }

    fn verify(&self, provider: Provider, environment: &Environment) -> Result<(), ProtocolError> {
        for (name, expected) in &self.settings {
            if environment
                .get(name)
                .is_none_or(|value| self.tag(name, value) != blake3::Hash::from_bytes(*expected))
            {
                let setting = if name.len() <= 80
                    && name
                        .bytes()
                        .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'_')
                {
                    name
                } else {
                    "account setting"
                };
                let alternative = if crate::account::Account::PROVIDERS.contains(&provider) {
                    " You can also switch accounts."
                } else {
                    ""
                };
                return Err(retryable_unavailable(format!(
                    "This conversation needs the same {setting} it used in the terminal. Restore that setting and restart the cagents daemon.{alternative}"
                )));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum Evidence {
    Verified,
    Attachment,
    FirstResume,
}

fn record(
    host: &SharedHost,
    evidence: Evidence,
    id: &[u8; 32],
    provider: Provider,
    environment: &Environment,
) -> Result<(), ProtocolError> {
    with_registry(host, |registry| {
        let mut account = Account::new(registry, id, BTreeMap::new())?;
        for (name, value) in environment {
            if !value.is_empty() && terminal_account_setting(provider, name) {
                let tag = account.tag(name, value);
                account.settings.insert(name.clone(), tag.into());
            }
        }
        let saved = registry.record_terminal_account(
            id,
            &account.settings,
            matches!(evidence, Evidence::Verified),
        )?;
        if !saved && matches!(evidence, Evidence::FirstResume) {
            return Err("Terminal account changed during resume".to_owned());
        }
        Ok(())
    })
}

/// Save a verified handoff before stopping its terminal. A fresh handoff
/// waits until the provider supplies its actual conversation ID.
pub(super) fn remember(
    host: &SharedHost,
    launch: &chat::Launch,
    environment: &Environment,
) -> Result<(), ProtocolError> {
    let Some(key) = TerminalConversationKey::for_launch(launch) else {
        return Err(retryable_unavailable(
            "Cannot verify the terminal's conversation yet.",
        ));
    };
    record(
        host,
        Evidence::Verified,
        &key.storage_id(),
        launch.provider,
        environment,
    )
}

/// A shared Codex socket can prove the conversation without exposing the
/// server's credentials. Never replace a verified record with this hint.
pub(super) fn attached(
    host: &SharedHost,
    launch: &chat::Launch,
    environment: &Environment,
) -> Result<(), ProtocolError> {
    if let Some(key) = TerminalConversationKey::for_launch(launch) {
        record(
            host,
            Evidence::Attachment,
            &key.storage_id(),
            launch.provider,
            environment,
        )?;
    }
    Ok(())
}

pub(super) struct Resume {
    pub(super) launch: chat::Launch,
    pub(super) exact: Option<Environment>,
    id: [u8; 32],
    account: Option<Account>,
}

impl Resume {
    /// A daemon started by the new window may itself have inherited the
    /// window's credentials. Withhold anything the terminal didn't use before
    /// choosing the provider's authentication route.
    pub(super) fn filter(&self, daemon: &mut Environment) {
        if let Some(account) = &self.account {
            daemon.retain(|name, _| {
                !terminal_account_setting(self.launch.provider, name)
                    || account.settings.contains_key(name)
            });
        }
    }

    pub(super) fn check(
        &self,
        host: &SharedHost,
        process: &mut chat::Launch,
    ) -> Result<(), ProtocolError> {
        if let Some(account) = &self.account {
            // The terminal recipe itself, or an exact live environment, can
            // supply settings too. Check after applying credential exclusions.
            self.filter(&mut process.recipe.environment);
            account.verify(process.provider, &process.recipe.environment)
        } else {
            // This can be the first takeover of a terminal that exited on its own.
            record(
                host,
                Evidence::FirstResume,
                &self.id,
                process.provider,
                &process.recipe.environment,
            )
        }
    }
}

fn lookup(host: &SharedHost, launch: &chat::Launch) -> Result<Option<Resume>, ProtocolError> {
    let Some(key) = TerminalConversationKey::for_launch(launch) else {
        return Ok(None);
    };
    let origin = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .terminal_origin_for(&key);
    let id = key.storage_id();
    let account = with_registry(host, |registry| {
        registry
            .terminal_account(&id)?
            .map(|settings| Account::new(registry, &id, settings))
            .transpose()
    })?;
    let mut launch = launch.clone();
    let exact = match origin {
        Some(TerminalConversationOrigin::Exact(environment)) => {
            launch.recipe.unset_environment.clear();
            Some(environment.0)
        }
        Some(TerminalConversationOrigin::Daemon {
            environment,
            unset_environment,
        }) => {
            launch.recipe.environment = environment;
            launch.recipe.unset_environment = unset_environment;
            None
        }
        None if account.is_some() => {
            // Resume can also seed a search path or endpoint in the recipe.
            let selectors = conversation_root_variables(launch.provider);
            launch
                .recipe
                .environment
                .retain(|name, _| selectors.contains(&name.as_str()));
            None
        }
        None => return Ok(None),
    };
    Ok(Some(Resume {
        launch,
        exact,
        id,
        account,
    }))
}

pub(super) fn for_resume(
    host: &SharedHost,
    launch: &chat::Launch,
    selected: &Environment,
) -> Result<Option<Resume>, ProtocolError> {
    let recorded = lookup(host, launch)?;
    if recorded.is_some() || launch.session_id.is_none() {
        return Ok(recorded);
    }
    // A listing from an older client may let the window supply a selector
    // missing from the saved recipe. Check that home before taking any keys.
    let mut merged = None;
    for &name in conversation_root_variables(launch.provider) {
        if !launch.recipe.environment.contains_key(name)
            && !launch.recipe.unset_environment.contains(name)
            && let Some(value) = selected.get(name)
        {
            let effective = merged.get_or_insert_with(|| launch.clone());
            effective
                .recipe
                .environment
                .insert(name.to_owned(), value.clone());
        }
    }
    match merged {
        Some(effective) => lookup(host, &effective),
        None => Ok(None),
    }
}

/// A confirmed move explicitly selected the replacement account. Its process
/// is already running, so a failed cleanup must not report a failed switch.
pub(super) fn switched(host: &SharedHost, launch: &chat::Launch) {
    let Some(key) = TerminalConversationKey::for_launch(launch) else {
        return;
    };
    host.lock()
        .unwrap_or_else(|p| p.into_inner())
        .forget_terminal_conversation_origin(&key);
    let id = key.storage_id();
    if with_registry(host, |registry| registry.forget_terminal_account(&id)).is_err() {
        tracing::warn!("could not clear the terminal origin after an account switch");
    }
}
