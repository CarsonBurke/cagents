//! What the computer's accounts have left ([`api::Feature::Usage`]), and how
//! a conversation that ran out goes on ([`api::Feature::LimitWaits`]).
//!
//! Accounts are told from the readings the daemon already has. Asking for
//! them asks no provider and starts no CLI: the daemon reads them on its own
//! schedule, whoever looks.
//!
//! A conversation goes on as the desktop's notice has it: the person says so,
//! and the daemon picks the account, moves the conversation there and asks its
//! agent to finish. It keeps whether it has asked, so asking the daemon twice
//! doesn't ask the agent twice.

use cagents_mobile_api as api;

use cagents::{
    account::{
        self, Account, UsageStatus, observations::Entry, preferences::DefaultSelection, schedule,
    },
    agent::Provider,
    control::{ControlClient, ControlError},
    device_service,
    model::TerminalId,
    terminal::ipc::named::{LimitWaitChange, LimitWaitState, LimitWaitView, LimitWaits},
};

use super::{
    account_view::{AccountView, left_percent},
    translate::provider_id,
    work::{Accounts, bad_request, error, not_done},
};

/// The accounts and what each has left, as the desktop's Accounts page lists
/// them.
pub(super) fn read(control: &mut ControlClient) -> Result<api::Reply, api::Error> {
    let known = Accounts::answered(control)
        .and_then(|accounts| listed(&accounts, now_ms()?))
        .ok_or_else(unread)?;
    Ok(api::Reply {
        accounts: Some(Box::new(known)),
        ..api::Reply::default()
    })
}

fn unread() -> api::Error {
    error(
        api::ErrorCode::Unavailable,
        "Couldn't read the computer's accounts; try again shortly.",
    )
}

/// Which account new agents of a provider start on, as the person chose it
/// from the accounts they saw.
pub(super) struct DefaultChoice {
    provider: Provider,
    selection: DefaultSelection,
    /// Whom the account was signed in as then ([`AccountView::login`]); `None`
    /// from a phone that doesn't say.
    login: Option<String>,
    revision: u64,
}

impl DefaultChoice {
    pub(super) fn of(
        provider: &str,
        account: Option<&str>,
        login: Option<String>,
        revision: u64,
    ) -> Result<Self, api::Error> {
        let provider = Account::REPORTED
            .into_iter()
            .find(|known| provider_id(*known) == provider)
            .ok_or_else(|| bad_request("This computer's cagents doesn't know that agent."))?;
        let selection = match account {
            None => DefaultSelection::Automatic,
            Some(id) => DefaultSelection::Account(id.parse().map_err(|_| bad_request(CHANGED))?),
        };
        Ok(Self {
            provider,
            selection,
            login,
            revision,
        })
    }

    /// Refuses it unless `accounts`, the computer's as they are now, are
    /// still what the person chose from, as far as can be told.
    fn check(&self, accounts: Option<&Accounts>) -> Result<(), api::Error> {
        let known = accounts.and_then(|accounts| Some((accounts, &accounts.registry.as_ref()?.0)));
        let Some((accounts, registry)) = known else {
            // The daemon checks the revision itself, but no login.
            return match self.login {
                Some(_) => Err(unread()),
                None => Ok(()),
            };
        };
        let same_login = match (&self.selection, &self.login) {
            (DefaultSelection::Account(chosen), Some(login)) => {
                let view = AccountView {
                    registry,
                    entries: &accounts.entries,
                    // Only what an account has left depends on it.
                    now: 0,
                };
                accounts
                    .of_provider(self.provider)
                    .iter()
                    .any(|account| account.id() == *chosen && view.login(account) == *login)
            }
            _ => true,
        };
        if registry.revision() == self.revision && same_login {
            Ok(())
        } else {
            Err(bad_request(CHANGED))
        }
    }
}

/// Why a choice made from accounts that aren't as they were isn't carried out.
const CHANGED: &str =
    "The computer's accounts changed since you looked, so nothing was changed. Choose again.";

/// Has new agents of a provider start on the account the person chose, as the
/// desktop's Accounts does: the daemon checks the choice and keeps it.
pub(super) fn set_default(
    control: &mut ControlClient,
    choice: DefaultChoice,
) -> Result<api::Reply, api::Error> {
    choice.check(Accounts::answered(control).as_ref())?;
    // The daemon checks the revision again, with its account list held.
    control
        .device_operation(device_service::Operation::AccountDefault {
            expected_revision: choice.revision,
            provider: choice.provider,
            selection: choice.selection,
        })
        .map_err(|error| {
            unanswered(error, |lost| {
                format!(
                    "The computer didn't say whether it changed that ({lost}). Look at which \
                     account is the default before you choose again."
                )
            })
        })?;
    // It is done, whether or not the accounts can be read again.
    Ok(read(control).unwrap_or_default())
}

