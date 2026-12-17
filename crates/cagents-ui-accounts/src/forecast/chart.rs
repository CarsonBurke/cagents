//! What a usage chart plots: how much a pool of accounts, or one account,
//! had left over the past days, and how much it is projected to have.
//!
//! Both are sampled on one grid across the chart's span, fine enough that a
//! card's width holds every sample, with the exact moments of each reset
//! added to the projection so its sawtooth refills on the right minute.
//! An account counts toward a past moment only once its history began, and
//! the pool's figure for a moment exists only when every such account was
//! observed then: a moment nobody observed is a gap, never a guess. Where
//! an account's history begins, the pool's line breaks rather than steps,
//! since its figure is then the mean of different accounts. The projection
//! averages the accounts the line ends with, so the two meet at now.
//!
//! The span reaches back as far as asked, and ahead through the latest of
//! the members' next resets and a little beyond, so the chart shows where
//! the window runs to, the refill at its reset and the start of the next;
//! with no reset known it reaches as far ahead as asked.
//!
//! The grid is anchored to whole steps of the asked span, and now is taken
//! at the last whole step, so a chart recomputed a minute later is the same
//! chart and keeps its drawing.

use cagents::account::history::{GAP, WindowHistory};

use super::WindowForecast;

/// How many grid steps a chart's span is cut into: one per two pixels of a
/// wide card.
pub const SAMPLES: u64 = 480;

/// One account's part in a chart: its recorded weekly series, if any, and
/// its forecast.
#[derive(Debug, Clone, Copy)]
pub struct Member<'a> {
    pub history: Option<&'a WindowHistory>,
    pub forecast: &'a WindowForecast,
}

/// A moment of a chart.
#[derive(Debug, Clone, PartialEq)]
pub enum Sample {
    /// Observed: the mean fraction left, and each member's, `None` for a
    /// member whose history had not begun.
    Observed {
        left: f32,
        members: Vec<Option<f32>>,
    },
    /// Nothing observed every member then.
    Unobserved,
    /// Projected at the central pace, with the plausible range when the
    /// pace has one.
    Projected {
        left: f32,
        range: Option<(f32, f32)>,
    },
}

/// Every moment a chart plots, in time order.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Plot {
    pub start: u64,
    pub now: u64,
    pub end: u64,
    /// Each reset after now within the span, in time order, without repeats.
    pub resets: Vec<u64>,
    pub samples: Vec<(u64, Sample)>,
}

impl Plot {
    /// The observed stretches, split at each gap and wherever the accounts
    /// counted change.
    pub fn observed(&self) -> Vec<Vec<(u64, f32)>> {
        let mut stretches: Vec<Vec<(u64, f32)>> = Vec::new();
        let mut current = Vec::new();
        let mut counted: Option<Vec<bool>> = None;
        for (at, sample) in &self.samples {
            match sample {
                Sample::Observed { left, members } => {
                    let these: Vec<bool> = members.iter().map(Option::is_some).collect();
                    if counted.as_ref().is_some_and(|counted| *counted != these)
                        && !current.is_empty()
                    {
                        stretches.push(std::mem::take(&mut current));
                    }
                    counted = Some(these);
                    current.push((*at, *left));
                }
                _ if !current.is_empty() => stretches.push(std::mem::take(&mut current)),
                _ => {}
            }
        }
        if !current.is_empty() {
            stretches.push(current);
        }
        stretches
    }

    /// The central projection.
    pub fn projected(&self) -> Vec<(u64, f32)> {
        self.samples
            .iter()
            .filter_map(|(at, sample)| match sample {
                Sample::Projected { left, .. } => Some((*at, *left)),
                _ => None,
            })
            .collect()
    }

    /// The projection's range, least and most left.
    pub fn band(&self) -> Vec<(u64, f32, f32)> {
        self.samples
            .iter()
            .filter_map(|(at, sample)| match sample {
                Sample::Projected {
                    range: Some((low, high)),
                    ..
                } => Some((*at, *low, *high)),
                _ => None,
            })
            .collect()
    }

    /// Whether anything at all was observed in the span.
    pub fn has_history(&self) -> bool {
        self.samples
            .iter()
            .any(|(_, sample)| matches!(sample, Sample::Observed { .. }))
    }
}

/// What `history` had left at `at`: the figure of the reading in effect,
/// held toward the next reading for up to [`GAP`] unless a reset passed
/// meanwhile; `None` before the history began, across a gap, and after the
/// latest reading, where what came next is not yet known.
pub fn left_observed(history: &WindowHistory, at: u64) -> Option<f32> {
    let index = history.points.partition_point(|point| point.from <= at);
    let point = history.points.get(index.checked_sub(1)?)?;
    let reset_passed = point
        .resets_at
        .is_some_and(|reset| reset <= at as i64 && reset > point.until as i64);
    let held =
        index < history.points.len() && at.saturating_sub(point.until) <= GAP && !reset_passed;
    (at <= point.until || held).then(|| (1.0 - point.used()).clamp(0.0, 1.0))
}

/// When `history` began, if it has.
fn began(history: Option<&WindowHistory>) -> Option<u64> {
    history?.points.first().map(|point| point.from)
}

/// How much of a chart's span, up to its last reset, runs on after it: enough
/// to show the refill and the next period starting, little enough that the
/// time before it keeps the width.
const AFTER_RESET: u64 = 10;

