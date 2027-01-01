#[cfg(feature = "host")]
#[test]
fn terminal_wait_process_requires_the_observed_start_and_kernel_exit() {
    use std::process::{Command, Stdio};

    let mut child = Command::new("/bin/sh")
        .args(["-c", "read line"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let pid = i32::try_from(child.id()).unwrap();
    let watched = crate::daemon::holder_registry::Process::read(pid).map(|process| {
        super::AgentProcessIdentity {
            pid,
            start: process.start,
        }
    });
    // The child is blocked on stdin until the test closes its pipe.
    let was_live = watched.as_ref().is_ok_and(|process| !process.has_exited());
    let recognized_prior_start = watched.as_ref().is_ok_and(|process| {
        super::AgentProcessIdentity {
            start: process.start - 1,
            ..*process
        }
        .has_exited()
    });
    drop(child.stdin.take());
    child.wait().unwrap();
    assert!(was_live);
    assert!(recognized_prior_start);
    assert!(watched.unwrap().has_exited());
}

use super::*;
use std::collections::BTreeMap;

#[test]
fn cloned_agent_launch_drops_identity_without_dropping_configuration() {
    let id = "a1b2c3d4-1111-4111-8111-123456789abc";
    let original = launch("claude", &["--resume", id, "--model", "sonnet", "--bare"]);
    let fresh = fresh_recipe(&original).unwrap();
    assert_eq!(fresh.arguments, ["--model", "sonnet", "--bare"]);
    assert_eq!(resume_recipe(&original).unwrap().arguments[3], "--resume");
    assert!(fresh_recipe(&launch("claude", &["--continue"])).is_none());
    assert!(fresh_recipe(&launch("claude", &["send this prompt again"])).is_none());
    assert!(fresh_recipe(&launch("claude", &["--unknown-permission-mode"])).is_none());
    let mut omp_launch = launch("omp", &[]);
    omp_launch
        .environment
        .insert("HOME".into(), "/home/test".into());
    let omp = fresh_recipe(&omp_launch).unwrap();
    assert_eq!(omp.arguments[0], "--session-dir");
    assert!(omp.arguments[1].ends_with("/sessions/native"));
}

#[cfg(feature = "host")]
#[test]
fn native_handoff_preserves_the_omp_xdg_configuration_directory() {
    let directory = tempfile::tempdir().unwrap();
    let config = directory.path().join("config");
    let data = directory.path().join("data");
    let state = directory.path().join("state");
    for root in [&config, &data, &state] {
        fs::create_dir_all(root.join("omp")).unwrap();
    }
    let source = format!(
        "HOME=/source\0XDG_CONFIG_HOME={}\0XDG_DATA_HOME={}\0XDG_STATE_HOME={}\0",
        config.display(),
        data.display(),
        state.display()
    );
    let environment =
        preserved_native_environment(source.as_bytes(), Provider::Omp, &BTreeMap::new()).unwrap();
    let mut recipe = launch("omp", &[]);
    recipe.environment = environment;
    assert_eq!(
        Provider::Omp.authored_content_root(&recipe),
        Some(config.join("omp"))
    );
    assert_eq!(Provider::Omp.session_root(&recipe), Some(data.join("omp")));
    assert_eq!(
        Provider::Omp.session_state_root(&recipe),
        Some(state.join("omp"))
    );
}

#[cfg(feature = "host")]
#[test]
fn credential_detection_distinguishes_authentication_from_author_metadata() {
    assert!(!sensitive_environment_key("CARGO_PKG_AUTHORS"));
    assert!(!sensitive_environment_key("GIT_AUTHOR_NAME"));
    for key in [
        "CUSTOM_AUTH",
        "CUSTOM_AUTHORIZATION",
        "CUSTOM_AUTHENTICATION",
    ] {
        assert!(sensitive_environment_key(key));
    }
}

#[cfg(feature = "host")]
#[test]
fn native_agents_receive_the_graphical_session_terminals_do() {
    // Chromium picks Wayland only from XDG_SESSION_TYPE; window tools
    // reach niri through NIRI_SOCKET.
    for name in crate::instance::GRAPHICAL_SESSION_VARIABLES {
        for provider in Provider::ALL {
            assert!(
                fresh_environment_key(provider, name, "/run/user/1000/x", false),
                "{provider:?} lacks {name}"
            );
            // Never saved: a resumed conversation takes the current login's.
            assert!(
                !fresh_environment_key(provider, name, "/run/user/1000/x", true),
                "{provider:?} saves {name}"
            );
        }
    }
    // A terminal switched to native chat runs with its session too, but
    // its recipe keeps none of it.
    let (durable, execution) = native_environment_parts(
        b"HOME=/h\0XDG_SESSION_TYPE=wayland\0NIRI_SOCKET=/run/user/1000/niri.sock\0XAUTHORITY=/run/user/1000/xauth\0",
        Provider::Claude,
        &BTreeMap::new(),
        None,
    )
    .unwrap();
    assert_eq!(
        execution.get("XDG_SESSION_TYPE").map(String::as_str),
        Some("wayland")
    );
    assert!(execution.contains_key("NIRI_SOCKET"));
    assert!(execution.contains_key("XAUTHORITY"));
    assert_eq!(
        durable,
        BTreeMap::from([("HOME".to_owned(), "/h".to_owned())])
    );
}

#[cfg(feature = "host")]
#[test]
fn a_chat_gets_the_settings_claude_documents_under_other_names() {
    for name in ["DISABLE_TELEMETRY", "MCP_TIMEOUT", "OTEL_METRICS_EXPORTER"] {
        for persistable in [false, true] {
            assert!(fresh_environment_key(
                Provider::Claude,
                name,
                "1",
                persistable
            ));
            assert!(!fresh_environment_key(
                Provider::Codex,
                name,
                "1",
                persistable
            ));
        }
    }
    for name in ["MCP_CLIENT_SECRET", "DEBUG", "MY_API_KEY"] {
        assert!(!fresh_environment_key(Provider::Claude, name, "1", false));
    }
    // A key in the telemetry headers reaches Claude and is never saved, and
    // where telemetry goes doesn't keep a terminal from becoming a chat.
    let (durable, execution) = native_environment_parts(
        b"OTEL_EXPORTER_OTLP_ENDPOINT=https://otel.test\0OTEL_EXPORTER_OTLP_HEADERS=k=v\0",
        Provider::Claude,
        &BTreeMap::new(),
        None,
    )
    .unwrap();
    assert!(execution.contains_key("OTEL_EXPORTER_OTLP_HEADERS"));
    assert_eq!(
        durable.into_keys().collect::<Vec<_>>(),
        ["OTEL_EXPORTER_OTLP_ENDPOINT"]
    );
}

#[cfg(feature = "host")]
#[test]
fn a_parent_session_is_neither_recorded_nor_carried_into_a_native_conversation() {
    for provider in Provider::ALL {
        for name in [
            "CLAUDECODE",
            "CLAUDE_CODE_SESSION_ID",
            "CLAUDE_CODE_MESSAGING_SOCKET",
            "CLAUDE_CODE_MESSAGING_TOKEN",
            "CLAUDE_PID",
            "CODEX_THREAD_ID",
            "CODEX_ESCALATE_SOCKET",
            "OMP_SESSION_ID",
            reports::REPORTER_ENV,
            reports::SOCKET_ENV,
            reports::TOKEN_ENV,
        ] {
            for persistable in [false, true] {
                assert!(
                    !fresh_environment_key(provider, name, "parent", persistable),
                    "{provider:?} takes {name}"
                );
            }
        }
    }
    // The user's own Claude configuration still reaches Claude.
    for name in ["CLAUDE_CONFIG_DIR", "CLAUDE_CODE_MAX_SUBAGENTS_PER_SESSION"] {
        assert!(fresh_environment_key(
            Provider::Claude,
            name,
            "/home/a",
            true
        ));
    }
    // A source started inside another session, under a recipe saved before
    // sessions were withheld, converts without either of them.
    let explicit = BTreeMap::from([(
        "CLAUDE_CODE_MESSAGING_SOCKET".to_owned(),
        "/run/parent.sock".to_owned(),
    )]);
    let environment = preserved_native_environment(
        b"HOME=/source\0CLAUDECODE=1\0CLAUDE_CODE_MESSAGING_SOCKET=/run/parent.sock\0CLAUDE_CODE_MESSAGING_TOKEN=parent\0CLAUDE_CONFIG_DIR=/home/a/.claude\0",
        Provider::Claude,
        &explicit,
    )
    .unwrap();
    assert_eq!(
        environment,
        BTreeMap::from([
            ("CLAUDE_CONFIG_DIR".to_owned(), "/home/a/.claude".to_owned()),
            ("HOME".to_owned(), "/source".to_owned()),
        ])
    );
}

#[cfg(any(feature = "host", feature = "ui"))]
#[test]
fn fresh_native_environment_uses_the_base_of_an_inherited_codex_directory() {
    use crate::daemon::codex_temp::{PrivateDir, TEMP_ENV_KEYS};

    const BASE: &str = "CAGENTS_TEST_FRESH_TEMP_BASE";
    if let Ok(base) = std::env::var(BASE) {
        for persistable in [false, true] {
            let environment = fresh_native_environment(Provider::Claude, persistable);
            for name in TEMP_ENV_KEYS {
                assert_eq!(environment[name], base);
            }
            assert_eq!(environment["HOME"], "/fixture");
        }
        return;
    }

    let fixture = tempfile::tempdir().unwrap();
    let base = fixture.path().canonicalize().unwrap();
    let private = PrivateDir::create(Some(base.as_os_str()), None).unwrap();
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "model::agent_recovery::tests::fresh_native_environment_uses_the_base_of_an_inherited_codex_directory",
            "--nocapture",
        ])
        .env_clear()
        .env(BASE, base)
        .env("HOME", "/fixture")
        .env("TMPDIR", private.path())
        .env("TMP", private.path().join("nested"))
        .env("TEMP", private.path())
        .status()
        .unwrap();
    assert!(status.success());
}

#[cfg(feature = "host")]
#[test]
fn persisted_native_environment_uses_the_base_of_a_removed_codex_directory() {
    use crate::daemon::codex_temp::PrivateDir;

    let fixture = tempfile::tempdir().unwrap();
    let base = fixture.path().canonicalize().unwrap();
    let private = PrivateDir::create(Some(base.as_os_str()), None).unwrap();
    let path = private.path().to_str().unwrap().to_owned();
    drop(private);
    let source = format!("TMPDIR={path}\0TMP={path}/nested\0TEMP=/other/temp\0");

    let (durable, execution) =
        native_environment_parts(source.as_bytes(), Provider::Claude, &BTreeMap::new(), None)
            .unwrap();
    for environment in [durable, execution] {
        assert_eq!(environment["TMPDIR"], base.to_str().unwrap());
        assert_eq!(environment["TMP"], base.to_str().unwrap());
        assert_eq!(environment["TEMP"], "/other/temp");
    }
}

