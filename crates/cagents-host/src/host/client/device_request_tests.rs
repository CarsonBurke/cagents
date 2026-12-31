//! The early cleanup dispatch must retain an already authenticated caller's scope.
use super::{ClientRequest, ProtocolErrorCode, ServerResponse, SharedHost, process_request};
use crate::{
    agent_execution::Lineage,
    device_service::{GitOperation, Operation, Reply},
    github_identity::{GitHubRepoKey, PullRequestKey},
    host::state::{HostLock, HostState},
    model::{BootId, HostIncarnation, HostSessionId, HostSessionProof, LaunchRecipe, TerminalId},
    worktree_cleanup::RemovalRequest,
};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

mod device_files;
mod project_trust;
mod worktree_creation;
mod worktree_deletion;

const USER: u64 = 1;
const AGENT: u64 = 2;

fn fixture() -> SharedHost {
    let mut state = HostState::new(HostSessionProof {
        host_session_id: HostSessionId::new("device-request-fixture"),
        boot_id: BootId::new("device-request-boot"),
        host_incarnation: HostIncarnation::new("device-request-incarnation"),
    });
    state.register_client(USER);
    state.register_client(AGENT);
    // The state Authenticate leaves for an agent connection. It is not a
    // fake wire token, nor a claim that this test exercised a live provider's
    // authentication.
    state
        .client_standing
        .lock()
        .agent_clients
        .insert(AGENT, Lineage(TerminalId::new()));
    Arc::new(HostLock::new(state))
}

#[test]
fn accounts_history_reads_the_daemon_cache_with_accounts_read_admission() {
    use crate::{
        account::{
            UsageSnapshot, UsageSource, UsageStatus, UsageWindow, WindowKind,
            cache::{Cache, Entry},
        },
        control::{ControlClient, ControlError},
        host::fixture_test,
        process::CommandSpec,
    };
    use std::{os::unix::net::UnixStream, thread};

    const ROOT: &str = "CAGENTS_TEST_DEVICE_ACCOUNTS_HISTORY";
    if std::env::var_os(ROOT).is_none() {
        let directory = fixture_test::root("accounts-history-", &std::env::temp_dir());
        let root = directory.path();
        let name = fixture_test::libtest_name(concat!(
            module_path!(),
            "::accounts_history_reads_the_daemon_cache_with_accounts_read_admission"
        ));
        let command = fixture_test::exact(CommandSpec::new(std::env::current_exe().unwrap()), name);
        let command = fixture_test::retain_env(command, fixture_test::DELEGATED_ENV);
        let command = fixture_test::private_paths(command, root, &root.join("run"))
            .env(ROOT, root)
            .timeout(Duration::from_secs(15));
        fixture_test::run(&command);
        return;
    }

    let host = fixture();
    let (stream, peer) = UnixStream::pair().unwrap();
    let daemon_host = Arc::clone(&host);
    let daemon = thread::spawn(move || super::serve_fixture_user(peer, USER, daemon_host));
    let mut client = ControlClient::from_stream(stream).unwrap();
    let empty = client.device_accounts_history().unwrap().unwrap();
    assert!(empty.accounts.is_empty());

    let cache = Cache::installation().unwrap();
    let now = crate::chat::now_ms().unwrap();
    let mut snapshot = UsageSnapshot::state(UsageStatus::Ok, "", now);
    snapshot.source = UsageSource::Probe;
    snapshot.windows.push(UsageWindow {
        key: "weekly".into(),
        kind: WindowKind::Weekly,
        label: "Weekly".into(),
        used: 0.25,
        resets_at: None,
        span_secs: Some(604_800),
        binding: false,
    });
    let key = "codex:/device/account";
    cache
        .store(
            key,
            Entry {
                identity: None,
                snapshot,
                inventory_observed_at: None,
            },
        )
        .unwrap();
    let history = client.device_accounts_history().unwrap().unwrap();
    let point = &history.accounts[key].windows["weekly"].points[0];
    assert_eq!(
        (point.from, point.until, point.used),
        (now / 1_000, now / 1_000, 2_500)
    );

    host.client_standing()
        .lock()
        .agent_clients
        .insert(USER, Lineage(TerminalId::new()));
    assert!(matches!(
        client.device_accounts_history(),
        Err(ControlError::Remote {
            code: ProtocolErrorCode::PermissionDenied,
            ..
        })
    ));
    drop(client);
    daemon.join().unwrap();
}

/// The daemon asks an account's CLI for its models alone, answers the next
/// request from its cache, and leaves out an account it doesn't have.
#[test]
fn account_models_are_read_without_usage_and_then_cached() {
    use crate::{
        account::{Account, probe},
        agent::Provider,
        control::{ControlClient, ControlError},
        host::fixture_test,
        process::CommandSpec,
    };
    use std::{
        fs,
        os::unix::{fs::PermissionsExt, net::UnixStream},
        thread,
    };

    const ROOT: &str = "CAGENTS_TEST_ACCOUNT_MODELS_ROOT";
    let Some(root) = std::env::var_os(ROOT).map(PathBuf::from) else {
        let directory = fixture_test::root("account-models-", &std::env::temp_dir());
        let root = directory.path();
        let name = fixture_test::libtest_name(concat!(
            module_path!(),
            "::account_models_are_read_without_usage_and_then_cached"
        ));
        let command = fixture_test::exact(CommandSpec::new(std::env::current_exe().unwrap()), name);
        let command = fixture_test::retain_env(command, fixture_test::DELEGATED_ENV);
        let command = fixture_test::private_paths(command, root, &root.join("run"))
            .env(ROOT, root)
            .env("CODEX_HOME", root.join("codex"))
            .timeout(Duration::from_secs(20));
        fixture_test::run(&command);
        return;
    };

    let bin = root.join("bin");
    let home = root.join("codex");
    fs::create_dir(&bin).unwrap();
    fs::create_dir(&home).unwrap();
    let program = bin.join("codex");
    fs::write(&program, r#"#!/bin/sh
echo start >> "$CODEX_HOME/asked"
while IFS= read -r line; do
    case "$line" in
        *'"method":"initialize"'*) printf '%s\n' '{"id":1,"result":{}}' ;;
        *'"method":"model/list"'*) printf '%s\n' '{"id":4,"result":{"data":[{"model":"mini","displayName":"Mini","isDefault":true,"supportedReasoningEfforts":[]}]}}' ;;
        *'"method":"config/read"'*) printf '%s\n' '{"id":5,"result":{"config":{}}}' ;;
        *'"method":"account/'*) echo usage >> "$CODEX_HOME/asked" ;;
    esac
done
"#).unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
    probe::set_fixture_search_path(bin.into_os_string());

    let host = fixture();
    let (stream, peer) = UnixStream::pair().unwrap();
    let daemon_host = Arc::clone(&host);
    let daemon = thread::spawn(move || super::serve_fixture_user(peer, USER, daemon_host));
    let mut client = ControlClient::from_stream(stream).unwrap();
    let codex = Account::system(Provider::Codex).id();
    let missing = Account::managed(Provider::Codex, uuid::Uuid::new_v4(), root.join("gone")).id();
    for _ in 0..2 {
        let listed = client
            .account_models(vec![codex.clone(), missing.clone()])
            .unwrap()
            .unwrap();
        assert_eq!(listed.keys().collect::<Vec<_>>(), [&codex]);
        assert_eq!(listed[&codex].default_model.as_deref(), Some("mini"));
        assert_eq!(fs::read_to_string(home.join("asked")).unwrap(), "start\n");
    }

    host.client_standing()
        .lock()
        .agent_clients
        .insert(USER, Lineage(TerminalId::new()));
    assert!(matches!(
        client.account_models(vec![codex]),
        Err(ControlError::Remote {
            code: ProtocolErrorCode::PermissionDenied,
            ..
        })
    ));
    drop(client);
    daemon.join().unwrap();
}

/// Non-secret model catalog RPC (`models.catalog.v1`) works for both user and
/// hosted-agent callers, refreshes via usage-free probes, and never exposes
/// filesystem paths.
#[test]
fn model_catalog_is_readable_by_hosted_agents_without_exposing_paths() {
    use crate::{
        account::probe, agent::Provider, control::ControlClient, host::fixture_test,
        process::CommandSpec, terminal_ipc::named::ModelCatalog,
    };
    use std::{
        fs,
        os::unix::{fs::PermissionsExt, net::UnixStream},
        thread,
    };

    const ROOT: &str = "CAGENTS_TEST_MODEL_CATALOG_ROOT";
    let Some(root) = std::env::var_os(ROOT).map(PathBuf::from) else {
        let directory = fixture_test::root("model-catalog-", &std::env::temp_dir());
        let root = directory.path();
        let name = fixture_test::libtest_name(concat!(
            module_path!(),
            "::model_catalog_is_readable_by_hosted_agents_without_exposing_paths"
        ));
        let command = fixture_test::exact(CommandSpec::new(std::env::current_exe().unwrap()), name);
        let command = fixture_test::retain_env(command, fixture_test::DELEGATED_ENV);
        let command = fixture_test::private_paths(command, root, &root.join("run"))
            .env(ROOT, root)
            .env("CODEX_HOME", root.join("codex"))
            .timeout(Duration::from_secs(20));
        fixture_test::run(&command);
        return;
    };

    let bin = root.join("bin");
    let home = root.join("codex");
    fs::create_dir(&bin).unwrap();
    fs::create_dir(&home).unwrap();
    let program = bin.join("codex");
    fs::write(&program, r#"#!/bin/sh
echo start >> "$CODEX_HOME/asked"
while IFS= read -r line; do
    case "$line" in
        *'"method":"initialize"'*) printf '%s\n' '{"id":1,"result":{}}' ;;
        *'"method":"model/list"'*) printf '%s\n' '{"id":4,"result":{"data":[{"model":"gpt-6.3-astra","displayName":"GPT-6.3-Astra","isDefault":true,"supportedReasoningEfforts":[{"reasoningEffort":"low"},{"reasoningEffort":"high"}]}]}}' ;;
        *'"method":"config/read"'*) printf '%s\n' '{"id":5,"result":{"config":{}}}' ;;
        *'"method":"account/'*) echo usage >> "$CODEX_HOME/asked" ;;
    esac
