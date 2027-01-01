//! The forecasts the accounts pane and popover show: how fast each listed
//! account's allowance drains, when it runs out or resets, and what each
//! provider's accounts have left together.
//!
//! They are computed on the blocking pool, from the usage history the shared
//! cache keeps and the figures this window holds, whenever an accounts
//! surface is open and a tick comes; views only read the result.

use std::{collections::BTreeMap, sync::Arc, time::SystemTime};

use cagents_ui_accounts::forecast::{
    Pace, PoolForecast, PoolVerdict, Verdict, WindowForecast,
    chart::{self, Member, Plot, Sample},
};
use cagents_ui_kit::ui_controls::UsageChartData;

use crate::account::{
    self, Account, AccountId, UsageSnapshot, UsageStatus, WindowKind,
    cache::Cache,
    history::{UsageHistory, WindowHistory},
    routing::{self, CommandAccount, CommandVariant, RoutingBasis, ScoredWindow},
};
use crate::agent::Provider;

/// How far ahead a pool running dry is looked for: one weekly period.
const HORIZON: u64 = 7 * 86_400;

/// How far back and ahead an account's own chart, in the popover,
/// reaches.
const ACCOUNT_CHART_SPAN: u64 = 3 * 86_400;

/// How far back and ahead a provider's pooled chart reaches, as the reader
/// picks it beneath the chart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ChartRange {
    #[default]
    ThreeDays,
    SevenDays,
}

impl ChartRange {
    pub const ALL: [Self; 2] = [Self::ThreeDays, Self::SevenDays];

    /// The span either side of now, in days.
    pub const fn days(self) -> u32 {
        match self {
            Self::ThreeDays => 3,
            Self::SevenDays => 7,
        }
    }

    /// The range that reaches furthest.
    pub fn longest() -> Self {
        Self::ALL
            .into_iter()
            .max_by_key(|range| range.days())
            .unwrap_or_default()
    }

    /// The range that reaches `days`, or the default where none does.
    pub fn from_days(days: u32) -> Self {
        Self::ALL
            .into_iter()
            .find(|range| range.days() == days)
            .unwrap_or_default()
    }

    /// The span either side of now, in seconds.
    pub const fn seconds(self) -> u64 {
        self.days() as u64 * 86_400
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::ThreeDays => "3 days",
            Self::SevenDays => "7 days",
        }
    }
}

/// The account with the most to spare: the one capacity routing would
/// choose for a new conversation, ahead of its window's pace.
#[derive(Debug, Clone, PartialEq)]
pub struct NextUp {
    pub account: AccountId,
    /// The allowance it has left, in basis points.
    pub remaining_basis_points: u16,
    /// How much of the window's time is still to run, in basis points.
    pub window_remaining_basis_points: u16,
    /// The window it was judged by.
    pub window: ScoredWindow,
}

impl NextUp {
    /// Why it is next, in a few words: `64% left with 30% of its week to
    /// go`. Routing judges by an even spend over the window, while the
    /// account's `forecast` goes by its recent pace; where that pace runs
    /// the judged window out, the caption says so rather than leave "most to
    /// spare" beside a "May run out" verdict unexplained.
    pub(super) fn caption(&self, forecast: Option<&AccountForecast>) -> String {
        let percent = |basis_points: u16| format!("{:.0}%", f64::from(basis_points) / 100.0);
        let (period, window) = match self.window {
            ScoredWindow::Session => ("5-hour window", forecast.and_then(|f| f.session.as_ref())),
            ScoredWindow::Weekly | ScoredWindow::Other => {
                ("week", forecast.and_then(|f| f.weekly.as_ref()))
            }
        };
        let caveat = match window.map(|window| window.verdict) {
            Some(Verdict::RunsOut { .. }) => {
                ", but at its recent pace it runs out before its reset"
            }
            Some(Verdict::MayRunOut { .. }) => ", but it may run out at its fastest recent pace",
            _ => "",
        };
        format!(
            "{} left with {} of its {period} to go{caveat}",
            percent(self.remaining_basis_points),
            percent(self.window_remaining_basis_points)
        )
    }
}

/// One account's forecasts.
#[derive(Debug, Clone, PartialEq)]
pub struct AccountForecast {
    pub weekly: Option<WindowForecast>,
    pub session: Option<WindowForecast>,
    /// The weekly window's chart, where it has any history.
    pub chart: Option<Arc<UsageChartData>>,
}

/// What a provider's listed accounts have left together.
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderForecast {
    pub pool: PoolForecast,
    /// The pooled accounts, in the order the pool's verdict counts them.
    pub accounts: Vec<AccountId>,
    /// The mean central weekly pace of the accounts with one, in fraction
    /// of a week per second.
    pub pace: Option<f64>,
    /// How much history the best-covered account has toward a pace, while
    /// none has one: covered and needed seconds.
    pub learning: Option<(u64, u64)>,
    /// The pooled weekly chart, where any account has history.
    pub chart: Option<Arc<UsageChartData>>,
    /// Whether the longest range has a chart where the one chosen has none,
    /// so the chart's place can tell nothing to chart from nothing in range.
    pub charts_further_back: bool,
}

impl ProviderForecast {
    /// Whether there is anything to chart, though maybe only over a longer
    /// range than the one chosen.
    pub fn has_history(&self) -> bool {
        self.chart.is_some() || self.charts_further_back
    }
}

/// Every forecast, with the history they came from.
#[derive(Debug, Default)]
pub struct Forecasts {
    pub accounts: BTreeMap<AccountId, AccountForecast>,
    pub providers: BTreeMap<Provider, ProviderForecast>,
    /// Each provider's account with the most to spare, where there is a
    /// choice. Kept apart from the pools, since a provider whose accounts
    /// report only a session window has no weekly pool but still a choice.
    pub next_up: BTreeMap<Provider, NextUp>,
    /// The span either side of now the charts were plotted over, which the
    /// reader's choice runs ahead of until they are plotted again.
    pub range: ChartRange,
    /// Whether the selected device cannot supply usage history (for example,
    /// a remote daemon without `AccountsHistory`).
    pub history_unavailable: bool,
    /// The history file's modification time when it was read, so an
    /// unchanged file is not read again.
    stamp: Option<SystemTime>,
    history: Arc<UsageHistory>,
}

/// What forecasting one account needs from the window's state.
pub(super) struct Input {
    pub id: AccountId,
    /// What the pane calls the account.
    pub name: String,
    /// The daemon-canonical cache key when reading a remote device's history,
    /// so symlinks or host-specific paths on the remote still match.
    pub cache_key: Option<String>,
    pub account: Account,
    pub snapshot: Option<UsageSnapshot>,
    /// Whether the pane lists the account, so it counts toward its pool.
    pub listed: bool,
    /// Whether new work may start on it: it is not archived, its home is
    /// there, and its login is not in dispute.
    pub enabled: bool,
    /// Whether there is positive evidence it is signed in: a reading that
    /// does not ask for a login, from a home that is set up.
    pub signed_in: bool,
}

