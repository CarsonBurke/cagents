//! `cagents models` — list cached provider models and format model resolution errors.

use super::fields::{Detail, Row};
use super::*;
use cagents::{
    account::AccountId,
    agent::Provider,
    model_catalog::{Candidate, ModelEntry, ProviderModels, Report, Resolution, filter},
    terminal::ipc::named::ModelCatalog,
};

/// Maximum models printed per provider in an unfiltered `cagents models` view
/// before summarizing the rest (keeps large aggregator catalogs like `omp`
/// compact by default).
const SUMMARY_LIMIT_PER_PROVIDER: usize = 15;
const SUMMARY_PREVIEW_ROWS: usize = 5;
/// Most matches an ambiguity error lists; an aggregator can have hundreds.
const AMBIGUOUS_LISTED: usize = 10;

pub(super) fn execute(arguments: ModelsArgs) -> Result<CommandOutput, AppError> {
    let query = arguments.effective_query();
    let account = match arguments.account {
        Some(reference) => Some(super::accounts::reference::resolve(
            reference,
            arguments.provider,
        )?),
        None => None,
    };
    let account_id = account.as_ref().map(|resolved| resolved.id.clone());
    let mut client = control_daemon_client()?;
    let report = fetch_report(
        &mut client,
        effective_authority(),
        arguments.provider,
        account_id,
        arguments.refresh,
    )?
    .ok_or_else(|| {
        AppError::new(
            "models",
            "The background service on this device is too old to list models. Update cagents there.",
        )
    })?;
    Ok(render(
        &report,
        query.as_deref(),
        arguments.provider,
        arguments.all,
        &arguments.fields,
    ))
}

/// Fetches the non-secret model catalog from `client`. Returns `Ok(None)` when
/// talking to an older daemon that predates `models.catalog.v1`.
pub(super) fn fetch_report(
    client: &mut ControlClient,
    authority: Authority,
    provider: Option<Provider>,
    account: Option<AccountId>,
    refresh: bool,
) -> Result<Option<Report>, AppError> {
    client
        .model_catalog(
            ModelCatalog {
                authority,
                provider,
                account,
                refresh,
            },
            None,
        )
        .map_err(protocol_error)
}

/// Formats a failed [`Resolution`] into a self-correcting [`AppError`] with
/// structured JSON `details` when candidates are available.
pub(super) fn resolution_error(resolution: Resolution) -> AppError {
    match resolution {
        Resolution::Resolved { .. } => {
            unreachable!("resolution_error called on Resolved")
        }
        Resolution::ProviderMismatch {
            query,
            named,
            expected,
        } => AppError::new(
            "model_provider_mismatch",
            format!(
                "\"{}\" names a {} model, but --provider is {}",
                super::format::visible(&query),
                named.executable(),
                expected.executable()
            ),
        ),
        Resolution::Ambiguous { query, matches } => {
            let shown = super::format::visible(&query);
            let mut message = format!("Multiple models match \"{shown}\":");
            for candidate in matches.iter().take(AMBIGUOUS_LISTED) {
                let qualified = candidate.qualified();
                if candidate.label != candidate.id && !candidate.label.is_empty() {
                    message.push_str(&format!(
                        "\n  {qualified}  ({})",
                        super::format::plain(&candidate.label)
                    ));
                } else {
                    message.push_str(&format!("\n  {qualified}"));
                }
            }
            if let Some(more) = matches.len().checked_sub(AMBIGUOUS_LISTED + 1) {
                message.push_str(&format!("\n  and {} more", more + 1));
            }
            if let Some(first) = matches.first() {
                message.push_str(&format!(
                    "\n\nRetry with the one you mean, such as --model {}",
                    super::format::shell_word(&first.qualified())
                ));
            }
            AppError {
                kind: "ambiguous_model",
                message,
                details: Some(json!({
                    "models": matches.iter().map(candidate_json).collect::<Vec<_>>(),
                })),
            }
        }
        Resolution::NotFound {
            query,
            provider,
            suggestions,
        } => {
            let shown = super::format::visible(&query);
            let within = provider
                .map(|p| format!(" on {}", p.executable()))
                .unwrap_or_default();
            let mut message = format!("No model matches \"{shown}\"{within}.");
            if !suggestions.is_empty() {
                message.push_str(" Did you mean:");
                for candidate in &suggestions {
                    message.push_str(&format!("\n  {}", candidate.qualified()));
                }
            }
            let program = super::format::program();
            let list_cmd = match provider {
                Some(p) => format!("{program} models --provider {}", p.executable()),
                None => format!("{program} models"),
            };
            message.push_str(&format!("\n\nRun `{list_cmd}` to see available models."));
            if provider.is_none() {
                message.push_str(" To use one that isn't listed, name it as <provider>/<id>.");
            }
            AppError {
                kind: "unknown_model",
                message,
                details: (!suggestions.is_empty()).then(|| {
                    json!({
                        "suggestions": suggestions.iter().map(candidate_json).collect::<Vec<_>>(),
                    })
                }),
            }
        }
    }
}