/// `None` while the daemon can't say which accounts there are.
fn listed(accounts: &Accounts, now: u64) -> Option<api::Accounts> {
    let (registry, _) = accounts.registry.as_ref()?;
    let view = AccountView {
        registry,
        entries: &accounts.entries,
        now,
    };
    let providers = Account::REPORTED
        .into_iter()
        .filter(|provider| !accounts.computer.turned_off.contains(provider))
        .filter_map(|provider| {
            let present = present(accounts, provider);
            if present.is_empty() {
                return None;
            }
            let automatic = registry.automatic(provider);
            // Numbered by the registry's order, then listed by name.
            let mut named: Vec<_> = view.names(&present).into_iter().zip(&present).collect();
            named.sort_by_cached_key(|(name, _)| account::name_order::name_order(name));
            let usage = named
                .into_iter()
                .map(|(name, account)| api::AccountUsage {
                    id: Some(account.id().to_string()),
                    login: Some(view.login(account)),
                    name,
                    plan: view.plan(account),
                    default: !automatic && registry.is_default(account),
                    ..usage(provider, accounts.entries.get(&account.id()), now)
                })
                .collect();
            Some(api::AccountProvider {
                id: provider_id(provider).into(),
                label: provider.label().into(),
                automatic,
                unreported: !account::shows_usage_limits(
                    provider,
                    present
                        .iter()
                        .filter_map(|account| accounts.entries.get(&account.id()))
                        .map(|entry| &entry.snapshot),
                ),
                shells: account::home_variable(provider).is_some(),
                accounts: usage,
            })
        })
        .collect();
    Some(api::Accounts {
        read_at: now,
        revision: Some(registry.revision()),
        providers,
    })
}

/// The accounts of `provider` the desktop lists: a CLI's own login only where
/// that CLI is, and has ever kept anything.
fn present(accounts: &Accounts, provider: Provider) -> Vec<Account> {
    let installed = accounts.computer.installed.get(&provider) != Some(&false);
    accounts
        .of_provider(provider)
        .into_iter()
        .filter(|account| {
            !account.is_system()
                || installed && account.resolved_home().is_some_and(|home| home.is_dir())
        })
        .collect()
}

/// What `entry`, an account's last reading, says it has left. Its name, plan
/// and place are the caller's to say.
fn usage(provider: Provider, entry: Option<&Entry>, now: u64) -> api::AccountUsage {
    let unread = api::AccountUsage {
        id: None,
        login: None,
        name: String::new(),
        plan: None,
        default: false,
        state: api::AccountState::Unread,
        detail: None,
        back_at: None,
        observed_at: None,
        stale: false,
        windows: Vec::new(),
        extra: None,
    };
    let Some(snapshot) = entry.map(|entry| &entry.snapshot) else {
        return unread;
    };
    let read = api::AccountUsage {
        observed_at: Some(snapshot.observed_at),
        stale: now.saturating_sub(snapshot.summary_observed_at(now))
            > schedule::DISPLAY_STALE_AFTER,
        ..unread
    };
    let detail = snapshot
        .detail
        .as_deref()
        .map(str::trim)
        .filter(|detail| !detail.is_empty())
        .map(str::to_owned);
    match snapshot.status {
        UsageStatus::NeedsLogin => {
            return api::AccountUsage {
                state: api::AccountState::SignedOut,
                ..read
            };
        }
        UsageStatus::Unavailable => {
            return api::AccountUsage {
                state: api::AccountState::Unavailable,
                detail,
                ..read
            };
        }
        UsageStatus::Ok | UsageStatus::Warning | UsageStatus::Limited => {}
    }
    let lead = snapshot.lead_window(now);
    let limited = snapshot.summary_status(now) == UsageStatus::Limited;
    let (state, detail) = if limited {
        // Only a limit without a window says why in its detail.
        (
            api::AccountState::Limited,
            detail.filter(|_| lead.is_none()),
        )
    } else if account::limits_expected(provider) && snapshot.windows.is_empty() {
        (api::AccountState::Unavailable, detail)
    } else {
        (api::AccountState::Ok, None)
    };
    api::AccountUsage {
        state,
        detail,
        back_at: snapshot.back_at(now),
        windows: snapshot
            .ordered_windows()
            .into_iter()
            .map(|window| api::UsageWindow {
                label: window.label.clone(),
                left_percent: left_percent(window.used),
                resets_at: window.reset_ms(),
                refilled: snapshot.window_has_reset(window, now),
            })
            .collect(),
        extra: snapshot.credits.as_ref().map(account::Credits::summary),
        ..read
    }
}

/// How `session` goes on, if it waits for usage. `named` says whether the
/// phone may be told whose accounts the computer has.
pub(super) fn read_wait(
    control: &mut ControlClient,
    session: TerminalId,
    named: bool,
) -> Result<api::Reply, api::Error> {
    let wait = ask(control, session, None).map_err(not_done)??;
    Ok(reply(control, session, wait, named))
}