/// The tightest window of `kind`, apart from model pools, as the table
/// shows it.
fn window_of(snapshot: &UsageSnapshot, kind: WindowKind) -> Option<&account::UsageWindow> {
    account::tightest(
        snapshot
            .windows
            .iter()
            .filter(|window| window.kind == kind && account::model_pool(window).is_none()),
    )
}

/// The account capacity routing puts first for each provider's next
/// conversation as of `now`, Unix milliseconds, where it goes by figures.
/// Unlike [`Forecasts::next_up`] it need not be worth recommending: every
/// account may be behind its pace, and one of them still comes first.
pub(super) fn leads(inputs: &[Input], now: u64) -> BTreeMap<Provider, AccountId> {
    inputs
        .iter()
        .map(|input| input.account.provider)
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .filter_map(|provider| {
            Some((
                provider,
                first_by_capacity(inputs, provider, now)?.0.account,
            ))
        })
        .collect()
}

/// The account with the most to spare among the listed accounts of
/// `provider` in `inputs`, as of `now`, Unix milliseconds: the one
/// [`first_by_capacity`] finds, where it is judged safe and is ahead of its
/// window's pace.
///
/// This is advice. The pane knows nothing of the conversations each account
/// is running, which the daemon's own choice counts, so it must not claim
/// the next conversation starts here.
fn next_up(inputs: &[Input], provider: Provider, now: u64) -> Option<NextUp> {
    // Behind its window's pace, the best is still not worth recommending.
    first_by_capacity(inputs, provider, now)
        .filter(|(next, safe)| {
            *safe && next.remaining_basis_points > next.window_remaining_basis_points
        })
        .map(|(next, _)| next)
}

/// The listed account of `provider` that [`routing::route_command`] picks by
/// capacity, and whether it is judged safe, where it has at least two to
/// choose between and chose on figures rather than for want of them.
fn first_by_capacity(inputs: &[Input], provider: Provider, now: u64) -> Option<(NextUp, bool)> {
    let accounts: Vec<CommandAccount> = inputs
        .iter()
        .filter(|input| {
            input.listed && input.account.provider == provider && !input.account.is_brokered()
        })
        .map(|input| CommandAccount {
            id: &input.id,
            provider,
            label: None,
            enabled: input.enabled,
            signed_in: input.signed_in,
            usage: input.snapshot.as_ref(),
            antigravity_models: None,
            sessions: &[],
            expected_subagents: 0,
            evidence: None,
        })
        .collect();
    if accounts.len() < 2 {
        return None;
    }
    let variant = CommandVariant {
        provider,
        model: None,
        effort: None,
    };
    let evaluation = routing::route_command(
        &[variant],
        &accounts,
        None,
        routing::Proposal { autonomous: false },
        now,
    );
    let chosen = evaluation.chosen()?;
    let Ok(RoutingBasis::Capacity(score)) = &chosen.outcome else {
        return None;
    };
    evaluation
        .alternatives()
        .any(|(candidate, _)| candidate.outcome.is_ok())
        .then(|| {
            let next = NextUp {
                account: chosen.account.clone(),
                remaining_basis_points: score.spare_basis_points(),
                window_remaining_basis_points: score.time_left_basis_points(now),
                window: score.window,
            };
            (next, score.safe())
        })
}

/// Reads the history again if its file changed since `previous` read it,
/// and forecasts `inputs` as of `now`, Unix milliseconds, with pooled
/// charts reaching `range` either side of now. Blocking.
pub(super) fn compute(
    inputs: Vec<Input>,
    cache: &Cache,
    previous: &Forecasts,
    now: u64,
    range: ChartRange,
) -> Forecasts {
    let stamp = std::fs::symlink_metadata(cache.history_path())
        .and_then(|metadata| metadata.modified())
        .ok();
    let history = if stamp.is_some() && stamp == previous.stamp {
        previous.history.clone()
    } else {
        Arc::new(cache.history(now))
    };
    forecast(inputs, history, stamp, false, previous, now, range)
}

/// Reads usage history from the selected remote daemon and forecasts `inputs`
/// as of `now`, Unix milliseconds. Blocking.
pub(super) fn compute_remote(
    inputs: Vec<Input>,
    previous: &Forecasts,
    now: u64,
    range: ChartRange,
) -> Forecasts {
    compute_from_remote_result(
        inputs,
        crate::device_service::request_accounts_history(),
        previous,
        now,
        range,
    )
}

/// Computes remote forecasts from an [`crate::device_service::request_accounts_history`]
/// reply: `Ok(None)` records that this device lacks `AccountsHistory`; an
/// error keeps the previous history rather than claiming it is unsupported.
pub(super) fn compute_from_remote_result(
    inputs: Vec<Input>,
    result: Result<Option<UsageHistory>, String>,
    previous: &Forecasts,
    now: u64,
    range: ChartRange,
) -> Forecasts {
    let (history, history_unavailable) = match result {
        Ok(Some(mut history)) => {
            history.hide_future(now);
            (Arc::new(history), false)
        }
        Ok(None) => (Arc::new(UsageHistory::default()), true),
        Err(error) => {
            tracing::debug!(%error, "remote account usage history could not be read");
            (previous.history.clone(), previous.history_unavailable)
        }
    };
    forecast(
        inputs,
        history,
        None,
        history_unavailable,
        previous,
        now,
        range,
    )
}

