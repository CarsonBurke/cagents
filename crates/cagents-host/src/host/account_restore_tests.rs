//! Regression for #2118: a lost account registry leaves its managed homes,
//! with their histories on disk. Maintenance never launches a provider in
//! those homes. A caller can restore a specific home under its original key.

use super::account_lifecycle;
use crate::account::remote::{Operation, RestoredHome, execute_reserved};
use crate::account::{
    Account,
    home::Homes,
    registry::{Registered, Store},
};
use crate::agent::Provider;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

const CHILD: &str = "CAGENTS_ACCOUNT_RESTORE_TEST";

/// A stand-in for Claude Code. A home is signed in when it holds a `login`
/// file naming its email; the stand-in answers `auth status` and the usage
/// session from it, as the real CLI would from its own login.
fn install_claude(program: &Path) {
    std::fs::write(
        program,
        r#"#!/bin/sh
home="${CLAUDE_CONFIG_DIR:-$HOME/.claude}"
: > "$home/provider-started"
if [ ! -f "$home/login" ]; then
  if [ "$1" = auth ]; then echo '{"loggedIn": false}'; fi
  exit 1
fi
if [ "$1" = auth ]; then
  printf '{"loggedIn": true, "email": "%s", "subscriptionType": "max"}\n' "$(cat "$home/login")"
  exit 0
fi
read init
echo '{"type":"control_response","response":{"subtype":"success","request_id":"cagents-usage-initialize","response":{"models":[]}}}'
read usage
echo '{"type":"control_response","response":{"subtype":"success","request_id":"cagents-usage","response":{"subscription_type":"max","rate_limits":{"limits":[{"kind":"session","group":"session","percent":25,"resets_at":null,"is_active":true}]}}}}'
cat >/dev/null
"#,
    )
    .unwrap();
    std::fs::set_permissions(program, std::fs::Permissions::from_mode(0o700)).unwrap();
}

fn sign_in(home: &Path, email: &str) {
    std::fs::create_dir_all(home).unwrap();
    std::fs::write(home.join("login"), email).unwrap();
}

