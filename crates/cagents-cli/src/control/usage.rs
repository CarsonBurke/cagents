//! `cagents usage`: what agents used, counted by the selected daemon.
use super::{
    budget::{self, Fit},
    format::{clip, relative_time, visible},
    *,
};
use cagents::{
    account::info::Report as Accounts,
    agent::Provider,
    control::grammar::UsageArgs,
    usage::{
        Account, Breakdown, Conversation, Figures, Group, Missing, MissingReason, Query, Report,
        Split, Week, dollars, model_name, percent,
    },
};

/// How many projects or models an account's limit is put down to in text.
const NAMED: usize = 3;
/// How many top chats text mode shows by default; `--limit` overrides it.
const TOP_CHATS: usize = 5;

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
        return Ok(CommandOutput {
            command: "usage",
            human: String::new(),
            data: json_data(report, &query, arguments.limit)?,
        });
    }
    // Only the names come from these, and the report reads without them.
    let accounts = accounts::usage_names(&mut client).ok();
    let models = models::fetch_report(&mut client, effective_authority(), None, None, false)
        .ok()
        .flatten();
    let models = ModelNames::of(models);
    Ok(CommandOutput {
        command: "usage",
        human: text(
            &report,
            &query,
            accounts.as_ref(),
            &models,
            arguments.limit,
            cagents::chat::now_ms().unwrap_or_default(),
            budget::line_width(),
        ),
        data: Value::Null,
    })
}

/// What models are called, as the app's model picker calls them.
#[derive(Default)]
struct ModelNames(Vec<(Provider, Vec<cagents::model_catalog::ModelEntry>)>);

impl ModelNames {
    fn of(catalog: Option<cagents::model_catalog::Report>) -> Self {
        Self(
            catalog
                .into_iter()
                .flat_map(|catalog| catalog.providers)
                .map(|listed| (listed.provider, listed.models))
                .collect(),
        )
    }

    /// What the model `id` of `provider`, or of any where that isn't known, is
    /// called. One no longer listed is named after its ID.
    fn name(&self, provider: Option<Provider>, id: &str) -> String {
        self.0
            .iter()
            .filter(|(listed, _)| provider.is_none_or(|provider| provider == *listed))
            .flat_map(|(_, models)| models)
            .find(|model| model.id == id)
            .and_then(|model| format::shown(&model.label))
            .unwrap_or_else(|| visible(&model_name(id)))
    }
}

fn json_data(mut report: Report, query: &Query, limit: Option<usize>) -> Result<Value, AppError> {
    // Scripts get every group and chat unless they ask for fewer.
    let omitted = limit.map(|limit| {
        let cap = budget::rows(Some(limit));
        let groups = omitted_groups(&report.groups[cap.min(report.groups.len())..]);
        let conversations = report.conversations.len().saturating_sub(cap);
        report.groups.truncate(cap);
        report.conversations.truncate(cap);
        (groups, conversations)
    });
    let mut data = serde_json::to_value(&report).map_err(|error| AppError::new("usage", error))?;
    data["by"] = json!(query.by);
    data["days"] = json!(query.days);
    if let Some((groups, conversations)) = omitted {
        data["omitted_groups"] = json!(groups);
        data["omitted_conversations"] = json!(conversations);
    }
    Ok(data)
}

