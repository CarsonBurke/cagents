//! Command launch selection uses ordinary account defaults and local evidence.
use std::collections::BTreeSet;

use super::super::agent_execution::account_selection::{
    AccountSelection, ReservationGuard, Routing, RoutingRefresh, Work,
};
use crate::{
    account::{
        Account, AccountId, forecasts,
        routing::{self, AdmissionBlock},
    },
    agent::{self, Provider},
    agent_execution::{Spec, Surface, Target, permission::Ceiling},
    commands::{
        AccountReset, Accounts, Definition, MAX_REFUSED_CANDIDATES, RefusalReason,
        RefusedCandidate, RoutingDecision, RoutingReason, RunError, Variant,
    },
    host::model::Cause,
};

/// Reads again the usage that could change which account [`select`] chooses.
/// The command starts on what an old reading says otherwise: on a default that
/// is still out, or nowhere because the others were last read too long ago.
/// Takes as long as the providers do, so run it outside control admission. Each
/// provider's accounts are read once, so many variants wait no longer than one.
pub(super) fn refresh(
    host: &crate::host::state::SharedHost,
    definition: &Definition,
    target: &Target,
    ceiling: Option<&Ceiling>,
) -> Result<(), RunError> {
    let mut read = Vec::new();
    for variant in &definition.variants {
        let Ok(spec) = spec_for(variant, target, ceiling) else {
            continue;
        };
        let look = || -> Result<(Option<RoutingRefresh>, bool), RunError> {
            let reservations = std::sync::Arc::clone(host.account_reservations());
            let accounts = AccountSelection::current(host).map_err(RunError::Unavailable)?;
            let accounts = accounts.with_load(host, &mut Routing::lock(&reservations));
            let placed = place(&accounts, &spec, &definition.accounts);
            let Some(first) = &placed.first else {
                return Ok((None, false));
            };
            let starts = placed.selected.is_some();
            let work = named(&accounts, &spec, first);
            let (model, effort) = (work.model.as_deref(), work.reasoning_effort.as_deref());
            let among = |among: &[Account]| {
                accounts.prepare_refresh_among(host, among, starts, model, effort)
            };
            let refresh = match &definition.accounts {
                Accounts::Pinned(_) => among(&placed.among),
                // The project's own account is the only one it may start on.
                Accounts::Auto
                    if !accounts.may_route(Some(&spec.target.repository), spec.provider) =>
                {
                    among(std::slice::from_ref(first))
                }
                Accounts::Auto if starts => accounts.prepare_refresh(host, first, model, effort),
                Accounts::Auto => among(&accounts.of(spec.provider).collect::<Vec<_>>()),
            };
            Ok((refresh, starts))
        };
        let (refresh, mut admitted) = look()?;
        if let Some(refresh) = refresh.filter(|_| !read.contains(&variant.provider)) {
            read.push(variant.provider);
            refresh
                .run(host)
                .map_err(|error| RunError::Unavailable(error.message))?;
            admitted = look()?.1;
        }
        // The variants after it are only for when this one can't start.
        if admitted {
            break;
        }
    }
    Ok(())
}

/// Where one variant goes, as far as the accounts' usage says.
#[derive(Default)]
struct Placed {
    selected: Option<routing::Selected>,
    /// The account that comes first for it, whether or not that can take it.
    first: Option<Account>,
    /// The accounts chosen for the command that this variant can use.
    among: Vec<Account>,
    /// Those that can't take it, with why; one that isn't there has no reason.
    refused: Vec<(Option<AccountId>, Option<AdmissionBlock>)>,
}

/// Finds an account with room for `spec` among those the command `allowed`:
/// the ones chosen for it, or any that cagents may choose for its project.
fn place(accounts: &AccountSelection, spec: &Spec, allowed: &Accounts) -> Placed {
    let mut placed = Placed::default();
    match allowed {
        Accounts::Pinned(pinned) => {
            for id in pinned.iter().filter(|id| of_provider(id, spec.provider)) {
                let asked = Spec {
                    account: Some(id.clone()),
                    ..spec.clone()
                };
                match accounts.select(&asked) {
                    Ok(account) => placed.among.push(account),
                    Err(_) => placed.refused.push((Some(id.clone()), None)),
                }
            }
            placed.first = placed.among.first().cloned();
            let mut open = Vec::new();
            // One that isn't the login it was chosen as, or is on a key now,
            // takes nothing over from the others until it is signed in to again.
            // Chosen alone it still runs.
            let alone = placed.among.len() == 1 && placed.refused.is_empty();
            let (replaced, chosen): (Vec<_>, Vec<_>) = placed
                .among
                .iter()
                .cloned()
                .partition(|account| !alone && accounts.replaced(account));
            placed.refused.extend(
                replaced
                    .iter()
                    .map(|account| (Some(account.id()), Some(AdmissionBlock::LoginNeeded))),
            );
            // An account that is out still shows that the model is offered, so
            // the others don't start without it. Why that one is out helps more
            // than that they lack the model, so it is recorded first.
            let lacks = accounts.lacking(&chosen, spec.model.as_deref());
            let mut lacking = Vec::new();
            for (account, lacks) in chosen.into_iter().zip(lacks) {
                if lacks {
                    lacking.push((Some(account.id()), Some(AdmissionBlock::ModelNotOffered)));
                } else if let Some(stop) = stop(accounts, spec, &account) {
                    placed.refused.push((Some(account.id()), Some(stop)));
                } else {
                    open.push(account);
                }
            }
            placed.refused.append(&mut lacking);
            placed.selected = accounts.decide_among(
                &open,
                spec.model.as_deref(),
                spec.reasoning_effort.as_deref(),
            );
        }
        Accounts::Auto => {
            let Ok(mut selected) = accounts.decide(&Work::Start(spec)) else {
                placed.refused.push((None, None));
                return placed;
            };
            placed.first = Some(selected.account.clone());
            let may_route = accounts.may_route(Some(&spec.target.repository), spec.provider);
            let mut left = BTreeSet::new();
            while let Some(stop) = stop(accounts, spec, &selected.account) {
                let id = selected.account.id();
                placed.refused.push((Some(id.clone()), Some(stop)));
                left.insert(id);
                let next = may_route
                    .then(|| {
                        // Without a model of the command's own, each account
                        // runs its own default, which `stop` goes by.
                        accounts.decide(&Work::GoOn {
                            provider: spec.provider,
                            left: &left,
                            model: spec.model.as_deref(),
                            reasoning_effort: spec.reasoning_effort.as_deref(),
                        })
                    })
                    .and_then(Result::ok);
                match next {
                    Some(next) => selected = next,
                    None => {
                        // The others say when the first of them is back.
                        if may_route {
                            for other in accounts.of(spec.provider) {
                                if !left.contains(&other.id())
                                    && let Some(stop) = self::stop(accounts, spec, &other)
                                {
                                    placed.refused.push((Some(other.id()), Some(stop)));
                                }
                            }
                        }
                        return placed;
                    }
                }
            }
            placed.selected = Some(selected);
        }
    }
    placed
}

