//! A metadata-only projection of the existing selected-daemon AccountInfo read.
use super::*;
use cagents::{account::info::AccountInfo, agent::Provider};

pub(super) fn query(provider: Option<Provider>) -> Query {
    Query {
        provider,
        account: None,
        refresh: false,
    }
}

/// The report of every account, archived ones included. A daemon that can't
/// send those is refused rather than read as having none.
pub(super) fn read_archived(
    client: &mut ControlClient,
    authority: Authority,
    query: Query,
) -> Result<Report, AppError> {
    client
        .account_report(authority, query, true, None)
        .map_err(protocol_error)?
        .ok_or_else(|| {
            AppError::new(
                "account_list",
                "The background service on this device is too old to list archived accounts. Update cagents there, or leave out --archived.",
            )
        })
}

#[derive(Serialize)]
struct Entry<'a> {
    id: &'a cagents::account::AccountId,
    provider: &'static str,
    name: Option<&'a str>,
    /// What names this account alone on `--account` and `account default`.
    reference: String,
    default: bool,
    current: bool,
    archived: bool,
    identity_conflict: bool,
    /// The plan as the app's badge names it; null when nothing reports one.
    plan: Option<String>,
    /// The provider's raw rate-limit tier, where it reports one.
    rate_limit_tier: Option<&'a str>,
    /// How the account stands in the daemon's last reading of it.
    status: Option<Value>,
    /// What is left of the window that limits the account most; null where
    /// none says, as for an account refused with some left.
    left: Option<Left<'a>>,
    /// Unix milliseconds at which that reading was taken.
    observed_at: Option<u64>,
    /// The reading is too old, or a window has reset since, to plan on.
    stale: bool,
}

#[derive(Serialize)]
struct Left<'a> {
    window: &'a str,
    left_percent: u32,
    /// Unix seconds, as the provider reports it.
    resets_at: Option<i64>,
}

fn entry<'a>(account: &'a AccountInfo, report: &'a Report, limited: Option<Provider>) -> Entry<'a> {
    let usage = account.usage.as_ref();
    Entry {
        id: &account.id,
        provider: account.provider.executable(),
        name: super::raw_name(account),
        reference: super::reference::typeable(account, &report.accounts, limited),
        default: account.default_for_new_chats,
        current: account.selected_by_caller,
        archived: account.archived,
        identity_conflict: account.identity_conflict,
        plan: account.plan(),
        rate_limit_tier: usage
            .and_then(|usage| usage.rate_limit_tier.as_deref())
            .filter(|tier| !tier.trim().is_empty()),
        status: usage.map(|usage| super::super::fields::word(usage.status)),
        left: {
            let summary = account.summary();
            (!summary.limited_beyond)
                .then_some(summary.lead)
                .flatten()
                .map(|window| Left {
                    window: &window.label,
                    left_percent: cagents::account::percent_left(window.used),
                    resets_at: window.resets_at,
                })
        },
        observed_at: usage.map(|usage| usage.observed_at),
        stale: usage.is_some() && account.stale,
    }
}