/// A terminal that credits cagents in its commits still switches to
/// chat; the chat's start registers the credit again from the setting.
#[cfg(feature = "host")]
#[test]
fn native_environment_drops_the_commit_credit_and_keeps_what_else_is_there() {
    use crate::agent::coauthor;
    let mut credited = BTreeMap::new();
    coauthor::apply_to_map(true, &mut credited);
    let hook = &credited[coauthor::ENVIRONMENT];
    for provider in [Provider::Claude, Provider::Omp] {
        let observed = format!("HOME=/source\0{}={hook}\0", coauthor::ENVIRONMENT);
        let environment =
            preserved_native_environment(observed.as_bytes(), provider, &BTreeMap::new()).unwrap();
        assert!(!environment.contains_key(coauthor::ENVIRONMENT));
    }
    // The person's own setting there still needs its explicit launch.
    let explicit = BTreeMap::from([(
        coauthor::ENVIRONMENT.to_owned(),
        "'commit.gpgsign=false'".to_owned(),
    )]);
    let observed = format!(
        "HOME=/source\0{}='commit.gpgsign=false' {hook}\0",
        coauthor::ENVIRONMENT
    );
    let environment =
        preserved_native_environment(observed.as_bytes(), Provider::Claude, &explicit).unwrap();
    assert_eq!(environment[coauthor::ENVIRONMENT], "'commit.gpgsign=false'");
    assert!(
        preserved_native_environment(observed.as_bytes(), Provider::Claude, &BTreeMap::new())
            .is_err()
    );
    // A chat handed to this terminal launched it with the credit too.
    let mut handed = explicit.clone();
    coauthor::apply_to_map(true, &mut handed);
    let environment =
        preserved_native_environment(observed.as_bytes(), Provider::Claude, &handed).unwrap();
    assert_eq!(environment[coauthor::ENVIRONMENT], "'commit.gpgsign=false'");
}

/// A terminal cagents gave its subagent cache default switches to chat
/// without it becoming the conversation's own configuration, which would
/// outrank a choice the person makes later.
#[cfg(feature = "host")]
#[test]
fn native_environment_keeps_only_a_subagent_cache_lifetime_the_person_chose() {
    use crate::agent::claude::{SUBAGENT_CACHE_DEFAULT_ENV, SUBAGENT_CACHE_ENV};
    for (lifetime, marker, kept) in [
        ("1h", Some("1h"), None),
        ("5m", Some("1h"), Some("5m")),
        ("1h", None, Some("1h")),
    ] {
        let marker = marker
            .map(|value| format!("{SUBAGENT_CACHE_DEFAULT_ENV}={value}\0"))
            .unwrap_or_default();
        let observed = format!("HOME=/source\0{SUBAGENT_CACHE_ENV}={lifetime}\0{marker}");
        let (durable, execution) = native_environment_parts(
            observed.as_bytes(),
            Provider::Claude,
            &BTreeMap::new(),
            None,
        )
        .unwrap();
        for environment in [durable, execution] {
            assert_eq!(environment["HOME"], "/source");
            assert_eq!(
                environment.get(SUBAGENT_CACHE_ENV).map(String::as_str),
                kept
            );
            assert!(!environment.contains_key(SUBAGENT_CACHE_DEFAULT_ENV));
        }
    }
}

#[cfg(feature = "host")]
#[test]
fn native_environment_preserves_explicit_credentials_but_not_stale_or_new_secrets() {
    let explicit = BTreeMap::from([
        ("ANTHROPIC_API_KEY".into(), "explicit-key".into()),
        ("ANTHROPIC_BASE_URL".into(), "https://source.invalid".into()),
        ("CLAUDE_CONFIG_DIR".into(), "/old-account".into()),
        ("SSL_CERT_DIR".into(), "/old-ca".into()),
        ("REMOVED_SETTING".into(), "stale".into()),
    ]);
    let environment = preserved_native_environment(
        b"HOME=/source\0PATH=/source/bin\0ANTHROPIC_API_KEY=explicit-key\0ANTHROPIC_BASE_URL=https://source.invalid\0CLAUDE_CONFIG_DIR=/current-account\0SSL_CERT_DIR=/current-ca\0LD_LIBRARY_PATH=/source/lib\0",
        Provider::Claude,
        &explicit,
    ).unwrap();
    assert_eq!(environment["ANTHROPIC_API_KEY"], "explicit-key");
    assert_eq!(environment["ANTHROPIC_BASE_URL"], "https://source.invalid");
    assert_eq!(environment["CLAUDE_CONFIG_DIR"], "/current-account");
    assert_eq!(environment["SSL_CERT_DIR"], "/current-ca");
    assert_eq!(environment["LD_LIBRARY_PATH"], "/source/lib");
    assert!(!environment.contains_key("REMOVED_SETTING"));
    let unset =
        preserved_native_environment(b"HOME=/source\0", Provider::Claude, &explicit).unwrap();
    assert!(!unset.contains_key("ANTHROPIC_API_KEY"));
    assert!(!unset.contains_key("ANTHROPIC_BASE_URL"));
    assert!(!unset.contains_key("SSL_CERT_DIR"));
    let retired = BTreeMap::from([(
        crate::agent_execution::AUTHORITY_ENV.into(),
        "retired-chat-authority".into(),
    )]);
    let (durable, execution) = native_environment_parts(
        b"HOME=/source\0CAGENTS_AGENT_AUTHORITY=terminal-authority\0ANTHROPIC_API_KEY=explicit-key\0",
        Provider::Claude,
        &explicit,
        Some(&retired),
    )
    .unwrap();
    assert!(!durable.contains_key(crate::agent_execution::AUTHORITY_ENV));
    assert!(!execution.contains_key(crate::agent_execution::AUTHORITY_ENV));
    assert_eq!(execution["ANTHROPIC_API_KEY"], "explicit-key");
    let new_secret = preserved_native_environment(
        b"HOME=/source\0ANTHROPIC_API_KEY=new-shell-secret\0",
        Provider::Claude,
        &BTreeMap::new(),
    )
    .unwrap_err();
    assert!(!new_secret.contains("new-shell-secret"));
    let indirect = preserved_native_environment(
        b"HOME=/source\0GIT_CONFIG_COUNT=1\0GIT_CONFIG_KEY_0=http.extraHeader\0GIT_CONFIG_VALUE_0=Authorization: Bearer indirect-secret\0",
        Provider::Omp,
        &BTreeMap::new(),
    ).unwrap_err();
    assert!(!indirect.contains("indirect-secret"));
    assert!(
        preserved_native_environment(
            b"HOME=/source\0ANTHROPIC_API_KEY=changed-secret\0",
            Provider::Claude,
            &explicit
        )
        .is_err()
    );
    assert!(
        preserved_native_environment(
            b"HOME=/source\0CLAUDE_CODE_PERMISSION_MODE=bypassPermissions\0",
            Provider::Claude,
            &BTreeMap::new()
        )
        .is_err()
    );
    assert!(
        preserved_native_environment(
            b"HOME=/source\0HOME=/other\0",
            Provider::Claude,
            &BTreeMap::new()
        )
        .is_err()
    );
}

#[cfg(feature = "host")]
#[test]
fn fresh_native_configuration_keeps_credentials_transient_and_private_scopes_out() {
    for (name, value) in [
        ("ANTHROPIC_API_KEY", "private-key"),
        ("OPENAI_API_KEY", "other-backend-key"),
        ("HTTPS_PROXY", "http://user:password@proxy.invalid"),
        ("GIT_CONFIG_COUNT", "1"),
        ("GIT_CONFIG_KEY_0", "http.extraHeader"),
        ("GIT_CONFIG_VALUE_0", "Authorization: Bearer private-token"),
        (
            "GIT_CONFIG_PARAMETERS",
            "'http.extraHeader'='Authorization: Bearer private-token'",
        ),
    ] {
        assert!(fresh_environment_key(Provider::Omp, name, value, false));
        assert!(!fresh_environment_key(Provider::Omp, name, value, true));
    }
    for (name, value) in [
        ("PI_CACHE_RETENTION", "long"),
        ("OMP_APPROVAL_MODE", "manual"),
        ("ANTHROPIC_BASE_URL", "https://account.invalid"),
        ("HTTPS_PROXY", "http://proxy.invalid:8080"),
    ] {
        assert!(fresh_environment_key(Provider::Omp, name, value, true));
    }
    for name in [
        "PI_TOOL_BRIDGE_TOKEN",
        "PI_TOOL_BRIDGE_URL",
        "PI_ARTIFACTS_DIR",
        "OMP_SESSION_ID",
        "ORCA_API_TOKEN",
        "CAGENTS_TERMINAL_ID",
        "CLAUDE_CODE_MAX_SUBAGENTS_PER_SESSION",
        "UNRELATED_SERVICE_API_KEY",
    ] {
        assert!(!fresh_environment_key(
            Provider::Omp,
            name,
            "private",
            false
        ));
        assert!(!fresh_environment_key(Provider::Omp, name, "private", true));
    }
}

#[cfg(feature = "host")]
#[test]
fn ordinary_source_authenticated_proxy_is_execution_only() {
    let (durable, execution) = native_environment_parts(
        b"HOME=/source\0HTTPS_PROXY=http://user:password@proxy.invalid:8080\0OMP_MAX_TOKENS=8192\0",
        Provider::Omp,
        &BTreeMap::new(),
        None,
    )
    .unwrap();
    assert_eq!(
        durable,
        BTreeMap::from([
            ("HOME".into(), "/source".into()),
            ("OMP_MAX_TOKENS".into(), "8192".into()),
        ])
    );
    assert_eq!(
        execution["HTTPS_PROXY"],
        "http://user:password@proxy.invalid:8080"
    );
    assert_eq!(execution["OMP_MAX_TOKENS"], "8192");
}

#[cfg(feature = "host")]
#[test]
fn explicit_authority_never_makes_credentials_durable() {
    let explicit = BTreeMap::from([
        ("HOME".into(), "/source".into()),
        ("ANTHROPIC_API_KEY".into(), "explicit-key".into()),
        (
            "HTTPS_PROXY".into(),
            "http://user:password@proxy.invalid:8080".into(),
        ),
        (
            "CUSTOM_ENDPOINT".into(),
            "https://service.invalid/?token=private".into(),
        ),
        (
            "GIT_CONFIG_PARAMETERS".into(),
            "'http.extraHeader'='Authorization: Bearer git-token'".into(),
        ),
        ("OMP_APPROVAL_MODE".into(), "manual".into()),
        ("CUSTOM_SETTING".into(), "selected".into()),
    ]);
    let observed = b"HOME=/source\0ANTHROPIC_API_KEY=explicit-key\0HTTPS_PROXY=http://user:password@proxy.invalid:8080\0CUSTOM_ENDPOINT=https://service.invalid/?token=private\0GIT_CONFIG_PARAMETERS='http.extraHeader'='Authorization: Bearer git-token'\0OMP_APPROVAL_MODE=manual\0CUSTOM_SETTING=selected\0";
    // Explicit CLI launches and returned PTYs must use the same persistence
    // boundary, even when a secret was already in the old launch recipe.
    for transient in [None, Some(&explicit)] {
        let (durable, execution) =
            native_environment_parts(observed, Provider::Omp, &explicit, transient).unwrap();
        assert_eq!(execution, explicit);
        assert_eq!(
            durable,
            BTreeMap::from([
                ("HOME".into(), "/source".into()),
                ("OMP_APPROVAL_MODE".into(), "manual".into()),
                ("CUSTOM_SETTING".into(), "selected".into()),
            ])
        );
    }
}

#[cfg(feature = "host")]
#[test]
fn source_proxy_must_match_selected_authority_without_restoring_stale_values() {
    let authority = BTreeMap::from([(
        "HTTPS_PROXY".into(),
        "http://user:password@proxy.invalid:8080".into(),
    )]);
    let empty = BTreeMap::new();
    for (explicit, transient) in [(&authority, None), (&empty, Some(&authority))] {
        let failure = native_environment_parts(
            b"HTTPS_PROXY=http://other:changed-secret@proxy.invalid:8080\0",
            Provider::Omp,
            explicit,
            transient,
        )
        .unwrap_err();
        assert!(!failure.contains("changed-secret"));
        let (durable, execution) =
            native_environment_parts(b"", Provider::Omp, explicit, transient).unwrap();
        assert!(!durable.contains_key("HTTPS_PROXY"));
        assert!(!execution.contains_key("HTTPS_PROXY"));
    }
}