/// [`compute`] from `history`, read when its file had the modification
/// time `stamp`.
fn forecast(
    inputs: Vec<Input>,
    history: Arc<UsageHistory>,
    stamp: Option<SystemTime>,
    history_unavailable: bool,
    previous: &Forecasts,
    now: u64,
    range: ChartRange,
) -> Forecasts {
    let next_ups: BTreeMap<Provider, NextUp> = inputs
        .iter()
        .map(|input| input.account.provider)
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .filter_map(|provider| Some((provider, next_up(&inputs, provider, now)?)))
        .collect();
    let now_secs = now / 1_000;
    let stale_after = account::schedule::DISPLAY_STALE_AFTER / 1_000;
    let mut accounts = BTreeMap::new();
    let mut pooled: BTreeMap<Provider, Vec<(AccountId, bool)>> = BTreeMap::new();
    // Each account's name and weekly series, for its charts.
    let mut charted: BTreeMap<AccountId, (String, Option<&WindowHistory>)> = BTreeMap::new();
    for input in inputs {
        let snapshot = input.snapshot.as_ref().filter(|snapshot| {
            matches!(
                snapshot.status,
                UsageStatus::Ok | UsageStatus::Warning | UsageStatus::Limited
            )
        });
        let series = input
            .cache_key
            .or_else(|| input.account.cache_key())
            .and_then(|key| history.accounts.get(&key));
        let forecast = |kind| {
            let snapshot = snapshot?;
            let window = window_of(snapshot, kind)?;
            Some(WindowForecast::new(
                window,
                snapshot.window_observed_at(window) / 1_000,
                series.and_then(|series| series.windows.get(&window.key)),
                now_secs,
                stale_after,
            ))
        };
        let weekly_series = snapshot
            .and_then(|snapshot| window_of(snapshot, WindowKind::Weekly))
            .and_then(|window| series?.windows.get(&window.key));
        let weekly = forecast(WindowKind::Weekly);
        let chart = weekly.as_ref().and_then(|weekly| {
            let member = Member {
                history: weekly_series,
                forecast: weekly,
            };
            let plot = chart::plot(&[member], now_secs, ACCOUNT_CHART_SPAN, ACCOUNT_CHART_SPAN);
            let run_out = match weekly.verdict {
                Verdict::RunsOut { at, .. } => Some(at),
                _ => None,
            };
            chart_data(&plot, &[], run_out, now_secs)
        });
        charted.insert(input.id.clone(), (input.name.clone(), weekly_series));
        let forecast = AccountForecast {
            weekly,
            session: forecast(WindowKind::Session),
            chart,
        };
        if input.listed && account::reports_usage_limits(input.account.provider) {
            pooled
                .entry(input.account.provider)
                .or_default()
                .push((input.id.clone(), forecast.weekly.is_some()));
        }
        accounts.insert(input.id, forecast);
    }
    let providers = pooled
        .into_iter()
        .filter(|(_, members)| members.iter().any(|(_, measured)| *measured))
        .map(|(provider, members)| {
            let weekly: Vec<Option<&WindowForecast>> = members
                .iter()
                .map(|(id, _)| {
                    accounts
                        .get(id)
                        .and_then(|forecast| forecast.weekly.as_ref())
                })
                .collect();
            let pool = PoolForecast::new(&weekly, now_secs, HORIZON);
            let paces: Vec<f64> = weekly
                .iter()
                .flatten()
                .filter(|forecast| forecast.projects())
                .filter_map(|forecast| forecast.pace.central())
                .collect();
            let pace = (!paces.is_empty()).then(|| paces.iter().sum::<f64>() / paces.len() as f64);
            let learning = (!history_unavailable && pace.is_none())
                .then(|| {
                    weekly
                        .iter()
                        .flatten()
                        .filter_map(|forecast| match forecast.pace {
                            Pace::Unknown { covered, needed } => Some((covered, needed)),
                            _ => None,
                        })
                        .max()
                })
                .flatten();
            let mut names = Vec::new();
            let chart_members: Vec<Member> = members
                .iter()
                .filter_map(|(id, _)| {
                    let forecast = accounts.get(id)?.weekly.as_ref()?;
                    let (name, history) = charted.get(id)?;
                    names.push(name.as_str());
                    Some(Member {
                        history: *history,
                        forecast,
                    })
                })
                .collect();
            let plot = chart::plot(&chart_members, now_secs, range.seconds(), range.seconds());
            let run_out = match pool.verdict {
                PoolVerdict::RunsOut { at } => Some(at),
                _ => None,
            };
            let chart = chart_data(&plot, &names, run_out, now_secs);
            // Asked of the plot itself: it leaves out a reading newer than
            // its last step, so the first one of all is not yet a chart. Only
            // an observed sample strictly before the chosen range's start
            // counts as history further back, so coarser-grid aliasing on a
            // brand-new reading does not claim "nothing from the last 3 days".
            let longest = ChartRange::longest();
            let charts_further_back = chart.is_none()
                && range != longest
                && chart::plot(
                    &chart_members,
                    now_secs,
                    longest.seconds(),
                    longest.seconds(),
                )
                .samples
                .iter()
                .any(|(at, sample)| *at < plot.start && matches!(sample, Sample::Observed { .. }));
            let accounts = members.into_iter().map(|(id, _)| id).collect();
            (
                provider,
                ProviderForecast {
                    pool,
                    accounts,
                    pace,
                    learning,
                    chart,
                    charts_further_back,
                },
            )
        })
        .collect();
    let mut forecasts = Forecasts {
        accounts,
        providers,
        next_up: next_ups,
        range,
        history_unavailable,
        stamp,
        history: history.clone(),
    };
    keep_unchanged_charts(&mut forecasts, previous);
    forecasts
}

/// Hands back `previous`'s chart wherever the new one is equal, so the
/// chart keeps the geometry it tessellated.
fn keep_unchanged_charts(forecasts: &mut Forecasts, previous: &Forecasts) {
    let keep = |chart: &mut Option<Arc<UsageChartData>>, old: Option<&Arc<UsageChartData>>| {
        if let (Some(new), Some(old)) = (chart.as_ref(), old)
            && new == old
        {
            *chart = Some(old.clone());
        }
    };
    for (id, forecast) in &mut forecasts.accounts {
        let old = previous.accounts.get(id).and_then(|old| old.chart.as_ref());
        keep(&mut forecast.chart, old);
    }
    for (provider, forecast) in &mut forecasts.providers {
        let old = previous
            .providers
            .get(provider)
            .and_then(|old| old.chart.as_ref());
        keep(&mut forecast.chart, old);
    }
}

const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];

/// A moment as a chart's pointer names it: `Tue 14:00`.
fn chart_moment(at: u64) -> String {
    cagents::chat::local_time(at as i64)
        .map(|moment| format!("{} {}", WEEKDAYS[moment.weekday], moment.clock()))
        .unwrap_or_default()
}

/// A fraction left as a percentage.
fn percent(left: f32) -> String {
    format!("{}%", percent_figure(left))
}

/// A fraction left as a whole number of percent, without the sign, for the
/// lower end of a range: `30` in `30–52%`. Rounded as the account's own
/// figures are.
fn percent_figure(left: f32) -> u32 {
    cagents::account::percent_left(1.0 - left)
}

/// Each local day's name at its noon within `start..end`.
fn day_ticks(start: u64, end: u64) -> Vec<(u64, String)> {
    const HOUR: u64 = 3_600;
    let mut ticks = Vec::new();
    let mut at = start.div_ceil(HOUR) * HOUR;
    while at <= end {
        if let Some(moment) = cagents::chat::local_time(at as i64)
            && moment.hour == 12
        {
            ticks.push((at, WEEKDAYS[moment.weekday].to_owned()));
            at += 23 * HOUR;
            continue;
        }
        at += HOUR;
    }
    ticks
}

