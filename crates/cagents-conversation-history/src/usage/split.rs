//! Whether what was used on this computer explains how an account's limit
//! filled up, and which work took how much of it.
//!
//! Providers say how full a limit is, not what filled it. Where the account
//! is used here alone, its figure rises with the work the transcripts show,
//! and each rise can be put down to what ran while it happened. Where it is
//! used elsewhere too, or the provider weighs work in ways API prices don't,
//! the two part, and no split is made. Which of the two it is, is decided by
//! [`fit`] alone.
use crate::account::history::Point;

/// The least rise compared with the work behind it, as a part of the limit.
/// Providers round to a percent, which smaller rises are mostly made of.
const CHUNK: f64 = 0.02;
/// The fewest such rises a fit is tried on.
const CHUNKS: usize = 5;
/// The least part of the rises the work has to explain for a split.
const EXPLAINED: f64 = 0.5;
/// How much faster than usual a limit may fill up before the rest is put
/// down to work elsewhere.
const FASTER: f64 = 2.0;

/// A part of a limit used up between two moments, in Unix milliseconds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rise {
    pub from_ms: i64,
    pub until_ms: i64,
    pub amount: f64,
}

/// What this computer's work says about an account's rises.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Fit {
    /// It explains them: a unit of work takes this part of the limit.
    PerWork(f64),
    /// It doesn't.
    Unexplained,
    /// There is too little to tell by.
    TooEarly,
}

/// The rises between a window's readings, and those of its current period
/// apart.
pub fn rises(points: &[Point], span_ms: Option<i64>) -> (Vec<Rise>, Vec<Rise>) {
    let mut all = Vec::new();
    let mut current = Vec::new();
    let mut before: Option<&Point> = None;
    for point in points {
        let ms = |seconds: u64| i64::try_from(seconds).unwrap_or(0).saturating_mul(1_000);
        let same = before.filter(|before| before.same_period(point));
        if same.is_none() {
            current.clear();
        }
        let rise = match same {
            Some(before) => Rise {
                from_ms: ms(before.until),
                until_ms: ms(point.from),
                amount: f64::from(point.used()) - f64::from(before.used()),
            },
            // A period starts empty, when the one before it ended.
            None => Rise {
                from_ms: point
                    .resets_at
                    .zip(span_ms)
                    .map(|(resets_at, span_ms)| resets_at.saturating_mul(1_000) - span_ms)
                    .into_iter()
                    .chain(before.map(|before| ms(before.until)))
                    .max()
                    .unwrap_or_else(|| ms(point.from)),
                until_ms: ms(point.from),
                amount: f64::from(point.used()),
            },
        };
        if rise.amount > 0.0 {
            current.push(rise);
            // What was used before the first reading may be from before
            // anything here was counted.
            if before.is_some() {
                all.push(rise);
            }
        }
        before = Some(point);
    }
    (all, current)
}

/// Decides whether `work`, what was used here between two moments, explains
/// `rises`.
///
/// Rises are taken together until they come to [`CHUNK`]. Their usual size
/// for the work done is the median over those, and what the sizes that
/// predicts miss, set against all that was used, may be at most half of it.
pub fn fit(rises: &[Rise], work: impl Fn(i64, i64) -> f64) -> Fit {
    let mut chunks = Vec::new();
    let mut chunk = (0.0, 0.0);
    for rise in rises {
        chunk.0 += rise.amount;
        chunk.1 += work(rise.from_ms, rise.until_ms);
        if chunk.0 >= CHUNK {
            chunks.push(std::mem::take(&mut chunk));
        }
    }
    if chunks.len() < CHUNKS {
        return Fit::TooEarly;
    }
    let mut rates: Vec<f64> = chunks
        .iter()
        .filter(|(_, work)| *work > 0.0)
        .map(|(amount, work)| amount / work)
        .collect();
    if rates.is_empty() {
        return Fit::Unexplained;
    }
    rates.sort_by(f64::total_cmp);
    let rate = rates[rates.len() / 2];
    let used: f64 = chunks.iter().map(|(amount, _)| amount).sum();
    let missed: f64 = chunks
        .iter()
        .map(|(amount, work)| (amount - rate * work).abs())
        .sum();
    if 1.0 - missed / used >= EXPLAINED {
        Fit::PerWork(rate)
    } else {
        Fit::Unexplained
    }
}

