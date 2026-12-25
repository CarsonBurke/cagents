use std::path::Path;

use cagents::account::{Identity, UsageSnapshot, UsageWindow, WindowKind, registry::Registry};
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
/// account called Side, each with its reading. Neither Codex nor
/// Antigravity is installed.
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
        "installed": {"Claude": true, "Codex": false, "Antigravity": false},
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
    // What the phone chooses a default from, and what following it means.
    assert_eq!(listed.revision, Some(registry.revision()));
    assert!(claude.shells);
    let system = Account::system(Provider::Claude).id().to_string();
    assert_eq!(claude.accounts[0].id.as_deref(), Some(system.as_str()));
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
fn a_refused_account_is_out_and_stays_so_until_every_spent_limit_resets() {
    // Refused with some left, as the phone's account picker says too.
    let refused = reading(
        UsageStatus::Limited,
        vec![window(WindowKind::Weekly, "Weekly", 0.9, NOW + HOUR)],
    );
    let refused = usage(Provider::Claude, Some(&refused), NOW);
    assert_eq!(
        (refused.state, refused.back_at),
        (api::AccountState::Limited, None)
    );
    // The session's reset has passed since; the week's is to come.
    let spent = reading(
        UsageStatus::Limited,
        vec![
            window(WindowKind::Session, "5-hour", 1.0, NOW - 30_000),
            window(WindowKind::Weekly, "Weekly", 1.0, NOW + HOUR),
        ],
    );
    let spent = usage(Provider::Claude, Some(&spent), NOW);
    assert_eq!(
        (spent.state, spent.back_at),
        (api::AccountState::Limited, Some(NOW + HOUR))
    );
    // Out of every model's allowance, it is back with the first model whose
    // every limit has reset.
    let pool = |name: &str, period: &str, resets_at| UsageWindow {
        key: format!("agy:{name}:{period}"),
        ..window(
            WindowKind::Scoped,
            &format!("{name} · {period}"),
            1.0,
            resets_at,
        )
    };
    let pools = reading(
        UsageStatus::Limited,
        vec![
            pool("Gemini", "5-hour", NOW + HOUR),
            pool("Gemini", "Weekly", NOW + 72 * HOUR),
            pool("Others", "Weekly", NOW + 48 * HOUR),
        ],
    );
    let pools = usage(Provider::Antigravity, Some(&pools), NOW);
    assert_eq!(
        (pools.state, pools.back_at),
        (api::AccountState::Limited, Some(NOW + 48 * HOUR))
    );
}

#[test]
fn figures_a_running_codex_chat_just_reported_are_not_stale() {
    use cagents::account::{LiveReport, codex};
    let mut entry = reading(UsageStatus::Ok, Vec::new());
    entry.snapshot = codex::parse_rate_limits(
        &json!({"ordinaryUsageAllowed": true, "rateLimits": {
            "primary": {"usedPercent": 60, "windowDurationMins": 300},
        }}),
        NOW,
    );
    let later = NOW + schedule::DISPLAY_STALE_AFTER + 1;
    assert!(usage(Provider::Codex, Some(&entry), later).stale);
    let update = codex::parse_update(&json!({"rateLimits": {
        "primary": {"usedPercent": 65, "windowDurationMins": 300},
    }}))
    .unwrap();
    assert!(LiveReport::CodexLimits(update).apply(&mut entry.snapshot, later, later));
    assert!(!usage(Provider::Codex, Some(&entry), later).stale);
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
    let told = limit_wait(wait.clone(), true);
    assert_eq!(told.account.as_deref(), Some("Work"));
    let told = limit_wait(wait, false);
    assert_eq!(told.account, None);
    assert_eq!(told.until, Some(NOW + HOUR));
}

