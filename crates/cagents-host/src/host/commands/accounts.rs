//! Command launch selection uses ordinary account defaults and local evidence.
use super::super::agent_execution::account_selection::{
    AccountSelection, ReservationGuard, Routing, RoutingRefresh, Work,
};
use crate::{
    account::{
        AccountId, forecasts,
        routing::{self, AdmissionBlock},
    },
    agent::{self, Provider},
    agent_execution::{Spec, Surface, Target, permission::Ceiling},
    commands::{
        AccountReset, Accounts, Definition, MAX_REFUSED_CANDIDATES, RefusalReason,
        RefusedCandidate, RoutingDecision, RoutingReason, RunError, Variant,
    },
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
    if definition.accounts != Accounts::Auto {
        return Ok(());
    }
    let mut read = Vec::new();
    for variant in &definition.variants {
        let Ok(spec) = spec_for(variant, target, ceiling) else {
            continue;
        };
        let look = || -> Result<(Option<RoutingRefresh>, bool), RunError> {
            let reservations = std::sync::Arc::clone(host.account_reservations());
            let accounts = AccountSelection::current(host).map_err(RunError::Unavailable)?;
            let accounts = accounts.with_load(host, &mut Routing::lock(&reservations));
            let Ok(account) = accounts.select(&spec) else {
                return Ok((None, false));
            };
            Ok((
                accounts.prepare_routing_refresh(host, &spec, &account),
                accounts.block(&spec, &account).is_none(),
            ))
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

/// Chooses the command's account and reserves it for the launch, which the
/// caller hands to the accepted run.
pub(super) fn select(
    host: &crate::host::state::SharedHost,
    definition: &Definition,
    target: &Target,
    ceiling: Option<&Ceiling>,
    override_account: Option<&AccountId>,
) -> Result<(Spec, RoutingDecision, ReservationGuard), RunError> {
    let reservations = std::sync::Arc::clone(host.account_reservations());
    let accounts = AccountSelection::current(host).map_err(RunError::Unavailable)?;
    let mut routing = Routing::lock(&reservations);
    let accounts = accounts.with_load(host, &mut routing);
    let Selection {
        spec,
        decision,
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
    Ok((spec, decision, reservation))
}

/// The command's launch settings and account, and how they were chosen.
#[derive(Debug, PartialEq)]
struct Selection {
    /// Names the chosen account.
    spec: Spec,
    decision: RoutingDecision,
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
        let (first, pinned) = match (override_account, &definition.accounts) {
            (Some(account), _) => (Some(Some(account)), [].as_slice()),
            (None, Accounts::Auto) => (Some(None), [].as_slice()),
            (None, Accounts::Pinned(accounts)) => (None, accounts.as_slice()),
        };
        let mut candidates = first
            .into_iter()
            .chain(pinned.iter().map(Some))
            .filter(|id| {
                id.is_none_or(|id| {
                    id.as_str()
                        .split_once('/')
                        .is_some_and(|(prefix, _)| prefix == provider.executable())
                })
            })
            .peekable();
        if candidates.peek().is_none() {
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
        for id in candidates {
            spec.account = id.cloned();
            let Ok(routing::Selected {
                account,
                score,
                decision: forecast,
            }) = accounts.decide(&Work::Start(&spec))
            else {
                refusals.push(
                    provider,
                    spec.account.clone(),
                    variant_index,
                    RefusalReason::AccountUnavailable,
                );
                continue;
            };
            let id = account.id();
            let block = match accounts.block(&spec, &account) {
                Some(block)
                    if override_account.is_none()
                        || !matches!(block, AdmissionBlock::Exhausted { .. }) =>
                {
                    block
                }
                _ => {
                    spec.account = Some(id.clone());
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
                        forecast,
                    });
                }
            };
            let reason = match block {
                AdmissionBlock::LoginNeeded => {
                    refusals.first.get_or_insert_with(|| RunError::LoginNeeded {
                        provider,
                        account: Some(id.clone()),
                    });
                    RefusalReason::LoginNeeded
                }
                AdmissionBlock::ModelNotOffered => {
                    if let Some(model) = &spec.model {
                        refusals
                            .first
                            .get_or_insert_with(|| RunError::ModelNotOffered {
                                provider,
                                model: model.clone(),
                            });
                    }
                    RefusalReason::ModelNotOffered
                }
                AdmissionBlock::Exhausted { reset_ms } => {
                    refusals.limited = true;
                    if let Some(reset_ms) = reset_ms
                        && refusals
                            .earliest
                            .as_ref()
                            .is_none_or(|best| reset_ms < best.reset_ms)
                    {
                        refusals.earliest = Some(AccountReset {
                            provider,
                            account: id.clone(),
                            reset_ms,
                        });
                    }
                    RefusalReason::Limited { reset_ms }
                }
            };
            refusals.push(provider, Some(id), variant_index, reason);
        }
    }
    Err(refusals.error())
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
        account::{Account, UsageSnapshot, UsageStatus, UsageWindow, WindowKind, cache, registry},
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
