//! A provider's accounts as the phone shows them: called what the desktop
//! calls them, with the figure its summaries lead with, all read from the
//! daemon's Accounts.

use std::{collections::BTreeMap, path::Path};

use cagents::account::{
    self, Account, AccountHome, AccountId, UsageStatus,
    observations::{Entry, cli_name},
    plan_display,
    registry::Registry,
};
use cagents::digest::hex;
use cagents_mobile_api as api;
use sha2::{Digest, Sha256};

/// What the computer knows of its accounts.
pub(super) struct AccountView<'a> {
    pub registry: &'a Registry,
    /// Each account's last reading, where it has one.
    pub entries: &'a BTreeMap<AccountId, Entry>,
    /// Unix milliseconds.
    pub now: u64,
}

/// What an account has left to run on.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Standing {
    pub allowance: Option<api::Allowance>,
    pub limited: bool,
    pub signed_out: bool,
    pub usage_state: Option<api::UsageState>,
}

impl AccountView<'_> {
    /// What the desktop calls each of `accounts`, which are one provider's:
    /// the name the person gave it, else the address it is signed in as,
    /// else what kind of account it is. A linked one whose address another
    /// has too also says which folder it is in. Any that would still read
    /// alike are numbered, since the phone shows nothing else to tell them by.
    pub(super) fn names(&self, accounts: &[Account]) -> Vec<String> {
        let names: Vec<_> = accounts
            .iter()
            .map(|account| self.name(account, accounts))
            .collect();
        names
            .iter()
            .enumerate()
            .map(|(index, name)| {
                let alike = |names: &[String]| names.iter().filter(|other| *other == name).count();
                if alike(&names) == 1 {
                    name.clone()
                } else {
                    format!("{name} {}", alike(&names[..index]) + 1)
                }
            })
            .collect()
    }

    fn name(&self, account: &Account, accounts: &[Account]) -> String {
        if let Some(label) = self.registry.label(account) {
            return label.to_owned();
        }
        let folder = linked_folder(account);
        if let Some(address) = self.address(account) {
            let login = match self.disputed_by(account) {
                Some(other) => format!("{address} or {other}"),
                None => address.to_owned(),
            };
            let shared = accounts
                .iter()
                .any(|other| other.id() != account.id() && self.address(other) == Some(address));
            let sharing = accounts.iter().filter(|other| {
                self.registry.label(other).is_none()
                    && self
                        .address(other)
                        .is_some_and(|other| other.trim().eq_ignore_ascii_case(address.trim()))
            });
            return match folder
                .filter(|_| shared)
                .or_else(|| account::shared_address_hint(account, sharing))
            {
                Some(hint) => format!("{hint} · {login}"),
                None => login,
            };
        }
        let provider = account.provider.label();
        if let Some(services) = self.services(account) {
            return format!("{provider} ({services})");
        }
        if account.is_system() {
            format!("{}'s own login", cli_name(account.provider))
        } else if let Some(folder) = folder {
            format!("{provider} · {folder}")
        } else {
            format!("{provider} account")
        }
    }

    /// The address `account` was added with, and otherwise the one its CLI
    /// last gave.
    fn address(&self, account: &Account) -> Option<&str> {
        account
            .registry_key()
            .and_then(|key| self.registry.find(key)?.email.as_deref())
            .or_else(|| {
                let entry = self.entries.get(&account.id())?;
                entry.identity.as_ref()?.address()
            })
    }

    /// The services that name `account` where no address does.
    fn services(&self, account: &Account) -> Option<String> {
        let entry = self.entries.get(&account.id())?;
        entry.identity.as_ref()?.short_services()
    }

    /// The other login the account's records name, when they disagree.
    fn disputed_by(&self, account: &Account) -> Option<&str> {
        let entry = self.entries.get(&account.id())?;
        entry.identity.as_ref()?.disputed_by.as_deref()
    }

    /// What stands for who `account` is signed in as, without saying so. A
    /// CLI's own login keeps its ID whoever signs in.
    pub(super) fn login(&self, account: &Account) -> String {
        let organization = self
            .entries
            .get(&account.id())
            .and_then(|entry| entry.identity.as_ref()?.organization.as_deref());
        let login = (
            account.id().to_string(),
            self.address(account),
            organization,
            self.disputed_by(account),
        );
        let bytes = serde_json::to_vec(&login).expect("a login is plain data");
        hex(&Sha256::digest(bytes)[..16])
    }

    /// The plan `account` is on, as the desktop's badge names it.
    pub(super) fn plan(&self, account: &Account) -> Option<String> {
        let entry = self.entries.get(&account.id())?;
        let usage = &entry.snapshot;
        plan_display(
            account.provider,
            usage
                .plan
                .as_deref()
                .or_else(|| entry.identity.as_ref()?.plan.as_deref()),
            usage.plan_display_name.as_deref(),
            usage.rate_limit_tier.as_deref(),
        )
    }

    /// What `account` has left, as the desktop's summaries say it.
    pub(super) fn standing(&self, account: &Account) -> Standing {
        let Some(usage) = self.entries.get(&account.id()).map(|entry| &entry.snapshot) else {
            return Standing {
                usage_state: Some(if account::reports_usage_limits(account.provider) {
                    api::UsageState::Unread
                } else {
                    api::UsageState::Unreported
                }),
                ..Standing::default()
            };
        };
        if usage.status == UsageStatus::Unavailable {
            return Standing {
                usage_state: Some(api::UsageState::Unavailable),
                ..Standing::default()
            };
        }
        if usage.status == UsageStatus::NeedsLogin {
            return Standing {
                signed_out: true,
                ..Standing::default()
            };
        }
        let limited = usage.summary_status(self.now) == UsageStatus::Limited;
        let shown = if limited {
            usage.waiting_window(self.now)
        } else {
            usage.lead_window(self.now)
        };
        let back_at = usage.back_at(self.now);
        // A refused account's figures are shown only where they say when
        // it is back.
        let allowance = shown
            .filter(|_| {
                !limited || back_at.is_some() || usage.ordinary_usage_allowed != Some(false)
            })
            .map(|window| api::Allowance {
                label: window.label.clone(),
                left_percent: left_percent(window.used),
                resets_at: if limited { back_at } else { window.reset_ms() },
            });
        let usage_state = if limited || allowance.is_some() {
            None
        } else if !account::reports_usage_limits(account.provider) {
            Some(api::UsageState::Unreported)
        } else if account::limits_expected(account.provider) && usage.windows.is_empty() {
            Some(api::UsageState::Unavailable)
        } else if usage.windows.is_empty() {
            Some(api::UsageState::Unreported)
        } else {
            Some(api::UsageState::Unread)
        };
        Standing {
            limited,
            allowance,
            signed_out: false,
            usage_state,
        }
    }
}

/// The percentage left that every surface shows, as the phone is sent it.
pub(super) fn left_percent(used: f32) -> u8 {
    u8::try_from(cagents::account::percent_left(used)).unwrap_or(100)
}

/// The folder the desktop names a linked account by, whose `home` folder
/// would say nothing. `None` for one in a home the person didn't choose.
fn linked_folder(account: &Account) -> Option<String> {
    let AccountHome::Linked { path, .. } = &account.home else {
        return None;
    };
    let folder = match path.file_name() {
        Some(name) if name == "home" => path.parent().and_then(Path::file_name),
        name => name,
    };
    folder.map(|name| name.to_string_lossy().into_owned())
}

#[cfg(test)]
#[path = "account_view_tests.rs"]
mod tests;