fn text(
    report: &Report,
    query: &Query,
    accounts: Option<&Accounts>,
    models: &ModelNames,
    limit: Option<usize>,
    now: u64,
    width: usize,
) -> String {
    let Some(at_ms) = report.coverage.at_ms else {
        return "Nothing has been counted yet. The background service starts reading what agents recorded a minute after it starts.".into();
    };
    let selected_account = query.account.as_deref();
    let account_label =
        selected_account.map(|selected| selected_account_label(selected, report, accounts));
    let mut sections = vec![heading(query, account_label.as_deref())];
    let what = match query.by {
        Breakdown::Project => "PROJECT",
        Breakdown::Model => "MODEL",
    };
    let (groups, _) = budget::page(report.groups.iter().collect(), limit);
    let omitted = omitted_groups(&report.groups[groups.len()..]);
    let names: Vec<String> = groups
        .iter()
        .map(|group| group_name(group, query.by, models))
        .collect();
    let mut rows: Vec<[String; 8]> = groups
        .iter()
        .zip(&names)
        .map(|(group, name)| {
            // Two releases of one model can be called the same.
            let alike = names.iter().filter(|other| *other == name).count() > 1;
            let name = if alike && query.by == Breakdown::Model && !group.name.is_empty() {
                visible(&group.name)
            } else {
                name.clone()
            };
            row(name, &group.figures)
        })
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
            api_prices(report),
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
    if let Some(chats) = conversations_section(report, models, limit, width) {
        sections.push(chats);
    }
    if !report.accounts.is_empty() {
        let rows = report
            .accounts
            .iter()
            .map(|account| {
                let (used, by) = account
                    .week
                    .as_ref()
                    .map(|week| {
                        let named = |name: &str| match query.by {
                            Breakdown::Model => models.name(Some(account.provider), name),
                            Breakdown::Project => visible(name),
                        };
                        (week_used(week, now), week_split(&week.split, named))
                    })
                    .unwrap_or_default();
                let mut name = account_name(account, accounts);
                if selected_account.is_some_and(|selected| is_selected_account(account, selected)) {
                    name.push_str(" (shown)");
                }
                [
                    account.provider.executable().to_owned(),
                    name,
                    share(&account.figures),
                    used,
                    by,
                ]
            })
            .collect();
        let table = budget::fitted_table(
            ["AGENT", "ACCOUNT", "SHARE", "WEEKLY LIMIT", "FILLED BY"],
            rows,
            Fit::flex(4),
            width,
            "",
        );
        if selected_account.is_some() {
            sections.push(format!("All accounts (share of all use):\n{table}"));
        } else {
            sections.push(table);
        }
    }
    let notes = notes(report, models, at_ms, now);
    if !notes.is_empty() {
        sections.push(notes.join("\n"));
    }
    sections.join("\n\n")
}

/// The heading over the estimates. Beside a reported cost they are for the
/// other turns alone.
fn api_prices(report: &Report) -> &'static str {
    if report.total.reported_microusd.is_some() {
        "REST AT API PRICES"
    } else {
        "AT API PRICES"
    }
}

fn omitted_groups(groups: &[Group]) -> usize {
    groups
        .iter()
        .map(|group| usize::try_from(group.others.max(1)).unwrap_or(usize::MAX))
        .fold(0usize, usize::saturating_add)
}

fn heading(query: &Query, account: Option<&str>) -> String {
    let days = query.days.len().saturating_sub(1);
    let mut heading = if days == 1 {
        "Used today".to_owned()
    } else {
        format!(
            "Used in the last {days} days, since {}",
            date(query.from_ms())
        )
    };
    if let Some(account) = account {
        heading.push_str(", on ");
        heading.push_str(account);
    }
    if !query.outside {
        heading.push_str(", in cagents chats only");
    }
    heading
}

fn is_selected_account(account: &Account, selected: &str) -> bool {
    account.key == selected
        || account
            .id
            .as_ref()
            .is_some_and(|id| id.as_str() == selected)
}

fn selected_account_label(selected: &str, report: &Report, accounts: Option<&Accounts>) -> String {
    if let Some(account) = report
        .accounts
        .iter()
        .find(|account| is_selected_account(account, selected))
    {
        return format!(
            "{} {}",
            account.provider.executable(),
            account_name(account, accounts)
        );
    }
    if let Some(accounts) = accounts
        && let Some(info) = accounts
            .accounts
            .iter()
            .find(|info| info.id.as_str() == selected)
    {
        return format!(
            "{} {}",
            info.provider.executable(),
            accounts::reference::called(info, &accounts.accounts)
        );
    }
    match selected.split_once(':') {
        Some((provider, "")) => format!("{} (a key of its own)", visible(provider)),
        Some((provider, home)) => format!(
            "{} {}",
            visible(provider),
            format::home_shortened(&visible(home))
        ),
        None => visible(selected),
    }
}