/// `plot` as a chart draws it, with `names` for the members its pointer
/// lists, a marker where it runs out, and its day ticks; `None` when
/// nothing was observed, since a chart of only a forecast claims a past it
/// has not seen.
fn chart_data(
    plot: &Plot,
    names: &[&str],
    run_out: Option<u64>,
    now: u64,
) -> Option<Arc<UsageChartData>> {
    if !plot.has_history() {
        return None;
    }
    let readouts = plot
        .samples
        .iter()
        .map(|(at, sample)| {
            let moment = chart_moment(*at);
            let text = match sample {
                Sample::Observed { left, members } => {
                    let mut text = format!("{moment} · {} left", percent(*left));
                    if names.len() > 1 {
                        for (name, value) in names.iter().zip(members) {
                            if let Some(value) = value {
                                text.push_str(&format!("\n{name}  {}", percent(*value)));
                            }
                        }
                    }
                    text
                }
                Sample::Unobserved => format!("{moment} · Not observed"),
                // Where the projection starts: the latest reading.
                Sample::Projected { left, .. } if *at <= plot.now => {
                    format!("{moment} · {} left", percent(*left))
                }
                Sample::Projected { left, range } => {
                    let range = range
                        .filter(|(low, high)| percent(*low) != percent(*high))
                        .map(|(low, high)| format!(" ({}–{})", percent_figure(low), percent(high)))
                        .unwrap_or_default();
                    format!(
                        "{moment} · ≈\u{a0}{} left{range}\nProjected at the recent pace",
                        percent(*left)
                    )
                }
            };
            (*at, text)
        })
        .collect();
    let run_out = run_out
        .filter(|at| (plot.now..=plot.end).contains(at))
        .map(|at| (at, format!("Runs out {}", runs_out_when(at, now))));
    Some(Arc::new(UsageChartData {
        start: plot.start,
        end: plot.end,
        now: plot.now,
        resets: plot.resets.clone(),
        observed: plot.observed(),
        projected: plot.projected(),
        band: plot.band(),
        run_out,
        ticks: day_ticks(plot.start, plot.end),
        readouts,
    }))
}

/// A forecast's verdict in words: a few for a table cell, a sentence for
/// its tooltip.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct VerdictWords {
    pub short: String,
    pub detail: String,
    /// One line that leads with the verdict, for where the window's figure
    /// and reset are shown just above: `Weekly forecast: lasts until reset
    /// · pace ≈ 11% a day`.
    pub line: String,
}

/// How soon a run-out has to come for the heading of a provider's folded
/// accounts to say so: within a day, when a reader can still act on it today.
const URGENT: u64 = 86_400;

/// Whether running out at `at` is near enough, as of `now`, to warn of.
fn urgent(at: u64, now: u64) -> bool {
    at.saturating_sub(now) < URGENT
}

/// When something runs out, as words that follow "runs out": `in ≈ 3 h`
/// within a day, `around Mon evening` beyond. A central estimate is no
/// deadline, so it is never "by".
fn runs_out_when(at: u64, now: u64) -> String {
    let moment = cagents_ui_accounts::forecast::approximate_moment(at, now);
    if moment.starts_with("in ") {
        moment
    } else {
        format!("around {moment}")
    }
}

/// The span `from..to` a run-out may fall in, in the verdict's own terms:
/// `between ≈ 2 h and ≈ 5 h from now` within a day, and otherwise each end
/// as the day and its part, or as hours from now where that end is within
/// a day: `between ≈ 20 h from now and Tue morning`.
fn run_out_range(from: u64, to: u64, now: u64) -> Option<String> {
    use cagents_ui_accounts::forecast::approximate_moment;
    let end = |at: u64| {
        let moment = approximate_moment(at, now);
        match moment.strip_prefix("in ") {
            Some(ahead) => (ahead.to_owned(), true),
            None => (moment, false),
        }
    };
    let ((from, near_from), (to, near_to)) = (end(from), end(to));
    if from == to {
        return None;
    }
    Some(match (near_from, near_to) {
        (true, true) => format!("between {from} and {to} from now"),
        (true, false) => format!("between {from} from now and {to}"),
        _ => format!("between {from} and {to}"),
    })
}

/// How long, in whole hours, as a reader counts history: `2 h`.
fn hours(seconds: u64) -> String {
    format!("{} h", seconds / 3_600)
}

/// What a pace rests on: the span its central figure comes from, and
/// whether that figure is rough.
fn basis(forecast: &WindowForecast) -> String {
    let pace = forecast.pace.central().unwrap_or(0.0);
    let rough = matches!(forecast.pace, Pace::Rough(_));
    let pace = cagents_ui_accounts::forecast::describe_pace(forecast.kind, pace);
    if rough {
        format!("At {pace} (a rough figure: too few recent readings for a range)")
    } else {
        format!("At {pace}")
    }
}

/// The figure a picker row shows. A forecast can arrive after the next
/// reading, or remain from the last time the picker was open.
#[derive(Debug, Clone, Copy)]
pub(super) struct Reading {
    kind: WindowKind,
    observed_at: u64,
    left: f64,
}

impl Reading {
    pub(super) fn of(snapshot: &UsageSnapshot, window: &account::UsageWindow) -> Option<Self> {
        (account::model_pool(window).is_none() && window.used < 1.0).then(|| Self {
            kind: window.kind,
            observed_at: snapshot.window_observed_at(window) / 1_000,
            left: f64::from(window.left()),
        })
    }

    pub(super) fn forecast(self, account: &AccountForecast) -> Option<&WindowForecast> {
        let forecast = match self.kind {
            WindowKind::Session => account.session.as_ref()?,
            WindowKind::Weekly => account.weekly.as_ref()?,
            _ => return None,
        };
        (forecast.observed_at == self.observed_at && forecast.left == self.left).then_some(forecast)
    }
}

/// Where the first limit to run out is heading, or the leading one where
/// neither will, for the tip of an account to choose. Never describe the
/// previous period while waiting for a fresh forecast.
pub(super) fn outlook(windows: [Option<&WindowForecast>; 2], now: u64) -> Option<String> {
    let [lead, short] = windows.map(|window| {
        window.filter(|window| {
            window.resets_at.is_none_or(|reset| reset > now)
                && now.saturating_sub(window.observed_at)
                    <= account::schedule::DISPLAY_STALE_AFTER / 1_000
        })
    });
    let runs_out_at = |window: Option<&WindowForecast>| match window?.verdict {
        Verdict::RunsOut { at, .. } => Some(at),
        _ => None,
    };
    let shorter =
        runs_out_at(short).is_some_and(|at| runs_out_at(lead).is_none_or(|later| at < later));
    let forecast = if shorter { short? } else { lead? };
    if matches!(
        forecast.verdict,
        Verdict::Unknown { .. } | Verdict::Exhausted { .. }
    ) {
        return None;
    }
    Some(verdict_words(forecast, now)?.detail)
}

