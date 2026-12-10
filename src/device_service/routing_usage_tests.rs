use super::refresh_routing_usage;
use crate::{
    account::{
        Account, AccountHome, UsageSnapshot, UsageSource, UsageStatus,
        cache::{Cache, Entry},
        probe::{self, Outcome},
    },
    agent::Provider,
    model::TerminalId,
    process::{CancellationToken, CommandSpec, ProcessExecutor, SystemProcessExecutor},
};
use std::{fs, os::unix::fs::PermissionsExt, path::PathBuf, time::Duration};

#[test]
fn local_system_routing_probes_the_home_bound_to_the_conversation() {
    const ROOT: &str = "CAGENTS_TEST_LOCAL_ROUTING_USAGE_ROOT";
    let Some(root) = std::env::var_os(ROOT).map(PathBuf::from) else {
        let root = crate::test_fixture::tempdir().unwrap();
        let directory = root.path();
        for path in ["home", "run", "config", "cache", "data", "state"] {
            crate::secure_file::prepare_private_directory(&directory.join(path)).unwrap();
        }
        let command = CommandSpec::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "device_service::routing_usage_tests::local_system_routing_probes_the_home_bound_to_the_conversation",
                "--nocapture",
            ])
            .env(ROOT, directory)
            .env("HOME", directory.join("home"))
            .env("XDG_RUNTIME_DIR", directory.join("run"))
            .env("XDG_CONFIG_HOME", directory.join("config"))
            .env("XDG_CACHE_HOME", directory.join("cache"))
            .env("XDG_DATA_HOME", directory.join("data"))
            .env("XDG_STATE_HOME", directory.join("state"))
            .env("CODEX_HOME", directory.join("window-codex"))
            .env("CLAUDE_CONFIG_DIR", directory.join("claude"))
            .env("CAGENTS_NO_START", "1")
            .timeout(Duration::from_secs(18));
        let output = SystemProcessExecutor
            .execute(&command, &CancellationToken::new())
            .unwrap();
        assert!(
            output.success && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "private routing probe failed: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        return;
    };

    let ui_home = root.join("window-codex");
    let other_home = root.join("daemon-codex");
    for directory in [root.join("bin"), ui_home.clone(), other_home.clone()] {
        fs::create_dir(&directory).unwrap();
    }
    fs::write(root.join(".cagents-fixture-root"), "").unwrap();
    let program = root.join("bin/codex");
    fs::write(&program, r#"#!/bin/sh
test -f "$CAGENTS_TEST_LOCAL_ROUTING_USAGE_ROOT/.cagents-fixture-root" &&
    test "$CODEX_HOME" = "$CAGENTS_TEST_LOCAL_ROUTING_USAGE_ROOT/window-codex" || exit 2
while IFS= read -r line; do
    case "$line" in
        *'"method":"initialize"'*) printf '%s\n' '{"id":1,"result":{}}' ;;
        *'"method":"account/read"'*) printf '%s\n' '{"id":2,"result":{"account":{"type":"chatgpt","email":"window@example.test","planType":"plus"}}}' ;;
        *'"method":"account/rateLimits/read"'*) printf '%s\n' '{"id":3,"result":{"ordinaryUsageAllowed":false}}' ;;
        *'"method":"model/list"'*) printf '%s\n' '{"id":4,"result":{"data":[]}}' ;;
        *'"method":"config/read"'*) printf '%s\n' '{"id":5,"result":{}}' ;;
    esac
done
"#).unwrap();
    fs::set_permissions(program, fs::Permissions::from_mode(0o700)).unwrap();
    probe::set_fixture_search_path(root.join("bin").into_os_string());

    let provider = Provider::Codex;
    let system = Account::system(provider);
    let other_system = Account {
        provider,
        home: AccountHome::SystemAt { path: other_home },
    };
    assert_eq!(system.id(), other_system.id());
    let session = crate::chat::fresh_session(provider, TerminalId::new(), root, &system).unwrap();
    assert_eq!(
        session.launch.recipe.environment["CODEX_HOME"],
        ui_home.to_str().unwrap()
    );
    let cache = Cache::installation().unwrap();
    let now = crate::chat::now_ms().unwrap();
    let mut healthy = UsageSnapshot::state(UsageStatus::Ok, "", now);
    healthy.ordinary_usage_allowed = Some(true);
    cache
        .store_account(
            &other_system,
            Entry {
                identity: None,
                snapshot: healthy,
                inventory_observed_at: Some(now),
            },
        )
        .unwrap();

    let outcome = refresh_routing_usage(system.clone()).unwrap();
    assert!(matches!(outcome, Outcome::Answered { snapshot, .. }
        if snapshot.source == UsageSource::Probe && snapshot.status == UsageStatus::Limited));
    let entries = cache.load(crate::chat::now_ms().unwrap());
    assert_eq!(
        entries[&system.cache_key().unwrap()].snapshot.status,
        UsageStatus::Limited
    );
    assert_eq!(
        entries[&other_system.cache_key().unwrap()].snapshot.status,
        UsageStatus::Ok
    );
}
