use std::{cell::OnceCell, collections::BTreeMap};

use crate::{
    account::{
        Account,
        cache::{Cache, RoutingEntry},
        home::Homes,
        registry::{Registry, Store},
        routing::{self, AdmissionBlock},
    },
    agent_execution::Spec,
};

/// One registry and usage snapshot for a request that tries several variants
/// or pinned accounts. Single-account callers still read usage only when
/// the original default selection would consult it.
pub(in crate::host) struct AccountSelection {
    registry: Registry,
    homes: Option<Homes>,
    cache: Option<Cache>,
    now: u64,
    readings: OnceCell<BTreeMap<String, RoutingEntry>>,
}

pub(in crate::host) fn selected_account(spec: &Spec) -> Result<Account, String> {
    AccountSelection::installation()?.select(spec)
}

impl AccountSelection {
    pub(in crate::host) fn installation() -> Result<Self, String> {
        Self::load(
            Store::installation().ok_or("Account registry is unavailable")?,
            Homes::installation(),
            Cache::installation(),
            super::now(),
        )
    }

    pub(in crate::host) fn load(
        store: Store,
        homes: Option<Homes>,
        cache: Option<Cache>,
        now: u64,
    ) -> Result<Self, String> {
        let registry = store.load().map_err(|error| error.to_string())?;
        if registry.is_newer() {
            return Err("Account registry needs a newer cagents version".into());
        }
        Ok(Self {
            registry,
            homes,
            cache,
            now,
            readings: OnceCell::new(),
        })
    }

    fn readings(&self) -> &BTreeMap<String, RoutingEntry> {
        self.readings.get_or_init(|| {
            self.cache
                .as_ref()
                .map(|cache| cache.load_for_routing(self.now))
                .unwrap_or_default()
        })
    }

    pub(in crate::host) fn select(&self, spec: &Spec) -> Result<Account, String> {
        let homes = self.homes.as_ref();
        match &spec.account {
            // OMP manages its own logins and therefore has no system row in the
            // Accounts UI. Its normal launch is still a concrete system selection,
            // including after acceptance has frozen that choice into the spec.
            Some(id) if *id == Account::system(spec.provider).id() => {
                Ok(Account::system(spec.provider))
            }
            Some(id) => self
                .registry
                .accounts(homes)
                .into_iter()
                .find(|account| account.provider == spec.provider && account.id() == *id)
                .ok_or_else(|| {
                    // A home a lost account list no longer names is not removed:
                    // the daemon restores it if its provider confirms the login.
                    let restorable = id
                        .as_str()
                        .split_once('/')
                        .and_then(|(_, key)| uuid::Uuid::parse_str(key).ok())
                        .zip(homes)
                        .is_some_and(|(key, homes)| {
                            homes.is_restorable(&self.registry, spec.provider, key)
                        });
                    if restorable {
                        "The selected provider account isn't in the account list, but its files are still on this device. cagents restores it if its provider still reports a sign-in to it, so try again shortly; otherwise choose another account.".into()
                    } else {
                        "The selected provider account was removed".into()
                    }
                }),
            None => {
                let preferred = self.registry.project_default_account(
                    &spec.target.repository,
                    spec.provider,
                    homes,
                );
                if !self.registry.automatic(spec.provider)
                    || self
                        .registry
                        .project_choice(&spec.target.repository, spec.provider)
                        .is_some()
                {
                    return Ok(preferred);
                }
                Ok(routing::select_cached(
                    &self.registry,
                    homes,
                    preferred,
                    self.readings(),
                    self.now,
                    spec.model.as_deref(),
                    spec.reasoning_effort.as_deref(),
                ))
            }
        }
    }

    pub(in crate::host) fn block(&self, spec: &Spec, account: &Account) -> Option<AdmissionBlock> {
        let readings = self.readings();
        if readings.is_empty() {
            return None;
        }
        let key = account.cache_key()?;
        let entry = readings.get(&key)?;
        routing::admission_block(
            account,
            entry,
            self.now,
            spec.model.as_deref(),
            spec.reasoning_effort.as_deref(),
        )
    }
}