#[cfg(feature = "host")]
#[test]
fn returned_terminal_credentials_are_authorized_only_for_execution() {
    let transient = BTreeMap::from([
        ("ANTHROPIC_API_KEY".into(), "gui-key".into()),
        (
            "HTTPS_PROXY".into(),
            "http://user:password@proxy.invalid".into(),
        ),
        ("GIT_CONFIG_COUNT".into(), "1".into()),
        ("GIT_CONFIG_KEY_0".into(), "http.extraHeader".into()),
        (
            "GIT_CONFIG_VALUE_0".into(),
            "Authorization: Bearer git-token".into(),
        ),
    ]);
    let observed = b"HOME=/selected\0ANTHROPIC_API_KEY=gui-key\0HTTPS_PROXY=http://user:password@proxy.invalid\0GIT_CONFIG_COUNT=1\0GIT_CONFIG_KEY_0=http.extraHeader\0GIT_CONFIG_VALUE_0=Authorization: Bearer git-token\0";
    let (durable, execution) =
        native_environment_parts(observed, Provider::Omp, &BTreeMap::new(), Some(&transient))
            .unwrap();
    assert_eq!(
        durable,
        BTreeMap::from([("HOME".into(), "/selected".into())])
    );
    for (name, value) in &transient {
        assert_eq!(execution.get(name), Some(value));
    }
    assert!(native_environment_parts(observed, Provider::Omp, &BTreeMap::new(), None).is_err());
    let changed = b"HOME=/selected\0ANTHROPIC_API_KEY=another-account\0";
    let failure =
        native_environment_parts(changed, Provider::Omp, &BTreeMap::new(), Some(&transient))
            .unwrap_err();
    assert!(!failure.contains("another-account"));
}

#[cfg(feature = "host")]
#[test]
fn native_handoff_preserves_only_the_users_claude_plugins() {
    use crate::agent::claude::{PLUGIN_DIRS_ENV, REPORT_PLUGIN_ENV};

    let report = "/run/cagents/terminal-conversation-reports";
    let user_plugins = "/user/first:/user/second";
    for (actual, original) in [
        (
            format!("/user/first:{report}:/user/second"),
            Some(user_plugins),
        ),
        (format!(":{report}"), Some("")),
        (report.to_owned(), None),
    ] {
        let explicit = original
            .into_iter()
            .map(|value| (PLUGIN_DIRS_ENV.into(), value.into()))
            .collect();
        let observed = format!("{PLUGIN_DIRS_ENV}={actual}\0{REPORT_PLUGIN_ENV}={report}\0");
        let (durable, execution) =
            native_environment_parts(observed.as_bytes(), Provider::Claude, &explicit, None)
                .unwrap();
        assert_eq!(durable, explicit);
        assert_eq!(execution, explicit);
    }
}

#[cfg(feature = "host")]
#[test]
fn native_environment_scopes_agent_settings_and_preserves_benign_configuration() {
    let source = b"HOME=/source\0CLAUDE_CODE_MAX_SUBAGENTS_PER_SESSION=12\0CLAUDE_CODE_PERMISSION_MODE=bypassPermissions\0CODEX_SANDBOX_MODE=read-only\0PI_CACHE_RETENTION=long\0OMP_MAX_TOKENS=8192\0";
    let omp = preserved_native_environment(source, Provider::Omp, &BTreeMap::new()).unwrap();
    assert_eq!(omp["PI_CACHE_RETENTION"], "long");
    assert_eq!(omp["OMP_MAX_TOKENS"], "8192");
    assert!(!omp.contains_key("CLAUDE_CODE_MAX_SUBAGENTS_PER_SESSION"));
    assert!(!omp.contains_key("CLAUDE_CODE_PERMISSION_MODE"));
    assert!(!omp.contains_key("CODEX_SANDBOX_MODE"));
    for name in [
        "CLAUDE_CODE_MAX_SUBAGENTS_PER_SESSION",
        "CLAUDE_CODE_PERMISSION_MODE",
        "CODEX_SANDBOX_MODE",
    ] {
        assert!(check_return_environment_variable(Provider::Omp, &omp, name, "inherited").is_ok());
    }
    let claude = preserved_native_environment(
        b"CLAUDE_CODE_MAX_SUBAGENTS_PER_SESSION=12\0OPENAI_API_KEY=unrelated-secret\0PI_CACHE_RETENTION=long\0",
        Provider::Claude,
        &BTreeMap::new(),
    ).unwrap();
    assert_eq!(claude["CLAUDE_CODE_MAX_SUBAGENTS_PER_SESSION"], "12");
    assert!(!claude.contains_key("OPENAI_API_KEY"));
    assert!(!claude.contains_key("PI_CACHE_RETENTION"));
    assert!(preserved_native_environment(source, Provider::Claude, &BTreeMap::new()).is_err());
    assert!(preserved_native_environment(source, Provider::Codex, &BTreeMap::new()).is_err());
    assert!(
        preserved_native_environment(b"OMP_APPROVAL_MODE=auto\0", Provider::Omp, &BTreeMap::new())
            .is_err()
    );
    let explicit = BTreeMap::from([("OMP_APPROVAL_MODE".into(), "auto".into())]);
    let omp = preserved_native_environment(b"OMP_APPROVAL_MODE=auto\0", Provider::Omp, &explicit)
        .unwrap();
    assert_eq!(omp["OMP_APPROVAL_MODE"], "auto");
}

#[cfg(feature = "host")]
#[test]
fn return_to_cli_refuses_missing_account_overrides_but_not_unrelated_runtime_variables() {
    let mut source = BTreeMap::from([("HOME".into(), "/source".into())]);
    assert!(
        check_return_environment_variable(
            Provider::Claude,
            &source,
            "ANTHROPIC_API_KEY",
            "daemon-key"
        )
        .is_err()
    );
    assert!(
        check_return_environment_variable(
            Provider::Claude,
            &source,
            "ANTHROPIC_BASE_URL",
            "https://daemon.invalid"
        )
        .is_err()
    );
    assert!(
        check_return_environment_variable(
            Provider::Claude,
            &source,
            "CLAUDE_CODE_PERMISSION_MODE",
            "bypassPermissions"
        )
        .is_err()
    );
    assert!(
        check_return_environment_variable(Provider::Claude, &source, "BUN_INSTALL", "/daemon/bun")
            .is_ok()
    );
    assert!(
        check_return_environment_variable(
            Provider::Claude,
            &source,
            "OPENAI_API_KEY",
            "other-provider-key"
        )
        .is_ok()
    );
    source.insert("ANTHROPIC_API_KEY".into(), "explicit-source-key".into());
    assert!(
        check_return_environment_variable(
            Provider::Claude,
            &source,
            "ANTHROPIC_API_KEY",
            "different-daemon-key"
        )
        .is_ok()
    );
    assert!(
        check_return_environment_variable(Provider::Omp, &source, "OMP_PROFILE", "other").is_err()
    );
}

