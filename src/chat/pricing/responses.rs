//! What one response, or many alike, would cost at the providers' API prices.
//!
//! The usage records keep counts, never amounts, so a corrected or added
//! price applies to everything recorded before it. Sources and the date the
//! prices were checked are in docs/codex-cost-estimates.md.
use super::tracker::{Rates, rates};
use serde::{Deserialize, Serialize};

/// The service tier a response was served at. Stored by number.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum Speed {
    #[default]
    Standard = 0,
    Fast = 1,
    Flex = 2,
    Ultrafast = 3,
    /// A tier this version doesn't know, which has no price here.
    Other = 4,
}

impl Speed {
    /// The tier a provider named, or the standard one where it named none.
    pub fn named(tier: Option<&str>) -> Self {
        match tier {
            None | Some("" | "auto" | "default" | "standard") => Self::Standard,
            Some("fast" | "priority") => Self::Fast,
            Some("flex" | "batch") => Self::Flex,
            Some("ultrafast") => Self::Ultrafast,
            Some(_) => Self::Other,
        }
    }

    pub fn stored(self) -> u8 {
        self as u8
    }

    pub fn from_stored(value: u8) -> Self {
        match value {
            0 => Self::Standard,
            1 => Self::Fast,
            2 => Self::Flex,
            3 => Self::Ultrafast,
            _ => Self::Other,
        }
    }

    fn tier(self) -> Option<&'static str> {
        match self {
            Self::Standard => None,
            Self::Fast => Some("fast"),
            Self::Flex => Some("flex"),
            Self::Ultrafast => Some("ultrafast"),
            Self::Other => Some("other"),
        }
    }
}

/// How much input a request carried, as far as any price depends on it.
/// Stored by number.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u8)]
pub enum Context {
    /// Up to 100,000 tokens.
    #[default]
    Short = 0,
    /// Up to 272,000 tokens.
    Medium = 1,
    Long = 2,
}

impl Context {
    pub fn of(input: u64) -> Self {
        match input {
            0..=100_000 => Self::Short,
            100_001..=272_000 => Self::Medium,
            _ => Self::Long,
        }
    }

    pub fn stored(self) -> u8 {
        self as u8
    }

    pub fn from_stored(value: u8) -> Self {
        match value {
            0 => Self::Short,
            1 => Self::Medium,
            _ => Self::Long,
        }
    }
}

/// The tokens of a response, each counted once.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Response {
    /// Input neither read from the cache nor written to it.
    pub input: u64,
    pub cached: u64,
    pub written: u64,
    /// Written to the cache for longer than the default time.
    pub written_long: u64,
    /// Includes reasoning.
    pub output: u64,
}

impl Response {
    /// Everything the request carried.
    pub fn prompt(&self) -> u64 {
        [self.cached, self.written, self.written_long]
            .into_iter()
            .fold(self.input, u64::saturating_add)
    }

    pub fn total(&self) -> u64 {
        self.prompt().saturating_add(self.output)
    }

    pub fn is_empty(&self) -> bool {
        self.total() == 0
    }

    /// What these tokens cost at API prices, in 1/10,000 microdollars, or
    /// `None` for a model or tier without a known price.
    pub fn price(&self, model: &str, speed: Speed, context: Context) -> Option<u128> {
        let (rates, written_long) = match claude(model, speed, context) {
            Some(rates) => rates,
            None => {
                let rates = rates(model, speed.tier(), context == Context::Long)?;
                // The longer cache writes cost twice the default ones.
                let long = rates.write * 2;
                (rates, long)
            }
        };
        let of = |tokens: u64, rate: u64| u128::from(tokens) * u128::from(rate);
        Some(
            of(self.input, rates.input)
                + of(self.cached, rates.cached)
                + of(self.written, rates.write)
                + of(self.written_long, written_long)
                + of(self.output, rates.output),
        )
    }
}