#[test]
fn every_account_is_out_only_when_each_was_read_so() {
    let home = tempfile::tempdir().unwrap();
    let spent = |resets_at| {
        reading(
            UsageStatus::Limited,
            vec![window(WindowKind::Session, "5-hour", 1.0, resets_at)],
        )
    };
    let with_side = |side: &Entry| {
        let own = spent(NOW + HOUR);
        let mut registry = Registry::default();
        all_out(
            &computer(home.path(), &mut registry, &own, side),
            Provider::Claude,
            NOW,
        )
    };
    assert!(with_side(&spent(NOW + 2 * HOUR)));
    // It may have usage: nobody could say.
    assert!(!with_side(&reading(UsageStatus::Unavailable, Vec::new())));
    assert!(!with_side(&reading(UsageStatus::NeedsLogin, Vec::new())));
    assert!(!with_side(&reading(
        UsageStatus::Ok,
        vec![window(WindowKind::Session, "5-hour", 0.4, NOW + HOUR)],
    )));

    let mut registry = Registry::default();
    let own = spent(NOW + HOUR);
    let mut unread = computer(home.path(), &mut registry, &own, &own);
    unread
        .entries
        .retain(|id, _| *id == Account::system(Provider::Claude).id());
    assert!(!all_out(&unread, Provider::Claude, NOW));
    // There is none to speak of.
    assert!(!all_out(&unread, Provider::Codex, NOW));
}

#[test]
fn a_default_is_chosen_by_the_accounts_own_id_or_left_to_the_computer() {
    let chosen = DefaultChoice::of("claude", Some("claude/system"), None, 7).unwrap();
    assert_eq!(chosen.provider, Provider::Claude);
    assert_eq!(chosen.revision, 7);
    assert_eq!(
        chosen.selection,
        DefaultSelection::Account(Account::system(Provider::Claude).id())
    );
    let automatic = DefaultChoice::of("codex", None, None, 7).unwrap();
    assert_eq!(automatic.selection, DefaultSelection::Automatic);
    for (provider, account) in [("telepathy", None), ("claude", Some("Work"))] {
        let refused = DefaultChoice::of(provider, account, None, 7).err().unwrap();
        assert_eq!(refused.code, api::ErrorCode::BadRequest);
    }
}

/// The CLI's own login keeps its ID and the list its revision.
#[test]
fn a_default_chosen_by_one_login_is_not_set_to_another() {
    let home = tempfile::tempdir().unwrap();
    let mut registry = Registry::default();
    let side = reading(UsageStatus::Ok, Vec::new());
    let signed_in = |email: &str| {
        let mut own = side.clone();
        own.identity = Some(Identity {
            email: Some(email.into()),
            ..Identity::default()
        });
        own
    };
    let mut accounts = computer(
        home.path(),
        &mut registry,
        &signed_in("ada@example.com"),
        &side,
    );
    let shown = listed(&accounts, NOW).unwrap();
    let own = shown.providers[0].accounts[0].clone();
    let login = own.login.unwrap();
    assert!(!login.contains("ada"));
    let revision = shown.revision.unwrap();
    let choose = |account: Option<&str>, login: Option<&str>, revision| {
        DefaultChoice::of("claude", account, login.map(str::to_owned), revision).unwrap()
    };
    let id = own.id.as_deref();
    let chosen = choose(id, Some(login.as_str()), revision);
    assert!(chosen.check(Some(&accounts)).is_ok());

    accounts.entries.insert(
        Account::system(Provider::Claude).id(),
        signed_in("grace@example.com"),
    );

    let refused = chosen.check(Some(&accounts)).unwrap_err();
    assert_eq!(refused.code, api::ErrorCode::BadRequest);
    assert_eq!(refused.message, CHANGED);
    // An older phone doesn't say whom it showed, and is held to the list.
    let unsaid = choose(id, None, revision);
    assert!(unsaid.check(Some(&accounts)).is_ok());
    assert!(unsaid.check(None).is_ok(), "the daemon checks it");
    let earlier = choose(id, None, revision + 1);
    assert_eq!(earlier.check(Some(&accounts)).unwrap_err().message, CHANGED);
    // Leaving it to the computer names nobody.
    let automatic = choose(None, None, revision);
    assert!(automatic.check(Some(&accounts)).is_ok());
    let unread = chosen.check(None).unwrap_err();
    assert_eq!(unread.code, api::ErrorCode::Unavailable);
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