fn candidate_json(candidate: &Candidate) -> Value {
    json!({
        "provider": candidate.provider.executable(),
        "id": candidate.id,
        "qualified": candidate.qualified(),
        "label": candidate.label,
        "default": candidate.default,
    })
}

fn render(
    report: &Report,
    query: Option<&str>,
    filtered_provider: Option<Provider>,
    show_all: bool,
    fields: &[String],
) -> CommandOutput {
    let detail = Detail::of(fields);
    let program = super::format::program();
    let provider_totals: std::collections::BTreeMap<Provider, &ProviderModels> = report
        .providers
        .iter()
        .map(|pm| (pm.provider, pm))
        .collect();

    let matched: Vec<(Provider, &ModelEntry)> = match query {
        Some(q) => filter(report, q),
        None => report
            .providers
            .iter()
            .flat_map(|pm| pm.models.iter().map(move |m| (pm.provider, m)))
            .collect(),
    };

    let summarize = !show_all && query.is_none() && filtered_provider.is_none();
    let mut visible: Vec<(Provider, &ModelEntry)> = Vec::new();
    let mut summarized_notes: Vec<String> = Vec::new();
    let mut per_provider_seen: std::collections::BTreeMap<Provider, usize> =
        std::collections::BTreeMap::new();
    let mut per_provider_total: std::collections::BTreeMap<Provider, usize> =
        std::collections::BTreeMap::new();
    for &(provider, _) in &matched {
        *per_provider_total.entry(provider).or_default() += 1;
    }

    for &(provider, entry) in &matched {
        let total = per_provider_total.get(&provider).copied().unwrap_or(0);
        if summarize && total > SUMMARY_LIMIT_PER_PROVIDER {
            let seen = per_provider_seen.entry(provider).or_default();
            if *seen < SUMMARY_PREVIEW_ROWS || entry.default {
                *seen += 1;
                visible.push((provider, entry));
            }
        } else {
            visible.push((provider, entry));
        }
    }
    if summarize {
        for (provider, total) in &per_provider_total {
            if *total > SUMMARY_LIMIT_PER_PROVIDER {
                let shown = per_provider_seen.get(provider).copied().unwrap_or(0);
                let hidden = total.saturating_sub(shown);
                if hidden > 0 {
                    summarized_notes.push(format!(
                        "{}: +{hidden} more models (`{program} models --provider {}` or pass a query)",
                        provider.executable(),
                        provider.executable()
                    ));
                }
            }
        }
    }

    // Show the ACCOUNTS column only when at least one visible model is offered
    // by a strict subset of its provider's accounts (e.g., Codex Pro vs Free).
    let show_accounts = visible.iter().any(|(provider, entry)| {
        provider_totals.get(provider).is_some_and(|pm| {
            pm.accounts > 1 && !entry.accounts.is_empty() && entry.accounts.len() < pm.accounts
        })
    });

    let table_rows: Vec<[String; 6]> = visible
        .iter()
        .map(|&(provider, entry)| {
            let pm = provider_totals.get(&provider);
            let label = if entry.label == entry.id {
                "-".into()
            } else {
                super::format::plain(&entry.label)
            };
            let effort = if entry.reasoning.is_empty() {
                "-".into()
            } else if entry.reasoning.len() <= 5 {
                entry.reasoning.join(", ")
            } else {
                format!(
                    "{}, … ({})",
                    entry.reasoning[..4].join(", "),
                    entry.reasoning.len()
                )
            };
            let accounts = match pm {
                Some(pm) if pm.accounts == 0 || entry.accounts.is_empty() => "-".into(),
                Some(pm) if entry.accounts.len() >= pm.accounts => {
                    if pm.accounts == 1 {
                        short_account_name(&entry.accounts[0])
                    } else {
                        format!("all ({})", pm.accounts)
                    }
                }
                _ => entry
                    .accounts
                    .iter()
                    .map(|name| short_account_name(name))
                    .collect::<Vec<_>>()
                    .join(", "),
            };
            [
                provider.executable().into(),
                entry.id.clone(),
                label,
                if entry.default {
                    "yes".into()
                } else {
                    "-".into()
                },
                effort,
                accounts,
            ]
        })
        .collect();

    let empty_message = match query {
        Some(q) => format!("No models match \"{}\"", super::format::visible(q)),
        None => "No cached models".into(),
    };
    let mut human = super::format::table_of(
        [
            "PROVIDER", "MODEL", "LABEL", "DEFAULT", "EFFORT", "ACCOUNTS",
        ],
        table_rows,
        [true, true, true, true, true, show_accounts],
        &empty_message,
    );

    if !summarized_notes.is_empty() {
        human.push('\n');
        for note in &summarized_notes {
            human.push_str(&format!("\n{note}"));
        }
    }

    let uncached: Vec<&str> = report
        .providers
        .iter()
        .filter(|pm| pm.installed && pm.models.is_empty())
        .map(|pm| pm.provider.executable())
        .collect();
    if !uncached.is_empty() && query.is_none() {
        human.push_str(&format!(
            "\n\nNot cached yet: {} (run `{program} models --refresh`)",
            uncached.join(", ")
        ));
    }

    for diagnostic in &report.diagnostics {
        human.push_str(&format!("\n\n{}", super::format::plain(diagnostic)));
    }

    if !visible.is_empty() {
        human.push_str(&format!(
            "\n\nhint: `{program} agent spawn --model <MODEL> \"…\"` resolves short names (e.g. `neon`, `astra`) and `<provider>/<id>`",
        ));
    }

    let json_rows: Vec<Value> = matched
        .iter()
        .map(|&(provider, entry)| {
            Row::new(detail)
                .put("provider", provider.executable())
                .put("id", &entry.id)
                .put(
                    "qualified",
                    format!("{}/{}", provider.executable(), entry.id),
                )
                .put("label", &entry.label)
                .put("default", entry.default)
                .put("reasoning", &entry.reasoning)
                .put("accounts", &entry.accounts)
                .count("available_accounts", entry.available_accounts as u64)
                .into_value()
        })
        .collect();

    let data = match detail {
        Detail::Sparse => json!({
            "models": json_rows,
            "sampled_at": report.sampled_at,
            "diagnostics": report.diagnostics,
            "providers": report.providers.iter().map(|pm| json!({
                "provider": pm.provider.executable(),
                "installed": pm.installed,
                "accounts": pm.accounts,
                "available_accounts": pm.available_accounts,
                "default_model": pm.default_model,
                "observed_at": pm.observed_at,
                "count": pm.models.len(),
            })).collect::<Vec<_>>(),
        }),
        Detail::Complete => json!({
            "models": super::fields::select(json_rows, fields),
        }),
    };

    CommandOutput {
        command: "models",
        data,
        human,
    }
}