fn conversations_section(
    report: &Report,
    models: &ModelNames,
    limit: Option<usize>,
    width: usize,
) -> Option<String> {
    if report.conversations.is_empty() {
        return None;
    }
    let chat_limit = match limit {
        Some(0) => usize::MAX,
        Some(rows) => rows,
        None => TOP_CHATS,
    };
    let shown = chat_limit.min(report.conversations.len());
    let omitted = report.conversations.len() - shown;
    let rows: Vec<[String; 8]> = report.conversations[..shown]
        .iter()
        .map(|conversation| conversation_row(conversation, models))
        .collect();
    let table = budget::fitted_table(
        [
            "CHAT",
            "PROJECT",
            "WORKTREE",
            "MODEL",
            "SHARE",
            "TOKENS",
            "REPORTED COST",
            api_prices(report),
        ],
        rows,
        Fit {
            flex: 0,
            paths: &[1, 2],
        },
        width,
        "",
    );
    let total_exceeds_returned = u64::try_from(report.conversations.len())
        .is_ok_and(|returned| report.total.conversations > returned);
    let label = if omitted == 0 && total_exceeds_returned {
        format!(
            "Top {} of {} chats:",
            report.conversations.len(),
            report.total.conversations
        )
    } else {
        "Top chats:".to_owned()
    };
    let mut section = format!("{label}\n{table}");
    let more = if total_exceeds_returned {
        let detail = format!("--limit 0 shows top {}", report.conversations.len());
        budget::more(omitted, ["top chat", "top chats"], &detail)
    } else {
        budget::more(omitted, ["chat", "chats"], "--limit 0 shows them all")
    };
    if let Some(more) = more {
        section.push('\n');
        section.push_str(&more);
    }
    Some(section)
}

fn conversation_row(conversation: &Conversation, models: &ModelNames) -> [String; 8] {
    let project = format::shown(&conversation.project).unwrap_or_else(|| "(not known)".into());
    let worktree = conversation
        .worktree
        .as_deref()
        .and_then(format::shown)
        .unwrap_or_default();
    [
        conversation_name(conversation),
        project,
        worktree,
        conversation_models(conversation, models),
        share(&conversation.figures),
        short(conversation.figures.tokens.total()),
        reported_cost(&conversation.figures),
        estimated_cost(&conversation.figures),
    ]
}

fn conversation_name(conversation: &Conversation) -> String {
    let name = conversation
        .title
        .as_deref()
        .and_then(format::shown)
        .unwrap_or_else(|| {
            let provider = conversation.provider.executable();
            match format::shown(&conversation.session) {
                Some(session) => format!(
                    "{provider} {}",
                    format::prefix(&session, format::MIN_ABBREVIATION)
                ),
                None if !conversation.hosted => provider.to_owned(),
                None => format!("{provider} (unnamed)"),
            }
        });
    if conversation.hosted {
        name
    } else {
        format!("{name} (outside)")
    }
}

fn conversation_models(conversation: &Conversation, names: &ModelNames) -> String {
    let mut shown = conversation
        .models
        .iter()
        .filter(|model| format::shown(model).is_some())
        .map(|model| names.name(Some(conversation.provider), model));
    let Some(first) = shown.next() else {
        return String::new();
    };
    let rest = shown.count();
    if rest > 0 {
        format!("{} +{rest}", clip(&first, 20))
    } else {
        clip(&first, 24)
    }
}

fn group_name(group: &Group, by: Breakdown, models: &ModelNames) -> String {
    if group.others > 0 {
        let what = match (by, group.others == 1) {
            (Breakdown::Project, true) => "project",
            (Breakdown::Project, false) => "projects",
            (Breakdown::Model, true) => "model",
            (Breakdown::Model, false) => "models",
        };
        format!("{} smaller {what}", group.others)
    } else if group.name.is_empty() {
        "(not known)".into()
    } else if by == Breakdown::Model {
        models.name(group.provider, &group.name)
    } else {
        visible(&group.name)
    }
}

fn reported_cost(figures: &Figures) -> String {
    figures
        .reported_microusd
        .map(dollars)
        .unwrap_or_else(|| "-".into())
}

fn estimated_cost(figures: &Figures) -> String {
    match figures.estimated_microusd {
        Some(microusd) => dollars(microusd),
        None if figures.unpriced_tokens > 0 => "unknown".into(),
        None => "-".into(),
    }
}

