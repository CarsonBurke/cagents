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
    let names = name_accounts(&mut report);
    Ok(CommandOutput {
        command: "account.forecasts",
        human: human(&report, &names),
        data: json!({ "forecasts": report, "names": names }),
    })
}

/// Refers to each account by its ID where the account list still has it,
/// rather than by the home the usage cache files it under, and returns
/// what to call each: its label, else its email, else the ID.
fn name_accounts(report: &mut Report) -> BTreeMap<String, String> {
    let mut names = BTreeMap::new();
    let Some(registry) = Store::installation().and_then(|store| store.try_load().ok()) else {
        return names;
    };
    let homes = Homes::installation();
    let mut ids = BTreeMap::new();
    for account in registry.all_accounts(homes.as_ref()) {
        let Some(key) = account.cache_key() else {
            continue;
        };
        let id = account.id().as_str().to_owned();
        let email = account
            .registry_key()
            .and_then(|key| registry.find(key))
            .and_then(|registered| registered.email.clone());
        let name = registry
            .label(&account)
            .map(str::to_owned)
            .or(email)
            .unwrap_or_else(|| id.clone());
        names.insert(id.clone(), name);
        ids.insert(key, id);
    }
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
    names
}

fn percent(fraction: f64) -> String {
    let percent = fraction * 100.0;
    if percent != 0.0 && percent.abs() < 10.0 {
        format!("{percent:.1}%")
    } else {
        format!("{percent:.0}%")
    }
}

/// What to call `account`: its name, else the key it is filed under.
fn name<'a>(names: &'a BTreeMap<String, String>, account: &'a str) -> &'a str {
    names.get(account).map_or(account, String::as_str)
}

fn human(report: &Report, names: &BTreeMap<String, String>) -> String {
    let mut text = String::new();
    let Some(since) = report.since else {
        let _ = writeln!(
            text,
            "No routing forecasts have been recorded. One is recorded when automatic routing compares several accounts with current usage for a new chat, and the chat starts."
        );
        rates(&mut text, report, names);
        return text;
    };
    let overall = &report.overall;
    let _ = writeln!(
        text,
        "{} forecasts since {}. {} reset periods scored, {} not reset yet, {} without a reading near their reset.",
        report.forecasts,
        timestamp(since),
        overall.periods,
        report.pending,
        report.unscorable,
    );
    if overall.periods == 0 {
        rates(&mut text, report, names);
        return text;
    }
    let _ = writeln!(
        text,
        "Each reset period counts once, however often it was forecast; a period forecast in several ranges of risk counts toward each in part."
    );

    let _ = writeln!(text, "\nRunning out before the reset");
    let _ = writeln!(
        text,
        "  {:<14}{:>11}{:>22}{:>10}",
        "Forecast risk", "Periods", "Expected to run out", "Ran out"
    );
    for bin in overall.bins.iter().filter(|bin| bin.forecasts != 0) {
        let _ = writeln!(
            text,
            "  {:<14}{:>11}{:>22}{:>10}",
            format!("{:.0}%–{:.0}%", bin.from * 100.0, bin.to * 100.0),
            periods(bin.weight),
            percent(bin.expected),
            percent(bin.ran_out),
        );
    }
    if let Some(brier) = overall.brier {
        let _ = writeln!(text, "  Brier score {brier:.3}, where 0 is perfect.");
    }

    let _ = writeln!(text, "\nSpending until the reset, in shares of the window");
    consumption(&mut text, "All forecasts", overall);
    consumption(&mut text, "With the routed chat", &report.routed);
    let _ = writeln!(
        text,
        "  Well-calibrated forecasts give 10%, 50% and 90%. A window that ran out counts as spending what was left. Chats routed later also spend from the window, so spending above the forecast is expected."
    );

    let _ = writeln!(text, "\nBy account and window");
    for window in &report.windows {
        let calibration = &window.calibration;
        let label = if window.label.eq_ignore_ascii_case("session") {
            "5-hour"
        } else {
            window.label.as_str()
        };
        let _ = write!(
            text,
            "  {}, {}: {} periods, {} ran out",
            name(names, &window.account),
            label,
            calibration.periods,
            calibration.exhausted,
        );
        if let (Some(expected), Some(consumed), Some([_, median, _])) = (
            calibration.mean_expected,
            calibration.mean_consumed,
            calibration.below,
        ) {
            let _ = write!(
                text,
                "; expected {}, spent {}, less than the median forecast {} of the time",
                percent(expected),
                percent(consumed),
                percent(median),
            );
        }
        let _ = writeln!(text);
    }
    rates(&mut text, report, names);
    text
}

