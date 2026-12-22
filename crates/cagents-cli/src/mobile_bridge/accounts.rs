//! What each account on the computer has left, for the phone
//! ([`api::Feature::Accounts`]).
//!
//! The daemon keeps the last reading of every account's limits, and a window
//! asks a provider again only while the person looks at it. With the person
//! away from the desk no window does, so the phone asks for a reading it
//! finds old. A check is unforced: it answers with a recent reading rather
//! than ask the provider twice.

use cagents::{
    account::{Account, AccountId, observations::Outcome},
    control::ControlClient,
    device_service,
    settings::AppSettings,
};
use cagents_mobile_api as api;

use super::{
    account_view::{AccountView, left_percent},
    translate,
    work::{Accounts, Done, error, not_done, not_found, offered},
};

/// The accounts of the providers the person uses, in the desktop's order.
pub fn read(control: &mut ControlClient, settings: &AppSettings) -> Result<Done, api::Error> {
    let accounts = Accounts::read(control);
    let Some((registry, _)) = &accounts.registry else {
        return Err(unread());
    };
    let view = AccountView {
        registry,
        entries: &accounts.entries,
        now: cagents::chat::now_ms().unwrap_or_default(),
    };
    Ok(Done::Accounts(api::Accounts {
        providers: offered(settings, &accounts)
            .into_iter()
            .map(|provider| {
                let held = accounts.of_provider(provider);
                api::AccountProvider {
                    id: translate::provider_id(provider).into(),
                    label: provider.label().into(),
                    automatic: registry.automatic(provider),
                    accounts: view
                        .names(&held)
                        .into_iter()
                        .zip(&held)
                        .map(|(label, account)| usage(&view, account, label))
                        .collect(),
                }
            })
            .filter(|provider| !provider.accounts.is_empty())
            .collect(),
    }))
}

/// Asks the provider what `id` has left, unless it was read just now, and
/// answers with every account.
pub fn check(
    control: &mut ControlClient,
    settings: &AppSettings,
    id: &AccountId,
) -> Result<Done, api::Error> {
    let accounts = Accounts::read(control);
    if accounts.registry.is_none() {
        return Err(unread());
    }
    let account = offered(settings, &accounts)
        .into_iter()
        .flat_map(|provider| accounts.of_provider(provider))
        .find(|account| account.id() == *id)
        .ok_or_else(|| not_found("That account is no longer on the computer."))?;
    let reply = control
        .device_operation(device_service::Operation::AccountProbe {
            account,
            force: false,
        })
        .map_err(not_done)?;
    let device_service::Reply::AccountProbe(outcome) = reply else {
        return Err(unread());
    };
    if let Ok(Outcome::Failed(reason)) = serde_json::from_value(outcome) {
        return Err(error(api::ErrorCode::Unavailable, &reason));
    }
    // Answered is kept by now, and another reader's is as good once it ends.
    read(control, settings)
}

fn unread() -> api::Error {
    error(
        api::ErrorCode::Unavailable,
        "Couldn't read the computer's accounts; try again shortly.",
    )
}

fn usage(view: &AccountView<'_>, account: &Account, label: String) -> api::AccountUsage {
    let standing = view.standing(account);
    let snapshot = view
        .entries
        .get(&account.id())
        .map(|entry| &entry.snapshot)
        .filter(|_| !standing.signed_out);
    api::AccountUsage {
        id: account.id().to_string(),
        label,
        plan: view.plan(account),
        default: view.registry.is_default(account),
        limited: standing.limited,
        signed_out: standing.signed_out,
        limits: snapshot
            .into_iter()
            .flat_map(|snapshot| {
                snapshot.windows.iter().map(|window| api::UsageLimit {
                    label: window.label.clone(),
                    left_percent: (!snapshot.window_has_reset(window, view.now))
                        .then(|| left_percent(window.used)),
                    resets_at: window.reset_ms(),
                })
            })
            .collect(),
        extra_usage: snapshot
            .and_then(|snapshot| snapshot.credits.as_ref())
            .map(|credits| credits.summary()),
        detail: snapshot
            .filter(|snapshot| snapshot.windows.is_empty())
            .and_then(|snapshot| snapshot.detail.clone())
            .filter(|detail| !detail.trim().is_empty()),
        read_at: snapshot.map(|snapshot| snapshot.observed_at),
    }
}

#[cfg(test)]
#[path = "accounts_tests.rs"]
mod tests;
