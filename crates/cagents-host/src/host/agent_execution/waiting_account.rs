//! The account of an agent that was accepted but has yet to start, as one that
//! waits for an agent slot does for as long as it takes. It was chosen when
//! the agent was accepted, and is chosen again just before the agent starts
//! where its project was given another account since, or its own was removed
//! ([`AccountSelection::is_outdated`]).
//!
//! Every start of an agent without a conversation asks, rather than only the
//! one that takes the slot, so a daemon that ends in between changes nothing.
//!
//! The agent never gets more permission than it was accepted with. The mode it
//! was accepted in is kept as it is, and where the account's own settings
//! choose the mode, the agent doesn't start on one whose settings allow more.

use super::{
    SharedRegistry,
    account_selection::{AccountSelection, ReservationGuard, Routing, Work},
    starting,
};
use crate::{
    account::Account,
    agent::Provider,
    agent_execution::{Accepted, Spec, permission},
    chat::{self, draft_permission, managed_permission, permission_mode},
    host::state::SharedHost,
    model::{RunId, TerminalId},
    new_agents,
};
use std::{io, sync::Arc};

/// Gives the agent of `accepted`, whose run is unsent and which has no
/// conversation, the account it would get now, where the one it was accepted
/// with is outdated, and saves that. Returns what was accepted as it is now
/// saved, or `None` where nothing changed.
///
/// `refuse` ends the run for good, where the agent can't start as it was
/// accepted on the account it would get. Calls no provider.
pub(super) fn settle(
    host: &SharedHost,
    registry: &SharedRegistry,
    accepted: &Accepted,
    refuse: impl Fn(String) -> String,
) -> Result<Option<Accepted>, String> {
    let asked = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .agent_asked_without_account(&accepted.agent)?;
    let Some(asked) = asked else {
        return Ok(None);
    };
    let moved = choose(host, accepted.run.id, &accepted.agent.spec, &asked)
        .map_err(|error| refuse(format!("Not started: {error}")))?;
    let Some((spec, reservation)) = moved else {
        return Ok(None);
    };
    let settled = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .unstarted_agent_goes_to(accepted, &spec)?;
    reservation.bind(settled.run.id);
    Ok(Some(settled))
}

/// What `run` starts with instead of `spec`, which its agent was accepted with
/// for the request that `asked`, and the hold on its account. `None` where
/// `spec` stands.
fn choose(
    host: &SharedHost,
    run: RunId,
    spec: &Spec,
    asked: &Spec,
) -> Result<Option<(Spec, ReservationGuard)>, String> {
    let accounts = AccountSelection::current(host)?;
    if !accounts.is_outdated(spec) {
        return Ok(None);
    }
    let mut moved = Spec {
        account: None,
        ..spec.clone()
    };
    let reservations = Arc::clone(host.account_reservations());
    let mut routing = Routing::lock(&reservations);
    // The run's own hold must not count against the account it goes to.
    routing.forget_run(run);
    let accounts = accounts.with_load(host, &mut routing);
    let chosen = accounts.decide(&Work::Start(&moved))?;
    let account = chosen.account;
    let reservation = routing.reserve(
        &account,
        accounts.proposal().autonomous,
        accounts.now(),
        chosen.decision,
    );
    let name = accounts.label(&account).unwrap_or("another account");
    let before = spec
        .account
        .as_ref()
        .and_then(|id| accounts.account(spec.provider, id));
    keep_permission(spec, before.as_ref(), &account, name)?;
    let catalog = accounts.catalog(&account);
    if let Some(starting) = starting::Starting::accepted(spec, asked) {
        starting.settle(&mut moved, &account, catalog.as_ref())?;
    } else if let Some(model) = starting::not_offered(&moved, catalog.as_ref()) {
        return Err(format!(
            "it would now run on {name}, which doesn't offer the model {model}. Start it again with a model that account offers"
        ));
    }
    moved.account = Some(account.id());
    Ok(Some((moved, reservation)))
}

/// Refuses `account`, called `name`, for an agent accepted with `spec` where it
/// doesn't take the agent's permission mode, or where the agent has none of
/// its own and would be allowed more there than on `before`, the account it
/// leaves, which is `None` once that was removed.
fn keep_permission(
    spec: &Spec,
    before: Option<&Account>,
    account: &Account,
    name: &str,
) -> Result<(), String> {
    let provider = spec.provider;
    if let Some(mode) = &spec.permission_mode {
        // What forbids one of Codex's modes is the same for every account, so
        // its launch's own names for them need no translation here.
        let mut recipe = new_agents::policy_recipe(provider, &spec.target.directory);
        account.bind_home(&mut recipe)?;
        return if managed_permission::forbids_mode(&recipe, provider, mode) {
            Err(format!(
                "it would now run on {name}, which doesn't allow the permission mode {}. Start it again with another one",
                permission_mode::label(provider, mode)
            ))
        } else {
            Ok(())
        };
    }
    let mode = starts_in(spec, account)?;
    let kept =
        match before {
            Some(before) => {
                same_settings(before, account)
                    || starts_in(spec, before)?.zip(mode.as_deref()).is_some_and(
                        |(before, mode)| permission::allows_no_more(provider, &before, mode),
                    )
            }
            // What the removed account allowed can't be told any more, so only a
            // mode in which nothing is done unasked is sure to be within it.
            None => mode
                .as_deref()
                .is_some_and(|mode| permission::acts_unasked(provider, mode) == Some(false)),
        };
    if kept {
        return Ok(());
    }
    let mode = mode.map_or_else(
        || permission_mode::own(provider),
        |mode| permission_mode::label(provider, &mode).to_owned(),
    );
    Err(format!(
        "it would now run on {name}, whose settings start it in the permission mode {mode}, which may allow more than it was accepted with. Start it again and choose a permission mode"
    ))
}

/// The mode an agent started with `spec`, which names none, begins in on
/// `account`. `None` where that can't be told before its provider says.
fn starts_in(spec: &Spec, account: &Account) -> Result<Option<String>, String> {
    let provider = spec.provider;
    let recipe = chat::fresh_session(
        provider,
        TerminalId::new(),
        spec.target.directory.clone(),
        account,
    )?
    .launch
    .recipe;
    Ok(if provider != Provider::Antigravity {
        draft_permission::draft(&recipe, provider)
    } else if chat::antigravity_configured_bypass(&recipe) {
        Some(chat::ANTIGRAVITY_BYPASS.to_owned())
    } else {
        chat::acp_permission_mode(&recipe, provider)
    })
}

/// Whether Codex reads the same settings for both accounts, as accounts that
/// share this computer's do. They then start in the same mode also where
/// cagents can't tell which.
fn same_settings(one: &Account, other: &Account) -> bool {
    let settings = |account: &Account| {
        let home = account.home_directory(&|name| std::env::var(name).ok())?;
        match std::fs::read(home.join("config.toml")) {
            Ok(settings) => Some(Some(settings)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Some(None),
            Err(_) => None,
        }
    };
    one.provider == Provider::Codex
        && other.provider == Provider::Codex
        && settings(one).is_some_and(|found| settings(other) == Some(found))
}
