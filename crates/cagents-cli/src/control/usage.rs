//! `cagents usage`: what agents used, counted by the selected daemon.
use super::{
    budget::{self, Fit},
    format::{clip, relative_time, visible},
    *,
};
use cagents::{
    account::info::Report as Accounts,
    control::grammar::UsageArgs,
    usage::{
        Account, Breakdown, Figures, Group, Missing, MissingReason, Query, Report, Split, Week,
        dollars, percent,
    },
};

/// How many projects or models an account's limit is put down to in text.
const NAMED: usize = 3;

pub(super) fn execute(arguments: UsageArgs) -> Result<CommandOutput, AppError> {
    let account = accounts::reference::resolve_optional(arguments.account, None)?;
    let query = Query {
        by: arguments.by,
        account: account.map(|account| account.to_string()),
        outside: !arguments.cagents_only,
        ..Query::last_days(arguments.days.into())
            .ok_or_else(|| AppError::new("usage", "The clock could not be read"))?
    };
    let mut client = control_daemon_client()?;
    let report = client
        .usage_report(effective_authority(), query.clone())
        .map_err(protocol_error)?
        .ok_or_else(|| {
            AppError::new(
                "usage_unsupported",
                "The running background service doesn't count usage yet. Update cagents there first.",
            )
        })?;
    if !human_output() {
        let mut data =
            serde_json::to_value(&report).map_err(|error| AppError::new("usage", error))?;
        data["by"] = json!(query.by);
        data["days"] = json!(query.days);
        return Ok(CommandOutput {
            command: "usage",
            human: String::new(),
            data,
        });
    }
    // Only the names come from it, and the report reads without them.
    let accounts = accounts::usage_names(&mut client).ok();
    Ok(CommandOutput {
        command: "usage",
        human: text(
            &report,
            &query,
            accounts.as_ref(),
            arguments.limit,
            cagents::chat::now_ms().unwrap_or_default(),
            budget::line_width(),
        ),
        data: Value::Null,
    })
}

fn text(
    report: &Report,
    query: &Query,
    accounts: Option<&Accounts>,
    limit: Option<usize>,
    now: u64,
    width: usize,
) -> String {
    let Some(at_ms) = report.coverage.at_ms else {
        return "Nothing has been counted yet. The background service starts reading what agents recorded a minute after it starts.".into();
    };
    let mut sections = vec![heading(query)];
    let what = match query.by {
        Breakdown::Project => "PROJECT",
        Breakdown::Model => "MODEL",
    };
    let (groups, omitted) = budget::page(report.groups.iter().collect(), limit);
    let mut rows: Vec<[String; 8]> = groups
        .iter()
        .map(|group| row(group_name(group, query.by), &group.figures))
        .collect();
    if report.groups.len() > 1 {
        rows.push(row("Total".into(), &report.total));
    }
    sections.push(budget::fitted_table(
        [
            what,
            "SHARE",
            "CHATS",
            "HELPERS",
            "RESPONSES",
            "TOKENS",
            "REPORTED COST",
            "AT API PRICES",
        ],
        rows,
        Fit::flex(0),
        width,
        "No use was recorded in these days",
    ));
    if omitted > 0 {
        let what = match query.by {
            Breakdown::Project => ["project", "projects"],
            Breakdown::Model => ["model", "models"],
        };
        sections.extend(budget::more(omitted, what, "--limit 0 shows them all"));
    }
    if !report.accounts.is_empty() {
        let rows = report
            .accounts
            .iter()
            .map(|account| {
                let (used, by) = account
                    .week
                    .as_ref()
                    .map(|week| (week_used(week, now), week_split(&week.split)))
                    .unwrap_or_default();
                [
                    account.provider.executable().to_owned(),
                    account_name(account, accounts),
                    percent(account.figures.share),
                    used,
                    by,
                ]
            })
            .collect();
        sections.push(budget::fitted_table(
            ["AGENT", "ACCOUNT", "SHARE", "WEEKLY LIMIT", "FILLED BY"],
            rows,
            Fit::flex(4),
            width,
            "",
        ));
    }
    let notes = notes(report, at_ms, now);
    if !notes.is_empty() {
        sections.push(notes.join("\n"));
    }
    sections.join("\n\n")
}

fn heading(query: &Query) -> String {
    let days = query.days.len().saturating_sub(1);
    let mut heading = if days == 1 {
        "Used today".to_owned()
    } else {
        format!(
            "Used in the last {days} days, since {}",
            date(query.from_ms())
        )
    };
    if !query.outside {
        heading.push_str(", in cagents chats only");
    }
    heading
}

fn group_name(group: &Group, by: Breakdown) -> String {
    if group.others > 0 {
        let what = match by {
            Breakdown::Project => "projects",
            Breakdown::Model => "models",
        };
        format!("{} smaller {what}", group.others)
    } else if group.name.is_empty() {
        "(not known)".into()
    } else {
        visible(&group.name)
    }
}