/// `forecast`'s verdict in words as of `now`, Unix seconds, or `None` when
/// it has none worth stating, such as for an old reading, whose age the
/// table states.
pub(super) fn verdict_words(forecast: &WindowForecast, now: u64) -> Option<VerdictWords> {
    use cagents_ui_accounts::forecast::{Verdict, approximate_moment};
    let moment = |at: u64| account::format_local_moment(at as i64, now as i64);
    let pace = forecast
        .pace
        .central()
        .map(|pace| {
            format!(
                " · pace {}",
                cagents_ui_accounts::forecast::pace_rate(forecast.kind, pace)
            )
        })
        .unwrap_or_default();
    let words = |short: String, detail: String, verdict: String| VerdictWords {
        short,
        detail,
        line: format!("Weekly forecast: {verdict}"),
    };
    let next_reset = |resets_at: Option<u64>| match resets_at {
        Some(reset) => format!("resets {}", moment(reset)),
        None => "next resets".to_owned(),
    };
    Some(match forecast.verdict {
        Verdict::Stale => return None,
        Verdict::Unknown { covered, needed } => words(
            "Too soon to tell".into(),
            if covered < needed {
                format!(
                    "Not enough usage history yet ({} of the {} a forecast needs).",
                    hours(covered),
                    hours(needed)
                )
            } else {
                "Not enough readings yet for a forecast.".into()
            },
            "too soon to tell".into(),
        ),
        Verdict::Exhausted { resets_at } => words(
            "Spent".into(),
            format!("Nothing is left until it {}.", next_reset(resets_at)),
            "spent until it resets".into(),
        ),
        Verdict::LastsUntilReset { resets_at } => words(
            "Until reset".into(),
            format!(
                "{}, some is left when it {}.",
                basis(forecast),
                next_reset(resets_at)
            ),
            format!("lasts until reset{pace}"),
        ),
        Verdict::Idle => words(
            "Not in use".into(),
            "It is not being drawn on.".into(),
            "not in use".into(),
        ),
        Verdict::RunsOut {
            at,
            earliest,
            latest,
            resets_at,
        } => {
            // As precisely as the pace places them, like the verdict.
            let range = match latest {
                Some(latest) => run_out_range(earliest.max(now), latest, now)
                    .map(|range| format!(", {range}"))
                    .unwrap_or_default(),
                None => "; at its slowest recent pace it lasts until the reset".into(),
            };
            let reset = resets_at
                .map(|reset| format!(" It resets {}.", moment(reset)))
                .unwrap_or_default();
            // Under the column's title, "Week lasts": until when.
            let short = if at <= now {
                "Running out now".to_owned()
            } else if at - now < 86_400 {
                format!(
                    "{} more",
                    approximate_moment(at, now).trim_start_matches("in ")
                )
            } else {
                format!("Until {}", approximate_moment(at, now))
            };
            let runs_out = if at <= now {
                "it may already have run out".to_owned()
            } else {
                format!("it runs out {}", runs_out_when(at, now))
            };
            words(
                short,
                format!("{}, {runs_out}{range}.{reset}", basis(forecast)),
                format!("{}{pace}", runs_out.trim_start_matches("it ")),
            )
        }
        Verdict::MayRunOut {
            earliest,
            resets_at,
        } => words(
            "May run out".into(),
            format!(
                "{}, some is left when it {}; at its fastest recent pace it {}.",
                basis(forecast),
                next_reset(resets_at),
                if earliest <= now {
                    "may already have run out".to_owned()
                } else {
                    format!("runs out {}", runs_out_when(earliest, now))
                }
            ),
            format!("may run out before it resets{pace}"),
        ),
    })
}

/// A provider summary's outlook: what runs out first, or that nothing does,
/// whether that warns, and how fast the pool drains, apart, so the verdict
/// leads and the pace reads as its basis.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct PoolOutlook {
    pub verdict: Option<String>,
    pub warning: bool,
    pub pace: Option<String>,
}

/// What `forecast` says about a provider's accounts together as of `now`,
/// Unix seconds, naming accounts with `name`: what runs out first, and how
/// fast they drain, or `None` when there is nothing to say.
pub(super) fn pool_outlook(
    forecast: &ProviderForecast,
    now: u64,
    name: impl Fn(&AccountId) -> Option<String>,
) -> Option<PoolOutlook> {
    use cagents_ui_accounts::forecast::{PoolVerdict, pace_rate};
    let moment = |at: u64| account::format_local_moment(at as i64, now as i64);
    let pool = &forecast.pool;
    let all = if pool.unmeasured > 0 {
        "All measured accounts"
    } else {
        "All accounts"
    };
    let named = |index: usize| forecast.accounts.get(index).and_then(&name);
    let pace = if let Some(pace) = forecast.pace {
        Some(format!("Pace {}", pace_rate(WindowKind::Weekly, pace)))
    } else {
        forecast.learning.map(|(covered, needed)| {
            // Covered in all, yet with too few readings close together.
            if covered < needed {
                format!(
                    "No pace yet: {} of the {} it needs",
                    hours(covered),
                    hours(needed)
                )
            } else {
                "No pace yet".to_owned()
            }
        })
    };
    let until = |until: Option<u64>| {
        until
            .map(|until| format!(" until {}", moment(until)))
            .unwrap_or_default()
    };
    let (verdict, warning) = match pool.verdict {
        PoolVerdict::Unknown => (None, false),
        PoolVerdict::Spent { until: reset } => {
            (Some(format!("{all} are spent{}", until(reset))), true)
        }
        PoolVerdict::RunsOut { at } => (
            Some(format!("{all} run out {}", runs_out_when(at, now))),
            urgent(at, now),
        ),
        PoolVerdict::NextSpent {
            account,
            until: reset,
        } => (
            named(account).map(|name| format!("{name} is spent{}", until(reset))),
            true,
        ),
        PoolVerdict::NextRunsOut { account, at } => (
            named(account).map(|name| {
                if at <= now {
                    format!("{name} may already have run out")
                } else {
                    format!("{name} runs out {}", runs_out_when(at, now))
                }
            }),
            urgent(at, now),
        ),
        PoolVerdict::NextMayRunOut { account, .. } => (
            named(account).map(|name| format!("{name} may run out before it resets")),
            false,
        ),
        PoolVerdict::Lasts => (
            Some(if pool.unmeasured > 0 {
                "Every measured account lasts until it resets".into()
            } else {
                "Every account lasts until it resets".into()
            }),
            false,
        ),
    };
    let warning = warning && verdict.is_some();
    (verdict.is_some() || pace.is_some()).then_some(PoolOutlook {
        verdict,
        warning,
        pace,
    })
}

#[cfg(test)]
mod tests {
    use cagents_ui_accounts::forecast::Verdict;

    use super::*;

    const NOW: u64 = 1_800_000_000;

    fn weekly(pace: Pace, verdict: Verdict) -> WindowForecast {
        WindowForecast {
            kind: WindowKind::Weekly,
            left: 0.5,
            observed_at: NOW,
            resets_at: Some(NOW + 3 * 86_400),
            period: 7 * 86_400,
            pace,
            verdict,
        }
    }