fn of_provider(id: &AccountId, provider: Provider) -> bool {
    id.as_str()
        .split_once('/')
        .is_some_and(|(prefix, _)| prefix == provider.executable())
}

/// `spec` with the model it runs on under `account`, whose own allowance can be
/// used up, where it names none.
fn named(accounts: &AccountSelection, spec: &Spec, account: &Account) -> Spec {
    Spec {
        model: spec
            .model
            .clone()
            .or_else(|| accounts.default_model(account, &spec.target.directory)),
        ..spec.clone()
    }
}

/// Why `account` can't take the command: its usage says so now, or said so when
/// it was last read and nothing says that it can since, or it would be paid for
/// on top of its plan, which nobody chose.
fn stop(accounts: &AccountSelection, spec: &Spec, account: &Account) -> Option<AdmissionBlock> {
    let work = named(accounts, spec, account);
    let (model, effort) = (work.model.as_deref(), work.reasoning_effort.as_deref());
    let out = || AdmissionBlock::Exhausted {
        reset_ms: accounts.back(account, model, effort),
    };
    match accounts.block(&work, account) {
        // Its model's own allowance can be back later than the account is.
        Some(AdmissionBlock::Exhausted { .. }) if account.provider != Provider::Antigravity => {
            Some(out())
        }
        Some(block) => Some(block),
        None if accounts.refuses(account, model, effort) || accounts.past_its_plan(account) => {
            Some(out())
        }
        None => accounts
            .stopped_when_read(account, model, effort)
            .map(|cause| match cause {
                Cause::SignIn => AdmissionBlock::LoginNeeded,
                Cause::Usage | Cause::Start | Cause::Capacity | Cause::Connection => out(),
            }),
    }
}

/// Chooses the command's account and reserves it for the launch, which the
/// caller hands to the accepted run.
pub(super) fn select(
    host: &crate::host::state::SharedHost,
    definition: &Definition,
    target: &Target,
    ceiling: Option<&Ceiling>,
    override_account: Option<&AccountId>,
) -> Result<(Spec, RoutingDecision, Option<String>, ReservationGuard), RunError> {
    let reservations = std::sync::Arc::clone(host.account_reservations());
    let accounts = AccountSelection::current(host).map_err(RunError::Unavailable)?;
    let mut routing = Routing::lock(&reservations);
    let accounts = accounts.with_load(host, &mut routing);
    let Selection {
        spec,
        decision,
        unlisted,
        forecast,
    } = select_from(definition, target, ceiling, override_account, &accounts)?;
    let account = accounts.select(&spec).map_err(RunError::Unavailable)?;
    crate::host::account_lifecycle::admit_agent(host, &account)
        .map_err(|error| RunError::Unavailable(error.message))?;
    let reservation = routing.reserve(
        &account,
        accounts.proposal().autonomous,
        accounts.now(),
        forecast,
    );
    Ok((spec, decision, unlisted, reservation))
}

/// What is said of the model or effort of an agent that a command goes on in,
/// where its account doesn't list that.
pub(super) fn unlisted(host: &crate::host::state::SharedHost, spec: &Spec) -> Option<String> {
    let accounts = AccountSelection::current(host).ok()?;
    let account = accounts.account(spec.provider, spec.account.as_ref()?)?;
    accounts.unlisted(
        &account,
        spec.model.as_deref(),
        spec.reasoning_effort.as_deref(),
    )
}

/// The command's launch settings and account, and how they were chosen.
#[derive(Debug, PartialEq)]
struct Selection {
    /// Names the chosen account.
    spec: Spec,
    decision: RoutingDecision,
    /// What is said of its model or effort where the account doesn't list it.
    unlisted: Option<String>,
    /// What automatic routing expected of the accounts it compared.
    forecast: Option<forecasts::Decision>,
}

