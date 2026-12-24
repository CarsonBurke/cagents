//! Production probe/consume code against isolated provider peers only.
use super::super::resets::ConsumeStatus;
use super::*;
use std::{os::unix::fs::PermissionsExt, process::Command as StdCommand};

const CHILD: &str = "CAGENTS_RESET_CONTRACT_CHILD";

struct Server(std::process::Child);
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

// Fixture clients exist only in builds with debug assertions.
#[cfg_attr(not(debug_assertions), ignore = "reset fixtures need debug assertions")]
#[tokio::test]
async fn reads_consumes_refreshes_and_reuses_keys_against_fake_providers() {
    if std::env::var_os(CHILD).is_none() {
        let fixture = tempfile::tempdir().unwrap();
        // The offload TMPDIR can traverse symlinked ancestors; the fake
        // service deliberately accepts only an owned physical private root.
        let physical = fixture.path().canonicalize().unwrap();
        std::fs::set_permissions(&physical, std::fs::Permissions::from_mode(0o700)).unwrap();
        let root = physical.as_path();
        std::fs::write(root.join(".cagents-fixture-root"), "").unwrap();
        std::fs::create_dir(root.join("scripts")).unwrap();
        std::fs::write(
            root.join("scripts/fixture_home.py"),
            include_str!("../../../scripts/fixture_home.py"),
        )
        .unwrap();
        let helper =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/usage-reset-fixture.py");
        let seed = StdCommand::new("/usr/bin/python3")
            .arg(&helper)
            .arg("seed")
            .arg(root)
            .output()
            .unwrap();
        assert!(
            seed.status.success(),
            "{}",
            String::from_utf8_lossy(&seed.stderr)
        );
        let bin = root.join("bin");
        std::fs::create_dir(&bin).unwrap();
        let claude = bin.join("claude");
        std::fs::write(&claude, r#"#!/usr/bin/python3
import json,os,pathlib,sys
sys.dont_write_bytecode=True
sys.path.insert(0,str(pathlib.Path(__file__).resolve().parents[1]/'scripts'))
from fixture_home import require_fixture_home
home=require_fixture_home('CLAUDE_CONFIG_DIR')
if '--version' in sys.argv:
 print('2.1.296 (fixture)');sys.exit()
if sys.argv[1:3]==['auth','status']:
 alternate=home/'fixture-auth-email'
 print(json.dumps({'loggedIn':True,'email':alternate.read_text() if alternate.exists() else 'fixture@example.test','subscriptionType':'max'}));sys.exit()
for line in sys.stdin:
 frame=json.loads(line); request=frame['request']
 if request['subtype']=='initialize':
  result={'models':[]}
 else:
  stale=home/'fixture-usage-once.json'
  usage=stale if stale.exists() else home/'fixture-usage.json'
  result=json.loads(usage.read_text())
  stale.unlink(missing_ok=True)
 response={'request_id':frame['request_id']}
 if 'fixture_error' in result:
  response.update(subtype='error',error=result['fixture_error'])
 else:
  response.update(subtype='success',response=result)
 print(json.dumps({'type':'control_response','response':response}),flush=True)
"#).unwrap();
        std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o700)).unwrap();
        let codex = bin.join("codex");
        let peer =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/codex-usage-resets.py");
        std::fs::write(
            &codex,
            format!(
                "#!/bin/sh\nexec /usr/bin/python3 '{}' \"$@\"\n",
                peer.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o700)).unwrap();
        let _server = Server(
            StdCommand::new("/usr/bin/python3")
                .arg(&helper)
                .arg("serve")
                .arg(root)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let marker = root.join("home/.claude/fixture-reset-api.json");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !marker.is_file() && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(marker.is_file(), "fake Claude HTTP server did not start");
        // The private Claude home is an explicit system selection even
        // when the test runs inside a hosted conversation.
        let claude_home = root.join("home/.claude");
        let output = StdCommand::new(std::env::current_exe().unwrap())
            .args(["--exact","account::probe::reset_contract_tests::reads_consumes_refreshes_and_reuses_keys_against_fake_providers","--nocapture"])
            .env(CHILD, root).env("HOME",root.join("home"))
            .env("XDG_DATA_HOME",root.join("data")).env("XDG_CONFIG_HOME",root.join("config"))
            .env("XDG_CACHE_HOME",root.join("cache")).env("XDG_STATE_HOME",root.join("state"))
            .env("SHELL","/bin/sh").env("PATH",format!("{}:/usr/bin:/bin",bin.display()))
            .env("CLAUDE_CONFIG_DIR", &claude_home).env("CODEX_HOME",root.join("home/.codex"))
            .env(super::super::SYSTEM_HOME_MARKER, format!("CLAUDE_CONFIG_DIR={}", claude_home.display()))
            .env("CAGENTS_USAGE_RESETS_FIXTURE_ROOT",root)
            .output().unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let root = PathBuf::from(std::env::var_os(CHILD).unwrap());
    let claude = Account::system(Provider::Claude);
    let codex = Account::system(Provider::Codex);
    let identity = |email: &str| {
        Some(Identity {
            email: Some(email.into()),
            ..Identity::default()
        })
    };
    let claude_identity = identity("fixture@example.test");
    let codex_identity = identity("codex@fixture.invalid");
    let cache_directory = root.join("production-cache");
    crate::secure_file::prepare_private_directory(&cache_directory).unwrap();
    let cache = Some(Cache::at(&cache_directory));
    // Keep cache publication blocked after the fake provider answers. A
    // returned Answered must mean both publication and probe-lock release
    // finished, so an immediate refresh cannot collide with its own write.
    let publication_lock =
        crate::instance::owned_lock(&cache_directory.join("account-usage.lock"), libc::LOCK_EX)
            .unwrap();
    let mut first = Box::pin(run(claude.clone(), cache.clone(), true));
    assert!(
        tokio::time::timeout(Duration::from_secs(2), &mut first)
            .await
            .is_err(),
        "Answered returned before cache publication finished"
    );
    assert!(cache.as_ref().unwrap().load(now_ms()).is_empty());
    drop(publication_lock);
    let first = first.await;

    let Outcome::Answered { snapshot, .. } = first else {
        panic!("fake Claude usage read failed: {first:?}")
    };
    let published = cache
        .as_ref()
        .unwrap()
        .load(now_ms())
        .remove(&claude.cache_key().unwrap())
        .unwrap();
    assert_eq!(published.snapshot, *snapshot);
    assert!(
        cache
            .as_ref()
            .unwrap()
            .try_probe_lock(&claude.lock_name())
            .unwrap()
            .is_some(),
        "a completed probe still held admission"
    );
    assert_eq!(
        snapshot
            .resets
            .iter()
            .map(|reset| reset.available_count)
            .sum::<u64>(),
        4
    );
    let original = state(&root, "claude");
    for (disappears, signs_out) in [(false, false), (true, false), (false, true)] {
        let stale = root.join("home/.claude/fixture-usage-once.json");
        std::fs::write(&stale, serde_json::to_vec(&original["usage"]).unwrap()).unwrap();
        change_state(&root, "claude", |state| {
            let limits = &mut state["usage"]["rate_limits"];
            limits["seven_day"]["utilization"] = 0.into();
            let grants = limits["cedar_ember"]["grants"].as_array_mut().unwrap();
            if disappears {
                grants.retain(|grant| grant["id"] != "account-fixture");
            } else {
                grants[1]["resets_left"] = 0.into();
            }
        });
        if signs_out {
            // Auth status can still name this login while get_usage rejects it.
            std::fs::write(
                root.join("home/.claude/fixture-usage.json"),
                r#"{"fixture_error":"401 Unauthorized"}"#,
            )
            .unwrap();
        }
        let outcome = run(claude.clone(), cache.clone(), true).await;
        let Outcome::Answered { snapshot, .. } = outcome else {
            panic!("external reset probe failed: {outcome:?}");
        };
        if signs_out {
            assert_eq!(snapshot.status, UsageStatus::NeedsLogin);
            assert!(snapshot.resets.is_empty());
            assert!(snapshot.plan.is_none());
        } else {
            assert_eq!(
                snapshot
                    .windows
                    .iter()
                    .find(|window| window.key == "weekly_all")
                    .unwrap()
                    .used,
                0.0,
                "the grant change must cause a fresh usage read"
            );
        }
        assert_eq!(state(&root, "claude")["consume_count"], 0);
        let entry = cache
            .as_ref()
            .unwrap()
            .load(now_ms())
            .remove(&claude.cache_key().unwrap())
            .unwrap();
        assert_eq!(entry.snapshot, *snapshot);
        change_state(&root, "claude", |state| *state = original.clone());
        assert!(matches!(
            run(claude.clone(), cache.clone(), true).await,
            Outcome::Answered { .. }
        ));
    }
    change_state(&root, "claude", |state| {
        state["mode"] = "unconfirmed".into()
    });
    let other_reader = cache
        .as_ref()
        .unwrap()
        .try_probe_lock(&claude.lock_name())
        .unwrap()
        .unwrap();
    assert!(
        matches!(
            run(claude.clone(), cache.clone(), false).await,
            Outcome::Busy
        ),
        "background probes should not wait"
    );
    let timed_out = run_forced(
        claude.clone(),
        cache.clone(),
        Reuse::Refresh,
        None,
        Duration::from_millis(75),
    )
    .await;
    assert!(
        matches!(timed_out, Outcome::Failed(_)),
        "a held read lock must respect the explicit-refresh deadline"
    );
    let mut pending_reset = Box::pin(consume(
        claude.clone(),
        "cedar_ember/fable-fixture".into(),
        "claude-success".into(),
        claude_identity.clone(),
        cache.clone(),
        None,
    ));
    assert!(
        tokio::time::timeout(Duration::from_millis(75), &mut pending_reset)
            .await
            .is_err(),
        "explicit reset preflight should await the other reader"
    );
    assert_eq!(
        state(&root, "claude")["consume_count"],
        0,
        "waiting for read admission must not send a consume"
    );
    drop(other_reader);
    let response = pending_reset.await;
    assert_eq!(
        response.status,
        ConsumeStatus::Unconfirmed,
        "HTTP 200 can still be ambiguous: {response:?}"
    );
    let snapshot = response.snapshot.unwrap();
    assert_eq!(
        snapshot
            .windows
            .iter()
            .find(|window| window.key == "weekly_scoped:Fable")
            .unwrap()
            .used,
        0.0
    );
    assert!(
        snapshot
            .windows
            .iter()
            .find(|window| window.key == "weekly_all")
            .unwrap()
            .used
            > 0.9,
        "a model reset must not clear the account"
    );
    let marker = root.join("home/.claude/fixture-reset-api.json");
    let saved_marker = std::fs::read(&marker).unwrap();
    std::fs::write(&marker, "service unavailable").unwrap();
    let pending = consume(
        claude.clone(),
        "cedar_ember/fable-fixture".into(),
        "claude-success".into(),
        claude_identity.clone(),
        cache.clone(),
        None,
    )
    .await;
    assert_eq!(
        pending.status,
        ConsumeStatus::Unconfirmed,
        "a failed retry preflight cannot settle the original claim"
    );
    let fresh = consume(
        claude.clone(),
        "cedar_ember/fable-fixture".into(),
        "claude-service-unavailable".into(),
        claude_identity.clone(),
        cache.clone(),
        None,
    )
    .await;
    assert_eq!(fresh.status, ConsumeStatus::Unavailable);
    assert_eq!(state(&root, "claude")["consume_count"], 1);
    std::fs::write(&marker, saved_marker).unwrap();
    let saved = state(&root, "claude");
    let original_grants = &saved["usage"]["rate_limits"]["cedar_ember"]["grants"];
    let mut anytime_grant = original_grants
        .as_array()
        .unwrap()
        .iter()
        .find(|grant| grant["id"] == "fable-fixture")
        .unwrap()
        .clone();
    anytime_grant["clears"] = json!(["seven_day"]);
    let mut wall_grant = anytime_grant.clone();
    wall_grant["clears"] = json!(["seven_day", "new_allowance"]);
    let posts = &saved["grant_post_count"];
    assert_eq!(*posts, 1);
    for anytime_grants in [json!([]), json!([anytime_grant])] {
        change_state(&root, "claude", |state| {
            state["usage"]["rate_limits"]["cedar_ember"]["grants"] = json!([wall_grant]);
            state["anytime_grants"] = anytime_grants;
        });
        for (key, status) in [
            ("claude-success", ConsumeStatus::Unconfirmed),
            ("claude-new-unknown-scope", ConsumeStatus::Unavailable),
        ] {
            let outcome = consume(
                claude.clone(),
                "cedar_ember/fable-fixture".into(),
                key.into(),
                claude_identity.clone(),
                cache.clone(),
                None,
            )
            .await;
            assert_eq!(outcome.status, status);
            assert_eq!(state(&root, "claude")["grant_post_count"], *posts);
        }
    }
    change_state(&root, "claude", |state| {
        state["usage"]["rate_limits"]["cedar_ember"]["grants"] = original_grants.clone();
        state.as_object_mut().unwrap().remove("anytime_grants");
    });
    let replay = consume(
        claude.clone(),
        "cedar_ember/fable-fixture".into(),
        "claude-success".into(),
        claude_identity.clone(),
        cache.clone(),
        None,
    )
    .await;
    assert_eq!(
        replay.status,
        ConsumeStatus::Reset,
        "the replay confirms the original reset was applied"
    );
    assert_eq!(
        replay.message.as_deref(),
        Some("The original reset was already applied. Usage refreshed.")
    );
    assert_eq!(
        replay
            .snapshot
            .unwrap()
            .windows
            .iter()
            .find(|window| window.key == "weekly_scoped:Fable")
            .unwrap()
            .used,
        0.0
    );
    assert_eq!(
        state(&root, "claude")["consume_count"],
        1,
        "an ambiguous HTTP 200 must reuse the original claim"
    );
    // Fable is used again, so its remaining reset has something to refill.
    change_state(&root, "claude", |state| {
        state["mode"] = "disconnect".into();
        state["usage"]["rate_limits"]["model_scoped"][0]["utilization"] = 100.into();
    });
    let response = consume(
        claude.clone(),
        "cedar_ember/fable-fixture".into(),
        "claude-lost-reply".into(),
        claude_identity.clone(),
        cache.clone(),
        None,
    )
    .await;
    assert_eq!(response.status, ConsumeStatus::Unconfirmed, "{response:?}");
    assert!(
        response.snapshot.is_some(),
        "an ambiguous consume still refreshes"
    );
    assert_eq!(
        state(&root, "claude")["consume_count"],
        2,
        "disconnect must not trigger an automatic retry"
    );
    let response = consume(
        claude.clone(),
        "cedar_ember/fable-fixture".into(),
        "claude-lost-reply".into(),
        claude_identity.clone(),
        cache.clone(),
        None,
    )
    .await;
    assert_eq!(
        response.status,
        ConsumeStatus::Reset,
        "same original key/reset is replayed"
    );
    assert_eq!(state(&root, "claude")["consume_count"], 2);
    change_state(&root, "claude", |state| {
        state["mode"] = "success".into();
        state["usage"]["rate_limits"]["model_scoped"][0]["utilization"] = 100.into();
    });
    let response = consume(
        claude.clone(),
        "cedar_ember/account-fixture".into(),
        "claude-account".into(),
        claude_identity.clone(),
        cache.clone(),
        None,
    )
    .await;
    assert_eq!(response.status, ConsumeStatus::Reset, "{response:?}");
    let snapshot = response.snapshot.unwrap();
    assert_eq!(
        snapshot
            .windows
            .iter()
            .find(|window| window.key == "weekly_all")
            .unwrap()
            .used,
        0.0
    );
    assert_eq!(
        snapshot
            .windows
            .iter()
            .find(|window| window.key == "weekly_scoped:Fable")
            .unwrap()
            .used,
        1.0,
        "an account reset must not clear Fable"
    );
    let response = consume(
        claude.clone(),
        "cedar_ember/account-fixture".into(),
        "claude-empty".into(),
        claude_identity.clone(),
        cache.clone(),
        None,
    )
    .await;
    assert_eq!(response.status, ConsumeStatus::NoCredit);
    assert_eq!(state(&root, "claude")["consume_count"], 3);
    // Also exercise the server's spent-grant reply directly, not just preflight.
    let program = root.join("bin/claude");
    let client = reset_transport::Client::load(&claude, &program, None)
        .await
        .unwrap();
    let spent = client
        .consume("cedar_ember/account-fixture", "claude-spent-grant")
        .await
        .unwrap();
    assert_eq!(
        reset_consume::claude_result(&spent, false),
        (ConsumeStatus::NoCredit, None)
    );
    std::fs::write(
        root.join("home/.claude/fixture-auth-email"),
        "changed@fixture.invalid",
    )
    .unwrap();
    let response = consume(
        claude.clone(),
        "cedar_ember/account-fixture".into(),
        "changed-login".into(),
        claude_identity.clone(),
        cache.clone(),
        None,
    )
    .await;
    assert_eq!(response.status, ConsumeStatus::Unavailable);
    std::fs::remove_file(root.join("home/.claude/fixture-auth-email")).unwrap();

    // A failed inventory lookup may retain disabled metadata only for the
    // same confirmed login; changing accounts cannot inherit another's grants.
    let marker = root.join("home/.claude/fixture-reset-api.json");
    let saved_marker = std::fs::read(&marker).unwrap();
    std::fs::write(&marker, "invalid fixture marker").unwrap();
    let mut previous = UsageSnapshot::state(UsageStatus::Warning, "", now_ms());
    previous.resets.push(super::super::UsageReset {
        id: "previous-login".into(),
        kind: super::super::ResetKind::Granted,
        scopes: vec![super::super::ResetScope::AccountWeekly],
        available_count: 9,
        expires_at: None,
        usable: true,
        unused_limit_hold: None,
        restriction: None,
        claude_usage: None,
    });
    previous.resets.push(super::super::UsageReset {
        id: "held-for-unused-limits".into(),
        usable: false,
        unused_limit_hold: Some(super::super::resets::UnusedLimitHold::Held),
        ..previous.resets[0].clone()
    });
    previous.resets.push(super::super::UsageReset {
        id: "provider-paused".into(),
        usable: false,
        restriction: Some(super::super::resets::ResetRestriction::Paused),
        ..previous.resets[0].clone()
    });
    for (cache_name, switched) in [("same-login-cache", false), ("changed-login-cache", true)] {
        let cache = Cache::at(root.join(cache_name));
        cache
            .store(
                &claude.cache_key().unwrap(),
                Entry {
                    identity: claude_identity.clone(),
                    snapshot: previous.clone(),
                    inventory_observed_at: Some(previous.observed_at),
                },
            )
            .unwrap();
        if switched {
            std::fs::write(
                root.join("home/.claude/fixture-auth-email"),
                "changed@fixture.invalid",
            )
            .unwrap();
        }
        let response = run(claude.clone(), Some(cache), true).await;
        let Outcome::Answered { mut snapshot, .. } = response else {
            panic!("failed cache contract: {response:?}")
        };
        if switched {
            assert!(
                snapshot.resets.iter().all(|reset| !matches!(
                    reset.id.as_str(),
                    "previous-login" | "held-for-unused-limits" | "provider-paused"
                )),
                "another login's reset counts must not be attributed to this login"
            );
        } else {
            assert_eq!(snapshot.resets.len(), 3);
            assert_eq!(
                snapshot.resets_unread.as_deref(),
                Some("The reset fixture marker is not valid JSON")
            );
            assert_eq!(
                super::super::resets::inventory_groups(&snapshot.resets, true, 0)
                    .iter()
                    .map(|group| (group.count, group.availability))
                    .collect::<Vec<_>>(),
                [(27, super::super::resets::ResetAvailability::Unread)]
            );
            assert!(
                snapshot.resets.iter().all(|reset| !reset.usable),
                "failed inventory must disable the old action"
            );
            assert!(
                snapshot
                    .resets
                    .iter()
                    .all(|reset| reset.restriction.is_none())
            );
            let update = super::super::claude::parse_rate_limit_event(
                &json!({"rateLimitType":"seven_day","utilization":1.0}),
            )
            .unwrap();
            let later = snapshot.observed_at + 1;
            assert!(super::super::LiveReport::Claude(update).apply(&mut snapshot, later, later));
            assert!(
                snapshot.resets.iter().all(|reset| !reset.usable),
                "live usage cannot re-enable a grant after the provider inventory failed"
            );
        }
    }
    std::fs::remove_file(root.join("home/.claude/fixture-auth-email")).unwrap();
    std::fs::write(&marker, saved_marker).unwrap();

    // The service answers one read and refuses the other. What it counted is
    // shown, nothing it could not confirm is spent, and the next check that
    // reads both settles it.
    change_state(&root, "claude", |state| {
        state["refused_reads"] = json!(["cedar_ember"]);
        state["usage"]["rate_limits"]["cedar_ember"]["grants"][0]["resets_left"] = 1.into();
        state["usage"]["rate_limits"]["cedar_ember"]["grants"][0]["usable_now"] = true.into();
    });
    let spent = state(&root, "claude")["consume_count"].clone();
    let response = consume(
        claude.clone(),
        "cedar_ember/fable-fixture".into(),
        "claude-unread".into(),
        claude_identity.clone(),
        cache.clone(),
        None,
    )
    .await;
    assert_eq!(response.status, ConsumeStatus::Unavailable, "{response:?}");
    assert_eq!(
        response.message.as_deref(),
        Some(
            "The reset couldn't be checked, so none was used. Claude is limiting checks \
             (HTTP 429) when reading the reset list"
        )
    );
    assert_eq!(state(&root, "claude")["consume_count"], spent);
    let snapshot = response.snapshot.unwrap();
    let grant = snapshot
        .resets
        .iter()
        .find(|reset| reset.id == "cedar_ember/fable-fixture")
        .unwrap();
    assert_eq!((grant.available_count, grant.usable), (1, false));
    change_state(&root, "claude", |state| {
        state["refused_reads"] = json!([]);
        state["usage"]["rate_limits"]["cedar_ember"]["grants"][0]["resets_left"] = 0.into();
        state["usage"]["rate_limits"]["cedar_ember"]["grants"][0]["usable_now"] = false.into();
    });

    change_state(&root, "claude", |state| {
        state["mode"] = "disconnect".into();
        state["usage"]["rate_limits"]["five_hour"]["utilization"] = 100.into();
        state["usage"]["rate_limits"]["seven_day"]["utilization"] = 96.into();
    });
    let response = consume(
        claude.clone(),
        "juniper_tide".into(),
        "claude-session-lost-reply".into(),
        claude_identity.clone(),
        cache.clone(),
        None,
    )
    .await;
    assert_eq!(response.status, ConsumeStatus::Unconfirmed, "{response:?}");
    let refreshed = response.snapshot.unwrap();
    assert_eq!(
        refreshed
            .windows
            .iter()
            .find(|window| window.key == "session")
            .unwrap()
            .used,
        0.0
    );
    assert!(
        refreshed
            .windows
            .iter()
            .find(|window| window.key == "weekly_all")
            .unwrap()
            .used
            > 0.9
    );
    assert_eq!(
        refreshed
            .windows
            .iter()
            .find(|window| window.key == "weekly_scoped:Fable")
            .unwrap()
            .used,
        1.0
    );
    assert_eq!(state(&root, "claude")["session_post_count"], 1);
    let response = consume(
        claude,
        "juniper_tide".into(),
        "claude-session-lost-reply".into(),
        claude_identity,
        cache.clone(),
        None,
    )
    .await;
    assert_eq!(response.status, ConsumeStatus::Unconfirmed);
    assert!(response.snapshot.is_some());
    assert_eq!(
        state(&root, "claude")["session_post_count"],
        1,
        "session resets without server idempotency can never be resubmitted"
    );

    let first = run(codex.clone(), cache.clone(), true).await;
    let Outcome::Answered {
        identity: Some(codex_reported),
        snapshot,
        ..
    } = first
    else {
        panic!("fake Codex usage read failed: {first:?}")
    };
    assert_eq!(
        snapshot
            .resets
            .iter()
            .map(|reset| reset.available_count)
            .sum::<u64>(),
        2
    );
    let one = "00000000-0000-4000-8000-000000000002";
    let two = "00000000-0000-4000-8000-000000000003";
    let response = consume(
        codex.clone(),
        one.into(),
        "codex-success".into(),
        codex_identity.clone(),
        cache.clone(),
        None,
    )
    .await;
    assert_eq!(response.status, ConsumeStatus::Reset, "{response:?}");
    assert!(
        response
            .snapshot
            .unwrap()
            .windows
            .iter()
            .all(|window| window.used == 0.0)
    );
    change_state(&root, "codex", |state| state["mode"] = "disconnect".into());
    let response = consume(
        codex.clone(),
        two.into(),
        "codex-lost-reply".into(),
        codex_identity.clone(),
        cache.clone(),
        None,
    )
    .await;
    assert_eq!(response.status, ConsumeStatus::Unconfirmed, "{response:?}");
    assert!(response.snapshot.is_some());
    assert_eq!(state(&root, "codex")["consume_count"], 2);
    let response = consume(
        codex.clone(),
        two.into(),
        "codex-lost-reply".into(),
        codex_identity.clone(),
        cache.clone(),
        None,
    )
    .await;
    assert_eq!(response.status, ConsumeStatus::Reset, "{response:?}");
    assert_eq!(state(&root, "codex")["consume_count"], 2);
    let response = consume(
        codex.clone(),
        two.into(),
        "codex-empty".into(),
        codex_identity.clone(),
        cache.clone(),
        None,
    )
    .await;
    assert_eq!(response.status, ConsumeStatus::NoCredit);
    let response = reset_consume::codex_consume(
        &codex,
        &root.join("bin/codex"),
        None,
        "missing-credit",
        "codex-no-credit",
        codex_identity.as_ref().unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(response, ConsumeStatus::NoCredit);
    // Exercise the production transport's guard against the same shared
    // eligibility rules used before dispatch. Missing credit cannot spend.
    for (expected, eligible) in [
        (
            Identity {
                email: Some(" CODEX@FIXTURE.INVALID ".into()),
                plan: Some("another plan".into()),
                ..codex_reported.clone()
            },
            true,
        ),
        (
            Identity {
                email: Some("other@fixture.invalid".into()),
                ..codex_reported.clone()
            },
            false,
        ),
        (
            Identity {
                organization: Some("Previously known organization".into()),
                ..codex_reported.clone()
            },
            false,
        ),
        (
            Identity {
                disputed_by: Some("other@fixture.invalid".into()),
                ..codex_reported.clone()
            },
            false,
        ),
        (
            Identity {
                email: None,
                ..codex_reported.clone()
            },
            false,
        ),
    ] {
        assert_eq!(
            super::super::resets::may_act_for(Some(&codex_reported), Some(&expected)),
            eligible
        );
        let response = reset_consume::codex_consume(
            &codex,
            &root.join("bin/codex"),
            None,
            "missing-credit",
            "codex-no-credit",
            &expected,
        )
        .await
        .unwrap();
        assert_eq!(
            response,
            if eligible {
                ConsumeStatus::NoCredit
            } else {
                ConsumeStatus::Unavailable
            },
            "expected identity: {expected:?}"
        );
        assert_eq!(state(&root, "codex")["consume_count"], 2);
    }
    // Reusing a key for another account must fail before another submit.
    let response = consume(
        codex,
        two.into(),
        "claude-lost-reply".into(),
        codex_identity,
        cache.clone(),
        None,
    )
    .await;
    assert_eq!(response.status, ConsumeStatus::Unavailable);
    assert_eq!(state(&root, "codex")["consume_count"], 2);
}

fn state(root: &Path, provider: &str) -> Value {
    serde_json::from_slice(
        &std::fs::read(root.join(format!("home/.{provider}/fixture-reset-state.json"))).unwrap(),
    )
    .unwrap()
}
fn change_state(root: &Path, provider: &str, change: impl FnOnce(&mut Value)) {
    let mut state = state(root, provider);
    change(&mut state);
    std::fs::write(
        root.join(format!("home/.{provider}/fixture-reset-state.json")),
        serde_json::to_vec(&state).unwrap(),
    )
    .unwrap();
    if provider == "claude" {
        std::fs::write(
            root.join("home/.claude/fixture-usage.json"),
            serde_json::to_vec(&state["usage"]).unwrap(),
        )
        .unwrap();
    }
}
