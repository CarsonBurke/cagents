//! The keys settings and readings name Claude's usage windows by.

/// The probe's key for the Fable weekly window, which a live event's
/// `seven_day_overage_included` updates.
pub const FABLE: &str = "weekly_scoped:Fable";

/// The key builds before this one gave the live Fable window, under the label
/// "Weekly incl. extra usage". A cached reading may still hold it.
pub const RETIRED_FABLE: &str = "weekly_overage";

fn is_fable_scope(scope: &str) -> bool {
    scope
        .split_whitespace()
        .next()
        .is_some_and(|family| family.eq_ignore_ascii_case("fable"))
}

/// The key a saved choice of window names it by, which outlasts Claude's
/// renames of it: the Fable window under its retired live key, or scoped to
/// a version of the name such as `Fable 5.1`, is `weekly_scoped:Fable`, the
/// key a live report gives it. Every other key is its own.
pub fn stable_window_key(key: &str) -> &str {
    let fable = key == RETIRED_FABLE
        || key
            .strip_prefix("weekly_scoped:")
            .is_some_and(is_fable_scope);
    if fable { FABLE } else { key }
}
