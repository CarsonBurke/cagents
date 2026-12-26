use super::CostEstimate;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Tokens {
    pub input: u64,
    pub cached_input: u64,
    pub cache_write_input: u64,
    /// Includes reasoning output; do not add reasoning tokens a second time.
    pub output: u64,
}
impl Tokens {
    fn difference(self, old: Self) -> Option<Self> {
        Some(Self {
            input: self.input.checked_sub(old.input)?,
            cached_input: self.cached_input.checked_sub(old.cached_input)?,
            cache_write_input: self.cache_write_input.checked_sub(old.cache_write_input)?,
            output: self.output.checked_sub(old.output)?,
        })
    }
    fn empty(self) -> bool {
        self.input == 0 && self.output == 0 && self.cached_input == 0 && self.cache_write_input == 0
    }
}

/// Rates in 1/10,000 microdollars per token, keeping fractions until presentation.
pub(super) struct Rates {
    pub(super) input: u64,
    pub(super) cached: u64,
    pub(super) write: u64,
    pub(super) output: u64,
}
pub(super) fn rates(model: &str, tier: Option<&str>, long: bool) -> Option<Rates> {
    // Recognize dated snapshots without treating arbitrary model suffixes as aliases.
    let model = if model.len() > 11 && model.as_bytes()[model.len() - 11] == b'-' {
        let suffix = &model[model.len() - 10..];
        if suffix.bytes().enumerate().all(|(index, byte)| {
            if index == 4 || index == 7 {
                byte == b'-'
            } else {
                byte.is_ascii_digit()
            }
        }) {
            &model[..model.len() - 11]
        } else {
            model
        }
    } else {
        model
    };
    let (input, cached, write, output, long_context) = match model {
        "gpt-6.3-astra" | "gpt-6.2-astra" => (80_000, 4_000, 100_000, 400_000, true),
        "gpt-6-astra" => (100_000, 10_000, 125_000, 500_000, true),
        "gpt-6.2-sol" | "gpt-6.1-sol" => (20_000, 1_000, 25_000, 100_000, true),
        "gpt-6-sol" => (20_000, 2_000, 25_000, 100_000, true),
        "gpt-6.1-terra" => (10_000, 500, 12_500, 50_000, true),
        "gpt-6-luna" => (1_000, 100, 1_250, 5_000, true),
        "gpt-5.6" | "gpt-5.6-sol" => (50_000, 5_000, 62_500, 300_000, true),
        "gpt-5.6-terra" => (20_000, 2_000, 25_000, 120_000, true),
        "gpt-5.6-luna" => (2_000, 200, 2_500, 12_000, true),
        "gpt-5.5" => (50_000, 5_000, 50_000, 300_000, true),
        "gpt-5.4" => (25_000, 2_500, 25_000, 150_000, true),
        "gpt-5.4-mini" => (7_500, 750, 7_500, 45_000, false),
        "gpt-5.4-nano" => (2_000, 200, 2_000, 12_500, false),
        "gpt-5.3-codex" => (17_500, 1_750, 17_500, 140_000, false),
        _ => return None,
    };
    let (numerator, denominator) = match tier {
        None | Some("default" | "standard") => (1, 1),
        // No faster price is published for their long requests.
        Some("fast" | "priority") if long && matches!(model, "gpt-5.4" | "gpt-5.5") => {
            return None;
        }
        Some("fast" | "priority") if model == "gpt-5.5" => (5, 2),
        Some("fast" | "priority") if model != "gpt-5.4-nano" => (2, 1),
        Some("flex")
            if matches!(
                model,
                "gpt-6.3-astra" | "gpt-6.2-astra" | "gpt-6.2-sol" | "gpt-5.3-codex"
            ) =>
        {
            return None;
        }
        Some("flex" | "batch") if model != "gpt-5.3-codex" => (1, 2),
        // GPT-6.2 Astra and Sol have a promotional Ultrafast price with an end
        // date, so a rate that ignores the date would become wrong unnoticed.
        Some("ultrafast") if model == "gpt-6.1-sol" || model == "gpt-6-astra" => (6, 1),
        _ => return None,
    };
    let long = long && long_context;
    Some(Rates {
        input: input * numerator / denominator * if long { 2 } else { 1 },
        cached: cached * numerator / denominator * if long { 2 } else { 1 },
        write: write * numerator / denominator * if long { 2 } else { 1 },
        output: output * numerator / denominator * if long { 3 } else { 2 } / 2,
    })
}
fn cost(tokens: Tokens, rates: Rates) -> Option<u128> {
    let ordinary = tokens
        .input
        .checked_sub(tokens.cached_input)?
        .checked_sub(tokens.cache_write_input)?;
    Some(
        u128::from(ordinary) * u128::from(rates.input)
            + u128::from(tokens.cached_input) * u128::from(rates.cached)
            + u128::from(tokens.cache_write_input) * u128::from(rates.write)
            + u128::from(tokens.output) * u128::from(rates.output),
    )
}