/// Has `session` go on, or stay stopped, as the person decided.
pub(super) fn change_wait(
    control: &mut ControlClient,
    session: TerminalId,
    change: LimitWaitChange,
) -> Result<api::Reply, api::Error> {
    let wait = ask(control, session, Some(change)).map_err(unconfirmed)??;
    // Only a phone that may start work gets here.
    Ok(reply(control, session, wait, true))
}

/// Why a conversation's change has no answer: its agent may have been asked to
/// go on.
fn unconfirmed(error: ControlError) -> api::Error {
    unanswered(error, |lost| {
        format!(
            "The computer didn't say whether it did that ({lost}). Look at the \
             chat's last messages before you ask again."
        )
    })
}

/// Why a change the daemon was asked for has no answer. One it refused, or
/// never read, wasn't made; any other may have been, which `unsure` says.
fn unanswered(error: ControlError, unsure: impl FnOnce(ControlError) -> String) -> api::Error {
    match error {
        error @ (ControlError::NotSent(_) | ControlError::Remote { .. }) => not_done(error),
        lost => self::error(api::ErrorCode::OutcomeUnknown, &unsure(lost)),
    }
}

/// The change the phone asked for.
pub(super) fn change(change: api::LimitWaitChange) -> Result<LimitWaitChange, api::Error> {
    match change {
        api::LimitWaitChange::Stop => Ok(LimitWaitChange::Stop),
        api::LimitWaitChange::Again => Ok(LimitWaitChange::Again),
        api::LimitWaitChange::Start => Ok(LimitWaitChange::Start),
        api::LimitWaitChange::Unknown => Err(bad_request(
            "This computer's cagents doesn't know that way of going on; update it.",
        )),
    }
}

/// The daemon's answer, or its refusal, apart from why it may not have
/// answered.
type Waits = Result<Option<LimitWaitView>, api::Error>;

fn ask(
    control: &mut ControlClient,
    session: TerminalId,
    change: Option<LimitWaitChange>,
) -> Result<Waits, ControlError> {
    let asked = control.limit_waits(LimitWaits {
        chats: vec![session],
        change,
    })?;
    Ok(match asked {
        Some(reply) => Ok(reply.waits.into_iter().find(|wait| wait.chat == session)),
        None => Err(error(
            api::ErrorCode::Unavailable,
            "Update cagents on this computer to do this.",
        )),
    })
}

fn reply(
    control: &mut ControlClient,
    session: TerminalId,
    wait: Option<LimitWaitView>,
    named: bool,
) -> api::Reply {
    let limit = wait.map(|wait| {
        // Only one that waits for any account speaks of all of them.
        let all_out = named
            && wait.state == LimitWaitState::Waiting
            && !wait.own
            && every_account_out(control, session);
        Box::new(api::LimitWait {
            all_out,
            ..limit_wait(wait, named)
        })
    });
    api::Reply {
        limit,
        ..api::Reply::default()
    }
}

/// Whether each account `session`'s provider has was read as out of usage.
/// Not, while the daemon can't say.
fn every_account_out(control: &mut ControlClient, session: TerminalId) -> bool {
    let provider = control.mobile_sessions().ok().and_then(|sessions| {
        sessions
            .into_iter()
            .find(|member| member.session.id == session)?
            .session
            .provider
    });
    provider
        .zip(Accounts::answered(control))
        .zip(now_ms())
        .is_some_and(|((provider, accounts), now)| all_out(&accounts, provider, now))
}

/// Whether each of `provider`'s accounts was read as out of usage at `now`:
/// one never read, or that couldn't be, may have some.
fn all_out(accounts: &Accounts, provider: Provider, now: u64) -> bool {
    let present = present(accounts, provider);
    !present.is_empty()
        && present.iter().all(|account| {
            let read = usage(provider, accounts.entries.get(&account.id()), now);
            read.state == api::AccountState::Limited
        })
}

fn limit_wait(wait: LimitWaitView, named: bool) -> api::LimitWait {
    api::LimitWait {
        state: match wait.state {
            LimitWaitState::Waiting => api::LimitWaitState::Waiting,
            LimitWaitState::Ended => api::LimitWaitState::Ended,
            LimitWaitState::Overdue => api::LimitWaitState::Overdue,
            LimitWaitState::Unsure => api::LimitWaitState::Unsure,
        },
        until: wait.until_ms,
        back: wait.back,
        own: wait.own,
        account: wait.account.filter(|_| named),
        all_out: false,
    }
}

fn now_ms() -> Option<u64> {
    cagents::chat::now_ms()
}

#[cfg(test)]
#[path = "usage_tests.rs"]
mod tests;