done
"#).unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
    probe::set_fixture_search_path(bin.into_os_string());

    let host = fixture();
    let store = crate::host::model::Registry::at(&root.join("workspace.sqlite3")).unwrap();
    host.lock().unwrap().install_model(store);
    let (_, agent_authority) = crate::host::candidates::tests::shell_in(&host, &root);

    let (stream, peer) = UnixStream::pair().unwrap();
    let daemon_host = Arc::clone(&host);
    let daemon = thread::spawn(move || super::serve_fixture_user(peer, USER, daemon_host));
    let mut client = ControlClient::from_stream(stream).unwrap();

    // Refresh populates the cache via a hosted-agent authority without
    // touching usage endpoints.
    let report = client
        .model_catalog(
            ModelCatalog {
                authority: agent_authority.clone(),
                provider: Some(Provider::Codex),
                account: None,
                refresh: true,
            },
            None,
        )
        .unwrap()
        .unwrap();
    assert_eq!(report.providers.len(), 1);
    let codex = &report.providers[0];
    assert_eq!(codex.provider, Provider::Codex);
    assert!(codex.installed);
    assert_eq!(codex.default_model.as_deref(), Some("gpt-6.3-astra"));
    assert_eq!(codex.models.len(), 1);
    assert_eq!(codex.models[0].id, "gpt-6.3-astra");
    assert_eq!(fs::read_to_string(home.join("asked")).unwrap(), "start\n");

    // Subsequent cached read does not invoke the provider CLI again.
    let cached = client
        .model_catalog(
            ModelCatalog {
                authority: agent_authority.clone(),
                provider: Some(Provider::Codex),
                account: None,
                refresh: false,
            },
            None,
        )
        .unwrap()
        .unwrap();
    assert_eq!(cached.providers[0].models[0].id, "gpt-6.3-astra");
    assert_eq!(fs::read_to_string(home.join("asked")).unwrap(), "start\n");

    // A token no live session holds reads nothing, as for the account report.
    assert!(
        client
            .model_catalog(
                ModelCatalog {
                    authority: crate::agent_execution::Authority::session("0".repeat(64)),
                    provider: Some(Provider::Codex),
                    account: None,
                    refresh: true,
                },
                None,
            )
            .is_err()
    );
    assert_eq!(fs::read_to_string(home.join("asked")).unwrap(), "start\n");

    // Omp's own sign-ins can be named though the registry holds no account
    // for them, as a launch takes them.
    let omp = client
        .model_catalog(
            ModelCatalog {
                authority: agent_authority.clone(),
                provider: Some(Provider::Omp),
                account: Some(crate::account::Account::system(Provider::Omp).id()),
                refresh: false,
            },
            None,
        )
        .unwrap()
        .unwrap();
    assert_eq!(omp.providers[0].accounts, 1);

    // Resolution on the returned report resolves `astra` -> `codex/gpt-6.3-astra`.
    assert_eq!(
        crate::model_catalog::resolve("astra", None, Some(Provider::Claude), &cached),
        crate::model_catalog::Resolution::Resolved {
            provider: Provider::Codex,
            model: "gpt-6.3-astra".into(),
            label: "GPT-6.3-Astra".into(),
        }
    );

    // Non-secret invariant: no filesystem home paths appear in the serialized reply.
    let serialized = serde_json::to_string(&cached).unwrap();
    assert!(
        !serialized.contains(&home.display().to_string()),
        "filesystem home path leaked into ModelCatalog reply: {serialized}"
    );

    // Person-only `account_models` remains denied on an authenticated agent connection.
    client.authenticate(agent_authority).unwrap();
    assert!(matches!(
        client.account_models(vec![crate::account::Account::system(Provider::Codex).id()]),
        Err(crate::control::ControlError::Remote {
            code: ProtocolErrorCode::PermissionDenied,
            ..
        })
    ));

    drop(client);
    daemon.join().unwrap();
}

/// A sign-in finished in a window of another computer settles whose login
/// the device's is, even when it named the same one before. Any other check
/// from there leaves the disagreement standing.
#[test]
fn only_a_finished_sign_in_settles_a_devices_login_conflict() {
    use crate::{
        account::{Account, AccountHome, probe},
        agent::Provider,
        control::{ControlClient, ControlError},
        host::fixture_test,
        process::CommandSpec,
        terminal_ipc::named::{AccountCheck, SignIn},
    };
    use std::{
        fs,
        os::unix::{fs::PermissionsExt, net::UnixStream},
        thread,
    };

    const ROOT: &str = "CAGENTS_TEST_ACCOUNT_CHECK_ROOT";
    let Some(root) = std::env::var_os(ROOT).map(PathBuf::from) else {
        let directory = fixture_test::root("account-check-", &std::env::temp_dir());
        let root = directory.path();
        let name = fixture_test::libtest_name(concat!(
            module_path!(),
            "::only_a_finished_sign_in_settles_a_devices_login_conflict"
        ));
        let command = fixture_test::exact(CommandSpec::new(std::env::current_exe().unwrap()), name);
        let command = fixture_test::retain_env(command, fixture_test::DELEGATED_ENV);
        let command = fixture_test::private_paths(command, root, &root.join("run"))
            .env(ROOT, root)
            .timeout(Duration::from_secs(30));
        fixture_test::run(&command);
        return;
    };

    let bin = root.join("bin");
    let home = root.join("home/.claude");
    fs::create_dir(&bin).unwrap();
    fs::create_dir(&home).unwrap();
    fs::write(home.join(".claude.json"), "{}").unwrap();
    let program = bin.join("claude");
    fs::write(
        &program,
        r#"#!/bin/sh
if [ "$1" = auth ]; then
    case "$CLAUDE_CONFIG_DIR" in
        '') printf '%s\n' '{"loggedIn":true,"email":"me@example.test"}' ;;
        *) printf '%s\n' '{"loggedIn":true,"email":"other@example.test"}' ;;
    esac
    exit 0
fi
while IFS= read -r line; do
    case "$line" in
        *'"cagents-usage-initialize"'*) printf '%s\n' '{"type":"control_response","response":{"subtype":"success","request_id":"cagents-usage-initialize","response":{}}}' ;;
        *'"cagents-usage"'*) printf '%s\n' '{"type":"control_response","response":{"subtype":"success","request_id":"cagents-usage","response":{"rate_limits_available":false}}}' ;;
    esac
done
"#,
    )
    .unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
    probe::set_fixture_search_path(bin.into_os_string());

    let host = fixture();
    let (stream, peer) = UnixStream::pair().unwrap();
    let daemon_host = Arc::clone(&host);
    let daemon = thread::spawn(move || super::serve_fixture_user(peer, USER, daemon_host));
    let mut client = ControlClient::from_stream(stream).unwrap();
    // As the other computer's window names the device's own login.
    let account = Account {
        provider: Provider::Claude,
        home: AccountHome::SystemAt { path: home.clone() },
    };
    let conflict = |outcome: probe::Outcome| match outcome {
        probe::Outcome::Answered {
            identity: Some(identity),
            ..
        } => {
            assert_eq!(identity.email.as_deref(), Some("me@example.test"));
            identity.disputed_by
        }
        outcome => panic!("the account was not read: {outcome:?}"),
    };
    let check = |client: &mut ControlClient, sign_in| {
        client.account_check(AccountCheck {
            id: account.id(),
            home: Some(home.clone()),
            force: true,
            sign_in,
        })
    };
    let other = Some("other@example.test".to_owned());

    for sign_in in [SignIn::Unknown, SignIn::Possible] {
        let checked = check(&mut client, sign_in).unwrap().unwrap();
        assert_eq!(conflict(checked.into_outcome()), other, "{sign_in:?}");
    }
    // Nor does a window that can't say whether a sign-in finished settle it.
    for operation in [
        Operation::AccountProbe {
            account: account.clone(),
            force: true,
        },
        Operation::AccountProbeAfterLogin {
            account: account.clone(),
        },
    ] {
        let Reply::AccountProbe(value) = client.device_operation(operation).unwrap() else {
            panic!("the device did not return account usage");
        };
        assert_eq!(conflict(serde_json::from_value(value).unwrap()), other);
    }
    for sign_in in [SignIn::Finished, SignIn::Unknown] {
        let checked = check(&mut client, sign_in).unwrap().unwrap();
        assert_eq!(conflict(checked.into_outcome()), None, "{sign_in:?}");
    }

    host.client_standing()
        .lock()
        .agent_clients
        .insert(USER, Lineage(TerminalId::new()));
    assert!(matches!(
        check(&mut client, SignIn::Finished),
        Err(ControlError::Remote {
            code: ProtocolErrorCode::PermissionDenied,
            ..
        })
    ));
    drop(client);
    daemon.join().unwrap();
}

#[test]
fn routing_usage_allows_shutdown_preflight_while_the_provider_is_waiting() {
    exercise_routing_usage(
        "routing_usage_allows_shutdown_preflight_while_the_provider_is_waiting",
        false,
    );
}

#[test]
fn shutdown_cancels_a_stalled_device_routing_read() {
    exercise_routing_usage("shutdown_cancels_a_stalled_device_routing_read", true);
}

