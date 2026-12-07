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
};
use crate::agent::Provider;

/// How far ahead a pool running dry is looked for: one weekly period.
const HORIZON: u64 = 7 * 86_400;

/// How far back and ahead a chart reaches.
const CHART_SPAN: u64 = 3 * 86_400;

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
    /// Unix seconds of the latest reading any pooled account's history
    /// holds, however old, so a card without a chart can tell no history
    /// from none lately.
    pub latest_reading: Option<u64>,
}

/// Every forecast, with the history they came from.
#[derive(Debug, Default)]
pub struct Forecasts {
    pub accounts: BTreeMap<AccountId, AccountForecast>,
    pub providers: BTreeMap<Provider, ProviderForecast>,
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
    pub account: Account,
    pub snapshot: Option<UsageSnapshot>,
    /// Whether the pane lists the account, so it counts toward its pool.
    pub listed: bool,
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

/// Reads the history again if its file changed since `previous` read it,
/// and forecasts `inputs` as of `now`, Unix milliseconds. Blocking.
pub(super) fn compute(
    inputs: Vec<Input>,
    cache: &Cache,
    previous: &Forecasts,
    now: u64,
) -> Forecasts {
    let stamp = std::fs::symlink_metadata(cache.history_path())
        .and_then(|metadata| metadata.modified())
        .ok();
    let history = if stamp.is_some() && stamp == previous.stamp {
        previous.history.clone()
    } else {
        Arc::new(cache.history(now))
    };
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
            .account
            .cache_key()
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
            let plot = chart::plot(&[member], now_secs, CHART_SPAN, CHART_SPAN);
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
            let learning = pace
                .is_none()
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
            let latest_reading = chart_members
                .iter()
                .filter_map(|member| Some(member.history?.points.last()?.until))
                .max();
            let plot = chart::plot(&chart_members, now_secs, CHART_SPAN, CHART_SPAN);
            let run_out = match pool.verdict {
                PoolVerdict::RunsOut { at } => Some(at),
                _ => None,
            };
            let chart = chart_data(&plot, &names, run_out, now_secs);
            let accounts = members.into_iter().map(|(id, _)| id).collect();
            (
                provider,
                ProviderForecast {
                    pool,
                    accounts,
                    pace,
                    learning,
                    chart,
                    latest_reading,
                },
            )
        })
        .collect();
    let mut forecasts = Forecasts {
        accounts,
        providers,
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

/// A fraction as a whole number of percent, without the sign, for the
/// lower end of a range: `30` in `30–52%`.
fn percent_figure(left: f32) -> String {
    format!("{:.0}", (left * 100.0).clamp(0.0, 100.0))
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
                        "{moment} · ≈ {} left{range}\nProjected at the recent pace",
                        percent(*left)
                    )
                }
            };
            (*at, text)
        })
        .collect();
    let run_out = run_out
        .filter(|at| (plot.now..=plot.end).contains(at))
        .map(|at| {
            let moment = cagents_ui_accounts::forecast::approximate_moment(at, now);
            let words = if moment.starts_with("in ") {
                format!("Runs out {moment}")
            } else {
                format!("Runs out ≈ {moment}")
            };
            (at, words)
        });
    Some(Arc::new(UsageChartData {
        start: plot.start,
        end: plot.end,
        now: plot.now,
        observed: plot.observed(),
        projected: plot.projected(),
        band: plot.band(),
        run_out,
        ticks: day_ticks(plot.start, plot.end),
        readouts,
    }))
}

/// A forecast's verdict in words: a few for a table cell, a sentence for
/// its tooltip, and whether it warns.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct VerdictWords {
    pub short: String,
    pub detail: String,
    /// One line that leads with the verdict, for where the window's figure
    /// and reset are shown just above: `Weekly forecast: lasts until reset,
    /// at ≈ 11% of the weekly allowance a day`.
    pub line: String,
    pub warning: bool,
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
                ", at {}",
                cagents_ui_accounts::forecast::describe_pace(forecast.kind, pace)
            )
        })
        .unwrap_or_default();
    let words = |short: String, detail: String, warning, verdict: String| VerdictWords {
        short,
        detail,
        line: format!("Weekly forecast: {verdict}"),
        warning,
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
            false,
            "too soon to tell".into(),
        ),
        Verdict::Exhausted { resets_at } => words(
            "Spent".into(),
            format!("Nothing is left until it {}.", next_reset(resets_at)),
            true,
            "spent until it resets".into(),
        ),
        Verdict::LastsUntilReset { resets_at } => words(
            "Until reset".into(),
            format!(
                "{}, some is left when it {}.",
                basis(forecast),
                next_reset(resets_at)
            ),
            false,
            format!("lasts until reset{pace}"),
        ),
        Verdict::Idle => words(
            "Not in use".into(),
            "It is not being drawn on.".into(),
            false,
            "not in use".into(),
        ),
        Verdict::RunsOut {
            at,
            earliest,
            latest,
            resets_at,
        } => {
            let range = match latest {
                Some(latest) if latest.saturating_sub(earliest) >= 3_600 => format!(
                    ", between {} and {}",
                    moment(earliest.max(now)),
                    moment(latest)
                ),
                Some(_) => String::new(),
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
                format!("it runs out {}", approximate_moment(at, now))
            };
            words(
                short,
                format!("{}, {runs_out}{range}.{reset}", basis(forecast)),
                true,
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
                    format!("runs out {}", approximate_moment(earliest, now))
                }
            ),
            true,
            format!("may run out before it resets{pace}"),
        ),
    })
}

