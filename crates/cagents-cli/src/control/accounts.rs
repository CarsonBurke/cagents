use super::*;
use cagents::account::info::{Query, Report};

mod link;
mod list;
mod preferences;
mod removal;
mod reset;

pub(super) fn hosted_refusal(command: &AccountCommand) -> Option<AppError> {
    match command {
        AccountCommand::Reset { yes: false, .. } => Some(AppError::new(
            "confirmation",
            "Using a reset from a hosted session requires --yes after the person asks you to spend it",
        )),
        AccountCommand::Link { .. }
        | AccountCommand::Default { .. }
        | AccountCommand::Remove { .. }
        | AccountCommand::RemovalPlan { .. }
        | AccountCommand::Archive { .. } => Some(AppError::new(
            "permission_denied",
            "Account changes require your own terminal. Cagents terminals are hosted sessions. A person must run this command from a system terminal outside cagents.",
        )),
        _ => None,
    }
}

pub(super) fn execute(command: AccountCommand) -> Result<CommandOutput, AppError> {
    let (query, listing) = match command {
        AccountCommand::Reset {
            account,
            scope,
            reset_id,
            yes,
            idempotency_key,
        } => {
            return reset::execute(account, scope, reset_id, yes, idempotency_key);
        }
        AccountCommand::Link { provider, home } => return link::execute(provider, home),
        AccountCommand::Default {
            provider,
            selection,
        } => return preferences::execute(provider, selection),
        AccountCommand::Remove { account, yes } => return removal::execute(account, yes),
        AccountCommand::RemovalPlan { account } => return removal::plan(account),
        AccountCommand::Archive {
            account,
            move_to,
            yes,
        } => {
            return removal::archive(account, move_to, yes);
        }
        AccountCommand::List { provider } => (list::query(provider), true),
        AccountCommand::Info {
            provider,
            account,
            refresh,
        } => (
            Query {
                provider,
                account,
                refresh,
            },
            false,
        ),
    };
    let mut client = control_daemon_client()?;
    let report = read_report(&mut client, Authority::from_environment(), query)?;
    if listing {
        return Ok(list::output(&report));
    }
    Ok(CommandOutput {
        command: "account.info",
        human: human(&report),
        data: serde_json::to_value(report).map_err(|e| AppError::new("account_info", e))?,
    })
}

fn read_report(
    client: &mut ControlClient,
    authority: Authority,
    query: Query,
) -> Result<Report, AppError> {
    let deadline = query
        .refresh
        .then(|| Instant::now() + Duration::from_secs(90));
    let report = match client
        .agent_before(
            authority,
            cagents::agent_execution::Operation::AccountInfo(query),
            deadline,
        )
        .map_err(protocol_error)?
    {
        cagents::agent_execution::Reply::AccountInfo(report) => report,
        _ => {
            return Err(AppError::new(
                "account_info",
                "Unexpected account usage response",
            ));
        }
    };
    Ok(report)
}