fn exercise_routing_usage(test: &str, shutdown: bool) {
    use crate::{
        account::{Account, probe},
        agent::Provider,
        host::fixture_test,
        process::CommandSpec,
        terminal_ipc::{
            ClientEnvelope, FrameCodec, MAX_FRAME_BYTES, PROTOCOL_VERSION, SHUTDOWN_VERSION,
            ServerEnvelope, ShutdownOperation,
            capabilities::Capabilities,
            named::{Frame, NamedEnvelope, Operation as _, RoutingUsage},
            read_frame, write_frame,
        },
    };
    use std::{
        fs,
        io::Write,
        os::unix::{fs::PermissionsExt, net::UnixStream},
        thread,
    };

    const ROOT: &str = "CAGENTS_TEST_ROUTING_USAGE_ROOT";
    let Some(root) = std::env::var_os(ROOT).map(PathBuf::from) else {
        let directory = fixture_test::root("routing-usage-gate-", &std::env::temp_dir());
        let root = directory.path();
        let name = format!("{}::{test}", module_path!());
        let name = fixture_test::libtest_name(&name);
        let command = fixture_test::exact(CommandSpec::new(std::env::current_exe().unwrap()), name);
        let command = fixture_test::retain_env(command, fixture_test::DELEGATED_ENV);
        let command = fixture_test::private_paths(command, root, &root.join("run"))
            .env(ROOT, root)
            .env("CODEX_HOME", root.join("codex"))
            .env("CLAUDE_CONFIG_DIR", root.join("claude"))
            .timeout(Duration::from_secs(20));
        fixture_test::run(&command);
        return;
    };

    let bin = root.join("bin");
    let home = root.join("codex");
    fs::create_dir(&bin).unwrap();
    fs::create_dir(&home).unwrap();
    fs::write(root.join(".cagents-fixture-root"), "").unwrap();
    let program = bin.join("codex");
    fs::write(&program, r#"#!/bin/sh
test -f "$CAGENTS_TEST_ROUTING_USAGE_ROOT/.cagents-fixture-root" &&
    test "$CODEX_HOME" = "$CAGENTS_TEST_ROUTING_USAGE_ROOT/codex" || exit 2
while IFS= read -r line; do
    case "$line" in
        *'"method":"initialize"'*) printf '%s\n' '{"id":1,"result":{}}' ;;
        *'"method":"account/read"'*) printf '%s\n' '{"id":2,"result":{"account":{"type":"chatgpt","email":"fixture@example.test","planType":"plus"}}}' ;;
        *'"method":"account/rateLimits/read"'*)
            : > "$CODEX_HOME/entered"
            IFS= read -r release < "$CODEX_HOME/release"
            printf '%s\n' '{"id":3,"result":{"ordinaryUsageAllowed":true}}' ;;
        *'"method":"model/list"'*) printf '%s\n' '{"id":4,"result":{"data":[]}}' ;;
        *'"method":"config/read"'*) printf '%s\n' '{"id":5,"result":{}}' ;;
    esac
done
"#).unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
    probe::set_fixture_search_path(bin.into_os_string());

    let fifo = home.join("release");
    let path = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: the terminated path is inside the fixture and lives through the call.
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    let mut release = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(fifo)
        .unwrap();

    let host = fixture();
    const OPERATOR: u64 = 3;
    host.lock().unwrap().register_client(OPERATOR);
    let proof = host.lock().unwrap().proof().clone();
    let (mut stream, peer) = UnixStream::pair().unwrap();
    stream
        .set_read_timeout(Some(super::HANDSHAKE_TIMEOUT))
        .unwrap();
    let daemon = Arc::clone(&host);
    let server = thread::spawn(move || super::serve_fixture_user(peer, USER, daemon));
    let connect = ClientEnvelope {
        version: PROTOCOL_VERSION,
        request_id: 1,
        proof: None,
        request: ClientRequest::Connect {
            expected_host: Some(proof.clone()),
            resume: Vec::new(),
        },
    };
    write_frame(&mut stream, &Capabilities::supported().with_frame(connect)).unwrap();
    read_frame::<ServerEnvelope>(&mut stream).unwrap().unwrap();
    let account = Account::system(Provider::Codex);
    let request = NamedEnvelope::new(
        PROTOCOL_VERSION,
        2,
        proof,
        RoutingUsage::CAPABILITY,
        RoutingUsage {
            id: account.id(),
            home: Some(home.clone()),
        },
    )
    .unwrap();
    write_frame(&mut stream, &request.wire()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(4);
    let entered = home.join("entered");
    while !entered.exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        entered.exists(),
        "the provider did not reach its usage read"
    );
    let request_shutdown = |operation| {
        process_request(
            &host,
            OPERATOR,
            ClientRequest::ShutdownV1 {
                version: SHUTDOWN_VERSION,
                operation,
            },
        )
        .unwrap()
    };
    let (ServerResponse::ShutdownPreflight(preflight), _, _) =
        request_shutdown(ShutdownOperation::Preflight)
    else {
        panic!("shutdown preflight was refused");
    };
    if shutdown {
        stream
            .set_read_timeout(Some(Duration::from_secs(4)))
            .unwrap();
        let (_, _, accepted) = request_shutdown(ShutdownOperation::Confirm {
            capability: preflight.capability,
        });
        assert!(accepted);
    } else {
        release.write_all(b"continue\n").unwrap();
    }
    let reply = FrameCodec::new(MAX_FRAME_BYTES)
        .read_decoding(&mut stream, Frame::<ServerEnvelope>::decode)
        .unwrap()
        .unwrap();
    drop(stream);
    server.join().unwrap();
    if shutdown {
        assert!(matches!(reply, Frame::Baseline(ServerEnvelope {
            request_id: Some(2),
            message: crate::terminal_ipc::ServerMessage::Error(error),
            ..
        }) if error.code == ProtocolErrorCode::DaemonShutdownCommitted));
        return;
    }
    let Frame::Named(reply) = reply else {
        panic!("routing usage was refused")
    };
    let outcome =
        serde_json::from_str::<probe::Outcome>(&reply.decode_payload::<String>().unwrap()).unwrap();
    assert!(matches!(outcome, probe::Outcome::Answered { .. }));
}

#[test]
fn accounts_history_refuses_a_request_without_negotiation() {
    use crate::terminal_ipc::{
        ClientEnvelope, PROTOCOL_VERSION, ServerEnvelope, ServerMessage,
        named::{AccountsHistory, NamedEnvelope, Operation as _},
        read_frame, write_frame,
    };
    use std::{os::unix::net::UnixStream, thread};

    let host = fixture();
    let proof = host.lock().unwrap().proof().clone();
    let (mut stream, peer) = UnixStream::pair().unwrap();
    stream
        .set_read_timeout(Some(super::HANDSHAKE_TIMEOUT))
        .unwrap();
    let daemon = thread::spawn(move || super::serve_fixture_user(peer, USER, host));
    write_frame(
        &mut stream,
        &ClientEnvelope {
            version: PROTOCOL_VERSION,
            request_id: 1,
            proof: None,
            request: ClientRequest::Connect {
                expected_host: Some(proof.clone()),
                resume: Vec::new(),
            },
        },
    )
    .unwrap();
    let connected: ServerEnvelope = read_frame(&mut stream).unwrap().unwrap();
    assert!(matches!(
        connected.message,
        ServerMessage::Response {
            response: ServerResponse::Connected { .. }
        }
    ));
    let request = NamedEnvelope::new(
        PROTOCOL_VERSION,
        2,
        proof,
        AccountsHistory::CAPABILITY,
        AccountsHistory,
    )
    .unwrap();
    write_frame(&mut stream, &request.wire()).unwrap();
    let refusal: ServerEnvelope = read_frame(&mut stream).unwrap().unwrap();
    assert_eq!(refusal.request_id, Some(2));
    assert!(matches!(
        refusal.message,
        ServerMessage::Error(error) if error.code == ProtocolErrorCode::InvalidRequest
            && error.message.contains("did not negotiate")
    ));
    drop(stream);
    daemon.join().unwrap();
}

/// A new chat's account is chosen only for a connection that negotiated the
/// route; any other is refused, and its caller starts the chat on the
/// draft's own account. With no other account to choose, that is the answer.
#[test]
fn chat_account_route_answers_only_a_negotiated_connection() {
    use crate::{
        account::Account,
        agent::Provider,
        commands::RoutingReason,
        control::ControlClient,
        host::fixture_test,
        process::CommandSpec,
        terminal_ipc::{
            ClientEnvelope, PROTOCOL_VERSION, ServerEnvelope, ServerMessage,
            named::{ChatAccountRoute, NamedEnvelope, Operation as _},
            read_frame, write_frame,
        },
    };
    use std::{os::unix::net::UnixStream, thread};

    const ROOT: &str = "CAGENTS_TEST_CHAT_ACCOUNT_ROUTE";
    if std::env::var_os(ROOT).is_none() {
        let directory = fixture_test::root("chat-account-route-", &std::env::temp_dir());
        let root = directory.path();
        let name = fixture_test::libtest_name(concat!(
            module_path!(),
            "::chat_account_route_answers_only_a_negotiated_connection"
        ));
        let command = fixture_test::exact(CommandSpec::new(std::env::current_exe().unwrap()), name);
        let command = fixture_test::retain_env(command, fixture_test::DELEGATED_ENV);
        let command = fixture_test::private_paths(command, root, &root.join("run"))
            .env(ROOT, root)
            .env("CODEX_HOME", root.join("codex"))
            .timeout(Duration::from_secs(15));
        fixture_test::run(&command);
        return;
    }

    let host = fixture();
    let proof = host.lock().unwrap().proof().clone();
    let account = Account::system(Provider::Codex);
    let request = |chat| ChatAccountRoute {
        chat,
        provider: Provider::Codex,
        repository: None,
        preferred: account.id(),
        model: None,
        reasoning_effort: None,
    };

    let (mut stream, peer) = UnixStream::pair().unwrap();
    stream
        .set_read_timeout(Some(super::HANDSHAKE_TIMEOUT))
        .unwrap();
    let daemon_host = Arc::clone(&host);
    let daemon = thread::spawn(move || super::serve_fixture_user(peer, USER, daemon_host));
    write_frame(
        &mut stream,
        &ClientEnvelope {
            version: PROTOCOL_VERSION,
            request_id: 1,
            proof: None,
            request: ClientRequest::Connect {
                expected_host: Some(proof.clone()),
                resume: Vec::new(),
            },
        },
    )
    .unwrap();
    read_frame::<ServerEnvelope>(&mut stream).unwrap().unwrap();
    let unnegotiated = NamedEnvelope::new(
        PROTOCOL_VERSION,
        2,
        proof,
        ChatAccountRoute::CAPABILITY,
        request(TerminalId::new()),
    )
    .unwrap();
    write_frame(&mut stream, &unnegotiated.wire()).unwrap();
    let refusal: ServerEnvelope = read_frame(&mut stream).unwrap().unwrap();
    assert!(matches!(
        refusal.message,
        ServerMessage::Error(error) if error.code == ProtocolErrorCode::InvalidRequest
            && error.message.contains("did not negotiate")
    ));
    drop(stream);
    daemon.join().unwrap();
    assert_eq!(
        host.account_reservations().lock().unwrap().len(),
        0,
        "a refused route reserves nothing"
    );

    let (stream, peer) = UnixStream::pair().unwrap();
    let daemon_host = Arc::clone(&host);
    let daemon = thread::spawn(move || super::serve_fixture_user(peer, USER, daemon_host));
    let mut client = ControlClient::from_stream(stream).unwrap();
    let routed = client
        .chat_account_route(request(TerminalId::new()))
        .unwrap()
        .expect("a negotiated connection is answered");
    assert_eq!(routed.account, account.id());
    assert!(matches!(routed.reason, RoutingReason::SelectedAccount));
    assert_eq!(host.account_reservations().lock().unwrap().len(), 1);
    drop(client);
    daemon.join().unwrap();
}