/// A provider summary's outlook sentence, and whether it warns.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct PoolOutlook {
    pub sentence: String,
    pub warning: bool,
}

/// What `forecast` says about a provider's accounts together as of `now`,
/// Unix seconds, naming accounts with `name`: how fast they drain, and what
/// runs out first, or `None` when there is nothing to say.
pub(super) fn pool_outlook(
    forecast: &ProviderForecast,
    now: u64,
    name: impl Fn(&AccountId) -> Option<String>,
) -> Option<PoolOutlook> {
    use cagents_ui_accounts::forecast::{PoolVerdict, approximate_moment, describe_pace};
    let moment = |at: u64| account::format_local_moment(at as i64, now as i64);
    let pool = &forecast.pool;
    let every = if pool.unmeasured > 0 {
        "every measured account"
    } else {
        "every account"
    };
    let named = |index: usize| forecast.accounts.get(index).and_then(&name);
    let mut parts: Vec<String> = Vec::new();
    if let Some(pace) = forecast.pace {
        parts.push(format!("Using {}", describe_pace(WindowKind::Weekly, pace)));
    } else if let Some((covered, needed)) = forecast.learning {
        parts.push(format!(
            "Not enough history for a pace yet ({} of {})",
            hours(covered.min(needed)),
            hours(needed)
        ));
    }
    let until = |until: Option<u64>| {
        until
            .map(|until| format!(" until {}", moment(until)))
            .unwrap_or_default()
    };
    let verdict = match pool.verdict {
        PoolVerdict::Unknown => None,
        PoolVerdict::Spent { until: reset } => Some(format!("{every} is spent{}", until(reset))),
        PoolVerdict::RunsOut { at } => {
            Some(format!("{every} runs out {}", approximate_moment(at, now)))
        }
        PoolVerdict::NextSpent {
            account,
            until: reset,
        } => named(account).map(|name| format!("{name} is spent{}", until(reset))),
        PoolVerdict::NextRunsOut { account, at } => named(account).map(|name| {
            if at <= now {
                format!("{name} may already have run out")
            } else {
                format!("{name} runs out {}", approximate_moment(at, now))
            }
        }),
        PoolVerdict::NextMayRunOut { account, .. } => {
            named(account).map(|name| format!("{name} may run out before it resets"))
        }
        PoolVerdict::Lasts => Some("lasts until each account resets".into()),
    };
    let warning =
        verdict.is_some() && !matches!(pool.verdict, PoolVerdict::Lasts | PoolVerdict::Unknown);
    parts.extend(verdict);
    // Names can hold a middle dot themselves.
    let mut sentence = parts.join("; ");
    let first = sentence.chars().next()?;
    sentence.replace_range(..first.len_utf8(), &first.to_uppercase().to_string());
    Some(PoolOutlook { sentence, warning })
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
            "Weekly forecast: lasts until reset, at ≈ 9% of the weekly allowance a day"
        );
        assert!(!lasts.warning);
        assert!(
            lasts
                .detail
                .starts_with("At ≈ 9% of the weekly allowance a day, some is left when it resets "),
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
        assert_eq!(soon.short, "≈ 3 h more");
        assert!(
            soon.line
                .starts_with("Weekly forecast: runs out in ≈ 3 h, at "),
            "{}",
            soon.line
        );
        assert!(soon.warning);
        assert!(
            soon.detail.contains("it runs out in ≈ 3 h, between "),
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
        assert!(!later.detail.contains("between"));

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
    fn a_pool_outlook_names_what_runs_out_and_whom_it_covers() {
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
            latest_reading: None,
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
            all.sentence,
            "Using ≈ 9% of the weekly allowance a day; every account runs out in ≈ 3 h"
        );
        assert!(all.warning);
        let measured = outlook(
            PoolVerdict::RunsOut {
                at: NOW + 3 * 3_600,
            },
            1,
        );
        assert!(
            measured
                .sentence
                .ends_with("every measured account runs out in ≈ 3 h"),
            "{}",
            measured.sentence
        );
        let spent = outlook(
            PoolVerdict::NextSpent {
                account: 0,
                until: None,
            },
            0,
        );
        assert!(
            spent.sentence.ends_with("; work is spent"),
            "{}",
            spent.sentence
        );
        assert!(spent.warning);
        let risky = outlook(
            PoolVerdict::NextMayRunOut {
                account: 0,
                earliest: NOW + 86_400,
            },
            0,
        );
        assert!(
            risky
                .sentence
                .ends_with("work may run out before it resets")
        );
        let lasts = outlook(PoolVerdict::Lasts, 0);
        assert!(lasts.sentence.ends_with("lasts until each account resets"));
        assert!(!lasts.warning);
    }
}