fn row(name: String, figures: &Figures) -> [String; 8] {
    let count = |count: u64| {
        if count > 0 {
            count.to_string()
        } else {
            String::new()
        }
    };
    let cost = |microusd: Option<u64>| microusd.map(dollars).unwrap_or_default();
    [
        name,
        percent(figures.share),
        count(figures.conversations),
        count(figures.helpers),
        count(figures.responses),
        short(figures.tokens.total()),
        cost(figures.reported_microusd),
        cost(figures.estimated_microusd),
    ]
}

/// A count to three digits, such as `1.42B`.
fn short(count: u64) -> String {
    let (value, unit) = match count {
        ..1_000 => return count.to_string(),
        1_000..1_000_000 => (count as f64 / 1e3, "K"),
        1_000_000..1_000_000_000 => (count as f64 / 1e6, "M"),
        _ => (count as f64 / 1e9, "B"),
    };
    match value {
        ..10.0 => format!("{value:.2}{unit}"),
        ..100.0 => format!("{value:.1}{unit}"),
        _ => format!("{value:.0}{unit}"),
    }
}

fn account_name(account: &Account, accounts: Option<&Accounts>) -> String {
    let named = account.id.as_ref().and_then(|id| {
        let accounts = &accounts?.accounts;
        let info = accounts.iter().find(|info| info.id == *id)?;
        Some(accounts::reference::called(info, accounts))
    });
    named.unwrap_or_else(|| match account.key.split_once(':') {
        Some((_, "")) => "(a key of its own)".into(),
        Some((_, home)) => format::home_shortened(&visible(home)),
        None => visible(&account.key),
    })
}

fn week_used(week: &Week, now: u64) -> String {
    let resets = week
        .resets_at_ms
        .and_then(|at| u64::try_from(at).ok())
        .map(|at| {
            if at > now {
                format!(", resets {}", relative_time(at, now))
            } else {
                ", reset since".into()
            }
        })
        .unwrap_or_default();
    format!("{} used{resets}", percent(week.used))
}

fn week_split(split: &Split) -> String {
    match split {
        Split::Explained { groups, elsewhere } => {
            let mut parts: Vec<String> = groups
                .iter()
                .take(NAMED)
                .map(|(name, part)| {
                    let name = if name.is_empty() { "(not known)" } else { name };
                    format!("{} {}", clip(&visible(name), 30), percent(*part))
                })
                .collect();
            let rest: f64 = groups.iter().skip(NAMED).map(|(_, part)| part).sum();
            if rest > 0.0 {
                parts.push(format!("others {}", percent(rest)));
            }
            if *elsewhere >= 0.005 {
                parts.push(format!("elsewhere {}", percent(*elsewhere)));
            }
            parts.join(", ")
        }
        Split::Unexplained => "can't tell: it doesn't follow the use here".into(),
        Split::TooEarly => "too early to tell".into(),
    }
}

/// What the figures leave out, and how to read them.
fn notes(report: &Report, at_ms: i64, now: u64) -> Vec<String> {
    let mut notes = Vec::new();
    let coverage = &report.coverage;
    if coverage.left > 0 {
        let since = coverage
            .since_ms
            .map(|since| format!(" Everything since {} is counted.", date(since)))
            .unwrap_or_default();
        notes.push(format!(
            "Still reading older records, {} left.{since}",
            coverage.left
        ));
    } else if let Ok(at) = u64::try_from(at_ms)
        && now.saturating_sub(at) > 15 * 60_000
    {
        notes.push(format!("Last counted {}.", relative_time(at, now)));
    }
    if !report.missing.is_empty() {
        let missing: Vec<String> = report.missing.iter().map(missing).collect();
        notes.push(format!("No figures for {}.", missing.join(", ")));
    }
    if !report.unpriced.is_empty() {
        notes.push(format!(
            "No price is known for {}, so {} tokens have no share or cost.",
            report
                .unpriced
                .iter()
                .map(|model| visible(model))
                .collect::<Vec<_>>()
                .join(", "),
            short(report.total.unpriced_tokens)
        ));
    } else if report.total.unpriced_tokens > 0 {
        notes.push(format!(
            "{} tokens have no share or cost: which model used them isn't known.",
            short(report.total.unpriced_tokens)
        ));
    }
    if report.total.reported_microusd.is_some() {
        notes.push(
            "Reported cost is what an agent's own program said, which it may say on a \
             subscription too. Turns with one are left out of the cost at API prices."
                .into(),
        );
    }
    if report.total.estimated_microusd.is_some() {
        notes.push(
            "What use would cost at API prices is an estimate: a subscription isn't charged it."
                .into(),
        );
    }
    notes
}