#[test]
fn a_conversation_that_waits_for_no_usage_has_nothing_to_change() {
    use crate::{
        control::{ControlClient, ControlError},
        terminal_ipc::named::{LimitWaitChange, LimitWaits},
    };
    use std::{os::unix::net::UnixStream, thread};

    let root = tempfile::tempdir().unwrap();
    let host = fixture();
    host.lock().unwrap().install_model(
        crate::host::model::Registry::at(&root.path().join("model.sqlite3")).unwrap(),
    );
    let (stream, peer) = UnixStream::pair().unwrap();
    let daemon_host = Arc::clone(&host);
    let daemon = thread::spawn(move || super::serve_fixture_user(peer, USER, daemon_host));
    let mut client = ControlClient::from_stream(stream).unwrap();
    let mut ask = |change| {
        client.limit_waits(LimitWaits {
            chats: vec![TerminalId::new()],
            change,
        })
    };
    assert!(ask(None).unwrap().unwrap().waits.is_empty());
    for change in [
        LimitWaitChange::Stop,
        LimitWaitChange::Again,
        LimitWaitChange::Start,
    ] {
        let answer = ask(Some(change));
        assert!(
            matches!(
                answer,
                Err(ControlError::Remote {
                    code: ProtocolErrorCode::InvalidRequest,
                    ..
                })
            ),
            "{answer:?}"
        );
    }
    drop(client);
    daemon.join().unwrap();
}

#[test]
fn terminal_transcript_path_comes_from_the_negotiated_daemon() {
    use crate::terminal_ipc::{
        ClientEnvelope, FrameCodec, MAX_FRAME_BYTES, ServerEnvelope, ServerMessage,
        capabilities::Capabilities,
        named::{Frame, NamedEnvelope, Operation, PrepareTerminalTranscript},
        read_frame, write_frame,
    };
    use std::{os::unix::net::UnixStream, thread};

    let host = fixture();
    let proof = host.lock().unwrap().proof().clone();
    let terminal = TerminalId::new();
    for (client, negotiated) in [(11, false), (12, true)] {
        let (mut stream, peer) = UnixStream::pair().unwrap();
        stream
            .set_read_timeout(Some(super::HANDSHAKE_TIMEOUT))
            .unwrap();
        let daemon = Arc::clone(&host);
        let server = thread::spawn(move || super::serve(peer, client, daemon));
        let connect = ClientEnvelope {
            version: crate::terminal_ipc::PROTOCOL_VERSION,
            request_id: 1,
            proof: None,
            request: ClientRequest::Connect {
                expected_host: Some(proof.clone()),
                resume: Vec::new(),
            },
        };
        if negotiated {
            write_frame(&mut stream, &Capabilities::supported().with_frame(connect)).unwrap();
        } else {
            write_frame(&mut stream, &connect).unwrap();
        }
        let connected: ServerEnvelope = read_frame(&mut stream).unwrap().unwrap();
        let request = NamedEnvelope::new(
            connected.version,
            2,
            proof.clone(),
            PrepareTerminalTranscript::CAPABILITY,
            PrepareTerminalTranscript {
                terminal,
                pending_pane: None,
            },
        )
        .unwrap();
        write_frame(&mut stream, &request.wire()).unwrap();
        let reply = FrameCodec::new(MAX_FRAME_BYTES)
            .read_decoding(&mut stream, Frame::<ServerEnvelope>::decode)
            .unwrap()
            .unwrap();
        match reply {
            Frame::Named(reply) if negotiated => {
                assert_eq!(reply.request_id, 2);
                assert_eq!(reply.proof, proof);
                assert_eq!(
                    reply.capability(),
                    Some(PrepareTerminalTranscript::CAPABILITY)
                );
                assert_eq!(
                    reply.decode_payload::<Option<PathBuf>>().unwrap(),
                    crate::terminal::transcript_path(terminal)
                );
            }
            Frame::Baseline(refusal) if !negotiated => {
                assert_eq!(refusal.request_id, Some(2));
                assert!(matches!(
                    refusal.message,
                    ServerMessage::Error(error) if error.code == ProtocolErrorCode::InvalidRequest
                ));
            }
            _ => panic!("the transcript path reply did not match negotiation {negotiated}"),
        }
        drop(stream);
        server.join().unwrap();
    }
}

#[test]
fn a_project_open_withdrawn_while_it_waits_for_the_registry_is_not_applied() {
    use crate::terminal_ipc::{
        ClientEnvelope, ServerEnvelope, ServerMessage, read_frame, write_frame,
    };
    use crate::{model::ProjectKind, workspace_model::ModelEdit};
    use std::{os::unix::net::UnixStream, thread};

    let root = tempfile::tempdir().unwrap();
    let host = fixture();
    host.lock().unwrap().install_model(
        crate::host::model::Registry::at(&root.path().join("model.sqlite3")).unwrap(),
    );
    let proof = host.lock().unwrap().proof().clone();
    for (client, withdraw) in [(11, true), (12, false)] {
        let repository = root.path().join(format!("project-{client}"));
        let (mut stream, peer) = UnixStream::pair().unwrap();
        stream
            .set_read_timeout(Some(super::HANDSHAKE_TIMEOUT))
            .unwrap();
        let daemon = Arc::clone(&host);
        let server = thread::spawn(move || super::serve(peer, client, daemon));
        let envelope = |request_id, proof, request| ClientEnvelope {
            version: crate::terminal_ipc::PROTOCOL_VERSION,
            request_id,
            proof,
            request,
        };
        write_frame(
            &mut stream,
            &envelope(
                1,
                None,
                ClientRequest::Connect {
                    expected_host: Some(proof.clone()),
                    resume: Vec::new(),
                },
            ),
        )
        .unwrap();
        let _: ServerEnvelope = read_frame(&mut stream).unwrap().unwrap();
        // The registry is busy with other work, so the open waits for it
        // after the daemon has admitted it.
        let writer = super::super::workspace::writer(&host).unwrap();
        let busy = writer.lock().unwrap();
        write_frame(
            &mut stream,
            &envelope(
                2,
                Some(proof.clone()),
                ClientRequest::ApplyWorkspaceEdit {
                    edit: ModelEdit::OpenProject {
                        repository: repository.clone(),
                        name: "Project".into(),
                        kind: ProjectKind::Folder,
                    },
                },
            ),
        )
        .unwrap();
        if withdraw {
            // As a window does when its user cancels the open.
            stream.shutdown(std::net::Shutdown::Both).unwrap();
        }
        drop(busy);
        if !withdraw {
            let reply: ServerEnvelope = read_frame(&mut stream).unwrap().unwrap();
            assert_eq!(reply.request_id, Some(2));
            assert!(
                !matches!(reply.message, ServerMessage::Error(_)),
                "{:?}",
                reply.message
            );
        }
        drop(stream);
        server.join().unwrap();
        let opened = writer
            .lock()
            .unwrap()
            .model()
            .unwrap()
            .projects
            .iter()
            .any(|project| project.repository == repository);
        assert_eq!(opened, !withdraw, "withdrawn: {withdraw}");
    }
}

fn invalid_removal(root: &Path) -> ClientRequest {
    let source = GitHubRepoKey::new("github.com", None, "fixture", "repository").unwrap();
    ClientRequest::DeviceOperation {
        operation: crate::device_service::Operation::RemoveMergedWorktree {
            request: RemovalRequest {
                repository: root.join("repository"),
                path: root.join("worktree"),
                branch: "feature".into(),
                // Whatever an older window names, nothing is read or removed.
                head_oid: "not-an-object-id".into(),
                source_repository: source.clone(),
                pull_request: PullRequestKey {
                    repository: source,
                    number: 1,
                },
            },
        },
    }
}

#[test]
fn authenticated_agent_cannot_prepare_merged_worktree_removal() {
    let root = tempfile::tempdir().unwrap();
    let host = fixture();
    let error = process_request(&host, AGENT, invalid_removal(root.path()))
        .expect_err("agent admission must run before the early removal branch");
    assert_eq!(error.code, ProtocolErrorCode::PermissionDenied);
    assert!(!root.path().join("repository").exists());
    assert!(!root.path().join("worktree").exists());
}

#[test]
fn user_invalid_merged_worktree_removal_keeps_its_inert_response() {
    let root = tempfile::tempdir().unwrap();
    let host = fixture();
    let (response, extras, shutdown) =
        process_request(&host, USER, invalid_removal(root.path())).unwrap();
    assert!(matches!(
        response,
        ServerResponse::DeviceOperation {
            reply: crate::device_service::Reply::MergedWorktreeRemoved(None)
        }
    ));
    assert!(extras.is_empty());
    assert!(!shutdown);
    assert!(!root.path().join("repository").exists());
    assert!(!root.path().join("worktree").exists());
}

