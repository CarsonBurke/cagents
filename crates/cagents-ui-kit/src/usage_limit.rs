//! How every view words an account's usage limit that stopped an agent.

use crate::{
    agent::Provider, agent_execution::directory::UsageLimit, chat::unfinished::Fact,
    ui_controls::Calendar,
};

/// What every view says of an agent whose account has no usage left, or
/// `None` once `limit` has reset. Neither at work nor waiting for the person,
/// it goes on when there is usage again.
pub fn out_of_usage(limit: &UsageLimit, provider: Provider, now_ms: u64) -> Option<String> {
    if limit.has_reset(now_ms) {
        return None;
    }
    // The daemon lifts a limit whose reset it can date. One dated only in
    // the provider's words may have passed.
    Some(match (until(limit, now_ms), &limit.reset) {
        (Some(until), _) => until,
        (None, Some(reset)) => said_to_reset(provider, reset),
        (None, None) => OUT.to_owned(),
    })
}

const OUT: &str = "Out of usage";

fn until(limit: &UsageLimit, now_ms: u64) -> Option<String> {
    until_moment(limit.resets_at?, now_ms)
}

/// `None` where `at`, in Unix seconds, has passed.
fn until_moment(at: i64, now_ms: u64) -> Option<String> {
    let at = jiff::Timestamp::from_second(at).ok()?;
    let at = Calendar::at_unix_ms(now_ms).until(at)?;
    Some(format!("{OUT} until {at}"))
}

/// [`out_of_usage`] for a row of the sidebar, whose words stand beside a
/// title: what is longer than those goes in its tooltip.
pub fn limit_fact(limit: &UsageLimit, provider: Provider, now_ms: u64) -> Option<Fact> {
    if limit.has_reset(now_ms) {
        return None;
    }
    let until = until(limit, now_ms);
    let detail = limit
        .reset
        .as_ref()
        .filter(|_| until.is_none())
        .map(|reset| format!("{} said it resets {reset}", provider.label()));
    Some(out_fact(until.unwrap_or_else(|| OUT.to_owned()), detail))
}

/// [`limit_fact`] for a chat that goes on by itself at `until_ms`, or once
/// there is usage again where that isn't known. `back` says that there is, and
/// that it is about to.
pub fn waiting_fact(until_ms: Option<u64>, back: bool, now_ms: u64) -> Fact {
    const BACK: &str = "Usage is due back";
    let resets_at = until_ms.and_then(|until| i64::try_from(until.div_ceil(1_000)).ok());
    let words = match resets_at {
        // To the millisecond, which is when the row is said again.
        _ if back || until_ms.is_some_and(|until| until <= now_ms) => BACK.to_owned(),
        Some(at) => until_moment(at, now_ms).unwrap_or_else(|| BACK.to_owned()),
        None => OUT.to_owned(),
    };
    out_fact(words, None)
}

/// When [`waiting_fact`] next says something else of a wait that ends at
/// `until_ms`, as does [`limit_fact`] of a limit that resets then. `None` once
/// that has passed.
pub fn changes_at(until_ms: u64, now_ms: u64) -> Option<u64> {
    if until_ms <= now_ms {
        return None;
    }
    // Read to the second, as the words are, but over to the millisecond.
    let end = i64::try_from(until_ms.div_ceil(1_000)).ok()?;
    let end = jiff::Timestamp::from_second(end).ok()?;
    let next = Calendar::at_unix_ms(now_ms)
        .until_changes(end)
        .and_then(|next| u64::try_from(next.as_millisecond()).ok());
    Some(next.map_or(until_ms, |next| next.min(until_ms)))
}

fn out_fact(words: String, detail: Option<String>) -> Fact {
    Fact {
        kind: crate::sidebar::OUT_OF_USAGE.to_owned(),
        words,
        unfinished: false,
        at_ms: None,
        restarted_at_ms: None,
        detail,
        pull_request: None,
    }
}

fn said_to_reset(provider: Provider, reset: &str) -> String {
    format!(
        "Ran out of usage. {} said it resets {reset}.",
        provider.label()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_limit_is_told_by_its_date_or_in_the_provider_s_words_until_it_resets() {
        const NOW: u64 = 1_000_000_000;
        let resets_at = i64::try_from(NOW / 1_000).unwrap() + 3_600;
        let says = |resets_at, reset: Option<&str>, now| {
            let limit = UsageLimit {
                summary: "Claude weekly limit reached".into(),
                reset: reset.map(Into::into),
                resets_at,
            };
            out_of_usage(&limit, Provider::Claude, now)
        };
        // A reset the daemon can date is lifted once it passes.
        let dated = says(Some(resets_at), Some("6pm"), NOW).unwrap();
        assert!(dated.starts_with("Out of usage until "), "{dated}");
        assert_eq!(says(Some(resets_at), Some("6pm"), NOW + 3_600_000), None);
        // One it can't date is only what the provider said at the time.
        assert_eq!(
            says(None, Some("6pm"), NOW).as_deref(),
            Some("Ran out of usage. Claude Code said it resets 6pm.")
        );
        assert_eq!(says(None, None, NOW).as_deref(), Some("Out of usage"));
    }

    /// A row that isn't said again at midnight puts the reset a day late.
    #[test]
    fn what_a_row_says_of_a_wait_holds_until_it_is_due_to_change() {
        const NOW: u64 = 1_772_442_000_000;
        const HOUR: u64 = 3_600_000;
        let words = |until, now| waiting_fact(Some(until), false, now).words;
        for hours in [1, 11, 13, 24, 40, 100, 24 * 9] {
            let until = NOW + hours * HOUR + 1;
            let mut now = NOW;
            let mut said = vec![words(until, now)];
            while let Some(next) = changes_at(until, now) {
                assert!(now < next && next <= until, "{hours} hours");
                // Not said again between, whatever the computer's zone.
                assert_eq!(words(until, now), words(until, next - 1), "{hours} hours");
                now = next;
                said.push(words(until, now));
            }
            assert_eq!(now, until, "{hours} hours");
            assert_eq!(said.last().unwrap(), "Usage is due back");
        }
    }
}