#[cfg(feature = "host")]
fn process_fixture(proc_root: &Path, pid: i32, recipe: &LaunchRecipe, children: &[i32]) {
    use std::os::unix::fs::symlink;
    let root = proc_root.join(pid.to_string());
    fs::create_dir_all(root.join("fd")).unwrap();
    fs::create_dir_all(root.join("fdinfo")).unwrap();
    fs::create_dir_all(root.join(format!("task/{pid}"))).unwrap();
    let mut fields = ["0"; 20];
    fields[0] = "S";
    fields[2] = "100";
    fs::write(
        root.join("stat"),
        format!("{pid} (agent) {}", fields.join(" ")),
    )
    .unwrap();
    let argv = std::iter::once(recipe.program.as_str())
        .chain(recipe.arguments.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join("\0");
    fs::write(root.join("cmdline"), argv).unwrap();
    symlink(&recipe.working_directory, root.join("cwd")).unwrap();
    fs::write(
        root.join(format!("task/{pid}/children")),
        children
            .iter()
            .map(i32::to_string)
            .collect::<Vec<_>>()
            .join(" "),
    )
    .unwrap();
}
#[cfg(feature = "host")]
fn activity_fixture(proc_root: &Path, recipe: &LaunchRecipe, executable: &Path) {
    process_fixture(proc_root, 100, recipe, &[]);
    std::os::unix::fs::symlink(executable, proc_root.join("100/exe")).unwrap();
    let environment = recipe
        .environment
        .iter()
        .map(|(key, value)| format!("{key}={value}\0"))
        .collect::<String>();
    fs::write(proc_root.join("100/environ"), environment).unwrap();
}

#[cfg(feature = "host")]
#[test]
fn observed_child_retains_selected_account_policy_even_when_environment_changes() {
    let directory = tempfile::tempdir().unwrap();
    let mut base = launch(
        "claude",
        &["--resume", "a1b2c3d4-1111-4111-8111-123456789abc"],
    );
    base.unset_environment = ["ANTHROPIC_API_KEY".into(), "CLAUDE_CODE_USE_BEDROCK".into()].into();
    assert!(check_environment_removals(b"HOME=/fixture\0", &base).is_ok());
    assert!(check_environment_removals(b"CLAUDE_CODE_USE_BEDROCK=1\0", &base).is_err());
    assert!(check_environment_removals(b"ANTHROPIC_API_KEY=fixture-only\0", &base).is_err());
    assert!(check_environment_removals(b"ANTHROPIC_API_KEY_SUFFIX=fixture-only\0", &base).is_ok());
    process_fixture(directory.path(), 100, &base, &[]);
    let root = directory.path().join("100");
    for (bytes, expected) in [
        (
            b"HOME=/fixture\0".as_slice(),
            base.unset_environment.clone(),
        ),
        (
            b"HOME=/fixture\0CLAUDE_CODE_USE_BEDROCK=1\0".as_slice(),
            base.unset_environment.clone(),
        ),
    ] {
        fs::write(root.join("environ"), bytes).unwrap();
        let observed = read_process_launch(
            &ProcessView::Proc(root.clone()),
            ForegroundRequest {
                hint: Some(&base),
                agent: true,
                reports: &[],
            },
        )
        .unwrap();
        assert_eq!(observed.inherited.unwrap().unset_environment, expected);
        assert_eq!(observed.exact.unwrap().unset_environment, expected);
    }
    fs::remove_file(root.join("environ")).unwrap();
    let observed = read_process_launch(
        &ProcessView::Proc(root),
        ForegroundRequest {
            hint: Some(&base),
            agent: true,
            reports: &[],
        },
    )
    .unwrap();
    assert_eq!(
        observed.inherited.unwrap().unset_environment,
        base.unset_environment
    );
    assert!(
        observed.exact.is_none(),
        "unreadable environment cannot authorize a native handoff"
    );
}

#[cfg(feature = "host")]
#[test]
fn recovery_discards_only_the_marked_claude_attribution_overlay() {
    let directory = tempfile::tempdir().unwrap();
    for original_settings in [
        vec![],
        vec![r#"--settings={"theme":"dark"}"#],
        vec!["--settings", r#"{"theme":"dark"}"#],
    ] {
        let mut base = launch(
            "claude",
            &["--resume", "a1b2c3d4-1111-4111-8111-123456789abc"],
        );
        base.arguments
            .extend(original_settings.into_iter().map(str::to_owned));
        let overlay =
            claude_attribution_overlay_with(&base, |_, _| Some(serde_json::Value::Bool(false)))
                .unwrap();
        let mut running = base.clone();
        running.arguments.splice(
            overlay.position..overlay.position + overlay.original.len(),
            [overlay.argument.clone()],
        );
        let marker = |overlay: &ClaudeAttributionOverlay| {
            format!(
                "{CLAUDE_ATTRIBUTION_OVERLAY}={}\0",
                serde_json::to_string(overlay).unwrap()
            )
        };
        let exact = marker(&overlay);
        let different = marker(&ClaudeAttributionOverlay {
            argument: r#"--settings={"attribution":true}"#.into(),
            ..overlay
        });
        for (environment, expected) in [
            (exact, &base),
            (different, &running),
            (String::new(), &running),
        ] {
            let fixture = tempfile::tempdir_in(directory.path()).unwrap();
            process_fixture(fixture.path(), 100, &running, &[]);
            let root = fixture.path().join("100");
            fs::write(root.join("environ"), environment).unwrap();
            let observed = read_process_launch(
                &ProcessView::Proc(root),
                ForegroundRequest {
                    hint: Some(&base),
                    agent: true,
                    reports: &[],
                },
            )
            .unwrap();
            assert_eq!(observed.inherited.unwrap().arguments, expected.arguments);
            assert_eq!(observed.exact.unwrap().arguments, expected.arguments);
        }
    }
}

#[cfg(feature = "host")]
#[test]
fn recovery_accepts_extra_argv_bytes_only_for_a_matching_attribution_overlay() {
    let fixture = tempfile::tempdir().unwrap();
    let mut base = launch("claude", &["--model", ""]);
    base.arguments[1] = "x".repeat(MAX_ARGV_BYTES - launch_argv_bytes(&base));
    assert_eq!(launch_argv_bytes(&base), MAX_ARGV_BYTES);
    let overlay =
        claude_attribution_overlay_with(&base, |_, _| Some(serde_json::json!(false))).unwrap();
    let mut running = base.clone();
    running
        .arguments
        .insert(overlay.position, overlay.argument.clone());
    assert!(launch_argv_bytes(&running) > MAX_ARGV_BYTES);
    process_fixture(fixture.path(), 100, &running, &[]);
    let root = fixture.path().join("100");
    let request = ForegroundRequest {
        hint: Some(&base),
        agent: true,
        reports: &[],
    };
    assert!(read_process_launch(&ProcessView::Proc(root.clone()), request).is_none());
    let mut environment = b"UNOBSERVED=".to_vec();
    environment.resize(MAX_PROCESS_ENVIRONMENT - 1, b'x');
    environment.push(0);
    environment.extend_from_slice(
        format!(
            "{CLAUDE_ATTRIBUTION_OVERLAY}={}\0",
            serde_json::to_string(&overlay).unwrap()
        )
        .as_bytes(),
    );
    fs::write(root.join("environ"), environment).unwrap();
    let request = ForegroundRequest {
        hint: Some(&base),
        agent: true,
        reports: &[],
    };
    let observed = read_process_launch(&ProcessView::Proc(root), request).unwrap();
    assert_eq!(observed.inherited.unwrap().arguments, base.arguments);
    assert_eq!(observed.exact.unwrap().arguments, base.arguments);
}

#[cfg(feature = "host")]
#[test]
fn native_handoff_represents_selected_account_absence_despite_daemon_credentials() {
    const CHILD: &str = "CAGENTS_ENV_REMOVAL_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        assert!(std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "model::agent_recovery::tests::native_handoff_represents_selected_account_absence_despite_daemon_credentials", "--nocapture"])
            .env_clear().env(CHILD, "1").env("HOME", "/fixture")
            .env("PATH", "/usr/bin:/bin").env("ANTHROPIC_API_KEY", "daemon-fixture")
            .status().unwrap().success());
        return;
    }
    let mut recipe = launch("claude", &[]);
    recipe.environment = [
        ("HOME".into(), "/fixture".into()),
        ("PATH".into(), "/usr/bin:/bin".into()),
        ("CLAUDE_CONFIG_DIR".into(), "/selected".into()),
    ]
    .into();
    recipe.unset_environment.insert("ANTHROPIC_API_KEY".into());
    #[cfg(target_os = "linux")]
    let sleep = Path::new("/bin/sleep");
    #[cfg(target_os = "macos")]
    let temporary = tempfile::tempdir().unwrap();
    #[cfg(target_os = "macos")]
    let sleep = locally_signed_fixture(temporary.path(), "sleep");
    let mut child = std::process::Command::new(sleep)
        .arg("10")
        .env_clear()
        .envs(&recipe.environment)
        .spawn()
        .unwrap();
    let pid = child.id() as i32;
    let view = ProcessView::native(pid);
    let own = crate::process::current_executable().unwrap();
    let executed = || {
        view.identity()
            .and_then(|(_, start)| view.executable(start))
            .is_some_and(|image| image != own)
            && view
                .environment()
                .is_some_and(|environ| !environ.is_empty())
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !executed() {
        assert!(
            std::time::Instant::now() < deadline,
            "the fixture never finished exec"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let start = view.identity().unwrap().1;
    let process = AgentProcess {
        pid,
        start,
        provider: Provider::Claude,
        launch: recipe.clone(),
        recovery: recipe.clone(),
    };
    let result = native_environment(&process, &recipe.environment, None);
    child.kill().unwrap();
    child.wait().unwrap();
    let (durable, execution) = result.unwrap();
    assert_eq!(
        durable.get("CLAUDE_CONFIG_DIR").map(String::as_str),
        Some("/selected")
    );
    assert!(!execution.contains_key("ANTHROPIC_API_KEY"));
}

#[cfg(feature = "host")]
#[test]
fn activity_retains_actual_interpreter_and_only_the_process_account_environment() {
    let directory = tempfile::tempdir().unwrap();
    let script = "/opt/node_modules/@anthropic-ai/claude-code/cli.js";
    let mut raw = launch(
        "node",
        &[
            script,
            "--setting-sources",
            "",
            "--resume",
            "a1b2c3d4-1111-4111-8111-123456789abc",
        ],
    );
    raw.environment = BTreeMap::from([
        ("HOME".into(), "/home/actual".into()),
        ("PATH".into(), "/actual/bin".into()),
        ("UNRELATED_TOKEN".into(), "synthetic-test-value".into()),
    ]);
    activity_fixture(directory.path(), &raw, Path::new("/actual/bin/node"));
    let mut base = raw.clone();
    base.environment
        .insert("CLAUDE_CONFIG_DIR".into(), "/stale/claude".into());
    base.environment
        .insert("CODEX_HOME".into(), "/stale/codex".into());
    let recovery = inspect_process(directory.path(), 100, 100, &base, &mut 64)
        .unwrap()
        .unwrap();
    let recovered = observed_launch_from_hint(&recovery).unwrap();
    assert_eq!(recovered.program, "claude");
    assert_eq!(recovered.environment["CLAUDE_CONFIG_DIR"], "/stale/claude");
    assert_eq!(
        recovered.arguments,
        [
            "--setting-sources",
            "",
            "--resume",
            "a1b2c3d4-1111-4111-8111-123456789abc"
        ]
    );

    let process = inspect_agent_process(directory.path(), 100, 100, &mut 64)
        .unwrap()
        .unwrap();
    assert_eq!(process.provider, Provider::Claude);
    assert_eq!(process.launch.program, "/actual/bin/node");
    assert_eq!(process.launch.arguments, raw.arguments);
    assert_eq!(
        process.launch.environment,
        BTreeMap::from([
            ("HOME".into(), "/home/actual".into()),
            ("PATH".into(), "/actual/bin".into()),
        ])
    );
}

#[cfg(feature = "host")]
#[test]
fn activity_recognizes_native_argv_but_executes_the_versioned_binary() {
    let directory = tempfile::tempdir().unwrap();
    activity_fixture(
        directory.path(),
        &launch("claude", &[]),
        Path::new("/home/actual/.local/share/claude/versions/2.1.0"),
    );
    let process = inspect_agent_process(directory.path(), 100, 100, &mut 64)
        .unwrap()
        .unwrap();
    assert_eq!(process.provider, Provider::Claude);
    assert_eq!(
        process.launch.program,
        "/home/actual/.local/share/claude/versions/2.1.0"
    );
}

#[cfg(feature = "host")]
#[test]
fn activity_refuses_unreadable_or_non_utf8_account_evidence() {
    let directory = tempfile::tempdir().unwrap();
    activity_fixture(
        directory.path(),
        &launch("claude", &[]),
        Path::new("/opt/claude"),
    );
    let environ = directory.path().join("100/environ");
    fs::remove_file(&environ).unwrap();
    assert!(inspect_agent_process(directory.path(), 100, 100, &mut 64).is_err());
    fs::write(&environ, b"HOME=/home/actual\0CLAUDE_CONFIG_DIR=\xff\0").unwrap();
    assert!(inspect_agent_process(directory.path(), 100, 100, &mut 64).is_err());
    fs::write(&environ, b"HOME=/home/actual\0").unwrap();
    fs::remove_file(directory.path().join("100/exe")).unwrap();
    assert!(inspect_agent_process(directory.path(), 100, 100, &mut 64).is_err());
}

#[cfg(feature = "host")]
#[test]
fn interpreted_controlling_agents_keep_their_session_over_agent_tool_children() {
    let controlling_id = "a1b2c3d4-1111-4111-8111-123456789abc";
    let tool_id = "a1b2c3d4-2222-4111-8111-123456789abc";
    for (interpreter, entrypoint, provider) in [
        (
            "node",
            "/opt/node_modules/@anthropic-ai/claude-code/cli.js",
            "claude",
        ),
        ("bun", "/opt/omp/omp.js", "omp"),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let parent = launch(interpreter, &[entrypoint, "--resume", controlling_id]);
        process_fixture(directory.path(), 100, &parent, &[101]);
        process_fixture(
            directory.path(),
            101,
            &launch("codex", &["resume", tool_id]),
            &[],
        );
        let hint = inspect_process(directory.path(), 100, 100, &parent, &mut 64)
            .unwrap()
            .unwrap();
        let recovered = recipe_from_hint(&hint).unwrap();
        assert_eq!(recovered.program, provider);
        assert_eq!(recovered.arguments, ["--resume", controlling_id]);
    }
}

#[cfg(feature = "host")]
#[test]
fn a_launcher_is_one_agent_with_the_child_it_outlives() {
    let directory = tempfile::tempdir().unwrap();
    let mut base = launch("node", &["/opt/node_modules/@openai/codex/bin/codex.js"]);
    let home = directory.path().to_str().unwrap();
    base.environment.insert("HOME".into(), home.into());
    let process = || {
        walk_foreground(
            &|pid| ProcessView::Proc(directory.path().join(pid.to_string())),
            100,
            100,
            &mut 64,
            ForegroundRequest {
                hint: Some(&base),
                agent: true,
                reports: &[],
            },
        )
        .hint_source
        .map(|source| source.process)
    };
    process_fixture(directory.path(), 101, &launch("codex", &[]), &[]);
    process_fixture(directory.path(), 100, &base, &[101]);
    let with_its_child = process();
    assert_eq!(with_its_child.map(|process| process.pid), Some(100));
    fs::write(directory.path().join("100/task/100/children"), "").unwrap();
    assert_eq!(process(), with_its_child);
}

#[cfg(feature = "host")]
#[test]
fn ambiguous_or_incomplete_native_child_blocks_launcher_resume_fallback() {
    use std::os::unix::fs::symlink;
    let directory = tempfile::tempdir().unwrap();
    let ancestor_id = "a1b2c3d4-1111-4111-8111-123456789abc";
    let active_id = "a1b2c3d4-2222-4111-8111-123456789abc";
    let other_id = "a1b2c3d4-3333-4111-8111-123456789abc";
    let mut parent = launch(
        "node",
        &[
            "/opt/node_modules/@openai/codex/bin/codex.js",
            "resume",
            ancestor_id,
        ],
    );
    parent
        .environment
        .insert("HOME".into(), directory.path().to_str().unwrap().into());
    process_fixture(directory.path(), 100, &parent, &[101]);
    process_fixture(directory.path(), 101, &launch("codex", &[]), &[]);
    // A recognized child without an exact identity must not inherit the
    // launcher's stale resume argument.
    let hint = inspect_process(directory.path(), 100, 100, &parent, &mut 64)
        .unwrap()
        .unwrap();
    assert!(recipe_from_hint(&hint).is_none());
    assert_eq!(observed_launch_from_hint(&hint).unwrap().program, "codex");
    for (fd, id) in [(3, active_id), (4, other_id)] {
        symlink(
            directory
                .path()
                .join(format!(".codex/sessions/rollout-2026-09-09-{id}.jsonl")),
            directory.path().join(format!("101/fd/{fd}")),
        )
        .unwrap();
        fs::write(
            directory.path().join(format!("101/fdinfo/{fd}")),
            "flags:\t0100001\n",
        )
        .unwrap();
    }
    let ambiguous = inspect_process(directory.path(), 100, 100, &parent, &mut 64)
        .unwrap()
        .unwrap();
    assert!(recipe_from_hint(&ambiguous).is_none());
    assert_eq!(
        observed_launch_from_hint(&ambiguous).unwrap().program,
        "codex"
    );
    // An unreadable/exited child is incomplete inspection, not proof that
    // the launcher has no native child.
    fs::remove_file(directory.path().join("101/cmdline")).unwrap();
    assert_eq!(
        inspect_process(directory.path(), 100, 100, &parent, &mut 64),
        Err(())
    );
}

fn launch(program: &str, arguments: &[&str]) -> LaunchRecipe {
    LaunchRecipe {
        unset_environment: Default::default(),
        program: program.into(),
        arguments: arguments.iter().map(|arg| (*arg).into()).collect(),
        working_directory: "/tmp".into(),
        environment: BTreeMap::new(),
    }
}

/// An `agy` process, its CLI directory linked from elsewhere as a
/// dotfiles checkout links it, holding `presence` with each `(fd, id,
/// locked)` and keeping a database for each conversation in `saved`.
#[cfg(feature = "host")]
fn antigravity_fixture(
    proc_root: &Path,
    arguments: &[&str],
    presence: &[(u32, &str, bool)],
    saved: &[&str],
) -> LaunchRecipe {
    use std::os::unix::fs::symlink;
    let home = proc_root.join("home");
    let checkout = proc_root.join("dotfiles/antigravity-cli");
    fs::create_dir_all(checkout.join("presence")).unwrap();
    fs::create_dir_all(checkout.join("conversations")).unwrap();
    fs::create_dir_all(home.join(".gemini")).unwrap();
    symlink(&checkout, home.join(".gemini/antigravity-cli")).unwrap();
    let mut raw = launch("agy", arguments);
    raw.environment = BTreeMap::from([
        ("HOME".into(), home.to_str().unwrap().into()),
        ("PATH".into(), "/actual/bin".into()),
    ]);
    activity_fixture(proc_root, &raw, Path::new("/actual/bin/agy"));
    for id in saved {
        fs::write(checkout.join(format!("conversations/{id}.db")), b"").unwrap();
    }
    for (fd, id, locked) in presence {
        let lock = checkout.join(format!("presence/{id}.lock"));
        fs::write(&lock, b"").unwrap();
        symlink(&lock, proc_root.join(format!("100/fd/{fd}"))).unwrap();
        let held = if *locked {
            "lock:\t1: FLOCK  ADVISORY  WRITE 100 00:20:1 0 EOF\n"
        } else {
            ""
        };
        fs::write(
            proc_root.join(format!("100/fdinfo/{fd}")),
            format!("pos:\t0\nflags:\t02100002\n{held}"),
        )
        .unwrap();
    }
    raw
}

#[cfg(feature = "host")]
fn antigravity_hint(proc_root: &Path, raw: &LaunchRecipe) -> Option<LaunchRecipe> {
    let hint = inspect_process(proc_root, 100, 100, raw, &mut 64)
        .unwrap()
        .unwrap();
    recipe_from_hint(&hint)
}

#[cfg(feature = "host")]
#[test]
fn antigravity_terminal_names_the_conversation_it_holds_open() {
    let id = "a1b2c3d4-1111-4111-8111-123456789abc";
    let earlier = "a1b2c3d4-2222-4111-8111-123456789abc";
    // Started bare, then given a message: only the lock names it.
    let directory = tempfile::tempdir().unwrap();
    let raw = antigravity_fixture(directory.path(), &[], &[(7, id, true)], &[id, earlier]);
    let recipe = antigravity_hint(directory.path(), &raw).unwrap();
    assert_eq!(recipe.arguments, ["--conversation", id]);
    // Started in one conversation and cleared to another: argv is stale.
    let directory = tempfile::tempdir().unwrap();
    let raw = antigravity_fixture(
        directory.path(),
        &["--mode", "auto", "--conversation", earlier],
        &[(7, id, true)],
        &[id, earlier],
    );
    let recipe = antigravity_hint(directory.path(), &raw).unwrap();
    assert_eq!(Provider::Antigravity.resume_id(&recipe.arguments), Some(id));
    // Started by an alias of `--conversation`, which resumes by the flag.
    let directory = tempfile::tempdir().unwrap();
    let raw = antigravity_fixture(directory.path(), &["--resume", id], &[(7, id, true)], &[id]);
    let recipe = antigravity_hint(directory.path(), &raw).unwrap();
    assert_eq!(Provider::Antigravity.resume_id(&recipe.arguments), Some(id));
}

#[cfg(feature = "host")]
#[test]
fn antigravity_terminal_without_one_held_conversation_claims_none() {
    let id = "a1b2c3d4-1111-4111-8111-123456789abc";
    let other = "a1b2c3d4-2222-4111-8111-123456789abc";
    // No message yet: nothing is held, and the bare argv names nothing.
    let directory = tempfile::tempdir().unwrap();
    let raw = antigravity_fixture(directory.path(), &[], &[], &[]);
    assert!(
        antigravity_hint(directory.path(), &raw)
            .is_none_or(|recipe| { Provider::Antigravity.resume_id(&recipe.arguments).is_none() })
    );
    // A lock file still open but no longer held is not the conversation,
    // so the argv still says.
    let directory = tempfile::tempdir().unwrap();
    let raw = antigravity_fixture(
        directory.path(),
        &["--conversation", other],
        &[(7, id, false)],
        &[id, other],
    );
    let recipe = antigravity_hint(directory.path(), &raw).unwrap();
    assert_eq!(
        Provider::Antigravity.resume_id(&recipe.arguments),
        Some(other)
    );
    // Two held, or one held for a conversation it never saved, prove
    // nothing, and the stale argv must not stand in.
    for (presence, saved) in [
        (vec![(7, id, true), (8, other, true)], vec![id, other]),
        (vec![(7, id, true)], vec![]),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let raw = antigravity_fixture(
            directory.path(),
            &["--conversation", other],
            &presence,
            &saved,
        );
        assert!(antigravity_hint(directory.path(), &raw).is_none());
    }
}

/// Opens, as descriptors from `first` on, read-write databases for
/// `count` subagent conversations, as an orchestrating agy keeps them,
/// each with its write-ahead log and shared-memory index.
#[cfg(feature = "host")]
fn antigravity_subagent_databases(proc_root: &Path, first: u32, count: u32) {
    use std::os::unix::fs::symlink;
    let conversations = proc_root.join("dotfiles/antigravity-cli/conversations");
    for index in 0..count {
        let id = format!("5ab0{index:04x}-1111-4111-8111-123456789abc");
        for (offset, suffix) in ["", "-wal", "-shm"].into_iter().enumerate() {
            let database = conversations.join(format!("{id}.db{suffix}"));
            fs::write(&database, b"").unwrap();
            let fd = first + index * 3 + offset as u32;
            symlink(&database, proc_root.join(format!("100/fd/{fd}"))).unwrap();
            fs::write(
                proc_root.join(format!("100/fdinfo/{fd}")),
                "pos:\t0\nflags:\t02100002\n",
            )
            .unwrap();
        }
    }
}

#[cfg(feature = "host")]
#[test]
fn antigravity_subagent_databases_never_name_the_terminal_conversation() {
    let id = "a1b2c3d4-1111-4111-8111-123456789abc";
    // Hundreds of subagent conversations open beside the held one: the
    // lock still says.
    let directory = tempfile::tempdir().unwrap();
    let raw = antigravity_fixture(directory.path(), &[], &[(5, id, true)], &[id]);
    antigravity_subagent_databases(directory.path(), 10, 300);
    let recipe = antigravity_hint(directory.path(), &raw).unwrap();
    assert_eq!(recipe.arguments, ["--conversation", id]);
    // No lock held: however many databases are open, the argv decides,
    // naming the conversation it started in or none.
    for count in [1, 100] {
        for arguments in [&[][..], &["--conversation", id][..]] {
            let directory = tempfile::tempdir().unwrap();
            let raw = antigravity_fixture(directory.path(), arguments, &[], &[id]);
            antigravity_subagent_databases(directory.path(), 10, count);
            assert_eq!(
                antigravity_hint(directory.path(), &raw)
                    .as_ref()
                    .and_then(|recipe| Provider::Antigravity.resume_id(&recipe.arguments)),
                arguments.last().copied()
            );
        }
    }
}

#[cfg(feature = "host")]
#[test]
fn antigravity_live_conversation_answers_only_for_the_observed_process() {
    let id = "a1b2c3d4-1111-4111-8111-123456789abc";
    let other = "a1b2c3d4-2222-4111-8111-123456789abc";
    let process = |raw: &LaunchRecipe, start| AgentProcess {
        pid: 100,
        start,
        provider: Provider::Antigravity,
        launch: raw.clone(),
        recovery: raw.clone(),
    };
    let directory = tempfile::tempdir().unwrap();
    let raw = antigravity_fixture(directory.path(), &[], &[(7, id, true)], &[id]);
    antigravity_subagent_databases(directory.path(), 10, 100);
    assert_eq!(
        antigravity_conversation_at(directory.path(), &process(&raw, 0)),
        Ok(Some(id.to_owned()))
    );
    // The pid now belongs to a process started later: what it holds is
    // not the observed agent's, so nothing is claimed.
    let reused = antigravity_conversation_at(directory.path(), &process(&raw, 1));
    assert!(reused.is_err_and(|message| message.contains("changed")));
    // Nothing held yet.
    let directory = tempfile::tempdir().unwrap();
    let raw = antigravity_fixture(directory.path(), &[], &[], &[]);
    antigravity_subagent_databases(directory.path(), 10, 1);
    assert_eq!(
        antigravity_conversation_at(directory.path(), &process(&raw, 0)),
        Ok(None)
    );
    // Two held name neither.
    let directory = tempfile::tempdir().unwrap();
    let raw = antigravity_fixture(
        directory.path(),
        &[],
        &[(7, id, true), (8, other, true)],
        &[id, other],
    );
    let ambiguous = antigravity_conversation_at(directory.path(), &process(&raw, 0));
    assert!(ambiguous.is_err_and(|message| message.contains("agy --conversation ID")));
    // Descriptors that can't be listed may hide a lock: nothing is
    // claimed, and nothing advises reopening agy.
    let directory = tempfile::tempdir().unwrap();
    let raw = antigravity_fixture(directory.path(), &[], &[], &[]);
    fs::remove_dir(directory.path().join("100/fd")).unwrap();
    let unreadable = antigravity_conversation_at(directory.path(), &process(&raw, 0));
    assert!(unreadable.is_err_and(|message| message.contains("couldn't read")));
}

#[test]
fn selected_account_removals_survive_all_resume_paths() {
    let mut original = launch(
        "claude",
        &["--resume", "a1b2c3d4-1111-4111-8111-123456789abc"],
    );
    original.unset_environment =
        ["ANTHROPIC_API_KEY".into(), "CLAUDE_CODE_OAUTH_TOKEN".into()].into();
    for recipe in [
        resume_recipe(&original).unwrap(),
        fresh_recipe(&original).unwrap(),
        picker_recipe(&original).unwrap(),
        bind_session(&original, "a1b2c3d4-1111-4111-8111-987654321abc").unwrap(),
        recipe_from_hint(&hint_from_launch(&original).unwrap()).unwrap(),
    ] {
        assert_eq!(recipe.unset_environment, original.unset_environment);
    }
}

#[test]
fn picker_recipe_drops_every_selector_and_opens_the_provider_picker() {
    let id = "a1b2c3d4-1111-4111-8111-123456789abc";
    let claude = picker_recipe(&launch(
        "claude",
        &["--resume", id, "--model", "sonnet", "--bare"],
    ))
    .unwrap();
    assert_eq!(
        claude.arguments,
        ["--model", "sonnet", "--bare", "--resume"]
    );
    assert!(is_picker_recipe(&claude));
    // A picker search term, a latest-session shortcut and an assigned ID
    // are all selectors the picker supersedes.
    for arguments in [
        &["-r", "search term"][..],
        &["--continue"],
        &["-c"],
        &["--session-id", id],
        &[&format!("--resume={id}")],
        &["--resume"],
    ] {
        assert_eq!(
            picker_recipe(&launch("claude", arguments))
                .unwrap()
                .arguments,
            ["--resume"],
            "{arguments:?}"
        );
    }
    let codex = picker_recipe(&launch("codex", &["resume", id, "-c", "model=o3"])).unwrap();
    assert_eq!(codex.arguments, ["resume", "-c", "model=o3"]);
    assert!(is_picker_recipe(&codex));
    assert_eq!(
        picker_recipe(&launch("codex", &["-m", "o3", "resume", id]))
            .unwrap()
            .arguments,
        ["resume", "-m", "o3"]
    );
    // A value that happens to spell a selector is still that option's value.
    assert_eq!(
        picker_recipe(&launch("codex", &["-p", "resume", "resume", id]))
            .unwrap()
            .arguments,
        ["resume", "-p", "resume"]
    );
    assert_eq!(
        picker_recipe(&launch("codex", &["resume", "--last", "-m", "o3"]))
            .unwrap()
            .arguments,
        ["resume", "-m", "o3"]
    );
    let omp = picker_recipe(&launch(
        "omp",
        &["--session-dir", "/sessions", "--resume", id],
    ))
    .unwrap();
    assert_eq!(omp.arguments, ["--session-dir", "/sessions", "--resume"]);
    assert!(is_picker_recipe(&omp));
    let muse = picker_recipe(&launch("muse", &["resume", id, "--model", "m"])).unwrap();
    assert_eq!(muse.arguments, ["resume", "--model", "m"]);
    assert!(is_picker_recipe(&muse));
    // `--conversation` needs an ID, so Antigravity has no picker to open.
    assert!(picker_recipe(&launch("agy", &["--conversation", id])).is_none());
    // Prompts and unknown options stay refused: nothing is ever replayed.
    assert!(picker_recipe(&launch("claude", &["--model", "sonnet", "do it again"])).is_none());
    assert!(picker_recipe(&launch("claude", &["--unknown-permission-mode"])).is_none());
    assert!(picker_recipe(&launch("/bin/sh", &[])).is_none());
    // Neither a fresh nor an exact recipe passes for a picker.
    assert!(!is_picker_recipe(&launch("claude", &["--model", "sonnet"])));
    assert!(!is_picker_recipe(&launch("claude", &["--resume", id])));
}

/// Mistral Vibe refuses a model or a thinking level for a conversation it
/// already holds.
#[test]
fn a_resumed_conversation_keeps_out_what_only_a_new_one_takes() {
    let id = "a1b2c3d4-1111-4111-8111-123456789abc";
    let options = [
        "--model=m",
        "--thinking",
        "high",
        "--approval-policy",
        "ask",
    ];
    let mut resumed = options.to_vec();
    resumed.extend(["--resume", id]);
    let resumed = launch("vibe", &resumed);
    assert_eq!(
        resume_recipe(&resumed).unwrap().arguments,
        ["--approval-policy", "ask", "--resume", id]
    );
    assert_eq!(
        picker_recipe(&resumed).unwrap().arguments,
        ["--approval-policy", "ask", "--resume"]
    );
    let fresh = interactive_recipe(&launch("vibe", &options), Selector::Fresh).unwrap();
    assert!(fresh.arguments.iter().any(|argument| argument == "--model"));
    assert!(fresh.arguments.iter().any(|argument| argument == "high"));
}

#[test]
fn npm_launchers_resolve_exact_sessions_without_selecting_server_processes() {
    let id = "a1b2c3d4-1111-4111-8111-123456789abc";
    let codex = Provider::normalize_launch(launch(
        "/usr/bin/node",
        &[
            "/opt/node_modules/@openai/codex/bin/codex.js",
            "--remote",
            "unix:///tmp/existing.sock",
            "resume",
            id,
        ],
    ))
    .unwrap();
    let recipe = resume_recipe(&codex).unwrap();
    assert_eq!(recipe.program, "codex");
    assert_eq!(
        recipe.arguments,
        ["resume", id, "--remote", "unix:///tmp/existing.sock"]
    );
    assert!(
        Provider::normalize_launch(launch("node", &["/tmp/tool.js", "codex", "resume", id]))
            .is_none()
    );
    assert!(
        Provider::normalize_launch(launch(
            "codex",
            &["app-server", "--listen", "unix:///tmp/s"]
        ))
        .is_none()
    );
    assert!(Provider::normalize_launch(launch("omp", &["__omp_worker_js_eval_process"])).is_none());
    let claude = Provider::normalize_launch(launch(
        "node",
        &[
            "/opt/node_modules/@anthropic-ai/claude-code/cli.js",
            "--resume",
            id,
        ],
    ))
    .unwrap();
    assert_eq!(resume_recipe(&claude).unwrap().arguments, ["--resume", id]);
}

// The fixture stands in for /proc, which Darwin lacks; there started_at
// asks the live kernel about the fixture's pid instead.
#[cfg(all(feature = "host", target_os = "linux"))]
#[test]
fn runtime_identity_is_bound_to_this_terminal_not_a_recent_session() {
    use std::os::unix::fs::symlink;
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("proc/100");
    fs::create_dir_all(root.join("fd")).unwrap();
    symlink("/dev/pts/123", root.join("fd/0")).unwrap();
    let agent = directory.path().join(".omp/agent");
    fs::create_dir_all(agent.join("terminal-sessions")).unwrap();
    let id = "a1b2c3d4-1111-4111-8111-123456789abc";
    let session = agent.join(format!("sessions/work/2026-09-09_{id}.jsonl"));
    let marker = agent.join("terminal-sessions/pts-123");
    let mut recipe = launch("omp", &["--resume", "a1b2c3d4-2222-4111-8111-123456789abc"]);
    recipe
        .environment
        .insert("HOME".into(), directory.path().to_str().unwrap().into());
    let proc_root = root.parent().unwrap();
    process_fixture(proc_root, 100, &recipe, &[]);
    fs::write(&marker, format!("/tmp\n{}\nfresh\n", session.display())).unwrap();
    let fresh = inspect_process(proc_root, 100, 100, &recipe, &mut 64)
        .unwrap()
        .unwrap();
    assert!(recipe_from_hint(&fresh).is_none());
    assert_eq!(observed_launch_from_hint(&fresh).unwrap().program, "omp");
    assert_eq!(
        runtime_identity(&root, 100, &recipe, 0),
        Some(SessionIdentity::Fresh(session.clone()))
    );
    // A deleted established session must not be replaced with an empty chat.
    fs::write(&marker, format!("/tmp\n{}\n", session.display())).unwrap();
    assert_eq!(
        runtime_identity(&root, 100, &recipe, 0),
        Some(SessionIdentity::Ambiguous)
    );
    fs::write(&marker, format!("/tmp\n{}\nfresh\n", session.display())).unwrap();
    fs::create_dir_all(session.parent().unwrap()).unwrap();
    fs::write(&session, "").unwrap();
    let empty = inspect_process(proc_root, 100, 100, &recipe, &mut 64)
        .unwrap()
        .unwrap();
    assert!(recipe_from_hint(&empty).is_none());
    fs::write(
        &session,
        format!("{{\"type\":\"session\",\"id\":\"{id}\"}}\n"),
    )
    .unwrap();
    assert_eq!(
        runtime_identity(&root, 100, &recipe, 0),
        Some(SessionIdentity::Exact(id.into()))
    );
    let hint = inspect_process(proc_root, 100, 100, &recipe, &mut 64)
        .unwrap()
        .unwrap();
    assert_eq!(recipe_from_hint(&hint).unwrap().arguments, ["--resume", id]);
    // Through a linked home, the marker may name the resolved session.
    let linked = directory.path().join("linked-home");
    symlink(directory.path(), &linked).unwrap();
    let mut through_link = recipe.clone();
    through_link
        .environment
        .insert("HOME".into(), linked.to_str().unwrap().into());
    fs::write(
        &marker,
        format!("/tmp\n{}\n", fs::canonicalize(&session).unwrap().display()),
    )
    .unwrap();
    assert_eq!(
        runtime_identity(&root, 100, &through_link, 0),
        Some(SessionIdentity::Exact(id.into()))
    );
    fs::File::options()
        .write(true)
        .open(&marker)
        .unwrap()
        .set_modified(std::time::SystemTime::UNIX_EPOCH)
        .unwrap();
    assert!(runtime_identity(&root, 100, &recipe, 0).is_none());
    fs::write(
        &marker,
        format!("/another-worktree\n{}\n", session.display()),
    )
    .unwrap();
    assert_eq!(
        runtime_identity(&root, 100, &recipe, 0),
        Some(SessionIdentity::Ambiguous)
    );
    fs::remove_file(&marker).unwrap();
    // A different terminal's valid marker is not a fallback.
    fs::write(
        agent.join("terminal-sessions/pts-124"),
        format!("/tmp\n{}\n", session.display()),
    )
    .unwrap();
    assert!(runtime_identity(&root, 100, &recipe, 0).is_none());
}

#[cfg(feature = "host")]
#[test]
fn conflicting_open_conversations_never_choose_an_arbitrary_descriptor() {
    use std::os::unix::fs::symlink;
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("proc");
    fs::create_dir_all(root.join("fd")).unwrap();
    fs::create_dir_all(root.join("fdinfo")).unwrap();
    let first = "a1b2c3d4-1111-4111-8111-123456789abc";
    let second = "a1b2c3d4-2222-4111-8111-123456789abc";
    let mut recipe = launch("codex", &[]);
    recipe
        .environment
        .insert("HOME".into(), directory.path().to_str().unwrap().into());
    symlink(
        directory
            .path()
            .join(format!(".codex/sessions/rollout-2026-09-09-{first}.jsonl")),
        root.join("fd/3"),
    )
    .unwrap();
    fs::write(root.join("fdinfo/3"), "flags:\t0100000\n").unwrap();
    assert!(runtime_identity(&root, 100, &recipe, 0).is_none());
    fs::write(root.join("fdinfo/3"), "flags:\t0100001\n").unwrap();
    assert_eq!(
        runtime_identity(&root, 100, &recipe, 0),
        Some(SessionIdentity::Exact(first.into()))
    );
    symlink(
        directory
            .path()
            .join(format!(".codex/sessions/rollout-2026-09-09-{second}.jsonl")),
        root.join("fd/4"),
    )
    .unwrap();
    fs::write(root.join("fdinfo/4"), "flags:\t0100001\n").unwrap();
    assert_eq!(
        runtime_identity(&root, 100, &recipe, 0),
        Some(SessionIdentity::Ambiguous)
    );
}

/// The kernel names an open file by its resolved path, so a session root
/// linked into HOME from elsewhere, such as a dotfiles checkout, must be
/// compared resolved too.
#[cfg(feature = "host")]
#[test]
fn a_linked_session_root_still_identifies_the_open_conversation() {
    use std::os::unix::fs::symlink;
    let directory = crate::test_fixture::tempdir().unwrap();
    let root = directory.path().join("proc");
    fs::create_dir_all(root.join("fd")).unwrap();
    fs::create_dir_all(root.join("fdinfo")).unwrap();
    let dotfiles = directory.path().join("dotfiles/codex");
    fs::create_dir_all(dotfiles.join("sessions/2026/09/23")).unwrap();
    symlink(&dotfiles, directory.path().join(".codex")).unwrap();
    let id = "a1b2c3d4-1111-4111-8111-123456789abc";
    let mut recipe = launch("codex", &[]);
    recipe
        .environment
        .insert("HOME".into(), directory.path().to_str().unwrap().into());
    symlink(
        dotfiles
            .canonicalize()
            .unwrap()
            .join(format!("sessions/2026/09/23/rollout-2026-09-23-{id}.jsonl")),
        root.join("fd/3"),
    )
    .unwrap();
    fs::write(root.join("fdinfo/3"), "flags:\t0100001\n").unwrap();
    assert_eq!(
        runtime_identity(&root, 100, &recipe, 0),
        Some(SessionIdentity::Exact(id.into()))
    );
}

/// Claude keeps no transcript open, so its conversation is the one its
/// process record names: after `/resume`, not the one in its argv.
#[cfg(feature = "host")]
#[test]
fn claude_is_identified_by_its_own_process_record() {
    let directory = tempfile::tempdir().unwrap();
    let home = directory.path().join("home");
    let work = directory.path().join("work");
    // A configuration directory linked in from elsewhere, as dotfiles are.
    let config = directory.path().join("dotfiles/claude");
    fs::create_dir_all(config.join("sessions")).unwrap();
    fs::create_dir_all(&home).unwrap();
    std::os::unix::fs::symlink(&config, home.join(".claude")).unwrap();
    fs::create_dir_all(&work).unwrap();
    let launched = "a1b2c3d4-1111-4111-8111-123456789abc";
    let current = "a1b2c3d4-2222-4111-8111-123456789abc";
    let mut recipe = launch("claude", &["--resume", launched]);
    recipe.working_directory = work.clone();
    recipe
        .environment
        .insert("HOME".into(), home.to_str().unwrap().into());
    let proc_root = directory.path().join("proc");
    process_fixture(&proc_root, 100, &recipe, &[]);
    let root = proc_root.join("100");
    let record = config.join("sessions/100.json");
    let write_record = |pid: i32, start: &str, extra: serde_json::Value| {
        let mut fields = serde_json::json!({
            "pid": pid,
            "procStart": start,
            "sessionId": current,
            "cwd": work,
            "kind": "interactive",
        });
        fields
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        fs::write(&record, fields.to_string()).unwrap()
    };
    let hint = |recipe: &LaunchRecipe| {
        inspect_process(&proc_root, 100, 100, recipe, &mut 64)
            .unwrap()
            .unwrap()
    };

    // A conversation with nothing said yet has no transcript to resume,
    // and the one the argv names is no longer this process's.
    write_record(100, "0", serde_json::json!({}));
    assert_eq!(
        runtime_identity(&root, 100, &recipe, 0),
        Some(SessionIdentity::Ambiguous)
    );
    assert_eq!(recipe_from_hint(&hint(&recipe)), None);
    assert_eq!(
        observed_launch_from_hint(&hint(&recipe)).map(|launch| launch.arguments),
        Some(recipe.arguments.clone())
    );

    let project: String = work
        .canonicalize()
        .unwrap()
        .to_str()
        .unwrap()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let history = config.join("projects").join(project);
    fs::create_dir_all(&history).unwrap();
    fs::write(history.join(format!("{current}.jsonl")), "{}\n").unwrap();
    assert_eq!(
        runtime_identity(&root, 100, &recipe, 0),
        Some(SessionIdentity::Exact(current.into()))
    );
    let resumed = recipe_from_hint(&hint(&recipe)).unwrap();
    assert_eq!(resumed.arguments, ["--resume", current]);
    assert_eq!(resumed.working_directory, work);

    // An option the resume cannot carry still leaves the agent recognised.
    fs::write(
        root.join("cmdline"),
        ["claude", "--unknown-option", "--resume", launched].join("\0"),
    )
    .unwrap();
    assert_eq!(recipe_from_hint(&hint(&recipe)), None);
    assert_eq!(
        observed_launch_from_hint(&hint(&recipe)).map(|launch| launch.arguments),
        Some(vec![
            "--unknown-option".into(),
            "--resume".into(),
            launched.into()
        ])
    );

    // A conversation a parked background job owns, or a process that is
    // not interactive, is not one to resume in this terminal.
    for extra in [
        serde_json::json!({"parkedJobId": "job"}),
        serde_json::json!({"kind": "print"}),
    ] {
        write_record(100, "0", extra);
        assert_eq!(
            runtime_identity(&root, 100, &recipe, 0),
            Some(SessionIdentity::Ambiguous)
        );
    }

    // A record left by an earlier process with the same pid, or by
    // another process, names someone else's conversation.
    write_record(100, "7", serde_json::json!({}));
    assert_eq!(runtime_identity(&root, 100, &recipe, 0), None);
    write_record(101, "0", serde_json::json!({}));
    assert_eq!(runtime_identity(&root, 100, &recipe, 0), None);
    // Claude writes its start time as a string; anything else is not its record.
    write_record(100, "0", serde_json::json!({"procStart": 0}));
    assert_eq!(runtime_identity(&root, 100, &recipe, 0), None);
}

#[test]
fn a_launch_names_a_conversation_through_any_selector_that_takes_one() {
    let id = "a1b2c3d4-1111-4111-8111-123456789abc";
    let inline = format!("--resume={id}");
    for (program, arguments) in [
        ("claude", vec!["--unknown", "--resume", id]),
        ("claude", vec![inline.as_str(), "--unknown"]),
        ("claude", vec!["--session-id", id, "--unknown"]),
        ("claude", vec!["--resume", "search term"]),
        ("codex", vec!["--unknown", "resume", id]),
        ("agy", vec!["--conversation", id]),
        ("agy", vec!["--resume", id]),
        ("agy", vec!["-r", id]),
    ] {
        assert!(
            names_conversation(&launch(program, &arguments)),
            "{program} {arguments:?}"
        );
    }
    let mut node = launch(
        "node",
        &[
            "/usr/lib/node_modules/@anthropic-ai/claude-code/cli.js",
            "-r",
            id,
        ],
    );
    assert!(names_conversation(&node));
    node.arguments.truncate(2);
    // A picker or the latest conversation names none.
    assert!(!names_conversation(&node));
    for (program, arguments) in [
        ("claude", vec!["--resume", "--unknown"]),
        ("claude", vec!["--unknown", "--continue"]),
        ("codex", vec!["resume", "--last"]),
        ("agy", vec!["-c"]),
        ("claude", vec!["--unknown", "fix the build"]),
        // Another program's selector is not the agent's.
        ("bash", vec!["--resume", id]),
    ] {
        assert!(
            !names_conversation(&launch(program, &arguments)),
            "{program} {arguments:?}"
        );
    }
}

#[test]
fn only_a_recognition_only_hint_leaves_a_named_conversation_unconfirmed() {
    let id = "a1b2c3d4-1111-4111-8111-123456789abc";
    let named = launch("claude", &["--resume", id, "--unknown"]);
    let plain = launch("claude", &["--unknown"]);
    let hint = |version: u8, recipe: &LaunchRecipe| {
        serde_json::to_string(&AgentResumeHint {
            version,
            recipe: recipe.clone(),
        })
        .unwrap()
    };
    assert!(reopens_unconfirmed_conversation(
        &hint(RECOGNIZED, &named),
        &named
    ));
    // An agent observed inside a wrapper whose launch names nothing.
    let shell = launch("bash", &[]);
    assert!(reopens_unconfirmed_conversation(
        &hint(RECOGNIZED, &named),
        &shell
    ));
    assert!(!reopens_unconfirmed_conversation(
        &hint(RECOGNIZED, &plain),
        &plain
    ));
    assert!(!reopens_unconfirmed_conversation(
        &hint(CONFIRMED, &named),
        &named
    ));
    assert!(!reopens_unconfirmed_conversation(
        &hint(EXACT, &named),
        &named
    ));
    assert!(!reopens_unconfirmed_conversation(
        "legacy-provider-session",
        &named
    ));
    assert_eq!(
        observed_launch_from_hint(&hint(CONFIRMED, &named)),
        Some(named.clone())
    );
    assert_eq!(recipe_from_hint(&hint(CONFIRMED, &named)), None);
}

#[cfg(feature = "host")]
mod cleared_conversation {
    use super::*;

    /// The hint version observation records for a Claude process launched
    /// with `arguments` whose session record names `current`, which has
    /// a transcript only when `materialized`.
    fn observed_version(arguments: &[&str], current: &str, materialized: bool) -> u64 {
        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("claude-config");
        let work = directory.path().join("work");
        fs::create_dir_all(config.join("sessions")).unwrap();
        fs::create_dir_all(&work).unwrap();
        let mut recipe = launch("claude", arguments);
        recipe.working_directory = work.clone();
        recipe
            .environment
            .insert("HOME".into(), directory.path().to_str().unwrap().into());
        recipe
            .environment
            .insert("CLAUDE_CONFIG_DIR".into(), config.to_str().unwrap().into());
        let proc_root = directory.path().join("proc");
        process_fixture(&proc_root, 100, &recipe, &[]);
        let project: String = work
            .canonicalize()
            .unwrap()
            .to_str()
            .unwrap()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let history = config.join("projects").join(project);
        fs::create_dir_all(&history).unwrap();
        if materialized {
            fs::write(history.join(format!("{current}.jsonl")), "{}\n").unwrap();
        }
        fs::write(
            config.join("sessions/100.json"),
            serde_json::json!({
                "pid": 100,
                "procStart": "0",
                "sessionId": current,
                "cwd": work,
                "kind": "interactive",
            })
            .to_string(),
        )
        .unwrap();
        let hint = inspect_process(&proc_root, 100, 100, &recipe, &mut 64)
            .unwrap()
            .unwrap();
        serde_json::from_str::<serde_json::Value>(&hint).unwrap()["version"]
            .as_u64()
            .unwrap()
    }

    #[test]
    fn observation_confirms_only_the_conversation_a_launch_names() {
        let named = "a1b2c3d4-1111-4111-8111-123456789abc";
        let other = "a1b2c3d4-2222-4111-8111-123456789abc";
        let unreplayable = ["--resume", named, "--fixture-unknown"];
        // Still in the conversation it names: its command can run again.
        assert_eq!(observed_version(&unreplayable, named, true), 3);
        assert_eq!(observed_version(&["--fixture-unknown"], named, true), 3);
        // In another conversation, or one /clear began, it can't.
        assert_eq!(observed_version(&unreplayable, other, true), 2);
        assert_eq!(observed_version(&unreplayable, other, false), 2);
        // Options recovery replays bind the exact conversation instead.
        assert_eq!(observed_version(&["--resume", named], other, true), 1);
    }

    #[test]
    fn observing_a_cleared_claude_conversation_drops_exact_resume_authority() {
        use cleared_claude_recovery::{LAUNCHED_SESSION, launch, recognized_hint};

        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("claude-config");
        let recipe = launch(directory.path());
        fs::create_dir_all(config.join("sessions")).unwrap();
        let current = "a1b2c3d4-2222-4111-8111-123456789abc";
        let proc_root = directory.path().join("proc");
        process_fixture(&proc_root, 100, &recipe, &[]);
        let project: String = recipe
            .working_directory
            .canonicalize()
            .unwrap()
            .to_str()
            .unwrap()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let history = config.join("projects").join(project);
        fs::create_dir_all(&history).unwrap();
        fs::write(history.join(format!("{LAUNCHED_SESSION}.jsonl")), "{}\n").unwrap();
        let write_record = |id: &str| {
            fs::write(
                config.join("sessions/100.json"),
                serde_json::json!({
                    "pid": 100,
                    "procStart": "0",
                    "sessionId": id,
                    "cwd": recipe.working_directory,
                    "kind": "interactive",
                })
                .to_string(),
            )
            .unwrap();
        };
        write_record(LAUNCHED_SESSION);
        let before = inspect_process(&proc_root, 100, 100, &recipe, &mut 64)
            .unwrap()
            .unwrap();
        assert_eq!(recipe_from_hint(&before), Some(recipe.clone()));

        // `/clear` changes the process record, but no message in B has
        // created its transcript. Observe the real recovery decision.
        write_record(current);
        assert!(!history.join(format!("{current}.jsonl")).exists());
        assert_eq!(
            runtime_identity(&proc_root.join("100"), 100, &recipe, 0),
            Some(SessionIdentity::Ambiguous)
        );
        let hint = inspect_process(&proc_root, 100, 100, &recipe, &mut 64)
            .unwrap()
            .unwrap();
        assert!(recipe_from_hint(&hint).is_none());
        assert_eq!(observed_launch_from_hint(&hint), Some(recipe.clone()));
        assert_eq!(hint, recognized_hint(&recipe));
    }
}

#[test]
fn codex_recovery_retains_the_exact_remote_endpoint() {
    let id = "a1b2c3d4-1111-4111-8111-123456789abc";
    let recipe = launch(
        "codex",
        &["--remote", "unix:///tmp/account.sock", "resume", id],
    );
    let recovered = resume_recipe(&recipe).unwrap();
    assert_eq!(
        recovered.arguments,
        ["resume", id, "--remote", "unix:///tmp/account.sock"]
    );
}

#[test]
fn recovery_keeps_exact_identity_without_replaying_or_forking() {
    let id = "a1b2c3d4-1111-4111-8111-123456789abc";
    for (agent, flag) in [
        ("omp", "--resume"),
        ("claude", "--session-id"),
        ("codex", "resume"),
    ] {
        let hint = hint_from_launch(&launch(agent, &[flag, id])).unwrap();
        let recipe = recipe_from_hint(&hint).unwrap();
        let expected = if agent == "codex" {
            "resume"
        } else {
            "--resume"
        };
        assert_eq!(recipe.arguments, [expected, id]);
        assert!(hint_from_launch(&launch(agent, &[flag, id, "send this again"])).is_none());
        assert!(hint_from_launch(&launch(agent, &[flag, "a1b2c3d4"])).is_none());
    }
    for args in [
        vec!["--continue"],
        vec!["--resume", id, "--fork-session"],
        vec!["--resume", id, "--resume", id],
    ] {
        assert!(hint_from_launch(&launch("claude", &args)).is_none());
    }
    assert!(hint_from_launch(&launch("codex", &["resume", "--last"])).is_none());
    assert!(recipe_from_hint("tmux:old-compatible-hint").is_none());
    assert!(hint_from_launch(&launch("sh", &["-c", "claude --continue"])).is_none());
}

#[test]
fn live_binding_preserves_permissions_without_replaying_consumed_prompts() {
    let id = "a1b2c3d4-1111-4111-8111-123456789abc";
    let claude = bind_session(
        &launch(
            "claude",
            &[
                "--permission-mode",
                "plan",
                "--setting-sources",
                "",
                "already sent",
            ],
        ),
        id,
    )
    .unwrap();
    assert_eq!(
        claude.arguments,
        [
            "--permission-mode",
            "plan",
            "--setting-sources",
            "",
            "--resume",
            id
        ]
    );
    let codex = bind_session(
        &launch(
            "codex",
            &[
                "--remote",
                "unix:///tmp/account.sock",
                "--sandbox",
                "read-only",
                "already sent",
            ],
        ),
        id,
    )
    .unwrap();
    assert_eq!(
        codex.arguments,
        [
            "resume",
            id,
            "--remote",
            "unix:///tmp/account.sock",
            "--sandbox",
            "read-only"
        ]
    );
    let omp = bind_session(
        &launch(
            "omp",
            &[
                "--approval-mode",
                "always-ask",
                "--model",
                "model",
                "@prompt.md",
                "already sent",
            ],
        ),
        id,
    )
    .unwrap();
    assert_eq!(
        omp.arguments,
        [
            "--approval-mode",
            "always-ask",
            "--model",
            "model",
            "--resume",
            id
        ]
    );
    assert!(
        bind_session(
            &launch("claude", &["--unknown-permission-mode", "open"]),
            id
        )
        .is_none()
    );
    assert!(bind_session(&launch("claude", &["--fork-session"]), id).is_none());
    assert!(bind_session(&launch("omp", &[]), "a1b2c3d4").is_none());
    // A latest-session selector becomes the session it selected.
    assert_eq!(
        bind_session(&launch("codex", &["resume", "--last", "-m", "o3"]), id)
            .unwrap()
            .arguments,
        ["resume", id, "-m", "o3"]
    );
    let agy = bind_session(
        &launch(
            "agy",
            &[
                "--continue",
                "--mode",
                "plan",
                "--model",
                "m",
                "already sent",
            ],
        ),
        id,
    )
    .unwrap();
    assert_eq!(
        agy.arguments,
        ["--mode", "plan", "--model", "m", "--conversation", id]
    );
    // For Muse `-c` is configuration, not a latest-session selector.
    let muse = bind_session(
        &launch(
            "muse-upstream",
            &["resume", "--last", "-c", "k=v", "--approval-mode", "never"],
        ),
        id,
    )
    .unwrap();
    assert_eq!(
        muse.arguments,
        ["resume", id, "-c", "k=v", "--approval-mode", "never"]
    );
    assert!(bind_session(&launch("muse", &["--unknown"]), id).is_none());
}

#[cfg(all(feature = "host", target_os = "macos"))]
const AGENT_RECOVERY_FIXTURE_MARKER: &str = ".agent-recovery-fixture";

#[cfg(all(feature = "host", target_os = "macos"))]
extern "C" fn hold_agent_recovery_fixture() {
    let Ok(executable) = std::env::current_exe() else {
        return;
    };
    let Some(directory) = executable.parent() else {
        return;
    };
    if !directory.join(AGENT_RECOVERY_FIXTURE_MARKER).is_file() {
        return;
    }
    let seconds = std::env::args()
        .nth(1)
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(60);
    std::thread::sleep(std::time::Duration::from_secs(seconds));
    std::process::exit(0);
}

#[cfg(all(feature = "host", target_os = "macos"))]
#[used]
#[unsafe(link_section = "__DATA,__mod_init_func")]
static AGENT_RECOVERY_FIXTURE: extern "C" fn() = hold_agent_recovery_fixture;

#[cfg(all(feature = "host", target_os = "macos"))]
fn locally_signed_fixture(directory: &Path, name: &str) -> std::path::PathBuf {
    std::hint::black_box(hold_agent_recovery_fixture as extern "C" fn());
    // Darwin can withhold the environment of restricted Apple platform
    // binaries, and ad-hoc re-signing an arm64e copy is killed by AMFI on
    // Apple Silicon. Copy the arm64 test binary instead.
    let executable = directory.join(name);
    fs::copy(std::env::current_exe().unwrap(), &executable).unwrap();
    fs::write(directory.join(AGENT_RECOVERY_FIXTURE_MARKER), b"").unwrap();
    executable
}

#[cfg(feature = "host")]
#[test]
fn foreground_launcher_recovers_the_native_childs_exact_identity() {
    use std::{
        ffi::CString,
        os::unix::process::CommandExt,
        process::{Child, Command, Stdio},
        time::{Duration, Instant},
    };
    struct Reap(Child);
    impl Drop for Reap {
        fn drop(&mut self) {
            // SAFETY: the child owns a private process group created below.
            unsafe {
                libc::kill(-(self.0.id() as i32), libc::SIGKILL);
            }
            let _ = self.0.wait();
        }
    }
    let directory = tempfile::tempdir().unwrap();
    let fifo = CString::new(directory.path().join("resume").to_str().unwrap()).unwrap();
    // SAFETY: fifo is a live NUL-terminated path in this test's private directory.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    let id = "a1b2c3d4-1111-4111-8111-123456789abc";
    let native = directory.path().join("codex");
    #[cfg(target_os = "linux")]
    std::os::unix::fs::symlink("/bin/cat", &native).unwrap();
    #[cfg(target_os = "macos")]
    {
        locally_signed_fixture(directory.path(), "codex");
    }
    let home = directory.path().join("codex-home");
    let sessions = home.join("sessions");
    fs::create_dir_all(&sessions).unwrap();
    let transcript = sessions.join(format!("rollout-2026-09-09-{id}.jsonl"));
    // cat blocks opening the FIFO, keeping a controlled argv alive without
    // launching a real agent or reading any user session/conversation.
    let child = Reap(
        Command::new("/bin/sh")
            .args(["-c", "\"$1\" resume \"$2\" 3>>\"$3\" & wait", "launcher"])
            .arg(&native)
            .arg(id)
            .arg(transcript)
            .env("CODEX_HOME", home)
            .process_group(0)
            .current_dir(directory.path())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let base = launch("/bin/sh", &[]);
    let deadline = Instant::now() + Duration::from_secs(2);
    let recipe = loop {
        let pid = child.0.id() as libc::pid_t;
        let (observation, ..) = foreground_observation(pid, &base, &[]);
        if let Some(recipe) = observation.hint.as_deref().and_then(recipe_from_hint) {
            let agent = foreground_agent(pid).expect("the foreground agent is inspectable");
            assert_eq!(agent.provider, Provider::Codex);
            assert!(process_in_foreground(&agent, pid));
            break recipe;
        }
        assert!(
            Instant::now() < deadline,
            "child argv never became available"
        );
        std::thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(Path::new(&recipe.program), native);
    assert_eq!(recipe.arguments, ["resume", id]);
    assert_eq!(
        recipe.working_directory,
        directory.path().canonicalize().unwrap()
    );
    drop(child);
    let (observation, _, no_agent) = foreground_observation(0, &base, &[]);
    assert!(observation.hint.is_none());
    assert!(!no_agent, "nothing could be read");
}

#[cfg(feature = "host")]
#[test]
fn terminal_account_settings_cover_credentials_and_routes_without_pinning_the_launcher() {
    for name in [
        "OTEL_EXPORTER_OTLP_HEADERS",
        "OTEL_EXPORTER_OTLP_ENDPOINT",
        "BETA_TRACING_ENDPOINT",
    ] {
        assert!(!terminal_account_setting(Provider::Claude, name));
    }
    for provider in Provider::ALL {
        for &name in crate::account::credential_overrides(provider) {
            assert!(
                terminal_account_setting(provider, name),
                "{provider:?} {name}"
            );
        }
        for name in ["PATH", "LANG", "HOME", "DISPLAY", "SSH_AUTH_SOCK"] {
            assert!(
                !terminal_account_setting(provider, name),
                "{provider:?} {name}"
            );
        }
    }
    for (provider, name) in [
        (Provider::Omp, "OPENAI_API_KEY"),
        (Provider::Omp, "OPENROUTER_API_KEY"),
        (Provider::Omp, "XDG_CONFIG_HOME"),
        (Provider::Muse, "XDG_CONFIG_HOME"),
        (Provider::Claude, "ANTHROPIC_BASE_URL"),
        (Provider::Claude, "ANTHROPIC_CUSTOM_HEADERS"),
        (Provider::Claude, "AWS_PROFILE"),
        (Provider::Claude, "AWS_ACCESS_KEY_ID"),
        (Provider::Claude, "GOOGLE_APPLICATION_CREDENTIALS"),
        (Provider::Codex, "OPENAI_BASE_URL"),
        (Provider::Codex, "OPENAI_ORG_ID"),
    ] {
        assert!(
            terminal_account_setting(provider, name),
            "{provider:?} {name}"
        );
    }
    assert!(!terminal_account_setting(
        Provider::Codex,
        "CODEX_MANAGED_BY_NPM"
    ));
    assert!(!terminal_account_setting(
        Provider::Claude,
        "ANTHROPIC_MODEL"
    ));
}