#[test]
fn worktree_sessions_close_in_one_user_request_without_attaching() {
    use crate::device_service::{Operation, Reply, SessionCloseScope};

    let root = tempfile::tempdir().unwrap();
    let worktree = root.path().join("worktree");
    let other = root.path().join("other");
    std::fs::create_dir(&worktree).unwrap();
    std::fs::create_dir(&other).unwrap();
    let host = fixture();
    host.lock().unwrap().install_model(
        crate::host::model::Registry::at(&root.path().join("model.sqlite3")).unwrap(),
    );
    let first = spawn(&host, &worktree).id;
    let second = spawn(&host, &worktree).id;
    let kept = spawn(&host, &other).id;
    const UNATTACHED: u64 = 3;
    host.lock().unwrap().register_client(UNATTACHED);
    let request = ClientRequest::DeviceOperation {
        operation: Operation::CloseSessions(SessionCloseScope::Worktree {
            path: worktree.clone(),
        }),
    };
    let refused = process_request(&host, AGENT, request.clone()).unwrap_err();
    assert_eq!(refused.code, ProtocolErrorCode::PermissionDenied);
    let inventory = || {
        let state = host.lock().unwrap();
        [first, second, kept].map(|id| state.terminals.contains_key(&id))
    };
    assert_eq!(inventory(), [true, true, true]);
    for _ in 0..2 {
        let (response, _, _) = process_request(&host, UNATTACHED, request.clone()).unwrap();
        assert!(matches!(
            response,
            ServerResponse::DeviceOperation {
                reply: Reply::SessionsClosed(None),
            }
        ));
        assert_eq!(inventory(), [false, false, true]);
    }
    let worker = host.lock().unwrap().terminals[&kept].handle.clone();
    worker.shutdown().unwrap();
}

/// Closing a worktree's sessions handles one request inside another. An
/// unoptimized build reserves stack for every local of every match arm in a
/// function, so while the arms were part of the dispatcher, this took more
/// than half of a thread's 2 MB before doing any work.
#[test]
fn a_request_inside_another_fits_a_small_stack() {
    use crate::device_service::SessionCloseScope;

    let root = tempfile::tempdir().unwrap();
    let host = fixture();
    host.lock().unwrap().install_model(
        crate::host::model::Registry::at(&root.path().join("model.sqlite3")).unwrap(),
    );
    let session = spawn(&host, root.path()).id;
    let request = ClientRequest::DeviceOperation {
        operation: Operation::CloseSessions(SessionCloseScope::Worktree {
            path: root.path().into(),
        }),
    };
    std::thread::scope(|scope| {
        let (response, _, _) = std::thread::Builder::new()
            .name("a dispatcher's frame grew; move its arms' locals out".into())
            .stack_size(768 * 1024)
            .spawn_scoped(scope, || process_request(&host, USER, request))
            .unwrap()
            .join()
            .unwrap()
            .unwrap();
        assert!(matches!(
            response,
            ServerResponse::DeviceOperation {
                reply: Reply::SessionsClosed(None),
            }
        ));
    });
    assert!(!host.lock().unwrap().terminals.contains_key(&session));
}

fn spawn(host: &SharedHost, cwd: &Path) -> crate::model::TerminalSession {
    spawn_with_recipe(host, USER, cat_in(cwd)).unwrap()
}

fn cat_in(cwd: &Path) -> LaunchRecipe {
    let mut recipe = LaunchRecipe::shell(cwd.to_owned()).unwrap();
    recipe.program = "/bin/cat".into();
    recipe
}

fn spawn_with_recipe(
    host: &SharedHost,
    client_id: u64,
    recipe: LaunchRecipe,
) -> Result<crate::model::TerminalSession, super::ProtocolError> {
    use crate::model::{TerminalContinuity, TerminalSession};
    let session = TerminalSession {
        id: TerminalId::new(),
        launch: recipe.clone(),
        transcript_path: None,
        resume_hint: None,
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        continuity: TerminalContinuity::RelaunchAvailable {
            recipe,
            last_exit: None,
        },
    };
    process_request(
        host,
        client_id,
        ClientRequest::Spawn {
            session: session.clone(),
            options: Default::default(),
        },
    )?;
    Ok(session)
}

fn worktree_fixture(root: &Path) -> (SharedHost, PathBuf, PathBuf) {
    let root = root.canonicalize().unwrap();
    let path = root.join(".worktrees/feature");
    for args in [
        &["init", "-q", "-b", "main"][..],
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "initial",
        ],
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "feature",
            ".worktrees/feature",
        ],
    ] {
        let output = std::process::Command::new("git")
            .current_dir(&root)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let host = fixture();
    host.lock()
        .unwrap()
        .install_model(crate::host::model::Registry::at(&root.join("model.sqlite3")).unwrap());
    (host, root, path)
}

fn remove_request(root: &Path, close_sessions: bool) -> ClientRequest {
    let name = "feature".into();
    ClientRequest::DeviceOperation {
        operation: Operation::Git {
            root: root.into(),
            operation: if close_sessions {
                GitOperation::CloseAndRemoveWorktree { name }
            } else {
                GitOperation::RemoveWorktree { name }
            },
        },
    }
}

