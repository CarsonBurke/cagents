use std::path::PathBuf;

use cagents::{
    account::{Identity, SignInName, UsageSnapshot, UsageWindow, WindowKind},
    agent::Provider,
};

use super::*;

const NOW: u64 = 1_700_000_000_000;

/// Claude's own login and two linked homes.
fn accounts(registry: &mut Registry) -> Vec<Account> {
    std::iter::once(Account::system(Provider::Claude))
        .chain(["/work/.claude", "/side/home"].map(|path| {
            let key = uuid::Uuid::new_v4();
            registry
                .link(Provider::Claude, key, path.into(), None, None, 1)
                .unwrap();
            Account::linked(Provider::Claude, key, PathBuf::from(path))
        }))
        .collect()
}

fn signed_in(address: &str, disputed_by: Option<&str>) -> Entry {
    Entry {
        identity: Some(Identity {
            email: Some(address.into()),
            disputed_by: disputed_by.map(str::to_owned),
            ..Identity::default()
        }),
        snapshot: UsageSnapshot::state(UsageStatus::Ok, "", NOW),
        inventory_observed_at: None,
    }
}

fn window(kind: WindowKind, label: &str, used: f32, resets_in: i64) -> UsageWindow {
    UsageWindow {
        key: label.into(),
        kind,
        label: label.into(),
        used,
        resets_at: Some((NOW / 1_000) as i64 + resets_in),
        span_secs: None,
        binding: false,
    }
}

/// A used-up allowance of one of Antigravity's pools of models.
fn pool(name: &str, period: &str, resets_in: i64) -> UsageWindow {
    UsageWindow {
        key: format!("agy:{name}:{period}"),
        ..window(
            WindowKind::Scoped,
            &format!("{name} · {period}"),
            1.0,
            resets_in,
        )
    }
}

#[test]
fn accounts_are_called_what_the_desktop_calls_them() {
    let mut registry = Registry::default();
    let accounts = accounts(&mut registry);
    let mut entries = BTreeMap::new();
    let names = |registry: &Registry, entries: &BTreeMap<AccountId, Entry>| {
        AccountView {
            registry,
            entries,
            now: NOW,
        }
        .names(&accounts)
    };
    assert_eq!(
        names(&registry, &entries),
        [
            "Claude Code's own login",
            "Claude Code · .claude",
            "Claude Code · side"
        ]
    );
    // One address at two homes says which folder the linked one is in.
    entries.insert(accounts[0].id(), signed_in("a@example.com", None));
    entries.insert(accounts[1].id(), signed_in("a@example.com", None));
    entries.insert(
        accounts[2].id(),
        signed_in("b@example.com", Some("c@example.com")),
    );
    assert_eq!(
        names(&registry, &entries),
        [
            "a@example.com",
            ".claude · a@example.com",
            "b@example.com or c@example.com"
        ]
    );
    registry.set_label(&accounts[1], Some("Work".into()));
    assert_eq!(
        names(&registry, &entries),
        ["a@example.com", "Work", "b@example.com or c@example.com"]
    );
    // Two that would read alike are told apart by number.
    registry.set_label(&accounts[2], Some("Work".into()));
    assert_eq!(
        names(&registry, &entries),
        ["a@example.com", "Work 1", "Work 2"]
    );
}