fn select_from(
    definition: &Definition,
    target: &Target,
    ceiling: Option<&Ceiling>,
    override_account: Option<&AccountId>,
    accounts: &AccountSelection,
) -> Result<Selection, RunError> {
    if let Some(account) = override_account {
        account
            .as_str()
            .parse::<AccountId>()
            .map_err(RunError::InvalidRequest)?;
        if let Accounts::Pinned(pinned) = &definition.accounts
            && !pinned.contains(account)
        {
            return Err(RunError::NoEligibleAccount { earliest: None });
        }
    }

    let mut refusals = Refusals::default();
    for (variant_index, variant) in definition.variants.iter().enumerate() {
        let variant_index = variant_index as u32;
        let provider = variant.provider;
        let usable = match (override_account, &definition.accounts) {
            (Some(account), _) => of_provider(account, provider),
            (None, Accounts::Auto) => true,
            (None, Accounts::Pinned(pinned)) => pinned.iter().any(|id| of_provider(id, provider)),
        };
        if !usable {
            continue;
        }

        let mut spec = match spec_for(variant, target, ceiling) {
            Ok(spec) => spec,
            Err(error) => {
                let reason = if matches!(error, RunError::ModelNotOffered { .. }) {
                    RefusalReason::ModelNotOffered
                } else {
                    RefusalReason::PermissionDenied
                };
                refusals.push(provider, override_account.cloned(), variant_index, reason);
                refusals.first.get_or_insert(error);
                continue;
            }
        };
        let placed = match override_account {
            Some(id) => {
                spec.account = Some(id.clone());
                chosen(accounts, &spec)
            }
            None => place(accounts, &spec, &definition.accounts),
        };
        for (account, block) in placed.refused {
            refusals.stopped(&spec, account, variant_index, block);
        }
        let Some(routing::Selected {
            account,
            score,
            decision: forecast,
        }) = placed.selected
        else {
            continue;
        };
        let id = account.id();
        spec.account = Some(id.clone());
        let unlisted = accounts.unlisted(
            &account,
            spec.model.as_deref(),
            spec.reasoning_effort.as_deref(),
        );
        let decision = RoutingDecision {
            provider,
            account: id,
            model: spec.model.clone(),
            effort: spec.reasoning_effort.clone(),
            variant_index,
            window: score.as_ref().map(|score| score.window),
            reason: match (override_account, &score) {
                (Some(_), _) => RoutingReason::UserOverride,
                (None, Some(score)) => RoutingReason::capacity(score),
                (None, None) => RoutingReason::SelectedAccount,
            },
            refused: refusals.candidates,
        };
        return Ok(Selection {
            spec,
            decision,
            unlisted,
            forecast,
        });
    }
    Err(refusals.error())
}

/// Places `spec` on the account someone named for this run, which it goes on
/// even where that is used up.
fn chosen(accounts: &AccountSelection, spec: &Spec) -> Placed {
    let Ok(selected) = accounts.decide(&Work::Start(spec)) else {
        return Placed {
            refused: vec![(spec.account.clone(), None)],
            ..Placed::default()
        };
    };
    match accounts.block(spec, &selected.account) {
        None | Some(AdmissionBlock::Exhausted { .. }) => Placed {
            selected: Some(selected),
            ..Placed::default()
        },
        block => Placed {
            refused: vec![(spec.account.clone(), block)],
            ..Placed::default()
        },
    }
}

#[derive(Default)]
struct Refusals {
    candidates: Vec<RefusedCandidate>,
    first: Option<RunError>,
    limited: bool,
    earliest: Option<AccountReset>,
}

impl Refusals {
    fn push(
        &mut self,
        provider: Provider,
        account: Option<AccountId>,
        variant_index: u32,
        reason: RefusalReason,
    ) {
        if self.candidates.len() < MAX_REFUSED_CANDIDATES {
            self.candidates.push(RefusedCandidate {
                provider,
                account,
                variant_index,
                reason,
            });
        }
    }

    /// Records why `account` can't take `spec`, or that it isn't there.
    fn stopped(
        &mut self,
        spec: &Spec,
        account: Option<AccountId>,
        variant_index: u32,
        block: Option<AdmissionBlock>,
    ) {
        let provider = spec.provider;
        let reason = match block {
            None => RefusalReason::AccountUnavailable,
            Some(AdmissionBlock::LoginNeeded) => {
                self.first.get_or_insert_with(|| RunError::LoginNeeded {
                    provider,
                    account: account.clone(),
                });
                RefusalReason::LoginNeeded
            }
            Some(AdmissionBlock::ModelNotOffered) => {
                if let Some(model) = &spec.model {
                    self.first.get_or_insert_with(|| RunError::ModelNotOffered {
                        provider,
                        model: model.clone(),
                    });
                }
                RefusalReason::ModelNotOffered
            }
            Some(AdmissionBlock::Exhausted { reset_ms }) => {
                self.limited = true;
                if let (Some(reset_ms), Some(account)) = (reset_ms, &account)
                    && self
                        .earliest
                        .as_ref()
                        .is_none_or(|best| reset_ms < best.reset_ms)
                {
                    self.earliest = Some(AccountReset {
                        provider,
                        account: account.clone(),
                        reset_ms,
                    });
                }
                RefusalReason::Limited { reset_ms }
            }
        };
        self.push(provider, account, variant_index, reason);
    }

    fn error(self) -> RunError {
        if self.limited {
            return RunError::NoEligibleAccount {
                earliest: self.earliest,
            };
        }
        self.first
            .unwrap_or(RunError::NoEligibleAccount { earliest: None })
    }
}

