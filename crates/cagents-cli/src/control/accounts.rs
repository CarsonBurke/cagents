use super::*;
use cagents::{
    account::{
        info::{Query, Report},
        preferences::DefaultSelection,
    },
    control::grammar::DefaultChoice,
};

mod forecasts;
pub(super) use forecasts::execute as forecasts;
mod link;
mod login_history;
pub(super) use login_history::execute as login_history;
mod list;
mod preferences;
pub(super) mod reference;
mod removal;
mod reset;
mod restore;

pub(super) fn hosted_refusal(command: &AccountCommand) -> Option<AppError> {
    match command {
        AccountCommand::Reset { yes: false, .. } => Some(AppError::new(
            "confirmation",
            "Using a reset from a chat or terminal in cagents requires --yes after the person asks you to spend it",
        )),
        AccountCommand::Link { .. }
        | AccountCommand::Restore { .. }
        | AccountCommand::Default { .. }
        | AccountCommand::Remove { .. }
        | AccountCommand::RemovalPlan { .. }
        | AccountCommand::Archive { .. } => Some(AppError::new(
            "permission_denied",
            needs_full_approvals("change accounts"),
        )),
        _ => None,
    }
}

pub(super) fn execute(command: AccountCommand) -> Result<CommandOutput, AppError> {
    let (query, ids, typed) = match command {
        AccountCommand::Reset {
            account,
            scope,
            reset_id,
            yes,
            idempotency_key,
        } => {
            let account = reference::resolve(account, None)?;
            return reset::execute(account.id, scope, reset_id, yes, idempotency_key);
        }
        AccountCommand::Link { provider, home } => return link::execute(provider, home),
        AccountCommand::Restore { provider, key } => return restore::execute(provider, key),
        AccountCommand::Default {
            provider,
            selection,
        } => {
            let (selection, called) = match selection {
                DefaultChoice::Automatic => (DefaultSelection::Automatic, None),
                DefaultChoice::Account(account) => {
                    let account = reference::resolve(account, Some(provider))?;
                    (DefaultSelection::Account(account.id), Some(account.called))
                }
            };
            return preferences::execute(provider, selection, called.as_deref());
        }
        AccountCommand::Remove { account, yes } => {
            return removal::execute(reference::resolve(account, None)?, yes);
        }
        AccountCommand::RemovalPlan { account } => {
            return removal::plan(reference::resolve(account, None)?);
        }
        AccountCommand::Archive {
            account,
            move_to,
            yes,
        } => {
            let account = reference::resolve(account, None)?;
            // Conversations move only to another account of the same provider.
            let move_to = match move_to {
                Some(move_to) => Some(reference::resolve(move_to, provider_of(&account.id))?),
                None => None,
            };
            return removal::archive(account, move_to, yes);
        }
        AccountCommand::LoginHistory { named, account } => return login_history(named.or(account)),
        AccountCommand::Forecasts => return forecasts(),
        AccountCommand::List {
            provider,
            ids,
            archived,
        } => {
            let mut client = control_daemon_client()?;
            let query = list::query(provider);
            let report = if archived {
                list::read_archived(&mut client, effective_authority(), query)?
            } else {
                read_report(&mut client, effective_authority(), query)?
            };
            return Ok(list::output(&report, provider, ids));
        }
        AccountCommand::Info {
            named,
            provider,
            account,
            refresh,
            ids,
        } => {
            let account = named
                .or(account)
                .map(|account| reference::resolve_for_hint(account, provider))
                .transpose()?;
            let (account, typed) = account.unzip();
            (
                Query {
                    account,
                    provider,
                    refresh,
                },
                ids,
                typed,
            )
        }
    };
    let limited = query.provider;
    let mut client = control_daemon_client()?;
    let report = read_report(&mut client, effective_authority(), query)?;
    // A filter can leave out the caller's own account; ask what it is called.
    let caller = report
        .caller
        .as_ref()
        .and_then(|caller| caller.account.as_ref())
        .filter(|id| !report.accounts.iter().any(|account| account.id == **id))
        .and_then(reference::name_of);
    Ok(CommandOutput {
        command: "account.info",
        human: human(&report, ids, typed.as_deref(), limited, caller.as_deref()),
        data: info_json(&report)?,
    })
}

/// The provider an account ID belongs to.
fn provider_of(account: &cagents::account::AccountId) -> Option<cagents::agent::Provider> {
    let (provider, _) = account.as_str().split_once('/')?;
    cagents::agent::Provider::ALL
        .into_iter()
        .find(|known| known.executable() == provider)
}