/// The listing of `report`, read for `limited` to one provider where it
/// was, with each account's ID beside its name when `ids` asks. A provider
/// that is `missing` is said to be rather than listed; scripts get its row.
pub(super) fn output(
    report: &Report,
    limited: Option<Provider>,
    ids: bool,
    missing: &[Provider],
) -> CommandOutput {
    let accounts = report
        .accounts
        .iter()
        .map(|account| entry(account, report, limited))
        .collect::<Vec<_>>();
    let yes_no = |value| {
        if value {
            "yes".to_owned()
        } else {
            "no".to_owned()
        }
    };
    let rows: Vec<[String; 9]> = report
        .accounts
        .iter()
        .zip(&accounts)
        .filter(|(info, _)| !missing.contains(&info.provider))
        .map(|(info, account)| {
            let (mut left, resets) = super::super::sessions::allowance(
                info.summary(),
                info.standing(),
                report.sampled_at,
                true,
            );
            if account.left.is_some() && account.stale {
                left.push_str(" (stale)");
            }
            [
                account.provider.into(),
                format!(
                    "{}{}",
                    super::reference::called(info, &report.accounts),
                    if account.identity_conflict {
                        " (identity conflict)"
                    } else {
                        ""
                    }
                ),
                account.id.to_string(),
                yes_no(account.default),
                yes_no(account.current),
                yes_no(account.archived),
                account
                    .plan
                    .as_deref()
                    .and_then(super::super::format::shown)
                    .unwrap_or_else(|| "unknown".into()),
                left,
                resets.unwrap_or_else(|| "-".into()),
            ]
        })
        .collect();
    // Archived accounts are listed only where asked for or where the caller
    // runs on one, so the column shows only when one is.
    let archived = accounts.iter().any(|account| account.archived);
    let mut human = super::super::format::table_of(
        [
            "PROVIDER", "ACCOUNT", "ID", "DEFAULT", "CURRENT", "ARCHIVED", "PLAN", "LEFT", "RESETS",
        ],
        rows,
        [true, true, ids, true, true, archived, true, true, true],
        "No accounts",
    );
    if let Some(notice) = super::uninstalled::notice(missing) {
        human.push_str(&format!("\n\n{notice}"));
    }
    if let Some(example) = accounts
        .iter()
        .map(|account| account.reference.as_str())
        .find(|reference| {
            matches!(
                reference.parse::<cagents::account::reference::AccountRef>(),
                Ok(cagents::account::reference::AccountRef::Name { .. })
            )
        })
    {
        human.push_str(&format!(
            "\n\nhint: --account and `account default` take an account by the email or label shown, or the part of an email before @, such as --account {}",
            super::super::format::shell_word(example)
        ));
    }
    if !report.diagnostics.is_empty() {
        human.push_str("\n\nAccount metadata notes:\n");
        human.push_str(
            &report
                .diagnostics
                .iter()
                .map(|note| super::super::format::plain(note))
                .collect::<Vec<_>>()
                .join("\n"),
        );
    }
    CommandOutput {
        command: "account.list",
        data: json!({
            "accounts": accounts,
            "not_installed": missing.iter().map(|provider| provider.executable()).collect::<Vec<_>>(),
            "sampled_at": report.sampled_at,
            "diagnostics": report.diagnostics,
        }),
        human,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_list_uses_the_existing_framed_account_read_without_refresh_or_extra_requests() {
        use std::{os::unix::net::UnixStream, thread};
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        server_stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        server_stream
            .set_write_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        // A private scripted peer exercises the actual codec/caller. It grants
        // no host account authority and never starts a provider.
        let server = thread::spawn(move || {
            let proof = HostSessionProof {
                host_session_id: cagents::model::HostSessionId::new("account-list-peer"),
                boot_id: cagents::model::BootId::new("private-boot"),
                host_incarnation: cagents::model::HostIncarnation::new("private-incarnation"),
            };
            let connect: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert!(matches!(connect.request, ClientRequest::Connect { .. }));
            write_frame(
                &mut server_stream,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(connect.request_id),
                    proof: proof.clone(),
                    message: ServerMessage::Response {
                        response: ServerResponse::Connected {
                            proof: proof.clone(),
                            resumed: vec![],
                        },
                    },
                },
            )
            .unwrap();
            let request: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert_eq!(request.proof.as_ref(), Some(&proof));
            assert!(matches!(
                request.request,
                ClientRequest::Agent {
                    operation: cagents::agent_execution::Operation::AccountInfo(Query {
                        provider: Some(Provider::Codex),
                        account: None,
                        refresh: false,
                    }),
                    ..
                }
            ));
            let report = Report {
                sampled_at: 456,
                caller: None,
                accounts: vec![],
                diagnostics: vec![],
            };
            write_frame(
                &mut server_stream,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(request.request_id),
                    proof,
                    message: ServerMessage::Response {
                        response: ServerResponse::Agent(
                            cagents::agent_execution::Reply::AccountInfo(report),
                        ),
                    },
                },
            )
            .unwrap();
            assert!(
                read_frame::<ClientEnvelope>(&mut server_stream)
                    .unwrap()
                    .is_none(),
                "metadata read must not issue another operation"
            );
        });
        let result = ControlClient::from_stream(client_stream)
            .map_err(protocol_error)
            .and_then(|mut client| {
                super::read_report(
                    &mut client,
                    Authority::default(),
                    query(Some(Provider::Codex)),
                )
            });
        // The client is dropped before joining, including on any returned error.
        let settled = server.join();
        settled.unwrap();
        let report = result.unwrap();
        assert_eq!(output(&report, None, false, &[]).data["sampled_at"], 456);
    }

    #[test]
    fn account_list_parses_provider_and_cannot_request_a_probe() {
        let parsed = Cli::try_parse_from([
            "cagents",
            "account",
            "list",
            "--provider",
            "codex",
            "--json",
        ])
        .unwrap();
        assert!(parsed.global.json);
        let TopCommand::Account {
            command: AccountCommand::List { provider, .. },
        } = parsed.command
        else {
            panic!("account list")
        };
        assert_eq!(
            query(provider),
            Query {
                provider: Some(Provider::Codex),
                account: None,
                refresh: false
            }
        );
        assert!(Cli::try_parse_from(["cagents", "account", "list", "--refresh"]).is_err());
        assert!(
            Cli::try_parse_from(["cagents", "account", "list", "--provider", "unknown"]).is_err()
        );
    }

    /// A daemon that can't send archived accounts is told apart from one that
    /// has none, and is asked nothing.
    #[test]
    fn archived_accounts_are_refused_by_a_service_that_cannot_list_them() {
        use std::{os::unix::net::UnixStream, thread};
        let parsed = Cli::try_parse_from(["cagents", "account", "list", "--archived"]).unwrap();
        assert!(matches!(
            parsed.command,
            TopCommand::Account {
                command: AccountCommand::List { archived: true, .. },
            }
        ));
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        server_stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let server = thread::spawn(move || {
            let proof = HostSessionProof {
                host_session_id: cagents::model::HostSessionId::new("account-list-peer"),
                boot_id: cagents::model::BootId::new("private-boot"),
                host_incarnation: cagents::model::HostIncarnation::new("private-incarnation"),
            };
            let connect: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            write_frame(
                &mut server_stream,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(connect.request_id),
                    proof: proof.clone(),
                    message: ServerMessage::Response {
                        response: ServerResponse::Connected {
                            proof,
                            resumed: vec![],
                        },
                    },
                },
            )
            .unwrap();
            assert!(
                read_frame::<ClientEnvelope>(&mut server_stream)
                    .unwrap()
                    .is_none(),
                "nothing is asked of a service that can't answer"
            );
        });
        let result = ControlClient::from_stream(client_stream)
            .map_err(protocol_error)
            .and_then(|mut client| {
                super::read_archived(&mut client, Authority::default(), query(None))
            });
        server.join().unwrap();
        let error = format!("{:?}", result.unwrap_err());
        assert!(
            error.contains("too old to list archived accounts"),
            "{error}"
        );
    }

    #[test]
    fn account_list_has_an_explicit_empty_state_and_keeps_metadata_notes() {
        let report = Report {
            sampled_at: 42,
            caller: None,
            accounts: vec![],
            diagnostics: vec!["Retained account metadata is unavailable".into()],
        };
        let output = output(&report, None, false, &[]);
        assert!(
            output
                .human
                .starts_with("No accounts\n\nAccount metadata notes:")
        );
        assert_eq!(
            output.data,
            json!({"accounts": [], "sampled_at": 42, "diagnostics": report.diagnostics, "not_installed": []})
        );
    }

    #[test]
    fn account_list_preserves_default_and_archived_identity_without_usage_bodies_or_recipes() {
        let account = AccountInfo {
            id: cagents::account::Account::system(Provider::Claude).id(),
            provider: Provider::Claude,
            label: Some("My account".into()),
            registered_identity: None,
            observed_identity: None,
            identity_conflict: true,
            selected_by_caller: true,
            default_for_new_chats: true,
            archived: true,
            usage: None,
            remaining: vec![],
            credits: None,
            credits_remaining_fraction: None,
            credits_remaining: None,
            age_ms: None,
            stale: true,
            detail: Some("plan detail is not an account listing field".into()),
        };
        let output = output(
            &Report {
                sampled_at: 123,
                caller: None,
                accounts: vec![account],
                diagnostics: vec![],
            },
            None,
            false,
            &[],
        );
        assert_eq!(
            output.data["accounts"][0],
            json!({
                "id": "claude/system", "provider": "claude", "name": "My account",
                "reference": "My account",
                "default": true, "current": true, "archived": true, "identity_conflict": true,
                "plan": null, "rate_limit_tier": null, "status": null, "left": null,
                "observed_at": null, "stale": false,
            })
        );
        assert!(output.human.starts_with("PROVIDER"));
        // An archived row keeps the column that says so.
        assert!(output.human.lines().next().unwrap().contains("ARCHIVED"));
        assert!(
            output
                .human
                .contains("  My account (own login) (identity conflict)  ")
        );
        assert!(
            !output.human.contains("claude/system"),
            "no ID without --ids"
        );
        assert!(
            output.human.contains("--account 'My account'"),
            "{}",
            output.human
        );
        assert!(!output.human.contains("plan detail"));
        assert!(output.data.get("caller").is_none());
        assert!(output.data["accounts"][0].get("usage").is_none());
        assert!(output.data["accounts"][0].get("environment").is_none());
    }

    /// A command looks a name up among the accounts in use, so an archived
    /// one's name would be refused.
    #[test]
    fn an_archived_account_is_referred_to_by_its_id() {
        let id = "claude/a84362d7-c93d-4130-af49-34e6fd23b531";
        let mut account = super::super::account_info(id);
        account.label = Some("old".into());
        account.archived = true;
        let mut report = Report {
            sampled_at: 123,
            caller: None,
            accounts: vec![account],
            diagnostics: vec![],
        };
        let archived = output(&report, None, false, &[]);
        assert_eq!(archived.data["accounts"][0]["name"], "old");
        assert_eq!(archived.data["accounts"][0]["reference"], id);
        assert!(!archived.human.contains("hint:"), "{}", archived.human);
        report.accounts[0].archived = false;
        let active = output(&report, None, false, &[]);
        assert_eq!(active.data["accounts"][0]["reference"], "old");
        assert!(active.human.contains("--account old"), "{}", active.human);
    }

    /// A reading from the daemon, as `set_usage` gives an account one: taken
    /// at `observed` with `windows` of (label, used, resets_at, binding).
    fn read(
        account: &mut AccountInfo,
        status: cagents::account::UsageStatus,
        plan: (Option<&str>, Option<&str>, Option<&str>),
        windows: &[(&str, f32, i64, bool)],
        observed: u64,
        now: u64,
    ) {
        let mut snapshot = cagents::account::UsageSnapshot::state(status, "", observed);
        snapshot.detail = None;
        (
            snapshot.plan,
            snapshot.plan_display_name,
            snapshot.rate_limit_tier,
        ) = (
            plan.0.map(str::to_owned),
            plan.1.map(str::to_owned),
            plan.2.map(str::to_owned),
        );
        snapshot.windows = windows
            .iter()
            .map(
                |&(label, used, resets_at, binding)| cagents::account::UsageWindow {
                    key: label.to_lowercase(),
                    kind: if label.eq_ignore_ascii_case("session") {
                        cagents::account::WindowKind::Session
                    } else {
                        cagents::account::WindowKind::Weekly
                    },
                    label: label.into(),
                    used,
                    resets_at: Some(resets_at),
                    span_secs: None,
                    binding,
                },
            )
            .collect();
        account.set_usage(snapshot, now);
    }

    /// One model's spent allowance is not the account's, and a refusal says
    /// more than the figures read before it.
    #[test]
    fn account_list_says_what_the_app_does_of_a_spent_model_and_of_a_refusal() {
        use cagents::account::{LiveReport, claude};
        // While every limit in the recorded answer still runs.
        let now = 1_790_109_000_000;
        let answer: Value = serde_json::from_str(include_str!(
            "../../../../../fixtures/accounts/claude-get-usage.json"
        ))
        .unwrap();
        let mut usage = claude::parse_usage(&answer, now);
        let mut spent_model = super::super::account_info("claude/system");
        spent_model.set_usage(usage.clone(), now);
        let refusal = claude::parse_rate_limit_event(&json!({"status": "rejected"})).unwrap();
        assert!(LiveReport::Claude(refusal).apply(&mut usage, now, now));
        let mut refused = super::super::account_info("claude/a84362d7-c93d-4130-af49-34e6fd23b531");
        refused.set_usage(usage, now);
        let report = Report {
            sampled_at: now,
            caller: None,
            accounts: vec![spent_model, refused],
            diagnostics: vec![],
        };
        let listed = output(&report, None, false, &[]);
        let accounts = &listed.data["accounts"];
        assert_eq!(accounts[0]["left"]["window"], "Weekly");
        assert_eq!(accounts[0]["left"]["left_percent"], 10);
        assert!(listed.human.contains("10% of Weekly"), "{}", listed.human);
        assert_eq!(accounts[1]["status"], "limited");
        assert_eq!(accounts[1]["left"], Value::Null);
        assert!(listed.human.contains("  limited"), "{}", listed.human);
        // Every window is still listed, the model's too.
        let info = super::super::human(&report, false, None, None, None, &[]);
        assert_eq!(info.matches("Fable: 0% left").count(), 2, "{info}");
        assert_eq!(info.matches(" (limits this account)").count(), 1, "{info}");
        let limiting = info
            .lines()
            .find(|line| line.ends_with(" (limits this account)"))
            .unwrap();
        assert!(limiting.starts_with("  Weekly: 10% left"), "{info}");
    }

    /// An account that is out names the limit it waits for, as the app and
    /// the phone do, and one refused since its session reset is still out.
    #[test]
    fn account_list_dates_an_accounts_return_as_the_app_does() {
        use cagents::account::{UsageSnapshot, UsageStatus, UsageWindow, WindowKind};
        const HOUR: i64 = 3_600;
        let now_secs = 1_800_000_000;
        let now = now_secs as u64 * 1_000;
        let window = |key: &str, kind, label: &str, used, resets_in: i64| UsageWindow {
            key: key.into(),
            kind,
            label: label.into(),
            used,
            resets_at: Some(now_secs + resets_in),
            span_secs: None,
            binding: false,
        };
        let session =
            |used, resets_in| window("session", WindowKind::Session, "Session", used, resets_in);
        let weekly = |used| window("weekly", WindowKind::Weekly, "Weekly", used, 73 * HOUR);
        let pool = |label: &str, resets_in| {
            let key = format!("agy:{label}");
            window(&key, WindowKind::Scoped, label, 1.0, resets_in)
        };
        let pools = vec![
            pool("Gemini · 5-hour", 2 * HOUR),
            pool("Gemini · Weekly", 73 * HOUR),
            pool("Others · Weekly", 49 * HOUR),
        ];
        for (windows, allowed, left, resets, expect_back) in [
            (
                vec![session(1.0, 2 * HOUR), weekly(1.0)],
                None,
                "0% of Weekly",
                "in 3 days",
                true,
            ),
            (pools, None, "0% of Weekly", "in 3 days", false),
            // Refused a minute ago, after its session reset.
            (
                vec![session(0.9, -HOUR), weekly(0.5)],
                None,
                "limited",
                "-",
                false,
            ),
            (
                vec![session(1.0, -HOUR), weekly(0.5)],
                Some(false),
                "50% of Weekly; 5-hour: out",
                "in 3 days",
                false,
            ),
        ] {
            let mut usage = UsageSnapshot::state(UsageStatus::Limited, "", now - 60_000);
            usage.windows = windows;
            usage.ordinary_usage_allowed = allowed;
            let back_at = usage.back_at(now);
            let mut info = super::super::account_info("claude/system");
            info.set_usage(usage, now);
            let report = Report {
                sampled_at: now,
                caller: None,
                accounts: vec![info],
                diagnostics: vec![],
            };
            let listed = output(&report, None, false, &[]);
            let row = listed.human.lines().nth(1).unwrap();
            let cells: Vec<_> = row
                .split("  ")
                .map(str::trim)
                .filter(|cell| !cell.is_empty())
                .collect();
            assert_eq!(cells[cells.len() - 2..], [left, resets], "{row}");
            if resets == "-" {
                let info = super::super::human(&report, false, None, None, None, &[]);
                assert!(info.contains("% left; reset 1 hr ago ("), "{info}");
            }
            if expect_back && let Some(back_at) = back_at {
                assert_eq!(
                    listed.data["accounts"][0]["left"]["resets_at"],
                    back_at / 1_000
                );
            }
        }
    }

    /// Antigravity accounts lead with the Gemini week and append the 5-hour
    /// limit only when it is next to its end or used up, never because the
    /// third-party pool ran out.
    #[test]
    fn account_list_leads_with_antigravity_gemini_week_and_warns_only_on_critical_5h() {
        use cagents::account::{UsageSnapshot, UsageStatus, UsageWindow, WindowKind};
        const HOUR: i64 = 3_600;
        let now_secs = 1_800_000_000;
        let now = now_secs as u64 * 1_000;
        let agy = |pool: &str, bucket: &str, period: &str, used: f32, span: u64, resets_in: i64| {
            UsageWindow {
                key: format!("agy:{pool}:{bucket}"),
                kind: WindowKind::Scoped,
                label: format!("{pool} · {period}"),
                used,
                resets_at: Some(now_secs + resets_in),
                span_secs: Some(span),
                binding: false,
            }
        };
        let make = |id: &str, g_week: f32, g_5h: f32, tp_week: f32| {
            let mut usage = UsageSnapshot::state(UsageStatus::Warning, "", now - 60_000);
            usage.detail = None;
            usage.windows = vec![
                agy(
                    "Gemini Models",
                    "gemini-5h",
                    "5-hour",
                    g_5h,
                    5 * 3_600,
                    55 * 60,
                ),
                agy(
                    "Gemini Models",
                    "gemini-weekly",
                    "Weekly",
                    g_week,
                    7 * 86_400,
                    6 * 24 * HOUR,
                ),
                agy(
                    "Claude and GPT models",
                    "3p-weekly",
                    "Weekly",
                    tp_week,
                    7 * 86_400,
                    6 * 24 * HOUR,
                ),
            ];
            let mut info = AccountInfo {
                provider: Provider::Antigravity,
                ..super::super::account_info(id)
            };
            info.set_usage(usage, now);
            info
        };
        let report = Report {
            sampled_at: now,
            caller: None,
            accounts: vec![
                make("agy/system", 0.69, 0.20, 1.0),
                make("agy/11111111-1111-4111-8111-111111111111", 0.46, 0.94, 0.50),
                make("agy/22222222-2222-4222-8222-222222222222", 0.52, 1.0, 0.20),
            ],
            diagnostics: vec![],
        };
        let listed = output(&report, None, false, &[]);
        let rows: Vec<&str> = listed.human.lines().collect();
        let cells = |row: &str| -> Vec<String> {
            row.split("  ")
                .map(str::trim)
                .filter(|cell| !cell.is_empty())
                .map(str::to_owned)
                .collect()
        };
        assert_eq!(cells(rows[1])[cells(rows[1]).len() - 2], "31% of Weekly");
        assert!(
            cells(rows[2])[cells(rows[2]).len() - 2]
                .starts_with("54% of Weekly; 5-hour: 6% left (in 55 min)"),
            "{}",
            rows[2]
        );
        assert!(
            cells(rows[3])[cells(rows[3]).len() - 2]
                .starts_with("48% of Weekly; 5-hour: out (in 55 min)"),
            "{}",
            rows[3]
        );
        assert_eq!(
            listed.data["accounts"][0]["left"]["window"],
            "Gemini Models · Weekly"
        );
        assert_eq!(listed.data["accounts"][0]["left"]["left_percent"], 31);
    }

    /// The question an agent asks of `account list`: which plan is each
    /// account on, and how much is left. Plans are named as the app's badge
    /// names them, an account nothing names reads unknown rather than a
    /// guess, and another provider's plan is its own.
    #[test]
    fn account_list_names_each_plan_and_what_its_tightest_window_has_left() {
        use cagents::account::UsageStatus;
        // Unix milliseconds; the readings are a minute old.
        let now = 1_800_000_000_000;
        let hours = |n: i64| (now / 1000) as i64 + n * 3_600;
        let mut max = super::super::account_info("claude/system");
        read(
            &mut max,
            UsageStatus::Ok,
            (Some("max"), Some("Max"), Some("default_claude_max_20x")),
            &[
                ("Session", 0.25, hours(3), false),
                ("Weekly", 0.5, hours(50), false),
            ],
            now - 60_000,
            now,
        );
        let mut ultra = super::super::account_info("claude/a84362d7-c93d-4130-af49-34e6fd23b531");
        read(
            &mut ultra,
            UsageStatus::Limited,
            (None, Some("Ultra"), Some("default_claude_max_20x")),
            &[
                ("Weekly", 1.0, hours(30), true),
                ("Weekly · Fable", 0.0, hours(30), false),
            ],
            now - 60_000,
            now,
        );
        let mut signed_out =
            super::super::account_info("claude/b31315e3-0d3c-4b5e-9d6f-2f0c3f0e9a11");
        read(
            &mut signed_out,
            UsageStatus::NeedsLogin,
            (None, None, None),
            &[],
            now,
            now,
        );
        let never_read = super::super::account_info("claude/c1d2e3f4-0d3c-4b5e-9d6f-2f0c3f0e9a11");
        let mut codex = AccountInfo {
            provider: Provider::Codex,
            ..super::super::account_info("codex/system")
        };
        read(
            &mut codex,
            UsageStatus::Ok,
            (Some("prolite"), None, None),
            &[("Weekly", 0.625, hours(100), false)],
            // Old enough that its figures are no basis for a plan.
            now - 3 * 86_400_000,
            now,
        );
        // Read before its only window reset, so what it has now is unknown.
        let mut reset = super::super::account_info("claude/d1e2f3a4-0d3c-4b5e-9d6f-2f0c3f0e9a11");
        read(
            &mut reset,
            UsageStatus::Limited,
            (None, Some("Pro"), None),
            &[("Session", 1.0, hours(-1), true)],
            now - 2 * 3_600_000,
            now,
        );
        let report = Report {
            sampled_at: now,
            caller: None,
            accounts: vec![max, ultra, signed_out, never_read, codex, reset],
            diagnostics: vec![],
        };
        let output = output(&report, None, false, &[]);
        let accounts = &output.data["accounts"];
        assert_eq!(accounts[0]["plan"], "Max 20x");
        assert_eq!(accounts[0]["rate_limit_tier"], "default_claude_max_20x");
        assert_eq!(accounts[0]["status"], "ok");
        // The tightest window.
        assert_eq!(
            accounts[0]["left"],
            json!({"window": "Weekly", "left_percent": 50, "resets_at": hours(50)})
        );
        assert_eq!(accounts[0]["observed_at"], now - 60_000);
        assert_eq!(accounts[0]["stale"], false);
        // A legacy Max tier never renames a reported Ultra plan.
        assert_eq!(accounts[1]["plan"], "Ultra");
        assert_eq!(accounts[1]["status"], "limited");
        assert_eq!(accounts[1]["left"]["window"], "Weekly");
        assert_eq!(accounts[1]["left"]["left_percent"], 0);
        assert_eq!(accounts[2]["plan"], Value::Null);
        assert_eq!(accounts[2]["status"], "needs_login");
        assert_eq!(accounts[2]["left"], Value::Null);
        assert_eq!(accounts[3]["plan"], Value::Null);
        assert_eq!(accounts[3]["status"], Value::Null);
        assert_eq!(accounts[3]["stale"], false);
        assert_eq!(accounts[4]["plan"], "Pro Lite");
        assert_eq!(accounts[4]["rate_limit_tier"], Value::Null);
        assert_eq!(accounts[4]["stale"], true);

        let rows: Vec<&str> = output.human.lines().collect();
        assert_eq!(
            rows[0].split_whitespace().collect::<Vec<_>>(),
            [
                "PROVIDER", "ACCOUNT", "DEFAULT", "CURRENT", "PLAN", "LEFT", "RESETS"
            ],
            "no row is archived, so that column is left out: {}",
            output.human
        );
        let cells = |row: &str| -> Vec<String> {
            row.split("  ")
                .map(str::trim)
                .filter(|cell| !cell.is_empty())
                .map(str::to_owned)
                .collect()
        };
        assert_eq!(
            cells(rows[1]),
            [
                "claude",
                "own login",
                "no",
                "no",
                "Max 20x",
                "50% of Weekly",
                "in 2 days"
            ],
            "{}",
            output.human
        );
        // An account nothing names is called by its ID, which is then all
        // that names it.
        assert_eq!(
            cells(rows[2])[1..],
            [
                "claude/a84362d7-c93d-4130-af49-34e6fd23b531",
                "no",
                "no",
                "Ultra",
                "0% of Weekly",
                "in 1 day"
            ]
        );
        assert_eq!(cells(rows[3])[4..], ["unknown", "needs sign-in", "-"]);
        assert_eq!(cells(rows[4])[4..], ["unknown", "usage limit unknown", "-"]);
        assert_eq!(
            cells(rows[5]),
            [
                "codex",
                "own login",
                "no",
                "no",
                "Pro Lite",
                "37% of Weekly (stale)",
                "in 4 days"
            ]
        );

        assert_eq!(cells(rows[6])[4..], ["Pro", "reset since last read", "-"]);
        assert_eq!(accounts[5]["left"], Value::Null);

        // `account info` names the same plans, in its text and its JSON.
        let info = super::super::human(&report, false, None, None, None, &[]);
        assert!(
            info.contains("\nclaude  own login\n  Plan: Max 20x (reported tier default_claude_max_20x)\n  Usage: ok, as of 1 min ago (from a usage probe)\n  5-hour: 75% left; resets in 3 hr ("),
            "{info}"
        );
        assert!(
            info.contains("  Weekly: 0% left; resets in 1 day ("),
            "{info}"
        );
        assert!(info.contains(") (limits this account)"), "{info}");
        assert!(
            info.contains(
                "  Plan: Pro Lite\n  Usage: ok, as of 3 days ago (from a usage probe); stale"
            ),
            "{info}"
        );
        assert!(info.contains("\nclaude  claude/c1d2e3f4-0d3c-4b5e-9d6f-2f0c3f0e9a11\n  Plan: unknown\n  Usage: unknown (no cached reading)"), "{info}");
        // Times read relative to now, never as Unix timestamps.
        for text in [&info, &output.human] {
            let longest_number = text
                .split(|c: char| !c.is_ascii_digit())
                .map(str::len)
                .max()
                .unwrap_or(0);
            assert!(longest_number < 9, "no raw epochs: {text}");
        }
        assert!(
            info.contains(
                "; stale, read it again with `cagents account info codex/system --refresh`"
            ),
            "{info}"
        );
        assert!(
            info.contains("  5-hour: 0% left; resets 1 hr ago ("),
            "{info}"
        );
        assert!(info.contains(" (reset passed; refresh required)"), "{info}");
        let data = super::super::info_json(&report).unwrap();
        for (index, account) in accounts.as_array().unwrap().iter().enumerate() {
            assert_eq!(data["accounts"][index]["plan"], account["plan"]);
        }
    }
}