    #[test]
    fn verdicts_read_under_the_lasts_title_and_explain_themselves() {
        let pace = Pace::Estimated {
            central: 0.09 / 86_400.0,
            slow: 0.05 / 86_400.0,
            fast: 0.2 / 86_400.0,
        };
        let lasts = verdict_words(
            &weekly(
                pace,
                Verdict::LastsUntilReset {
                    resets_at: Some(NOW + 3 * 86_400),
                },
            ),
            NOW,
        )
        .unwrap();
        assert_eq!(lasts.short, "Until reset");
        assert_eq!(
            lasts.line,
            "Weekly forecast: lasts until reset · pace ≈\u{a0}9% a day"
        );
        assert!(
            lasts.detail.starts_with(
                "At ≈\u{a0}9% of the weekly usage limit a day, some is left when it resets "
            ),
            "{}",
            lasts.detail
        );

        let soon = verdict_words(
            &weekly(
                pace,
                Verdict::RunsOut {
                    at: NOW + 3 * 3_600,
                    earliest: NOW + 2 * 3_600,
                    latest: Some(NOW + 5 * 3_600),
                    resets_at: Some(NOW + 3 * 86_400),
                },
            ),
            NOW,
        )
        .unwrap();
        assert_eq!(soon.short, "≈\u{a0}3\u{a0}h more");
        assert_eq!(
            soon.line,
            "Weekly forecast: runs out in ≈\u{a0}3\u{a0}h · pace ≈\u{a0}9% a day"
        );
        // The range is as approximate as the verdict, not to the minute.
        assert!(
            soon.detail
                .contains("it runs out in ≈\u{a0}3\u{a0}h, between ≈\u{a0}2\u{a0}h and ≈\u{a0}5\u{a0}h from now."),
            "{}",
            soon.detail
        );

        let later = verdict_words(
            &weekly(
                Pace::Rough(0.3 / 86_400.0),
                Verdict::RunsOut {
                    at: NOW + 2 * 86_400,
                    earliest: NOW + 2 * 86_400,
                    latest: Some(NOW + 2 * 86_400),
                    resets_at: Some(NOW + 3 * 86_400),
                },
            ),
            NOW,
        )
        .unwrap();
        assert!(later.short.starts_with("Until "), "{}", later.short);
        assert!(later.detail.contains("a rough figure"));
        assert!(
            later.detail.contains("it runs out around "),
            "{}",
            later.detail
        );
        assert!(!later.detail.contains("between"));

        let may = verdict_words(
            &weekly(
                pace,
                Verdict::MayRunOut {
                    earliest: NOW + 3_600,
                    resets_at: Some(NOW + 3 * 86_400),
                },
            ),
            NOW,
        )
        .unwrap();
        assert_eq!(may.short, "May run out");

        let unknown = verdict_words(
            &weekly(
                Pace::Unknown {
                    covered: 2 * 3_600,
                    needed: 12 * 3_600,
                },
                Verdict::Unknown {
                    covered: 2 * 3_600,
                    needed: 12 * 3_600,
                },
            ),
            NOW,
        )
        .unwrap();
        assert_eq!(unknown.short, "Too soon to tell");
        assert_eq!(
            unknown.detail,
            "Not enough usage history yet (2 h of the 12 h a forecast needs)."
        );
        assert_eq!(verdict_words(&weekly(pace, Verdict::Stale), NOW), None);
    }

    #[test]
    fn a_fresh_reading_whose_run_out_already_passed_says_so() {
        let pace = Pace::Rough(0.3 / 86_400.0);
        let past = verdict_words(
            &weekly(
                pace,
                Verdict::RunsOut {
                    at: NOW - 60,
                    earliest: NOW - 120,
                    latest: None,
                    resets_at: Some(NOW + 86_400),
                },
            ),
            NOW,
        )
        .unwrap();
        assert_eq!(past.short, "Running out now");
        assert!(
            past.detail.contains(
                "it may already have run out; at its slowest recent pace it lasts until the reset."
            ),
            "{}",
            past.detail
        );
        let unread = verdict_words(
            &weekly(
                Pace::Unknown {
                    covered: 20 * 3_600,
                    needed: 12 * 3_600,
                },
                Verdict::Unknown {
                    covered: 20 * 3_600,
                    needed: 12 * 3_600,
                },
            ),
            NOW,
        )
        .unwrap();
        assert_eq!(unread.detail, "Not enough readings yet for a forecast.");
    }

    #[test]
    fn the_first_limit_to_run_out_is_the_one_a_choice_describes() {
        let running_out = |in_seconds| Verdict::RunsOut {
            at: NOW + in_seconds,
            earliest: NOW + in_seconds,
            latest: None,
            resets_at: Some(NOW + 4 * 3_600),
        };
        let mut week = weekly(Pace::Rough(0.2), running_out(3_600));
        let mut session = WindowForecast {
            kind: WindowKind::Session,
            verdict: running_out(1_800),
            ..week.clone()
        };
        let names = |week: &WindowForecast, session: &WindowForecast, limit: &str| {
            let detail = outlook([Some(week), Some(session)], NOW).unwrap();
            assert!(detail.contains(limit), "{detail}");
        };
        names(&week, &session, "session usage limit");
        week.verdict = running_out(300);
        names(&week, &session, "weekly usage limit");
        week.verdict = Verdict::LastsUntilReset { resets_at: None };
        names(&week, &session, "session usage limit");
        session.resets_at = Some(NOW);
        names(&week, &session, "some is left");
        session.resets_at = None;
        session.observed_at = NOW - account::schedule::DISPLAY_STALE_AFTER / 1_000 - 1;
        names(&week, &session, "some is left");
    }

    const NOW_MS: u64 = NOW * 1_000;
    const DAY: u64 = 86_400;

    /// A listed Claude account `key` that has used `used` of a weekly
    /// window resetting `resets_in` seconds from now.
    fn input(key: u128, used: f32, resets_in: u64) -> Input {
        let account = Account::managed(
            Provider::Claude,
            uuid::Uuid::from_u128(key),
            std::path::PathBuf::from(format!("/cagents-forecast-test/{key}")),
        );
        let mut snapshot = UsageSnapshot::state(UsageStatus::Ok, "", NOW_MS);
        snapshot.windows = vec![account::UsageWindow {
            key: "weekly".into(),
            kind: WindowKind::Weekly,
            label: "Weekly".into(),
            used,
            resets_at: Some((NOW + resets_in) as i64),
            span_secs: Some(7 * DAY),
            binding: false,
        }];
        Input {
            id: account.id(),
            name: format!("account {key}"),
            cache_key: None,
            account,
            snapshot: Some(snapshot),
            listed: true,
            enabled: true,
            signed_in: true,
        }
    }