/// Cumulative usage notifications may repeat; charge only their increments at
/// the model/tier that ran that request. Never reprice earlier turns on a toggle.
#[derive(Debug, Default)]
pub struct CostTracker {
    previous: Option<Tokens>,
    units: u128,
    priced: bool,
    partial: bool,
}
impl CostTracker {
    pub fn update(
        &mut self,
        model: Option<&str>,
        tier: Option<&str>,
        total: Tokens,
        last: Tokens,
    ) -> Option<CostEstimate> {
        if let Some(previous) = self.previous
            && total.input == previous.input
            && total.output == previous.output
            && (total.cached_input != previous.cached_input
                || total.cache_write_input != previous.cache_write_input)
        {
            // A provider revised how existing input was classified. Its
            // historical model/tier is not recoverable from cumulative totals;
            // retain the approximate amount and disclose incomplete accounting.
            self.previous = Some(total);
            self.partial = true;
            return self.estimate();
        }
        let delta = match self.previous {
            Some(previous) => match total.difference(previous) {
                Some(delta) if delta.input <= last.input && delta.output <= last.output => delta,
                Some(_) => {
                    // Missing notifications may cover different models or tariffs.
                    // Price only the request the provider actually describes.
                    self.partial = true;
                    last
                }
                None => {
                    // Codex starts its total over from zero when a request
                    // doesn't fit the context window; count on from there.
                    if total.empty() {
                        self.previous = Some(total);
                    }
                    // Late cumulative notifications must not charge an older
                    // request again or move the accounting baseline backwards.
                    return self.estimate();
                }
            },
            None => {
                // Resumed threads include history with unknown historical model/tier.
                self.partial |= total != last;
                last
            }
        };
        self.previous = Some(total);
        if !delta.empty() {
            match model
                .and_then(|model| rates(model, tier, last.input > 272_000))
                .and_then(|rates| cost(delta, rates))
            {
                Some(units) => {
                    self.units = self.units.saturating_add(units);
                    self.priced = true;
                }
                None => self.partial = true,
            }
        }
        self.estimate()
    }