#[test]
fn unregistered_homes_are_only_probed_on_request() {
    if std::env::var_os(CHILD).is_none() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        sign_in(&root.join("home/.claude"), "system@example.com");
        std::fs::create_dir_all(root.join("bin")).unwrap();
        install_claude(&root.join("bin/claude"));
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "host::account_restore_tests::unregistered_homes_are_only_probed_on_request",
                "--nocapture",
            ])
            .env_clear()
            .env(CHILD, root)
            .env("HOME", root.join("home"))
            .env("SHELL", "/bin/sh")
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env("XDG_STATE_HOME", root.join("state"))
            .env("XDG_RUNTIME_DIR", root)
            .env("TMPDIR", root)
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", root.join("bin").display()),
            )
            .status()
            .unwrap();
        assert!(status.success(), "account restore fixture failed");
        return;
    }
    let homes = Homes::installation().unwrap();
    let store = Store::installation().unwrap();
    let (plan, plan_home) = homes.create(Provider::Claude, None).unwrap();
    sign_in(&plan_home, "plan2@example.com");
    std::fs::write(plan_home.join("history.jsonl"), "saved conversation").unwrap();
    let (copy, copy_home) = homes.create(Provider::Claude, None).unwrap();
    sign_in(&copy_home, "plan2@example.com");
    let (system_copy, system_copy_home) = homes.create(Provider::Claude, None).unwrap();
    sign_in(&system_copy_home, "system@example.com");
    // An external sign-in can allocate a new UUID directory before it is
    // ready for cagents to register it.
    let unfinished = uuid::Uuid::new_v4();
    let unfinished_home = homes.path(Provider::Claude, unfinished);
    std::fs::create_dir(&unfinished_home).unwrap();
    // A sign-in given up as a duplicate of a listed account keeps its home
    // and its login, but was never an account the list lost.
    let (released, released_home) = homes.create(Provider::Claude, None).unwrap();
    sign_in(&released_home, "plan2@example.com");
    store
        .update(|registry| {
            registry.begin(Provider::Claude, released, 0);
            registry.release(released, &homes);
        })
        .unwrap();
    // One given up after releases were marked beside their homes: the list
    // that recorded it is gone, and only the marker remains.
    let (marked, marked_home) = homes.create(Provider::Claude, None).unwrap();
    sign_in(&marked_home, "marked@example.com");
    homes.mark_released(Provider::Claude, marked).unwrap();
    let parked = homes
        .path(Provider::Claude, uuid::Uuid::new_v4())
        .with_file_name(format!(".removing-{}", uuid::Uuid::new_v4()));
    sign_in(&parked, "parked@example.com");
    // The configuration directory was wiped, but an unrelated choice was
    // made since; restoring must keep it.
    let (before, ()) = store
        .update(|registry| {
            registry.set_label(&Account::system(Provider::Claude), Some("Work".into()))
        })
        .unwrap();

    let host = account_lifecycle::tests::host();
    // A requested restore waits out another control operation, such as the
    // cleanup of the start its account refused, instead of reporting busy.
    {
        let gate = host.lock().unwrap().control_gate.clone();
        let writer = gate.try_exclusive().unwrap();
        let operation = crate::account::remote::Operation::Restore {
            provider: Provider::Claude,
            key: plan,
        };
        assert!(
            account_lifecycle::Reservation::for_operation(&host, &operation)
                .is_err_and(|error| error.retryable)
        );
        let waiting = {
            let host = host.clone();
            std::thread::spawn(move || {
                account_lifecycle::reserve_restore(&host, &operation).map(drop)
            })
        };
        std::thread::sleep(std::time::Duration::from_millis(300));
        drop(writer);
        waiting.join().unwrap().unwrap();
    }
    // Another window restoring the same home
    // - neither holds up a shutdown or a chat's attachment, nor makes a
    // requested restore of the same home fail: that one waits for it.
    {
        let operation = crate::account::remote::Operation::Restore {
            provider: Provider::Claude,
            key: plan,
        };
        let restoring = account_lifecycle::Reservation::for_operation(&host, &operation).unwrap();
        account_lifecycle::ensure_idle(&host).unwrap();
        assert!(account_lifecycle::Reservation::for_operation(&host, &operation).is_err());
        let waiting = {
            let host = host.clone();
            std::thread::spawn(move || {
                account_lifecycle::reserve_restore(&host, &operation).map(drop)
            })
        };
        std::thread::sleep(std::time::Duration::from_millis(300));
        drop(restoring);
        waiting.join().unwrap().unwrap();
    }
    let marker = released_home.with_file_name(format!(".released-{}", released.hyphenated()));
    std::fs::create_dir(&marker).unwrap();
    assert!(account_lifecycle::repair_released_home_markers_pass());
    assert!(!homes.is_released(Provider::Claude, released));

    // The next pass retries the marker. Neither pass runs the provider,
    // even in a home that holds a login.
    std::fs::remove_dir(&marker).unwrap();
    assert!(account_lifecycle::repair_released_home_markers_pass());
    assert_eq!(store.load().unwrap(), before);
    assert!(
        std::fs::read_dir(&unfinished_home)
            .unwrap()
            .next()
            .is_none()
    );
    for home in [
        &plan_home,
        &copy_home,
        &system_copy_home,
        &released_home,
        &marked_home,
    ] {
        assert!(
            !home.join("provider-started").exists(),
            "a provider touched {home:?}"
        );
    }

    for key in [plan, copy, system_copy] {
        let operation = Operation::Restore {
            provider: Provider::Claude,
            key,
        };
        let reservation = account_lifecycle::reserve_restore(&host, &operation).unwrap();
        let _: RestoredHome =
            serde_json::from_value(execute_reserved(operation, &reservation).unwrap()).unwrap();
    }
    assert!(plan_home.join("provider-started").is_file());

    let registry = store.load().unwrap();
    assert!(registry.revision() > before.revision());
    assert_eq!(
        registry.label(&Account::system(Provider::Claude)),
        Some("Work")
    );
    let row = |key| registry.find(key).cloned();
    assert!(matches!(
        row(plan),
        Some(Registered { email: Some(ref email), linked_home: None, .. }) if email == "plan2@example.com"
    ));
    assert!(
        !registry.is_archived(plan),
        "the first home of a login stays listed"
    );
    assert!(
        registry.is_archived(copy),
        "a second home of the same login is archived"
    );
    assert!(
        registry.is_archived(system_copy),
        "a home of the system login is archived"
    );
    assert!(
        row(unfinished).is_none(),
        "a home without a login is not adopted"
    );
    assert!(
        row(released).is_none() && registry.is_released(released),
        "a sign-in given up is not adopted"
    );
    assert!(released_home.join("login").exists());
    assert!(
        homes.is_released(Provider::Claude, released),
        "a release the list recorded is marked beside its home"
    );
    assert!(
        row(marked).is_none() && !registry.is_released(marked),
        "a marked sign-in is not adopted without the list's record"
    );
    assert!(marked_home.join("login").exists());
    assert!(
        std::fs::read_dir(&unfinished_home)
            .unwrap()
            .next()
            .is_none()
    );
    assert!(
        parked.join("login").exists(),
        "a parked removal is left alone"
    );
    assert_eq!(
        std::fs::read_to_string(plan_home.join("history.jsonl")).unwrap(),
        "saved conversation"
    );
    let listed: Vec<_> = registry
        .accounts(Some(&homes))
        .into_iter()
        .filter_map(|account| account.registry_key())
        .collect();
    assert_eq!(listed, [plan]);
    // The restored home launches again: the conversation pinned to it resumes
    // on the home that holds its history.
    // An archived copy is still registered, so its own conversations resume
    // on it too.
    for home in [&plan_home, &copy_home] {
        let mut recipe = crate::model::LaunchRecipe::shell("/".into()).unwrap();
        recipe
            .environment
            .insert("CLAUDE_CONFIG_DIR".into(), home.to_str().unwrap().into());
        assert!(
            store
                .authorize_launch(&homes, &recipe, None)
                .unwrap()
                .is_some()
        );
    }
    assert!(
        host.lock()
            .unwrap()
            .account_lifecycle
            .lock()
            .unwrap()
            .is_empty(),
        "no reservation outlives its request"
    );
    std::fs::remove_file(store.path()).unwrap();
    let lost = store.load().unwrap();
    assert!(!lost.is_released(released));
    assert!(
        homes
            .unregistered(&lost)
            .iter()
            .all(|&(_, key, _)| key != released),
        "the backfilled marker excludes the abandoned sign-in after list loss"
    );
}