    #[test]
    fn next_up_is_the_account_with_the_most_to_spare_before_its_reset() {
        // More left, but most of its week still to go: 80% against 86%.
        let fuller = input(1, 0.2, 6 * DAY);
        // Less left, with less than half its week to go: 60% against 43%.
        let sparer = input(2, 0.4, 3 * DAY);
        let expected = sparer.id.clone();
        let next = next_up(&[fuller, sparer], Provider::Claude, NOW_MS).unwrap();
        assert_eq!(next.account, expected);
        assert_eq!(next.remaining_basis_points, 6_000);
        assert_eq!(next.window, ScoredWindow::Weekly);
        assert_eq!(next.caption(None), "60% left with 43% of its week to go");
        let session = NextUp {
            window: ScoredWindow::Session,
            ..next.clone()
        };
        assert_eq!(
            session.caption(None),
            "60% left with 43% of its 5-hour window to go"
        );
        // Ahead of an even spend, but not of its recent pace: the caption
        // reconciles the advice with the account's own forecast.
        let outlook = |verdict| AccountForecast {
            weekly: Some(weekly(Pace::Rough(0.1 / 86_400.0), verdict)),
            session: None,
            chart: None,
        };
        let may = outlook(Verdict::MayRunOut {
            earliest: NOW_MS / 1000 + DAY,
            resets_at: None,
        });
        assert_eq!(
            next.caption(Some(&may)),
            "60% left with 43% of its week to go, but it may run out at its fastest recent pace"
        );
        let lasts = outlook(Verdict::LastsUntilReset { resets_at: None });
        assert_eq!(
            next.caption(Some(&lasts)),
            "60% left with 43% of its week to go"
        );
        // The session's advice is not qualified by the weekly forecast.
        assert_eq!(
            session.caption(Some(&may)),
            "60% left with 43% of its 5-hour window to go"
        );
    }

    #[test]
    fn next_up_needs_two_routable_accounts_and_a_measured_choice() {
        // Alone, there is nothing to choose.
        assert_eq!(
            next_up(&[input(1, 0.4, DAY)], Provider::Claude, NOW_MS),
            None
        );
        // A second account routing refuses leaves one routable.
        let mut signed_out = input(2, 0.1, DAY);
        signed_out.signed_in = false;
        let mut archived = input(3, 0.1, DAY);
        archived.enabled = false;
        assert_eq!(
            next_up(
                &[input(1, 0.4, DAY), signed_out, archived],
                Provider::Claude,
                NOW_MS
            ),
            None
        );
        // An account the pane does not list is no candidate.
        let mut unlisted = input(2, 0.1, DAY);
        unlisted.listed = false;
        assert_eq!(
            next_up(&[input(1, 0.4, DAY), unlisted], Provider::Claude, NOW_MS),
            None
        );
        // With no figures, routing still picks one, but not by pace: no
        // recommendation claims it has more to spare.
        let unmeasured = |key| Input {
            snapshot: None,
            ..input(key, 0.0, DAY)
        };
        assert_eq!(
            next_up(&[unmeasured(1), unmeasured(2)], Provider::Claude, NOW_MS),
            None
        );
        // Routing's pick, when even it is behind its window's pace: 50% left
        // with 71% of its week to go, against 30% with 86%. It still leads.
        let behind = [input(1, 0.5, 5 * DAY), input(2, 0.7, 6 * DAY)];
        assert_eq!(next_up(&behind, Provider::Claude, NOW_MS), None);
        assert_eq!(
            leads(&behind, NOW_MS),
            BTreeMap::from([(Provider::Claude, behind[0].id.clone())])
        );
        // Another provider's accounts are not this one's.
        assert_eq!(
            next_up(
                &[input(1, 0.4, DAY), input(2, 0.2, DAY)],
                Provider::Codex,
                NOW_MS
            ),
            None
        );
    }

    #[test]
    fn the_chart_range_recomputes_the_pool_chart_and_an_unchanged_one_is_kept() {
        use crate::account::history::{AccountHistory, Point, UsageHistory, WindowHistory};
        let inputs = || vec![input(1, 0.4, 3 * DAY), input(2, 0.2, 5 * DAY)];
        let mut history = UsageHistory::default();
        for input in inputs() {
            let series = WindowHistory {
                kind: WindowKind::Weekly,
                label: "Weekly".into(),
                span_secs: Some(7 * DAY),
                points: vec![Point {
                    from: NOW - 10 * DAY,
                    until: NOW,
                    used: 2_000,
                    resets_at: Some((NOW + 3 * DAY) as i64),
                }],
            };
            let mut account = AccountHistory::default();
            account.windows.insert("weekly".into(), series);
            history
                .accounts
                .insert(input.account.cache_key().unwrap(), account);
        }
        let history = Arc::new(history);
        let chart = |forecasts: &Forecasts| {
            forecasts.providers[&Provider::Claude]
                .chart
                .clone()
                .expect("the pool has history to chart")
        };
        let run = |previous: &Forecasts, range| {
            forecast(
                inputs(),
                history.clone(),
                None,
                false,
                previous,
                NOW_MS,
                range,
            )
        };
        // Now is taken at the last whole step of the chart's grid.
        let spans = |chart: &UsageChartData, days: u64| {
            chart.end - chart.start == 2 * days * DAY
                && chart.now <= NOW
                && NOW - chart.now < 2 * days * DAY / chart::SAMPLES
        };
        let three = run(&Forecasts::default(), ChartRange::ThreeDays);
        assert!(spans(&chart(&three), 3));
        let again = run(&three, ChartRange::ThreeDays);
        assert!(
            Arc::ptr_eq(&chart(&three), &chart(&again)),
            "an unchanged chart keeps its geometry"
        );
        let seven = run(&again, ChartRange::SevenDays);
        assert!(spans(&chart(&seven), 7));
        assert!(!Arc::ptr_eq(&chart(&again), &chart(&seven)));
        // An account's own chart, in the popover, keeps its three days.
        let own = seven.accounts[&inputs()[0].id].chart.clone().unwrap();
        assert!(spans(&own, 3));
    }

    #[test]
    fn a_pool_outlook_leads_with_what_runs_out_and_warns_only_when_near() {
        use cagents_ui_accounts::forecast::{PoolForecast, PoolVerdict};
        let first = Account::system(Provider::Codex).id();
        let provider = |verdict, unmeasured| ProviderForecast {
            pool: PoolForecast {
                left: 0.4,
                measured: 2,
                unmeasured,
                verdict,
            },
            accounts: vec![first.clone()],
            pace: Some(0.09 / 86_400.0),
            learning: None,
            chart: None,
            charts_further_back: false,
        };
        let name = |_: &AccountId| Some("work".to_owned());
        let outlook =
            |verdict, unmeasured| pool_outlook(&provider(verdict, unmeasured), NOW, name).unwrap();
        let all = outlook(
            PoolVerdict::RunsOut {
                at: NOW + 3 * 3_600,
            },
            0,
        );
        assert_eq!(
            all.verdict.as_deref(),
            Some("All accounts run out in ≈\u{a0}3\u{a0}h")
        );
        assert_eq!(all.pace.as_deref(), Some("Pace ≈\u{a0}9% a day"));
        assert!(all.warning);
        let later = outlook(
            PoolVerdict::RunsOut {
                at: NOW + 3 * 86_400,
            },
            1,
        );
        let verdict = later.verdict.unwrap();
        assert!(
            verdict.starts_with("All measured accounts run out around "),
            "{verdict}"
        );
        assert!(!later.warning, "days away, it is stated, not warned of");
        let spent = outlook(
            PoolVerdict::NextSpent {
                account: 0,
                until: None,
            },
            0,
        );
        assert_eq!(spent.verdict.as_deref(), Some("work is spent"));
        assert!(spent.warning);
        let risky = outlook(
            PoolVerdict::NextMayRunOut {
                account: 0,
                earliest: NOW + 86_400,
            },
            0,
        );
        assert_eq!(
            risky.verdict.as_deref(),
            Some("work may run out before it resets")
        );
        assert!(!risky.warning);
        // Until there is a pace, how much of what it needs is recorded.
        let learning = |covered: u64| {
            let mut provider = provider(PoolVerdict::Unknown, 0);
            provider.pace = None;
            provider.learning = Some((covered * 3_600, 12 * 3_600));
            pool_outlook(&provider, NOW, name).unwrap().pace.unwrap()
        };
        assert_eq!(
            learning(3),
            format!(
                "No pace yet: {} of the {} it needs",
                hours(3 * 3_600),
                hours(12 * 3_600)
            )
        );
        assert_eq!(learning(12), "No pace yet");
        assert_eq!(learning(26), "No pace yet");
        let lasts = outlook(PoolVerdict::Lasts, 0);
        assert_eq!(
            lasts.verdict.as_deref(),
            Some("Every account lasts until it resets")
        );
        assert!(!lasts.warning);
    }