/// Puts each of `rises` down to what ran while it happened: `work` gives
/// that for each of `parts` groups. Answers the part of the limit each group
/// took, and what is left over for work elsewhere.
pub fn attribute(
    rises: &[Rise],
    rate: f64,
    parts: usize,
    work: impl Fn(i64, i64) -> Vec<f64>,
) -> (Vec<f64>, f64) {
    let mut taken = vec![0.0; parts];
    let mut elsewhere = 0.0;
    for rise in rises {
        let work = work(rise.from_ms, rise.until_ms);
        let total: f64 = work.iter().sum();
        let here = rise.amount.min(FASTER * rate * total);
        elsewhere += rise.amount - here;
        if total > 0.0 {
            for (taken, work) in taken.iter_mut().zip(work) {
                *taken += here * work / total;
            }
        }
    }
    (taken, elsewhere)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: i64 = 3_600_000;

    /// An hour each, rising by the given percents.
    fn hourly(percents: &[f64]) -> Vec<Rise> {
        (0..)
            .zip(percents)
            .map(|(hour, percent)| Rise {
                from_ms: hour * HOUR,
                until_ms: (hour + 1) * HOUR,
                amount: percent / 100.0,
            })
            .collect()
    }

    fn during(work: &[f64]) -> impl Fn(i64, i64) -> f64 {
        |from, _| work[usize::try_from(from / HOUR).unwrap()]
    }

    #[test]
    fn a_limit_that_fills_with_the_work_here_is_split() {
        let rises = hourly(&[2.0, 4.0, 3.0, 6.0, 2.0, 5.0]);
        let Fit::PerWork(rate) = fit(&rises, during(&[10.0, 21.0, 14.0, 33.0, 9.0, 24.0])) else {
            panic!("the work explains it");
        };
        assert!((0.0019..0.0022).contains(&rate), "{rate}");
    }

    #[test]
    fn a_limit_that_fills_without_the_work_here_is_not() {
        // The account of someone who works mostly on another computer.
        let rises = hourly(&[2.0, 4.0, 3.0, 6.0, 2.0, 5.0]);
        for work in [
            [30.0, 1.0, 2.0, 1.0, 40.0, 1.0],
            [0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            [0.0, 0.0, 9.0, 0.0, 0.0, 0.0],
        ] {
            assert_eq!(fit(&rises, during(&work)), Fit::Unexplained, "{work:?}");
        }
    }

    #[test]
    fn a_few_rises_are_too_little_to_tell_by() {
        let rises = hourly(&[2.0, 2.0, 2.0, 2.0]);
        assert_eq!(fit(&rises, during(&[1.0; 4])), Fit::TooEarly);
        // Ten of a percent each are five that can be compared.
        let rises = hourly(&[1.0; 10]);
        assert!(matches!(
            fit(&rises, during(&[1.0; 10])),
            Fit::PerWork(_)
        ));
    }

    #[test]
    fn each_rise_goes_to_what_ran_meanwhile_and_the_rest_elsewhere() {
        let rises = hourly(&[4.0, 2.0, 10.0]);
        let work = [[3.0, 1.0], [0.0, 0.0], [1.0, 0.0]];
        let (taken, elsewhere) = attribute(&rises, 0.01, 2, |from, _| {
            work[usize::try_from(from / HOUR).unwrap()].to_vec()
        });
        // The third rose five times as fast as usual: twice is put down to
        // the work here.
        let close = |value: f64, expected: f64| (value - expected).abs() < 1e-9;
        assert!(close(taken[0], 0.03 + 0.02), "{taken:?}");
        assert!(close(taken[1], 0.01), "{taken:?}");
        assert!(close(elsewhere, 0.02 + 0.08), "{elsewhere}");
    }

    #[test]
    fn only_the_current_period_is_split_and_every_period_is_compared() {
        let point = |hour: u64, used: u32, resets_at: i64| Point {
            from: hour * 3_600,
            until: hour * 3_600,
            used,
            resets_at: Some(resets_at),
        };
        let week = 7 * 24 * HOUR;
        let first = 100 * 3_600;
        let second = first + 7 * 24 * 3_600;
        let points = [
            point(90, 5_000, first),
            point(95, 5_500, first),
            point(103, 100, second),
            point(104, 300, second),
        ];
        let (all, current) = rises(&points, Some(week));
        assert_eq!(all.len(), 3);
        assert_eq!(
            current
                .iter()
                .map(|rise| (rise.from_ms / HOUR, rise.until_ms / HOUR))
                .collect::<Vec<_>>(),
            [(100, 103), (103, 104)]
        );
    }
}