    fn estimate(&self) -> Option<CostEstimate> {
        self.priced.then(|| CostEstimate {
            microusd: u64::try_from(self.units.saturating_add(5_000) / 10_000).unwrap_or(u64::MAX),
            partial: self.partial,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn tokens(input: u64, cached_input: u64, cache_write_input: u64, output: u64) -> Tokens {
        Tokens {
            input,
            cached_input,
            cache_write_input,
            output,
        }
    }
    #[test]
    fn codex_estimate_counts_cache_and_output_once_and_preserves_fractional_rates() {
        let mut tracker = CostTracker::default();
        let total = tokens(1_000_000, 600_000, 100_000, 100_000);
        let estimate = tracker
            .update(Some("gpt-6.1-sol"), None, total, total)
            .unwrap();
        assert_eq!(
            estimate,
            CostEstimate {
                microusd: 3_320_000,
                partial: false
            }
        );
        assert_eq!(
            tracker.update(Some("gpt-6.1-sol"), Some("fast"), total, total),
            Some(estimate)
        );
        let lunar = tokens(1, 0, 1, 0);
        let mut tracker = CostTracker::default();
        for n in 1..=8 {
            tracker.update(Some("gpt-6-luna"), Some("flex"), tokens(n, 0, n, 0), lunar);
        }
        assert_eq!(tracker.units, 5_000);
    }
    /// What a million each of ordinary input, cached input, cache writes and
    /// output cost, in cents, against the published price table.
    #[test]
    fn codex_estimate_uses_the_published_price_of_each_model_and_tier() {
        const MILLION: u64 = 1_000_000;
        let cents = |model, tier, long| {
            let rates = rates(model, tier, long)?;
            Some([rates.input, rates.cached, rates.write, rates.output].map(|rate| rate / 100))
        };
        for (model, tier, long, expected) in [
            ("gpt-6.3-astra", None, false, [800, 40, 1_000, 4_000]),
            ("gpt-6.3-astra", None, true, [1_600, 80, 2_000, 6_000]),
            (
                "gpt-6.3-astra",
                Some("fast"),
                false,
                [1_600, 80, 2_000, 8_000],
            ),
            ("gpt-6.2-astra", None, false, [800, 40, 1_000, 4_000]),
            (
                "gpt-6.2-astra",
                Some("fast"),
                true,
                [3_200, 160, 4_000, 12_000],
            ),
            ("gpt-6.2-sol", None, false, [200, 10, 250, 1_000]),
            ("gpt-6.2-sol", Some("fast"), false, [400, 20, 500, 2_000]),
            ("gpt-6.1-terra", None, false, [100, 5, 125, 500]),
            ("gpt-6.1-terra", None, true, [200, 10, 250, 750]),
            ("gpt-6.1-terra", Some("fast"), false, [200, 10, 250, 1_000]),
            ("gpt-5.6-sol", None, false, [500, 50, 625, 3_000]),
            ("gpt-5.6", None, true, [1_000, 100, 1_250, 4_500]),
            ("gpt-5.4-mini", Some("fast"), false, [150, 15, 150, 900]),
        ] {
            assert_eq!(
                cents(model, tier, long),
                Some(expected),
                "{model} {tier:?} long={long}"
            );
        }
        // Published without a cache-write price, and $12.50, $1.25 and $75 in Fast.
        let fast = rates("gpt-5.5", Some("fast"), false).unwrap();
        assert_eq!(
            [fast.input, fast.cached, fast.output],
            [125_000, 12_500, 750_000]
        );
        for (model, tier) in [
            ("gpt-6.3-astra", "flex"),
            ("gpt-6.2-astra", "flex"),
            ("gpt-6.2-sol", "flex"),
            ("gpt-6.3-astra", "ultrafast"),
            ("gpt-6.2-astra", "ultrafast"),
            ("gpt-6.2-sol", "ultrafast"),
        ] {
            assert!(rates(model, Some(tier), false).is_none(), "{model} {tier}");
        }
        for model in ["gpt-5.4", "gpt-5.5"] {
            assert!(rates(model, None, true).is_some(), "{model}");
            assert!(rates(model, Some("fast"), true).is_none(), "{model}");
        }
        // In 1/10,000 microdollars, which cents are too coarse for.
        for (model, expected) in [
            ("gpt-6-astra", [100_000, 10_000, 125_000, 500_000]),
            ("gpt-6.1-sol", [20_000, 1_000, 25_000, 100_000]),
            ("gpt-6-sol", [20_000, 2_000, 25_000, 100_000]),
            ("gpt-6-luna", [1_000, 100, 1_250, 5_000]),
            ("gpt-5.6-terra", [20_000, 2_000, 25_000, 120_000]),
            ("gpt-5.6-luna", [2_000, 200, 2_500, 12_000]),
        ] {
            for (tier, half) in [(None, 1), (Some("flex"), 2), (Some("batch"), 2)] {
                let rates = rates(model, tier, false).unwrap();
                assert_eq!(
                    [rates.input, rates.cached, rates.write, rates.output],
                    expected.map(|rate| rate / half),
                    "{model} {tier:?}"
                );
            }
        }
        assert_eq!(
            cost(
                Tokens {
                    input: 3 * MILLION,
                    cached_input: MILLION,
                    cache_write_input: MILLION,
                    output: MILLION,
                },
                rates("gpt-6.3-astra", None, false).unwrap(),
            ),
            Some(584_000 * u128::from(MILLION))
        );
    }
    #[test]
    fn codex_estimate_keeps_previous_model_rates_when_fast_mode_changes() {
        let mut tracker = CostTracker::default();
        let first = tokens(1_000, 0, 0, 100);
        assert_eq!(
            tracker
                .update(Some("gpt-6.1-sol"), None, first, first)
                .unwrap()
                .microusd,
            3_000
        );
        let total = tokens(2_000, 0, 0, 200);
        assert_eq!(
            tracker
                .update(Some("gpt-6-astra"), Some("fast"), total, first)
                .unwrap()
                .microusd,
            33_000
        );
    }
    #[test]
    fn codex_estimate_marks_unobserved_or_unknown_usage_partial() {
        let mut tracker = CostTracker::default();
        let last = tokens(1_000, 0, 0, 100);
        assert!(
            tracker
                .update(Some("unpriced-model"), None, last, last)
                .is_none()
        );
        let total = tokens(2_000, 0, 0, 200);
        assert_eq!(
            tracker.update(Some("gpt-6-sol"), None, total, last),
            Some(CostEstimate {
                microusd: 3_000,
                partial: true
            })
        );
        let mut resumed = CostTracker::default();
        assert!(
            resumed
                .update(Some("gpt-6-sol"), None, total, last)
                .unwrap()
                .partial
        );
        assert!(rates("gpt-6-sol-future", None, false).is_none());
        assert!(rates("gpt-6-sol", Some("unknown"), false).is_none());
        assert!(rates("gpt-6-sol-2026-10-01", None, false).is_some());
    }
    #[test]
    fn codex_estimate_marks_cache_only_corrections_partial_without_double_charging() {
        for (initial, corrected) in [
            (tokens(1_000, 0, 0, 100), tokens(1_000, 900, 0, 100)),
            (tokens(1_000, 0, 0, 100), tokens(1_000, 0, 900, 100)),
            (tokens(1_000, 900, 0, 100), tokens(1_000, 0, 0, 100)),
            (tokens(1_000, 0, 900, 100), tokens(1_000, 900, 0, 100)),
        ] {
            let mut tracker = CostTracker::default();
            let before = tracker
                .update(Some("gpt-6.1-sol"), None, initial, initial)
                .unwrap();
            assert!(!before.partial);
            let after = tracker
                .update(Some("gpt-6.1-sol"), None, corrected, corrected)
                .unwrap();
            assert_eq!(after.microusd, before.microusd);
            assert!(after.partial);
            assert_eq!(
                tracker.update(Some("gpt-6.1-sol"), None, corrected, corrected),
                Some(after)
            );
            assert_eq!(tracker.previous, Some(corrected));
            let next = tokens(
                2_000,
                corrected.cached_input,
                corrected.cache_write_input,
                200,
            );
            let estimate = tracker
                .update(Some("gpt-6.1-sol"), None, next, tokens(1_000, 0, 0, 100))
                .unwrap();
            assert_eq!(estimate.microusd, before.microusd + 3_000);
            assert!(estimate.partial);
        }
    }

    #[test]
    fn codex_estimate_ignores_late_cumulative_notifications() {
        let mut tracker = CostTracker::default();
        let first = tokens(1_000, 0, 0, 100);
        let total = tokens(2_000, 0, 0, 200);
        tracker.update(Some("gpt-6-sol"), None, first, first);
        let before = tracker.update(Some("gpt-6-sol"), None, total, first);
        assert_eq!(
            tracker.update(Some("gpt-6-astra"), Some("fast"), first, first),
            before
        );
        assert_eq!(tracker.previous, Some(total));
        let next = tokens(3_000, 0, 0, 300);
        assert_eq!(
            tracker
                .update(Some("gpt-6-sol"), None, next, first)
                .unwrap()
                .microusd,
            9_000
        );
    }

    #[test]
    fn codex_estimate_counts_on_when_the_total_starts_over() {
        let mut tracker = CostTracker::default();
        let first = tokens(2_000, 0, 0, 200);
        let before = tracker
            .update(Some("gpt-6.1-sol"), None, first, first)
            .unwrap();
        let zero = Tokens::default();
        assert_eq!(
            tracker.update(Some("gpt-6.1-sol"), None, zero, zero),
            Some(before)
        );
        let next = tokens(1_000, 0, 0, 100);
        assert_eq!(
            tracker.update(Some("gpt-6.1-sol"), None, next, next),
            Some(CostEstimate {
                microusd: before.microusd + 3_000,
                partial: false
            })
        );
    }

    #[test]
    fn codex_estimate_uses_request_input_for_long_context_not_cumulative_input() {
        let mut tracker = CostTracker::default();
        let last = tokens(300_000, 0, 0, 100);
        assert_eq!(
            tracker
                .update(Some("gpt-6.1-sol"), None, last, last)
                .unwrap()
                .microusd,
            1_201_500
        );
        let next = tokens(600_000, 0, 0, 200);
        let short = tokens(10_000, 0, 0, 100);
        assert_eq!(
            tracker
                .update(Some("gpt-6.1-sol"), None, next, short)
                .unwrap()
                .microusd,
            1_222_500
        );
        assert!(cost(tokens(1, 2, 0, 0), rates("gpt-6-sol", None, false).unwrap()).is_none());
    }
}