/// Claude's rates, with the one for cache writes kept an hour. Writing costs
/// 1.25 times the input for five minutes, and twice it for an hour.
fn claude(model: &str, speed: Speed, context: Context) -> Option<(Rates, u64)> {
    let model = model.strip_prefix("claude-")?;
    // Claude Code marks the million-token window with a suffix.
    let model = model.strip_suffix("[1m]").unwrap_or(model);
    // A dated snapshot costs what its model does.
    let model = match model.rsplit_once('-') {
        Some((name, date)) if date.len() == 8 && date.bytes().all(|b| b.is_ascii_digit()) => name,
        _ => model,
    };
    let (input, cached, output) = match model {
        "fable-5-2" | "mythos-5-2" => (80_000, 2_000, 400_000),
        "fable-5-1" | "mythos-5-1" => (100_000, 2_500, 500_000),
        "fable-5" | "mythos-5" => (100_000, 10_000, 500_000),
        "opus-5-6" | "opus-5-5" => (40_000, 2_000, 200_000),
        "opus-5" | "opus-4-8" | "opus-4-7" | "opus-4-6" | "opus-4-5" => (50_000, 5_000, 250_000),
        "opus-4-1" | "opus-4" | "opus-4-0" => (150_000, 15_000, 750_000),
        "sonnet-5-6" | "sonnet-5-5" => (20_000, 1_000, 100_000),
        "sonnet-5" => (20_000, 2_000, 100_000),
        "sonnet-4-6" | "sonnet-4-5" | "sonnet-4" | "sonnet-4-0" => (30_000, 3_000, 150_000),
        "haiku-5-5" if context == Context::Short => (1_000, 100, 5_000),
        "haiku-5-5" => (5_000, 500, 25_000),
        "haiku-4-5" => (10_000, 1_000, 50_000),
        _ => return None,
    };
    let times = match speed {
        Speed::Standard => 1,
        Speed::Fast
            if matches!(
                model,
                "fable-5-2" | "mythos-5-2" | "opus-5-6" | "opus-5-5" | "opus-5"
            ) =>
        {
            2
        }
        _ => return None,
    };
    Some((
        Rates {
            input: input * times,
            cached: cached * times,
            write: input * times * 5 / 4,
            output: output * times,
        },
        input * times * 2,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MILLION: u64 = 1_000_000;

    /// Dollars, in cents, for a million tokens of each kind on their own.
    fn cents(model: &str, speed: Speed, context: Context) -> Option<[u128; 5]> {
        let of = |response: Response| {
            response
                .price(model, speed, context)
                .map(|units| units / 100_000_000)
        };
        let none = Response::default();
        Some([
            of(Response {
                input: MILLION,
                ..none
            })?,
            of(Response {
                cached: MILLION,
                ..none
            })?,
            of(Response {
                written: MILLION,
                ..none
            })?,
            of(Response {
                written_long: MILLION,
                ..none
            })?,
            of(Response {
                output: MILLION,
                ..none
            })?,
        ])
    }

    #[test]
    fn each_model_is_priced_as_published() {
        use Context::{Long, Medium, Short};
        use Speed::{Fast, Standard};
        for (model, speed, context, expected) in [
            (
                "claude-fable-5-2",
                Standard,
                Long,
                [800, 20, 1_000, 1_600, 4_000],
            ),
            (
                "claude-fable-5-1",
                Standard,
                Short,
                [1_000, 25, 1_250, 2_000, 5_000],
            ),
            (
                "claude-fable-5",
                Standard,
                Short,
                [1_000, 100, 1_250, 2_000, 5_000],
            ),
            (
                "claude-opus-5-6",
                Standard,
                Long,
                [400, 20, 500, 800, 2_000],
            ),
            (
                "claude-opus-5-5",
                Fast,
                Short,
                [800, 40, 1_000, 1_600, 4_000],
            ),
            (
                "claude-opus-4-8[1m]",
                Standard,
                Long,
                [500, 50, 625, 1_000, 2_500],
            ),
            (
                "claude-opus-4-1",
                Standard,
                Short,
                [1_500, 150, 1_875, 3_000, 7_500],
            ),
            (
                "claude-sonnet-5-6",
                Standard,
                Short,
                [200, 10, 250, 400, 1_000],
            ),
            (
                "claude-sonnet-4-6",
                Standard,
                Short,
                [300, 30, 375, 600, 1_500],
            ),
            (
                "claude-haiku-4-5-20251001",
                Standard,
                Short,
                [100, 10, 125, 200, 500],
            ),
            ("claude-haiku-5-5", Standard, Short, [10, 1, 12, 20, 50]),
            ("claude-haiku-5-5", Standard, Medium, [50, 5, 62, 100, 250]),
            (
                "gpt-6.3-astra",
                Standard,
                Medium,
                [800, 40, 1_000, 2_000, 4_000],
            ),
            (
                "gpt-6.3-astra",
                Standard,
                Long,
                [1_600, 80, 2_000, 4_000, 6_000],
            ),
            ("gpt-6.1-terra", Fast, Short, [200, 10, 250, 500, 1_000]),
        ] {
            assert_eq!(
                cents(model, speed, context),
                Some(expected),
                "{model} {speed:?} {context:?}"
            );
        }
    }

    #[test]
    fn an_unknown_model_or_tier_has_no_price() {
        for (model, speed) in [
            ("claude-opus-9", Speed::Standard),
            ("claude-sonnet-5-6", Speed::Fast),
            ("claude-opus-4-8", Speed::Fast),
            ("claude-opus-5-6", Speed::Other),
            ("gpt-6.3-astra", Speed::Other),
            ("gemini-3-pro", Speed::Standard),
            ("", Speed::Standard),
        ] {
            let response = Response {
                output: 1,
                ..Response::default()
            };
            assert_eq!(
                response.price(model, speed, Context::Short),
                None,
                "{model}"
            );
        }
    }

    #[test]
    fn stored_numbers_read_back() {
        for speed in [
            Speed::Standard,
            Speed::Fast,
            Speed::Flex,
            Speed::Ultrafast,
            Speed::Other,
        ] {
            assert_eq!(Speed::from_stored(speed.stored()), speed);
        }
        for (input, context) in [
            (100_000, Context::Short),
            (100_001, Context::Medium),
            (272_000, Context::Medium),
            (272_001, Context::Long),
        ] {
            assert_eq!(Context::of(input), context);
            assert_eq!(Context::from_stored(context.stored()), context);
        }
    }
}