/// The part of everything used, which nothing tells of use without a price.
fn share(figures: &Figures) -> String {
    if figures.share > 0.0 {
        percent(figures.share)
    } else if figures.unpriced_tokens > 0 {
        "unknown".into()
    } else {
        percent(0.0)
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
    [
        name,
        share(figures),
        count(figures.conversations),
        count(figures.helpers),
        count(figures.responses),
        short(figures.tokens.total()),
        reported_cost(figures),
        estimated_cost(figures),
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

fn week_split(split: &Split, named: impl Fn(&str) -> String) -> String {
    match split {
        Split::Explained { groups, elsewhere } => {
            let mut parts: Vec<String> = groups
                .iter()
                .take(NAMED)
                .map(|(name, part)| {
                    let name = if name.is_empty() {
                        "(not known)".into()
                    } else {
                        named(name)
                    };
                    format!("{} {}", clip(&name, 30), percent(*part))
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
fn notes(report: &Report, models: &ModelNames, at_ms: i64, now: u64) -> Vec<String> {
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
    if !report.unpriced.is_empty() && report.total.unpriced_tokens > 0 {
        notes.push(format!(
            "No price is known for {}, so {} tokens have no share or cost.",
            report
                .unpriced
                .iter()
                .map(|model| models.name(None, model))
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
    use cagents::usage::Coverage;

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
        text(
            report,
            &query(),
            None,
            &ModelNames::default(),
            limit,
            NOW,
            120,
        )
    }

    fn listed(provider: Provider, models: &[(&str, &str)]) -> ModelNames {
        let models = models
            .iter()
            .map(|(id, label)| cagents::model_catalog::ModelEntry {
                id: (*id).into(),
                label: (*label).into(),
                reasoning: Vec::new(),
                default: false,
                accounts: Vec::new(),
                available_accounts: 0,
            })
            .collect();
        ModelNames(vec![(provider, models)])
    }

    #[test]
    fn a_model_has_one_name_throughout() {
        let names = listed(
            Provider::Antigravity,
            &[("gemini-4-neon", "Gemini Neon"), ("gemini-unnamed", " ")],
        );
        let mut report = report();
        let unpriced = Figures {
            share: 0.0,
            estimated_microusd: None,
            unpriced_tokens: 149_000_000,
            tokens: cagents::usage::Tokens {
                output: 149_000_000,
                ..Default::default()
            },
            ..figures(0.0)
        };
        let group = |provider, name: &str, figures| Group {
            name: name.into(),
            provider: Some(provider),
            figures,
            ..Group::default()
        };
        report.groups = vec![
            group(Provider::Claude, "claude-opus-5-6", figures(1.0)),
            group(Provider::Antigravity, "gemini-4-neon", unpriced),
            group(Provider::Antigravity, "gemini-unnamed", unpriced),
        ];
        report.unpriced = vec!["gemini-4-neon".into(), "gemini-unnamed".into()];
        report.total.unpriced_tokens = 2 * unpriced.unpriced_tokens;
        let query = Query {
            by: Breakdown::Model,
            ..query()
        };
        let shown = text(&report, &query, None, &names, None, NOW, 120);
        assert!(!shown.contains("claude-opus-5-6"), "{shown}");
        assert!(shown.contains("Opus 5.6 "), "{shown}");
        // Its share isn't none: nothing tells it.
        let neon = shown
            .lines()
            .find(|line| line.starts_with("Gemini Neon "))
            .unwrap();
        assert!(!neon.contains("0%") && neon.contains("unknown"), "{shown}");
        assert!(
            shown.contains("No price is known for Gemini Neon, gemini-unnamed, so"),
            "{shown}"
        );

        // Two releases that are called the same go by their IDs.
        report.groups = ["claude-opus-5-6", "claude-opus-5-6-20261101"]
            .map(|id| group(Provider::Claude, id, figures(0.5)))
            .into();
        let shown = text(&report, &query, None, &names, None, NOW, 120);
        assert!(shown.contains("claude-opus-5-6 "), "{shown}");
        assert!(shown.contains("claude-opus-5-6-20261101 "), "{shown}");
    }

    #[test]
    fn free_use_and_use_without_a_price_are_told_apart() {
        let mut figures = figures(0.0);
        figures.tokens.output = 72_100;
        assert_eq!(share(&figures), "0%");
        figures.unpriced_tokens = 12;
        assert_eq!(share(&figures), "unknown");
        figures.share = 0.25;
        assert_eq!(share(&figures), "25%");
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
    fn estimates_beside_a_reported_cost_are_headed_as_the_rest() {
        let mut report = report();
        report.groups[0].figures.reported_microusd = Some(500_000);
        report.total.reported_microusd = Some(500_000);
        report.conversations = vec![Conversation {
            provider: Provider::Claude,
            session: "c1".into(),
            title: Some("Fix invoice totals".into()),
            hosted: true,
            project: "shop".into(),
            worktree: None,
            models: vec!["claude-opus-5-6".into()],
            from_ms: 0,
            until_ms: 1,
            figures: report.groups[0].figures,
        }];
        let both = shown(&report, None);
        assert_eq!(
            both.matches("REPORTED COST  REST AT API PRICES").count(),
            2,
            "{both}"
        );

        report.groups[0].figures.reported_microusd = None;
        report.conversations[0].figures.reported_microusd = None;
        report.total.reported_microusd = None;
        let estimated = shown(&report, None);
        assert!(!estimated.contains("REST AT"), "{estimated}");
        assert_eq!(estimated.matches("AT API PRICES").count(), 2, "{estimated}");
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

    #[test]
    fn an_account_filter_is_named_in_the_heading_and_marked_in_the_accounts_table() {
        let info = |id: &str, provider, label: Option<&str>| cagents::account::info::AccountInfo {
            id: id.parse().unwrap(),
            provider,
            label: label.map(str::to_owned),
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
        };
        let work_id = "claude/98e4e119-5b1f-4657-a63c-7b3e581dca83";
        let accounts = Accounts {
            sampled_at: NOW,
            caller: None,
            accounts: vec![
                info(work_id, Provider::Claude, Some("work")),
                info("codex/system", Provider::Codex, None),
            ],
            diagnostics: vec![],
        };
        let mut report = report();
        report.accounts = vec![
            Account {
                id: Some(work_id.parse().unwrap()),
                key: "claude:/srv/work".into(),
                provider: Provider::Claude,
                figures: figures(0.7),
                week: None,
            },
            Account {
                id: Some("codex/system".parse().unwrap()),
                key: "codex:/srv/system".into(),
                provider: Provider::Codex,
                figures: figures(0.3),
                week: None,
            },
        ];
        let query = Query {
            account: Some(work_id.into()),
            ..query()
        };
        let shown = text(
            &report,
            &query,
            Some(&accounts),
            &ModelNames::default(),
            None,
            NOW,
            120,
        );
        let heading_line = shown.lines().next().unwrap();
        assert!(heading_line.contains(", on claude work"), "{shown}");
        assert!(
            shown.contains("All accounts (share of all use):"),
            "{shown}"
        );
        assert!(shown.contains("work (shown)"), "{shown}");
        assert!(!shown.contains("own login (shown)"), "{shown}");

        // When the filtered account had no recorded use in the period, the
        // heading still names it and the unfiltered table stays clear.
        report.groups.clear();
        report.accounts.remove(0);
        let empty = text(
            &report,
            &query,
            Some(&accounts),
            &ModelNames::default(),
            None,
            NOW,
            120,
        );
        assert!(
            empty.lines().next().unwrap().contains(", on claude work"),
            "{empty}"
        );
        assert!(
            empty.contains("No use was recorded in these days"),
            "{empty}"
        );
        assert!(
            empty.contains("All accounts (share of all use):"),
            "{empty}"
        );
    }

    #[test]
    fn a_truncated_page_counts_folded_small_groups_by_how_many_they_stand_for() {
        let mut report = report();
        report.groups.push(Group {
            others: 3,
            figures: figures(0.05),
            ..Group::default()
        });
        let one = shown(&report, Some(1));
        assert!(
            one.contains("+4 more projects (--limit 0 shows them all)"),
            "{one}"
        );
        let two = shown(&report, Some(2));
        assert!(
            two.contains("+3 more projects (--limit 0 shows them all)"),
            "{two}"
        );
        let all = shown(&report, Some(0));
        assert!(all.contains("3 smaller projects"), "{all}");
        assert!(!all.contains("more project"), "{all}");
    }

    #[test]
    fn top_chats_show_project_worktree_model_and_cost_and_respect_limit() {
        let chat = |session: &str,
                    title: Option<&str>,
                    hosted,
                    worktree: Option<&str>,
                    models: &[&str],
                    share,
                    output,
                    reported_microusd,
                    estimated_microusd| Conversation {
            provider: Provider::Claude,
            session: session.into(),
            title: title.map(str::to_owned),
            hosted,
            project: "shop".into(),
            worktree: worktree.map(str::to_owned),
            models: models.iter().map(|model| (*model).to_owned()).collect(),
            from_ms: 0,
            until_ms: 1,
            figures: Figures {
                share,
                tokens: cagents::usage::Tokens {
                    output,
                    ..cagents::usage::Tokens::default()
                },
                reported_microusd,
                estimated_microusd,
                ..Figures::default()
            },
        };
        let mut report = report();
        report.total.conversations = 6;
        report.conversations = vec![
            chat(
                "11111111-1111-4111-8111-111111111111",
                Some("Fix invoice totals"),
                true,
                Some("fix-totals"),
                &["claude-opus-5-6"],
                0.45,
                120_000,
                None,
                Some(2_400_000),
            ),
            chat(
                "8d4f2a8e-3c55-4b8e-9d2a-1f0c6b7e5a10",
                None,
                false,
                None,
                &["claude-sonnet-5-6", "claude-haiku-5-5"],
                0.25,
                80_000,
                Some(500_000),
                None,
            ),
            chat(
                "22222222-2222-4222-8222-222222222222",
                Some("Task 3"),
                true,
                None,
                &["claude-opus-5-6"],
                0.10,
                20_000,
                None,
                Some(400_000),
            ),
            chat(
                "33333333-3333-4333-8333-333333333333",
                Some("Task 4"),
                true,
                None,
                &["claude-opus-5-6"],
                0.08,
                15_000,
                None,
                Some(300_000),
            ),
            chat(
                "44444444-4444-4444-8444-444444444444",
                Some("Task 5"),
                true,
                None,
                &["claude-opus-5-6"],
                0.07,
                10_000,
                None,
                Some(200_000),
            ),
            chat(
                "55555555-5555-4555-8555-555555555555",
                Some("Task 6"),
                true,
                None,
                &["claude-opus-5-6"],
                0.05,
                5_000,
                None,
                Some(100_000),
            ),
        ];
        let default = shown(&report, None);
        assert!(default.contains("Top chats:\nCHAT"), "{default}");
        assert!(
            default.contains("Fix invoice totals")
                && default.contains("fix-totals")
                && default.contains("Opus 5.6")
                && default.contains("45%")
                && default.contains("120K")
                && default.contains("$2.40"),
            "{default}"
        );
        assert!(
            default.contains("claude 8d4f2a8e (outside)")
                && default.contains("Sonnet 5.6 +1")
                && default.contains("25%")
                && default.contains("$0.50"),
            "{default}"
        );
        assert!(!default.contains("Task 6"), "{default}");
        assert!(
            default.contains("+1 more chat (--limit 0 shows them all)"),
            "{default}"
        );

        let all = shown(&report, Some(0));
        assert!(all.contains("Task 6"), "{all}");
        assert!(!all.contains("more chat"), "{all}");

        report.total.conversations = 20;
        let capped = shown(&report, None);
        assert!(
            capped.contains("+1 more top chat (--limit 0 shows top 6)"),
            "{capped}"
        );
        let all_capped = shown(&report, Some(0));
        assert!(all_capped.contains("Top 6 of 20 chats:"), "{all_capped}");
    }

    #[test]
    fn zero_unpriced_tokens_does_not_print_a_zero_token_warning() {
        let mut report = report();
        report.unpriced = vec!["house-model".into()];
        report.total.unpriced_tokens = 0;
        let shown = shown(&report, None);
        assert!(!shown.contains("0 tokens"), "{shown}");
        assert!(!shown.contains("No price is known"), "{shown}");
    }

    #[test]
    fn json_respects_explicit_limit_and_keeps_all_by_default() {
        let chat = |session: &str| Conversation {
            provider: Provider::Claude,
            session: session.into(),
            title: Some(session.into()),
            hosted: true,
            project: "shop".into(),
            worktree: None,
            models: vec!["claude-opus-5-6".into()],
            from_ms: 0,
            until_ms: 1,
            figures: figures(0.25),
        };
        let mut report = report();
        report.groups.push(Group {
            others: 3,
            figures: figures(0.05),
            ..Group::default()
        });
        report.conversations = vec![chat("c1"), chat("c2"), chat("c3")];

        let query = query();
        let all = json_data(report.clone(), &query, None).unwrap();
        assert_eq!(all["groups"].as_array().unwrap().len(), 3);
        assert_eq!(all["conversations"].as_array().unwrap().len(), 3);
        assert!(all.get("omitted_groups").is_none());
        assert!(all.get("omitted_conversations").is_none());
        assert_eq!(all["by"], "project");
        assert_eq!(all["days"], json!(query.days));

        let limited = json_data(report.clone(), &query, Some(1)).unwrap();
        assert_eq!(limited["groups"].as_array().unwrap().len(), 1);
        assert_eq!(limited["groups"][0]["name"], "shop");
        assert_eq!(limited["conversations"].as_array().unwrap().len(), 1);
        assert_eq!(limited["conversations"][0]["session"], "c1");
        assert_eq!(limited["omitted_groups"], 4);
        assert_eq!(limited["omitted_conversations"], 2);

        let unlimited = json_data(report, &query, Some(0)).unwrap();
        assert_eq!(unlimited["groups"].as_array().unwrap().len(), 3);
        assert_eq!(unlimited["conversations"].as_array().unwrap().len(), 3);
        assert_eq!(unlimited["omitted_groups"], 0);
        assert_eq!(unlimited["omitted_conversations"], 0);
    }

    #[test]
    fn unknown_and_not_applicable_costs_are_explicit_and_json_stays_compatible() {
        let mut report = report();
        // Group 0 has a reported cost covering all turns (estimated N/A -> "-").
        report.groups[0].figures.reported_microusd = Some(500_000);
        report.groups[0].figures.estimated_microusd = None;
        report.groups[0].figures.unpriced_tokens = 0;
        // Group 1 uses an unpriced model (no reported cost -> "-", estimated -> "unknown").
        report.groups[1].figures.reported_microusd = None;
        report.groups[1].figures.estimated_microusd = None;
        report.groups[1].figures.unpriced_tokens = 12_000;
        report.groups[1].figures.tokens.output = 12_000;
        report.total.reported_microusd = Some(500_000);
        report.total.estimated_microusd = None;
        report.total.unpriced_tokens = 12_000;
        report.unpriced = vec!["house-model".into()];
        report.conversations = vec![
            Conversation {
                provider: Provider::Claude,
                session: "c-reported".into(),
                title: Some("Reported chat".into()),
                hosted: true,
                project: "shop".into(),
                worktree: None,
                models: vec!["claude-opus-5-6".into()],
                from_ms: 0,
                until_ms: 1,
                figures: report.groups[0].figures,
            },
            Conversation {
                provider: Provider::Claude,
                session: "c-unpriced".into(),
                title: Some("Unpriced chat".into()),
                hosted: true,
                project: "site".into(),
                worktree: None,
                models: vec!["house-model".into()],
                from_ms: 0,
                until_ms: 1,
                figures: report.groups[1].figures,
            },
        ];

        let rendered = shown(&report, None);
        let shop_line = rendered
            .lines()
            .find(|line| line.starts_with("shop "))
            .unwrap();
        assert!(
            shop_line.contains("$0.50") && shop_line.trim_end().ends_with("  -"),
            "{rendered}"
        );
        let site_line = rendered
            .lines()
            .find(|line| line.starts_with("site "))
            .unwrap();
        assert!(
            site_line.contains("  -  ") && site_line.trim_end().ends_with("unknown"),
            "{rendered}"
        );
        let reported_chat = rendered
            .lines()
            .find(|line| line.starts_with("Reported chat"))
            .unwrap();
        assert!(
            reported_chat.contains("$0.50") && reported_chat.trim_end().ends_with("  -"),
            "{rendered}"
        );
        let unpriced_chat = rendered
            .lines()
            .find(|line| line.starts_with("Unpriced chat"))
            .unwrap();
        assert!(
            unpriced_chat.contains("  -  ") && unpriced_chat.trim_end().ends_with("unknown"),
            "{rendered}"
        );

        // When every row is unpriced with no reported cost, AT API PRICES still
        // renders with "unknown" instead of disappearing.
        let mut only_unpriced = report.clone();
        only_unpriced.groups = vec![report.groups[1].clone()];
        only_unpriced.total = report.groups[1].figures;
        only_unpriced.conversations = vec![report.conversations[1].clone()];
        let only_rendered = shown(&only_unpriced, None);
        assert!(only_rendered.contains("AT API PRICES"), "{only_rendered}");
        assert!(!only_rendered.contains("REPORTED COST"), "{only_rendered}");
        assert!(only_rendered.contains("unknown"), "{only_rendered}");

        // JSON schema stays backwards compatible (null microusd + integer unpriced_tokens).
        let json = json_data(report, &query(), None).unwrap();
        assert!(json["groups"][1]["figures"]["reported_microusd"].is_null());
        assert!(json["groups"][1]["figures"]["estimated_microusd"].is_null());
        assert_eq!(json["groups"][1]["figures"]["unpriced_tokens"], 12_000);
    }
}
