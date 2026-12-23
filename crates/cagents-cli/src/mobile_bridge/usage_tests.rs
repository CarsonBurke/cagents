use std::path::Path;

use cagents::account::{Identity, UsageSnapshot, UsageWindow, registry::Registry};
use serde_json::json;

use super::*;

const NOW: u64 = 1_700_000_000_000;
const HOUR: u64 = 3_600_000;

fn window(kind: WindowKind, label: &str, used: f32, resets_at: u64) -> UsageWindow {
    UsageWindow {
        key: label.into(),
        kind,
        label: label.into(),
        used,
        resets_at: Some((resets_at / 1_000) as i64),
        span_secs: None,
        binding: false,
    }
}

fn reading(status: UsageStatus, windows: Vec<UsageWindow>) -> Entry {
    Entry {
        identity: None,
        snapshot: UsageSnapshot {
            windows,
            ..UsageSnapshot::state(status, "", NOW - 60_000)
        },
        inventory_observed_at: None,
    }
}

/// The daemon's Accounts: Claude's own login, kept in `home`, and one linked
/// account called Side, each with its reading. Codex isn't installed.
fn computer(home: &Path, registry: &mut Registry, own: &Entry, side: &Entry) -> Accounts {
    let key = uuid::Uuid::new_v4();
    let folder = home.join("side");
    registry
        .link(Provider::Claude, key, folder.clone(), None, None, 1)
        .unwrap();
    let linked = Account::linked(Provider::Claude, key, folder);
    registry.set_label(&linked, Some("Side".into()));
    let own_id = Account::system(Provider::Claude).id().to_string();
    let side_id = linked.id().to_string();
    Accounts::of(&json!({
        "installed": {"Claude": true, "Codex": false},
        "registry": registry,
        "homes": null,
        "system_homes": {"Claude": home, "Codex": home, "Muse": home.join("never")},
        "cache_keys": {
            own_id: "own",
            side_id: "side",
        },
        "entries": {"own": own, "side": side},
    }))
}

#[test]
fn the_accounts_are_those_the_desktop_lists_with_every_limit() {
    let home = tempfile::tempdir().unwrap();
    let mut registry = Registry::default();
    registry.set_default(&Account::system(Provider::Claude));
    let mut own = reading(
        UsageStatus::Limited,
        vec![
            window(WindowKind::Session, "5-hour", 1.0, NOW + 2 * HOUR),
            window(WindowKind::Weekly, "Weekly", 1.0, NOW + 30 * HOUR),
            window(WindowKind::Scoped, "Opus", 0.5, NOW - 30_000),
        ],
    );
    own.identity = Some(Identity {
        email: Some("person@example.com".into()),
        ..Identity::default()
    });
    let side = reading(UsageStatus::NeedsLogin, Vec::new());
    let accounts = computer(home.path(), &mut registry, &own, &side);
    let listed = listed(&accounts, NOW).unwrap();
    // Neither a CLI that isn't here nor one that never ran is an account.
    let [claude] = &listed.providers[..] else {
        panic!("{listed:?}");
    };
    assert_eq!((claude.id.as_str(), claude.automatic), ("claude", false));
    let [own, side] = &claude.accounts[..] else {
        panic!("{claude:?}");
    };
    assert_eq!(own.name, "person@example.com");
    assert!(own.default && !side.default);
    assert_eq!(own.state, api::AccountState::Limited);
    // Back only once both of the limits it used up have reset.
    assert_eq!(own.back_at, Some(NOW + 30 * HOUR));
    assert_eq!(own.observed_at, Some(NOW - 60_000));
    assert!(!own.stale);
    let left: Vec<_> = own
        .windows
        .iter()
        .map(|window| (window.label.as_str(), window.left_percent, window.refilled))
        .collect();
    assert_eq!(
        left,
        [
            ("5-hour", 0, false),
            ("Weekly", 0, false),
            ("Opus", 50, true)
        ]
    );
    assert_eq!(
        (side.name.as_str(), side.state),
        ("Side", api::AccountState::SignedOut)
    );
}

#[test]
fn an_account_never_read_or_not_readable_says_so_and_an_old_reading_is_stale() {
    assert_eq!(
        usage(Provider::Claude, None, NOW).state,
        api::AccountState::Unread
    );
    let mut failed = reading(UsageStatus::Unavailable, Vec::new());
    failed.snapshot.detail = Some("Claude Code didn't answer".into());
    let failed = usage(Provider::Claude, Some(&failed), NOW);
    assert_eq!(failed.state, api::AccountState::Unavailable);
    assert_eq!(failed.detail.as_deref(), Some("Claude Code didn't answer"));

    let fine = reading(
        UsageStatus::Ok,
        vec![window(WindowKind::Weekly, "Weekly", 0.2, NOW + HOUR)],
    );
    let fresh = usage(Provider::Claude, Some(&fine), NOW);
    assert_eq!((fresh.state, fresh.stale), (api::AccountState::Ok, false));
    assert_eq!(fresh.back_at, None);
    let old = usage(
        Provider::Claude,
        Some(&fine),
        NOW + schedule::DISPLAY_STALE_AFTER,
    );
    assert!(old.stale);
}

#[test]
fn a_conversation_can_go_on_only_with_accounts_read_as_having_room() {
    let home = tempfile::tempdir().unwrap();
    let spent = reading(
        UsageStatus::Limited,
        vec![window(WindowKind::Weekly, "Weekly", 1.0, NOW + HOUR)],
    );
    let fine = reading(
        UsageStatus::Ok,
        vec![window(WindowKind::Weekly, "Weekly", 0.2, NOW + HOUR)],
    );
    let accounts = computer(home.path(), &mut Registry::default(), &spent, &fine);
    assert_eq!(
        with_room(&accounts, Provider::Claude, NOW).unwrap(),
        ["Side"]
    );
    // An old reading promises nothing.
    assert!(
        with_room(&accounts, Provider::Claude, NOW + HOUR)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn a_phone_that_cant_start_work_isnt_told_whose_account_a_conversation_waits_for() {
    let wait = LimitWaitView {
        chat: TerminalId::new(),
        state: LimitWaitState::Waiting,
        until_ms: Some(NOW + HOUR),
        back: false,
        own: false,
        account: Some("Work".into()),
    };
    let told = limit_wait(wait.clone(), true, vec!["Side".into()]);
    assert_eq!(told.account.as_deref(), Some("Work"));
    assert_eq!(told.ready, ["Side"]);
    let told = limit_wait(wait, false, Vec::new());
    assert_eq!(told.account, None);
    assert_eq!(told.until, Some(NOW + HOUR));
}

#[test]
fn a_change_whose_answer_was_lost_may_have_been_made() {
    let lost = unconfirmed(ControlError::ConnectionClosed);
    assert_eq!(lost.code, api::ErrorCode::OutcomeUnknown);
    let never_read = unconfirmed(ControlError::NotSent(Box::new(
        ControlError::ConnectionClosed,
    )));
    assert_eq!(never_read.code, api::ErrorCode::Unavailable);
    let unknown = change(api::LimitWaitChange::Unknown).unwrap_err();
    assert_eq!(unknown.code, api::ErrorCode::BadRequest);
}