fn wait_until(mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !ready() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for the fixture"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn device_removal_refuses_a_launch_during_the_final_census() {
    let test = std::thread::current();
    let Some(_git) = crate::repository::isolated_git_test(test.name().unwrap()) else {
        return;
    };
    let directory = crate::repository::retained_managed_fixture_directory();
    let (host, root, worktree) = worktree_fixture(directory.path());
    let request = remove_request(&root, true);
    let denied = process_request(&host, AGENT, request.clone()).unwrap_err();
    assert_eq!(denied.code, ProtocolErrorCode::PermissionDenied);
    assert!(worktree.is_dir());

    const SECOND_WINDOW: u64 = 3;
    host.lock().unwrap().register_client(SECOND_WINDOW);
    let closing = spawn(&host, &worktree).id;
    let probes = Arc::clone(host.agent_probes());
    std::thread::scope(|scope| {
        // A provider observation admitted before the reservation keeps Git
        // waiting after the hosted terminal has settled.
        let probe = probes.admit(crate::host::activity::Probe {
            working_directory: worktree.clone(),
            environment: Default::default(),
            unset: Default::default(),
        });
        let removing = scope.spawn(|| process_request(&host, USER, request));
        wait_until(|| !host.lock().unwrap().terminals.contains_key(&closing));
        let error = spawn_with_recipe(&host, SECOND_WINDOW, cat_in(&worktree))
            .expect_err("the second window's launch must be refused during removal");
        assert!(
            error.retryable && error.message.contains("worktree is being removed"),
            "{error:?}"
        );
        drop(probe);
        assert!(matches!(
            removing.join().unwrap().unwrap().0,
            ServerResponse::DeviceOperation {
                reply: Reply::Text(_)
            }
        ));
    });
    assert!(!worktree.exists());
    assert!(
        host.lock()
            .unwrap()
            .worktree_removals
            .lock()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn device_removal_preserves_an_outside_terminal_with_a_moved_or_stale_directory() {
    let test = std::thread::current();
    let Some(_git) = crate::repository::isolated_git_test(test.name().unwrap()) else {
        return;
    };
    let directory = crate::repository::retained_managed_fixture_directory();
    let (host, root, worktree) = worktree_fixture(directory.path());
    let moved = root.join("moved");
    let mut recipe = cat_in(&root);
    recipe.program = "/bin/sh".into();
    recipe.arguments = vec![
        "-c".into(),
        r#"cd "$1" && touch "$2" && read -r line &&
           cd "$3" && printf '\033]7;file://localhost%s\033\\' "$1" && read -r line &&
           printf '\033]7;file://localhost%s\033\\' "$PWD" && exec /bin/cat"#
            .into(),
        "sh".into(),
        worktree.to_str().unwrap().into(),
        moved.to_str().unwrap().into(),
        root.to_str().unwrap().into(),
    ];
    let id = spawn_with_recipe(&host, USER, recipe).unwrap().id;
    wait_until(|| moved.exists());
    let error = process_request(&host, USER, remove_request(&root, true)).unwrap_err();
    assert!(error.message.contains("using this worktree"), "{error:?}");
    assert!(worktree.is_dir());
    assert!(host.lock().unwrap().terminals.contains_key(&id));

    let enter = || {
        process_request(
            &host,
            USER,
            ClientRequest::Input {
                terminal_id: id,
                bytes: vec![b'\n'],
            },
        )
        .unwrap();
    };
    enter();
    wait_until(|| host.lock().unwrap().terminals[&id].current_directory() == worktree);

    for (close_sessions, refusal) in [
        (false, "A terminal is running in this worktree"),
        (true, "is working in this worktree"),
    ] {
        let error =
            process_request(&host, USER, remove_request(&root, close_sessions)).unwrap_err();
        assert!(error.message.contains(refusal), "{error:?}");
        assert!(worktree.is_dir());
        assert!(host.lock().unwrap().terminals.contains_key(&id));
    }
    enter();
    wait_until(|| host.lock().unwrap().terminals[&id].current_directory() == root);

    let inside = spawn(&host, &worktree).id;
    let draft = worktree.join("untracked.txt");
    std::fs::write(&draft, "keep this").unwrap();
    let error = process_request(&host, USER, remove_request(&root, true)).unwrap_err();
    assert!(
        error.message.contains("uncommitted or untracked"),
        "{error:?}"
    );
    assert!(host.lock().unwrap().terminals.contains_key(&inside));
    std::fs::remove_file(draft).unwrap();

    let error = process_request(&host, USER, remove_request(&root, false)).unwrap_err();
    assert!(
        error
            .message
            .contains("A terminal is running in this worktree"),
        "{error:?}"
    );
    assert!(worktree.is_dir());
    assert!(host.lock().unwrap().terminals.contains_key(&id));

    process_request(&host, USER, remove_request(&root, true)).unwrap();
    assert!(!worktree.exists());
    let worker = {
        let state = host.lock().unwrap();
        assert!(!state.terminals.contains_key(&inside));
        assert!(state.worktree_removals.lock().unwrap().is_empty());
        state.terminals[&id].handle.clone()
    };
    worker.shutdown().unwrap();
}

/// Windows up to 0.2.19 ask with these and can't confirm losing anything, so
/// they hear the reason before a session closes.
#[test]
fn an_older_window_deletes_no_worktree_with_discarded_files() {
    use crate::{
        control::ControlClient,
        device_service::{
            request_worktree_removal_check_on, request_worktree_removal_on,
            worktree_removal::CheckResult,
        },
        host::work::removal::discards,
    };
    let test = std::thread::current();
    let Some(_git) = crate::repository::isolated_git_test(test.name().unwrap()) else {
        return;
    };
    let directory = crate::repository::retained_managed_fixture_directory();
    let (host, root, worktree) = worktree_fixture(directory.path());
    let (stream, peer) = std::os::unix::net::UnixStream::pair().unwrap();
    let server = {
        let host = Arc::clone(&host);
        std::thread::spawn(move || super::serve_fixture_user(peer, 3, host))
    };
    let mut client = ControlClient::from_stream(stream).unwrap();
    let mut check =
        || request_worktree_removal_check_on(&mut client, root.clone(), "feature".into()).unwrap();
    let legacy_check = || {
        let request = ClientRequest::DeviceOperation {
            operation: Operation::Git {
                root: root.clone(),
                operation: GitOperation::CheckWorktreeRemoval {
                    name: "feature".into(),
                },
            },
        };
        match process_request(&host, USER, request).unwrap().0 {
            ServerResponse::DeviceOperation {
                reply: Reply::Text(refusal),
            } => refusal,
            other => panic!("{other:?}"),
        }
    };
    assert_eq!(legacy_check(), "");
    let CheckResult::Removable(Some(checkout)) = check() else {
        panic!("a clean worktree can go");
    };

    discards::leave(&root.join(".git/worktrees/feature"), &worktree, "one");
    let error = process_request(&host, USER, remove_request(&root, false)).unwrap_err();
    assert!(error.message.contains("1 discarded file"), "{error:?}");
    let session = spawn(&host, &worktree).id;
    let told = |refusal: &str| {
        for part in [
            "draft",
            "update cagents",
            "`cagents work rm` with `--discard`",
        ] {
            assert!(refusal.contains(part), "{refusal}");
        }
        assert!(worktree.is_dir());
        assert!(host.lock().unwrap().terminals.contains_key(&session));
    };
    told(&legacy_check());
    let CheckResult::Refused(refusal) = check() else {
        panic!("it keeps a discarded file");
    };
    told(&refusal);
    let error = process_request(&host, USER, remove_request(&root, true)).unwrap_err();
    told(&error.message);
    let error = request_worktree_removal_on(
        &mut client,
        root.clone(),
        "feature".into(),
        Some(checkout),
        true,
    )
    .unwrap_err();
    told(&error);

    let worker = host.lock().unwrap().terminals[&session].handle.clone();
    worker.shutdown().unwrap();
    drop(client);
    server.join().unwrap();
}

#[test]
fn project_close_honors_the_device_windows_saved_ownership() {
    use crate::{
        device_service::{Reply, SessionCloseScope},
        model::{
            CardId, CardKind, CardState, ChannelId, Existence, ProjectChannel, ProjectId,
            ProjectKind, ProjectState, WorkspaceState,
        },
        persistence::{SnapshotBase, StateStore},
        workspace_model::ModelEdit,
    };

    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let project = root.join("project");
    let other = root.join("other");
    std::fs::create_dir(&project).unwrap();
    std::fs::create_dir(&other).unwrap();
    let host = fixture();
    host.lock()
        .unwrap()
        .install_model(crate::host::model::Registry::at(&root.join("model.sqlite3")).unwrap());
    process_request(
        &host,
        USER,
        ClientRequest::ApplyWorkspaceEdit {
            edit: ModelEdit::OpenProject {
                repository: project.clone(),
                name: "Project".into(),
                kind: ProjectKind::Folder,
            },
        },
    )
    .unwrap();

    let owned = spawn(&host, &project);
    let protected = spawn(&host, &project);
    let path = root.join("device-window.sqlite3");
    let store = StateStore::open(&path, BootId::new("device-request-boot")).unwrap();
    let foreign = ProjectId::new();
    store
        .save_project(&ProjectState {
            id: foreign,
            generation: 0,
            name: "Other".into(),
            repository: other,
            kind: ProjectKind::Folder,
            existence: Existence::Open,
        })
        .unwrap();
    let card = CardId::new();
    let workspace = WorkspaceState {
        cards: vec![CardState {
            id: card,
            generation: 0,
            title: "Filed under Other".into(),
            width_fraction: 1.0,
            existence: Existence::Open,
            kind: CardKind::Terminal(protected.clone()),
        }]
        .into(),
        channels: vec![ProjectChannel {
            title_source: Default::default(),
            id: ChannelId::new(),
            project_id: foreign,
            title: "Other project".into(),
            ordinal: 0,
            shared: false,
            cards: vec![card],
            focused: Some(card),
            checkout: None,
        }],
        ..Default::default()
    };
    store
        .save_workspace(
            &workspace,
            SnapshotBase {
                workspace: 0,
                cards: &Default::default(),
            },
        )
        .unwrap();
    let close = |only_if_closed| {
        super::project_sessions::close(
            &host,
            USER,
            SessionCloseScope::Project {
                repository: project.clone(),
                kind: ProjectKind::Folder,
                roots: vec![project.clone()],
                ownership: Default::default(),
                only_if_closed,
            },
            || Ok(vec![path.clone()]),
        )
    };
    assert!(close(true).unwrap_err().message.contains("reopened"));
    assert!(host.lock().unwrap().terminals.contains_key(&owned.id));

    let Reply::SessionsClosed(Some(closure)) = close(false).unwrap() else {
        panic!("expected the merged ownership to be returned to the window");
    };
    assert!(closure.ownership.protected.contains(&protected.id));
    let worker = {
        let state = host.lock().unwrap();
        assert!(!state.terminals.contains_key(&owned.id));
        state.terminals[&protected.id].handle.clone()
    };
    worker.shutdown().unwrap();
}

/// The window can't read the device's disk, so the answer names the worktree.
#[test]
fn project_close_keeps_the_worktree_of_a_missing_repository() {
    use crate::{
        device_service::{Reply, SessionCloseScope},
        model::ProjectKind,
        workspace_model::ModelEdit,
    };

    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let project = root.join("project");
    let worktree = project.join("other-fix");
    let gone = root.join("other/.git");
    std::fs::create_dir_all(&worktree).unwrap();
    std::fs::write(
        worktree.join(".git"),
        format!("gitdir: {}\n", gone.join("worktrees/other-fix").display()),
    )
    .unwrap();
    let host = fixture();
    let model = root.join("model.sqlite3");
    host.lock()
        .unwrap()
        .install_model(crate::host::model::Registry::at(&model).unwrap());
    process_request(
        &host,
        USER,
        ClientRequest::ApplyWorkspaceEdit {
            edit: ModelEdit::OpenProject {
                repository: gone,
                name: "Other".into(),
                kind: ProjectKind::Git,
            },
        },
    )
    .unwrap();
    let owned = spawn(&host, &project);
    let other = spawn(&host, &worktree);

    let reply = super::project_sessions::close(
        &host,
        USER,
        SessionCloseScope::Project {
            repository: project.clone(),
            kind: ProjectKind::Folder,
            roots: vec![project.clone()],
            ownership: Default::default(),
            only_if_closed: false,
        },
        || Ok(Vec::new()),
    )
    .unwrap();
    let Reply::SessionsClosed(Some(closure)) = reply else {
        panic!("expected the scope to be returned to the window");
    };
    let worker = {
        let state = host.lock().unwrap();
        assert!(!state.terminals.contains_key(&owned.id));
        state.terminals[&other.id].handle.clone()
    };
    worker.shutdown().unwrap();
    std::fs::remove_file(worktree.join(".git")).unwrap();
    assert!(!closure.scope.contains(&worktree));
    assert!(closure.scope.contains(&project));
}

/// The proof reads the device's lease and processes and may end a lost agent's
/// conversation, which only a person's window may ask for.
#[test]
fn authenticated_agent_cannot_ask_the_device_to_prove_a_terminal_gone() {
    use crate::{
        close_proof::CloseProofRequest, model::TerminalSession,
        workspace_model::removal::TerminalCleanupAuthority,
    };
    let host = fixture();
    let session = TerminalSession {
        id: TerminalId::new(),
        launch: LaunchRecipe::shell(PathBuf::from("/")).unwrap(),
        owned_codex_listener: None,
        predecessor: None,
        recovery_origin: None,
        transcript_path: None,
        resume_hint: None,
        continuity: crate::model::TerminalContinuity::Exited {
            last_exit: crate::model::TerminalExit {
                code: Some(0),
                signal: None,
                occurred_at_unix_ms: 1,
            },
        },
    };
    let request = ClientRequest::DeviceOperation {
        operation: Operation::CloseTerminalProof(Box::new(CloseProofRequest {
            session,
            leave: Vec::new(),
            authority: TerminalCleanupAuthority::Local,
        })),
    };
    let error = process_request(&host, AGENT, request).unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::PermissionDenied);
}

fn conversation_history(request: &cagents_conversation_history::wire::Request) -> ClientRequest {
    ClientRequest::DeviceOperation {
        operation: Operation::ConversationHistory(serde_json::to_string(request).unwrap()),
    }
}

fn conversation_reply(response: ServerResponse) -> cagents_conversation_history::wire::Reply {
    let ServerResponse::DeviceOperation {
        reply: Reply::ConversationHistory(reply),
    } = response
    else {
        panic!("not a conversation history reply: {response:?}");
    };
    serde_json::from_str(&reply).unwrap()
}

#[test]
fn a_device_window_lists_the_devices_conversations_and_an_agent_cannot() {
    use cagents_conversation_history::wire::{self, Reply as History, Request};
    let root = tempfile::tempdir().unwrap();
    let host = fixture();
    let open = conversation_history(&Request::Open {
        seeds: Vec::new(),
        check: vec![root.path().to_owned(), root.path().join("gone")],
        resolve: Vec::new(),
    });
    let error = process_request(&host, AGENT, open.clone())
        .expect_err("an agent may not read the device's conversation histories");
    assert_eq!(error.code, ProtocolErrorCode::PermissionDenied);

    let (response, _, _) = process_request(&host, USER, open).unwrap();
    let History::Opened {
        listing,
        total,
        missing,
        ..
    } = conversation_reply(response)
    else {
        panic!("the listing was not opened");
    };
    assert_eq!((total, missing), (0, vec![root.path().join("gone")]));
    let (response, _, _) = process_request(
        &host,
        USER,
        conversation_history(&Request::Close {
            listing: listing.clone(),
        }),
    )
    .unwrap();
    assert!(matches!(conversation_reply(response), History::Closed));
    // A listing the daemon no longer has is said to be out of date.
    let error = process_request(
        &host,
        USER,
        conversation_history(&Request::Read {
            listing,
            from: 0,
            limit: 1,
        }),
    )
    .expect_err("a closed listing was read");
    assert_eq!(error.message, wire::EXPIRED);

    // An agent's listing goes through the account admission an account
    // operation waits for, and still says which folders are gone.
    let (response, _, _) = process_request(
        &host,
        USER,
        conversation_history(&Request::Agent {
            account: crate::account::Account::system(crate::agent::Provider::Antigravity),
            home: None,
            list: false,
            known: vec![("lost".into(), root.path().join("gone"))],
        }),
    )
    .unwrap();
    let History::Agent {
        listed, missing, ..
    } = conversation_reply(response)
    else {
        panic!("the agent's conversations were not answered");
    };
    assert!(listed.is_none());
    assert_eq!(missing, vec![root.path().join("gone")]);
}

/// Changing the checkout after a successful device preflight and before
/// confirmation refuses removal before closing any sessions or touching the
/// replacement checkout; re-preflighting then authorizes removing it.
#[test]
fn bound_device_worktree_removal_leaves_replaced_checkout_and_sessions_untouched() {
    use crate::{
        control::ControlClient,
        device_service::{
            request_worktree_removal_check_on, request_worktree_removal_on,
            worktree_removal::{CheckResult, Request},
        },
        worktree_cleanup::WORKTREE_CHANGED,
    };

    use std::os::unix::net::UnixStream;

    let test = std::thread::current();
    let Some(_git) = crate::repository::isolated_git_test(test.name().unwrap()) else {
        return;
    };
    let directory = crate::repository::retained_managed_fixture_directory();
    let (host, root, worktree) = worktree_fixture(directory.path());
    const CONTROL: u64 = 3;
    const AGENT_CONTROL: u64 = 4;
    let connect = |id: u64| {
        let (client, peer) = UnixStream::pair().unwrap();
        let host = Arc::clone(&host);
        let server = std::thread::spawn(move || super::serve_fixture_user(peer, id, host));
        (ControlClient::from_stream(client).unwrap(), server)
    };
    let (mut client, server) = connect(CONTROL);

    let CheckResult::Removable(Some(original)) =
        request_worktree_removal_check_on(&mut client, root.clone(), "feature".into()).unwrap()
    else {
        panic!("expected bound preflight identity for clean worktree");
    };

    // Replace the checkout at the same path before confirmation and start a
    // live terminal session inside the replacement.
    for args in [
        &["worktree", "move", ".worktrees/feature", ".worktrees/moved"][..],
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "replacement",
            ".worktrees/feature",
        ][..],
    ] {
        let output = std::process::Command::new("git")
            .current_dir(&root)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let replacement_terminal = spawn(&host, &worktree).id;
    assert!(
        host.lock()
            .unwrap()
            .terminals
            .contains_key(&replacement_terminal)
    );

    // An agent connection is refused on both Check and Remove.
    let (mut agent_client, agent_server) = connect(AGENT_CONTROL);
    host.client_standing()
        .lock()
        .agent_clients
        .insert(AGENT_CONTROL, Lineage(TerminalId::new()));
    let check_denied = agent_client
        .device_worktree_removal(Request::Check {
            root: root.clone(),
            name: "feature".into(),
        })
        .unwrap_err();
    assert!(
        matches!(
            check_denied,
            crate::control::ControlError::Remote {
                code: ProtocolErrorCode::PermissionDenied,
                ..
            }
        ),
        "{check_denied:?}"
    );
    let denied = agent_client
        .device_worktree_removal(Request::Remove {
            root: root.clone(),
            name: "feature".into(),
            expected: original.clone(),
            close_sessions: true,
        })
        .unwrap_err();
    assert!(
        matches!(
            denied,
            crate::control::ControlError::Remote {
                code: ProtocolErrorCode::PermissionDenied,
                ..
            }
        ),
        "{denied:?}"
    );
    drop(agent_client);
    agent_server.join().unwrap();

    // Confirmed removal bound to the earlier preflight refuses without
    // closing the replacement's session or deleting the replacement checkout.
    let refusal = request_worktree_removal_on(
        &mut client,
        root.clone(),
        "feature".into(),
        Some(original.clone()),
        true,
    )
    .unwrap_err();
    assert_eq!(refusal, WORKTREE_CHANGED);
    assert!(worktree.is_dir(), "replacement checkout must stay in place");
    assert!(
        root.join(".worktrees/moved").is_dir(),
        "original moved checkout must stay in place"
    );
    assert!(
        host.lock()
            .unwrap()
            .terminals
            .contains_key(&replacement_terminal),
        "sessions inside the replacement checkout must stay running"
    );
    assert!(
        host.lock()
            .unwrap()
            .worktree_removals
            .lock()
            .unwrap()
            .is_empty()
    );

    // Re-preflighting inspects the replacement and returns a fresh identity
    // that closes its session and removes it cleanly.
    let CheckResult::Removable(Some(fresh)) =
        request_worktree_removal_check_on(&mut client, root.clone(), "feature".into()).unwrap()
    else {
        panic!("expected fresh bound preflight identity for replacement worktree");
    };
    assert_ne!(fresh, original);
    request_worktree_removal_on(
        &mut client,
        root.clone(),
        "feature".into(),
        Some(fresh),
        true,
    )
    .unwrap();
    assert!(!worktree.exists());
    assert!(
        !host
            .lock()
            .unwrap()
            .terminals
            .contains_key(&replacement_terminal)
    );
    assert!(
        host.lock()
            .unwrap()
            .worktree_removals
            .lock()
            .unwrap()
            .is_empty()
    );

    drop(client);
    server.join().unwrap();
}

/// An older device daemon without `DeviceWorktreeRemoval` falls back to the
/// legacy check and close-and-remove operations when unbound, while a
/// confirmation that already received a bound identity never downgrades to
/// unbound removal.
#[test]
fn older_device_worktree_removal_falls_back_when_unbound_and_refuses_when_bound() {
    use crate::{
        control::ControlClient,
        device_service::{
            request_worktree_removal_check_on, request_worktree_removal_on,
            worktree_removal::{CheckResult, CheckoutIdentity},
        },
        model::{BootId, HostIncarnation, HostSessionId, HostSessionProof},
        terminal_ipc::{
            ClientEnvelope, ServerEnvelope, ServerMessage, ServerResponse, read_frame, write_frame,
        },
        worktree_cleanup::WORKTREE_CHANGED,
    };

    use std::os::unix::net::UnixStream;

    let (stream, mut daemon) = UnixStream::pair().unwrap();
    let peer = std::thread::spawn(move || {
        let proof = HostSessionProof {
            host_session_id: HostSessionId::new("session"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("incarnation"),
        };
        let connect: ClientEnvelope = read_frame(&mut daemon).unwrap().unwrap();
        // Reply without a capability trailer, as an older device daemon does.
        write_frame(
            &mut daemon,
            &ServerEnvelope {
                version: connect.version,
                request_id: Some(connect.request_id),
                proof: proof.clone(),
                message: ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof: proof.clone(),
                        resumed: Vec::new(),
                    },
                },
            },
        )
        .unwrap();

        // 1. Legacy CheckWorktreeRemoval (removable).
        let check: ClientEnvelope = read_frame(&mut daemon).unwrap().unwrap();
        assert!(matches!(
            check.request,
            ClientRequest::DeviceOperation {
                operation: Operation::Git {
                    operation: GitOperation::CheckWorktreeRemoval { ref name },
                    ..
                }
            } if name == "feature"
        ));
        write_frame(
            &mut daemon,
            &ServerEnvelope {
                version: check.version,
                request_id: Some(check.request_id),
                proof: proof.clone(),
                message: ServerMessage::Response {
                    response: ServerResponse::DeviceOperation {
                        reply: Reply::Text(String::new()),
                    },
                },
            },
        )
        .unwrap();

        // 2. Legacy CheckWorktreeRemoval (refused).
        let refused: ClientEnvelope = read_frame(&mut daemon).unwrap().unwrap();
        assert!(matches!(
            refused.request,
            ClientRequest::DeviceOperation {
                operation: Operation::Git {
                    operation: GitOperation::CheckWorktreeRemoval { ref name },
                    ..
                }
            } if name == "dirty"
        ));
        write_frame(
            &mut daemon,
            &ServerEnvelope {
                version: refused.version,
                request_id: Some(refused.request_id),
                proof: proof.clone(),
                message: ServerMessage::Response {
                    response: ServerResponse::DeviceOperation {
                        reply: Reply::Text("it has uncommitted or untracked changes.".into()),
                    },
                },
            },
        )
        .unwrap();

        // 3. Legacy CloseAndRemoveWorktree when unbound (`expected: None`).
        let remove: ClientEnvelope = read_frame(&mut daemon).unwrap().unwrap();
        assert!(matches!(
            remove.request,
            ClientRequest::DeviceOperation {
                operation: Operation::Git {
                    operation: GitOperation::CloseAndRemoveWorktree { ref name },
                    ..
                }
            } if name == "feature"
        ));
        write_frame(
            &mut daemon,
            &ServerEnvelope {
                version: remove.version,
                request_id: Some(remove.request_id),
                proof,
                message: ServerMessage::Response {
                    response: ServerResponse::DeviceOperation {
                        reply: Reply::Text(String::new()),
                    },
                },
            },
        )
        .unwrap();

        // 4. Bound removal must NOT send any frame to an older daemon.
        let mut eof = [0u8; 1];
        assert_eq!(std::io::Read::read(&mut daemon, &mut eof).unwrap(), 0);
    });

    let mut client = ControlClient::from_stream(stream).unwrap();
    assert_eq!(
        request_worktree_removal_check_on(&mut client, "/repo".into(), "feature".into()).unwrap(),
        CheckResult::Removable(None)
    );
    assert_eq!(
        request_worktree_removal_check_on(&mut client, "/repo".into(), "dirty".into()).unwrap(),
        CheckResult::Refused("it has uncommitted or untracked changes.".into())
    );
    request_worktree_removal_on(&mut client, "/repo".into(), "feature".into(), None, true).unwrap();

    let revision = serde_json::from_value(serde_json::json!({
        "device": 3, "inode": 4, "changed_seconds": 7, "changed_nanoseconds": 9,
    }))
    .unwrap();
    let expected = CheckoutIdentity {
        checkout_path: "/repo/.worktrees/feature".into(),
        checkout_device: 3,
        checkout_inode: 11,
        gitfile: revision,
        common_dir: "/repo/.git".into(),
        common_device: 3,
        common_inode: 12,
        admin_dir: "/repo/.git/worktrees/feature".into(),
        admin_device: 3,
        admin_inode: 13,
        admin_gitdir: revision,
    };
    assert_eq!(
        request_worktree_removal_on(
            &mut client,
            "/repo".into(),
            "feature".into(),
            Some(expected),
            true,
        )
        .unwrap_err(),
        WORKTREE_CHANGED
    );
    drop(client);
    peer.join().unwrap();
}