/// A number of periods, which forecasts of one period in several bins share.
fn periods(weight: f64) -> String {
    if (weight - weight.round()).abs() < 0.05 {
        format!("{weight:.0}")
    } else {
        format!("{weight:.1}")
    }
}

fn consumption(text: &mut String, label: &str, calibration: &Calibration) {
    let (Some(expected), Some(consumed), Some([low, median, high])) = (
        calibration.mean_expected,
        calibration.mean_consumed,
        calibration.below,
    ) else {
        return;
    };
    let _ = writeln!(
        text,
        "  {label}: expected {}, spent {}; less than the forecast's 10th, 50th and 90th percentiles {}, {} and {} of the time",
        percent(expected),
        percent(consumed),
        percent(low),
        percent(median),
        percent(high),
    );
}

fn rates(text: &mut String, report: &Report, names: &BTreeMap<String, String>) {
    if report.rates.is_empty() {
        return;
    }
    let _ = writeln!(
        text,
        "\nLearned rates, in shares of the window one working chat spends per hour"
    );
    for rate in &report.rates {
        let label = if rate.label.eq_ignore_ascii_case("session") {
            "5-hour"
        } else {
            rate.label.as_str()
        };
        let _ = writeln!(
            text,
            "  {}, {}: {} (assumed before measuring: {}), from {:.1} chat-hours; other use {} per hour",
            name(names, &rate.account),
            label,
            percent(rate.learned_per_hour),
            percent(rate.prior_per_hour),
            rate.work_hours,
            percent(rate.background_per_hour),
        );
    }
}

#[cfg(test)]
mod tests {
    use cagents::account::forecasts::{
        Forecast, LearnedRate, Moments, Outcome, Scored, WindowReport,
    };
    use cagents::account::routing::ScoredWindow;

    use super::*;

    #[test]
    fn the_report_reads_as_risk_bins_spending_and_rates() {
        let scored = |risk: f64, percentiles: (f64, f64)| Scored {
            forecast: Forecast {
                at: 0,
                observed_at: 0,
                remaining_ppm: 500_000,
                expected: Moments {
                    mean_ppm: 200_000,
                    sd_ppm: 100_000,
                },
                routed: true,
                autonomous: false,
                stands_for: 1,
            },
            risk,
            consumed: 0.25,
            percentiles,
        };
        let outcome = |exhausted: bool, forecasts: Vec<Scored>| Outcome {
            account: "claude/system".into(),
            window_key: "five_hour".into(),
            window: ScoredWindow::Session,
            reset_ms: 0,
            exhausted,
            forecasts,
        };
        let outcomes = [
            outcome(false, vec![scored(0.01, (0.4, 0.4))]),
            outcome(false, vec![scored(0.03, (0.7, 0.7))]),
            outcome(true, vec![scored(0.3, (0.95, 0.95))]),
        ];
        let calibration = Calibration::new(&outcomes, |_| true);
        let report = Report {
            since: Some(1_800_000_000_000),
            forecasts: 3,
            pending: 2,
            unscorable: 1,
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
        let names = BTreeMap::from([("claude/system".to_owned(), "Work".to_owned())]);
        let text = human(&report, &names);
        assert!(text.contains(
            "3 reset periods scored, 2 not reset yet, 1 without a reading near their reset."
        ));
        assert!(text.contains("  0%–5%                   2                  2.0%        0%"));
        assert!(text.contains("  25%–50%                 1                   30%      100%"));
        assert!(text.contains("percentiles 0%, 33% and 67% of the time"));
        assert!(text.contains("Work, Current session: 3 periods, 1 ran out; expected 20%"));
        assert!(text.contains("Work, Current session: 18% (assumed before measuring: 25%)"));
        assert!(!text.contains("5%–10%"));

        let empty = human(&Report::default(), &BTreeMap::new());
        assert!(empty.starts_with("No routing forecasts have been recorded."));
    }
}