fn short_account_name(name: &str) -> String {
    let trimmed = name.trim();
    // The daemon's word for the provider's own login, which the report keeps.
    if trimmed == "system login" {
        return "own login".into();
    }
    trimmed
        .split_once('@')
        .map_or(trimmed, |(local, _)| local)
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_report() -> Report {
        Report {
            sampled_at: 1000,
            providers: vec![
                ProviderModels {
                    provider: Provider::Codex,
                    installed: true,
                    accounts: 2,
                    available_accounts: 2,
                    observed_at: Some(1000),
                    default_model: Some("gpt-6.3-astra".into()),
                    models: vec![
                        ModelEntry {
                            id: "gpt-6.3-astra".into(),
                            label: "GPT-6.3-Astra".into(),
                            reasoning: vec!["low".into(), "high".into()],
                            default: true,
                            accounts: vec!["carsonburke22@gmail.com".into()],
                            available_accounts: 1,
                        },
                        ModelEntry {
                            id: "gpt-6-luna".into(),
                            label: "GPT-6-Luna".into(),
                            reasoning: vec!["low".into(), "high".into()],
                            default: false,
                            accounts: vec![
                                "carsonburke22@gmail.com".into(),
                                "marvinburke22@gmail.com".into(),
                            ],
                            available_accounts: 2,
                        },
                    ],
                },
                ProviderModels {
                    provider: Provider::Antigravity,
                    installed: true,
                    accounts: 1,
                    available_accounts: 1,
                    observed_at: Some(1000),
                    default_model: Some("gemini-4-neon".into()),
                    models: vec![ModelEntry {
                        id: "gemini-4-neon".into(),
                        label: "Gemini Neon".into(),
                        reasoning: vec!["low".into(), "medium".into(), "high".into()],
                        default: true,
                        accounts: vec!["system login".into()],
                        available_accounts: 1,
                    }],
                },
            ],
            diagnostics: Vec::new(),
        }
    }

    #[test]
    fn the_providers_own_login_goes_by_that_name() {
        assert_eq!(short_account_name("system login"), "own login");
        assert_eq!(short_account_name("me@example.invalid"), "me");
    }

    #[test]
    fn render_shows_accounts_column_when_models_differ_across_accounts() {
        let out = render(&sample_report(), None, None, false, &[]);
        assert!(out.human.contains("ACCOUNTS"), "{}", out.human);
        assert!(out.human.contains("carsonburke22"), "{}", out.human);
        assert!(out.human.contains("all (2)"), "{}", out.human);
        assert!(out.human.contains("gemini-4-neon"), "{}", out.human);
    }

    /// Run as printed, a hint lists and starts agents on the device whose
    /// models these are.
    #[test]
    fn hints_name_the_device_the_models_are_on() {
        crate::control::tests::on_a_named_device(|| {
            let mut report = sample_report();
            let entry = report.providers[0].models[1].clone();
            report.providers[0].models = vec![entry; SUMMARY_LIMIT_PER_PROVIDER + 1];
            report.providers[1].models.clear();
            let out = render(&report, None, None, false, &[]);
            for hint in [
                "`cagents --device local models --provider codex`",
                "`cagents --device local models --refresh`",
                "`cagents --device local agent spawn --model <MODEL> \"…\"`",
            ] {
                assert!(out.human.contains(hint), "{hint}: {}", out.human);
            }
            let unknown = resolution_error(Resolution::NotFound {
                query: "neno".into(),
                provider: None,
                suggestions: Vec::new(),
            });
            assert!(
                unknown.message.contains("`cagents --device local models`"),
                "{}",
                unknown.message
            );
        });
    }

    #[test]
    fn render_supports_query_and_fields_projection() {
        let fields = vec!["provider".into(), "id".into()];
        let out = render(&sample_report(), Some("neon"), None, false, &fields);
        assert_eq!(
            out.data["models"],
            json!([{"provider": "agy", "id": "gemini-4-neon"}])
        );
    }

    #[test]
    fn resolution_error_includes_actionable_retry_and_json_details() {
        let err = resolution_error(Resolution::Ambiguous {
            query: "flash".into(),
            matches: vec![
                Candidate {
                    provider: Provider::Antigravity,
                    id: "gemini-3.8-flash".into(),
                    label: "Gemini 3.8 Flash".into(),
                    default: false,
                },
                Candidate {
                    provider: Provider::Omp,
                    id: "google/gemini-3.8-flash".into(),
                    label: "Gemini 3.8 Flash".into(),
                    default: false,
                },
            ],
        });
        assert_eq!(err.kind, "ambiguous_model");
        assert!(
            err.message.contains("agy/gemini-3.8-flash"),
            "{}",
            err.message
        );
        assert!(
            err.message.contains("omp/google/gemini-3.8-flash"),
            "{}",
            err.message
        );
        assert!(
            err.message.contains("such as --model agy/gemini-3.8-flash"),
            "{}",
            err.message
        );
        assert_eq!(err.details.unwrap()["models"].as_array().unwrap().len(), 2);
    }
}