/// How far past now a reset may lie and still set the span: a little over
/// a weekly period, the longest a window runs, so a reset reported far off
/// cannot stretch the chart, and its samples, without bound.
const RESET_HORIZON: u64 = 8 * 86_400;

/// `forecast`'s resets after `now`, through `until`, in time order.
fn resets_after(forecast: &WindowForecast, now: u64, until: u64) -> impl Iterator<Item = u64> {
    let period = forecast.period.max(1);
    let first = forecast.resets_at.map(|reset| {
        if reset > now {
            reset
        } else {
            let periods = ((now - reset) / period).saturating_add(1);
            reset.saturating_add(periods.saturating_mul(period))
        }
    });
    std::iter::successors(first, move |reset| reset.checked_add(period))
        .take_while(move |reset| *reset <= until)
}

/// Samples `members` from `now - past`, Unix seconds, with now taken at its
/// last whole step, through the latest of their next resets within
/// [`RESET_HORIZON`] and a tenth of the span beyond, or to `now + ahead`
/// where none has one.
pub fn plot(members: &[Member<'_>], now: u64, past: u64, ahead: u64) -> Plot {
    let step = (past.saturating_add(ahead) / SAMPLES).max(1);
    let now = now / step * step;
    let start = now.saturating_sub(past);
    let horizon = now.saturating_add(RESET_HORIZON.max(ahead));
    let last_reset = members
        .iter()
        .filter_map(|member| resets_after(member.forecast, now, horizon).next())
        .max();
    let end = match last_reset {
        Some(last) => last.saturating_add((last - start) / AFTER_RESET),
        None => now.saturating_add(ahead),
    };
    // Every reset the span reaches, a member's second among them.
    let mut resets: Vec<u64> = members
        .iter()
        .flat_map(|member| resets_after(member.forecast, now, end))
        .collect();
    resets.sort_unstable();
    resets.dedup();
    let mut samples = Vec::new();

    // The past, on the grid, then exactly now.
    let grid = (start..now).step_by(step as usize).chain([now]);
    for at in grid {
        let mut values = Vec::with_capacity(members.len());
        let mut counted = 0usize;
        let mut sum = 0.0f32;
        let mut missing = false;
        for member in members {
            let value = match began(member.history) {
                Some(began) if began <= at => {
                    let value = member
                        .history
                        .and_then(|history| left_observed(history, at));
                    missing |= value.is_none();
                    value
                }
                _ => None,
            };
            if let Some(value) = value {
                counted += 1;
                sum += value;
            }
            values.push(value);
        }
        let sample = if counted > 0 && !missing {
            Sample::Observed {
                left: sum / counted as f32,
                members: values,
            }
        } else {
            Sample::Unobserved
        };
        samples.push((at, sample));
    }

    // The future, when every member can be projected at a pace: the grid,
    // plus each reset and the moment before it, so the refill is a vertical
    // edge. It averages the members whose history has begun, as the
    // observed line does, unless none has.
    let begun: Vec<Member> = members
        .iter()
        .copied()
        .filter(|member| began(member.history).is_some_and(|began| began <= now))
        .collect();
    let members = if begun.is_empty() { members } else { &begun };
    let projecting = !members.is_empty()
        && members
            .iter()
            .all(|member| member.forecast.projects() && member.forecast.pace.central().is_some());
    if projecting {
        // From the latest reading, so the projection meets the observed
        // line where it ends rather than at now.
        let from = members
            .iter()
            .map(|member| member.forecast.observed_at)
            .max()
            .unwrap_or(now)
            .clamp(start, now);
        // After the latest reading the projection speaks for the time; an
        // unobserved moment there would only interrupt it.
        samples.retain(|(at, sample)| *at <= from || !matches!(sample, Sample::Unobserved));
        let mut moments: Vec<u64> = ((now / step + 1) * step..=end)
            .step_by(step as usize)
            .collect();
        for member in members {
            let forecast = member.forecast;
            let Some(first) = forecast.resets_at else {
                continue;
            };
            let mut reset = first;
            while reset <= end {
                if reset > from {
                    moments.extend([reset - 1, reset]);
                }
                reset = reset.saturating_add(forecast.period.max(1));
            }
        }
        moments.retain(|at| *at > from && *at <= end);
        moments.sort_unstable();
        moments.dedup();
        // A rough pace has no range, and neither does a pool with one.
        let ranged = members
            .iter()
            .all(|member| matches!(member.forecast.pace, super::Pace::Estimated { .. }));
        let mean = |at: u64, pace: fn(&WindowForecast) -> Option<f64>| -> f32 {
            let total: f64 = members
                .iter()
                .map(|member| {
                    let forecast = member.forecast;
                    forecast.left_at(at, pace(forecast).unwrap_or(0.0))
                })
                .sum();
            (total / members.len() as f64) as f32
        };
        let central = |forecast: &WindowForecast| forecast.pace.central();
        let slow = |forecast: &WindowForecast| forecast.pace.slow();
        let fast = |forecast: &WindowForecast| forecast.pace.fast();
        for at in std::iter::once(from).chain(moments) {
            let range = ranged.then(|| {
                let (one, other) = (mean(at, fast), mean(at, slow));
                (one.min(other), one.max(other))
            });
            samples.push((
                at,
                Sample::Projected {
                    left: mean(at, central),
                    range,
                },
            ));
        }
    }
    // The projection may begin at a reading before now.
    samples.sort_by_key(|(at, _)| *at);
    Plot {
        start,
        now,
        end,
        resets,
        samples,
    }
}

#[cfg(test)]
mod tests;