#[test]
fn chat_attach_lean_and_read_lean_strip_subagents_and_fetch_on_focus() {
    use crate::{
        agent::Provider,
        chat::{
            self, Item, ItemContent, Phase, Role, Snapshot, Subagent, ToolStatus,
            lean::{ReadAsk, ReadReply},
        },
        terminal_ipc::{
            ClientEnvelope, FrameCodec, MAX_FRAME_BYTES, PROTOCOL_VERSION, ServerEnvelope,
            ServerMessage, ServerResponse,
            capabilities::Capabilities,
            named::{
                ChatAttachLean, ChatAttachLeanReply, ChatReadLean, Frame, NamedEnvelope, Operation,
            },
            read_frame, write_frame,
        },
    };
    use std::{os::unix::net::UnixStream, thread};

    let host = fixture();
    let proof = host.lock().unwrap().proof().clone();
    let mut snapshot = Snapshot {
        generation: 7,
        items: vec![Arc::new(Item {
            id: "parent-1".into(),
            role: Role::Assistant,
            started_at: Some(1_000),
            at: Some(1_050),
            content: ItemContent::Text {
                text: "parent answer".into(),
                thinking: false,
                phase: Phase::Final,
            },
        })],
        ..Snapshot::default()
    };
    for idx in 0..32 {
        snapshot.subagents.push(Subagent {
            id: format!("sub-{idx:02}"),
            kind: "Explore".into(),
            description: format!("Task {idx}"),
            status: ToolStatus::Succeeded,
            model: Some("claude-sonnet".into()),
            waiting: false,
            detail: String::new(),
            background: false,
            items: (0..24)
                .map(|j| {
                    Arc::new(Item {
                        id: format!("sub-{idx:02}-item-{j:02}"),
                        role: Role::Assistant,
                        started_at: Some(2_000 + idx * 100 + j),
                        at: Some(2_000 + idx * 100 + j),
                        content: ItemContent::Text {
                            text: "x".repeat(1024),
                            thinking: false,
                            phase: Phase::Final,
                        },
                    })
                })
                .collect(),
        });
    }
    let full_bytes = postcard::to_stdvec(&snapshot).unwrap().len();
    let handle = chat::runtime::Handle::fixture_ended_showing(snapshot, None);
    let chat_id = handle.fixture_chat();
    let mut session = chat::fresh_session(
        Provider::Claude,
        chat_id,
        std::path::PathBuf::from("/tmp"),
        &crate::account::Account::system(Provider::Claude),
    )
    .unwrap();
    session.proof = Some(proof.clone());
    let stream_record = crate::host::chat::presentation::ChatStream::shared(
        handle,
        uuid::Uuid::new_v4(),
        &session,
        Default::default(),
        Default::default(),
    );
    host.lock().unwrap().chats.insert(
        chat_id,
        crate::host::chat::Record {
            console_recipe: None,
            paired_terminal: None,
            source_process: None,
            completion_observed: true,
            stream: stream_record,
        },
    );

    let (mut stream, peer) = UnixStream::pair().unwrap();
    stream
        .set_read_timeout(Some(super::HANDSHAKE_TIMEOUT))
        .unwrap();
    let daemon = Arc::clone(&host);
    let server = thread::spawn(move || super::serve(peer, 42, daemon));
    let connect = ClientEnvelope {
        version: PROTOCOL_VERSION,
        request_id: 1,
        proof: None,
        request: ClientRequest::Connect {
            expected_host: Some(proof.clone()),
            resume: Vec::new(),
        },
    };
    write_frame(&mut stream, &Capabilities::supported().with_frame(connect)).unwrap();
    let connected: ServerEnvelope = read_frame(&mut stream).unwrap().unwrap();
    assert!(matches!(
        connected.message,
        ServerMessage::Response {
            response: ServerResponse::Connected { .. }
        }
    ));

    let attach = NamedEnvelope::new(
        connected.version,
        2,
        proof.clone(),
        ChatAttachLean::CAPABILITY,
        ChatAttachLean {
            session: session.clone(),
            open_history: false,
        },
    )
    .unwrap();
    write_frame(&mut stream, &attach.wire()).unwrap();
    let mut codec = FrameCodec::new(MAX_FRAME_BYTES);
    let read_named = |codec: &mut FrameCodec, stream: &mut UnixStream| loop {
        match codec
            .read_decoding(stream, Frame::<ServerEnvelope>::decode)
            .unwrap()
            .unwrap()
        {
            Frame::Named(env) => return env,
            Frame::Baseline(env) if env.request_id.is_none() => continue,
            Frame::Baseline(env) => {
                panic!("expected named reply, got baseline {:?}", env.message);
            }
        }
    };
    let attach_reply_env = read_named(&mut codec, &mut stream);
    let attach_wire_bytes = postcard::to_stdvec(&attach_reply_env.wire()).unwrap().len();
    let attach_reply: ChatAttachLeanReply = attach_reply_env.decode_payload().unwrap();
    assert!(
        full_bytes > 750_000,
        "fixture snapshot should exceed 750 KB, got {full_bytes}"
    );
    assert!(
        attach_wire_bytes < 40_000,
        "ChatAttachLeanReply should strip subagent transcripts, got {attach_wire_bytes} vs {full_bytes}"
    );
    assert_eq!(attach_reply.snapshot.subagents.len(), 32);
    assert!(
        attach_reply
            .snapshot
            .subagents
            .iter()
            .all(|agent| agent.items.is_empty())
    );
    assert_eq!(attach_reply.subagents.len(), 32);
    assert!(
        attach_reply
            .subagents
            .iter()
            .all(|summary| summary.has_items)
    );

    // Mark visible, then ask ChatReadLean at the current generation.
    write_frame(
        &mut stream,
        &ClientEnvelope {
            version: connected.version,
            request_id: 3,
            proof: Some(proof.clone()),
            request: ClientRequest::ChatVisibility {
                chat_id,
                visible: true,
            },
        },
    )
    .unwrap();
    // Drain any attachment extras until we see the ChatVisible response.
    loop {
        let frame = codec
            .read_decoding(&mut stream, Frame::<ServerEnvelope>::decode)
            .unwrap()
            .unwrap();
        if let Frame::Baseline(env) = frame
            && env.request_id == Some(3)
        {
            break;
        }
    }

    let read_unchanged = NamedEnvelope::new(
        connected.version,
        4,
        proof.clone(),
        ChatReadLean::CAPABILITY,
        ChatReadLean(ReadAsk {
            chat_id,
            after_generation: Some(attach_reply.snapshot.generation),
            sections: attach_reply.sections,
            focused_subagent: None,
            has_focused_items: false,
        }),
    )
    .unwrap();
    write_frame(&mut stream, &read_unchanged.wire()).unwrap();
    let reply_env = read_named(&mut codec, &mut stream);
    assert_eq!(
        reply_env.decode_payload::<ReadReply>().unwrap(),
        ReadReply::Unchanged
    );

    // Focus sub-07 with has_focused_items=false -> fetches sub-07's 24 items in 1 RTT.
    let read_focused = NamedEnvelope::new(
        connected.version,
        5,
        proof,
        ChatReadLean::CAPABILITY,
        ChatReadLean(ReadAsk {
            chat_id,
            after_generation: Some(attach_reply.snapshot.generation),
            sections: attach_reply.sections,
            focused_subagent: Some("sub-07".into()),
            has_focused_items: false,
        }),
    )
    .unwrap();
    write_frame(&mut stream, &read_focused.wire()).unwrap();
    let reply_env = read_named(&mut codec, &mut stream);
    let ReadReply::Subagent { id, items, .. } = reply_env.decode_payload::<ReadReply>().unwrap()
    else {
        panic!("expected ReadReply::Subagent for focused sub-07");
    };
    assert_eq!(id, "sub-07");
    assert_eq!(items.len(), 24);

    drop(stream);
    server.join().unwrap();
}