/// Antigravity's account check reports no address, and its CLI names one.
#[test]
fn antigravity_accounts_are_called_by_their_sign_ins_address() {
    let mut registry = Registry::default();
    let accounts: Vec<_> = std::iter::once(Account::system(Provider::Antigravity))
        .chain((1..=2).map(|key| {
            let key = uuid::Uuid::from_u128(key);
            let account = cagents::account::registry::Registered {
                key,
                provider: Provider::Antigravity,
                linked_home: None,
                label: None,
                email: None,
                organization: None,
                added_at: 1,
            };
            registry.register(account, &[]).unwrap();
            let home = PathBuf::from(format!("/homes/{key}"));
            Account::managed(Provider::Antigravity, key, home)
        }))
        .collect();
    let named = |address: &str, status| {
        let mut entry = signed_in(address, None);
        let identity = entry.identity.as_mut().unwrap();
        identity.sign_in_name = identity.email.take().map(SignInName::Address);
        entry.snapshot.status = status;
        entry
    };
    let entries = BTreeMap::from([
        (accounts[0].id(), named("own@example.test", UsageStatus::Ok)),
        // Signed out, it is still the account it was.
        (
            accounts[1].id(),
            named("work@example.test", UsageStatus::NeedsLogin),
        ),
    ]);
    let names = |registry: &Registry, entries: &BTreeMap<AccountId, Entry>| {
        AccountView {
            registry,
            entries,
            now: NOW,
        }
        .names(&accounts)
    };
    assert_eq!(
        names(&registry, &entries),
        [
            "own@example.test",
            "work@example.test",
            "Antigravity account"
        ]
    );
    let shared = accounts
        .iter()
        .map(|account| (account.id(), named("me@example.test", UsageStatus::Ok)))
        .collect();
    assert_eq!(
        names(&registry, &shared),
        [
            "Own login · me@example.test",
            "Account 1 · me@example.test",
            "Account 2 · me@example.test"
        ]
    );
    registry.set_label(&accounts[2], Some("Work".into()));
    assert_eq!(
        names(&registry, &shared),
        ["Own login · me@example.test", "me@example.test", "Work"]
    );
}

#[test]
fn an_opencode_account_is_called_by_what_it_signs_in_to() {
    let registry = Registry::default();
    let account = Account::system(Provider::OpenCode);
    let mut entry = signed_in("", None);
    *entry.identity.as_mut().unwrap() = Identity {
        sign_in_name: Some(SignInName::Services(
            ["openai", "anthropic", "xai"].map(str::to_owned).into(),
        )),
        ..Identity::default()
    };
    let view = AccountView {
        registry: &registry,
        entries: &BTreeMap::from([(account.id(), entry)]),
        now: NOW,
    };
    assert_eq!(view.names(&[account]), ["OpenCode (Anthropic, OpenAI +1)"]);
}

