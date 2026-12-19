use std::{collections::BTreeMap, fmt::Write};

use cagents::account::{
    forecasts::{Calibration, Report},
    home::Homes,
    registry::Store,
};

use super::{AppError, CommandOutput, json, login_history::timestamp};

pub(in crate::control) fn execute() -> Result<CommandOutput, AppError> {
    let now = cagents::chat::now_ms().ok_or_else(|| {
        AppError::new(
            "account_forecasts",
            "The system clock is before the Unix epoch",
        )
    })?;
    let mut report = Report::installation(now).ok_or_else(|| {
        AppError::new(
            "account_forecasts",
            "This installation has no cache directory",
        )
    })?;
    name_accounts(&mut report);
    Ok(CommandOutput {
        command: "account.forecasts",
        human: human(&report),
        data: json!({ "forecasts": report }),
    })
}

/// Names each account by its ID where the account list still has it,
/// rather than by the home the usage cache files it under.
fn name_accounts(report: &mut Report) {
    let Some(registry) = Store::installation().and_then(|store| store.try_load().ok()) else {
        return;
    };
    let homes = Homes::installation();
    let ids: BTreeMap<String, String> = registry
        .all_accounts(homes.as_ref())
        .into_iter()
        .filter_map(|account| Some((account.cache_key()?, account.id().as_str().to_owned())))
        .collect();
    let rename = |account: &mut String| {
        if let Some(id) = ids.get(account) {
            account.clone_from(id);
        }
    };
    report
        .windows
        .iter_mut()
        .for_each(|window| rename(&mut window.account));
    report
        .rates
        .iter_mut()
        .for_each(|rate| rename(&mut rate.account));
}

fn percent(fraction: f64) -> String {
    let percent = fraction * 100.0;
    if percent != 0.0 && percent.abs() < 10.0 {
        format!("{percent:.1}%")
    } else {
        format!("{percent:.0}%")
    }
}

fn human(report: &Report) -> String {
    let mut text = String::new();
    let Some(since) = report.since else {
        let _ = writeln!(
            text,
            "No routing forecasts have been recorded. Automatic routing records one when it compares several measured accounts for a new conversation."
        );
        rates(&mut text, report);
        return text;
    };
    let overall = &report.overall;
    let _ = writeln!(
        text,
        "Routing forecasts since {}: {} decisions; {} forecasts scored, {} not yet resolved.",
        timestamp(since),
        report.decisions,
        overall.forecasts,
        report.unresolved,
    );
    if overall.forecasts == 0 {
        rates(&mut text, report);
        return text;
    }

    let _ = writeln!(text, "\nRunning out before the reset");
    let _ = writeln!(
        text,
        "  {:<14}{:>10}{:>16}{:>10}",
        "Forecast risk", "Forecasts", "Mean forecast", "Ran out"
    );
    for bin in overall.bins.iter().filter(|bin| bin.forecasts != 0) {
        let _ = writeln!(
            text,
            "  {:<14}{:>10}{:>16}{:>10}",
            format!("{:.0}%–{:.0}%", bin.from * 100.0, bin.to * 100.0),
            bin.forecasts,
            percent(bin.mean_risk),
            percent(f64::from(bin.exhausted) / f64::from(bin.forecasts)),
        );
    }
    let _ = writeln!(
        text,
        "  Brier score {:.3}, where 0 is perfect.",
        overall.brier
    );

    let _ = writeln!(
        text,
        "\nConsumption until the reset, in shares of the window"
    );
    consumption(&mut text, "All forecasts", overall);
    consumption(&mut text, "With the routed conversation", &report.routed);
    let _ = writeln!(
        text,
        "  Well-calibrated forecasts give 10%, 50% and 90%. Conversations routed later also spend from the window, so spending above the forecast is expected."
    );

    let _ = writeln!(text, "\nBy account and window");
    for window in &report.windows {
        let calibration = &window.calibration;
        let _ = writeln!(
            text,
            "  {}  {}: {} scored, {} ran out; forecast {}, spent {}, spent less than the median forecast {} of the time",
            window.account,
            window.label,
            calibration.forecasts,
            calibration.exhausted,
            percent(calibration.mean_forecast),
            percent(calibration.mean_consumed),
            percent(calibration.below[1]),
        );
    }
    rates(&mut text, report);
    text
}

fn consumption(text: &mut String, name: &str, calibration: &Calibration) {
    if calibration.forecasts == 0 {
        return;
    }
    let [low, median, high] = calibration.below;
    let _ = writeln!(
        text,
        "  {name}: forecast {}, spent {}; spent less than the forecast's 10th, 50th and 90th percentiles {}, {} and {} of the time",
        percent(calibration.mean_forecast),
        percent(calibration.mean_consumed),
        percent(low),
        percent(median),
        percent(high),
    );
}

fn rates(text: &mut String, report: &Report) {
    if report.rates.is_empty() {
        return;
    }
    let _ = writeln!(
        text,
        "\nLearned rates, in shares of the window one working conversation spends per hour"
    );
    for rate in &report.rates {
        let _ = writeln!(
            text,
            "  {}  {}: {} (assumed before measuring: {}), from {:.1} conversation-hours; other use {} per hour",
            rate.account,
            rate.label,
            percent(rate.learned_per_hour),
            percent(rate.prior_per_hour),
            rate.work_hours,
            percent(rate.background_per_hour),
        );
    }
}

#[cfg(test)]
mod tests {
    use cagents::account::{
        capacity::Demand,
        forecasts::{LearnedRate, Outcome, WindowReport},
        routing::ScoredWindow,
    };

    use super::*;

    #[test]
    fn the_report_reads_as_risk_bins_consumption_and_rates() {
        let outcome = |risk: f64, exhausted: bool, percentile: f64| Outcome {
            at: 0,
            account: "claude/system".into(),
            window_key: "five_hour".into(),
            window: ScoredWindow::Session,
            chosen: true,
            forecast: Demand {
                mean: 0.2,
                variance: 0.01,
            },
            remaining: 0.5,
            risk,
            exhausted,
            consumed: 0.25,
            percentile,
        };
        let outcomes = [
            outcome(0.01, false, 0.4),
            outcome(0.03, false, 0.7),
            outcome(0.3, true, 0.95),
        ];
        let calibration = Calibration::new(&outcomes);
        let report = Report {
            decisions: 3,
            since: Some(1_800_000_000_000),
            unresolved: 2,
            overall: calibration.clone(),
            routed: calibration.clone(),
            windows: vec![WindowReport {
                account: "claude/system".into(),
                window_key: "five_hour".into(),
                label: "Current session".into(),
                calibration,
            }],
            rates: vec![LearnedRate {
                account: "claude/system".into(),
                window_key: "five_hour".into(),
                label: "Current session".into(),
                prior_per_hour: 0.25,
                learned_per_hour: 0.18,
                work_hours: 12.0,
                background_per_hour: 0.004,
            }],
        };
        let text = human(&report);
        assert!(text.contains("3 decisions; 3 forecasts scored, 2 not yet resolved"));
        assert!(text.contains("  0%–5%                  2            2.0%        0%"));
        assert!(text.contains("  25%–50%                1             30%      100%"));
        assert!(text.contains("percentiles 0%, 33% and 67% of the time"));
        assert!(text.contains("claude/system  Current session: 3 scored, 1 ran out"));
        assert!(text.contains("Current session: 18% (assumed before measuring: 25%)"));
        assert!(!text.contains("5%–10%"));
    }
}