fn spec_for(
    variant: &Variant,
    target: &Target,
    ceiling: Option<&Ceiling>,
) -> Result<Spec, RunError> {
    if let (Provider::Muse, Some(model)) = (variant.provider, &variant.model)
        && !agent::muse_offers_model(model)
    {
        return Err(RunError::ModelNotOffered {
            provider: variant.provider,
            model: model.clone(),
        });
    }
    let permission_mode = match ceiling {
        Some(ceiling) => Some(
            ceiling
                .child(variant.provider, variant.permission_mode.as_deref())
                .map_err(RunError::PermissionDenied)?,
        ),
        None => variant.permission_mode.clone(),
    };
    Ok(Spec {
        provider: variant.provider,
        account: None,
        target: target.clone(),
        surface: Surface::Chat,
        model: variant.model.clone(),
        reasoning_effort: variant.reasoning_effort.clone(),
        permission_mode,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        account::{UsageSnapshot, UsageStatus, UsageWindow, WindowKind, cache, registry},
        commands::{Accepts, Session},
    };
    use std::path::Path;
    use uuid::Uuid;

    const NOW: u64 = 2_000_000;

    fn variant(provider: Provider, permission_mode: Option<&str>) -> Variant {
        Variant {
            provider,
            model: None,
            reasoning_effort: None,
            permission_mode: permission_mode.map(str::to_owned),
        }
    }

    fn target() -> Target {
        Target {
            repository: "/work/project".into(),
            directory: "/work/project".into(),
            placement: None,
        }
    }

    fn definition(variants: Vec<Variant>, accounts: Accounts) -> Definition {
        Definition {
            name: "Fixture".into(),
            description: String::new(),
            accepts: Accepts::Nothing,
            prompt: "Review the work".into(),
            input_label: None,
            variants,
            accounts,
            session: Session::Foreground,
        }
    }

    fn linked(store: &registry::Store, root: &Path, provider: Provider, key: u128) -> Account {
        let key = Uuid::from_u128(key);
        let home = root.join(key.to_string());
        std::fs::create_dir(&home).unwrap();
        let (_, result) = store
            .update(|registry| registry.link(provider, key, home.clone(), None, None, NOW))
            .unwrap();
        assert_eq!(result.unwrap(), key);
        Account::linked(provider, key, home)
    }

    fn remember(cache: &cache::Cache, account: &Account, snapshot: UsageSnapshot) {
        cache
            .store(
                &account.cache_key().unwrap(),
                cache::Entry {
                    identity: None,
                    snapshot,
                    inventory_observed_at: None,
                },
            )
            .unwrap();
    }

    /// `account` was found at `now` to offer `models`, each at `efforts`.
    fn lists(cache: &cache::Cache, account: &Account, models: &[&str], efforts: &[&str], now: u64) {
        let catalog = cache::Catalog {
            models: models
                .iter()
                .map(|id| crate::chat::Model {
                    id: (*id).into(),
                    label: (*id).into(),
                    reasoning: efforts.iter().map(|effort| (*effort).into()).collect(),
                })
                .collect(),
            observed_at: now,
            default_model: None,
            reasoning_defaults: Default::default(),
            effort_descriptions: Default::default(),
        };
        cache
            .store_account_catalog(
                &account.cache_key().unwrap(),
                account.provider,
                None,
                cache::CatalogObservation {
                    probed: true,
                    ..catalog.into()
                },
            )
            .unwrap();
    }

    /// The account a run goes to may not list its effort, whether someone
    /// chose that account or Auto did.
    #[test]
    fn a_command_says_when_its_account_does_not_list_its_effort() {
        let fixture = crate::fixture_tempdir().unwrap();
        let store = registry::Store::at(fixture.path().join("registry"));
        let cache = cache::Cache::at(fixture.path().join("cache"));
        let lists_it = linked(&store, fixture.path(), Provider::Codex, 1);
        let lacks_it = linked(&store, fixture.path(), Provider::Codex, 2);
        let unread = linked(&store, fixture.path(), Provider::Codex, 3);
        let target = target();
        store
            .update(|registry| registry.set_project_default(&target.repository, &lacks_it))
            .unwrap();
        let now = crate::chat::now_ms().unwrap();
        lists(&cache, &lists_it, &["gpt"], &["low", "high"], now);
        lists(&cache, &lacks_it, &["gpt"], &["low", "medium"], now);
        let accounts = AccountSelection::load(store, None, Some(cache), now).unwrap();
        let mut command = definition(vec![variant(Provider::Codex, None)], Accounts::Auto);
        command.variants[0].model = Some("gpt".into());
        command.variants[0].reasoning_effort = Some("high".into());
        let said = |command: &Definition| {
            let chosen = select_from(command, &target, None, None, &accounts).unwrap();
            (chosen.decision.account, chosen.unlisted)
        };
        let note = Some(
            "Codex doesn't list high effort for gpt, so the agent may run at another. It lists: low, medium."
                .to_owned(),
        );
        assert_eq!(said(&command), (lacks_it.id(), note.clone()));
        for (account, note) in [(&lacks_it, note), (&lists_it, None), (&unread, None)] {
            command.accounts = Accounts::Pinned(vec![account.id()]);
            assert_eq!(said(&command), (account.id(), note));
        }
    }

    #[test]
    fn auto_uses_existing_project_default_and_skips_a_known_login_failure() {
        let fixture = crate::fixture_tempdir().unwrap();
        let store = registry::Store::at(fixture.path().join("registry"));
        let cache = cache::Cache::at(fixture.path().join("cache"));
        let target = target();
        let claude = linked(&store, fixture.path(), Provider::Claude, 1);
        let codex = linked(&store, fixture.path(), Provider::Codex, 2);
        store
            .update(|registry| {
                registry.set_project_default(&target.repository, &claude);
                registry.set_project_default(&target.repository, &codex);
            })
            .unwrap();
        remember(
            &cache,
            &claude,
            UsageSnapshot::state(UsageStatus::NeedsLogin, "Fixture signed out", NOW),
        );

        let mut definition = definition(
            vec![
                variant(Provider::Claude, None),
                variant(Provider::Codex, None),
            ],
            Accounts::Auto,
        );
        definition.variants[1].reasoning_effort = Some("medium".into());
        let accounts = AccountSelection::load(store, None, Some(cache), NOW).unwrap();
        let Selection { spec, decision, .. } =
            select_from(&definition, &target, None, None, &accounts).unwrap();
        assert_eq!(spec.provider, Provider::Codex);
        assert_eq!(spec.account, Some(codex.id()));
        assert_eq!(decision.account, codex.id());
        assert_eq!(decision.reason, RoutingReason::SelectedAccount);
        assert_eq!(decision.effort.as_deref(), Some("medium"));
        assert_eq!(decision.variant_index, 1);
        assert_eq!(decision.window, None);
        assert_eq!(
            decision.refused,
            vec![RefusedCandidate {
                provider: Provider::Claude,
                account: Some(claude.id()),
                variant_index: 0,
                reason: RefusalReason::LoginNeeded,
            }]
        );

        let account = claude.id();
        assert_eq!(
            select_from(&definition, &target, None, Some(&account), &accounts),
            Err(RunError::LoginNeeded {
                provider: Provider::Claude,
                account: Some(account),
            })
        );
        definition.variants.truncate(1);
        assert_eq!(
            select_from(&definition, &target, None, None, &accounts),
            Err(RunError::LoginNeeded {
                provider: Provider::Claude,
                account: Some(claude.id()),
            })
        );
    }

    #[test]
    fn automatic_routing_among_measured_accounts_carries_its_forecast() {
        let fixture = crate::fixture_tempdir().unwrap();
        let store = registry::Store::at(fixture.path().join("registry"));
        let cache = cache::Cache::at(fixture.path().join("cache"));
        let accounts: Vec<Account> = (1..=2)
            .map(|key| linked(&store, fixture.path(), Provider::Codex, key))
            .collect();
        for (index, account) in accounts.iter().enumerate() {
            cache
                .store(
                    &account.cache_key().unwrap(),
                    cache::Entry {
                        identity: Some(crate::account::Identity {
                            email: Some(format!("{index}@example.invalid")),
                            ..Default::default()
                        }),
                        snapshot: UsageSnapshot {
                            windows: vec![UsageWindow {
                                key: "weekly".into(),
                                kind: WindowKind::Weekly,
                                label: "Weekly".into(),
                                used: 0.3 + 0.2 * index as f32,
                                resets_at: Some((NOW / 1_000 + 86_400) as i64),
                                span_secs: Some(7 * 86_400),
                                binding: false,
                            }],
                            ..UsageSnapshot::state(UsageStatus::Ok, "", NOW)
                        },
                        inventory_observed_at: None,
                    },
                )
                .unwrap();
        }
        let selection = AccountSelection::load(store, None, Some(cache), NOW).unwrap();
        let definition = definition(vec![variant(Provider::Codex, None)], Accounts::Auto);
        let Selection { spec, forecast, .. } =
            select_from(&definition, &target(), None, None, &selection).unwrap();
        let forecast = forecast.expect("routed among measured accounts");
        let keys = |chosen: bool| {
            forecast
                .accounts
                .iter()
                .filter(|prediction| prediction.chosen == chosen)
                .map(|prediction| prediction.key.clone())
                .collect::<Vec<_>>()
        };
        let chosen = accounts
            .iter()
            .find(|account| Some(account.id()) == spec.account)
            .unwrap();
        assert_eq!(keys(true), [chosen.cache_key().unwrap()]);
        assert_eq!(keys(false).len(), 1);

        // An account named by the caller is not routed, and forecasts nothing.
        let forced = accounts[0].id();
        let Selection { forecast, .. } =
            select_from(&definition, &target(), None, Some(&forced), &selection).unwrap();
        assert_eq!(forecast, None);
    }

    #[test]
    fn pins_stay_within_the_list_and_known_limits_supply_a_retry_time() {
        let fixture = crate::fixture_tempdir().unwrap();
        let store = registry::Store::at(fixture.path().join("registry"));
        let cache = cache::Cache::at(fixture.path().join("cache"));
        let claude = linked(&store, fixture.path(), Provider::Claude, 1);
        let omitted = linked(&store, fixture.path(), Provider::Claude, 2);
        let codex = linked(&store, fixture.path(), Provider::Codex, 3);
        let limited = |reset_seconds| UsageSnapshot {
            windows: vec![UsageWindow {
                key: "weekly".into(),
                kind: WindowKind::Weekly,
                label: "Weekly".into(),
                used: 1.0,
                resets_at: Some(reset_seconds),
                span_secs: None,
                binding: false,
            }],
            ..UsageSnapshot::state(UsageStatus::Limited, "Fixture limited", NOW)
        };
        remember(&cache, &claude, limited(2_050));
        remember(&cache, &codex, limited(2_010));
        let stale = AccountSelection::load(
            store.clone(),
            None,
            Some(cache.clone()),
            NOW + 2 * 60 * 60 * 1_000,
        )
        .unwrap();
        let accounts = AccountSelection::load(store, None, Some(cache), NOW).unwrap();
        let mut definition = definition(
            vec![
                variant(Provider::Claude, None),
                variant(Provider::Codex, None),
            ],
            Accounts::Pinned(vec![codex.id(), claude.id()]),
        );

        assert_eq!(
            select_from(&definition, &target(), None, None, &accounts),
            Err(RunError::NoEligibleAccount {
                earliest: Some(AccountReset {
                    provider: Provider::Codex,
                    account: codex.id(),
                    reset_ms: 2_010_000,
                }),
            })
        );
        let forced = codex.id();
        let Selection { spec, decision, .. } =
            select_from(&definition, &target(), None, Some(&forced), &accounts).unwrap();
        assert_eq!(spec.account.as_ref(), Some(&forced));
        assert_eq!(decision.account, forced);
        assert_eq!(decision.reason, RoutingReason::UserOverride);
        assert!(decision.refused.is_empty());
        let outside_pin = omitted.id();
        assert_eq!(
            select_from(&definition, &target(), None, Some(&outside_pin), &accounts),
            Err(RunError::NoEligibleAccount { earliest: None })
        );
        let Selection { spec, .. } =
            select_from(&definition, &target(), None, None, &stale).unwrap();
        assert_eq!(
            spec.account,
            Some(claude.id()),
            "stale evidence does not refuse"
        );

        definition.accounts = Accounts::Pinned(vec![codex.id(), omitted.id()]);
        let Selection { spec, .. } =
            select_from(&definition, &target(), None, None, &accounts).unwrap();
        assert_eq!(spec.account, Some(omitted.id()));
        definition.accounts = Accounts::Pinned(vec![
            "claude/00000000-0000-0000-0000-000000000004"
                .parse()
                .unwrap(),
        ]);
        assert_eq!(
            select_from(&definition, &target(), None, None, &accounts),
            Err(RunError::NoEligibleAccount { earliest: None })
        );
    }

    /// `account` reported `status` at `at`, a day before its allowance is back,
    /// with `used` of it spent and `own` of what one model, Fable or Spark, has.
    fn measured(
        cache: &cache::Cache,
        account: &Account,
        status: UsageStatus,
        used: f32,
        own: f32,
        at: u64,
    ) {
        let (whole, scoped) = match account.provider {
            Provider::Claude => ("weekly_all", "weekly_scoped:fable"),
            _ => ("codex:secondary", "spark:secondary"),
        };
        let weekly = |key: &str, kind, used| UsageWindow {
            key: key.into(),
            kind,
            label: "Weekly".into(),
            used,
            resets_at: Some((at / 1_000 + 86_400) as i64),
            span_secs: Some(7 * 86_400),
            binding: false,
        };
        cache
            .store(
                &account.cache_key().unwrap(),
                cache::Entry {
                    // Work moves only to an account that said who is signed in.
                    identity: Some(crate::account::Identity::default()),
                    snapshot: UsageSnapshot {
                        windows: vec![
                            weekly(whole, WindowKind::Weekly, used),
                            weekly(scoped, WindowKind::Scoped, own),
                        ],
                        ..UsageSnapshot::state(status, "", at)
                    },
                    inventory_observed_at: None,
                },
            )
            .unwrap();
    }

    #[test]
    fn a_command_on_chosen_accounts_starts_where_there_is_room() {
        let fixture = crate::fixture_tempdir().unwrap();
        let store = registry::Store::at(fixture.path().join("registry"));
        let first = linked(&store, fixture.path(), Provider::Codex, 1);
        let second = linked(&store, fixture.path(), Provider::Codex, 2);
        // Has the most room of all, and wasn't chosen for the command.
        let unchosen = linked(&store, fixture.path(), Provider::Codex, 3);
        let now = NOW + 24 * 60 * 60 * 1_000;
        let mut command = definition(
            vec![variant(Provider::Codex, None)],
            Accounts::Pinned(vec![first.id(), second.id()]),
        );
        command.variants[0].model = Some("gpt-5.3-codex-spark".into());
        // Each case has a cache of its own, which otherwise keeps the newest
        // reading of an account.
        let run = |case: usize, one: (UsageStatus, f32, f32, u64), two| {
            let cache = cache::Cache::at(fixture.path().join(format!("cache-{case}")));
            for (account, (status, used, spark, at)) in [
                (&first, one),
                (&second, two),
                (&unchosen, (UsageStatus::Ok, 0.0, 0.0, now)),
            ] {
                measured(&cache, account, status, used, spark, at);
            }
            let accounts = AccountSelection::load(store.clone(), None, Some(cache), now).unwrap();
            select_from(&command, &target(), None, None, &accounts)
        };
        let hour = 60 * 60 * 1_000;
        for (case, (one, why)) in [
            ((UsageStatus::Ok, 0.1, 1.0, now), "its model is used up"),
            (
                (UsageStatus::Limited, 1.0, 0.0, now - hour),
                "it was used up an hour ago and isn't back",
            ),
            ((UsageStatus::Ok, 0.97, 0.0, now), "it has less room"),
            ((UsageStatus::Ok, 1.0, 0.0, now), "it would be paid for"),
        ]
        .into_iter()
        .enumerate()
        {
            let chosen = run(case, one, (UsageStatus::Ok, 0.3, 0.3, now)).unwrap();
            assert_eq!(chosen.spec.account, Some(second.id()), "{why}");
        }

        // With neither open, the command says when the first is back rather
        // than starting on an account it wasn't given.
        let neither = run(
            4,
            (UsageStatus::Ok, 0.1, 1.0, now),
            (UsageStatus::Ok, 1.0, 0.0, now - 60_000),
        );
        assert_eq!(
            neither,
            Err(RunError::NoEligibleAccount {
                earliest: Some(AccountReset {
                    provider: Provider::Codex,
                    account: second.id(),
                    reset_ms: now - 60_000 + 24 * hour,
                }),
            })
        );
    }

    /// Someone chose three logins. One's home is on an API key since and one's
    /// on another login, which the command doesn't turn to when the first is
    /// used up.
    #[test]
    fn a_command_does_not_move_to_a_replaced_login() {
        let fixture = crate::fixture_tempdir().unwrap();
        let store = registry::Store::at(fixture.path().join("registry"));
        let cache = cache::Cache::at(fixture.path().join("cache"));
        let login = linked(&store, fixture.path(), Provider::Codex, 1);
        let key = linked(&store, fixture.path(), Provider::Codex, 2);
        let another = linked(&store, fixture.path(), Provider::Codex, 3);
        let email = |email: &str| crate::account::Identity {
            email: Some(email.into()),
            ..Default::default()
        };
        for (account, added_as) in [(&key, "one@example.com"), (&another, "two@example.com")] {
            store
                .update(|registry| {
                    registry.observe_identity(account.registry_key().unwrap(), &email(added_as))
                })
                .unwrap();
        }
        measured(&cache, &login, UsageStatus::Ok, 0.2, 1.0, NOW);
        cache
            .store(
                &another.cache_key().unwrap(),
                cache::Entry {
                    identity: Some(email("someone.else@example.com")),
                    snapshot: UsageSnapshot {
                        ordinary_usage_allowed: Some(true),
                        ..UsageSnapshot::state(UsageStatus::Ok, "", NOW)
                    },
                    inventory_observed_at: None,
                },
            )
            .unwrap();
        cache
            .store(
                &key.cache_key().unwrap(),
                cache::Entry {
                    identity: Some(crate::account::Identity::default()),
                    snapshot: UsageSnapshot::state(UsageStatus::Unavailable, "", NOW),
                    inventory_observed_at: None,
                },
            )
            .unwrap();
        let accounts = AccountSelection::load(store, None, Some(cache), NOW).unwrap();
        let run = |pinned: Vec<AccountId>| {
            let mut command = definition(
                vec![variant(Provider::Codex, None)],
                Accounts::Pinned(pinned),
            );
            command.variants[0].model = Some("gpt-5.3-codex-spark".into());
            select_from(&command, &target(), None, None, &accounts)
        };
        for replaced in [&key, &another] {
            assert!(matches!(
                run(vec![login.id(), replaced.id()]),
                Err(RunError::NoEligibleAccount { .. })
            ));
            // Chosen alone, it is what the command was given.
            let alone = run(vec![replaced.id()]).unwrap();
            assert_eq!(alone.spec.account, Some(replaced.id()));
        }
        // Neither stands in for the other: one of them is billed for each use.
        assert_eq!(
            run(vec![another.id(), key.id()]),
            Err(RunError::LoginNeeded {
                provider: Provider::Codex,
                account: Some(another.id()),
            })
        );
    }

    /// Only the account that is out lists the command's model. The other one
    /// has room but would refuse it.
    #[test]
    fn a_command_does_not_start_on_a_chosen_account_without_its_model() {
        let fixture = crate::fixture_tempdir().unwrap();
        let store = registry::Store::at(fixture.path().join("registry"));
        let cache = cache::Cache::at(fixture.path().join("cache"));
        let lists_it = linked(&store, fixture.path(), Provider::Claude, 1);
        let lacks_it = linked(&store, fixture.path(), Provider::Claude, 2);
        // The cache drops a list as old as `NOW`. Resets are in whole seconds.
        let now = crate::chat::now_ms().unwrap() / 1_000 * 1_000;
        measured(&cache, &lists_it, UsageStatus::Ok, 0.2, 1.0, now);
        measured(&cache, &lacks_it, UsageStatus::Ok, 0.2, 0.0, now);
        for (account, models) in [
            (&lists_it, &["fable", "sonnet"][..]),
            (&lacks_it, &["sonnet"][..]),
        ] {
            lists(&cache, account, models, &[], now);
        }
        let accounts = AccountSelection::load(store, None, Some(cache), now).unwrap();
        let mut command = definition(
            vec![
                variant(Provider::Claude, None),
                variant(Provider::Claude, None),
            ],
            Accounts::Pinned(vec![lacks_it.id(), lists_it.id()]),
        );
        command.variants[0].model = Some("fable".into());
        command.variants[1].model = Some("sonnet".into());
        let Selection { spec, decision, .. } =
            select_from(&command, &target(), None, None, &accounts).unwrap();
        assert_eq!(spec.model.as_deref(), Some("sonnet"));
        let reset_ms = now + 86_400_000;
        let refused: Vec<_> = decision
            .refused
            .into_iter()
            .map(|refused| (refused.account, refused.reason))
            .collect();
        assert_eq!(
            refused,
            [
                (
                    Some(lists_it.id()),
                    RefusalReason::Limited {
                        reset_ms: Some(reset_ms),
                    },
                ),
                (Some(lacks_it.id()), RefusalReason::ModelNotOffered),
            ]
        );

        command.variants.truncate(1);
        assert_eq!(
            select_from(&command, &target(), None, None, &accounts),
            Err(RunError::NoEligibleAccount {
                earliest: Some(AccountReset {
                    provider: Provider::Claude,
                    account: lists_it.id(),
                    reset_ms,
                }),
            })
        );
    }

    /// The default account's own model is Fable, which both have used up. The
    /// command names no model, so on the other account it runs that one's.
    #[test]
    fn automatic_moves_a_command_off_a_default_whose_model_is_used_up() {
        let fixture = crate::fixture_tempdir().unwrap();
        let store = registry::Store::at(fixture.path().join("registry"));
        let cache = cache::Cache::at(fixture.path().join("cache"));
        let default = linked(&store, fixture.path(), Provider::Claude, 1);
        let other = linked(&store, fixture.path(), Provider::Claude, 2);
        store
            .update(|registry| registry.set_default(&default))
            .unwrap();
        for (account, model) in [(&default, "fable"), (&other, "sonnet")] {
            std::fs::write(
                account.resolved_home().unwrap().join("settings.json"),
                format!(r#"{{"model":"{model}"}}"#),
            )
            .unwrap();
            measured(&cache, account, UsageStatus::Ok, 0.2, 1.0, NOW);
        }
        let accounts = AccountSelection::load(store, None, Some(cache), NOW).unwrap();
        let command = definition(vec![variant(Provider::Claude, None)], Accounts::Auto);
        let Selection { spec, decision, .. } =
            select_from(&command, &target(), None, None, &accounts).unwrap();
        assert_eq!(spec.account, Some(other.id()));
        assert_eq!(spec.model, None);
        assert_eq!(
            decision.refused,
            [RefusedCandidate {
                provider: Provider::Claude,
                account: Some(default.id()),
                variant_index: 0,
                reason: RefusalReason::Limited {
                    reset_ms: Some(NOW + 86_400_000),
                },
            }]
        );
    }

    #[test]
    fn a_variant_whose_model_is_used_up_everywhere_gives_way_to_the_next() {
        let fixture = crate::fixture_tempdir().unwrap();
        let store = registry::Store::at(fixture.path().join("registry"));
        let cache = cache::Cache::at(fixture.path().join("cache"));
        let first = linked(&store, fixture.path(), Provider::Codex, 1);
        let second = linked(&store, fixture.path(), Provider::Codex, 2);
        store
            .update(|registry| registry.set_default(&first))
            .unwrap();
        for account in [&first, &second] {
            measured(&cache, account, UsageStatus::Ok, 0.2, 1.0, NOW);
        }
        let accounts = AccountSelection::load(store, None, Some(cache), NOW).unwrap();
        for allowed in [
            Accounts::Auto,
            Accounts::Pinned(vec![first.id(), second.id()]),
        ] {
            let mut command = definition(
                vec![
                    variant(Provider::Codex, None),
                    variant(Provider::Codex, None),
                ],
                allowed.clone(),
            );
            command.variants[0].model = Some("gpt-5.3-codex-spark".into());
            command.variants[1].model = Some("gpt-5.5".into());
            let Selection { spec, decision, .. } =
                select_from(&command, &target(), None, None, &accounts).unwrap();
            assert_eq!(spec.model.as_deref(), Some("gpt-5.5"), "{allowed:?}");
            assert_eq!(decision.variant_index, 1, "{allowed:?}");
            let refused: Vec<_> = decision
                .refused
                .iter()
                .map(|refused| (refused.account.clone(), refused.variant_index))
                .collect();
            assert_eq!(
                refused,
                [(Some(first.id()), 0), (Some(second.id()), 0)],
                "{allowed:?}"
            );
        }
    }

    #[test]
    fn command_variants_cannot_raise_the_callers_ceiling() {
        let fixture = crate::fixture_tempdir().unwrap();
        let store = registry::Store::at(fixture.path().join("registry"));
        let accounts = AccountSelection::load(store, None, None, NOW).unwrap();
        let definition = definition(
            vec![
                variant(Provider::Claude, Some("bypassPermissions")),
                variant(Provider::Muse, None),
            ],
            Accounts::Auto,
        );
        let ceiling = Ceiling::confirmed(Provider::Claude, Some("default"));
        let Selection { spec, decision, .. } =
            select_from(&definition, &target(), Some(&ceiling), None, &accounts).unwrap();
        assert_eq!(spec.provider, Provider::Muse);
        assert_eq!(
            decision.refused,
            vec![RefusedCandidate {
                provider: Provider::Claude,
                account: None,
                variant_index: 0,
                reason: RefusalReason::PermissionDenied,
            }]
        );
        assert_eq!(spec.permission_mode.as_deref(), Some("manual"));
        let forced = "claude/system".parse().unwrap();
        assert!(matches!(
            select_from(
                &definition,
                &target(),
                Some(&ceiling),
                Some(&forced),
                &accounts
            ),
            Err(RunError::PermissionDenied(_))
        ));
        let mut definition = definition;
        definition.variants.truncate(1);
        assert!(matches!(
            select_from(&definition, &target(), Some(&ceiling), None, &accounts),
            Err(RunError::PermissionDenied(_))
        ));
        let Selection { spec, .. } =
            select_from(&definition, &target(), None, None, &accounts).unwrap();
        assert_eq!(spec.permission_mode.as_deref(), Some("bypassPermissions"));
    }

    #[test]
    fn explicitly_excluded_models_give_a_typed_error() {
        let mut variant = variant(Provider::Muse, None);
        variant.model = Some("example-contributor".into());
        assert_eq!(
            spec_for(&variant, &target(), None),
            Err(RunError::ModelNotOffered {
                provider: Provider::Muse,
                model: "example-contributor".into(),
            })
        );
    }
}