#[test]
fn an_account_says_what_it_has_left_as_the_desktops_summaries_do() {
    let registry = Registry::default();
    let account = Account::system(Provider::Claude);
    let standing = |change: &dyn Fn(&mut UsageSnapshot)| {
        let mut entry = signed_in("a@example.com", None);
        change(&mut entry.snapshot);
        AccountView {
            registry: &registry,
            entries: &BTreeMap::from([(account.id(), entry)]),
            now: NOW + 60_000,
        }
        .standing(&account)
    };
    // The account-wide week leads over a tighter session, a special allowance,
    // or a refilled window.
    let read = standing(&|usage| {
        usage.windows = vec![
            window(WindowKind::Scoped, "Opus", 0.95, 3_600),
            window(WindowKind::Session, "5-hour", 0.94, 3_600),
            window(WindowKind::Weekly, "Weekly", 0.424, 7_200),
        ];
    });
    assert_eq!(
        read,
        Standing {
            allowance: Some(api::Allowance {
                label: "Weekly".into(),
                left_percent: 57,
                resets_at: Some(NOW + 7_200_000),
            }),
            ..Standing::default()
        }
    );
    // For Antigravity, the main Gemini week leads while not limited even when
    // the third-party pool is exhausted.
    let agy_standing = standing(&|usage| {
        usage.status = UsageStatus::Warning;
        usage.windows = vec![
            UsageWindow {
                key: "agy:Gemini Models:gemini-5h".into(),
                ..window(WindowKind::Scoped, "Gemini Models · 5-hour", 0.94, 3_300)
            },
            UsageWindow {
                key: "agy:Gemini Models:gemini-weekly".into(),
                ..window(WindowKind::Scoped, "Gemini Models · Weekly", 0.69, 500_000)
            },
            UsageWindow {
                key: "agy:Claude and GPT models:3p-weekly".into(),
                ..window(
                    WindowKind::Scoped,
                    "Claude and GPT models · Weekly",
                    1.0,
                    500_000,
                )
            },
        ];
    });
    assert_eq!(
        agy_standing,
        Standing {
            allowance: Some(api::Allowance {
                label: "Gemini Models · Weekly".into(),
                left_percent: 31,
                resets_at: Some(NOW + 500_000_000),
            }),
            ..Standing::default()
        }
    );
    // The provider's word that it has run out stands over the figures.
    let read = standing(&|usage| {
        usage.windows = vec![window(WindowKind::Weekly, "Weekly", 0.4, 7_200)];
        usage.ordinary_usage_allowed = Some(false);
    });
    assert_eq!(
        read,
        Standing {
            limited: true,
            ..Standing::default()
        }
    );
    let read = standing(&|usage| {
        usage.status = UsageStatus::Limited;
        usage.windows = vec![window(WindowKind::Weekly, "Weekly", 1.2, 7_200)];
    });
    assert!(read.limited);
    assert_eq!(read.allowance.unwrap().left_percent, 0);
    // Out of two limits, it waits for the one that resets last, also where
    // the provider refuses it outright.
    for allowed in [None, Some(false)] {
        let read = standing(&|usage| {
            usage.status = UsageStatus::Limited;
            usage.ordinary_usage_allowed = allowed;
            usage.windows = vec![
                window(WindowKind::Session, "5-hour", 1.0, 7_200),
                window(WindowKind::Weekly, "Weekly", 1.0, 259_200),
            ];
        });
        assert_eq!(
            read,
            Standing {
                limited: true,
                allowance: Some(api::Allowance {
                    label: "Weekly".into(),
                    left_percent: 0,
                    resets_at: Some(NOW + 259_200_000),
                }),
                ..Standing::default()
            }
        );
    }
    // Out of every model's allowance, it is back with the first model.
    let read = standing(&|usage| {
        usage.status = UsageStatus::Limited;
        usage.windows = vec![
            pool("Gemini", "5-hour", 7_200),
            pool("Gemini", "Weekly", 259_200),
            pool("Others", "Weekly", 172_800),
        ];
    });
    assert!(read.limited);
    let allowance = read.allowance.unwrap();
    assert_eq!(
        (allowance.label.as_str(), allowance.resets_at),
        ("Others · Weekly", Some(NOW + 172_800_000))
    );
    // As does a refusal that came without figures of its own.
    let read = standing(&|usage| {
        usage.status = UsageStatus::Limited;
        usage.windows = vec![window(WindowKind::Weekly, "Weekly", 0.9, 7_200)];
    });
    assert_eq!(
        read,
        Standing {
            limited: true,
            ..Standing::default()
        }
    );
    let read = standing(&|usage| usage.status = UsageStatus::NeedsLogin);
    assert_eq!(
        read,
        Standing {
            signed_out: true,
            ..Standing::default()
        }
    );

    // Accounts without an allowance say why rather than leaving their line blank.
    let unread = AccountView {
        registry: &registry,
        entries: &BTreeMap::new(),
        now: NOW,
    }
    .standing(&account);
    assert_eq!(
        unread,
        Standing {
            usage_state: Some(api::UsageState::Unread),
            ..Standing::default()
        }
    );

    let unavailable = standing(&|usage| usage.status = UsageStatus::Unavailable);
    assert_eq!(
        unavailable,
        Standing {
            usage_state: Some(api::UsageState::Unavailable),
            ..Standing::default()
        }
    );

    let unreported_provider = Account::system(Provider::OpenCode);
    assert_eq!(
        AccountView {
            registry: &registry,
            entries: &BTreeMap::new(),
            now: NOW,
        }
        .standing(&unreported_provider),
        Standing {
            usage_state: Some(api::UsageState::Unreported),
            ..Standing::default()
        }
    );
    let opencode_ok =
        BTreeMap::from([(unreported_provider.id(), signed_in("a@example.com", None))]);
    assert_eq!(
        AccountView {
            registry: &registry,
            entries: &opencode_ok,
            now: NOW,
        }
        .standing(&unreported_provider),
        Standing {
            usage_state: Some(api::UsageState::Unreported),
            ..Standing::default()
        }
    );

    // Antigravity expects limits on every signed-in account, so an empty reading is unavailable.
    let agy = Account::system(Provider::Antigravity);
    let agy_empty = BTreeMap::from([(agy.id(), signed_in("a@example.com", None))]);
    assert_eq!(
        AccountView {
            registry: &registry,
            entries: &agy_empty,
            now: NOW,
        }
        .standing(&agy),
        Standing {
            usage_state: Some(api::UsageState::Unavailable),
            ..Standing::default()
        }
    );
}