fn human(report: &Report) -> String {
    let mut lines = Vec::new();
    if let Some(caller) = &report.caller {
        lines.push(format!(
            "Session {}  account {}",
            caller.session,
            caller
                .account
                .as_ref()
                .map(ToString::to_string)
                .unwrap_or_else(|| "unknown".into())
        ));
        lines.push(match (caller.context_tokens, caller.context_limit) {
            (Some(used), Some(limit)) => format!(
                "Context: {used}/{limit} tokens ({:.1}% used)",
                used as f64 * 100.0 / limit as f64
            ),
            (Some(used), None) => format!("Context: {used} tokens; limit unknown"),
            (None, Some(limit)) => {
                format!("Context: occupancy unknown; reported limit {limit} tokens")
            }
            _ => "Context: unavailable from this provider session".into(),
        });
        if let Some(detail) = &caller.account_detail {
            lines.push(detail.clone());
        }
    } else {
        lines.push("Caller context: not running inside a live cagents session".into());
    }
    for account in &report.accounts {
        let name = account
            .label
            .as_deref()
            .or_else(|| {
                account
                    .registered_identity
                    .as_ref()
                    .and_then(|i| i.email.as_deref())
            })
            .or_else(|| {
                account
                    .observed_identity
                    .as_ref()
                    .and_then(|i| i.email.as_deref())
            })
            .unwrap_or("identity unknown");
        lines.push(format!(
            "\n{}  {}{}{}{}",
            account.id,
            name,
            if account.selected_by_caller {
                " (current)"
            } else {
                ""
            },
            if account.archived { " (archived)" } else { "" },
            if account.identity_conflict {
                " — login identity conflict"
            } else {
                ""
            }
        ));
        if let Some(usage) = &account.usage {
            lines.push(format!(
                "  {:?}; plan {}; source {:?}, observed {}{}",
                usage.status,
                usage.plan.as_deref().unwrap_or("unknown"),
                usage.source,
                usage.observed_at,
                if account.stale { " (stale)" } else { "" }
            ));
            if let Some(tier) = &usage.rate_limit_tier {
                lines.push(format!("  Reported tier: {tier}"));
            }
            for remaining in &account.remaining {
                lines.push(format!(
                    "  {}: {:.0}% remaining; resets {}{}",
                    remaining.window.label,
                    remaining.remaining_fraction * 100.0,
                    remaining
                        .window
                        .resets_at
                        .map(|at| at.to_string())
                        .unwrap_or_else(|| "unknown".into()),
                    if remaining.reset_elapsed {
                        " (reset passed; refresh required)"
                    } else {
                        ""
                    }
                ));
            }
            let now_secs = i64::try_from(report.sampled_at / 1000).unwrap_or(i64::MAX);
            lines.extend(
                cagents::account::resets::inventory_lines(&usage.resets, now_secs)
                    .into_iter()
                    .map(|line| format!("  {line}")),
            );
            if let Some(credits) = &account.credits {
                lines.push(format!("  Extra usage: {}", credits.summary()));
                if let Some(remaining) = &account.credits_remaining {
                    lines.push(format!(
                        "  Extra usage remaining: {remaining} (limit minus used)"
                    ));
                }
            }
        } else {
            lines.push("  Plan usage: unknown (no cached observation)".into());
        }
        if let Some(detail) = &account.detail {
            lines.push(format!("  {detail}"));
        }
    }
    lines.extend(report.diagnostics.iter().cloned());
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn account_info_defaults_to_cached_and_refresh_names_one_account() {
        let parsed = Cli::try_parse_from(["cagents", "account", "info", "--json"]).unwrap();
        assert!(parsed.global.json);
        assert!(matches!(
            parsed.command,
            TopCommand::Account {
                command: AccountCommand::Info {
                    refresh: false,
                    account: None,
                    provider: None
                }
            }
        ));
        assert!(Cli::try_parse_from(["cagents", "account", "info", "--refresh"]).is_err());
        assert!(
            Cli::try_parse_from([
                "cagents",
                "account",
                "info",
                "--refresh",
                "--account",
                "codex/system"
            ])
            .is_ok()
        );
        assert!(
            Cli::try_parse_from(["cagents", "account", "info", "--provider", "invalid"]).is_err()
        );
    }
    #[test]
    fn human_report_keeps_unknown_context_and_plan_distinct() {
        let report = Report {
            sampled_at: 0,
            caller: Some(cagents::account::info::Caller::new(
                TerminalId::new(),
                Some(cagents::agent::Provider::Codex),
                None,
                None,
                Some(Default::default()),
            )),
            accounts: vec![],
            diagnostics: vec!["OMP has no recorded account usage".into()],
        };
        let output = human(&report);
        assert!(output.contains("account unknown"));
        assert!(output.contains("Context: unavailable"));
        assert!(!output.contains("0%"));
        assert!(output.contains("OMP has no recorded"));
        let json = serde_json::to_value(report).unwrap();
        assert!(json["caller"]["context_limit"].is_null());
        assert!(json["caller"]["account"].is_null());
    }
}

#[cfg(test)]
mod hosted_tests {
    use super::*;

    #[test]
    fn hosted_account_reset_requires_yes_without_allowing_lifecycle_changes() {
        use clap::Parser;
        for (args, expected) in [
            (vec!["reset", "claude/system", "--yes"], None),
            (vec!["reset", "claude/system"], Some("confirmation")),
            (
                vec!["link", "claude", "/fixture/home"],
                Some("permission_denied"),
            ),
            (
                vec!["default", "claude", "automatic"],
                Some("permission_denied"),
            ),
            (
                vec!["remove", "claude/system", "--yes"],
                Some("permission_denied"),
            ),
        ] {
            let cli = Cli::try_parse_from(["cagents", "account"].into_iter().chain(args)).unwrap();
            let TopCommand::Account { command } = cli.command else {
                panic!("expected account command");
            };
            assert_eq!(hosted_refusal(&command).map(|error| error.kind), expected);
        }
    }
}
