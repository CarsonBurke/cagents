use cagents::{
    account::{
        Identity, UsageSnapshot, UsageStatus, UsageWindow, WindowKind, observations::Entry,
        registry::Registry,
    },
    agent::Provider,
};
use std::collections::BTreeMap;

use super::*;

const NOW: u64 = 1_700_000_000_000;

fn window(label: &str, used: f32, resets_in: i64) -> UsageWindow {
    UsageWindow {
        key: label.into(),
        kind: WindowKind::Weekly,
        label: label.into(),
        used,
        resets_at: Some((NOW / 1_000) as i64 + resets_in),
        span_secs: None,
        binding: false,
    }
}

/// What the phone is told of an account last read as `snapshot`.
fn told(snapshot: UsageSnapshot) -> api::AccountUsage {
    let account = Account::system(Provider::Claude);
    let entry = Entry {
        identity: Some(Identity {
            email: Some("a@example.com".into()),
            ..Identity::default()
        }),
        snapshot,
        inventory_observed_at: None,
    };
    let view = AccountView {
        registry: &Registry::default(),
        entries: &BTreeMap::from([(account.id(), entry)]),
        now: NOW + 60_000,
    };
    usage(&view, &account, "Work".into())
}

#[test]
fn an_account_says_what_is_left_of_each_limit() {
    let mut snapshot = UsageSnapshot::state(UsageStatus::Ok, "", NOW);
    snapshot.windows = vec![window("5-hour", 0.9, 30), window("Weekly", 0.424, 7_200)];
    let account = told(snapshot);
    assert!(!account.limited && !account.signed_out);
    assert_eq!(account.read_at, Some(NOW));
    assert_eq!(account.detail, None);
    assert_eq!(
        account.limits,
        [
            // It has reset since, so its old figure says nothing.
            api::UsageLimit {
                label: "5-hour".into(),
                left_percent: None,
                resets_at: Some(NOW + 30_000),
            },
            api::UsageLimit {
                label: "Weekly".into(),
                left_percent: Some(57),
                resets_at: Some(NOW + 7_200_000),
            },
        ]
    );
}

#[test]
fn an_account_without_figures_says_why() {
    let account = told(UsageSnapshot::state(
        UsageStatus::Unavailable,
        "Limits are not reported for this plan",
        NOW,
    ));
    assert_eq!(account.limits, []);
    assert_eq!(
        account.detail.as_deref(),
        Some("Limits are not reported for this plan")
    );
    // Signing in is what helps, not the figures from before.
    let mut snapshot = UsageSnapshot::state(UsageStatus::NeedsLogin, "Not signed in", NOW);
    snapshot.windows = vec![window("Weekly", 0.4, 7_200)];
    let account = told(snapshot);
    assert!(account.signed_out);
    assert_eq!((account.limits, account.read_at), (Vec::new(), None));
}