/// The report as it is, with each account's `plan` named as `account list`
/// and the app's badge name it.
fn info_json(report: &Report) -> Result<Value, AppError> {
    let mut data = serde_json::to_value(report).map_err(|e| AppError::new("account_info", e))?;
    if let Some(accounts) = data.get_mut("accounts").and_then(Value::as_array_mut) {
        for (value, account) in accounts.iter_mut().zip(&report.accounts) {
            if let Some(value) = value.as_object_mut() {
                value.insert("plan".into(), json!(account.plan()));
            }
        }
    }
    Ok(data)
}

/// Every account as last read, for what a listing calls them.
pub(super) fn usage_names(client: &mut ControlClient) -> Result<Report, AppError> {
    read_report(client, effective_authority(), list::query(None))
}

fn read_report(
    client: &mut ControlClient,
    authority: Authority,
    query: Query,
) -> Result<Report, AppError> {
    let deadline = query
        .refresh
        .then(|| Instant::now() + Duration::from_secs(90));
    if let Some(report) = client
        .account_report(authority.clone(), query.clone(), false, deadline)
        .map_err(protocol_error)?
    {
        return Ok(report);
    }
    // A daemon from before it says only that a reset can't be used.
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

/// `account info` as text. A hint names an account as `typed` where the
/// command named it, and otherwise by a reference checked against the
/// accounts in `report`, which the daemon `limited` to one provider's where
/// the command did. The caller's account is named as `caller` where the
/// report leaves it out.
fn human(
    report: &Report,
    ids: bool,
    typed: Option<&str>,
    limited: Option<cagents::agent::Provider>,
    caller_named: Option<&str>,
) -> String {
    let mut lines = Vec::new();
    if let Some(caller) = &report.caller {
        lines.push(format!(
            "Session {}  account {}",
            caller.session,
            caller
                .account
                .as_ref()
                .map(|id| {
                    report
                        .accounts
                        .iter()
                        .find(|account| account.id == *id)
                        .map(|account| {
                            format!(
                                "{} {}",
                                account.provider.executable(),
                                reference::called(account, &report.accounts)
                            )
                        })
                        .or_else(|| caller_named.map(str::to_owned))
                        .unwrap_or_else(|| id.to_string())
                })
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
            _ => "Context: unavailable from this agent".into(),
        });
        if let Some(detail) = &caller.account_detail {
            lines.push(detail.clone());
        }
    } else {
        lines.push("Caller context: not running inside a live cagents chat or terminal".into());
    }
    for account in &report.accounts {
        lines.push(format!(
            "\n{}  {}{}{}{}",
            account.provider.executable(),
            reference::called(account, &report.accounts),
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
        if ids {
            lines.push(format!("  ID: {}", account.id));
        }
        let tier = account
            .usage
            .as_ref()
            .and_then(|usage| usage.rate_limit_tier.as_deref())
            .and_then(super::format::shown);
        lines.push(format!(
            "  Plan: {}{}",
            account
                .plan()
                .as_deref()
                .and_then(super::format::shown)
                .unwrap_or_else(|| "unknown".into()),
            tier.map(|tier| format!(" (reported tier {tier})"))
                .unwrap_or_default()
        ));
        let refresh = || {
            format!(
                "`{} account info {} --refresh`",
                super::format::program(),
                super::format::shell_word(&match typed {
                    Some(typed) => typed.to_owned(),
                    None => reference::typeable(account, &report.accounts, limited),
                })
            )
        };
        if let Some(usage) = &account.usage {
            lines.push(format!(
                "  Usage: {}, as of {} ({}){}",
                status_words(usage.status),
                // A reading is never dated after the report that carries it.
                super::format::relative_time(
                    usage.observed_at.min(report.sampled_at),
                    report.sampled_at
                ),
                source_words(usage.source),
                if account.stale {
                    format!("; stale, read it again with {}", refresh())
                } else {
                    String::new()
                }
            ));
            let tightest = account.tightest();
            let now_secs = i64::try_from(report.sampled_at / 1000).unwrap_or(i64::MAX);
            for remaining in &account.remaining {
                lines.push(format!(
                    "  {}: {}% left; {}{}",
                    cagents::account::display_window_label(&remaining.window),
                    cagents::account::percent_left(remaining.window.used),
                    match remaining.window.resets_at.filter(|at| *at >= 0) {
                        Some(at) => {
                            let moment = cagents::account::format_local_moment(at, now_secs);
                            format!(
                                "{} {}{}",
                                // The reading came after this reset.
                                if at <= now_secs && !remaining.reset_elapsed {
                                    "reset"
                                } else {
                                    "resets"
                                },
                                super::format::relative_time(
                                    (at as u64).saturating_mul(1000),
                                    report.sampled_at
                                ),
                                if moment.is_empty() {
                                    String::new()
                                } else {
                                    format!(" ({moment})")
                                }
                            )
                        }
                        None => "reset time unknown".into(),
                    },
                    if remaining.reset_elapsed {
                        " (reset passed; refresh required)"
                    } else if account.remaining.len() > 1
                        && tightest.is_some_and(|tightest| std::ptr::eq(tightest, remaining))
                    {
                        " (limits this account)"
                    } else {
                        ""
                    }
                ));
            }
            lines.extend(
                usage
                    .inventory_lines(now_secs)
                    .into_iter()
                    .map(|line| format!("  {line}")),
            );
            if let Some(reason) = usage.resets_unread() {
                lines.push(format!(
                    "  Resets couldn't be checked{}. Check again with {}",
                    if reason.is_empty() {
                        String::new()
                    } else {
                        format!(": {}", super::format::plain(reason))
                    },
                    refresh()
                ));
            }
            if let Some(credits) = &account.credits {
                lines.push(format!("  Extra usage: {}", credits.summary()));
                if let Some(remaining) = &account.credits_remaining {
                    lines.push(format!(
                        "  Extra usage remaining: {remaining} (limit minus used)"
                    ));
                }
            }
        } else {
            lines.push("  Usage: unknown (no cached reading)".into());
        }
        if let Some(detail) = &account.detail {
            lines.push(format!("  {detail}"));
        }
    }
    lines.extend(
        report
            .diagnostics
            .iter()
            .map(|note| super::format::plain(note)),
    );
    lines.join("\n")
}

/// How an account stands, as `account info` says it.
fn status_words(status: cagents::account::UsageStatus) -> &'static str {
    use cagents::account::UsageStatus;
    match status {
        UsageStatus::Ok => "ok",
        UsageStatus::Warning => "near a limit",
        UsageStatus::Limited => "limited",
        UsageStatus::NeedsLogin => "needs sign-in",
        UsageStatus::Unavailable => "unavailable",
    }
}

/// Where a reading came from.
fn source_words(source: cagents::account::UsageSource) -> &'static str {
    use cagents::account::UsageSource;
    match source {
        UsageSource::Live => "from a running chat",
        UsageSource::Probe => "from a usage probe",
        UsageSource::Cache => "from the shared cache",
        UsageSource::Recorded => "from the provider's own record",
    }
}

/// What the CLI calls an account beside its ID: its label, or else the
/// email it is signed in with, the first that shows anything. `--json`
/// gives it as it is.
fn raw_name(account: &cagents::account::info::AccountInfo) -> Option<&str> {
    fn email(identity: Option<&cagents::account::Identity>) -> Option<&str> {
        identity?.email.as_deref()
    }
    [
        account.label.as_deref(),
        email(account.registered_identity.as_ref()),
        email(account.observed_identity.as_ref()),
    ]
    .into_iter()
    .flatten()
    .find(|name| super::format::shown(name).is_some())
}

/// [`raw_name`] as [`super::format::visible`] shows it, so it can neither
/// end a line nor pass for another account's name.
fn display_name(account: &cagents::account::info::AccountInfo) -> Option<String> {
    raw_name(account).and_then(super::format::shown)
}

/// A Claude account with only its ID known, for tests to fill in.
#[cfg(test)]
fn account_info(id: &str) -> cagents::account::info::AccountInfo {
    cagents::account::info::AccountInfo {
        id: id.parse().unwrap(),
        provider: cagents::agent::Provider::Claude,
        label: None,
        registered_identity: None,
        observed_identity: None,
        identity_conflict: false,
        selected_by_caller: false,
        default_for_new_chats: false,
        archived: false,
        usage: None,
        remaining: vec![],
        credits: None,
        credits_remaining_fraction: None,
        credits_remaining: None,
        age_ms: None,
        stale: false,
        detail: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stale_reading_is_read_again_on_the_device_it_is_from() {
        use cagents::account::{UsageSnapshot, UsageStatus};
        crate::control::tests::on_a_named_device(|| {
            let mut account = account_info("claude/system");
            account.set_usage(
                UsageSnapshot::state(UsageStatus::Ok, "fixture", 100_000),
                100_000,
            );
            account.stale = true;
            let report = Report {
                sampled_at: 100_000,
                caller: None,
                accounts: vec![account],
                diagnostics: vec![],
            };
            let info = human(&report, false, None, None, None);
            assert!(
                info.contains("stale, read it again with `cagents --device local account info "),
                "{info}"
            );
        });
    }

    #[test]
    fn account_info_defaults_to_cached_and_refresh_names_one_account() {
        let parsed = Cli::try_parse_from(["cagents", "account", "info", "--json"]).unwrap();
        assert!(parsed.global.json);
        assert!(matches!(
            parsed.command,
            TopCommand::Account {
                command: AccountCommand::Info {
                    named: None,
                    refresh: false,
                    account: None,
                    provider: None,
                    ids: false,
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
        // Named in place, as every other account command takes it.
        for command in ["info", "login-history"] {
            for named in [["claude/plan1", "--json"], ["--account", "claude/plan1"]] {
                let line = ["cagents", "account", command].into_iter().chain(named);
                assert!(Cli::try_parse_from(line).is_ok(), "{command} {named:?}");
            }
            let twice = ["cagents", "account", command, "plan1", "--account", "plan2"];
            assert!(Cli::try_parse_from(twice).is_err(), "{command}");
        }
        assert!(Cli::try_parse_from(["cagents", "account", "info", "plan1", "--refresh"]).is_ok());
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
        let output = human(&report, false, None, None, None);
        assert!(output.contains("account unknown"));
        assert!(output.contains("Context: unavailable"));
        assert!(!output.contains("0%"));
        assert!(output.contains("OMP has no recorded"));
        let json = serde_json::to_value(report).unwrap();
        assert!(json["caller"]["context_limit"].is_null());
        assert!(json["caller"]["account"].is_null());
    }

    /// `account info` and `account list` name an account by its label or
    /// email as a listing shows it, so a newline can't end its line and a
    /// direction override can't turn what follows; `--json` keeps both
    /// whole.
    #[test]
    fn an_account_is_named_by_what_its_label_or_email_reads_as() {
        let account = |id: &str, label: Option<&str>, email: Option<&str>| {
            cagents::account::info::AccountInfo {
                label: label.map(str::to_owned),
                registered_identity: email.map(|email| cagents::account::Identity {
                    email: Some(email.into()),
                    ..Default::default()
                }),
                ..account_info(id)
            }
        };
        let report = Report {
            sampled_at: 0,
            caller: None,
            accounts: vec![
                account("claude/system", Some("team\nplan\u{202E}"), None),
                account(
                    "claude/a84362d7-c93d-4130-af49-34e6fd23b531",
                    Some("\u{200B}"),
                    Some("me@exam\u{200B}ple.invalid"),
                ),
                account("claude/b31315e3-0d3c-4b5e-9d6f-2f0c3f0e9a11", None, None),
            ],
            diagnostics: vec![],
        };
        let info = human(&report, false, None, None, None);
        assert!(info.contains("\nclaude  team plan (own login)\n"), "{info}");
        assert!(info.contains("\nclaude  me@example.invalid\n"), "{info}");
        assert!(
            info.contains("\nclaude  claude/b31315e3-0d3c-4b5e-9d6f-2f0c3f0e9a11\n"),
            "{info}"
        );
        assert!(
            !info.contains('\u{202E}') && !info.contains('\u{200B}'),
            "{info}"
        );

        let list = list::output(&report, None, false);
        let rows: Vec<&str> = list.human.lines().collect();
        // Three rows, then a hint that names one by a reference.
        assert_eq!(rows.len(), 6, "{}", list.human);
        assert!(rows[5].ends_with("such as --account me"), "{}", list.human);
        assert!(
            rows[1].contains("  team plan (own login)  "),
            "{}",
            list.human
        );
        assert!(rows[2].contains("  me@example.invalid  "), "{}", list.human);
        assert!(
            rows[3].contains("  claude/b31315e3-0d3c-4b5e-9d6f-2f0c3f0e9a11  "),
            "{}",
            list.human
        );
        assert_eq!(list.data["accounts"][0]["name"], "team\nplan\u{202E}");
        // A label that shows nothing gives way to the email there too.
        assert_eq!(
            list.data["accounts"][1]["name"],
            "me@exam\u{200B}ple.invalid"
        );
    }

    /// The email an account is registered with comes before the one last
    /// seen, which stands in when none is registered.
    #[test]
    fn a_registered_email_names_an_account_before_an_observed_one() {
        let identity = |email: &str| {
            Some(cagents::account::Identity {
                email: Some(email.into()),
                ..Default::default()
            })
        };
        let mut account = account_info("claude/system");
        account.observed_identity = identity("seen@example.invalid");
        assert_eq!(
            display_name(&account).as_deref(),
            Some("seen@example.invalid")
        );
        account.registered_identity = identity("registered@example.invalid");
        assert_eq!(
            display_name(&account).as_deref(),
            Some("registered@example.invalid")
        );
        account.label = Some("Work".into());
        assert_eq!(display_name(&account).as_deref(), Some("Work"));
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
                vec!["restore", "claude", "e5302f95-86a0-4ee5-8eca-fb38bb7d8e33"],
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