    #[test]
    fn a_run_out_range_keeps_each_end_in_its_own_terms() {
        const HOUR: u64 = 3_600;
        assert_eq!(
            run_out_range(NOW + 2 * HOUR, NOW + 5 * HOUR, NOW).as_deref(),
            Some("between ≈\u{a0}2\u{a0}h and ≈\u{a0}5\u{a0}h from now")
        );
        let mixed = run_out_range(NOW + 20 * HOUR, NOW + 3 * 86_400, NOW).unwrap();
        assert!(
            mixed.starts_with("between ≈\u{a0}20\u{a0}h from now and "),
            "{mixed}"
        );
        assert!(!mixed.contains(" and ≈"), "{mixed}");
        // Ends that read the same are no range.
        assert_eq!(
            run_out_range(NOW + 2 * HOUR, NOW + 2 * HOUR + 60, NOW),
            None
        );
    }

    #[test]
    fn remote_history_unsupported_marks_unavailable_and_suppresses_learning_copy() {
        let inputs = vec![input(1, 0.4, 3 * DAY), input(2, 0.2, 5 * DAY)];
        let forecasts = compute_from_remote_result(
            inputs,
            Ok(None),
            &Forecasts::default(),
            NOW_MS,
            ChartRange::ThreeDays,
        );
        assert!(forecasts.history_unavailable);
        let provider = forecasts
            .providers
            .get(&Provider::Claude)
            .expect("pool summary is still computed from snapshots");
        assert!(provider.chart.is_none());
        assert!(provider.learning.is_none());
        assert!(!provider.has_history());
        assert_eq!(
            pool_outlook(provider, NOW, |_| Some("account".into())),
            None,
            "unsupported device must not claim history is still warming up"
        );
    }

    #[test]
    fn there_is_history_once_some_range_can_chart_it() {
        use crate::account::history::{AccountHistory, Point, UsageHistory, WindowHistory};
        let read = |from: u64, until: u64| {
            let mut account = input(1, 0.4, 3 * DAY);
            account.cache_key = Some("claude:/home".into());
            let mut readings = AccountHistory::default();
            readings.windows.insert(
                "weekly".into(),
                WindowHistory {
                    kind: WindowKind::Weekly,
                    label: "Weekly".into(),
                    span_secs: Some(7 * DAY),
                    points: vec![Point {
                        from,
                        until,
                        used: 4_000,
                        resets_at: Some((NOW + 3 * DAY) as i64),
                    }],
                },
            );
            let mut history = UsageHistory::default();
            history.accounts.insert("claude:/home".into(), readings);
            let forecasts = compute_from_remote_result(
                vec![account],
                Ok(Some(history)),
                &Forecasts::default(),
                NOW_MS,
                ChartRange::ThreeDays,
            );
            let provider = &forecasts.providers[&Provider::Claude];
            (provider.chart.is_some(), provider.has_history())
        };
        // The first reading of all, newer than the chart's last step, and a
        // recent reading (`NOW - 4320`, aligned with the 7-day 42-minute grid
        // but missed by the 3-day 18-minute grid) must not claim history
        // further back.
        assert_eq!(read(NOW, NOW), (false, false));
        assert_eq!(read(NOW - 4_320, NOW - 4_320), (false, false));
        assert_eq!(read(NOW - 2 * DAY, NOW), (true, true));
        // Only the longer range reaches this one, and no range that one.
        assert_eq!(read(NOW - 6 * DAY, NOW - 5 * DAY), (false, true));
        assert_eq!(read(NOW - 20 * DAY, NOW - 19 * DAY), (false, false));
    }

    #[test]
    fn remote_history_matches_remote_cache_key_and_preserves_history_on_transient_error() {
        use crate::account::history::{AccountHistory, Point, UsageHistory, WindowHistory};

        let mut account_input = input(1, 0.4, 3 * DAY);
        let remote_key = "claude:/remote/canonical/home".to_owned();
        account_input.cache_key = Some(remote_key.clone());

        let mut history = UsageHistory::default();
        let mut account_history = AccountHistory::default();
        account_history.windows.insert(
            "weekly".into(),
            WindowHistory {
                kind: WindowKind::Weekly,
                label: "Weekly".into(),
                span_secs: Some(7 * DAY),
                points: vec![Point {
                    from: NOW - 2 * DAY,
                    until: NOW,
                    used: 4_000,
                    resets_at: Some((NOW + 3 * DAY) as i64),
                }],
            },
        );
        history.accounts.insert(remote_key, account_history);

        let loaded = compute_from_remote_result(
            vec![account_input],
            Ok(Some(history)),
            &Forecasts::default(),
            NOW_MS,
            ChartRange::ThreeDays,
        );
        assert!(!loaded.history_unavailable);
        let chart = loaded.providers[&Provider::Claude]
            .chart
            .clone()
            .expect("remote cache key matches history");

        // A transient error keeps the already-loaded history and does not claim
        // the device lacks AccountsHistory.
        let mut account_input = input(1, 0.4, 3 * DAY);
        account_input.cache_key = Some("claude:/remote/canonical/home".to_owned());
        let after_error = compute_from_remote_result(
            vec![account_input],
            Err("device busy".into()),
            &loaded,
            NOW_MS,
            ChartRange::ThreeDays,
        );
        assert!(!after_error.history_unavailable);
        assert!(Arc::ptr_eq(
            &chart,
            after_error.providers[&Provider::Claude]
                .chart
                .as_ref()
                .expect("previous remote chart retained across transient error"),
        ));
    }
}