fn missing(missing: &Missing) -> String {
    let chats = if missing.conversations == 1 {
        "chat"
    } else {
        "chats"
    };
    let why = match missing.reason {
        MissingReason::NotKept => "which keeps none",
        MissingReason::NoRecord => "never answered, or deleted before it was counted",
    };
    format!(
        "{} {} {chats} ({why})",
        missing.conversations,
        missing.provider.label()
    )
}

/// The local day of a moment, such as `Dec 3`.
fn date(at_ms: i64) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    cagents::chat::local_time(at_ms.div_euclid(1_000))
        .map(|at| format!("{} {}", MONTHS[at.month], at.day))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use cagents::{agent::Provider, usage::Coverage};

    const NOW: u64 = 1_796_119_200_000;

    fn query() -> Query {
        Query {
            days: vec![0, 86_400_000, 172_800_000],
            by: Breakdown::Project,
            account: None,
            outside: true,
        }
    }

    fn figures(share: f64) -> Figures {
        Figures {
            share,
            conversations: 3,
            responses: 40,
            estimated_microusd: Some(1_230_000),
            ..Figures::default()
        }
    }

    fn report() -> Report {
        let group = |name: &str, share| Group {
            name: name.into(),
            figures: figures(share),
            ..Group::default()
        };
        Report {
            coverage: Coverage {
                at_ms: i64::try_from(NOW).ok(),
                since_ms: None,
                left: 0,
            },
            total: figures(1.0),
            groups: vec![group("shop", 0.742), group("site", 0.004)],
            ..Report::default()
        }
    }

    fn shown(report: &Report, limit: Option<usize>) -> String {
        text(report, &query(), None, limit, NOW, 120)
    }

    #[test]
    fn it_reads_at_a_glance() {
        let shown = shown(&report(), None);
        let lines: Vec<&str> = shown.lines().collect();
        assert!(lines[0].starts_with("Used in the last 2 days, since "));
        assert!(lines[2].starts_with("PROJECT"), "{shown}");
        assert!(
            lines[3].contains("shop") && lines[3].contains("74%") && lines[3].contains("$1.23"),
            "{shown}"
        );
        assert!(lines[4].contains("<1%"), "{shown}");
        assert!(lines[5].starts_with("Total"), "{shown}");
        // No provider reported a cost, so there is no column for it.
        assert!(!shown.contains("REPORTED"), "{shown}");
    }

    #[test]
    fn it_says_what_the_figures_leave_out() {
        let mut report = report();
        report.coverage.left = 312;
        report.coverage.since_ms = Some(1_796_000_000_000);
        report.missing = vec![Missing {
            provider: Provider::Antigravity,
            reason: MissingReason::NotKept,
            conversations: 1,
        }];
        report.unpriced = vec!["house-model".into()];
        report.total.unpriced_tokens = 5_120;
        let shown = shown(&report, None);
        assert!(shown.contains("312 left. Everything since "), "{shown}");
        assert!(
            shown.contains("1 Antigravity chat (which keeps none)"),
            "{shown}"
        );
        assert!(shown.contains("house-model, so 5.12K tokens"), "{shown}");
        report.unpriced.clear();
        let shown = self::shown(&report, None);
        assert!(shown.contains("5.12K tokens have no share"), "{shown}");
    }

    #[test]
    fn a_daemon_that_has_not_counted_yet_shows_no_figures() {
        let shown = shown(&Report::default(), None);
        assert!(shown.starts_with("Nothing has been counted yet"), "{shown}");
    }

    #[test]
    fn a_short_page_says_how_to_see_the_rest() {
        let shown = shown(&report(), Some(1));
        assert!(!shown.contains("site"), "{shown}");
        assert!(
            shown.contains("+1 more project (--limit 0 shows them all)"),
            "{shown}"
        );
    }

    #[test]
    fn a_limit_is_split_only_where_the_report_does() {
        let mut report = report();
        let account = |week| Account {
            id: None,
            key: "claude:/srv/home".into(),
            provider: Provider::Claude,
            figures: figures(1.0),
            week: Some(week),
        };
        report.accounts = vec![account(Week {
            used: 0.4,
            resets_at_ms: i64::try_from(NOW + 2 * 86_400_000).ok(),
            split: Split::Explained {
                groups: vec![("shop".into(), 0.3)],
                elsewhere: 0.1,
            },
        })];
        let explained = shown(&report, None);
        assert!(
            explained.contains("40% used, resets in 2 days"),
            "{explained}"
        );
        assert!(explained.contains("shop 30%, elsewhere 10%"), "{explained}");
        report.accounts = vec![account(Week {
            used: 0.4,
            resets_at_ms: None,
            split: Split::Unexplained,
        })];
        let unexplained = shown(&report, None);
        assert!(unexplained.contains("can't tell"), "{unexplained}");
    }

    #[test]
    fn counts_are_short() {
        assert_eq!(
            [0, 999, 1_420, 38_400, 912_000_000, 4_200_000_000].map(short),
            ["0", "999", "1.42K", "38.4K", "912M", "4.20B"]
        );
    }
}
