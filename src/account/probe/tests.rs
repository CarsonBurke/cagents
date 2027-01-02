#[test]
fn explicit_authentication_failure_overrides_a_cached_identity() {
    let identity = Identity::default();
    assert!(!confirms_login(Some(&identity), UsageStatus::NeedsLogin));
    assert!(!confirms_login(None, UsageStatus::NeedsLogin));
    assert!(confirms_login(Some(&identity), UsageStatus::Unavailable));
    assert!(!confirms_login(None, UsageStatus::Unavailable));
    assert!(confirms_login(None, UsageStatus::Limited));
}

use super::*;
use crate::account::SignInName;

#[tokio::test]
async fn selected_home_probes_remove_inherited_credentials_but_system_keeps_them() {
    const CHILD: &str = "CAGENTS_ACCOUNT_ENV_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let directory = tempfile::tempdir().unwrap();
        // Preserve the caller's scope; override only these fixture inputs.
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child.args(["--exact", "account::probe::tests::selected_home_probes_remove_inherited_credentials_but_system_keeps_them", "--nocapture"])
            .env(CHILD, "1").env("HOME", directory.path()).env("PATH", "/usr/bin:/bin");
        for provider in Account::PROVIDERS {
            for name in super::super::credential_overrides(provider) {
                child.env(name, "fixture-only");
            }
        }
        // Requests go to a cloud provider, which keeps all that is set beside it.
        child.env("CLAUDE_CODE_USE_BEDROCK", "1");
        assert!(child.status().unwrap().success());
        return;
    }
    for provider in Account::PROVIDERS {
        let home = std::env::temp_dir();
        for account in [
            Account::system(provider),
            Account::managed(provider, uuid::Uuid::new_v4(), home.clone()),
            Account::linked(provider, uuid::Uuid::new_v4(), home.clone()),
        ] {
            let expected = if account.is_system() { "x" } else { "" };
            let script = super::super::credential_overrides(provider)
                .iter()
                .map(|name| format!("[ \"${{{name}+x}}\" = '{expected}' ] || exit 17"))
                .collect::<Vec<_>>()
                .join("\n");
            let output = command(&account, Path::new("/bin/sh"))
                .args(["-c", &script])
                .output()
                .await
                .unwrap();
            assert!(
                output.status.success(),
                "{provider:?} selected={} leaked a credential override",
                !account.is_system()
            );
        }
    }
}

/// A window started inside an agent's session must not probe as that
/// session's child, nor hand the CLI its messaging socket.
#[tokio::test]
async fn a_probe_never_runs_inside_the_session_cagents_was_started_from() {
    const CHILD: &str = "CAGENTS_PROBE_SESSION_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let directory = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "account::probe::tests::a_probe_never_runs_inside_the_session_cagents_was_started_from",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("HOME", directory.path())
            .env("PATH", "/usr/bin:/bin")
            .env("CLAUDECODE", "1")
            .env("CLAUDE_CODE_MESSAGING_SOCKET", "/run/parent.sock")
            .env("CODEX_ESCALATE_SOCKET", "/run/parent-escalate.sock")
            .env("CLAUDE_CODE_MAX_SUBAGENTS_PER_SESSION", "10")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let script = "[ -z \"${CLAUDECODE+x}${CLAUDE_CODE_MESSAGING_SOCKET+x}${CODEX_ESCALATE_SOCKET+x}\" ] || exit 17\n\
                      [ \"$CLAUDE_CODE_MAX_SUBAGENTS_PER_SESSION\" = 10 ] || exit 18";
    let output = command(&Account::system(Provider::Claude), Path::new("/bin/sh"))
        .args(["-c", script])
        .output()
        .await
        .unwrap();
    assert!(output.status.success(), "{:?}", output.status);
}

/// A check finds the plan that the key of cagents's own shell would hide, as
/// chats on it do, and keeps a key that is all there is to sign in with.
#[test]
fn a_check_goes_without_an_inherited_key_where_a_plan_is_signed_in() {
    const CHILD: &str = "CAGENTS_PROBE_SHELL_KEY_TEST";
    let account = Account::system(Provider::Claude);
    let Some(home) = std::env::var_os("HOME").filter(|_| std::env::var_os(CHILD).is_some()) else {
        let directory = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "account::probe::tests::a_check_goes_without_an_inherited_key_where_a_plan_is_signed_in",
                "--nocapture",
            ])
            .env_clear()
            .env(CHILD, "1")
            .env("HOME", directory.path())
            .env("ANTHROPIC_API_KEY", "fake-key")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    };
    let removed = |command: &Command| {
        command
            .as_std()
            .get_envs()
            .any(|(name, value)| name == "ANTHROPIC_API_KEY" && value.is_none())
    };
    let (command, shell) = prepared_command(&account, Path::new("claude"), None);
    assert!(!removed(&command) && shell.keeps_credential());

    let home = PathBuf::from(home).join(".claude");
    std::fs::create_dir(&home).unwrap();
    shell_key::store_fake_sign_in(&home);
    let (command, shell) = prepared_command(&account, Path::new("claude"), None);
    assert!(removed(&command) && !shell.keeps_credential());
    let probed = Probed::state(UsageStatus::Ok, "", 1, None);
    let Ok(probed) = note_shell_key(Ok(probed), &shell) else {
        panic!("the check succeeded");
    };
    assert_eq!(probed.snapshot.key_setting, None);
    assert_eq!(
        probed.snapshot.shell_key.unwrap().withheld,
        ["ANTHROPIC_API_KEY"]
    );
}

#[test]
fn login_history_connects_a_provider_to_its_signed_out_observation() {
    use super::super::{
        login_activity::{FIXTURE_ENV, ProcessKind},
        login_history,
    };
    let Some(root) = std::env::var_os(FIXTURE_ENV).map(PathBuf::from) else {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path();
        let bin = root.join("bin");
        std::fs::create_dir(&bin).unwrap();
        let program = bin.join("claude");
        std::fs::write(
            &program,
            "#!/bin/sh\nif [ \"$1\" = auth ]; then echo '{\"loggedIn\":false}'; fi\nexit 1\n",
        )
        .unwrap();
        make_executable(&program);
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "account::probe::tests::login_history_connects_a_provider_to_its_signed_out_observation",
            ])
            .env_clear()
            .env(FIXTURE_ENV, root)
            .env("HOME", root)
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .status()
            .unwrap();
        assert!(status.success());
        return;
    };

    SHELL_PATH
        .set(Some(root.join("bin").into_os_string()))
        .unwrap();
    let cache = Cache::installation().unwrap();
    // A fixture home outside the installation's managed namespace.
    let path = root.join("provider");
    std::fs::create_dir(&path).unwrap();
    let account = Account::linked(Provider::Claude, uuid::Uuid::new_v4(), path);
    cache
        .store_account(
            &account,
            Entry {
                identity: None,
                snapshot: UsageSnapshot::state(UsageStatus::Ok, "", 1),
                inventory_observed_at: None,
            },
        )
        .unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let outcome = runtime.block_on(run(account.clone(), Some(cache), true));
    assert!(matches!(outcome, Outcome::Answered { snapshot, .. }
        if snapshot.status == UsageStatus::NeedsLogin));
    let history = login_history::read_installation(Some(&account.id())).unwrap();
    let event = &history[0].events[0];
    assert_eq!(event.change, login_history::Change::LoginLost);
    assert!(
        event
            .processes
            .iter()
            .any(|process| { process.kind == ProcessKind::LoginStatus && process.pid > 0 })
    );
}

#[test]
fn only_the_matching_control_response_answers() {
    let success = json!({"type": "control_response", "response": {
        "subtype": "success", "request_id": "cagents-usage",
        "response": {"subscription_type": "max"}}});
    assert_eq!(
        match_control_response(&success, "cagents-usage"),
        Some(Ok(json!({"subscription_type": "max"})))
    );
    assert_eq!(match_control_response(&success, "other"), None);
    assert_eq!(
        match_control_response(
            &json!({"type": "system", "subtype": "init"}),
            "cagents-usage"
        ),
        None
    );
    let error = json!({"type": "control_response", "response": {
        "subtype": "error", "request_id": "cagents-usage", "error": "Not logged in"}});
    assert_eq!(
        match_control_response(&error, "cagents-usage"),
        Some(Err("Not logged in".into()))
    );
}

/// What a probe keeps of a listing: every model it can read, once.
#[test]
fn a_listing_keeps_each_readable_model_once() {
    let claude = json!([
        {"value": "opus", "displayName": "Opus", "supportedEffortLevels": ["high", "max"]},
        {"displayName": "no id"},
        {"value": "opus", "displayName": "again"},
        {"value": "haiku"},
    ]);
    let listed = models(claude.as_array(), Model::from_claude);
    assert_eq!(
        listed,
        [
            Model {
                id: "opus".into(),
                label: "Opus".into(),
                reasoning: vec!["high".into(), "max".into()],
            },
            Model {
                id: "haiku".into(),
                label: "haiku".into(),
                reasoning: Vec::new(),
            },
        ]
    );
    let codex = json!([{"model": "gpt-5", "displayName": "GPT-5",
        "supportedReasoningEfforts": [{"reasoningEffort": "low"}, {"effort": "odd"}]}]);
    assert_eq!(
        models(codex.as_array(), Model::from_codex),
        [Model {
            id: "gpt-5".into(),
            label: "GPT-5".into(),
            reasoning: vec!["low".into()],
        }]
    );
    assert!(models(None, Model::from_codex).is_empty());
}

fn codex_models() -> Observed<RpcResult> {
    Observed {
        observed_at: 7,
        value: Ok(json!({"data": [
            {"model":"mini", "displayName":"Mini", "isDefault":true,
             "defaultReasoningEffort":"medium", "supportedReasoningEfforts":[
                 {"reasoningEffort":"medium", "description":""},
                 {"reasoningEffort":"high", "description":"Greater reasoning depth"}]},
            {"model":"other", "defaultReasoningEffort":"high",
             "supportedReasoningEfforts":[{"reasoningEffort":"high"}]}
        ]})),
    }
}

fn codex_config(value: RpcResult) -> Observed<RpcResult> {
    Observed {
        observed_at: 8,
        value,
    }
}

#[test]
fn codex_catalog_keeps_advertised_default_efforts_for_drafts() {
    let config = codex_config(Ok(json!({"config": {"model": null}})));
    let catalog = codex_catalog(&codex_models(), Some(&config)).unwrap();
    assert_eq!(catalog.default_model.as_deref(), Some("mini"));
    assert_eq!(catalog.default_effort(None), Some("medium"));
    assert_eq!(catalog.default_effort(Some("mini")), Some("medium"));
    assert_eq!(catalog.default_effort(Some("other")), Some("high"));
    assert_eq!(catalog.observed_at, 7);
    // And what it says each level is for, where it does.
    assert_eq!(
        catalog.effort_description("mini", "high"),
        Some("Greater reasoning depth")
    );
    assert_eq!(catalog.effort_description("mini", "medium"), None);
    assert_eq!(catalog.effort_description("other", "high"), None);
}

/// Codex flags its built-in default in `model/list` even when
/// `config.toml` names another model, and runs the configured one.
#[test]
fn codex_default_is_the_configured_model_not_the_flagged_one() {
    let config = codex_config(Ok(json!({"config": {
        "model": "other", "model_reasoning_effort": "high"}})));
    let catalog = codex_catalog(&codex_models(), Some(&config)).unwrap();
    assert_eq!(catalog.default_model.as_deref(), Some("other"));
    assert_eq!(catalog.default_effort(None), Some("high"));
    // The configured effort applies to every model that offers it.
    assert_eq!(catalog.default_effort(Some("mini")), Some("high"));
}

#[test]
fn codex_default_is_unnamed_when_its_configuration_is_unknown() {
    let refused = codex_config(Err(json!({"code": -32601})));
    for config in [None, Some(&refused)] {
        let catalog = codex_catalog(&codex_models(), config).unwrap();
        assert_eq!(catalog.default_model, None);
        assert_eq!(catalog.default_effort(Some("mini")), Some("medium"));
    }
}

#[test]
fn rpc_frames_split_into_results_and_errors() {
    assert_eq!(
        rpc_result(json!({"id": 2, "result": {"a": 1}})),
        Ok(json!({"a": 1}))
    );
    assert_eq!(
        rpc_result(json!({"id": 3, "error": {"code": -1}})),
        Err(json!({"code": -1}))
    );
    assert_eq!(
        rpc_result(json!({"id": 3, "error": null, "result": 5})),
        Ok(json!(5))
    );
}

#[test]
fn observed_identity_transitions_invalidate_profile_before_adapter_availability() {
    let directory = tempfile::tempdir().unwrap();
    let cache = Cache::at(directory.path());
    let key = "claude:/fixture";
    let binding = "c".repeat(64);
    let identity = |email: &str, plan: &str| Identity {
        email: Some(email.into()),
        plan: Some(plan.into()),
        ..Identity::default()
    };
    let first = identity("fixture@example.test", "max");
    cache
        .store(
            key,
            Entry {
                identity: Some(first.clone()),
                snapshot: UsageSnapshot::state(UsageStatus::Ok, "fixture", now_ms()),
                inventory_observed_at: None,
            },
        )
        .unwrap();
    assert!(
        cache
            .store_plan_profile(
                key,
                0,
                super::super::cache::PlanProfile::new(
                    binding.clone(),
                    true,
                    Some("Ultra".into()),
                    None
                )
            )
            .unwrap()
    );
    // Plan changes and capitalization are not a different login.
    let same = identity("FIXTURE@example.test", "future-subscription");
    invalidate_changed_profile(&cache, key, Some(&same), false).unwrap();
    assert!(cache.plan_profile(key, &binding).1.is_some());
    // B is observed before adapter loading. It may never reach plan().
    let other = identity("other@example.test", "pro");
    invalidate_changed_profile(&cache, key, Some(&other), false).unwrap();
    assert!(cache.plan_profile(key, &binding).1.is_none());
    assert!(
        !cache
            .store_plan_profile(
                key,
                0,
                super::super::cache::PlanProfile::new(
                    binding.clone(),
                    true,
                    Some("Superseded".into()),
                    None
                )
            )
            .unwrap()
    );
    let epoch = cache.plan_profile(key, &binding).0;
    assert!(
        cache
            .store_plan_profile(
                key,
                epoch,
                super::super::cache::PlanProfile::new(
                    binding.clone(),
                    true,
                    Some("New login".into()),
                    None
                )
            )
            .unwrap()
    );
    invalidate_changed_profile(&cache, key, None, true).unwrap();
    assert!(cache.plan_profile(key, &binding).1.is_none());
}

#[test]
fn claude_probe_keeps_usage_plan_metadata_over_auth_without_persisting_it() {
    let auth = json!({"loggedIn":true,"email":"fixture@example.test",
        "subscriptionType":"max","planDisplayName":"Ultra","rateLimitTier":"default_claude_max_20x"});
    for display in [Some("Future Plan"), None] {
        let mut response = json!({"subscription_type":"future-subscription",
            "rate_limit_tier":"default_claude_future_subscription_17x",
            "rate_limits":{"limits":[{"kind":"session","group":"session","percent":25,"resets_at":null}]}});
        if let Some(display) = display {
            response["plan_display_name"] = json!(display);
        }
        let probed = finish_claude_probe(
            Ok(Observed {
                value: auth.clone(),
                observed_at: 1,
            }),
            Ok(ClaudeSession {
                catalog: None,
                usage: Observed {
                    value: Ok(response),
                    observed_at: 2,
                },
            }),
        )
        .unwrap();
        assert_eq!(
            probed.plan_metadata.subscription_type.as_deref(),
            Some("future-subscription")
        );
        assert_eq!(
            probed.plan_metadata.display_name.as_deref(),
            Some(display.unwrap_or("Ultra"))
        );
        assert_eq!(
            probed.plan_metadata.rate_limit_tier.as_deref(),
            Some("default_claude_future_subscription_17x")
        );
        let encoded = serde_json::to_value(probed.into_outcome()).unwrap();
        assert!(!encoded.to_string().contains("plan_metadata"));
    }
}

#[test]
fn merged_cli_plan_survives_without_an_optional_profile_lookup() {
    for (auth, mut response, expected) in [
        (
            json!({"loggedIn":true,"email":"fixture@example.test","subscriptionType":"max","planDisplayName":"Ultra"}),
            json!({"subscription_type":"max"}),
            "Ultra",
        ),
        (
            json!({"loggedIn":true,"email":"fixture@example.test","subscriptionType":"max"}),
            json!({"subscription_type":"max","plan_display_name":"Future Plan"}),
            "Future Plan",
        ),
    ] {
        response["rate_limits"] =
            json!({"limits":[{"kind":"session","group":"session","percent":25,"resets_at":null}]});
        let probed = finish_claude_probe(
            Ok(Observed {
                value: auth,
                observed_at: 1,
            }),
            Ok(ClaudeSession {
                catalog: None,
                usage: Observed {
                    value: Ok(response),
                    observed_at: 2,
                },
            }),
        )
        .unwrap();
        assert_eq!(probed.snapshot.plan.as_deref(), Some(expected));
        assert_eq!(
            probed.identity.as_ref().unwrap().plan.as_deref(),
            Some(expected)
        );
        assert_eq!(probed.snapshot.status, UsageStatus::Ok);
        let encoded = serde_json::to_value(probed.into_outcome()).unwrap();
        assert!(!encoded.to_string().contains("plan_metadata"));
    }
}

/// Usage is one of three things a check reads. Losing it leaves who is signed
/// in, on which plan, and the models.
#[test]
fn a_check_without_usage_keeps_the_login_and_models_it_read() {
    let status = || {
        Ok(Observed {
            value: json!({"loggedIn":true,"email":"fixture@example.test","subscriptionType":"max"}),
            observed_at: 1,
        })
    };
    let models = || {
        claude_catalog(&Observed {
            value: Ok(json!({"models":[{"value":"opus"}]})),
            observed_at: 2,
        })
    };
    assert!(models().is_some());

    for (usage, catalog) in [
        // The service would not say, or said nothing usable.
        (
            Ok(ClaudeSession {
                catalog: models(),
                usage: Observed {
                    value: Err("overloaded".into()),
                    observed_at: 3,
                },
            }),
            models(),
        ),
        (
            Ok(ClaudeSession {
                catalog: models(),
                usage: Observed {
                    value: Ok(json!({})),
                    observed_at: 3,
                },
            }),
            models(),
        ),
        // Claude never answered at all.
        (Err("Claude Code did not report usage in time".into()), None),
    ] {
        let Outcome::Failed(failure) = completed_probe(finish_claude_probe(status(), usage)) else {
            panic!("a check without usage has failed");
        };
        assert!(!failure.message.is_empty());
        let learned = failure.learned.unwrap();
        let identity = learned.identity.unwrap();
        assert_eq!(identity.email.as_deref(), Some("fixture@example.test"));
        assert_eq!(identity.plan.as_deref(), Some("max"));
        assert_eq!(learned.catalog, catalog);
    }
}

fn claude_reply(request: &str, response: Value) -> Value {
    json!({"type": "control_response", "response": {
        "subtype": "success", "request_id": request, "response": response}})
}

fn assert_pending<F: std::future::Future>(future: std::pin::Pin<&mut F>) {
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    assert!(future.poll(&mut context).is_pending());
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_full_claude_read_budgets_both_serial_observations() {
    let slow_answer = TIMEOUT - Duration::from_secs(1);
    for (timeout, completes) in [
        (probe_timeout(Provider::Claude, Reuse::Reading), true),
        (probe_timeout(Provider::Claude, Reuse::Never), true),
        (probe_timeout(Provider::Claude, Reuse::Refresh), true),
        (probe_timeout(Provider::Claude, Reuse::Login), false),
        (TIMEOUT, false),
    ] {
        let status = async {
            tokio::time::sleep(slow_answer).await;
            observed_json(br#"{"loggedIn":false}"#, || 1)
        };
        let usage = async {
            tokio::time::sleep(slow_answer).await;
            Ok(ClaudeSession {
                catalog: None,
                usage: Observed {
                    value: Err("Not logged in".into()),
                    observed_at: 2,
                },
            })
        };
        let result = tokio::time::timeout(timeout, read_claude_observations(status, usage)).await;
        if completes {
            assert_eq!(
                result.unwrap().unwrap().snapshot.status,
                UsageStatus::NeedsLogin
            );
        } else {
            assert!(result.is_err());
        }
    }
    assert_eq!(probe_timeout(Provider::Codex, Reuse::Reading), TIMEOUT);
    let stalled = read_claude_observations(std::future::pending(), async {
        panic!("usage must not start after auth times out")
    })
    .await;
    assert!(matches!(stalled, Err(failure) if failure.message.contains("sign-in status")));

    let signed_out = read_claude_observations(
        async { observed_json(br#"{"loggedIn":false}"#, || 1) },
        std::future::pending(),
    )
    .await
    .unwrap();
    assert_eq!(signed_out.snapshot.status, UsageStatus::NeedsLogin);
    assert_eq!(signed_out.snapshot.observed_at, 1);
}

#[tokio::test(flavor = "current_thread")]
async fn claude_matched_usage_keeps_observation_through_auth_and_close() {
    for signed_in in [true, false] {
        let clock = std::cell::Cell::new(5);
        let initialized = observed_control_response(
            &claude_reply("initialize", json!({"models": [{"value": "opus"}]})),
            "initialize",
            || clock.get(),
        )
        .unwrap();
        let catalog = claude_catalog(&initialized);
        clock.set(10);
        let usage = observed_control_response(
            &claude_reply(
                "usage",
                serde_json::from_str(include_str!(
                    "../../../fixtures/accounts/claude-get-usage.json"
                ))
                .unwrap(),
            ),
            "usage",
            || clock.get(),
        )
        .unwrap();
        let (auth_ready, auth_wait) = tokio::sync::oneshot::channel::<()>();
        let (close_ready, close_wait) = tokio::sync::oneshot::channel::<()>();
        let auth_clock = &clock;
        let auth_finished = &std::cell::Cell::new(false);
        let status = async move {
            auth_wait.await.unwrap();
            auth_finished.set(true);
            observed_json(
                &serde_json::to_vec(&json!({"loggedIn": signed_in,
                    "email": "user@example.com", "subscriptionType": "max"}))
                .unwrap(),
                || auth_clock.get(),
            )
        };
        let usage = async {
            assert!(auth_finished.get(), "usage must wait for auth");
            after_close(Ok(ClaudeSession { catalog, usage }), async {
                close_wait.await.unwrap();
            })
            .await
        };
        let mut completion = Box::pin(read_claude_observations(status, usage));
        assert_pending(completion.as_mut());
        clock.set(30);
        auth_ready.send(()).unwrap();
        assert_pending(completion.as_mut());
        clock.set(40);
        close_ready.send(()).unwrap();
        let Outcome::Answered {
            identity,
            snapshot,
            catalog,
        } = completion.await.unwrap().into_outcome()
        else {
            panic!("the matched collector must produce its ordinary answer");
        };
        assert_eq!(catalog.unwrap().observed_at, 5);
        assert_eq!(snapshot.observed_at, if signed_in { 10 } else { 30 });
        if signed_in {
            assert_eq!(identity.unwrap().email.as_deref(), Some("user@example.com"));
            assert_eq!(snapshot.plan.as_deref(), Some("max"));
            assert!(!snapshot.windows.is_empty());
            assert_ne!(snapshot.status, UsageStatus::NeedsLogin);
        } else {
            assert!(identity.is_none());
            assert_eq!(snapshot.status, UsageStatus::NeedsLogin);
            assert!(snapshot.windows.is_empty());
        }
    }

    // A matched protocol rejection has its own observation even when the
    // separate auth process failed, and a transient error remains Failed.
    for (message, expected) in [
        ("Not logged in", Some(UsageStatus::NeedsLogin)),
        ("service overloaded", None),
    ] {
        let usage = observed_control_response(
            &json!({"type":"control_response", "response": {
                "subtype":"error", "request_id":"usage", "error":message}}),
            "usage",
            || 12,
        )
        .unwrap();
        let result = finish_claude_probe(
            Err("auth transport failed".into()),
            Ok(ClaudeSession {
                catalog: None,
                usage,
            }),
        );
        if let Some(expected) = expected {
            let probed = result.unwrap();
            assert_eq!(probed.snapshot.status, expected);
            assert_eq!(probed.snapshot.observed_at, 12);
            assert!(probed.identity.is_none());
        } else {
            assert_eq!(
                result.err(),
                Some(Failure::from("Claude Code could not read usage just now"))
            );
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn codex_collector_keeps_independent_quota_and_catalog_times_through_close() {
    for models_first in [false, true] {
        for signed_in in [false, true] {
            let clock = std::cell::Cell::new(3);
            let mut answers = CodexAnswers::default();
            let listing = json!({"id":4,"result":{"data":[{"model":"gpt-5"}]}});
            if models_first {
                answers.take(listing.clone(), || clock.get());
            }
            clock.set(10);
            answers.take(
                serde_json::from_str(include_str!(
                    "../../../fixtures/accounts/codex-rate-limits-read.json"
                ))
                .unwrap(),
                || clock.get(),
            );
            clock.set(15);
            let account = if signed_in {
                serde_json::from_str(include_str!(
                    "../../../fixtures/accounts/codex-account-read.json"
                ))
                .unwrap()
            } else {
                json!({"id":2,"result":{"account":null,"requiresOpenaiAuth":true}})
            };
            answers.take(account, || clock.get());
            let (models_ready, models_wait) = tokio::sync::oneshot::channel::<()>();
            let (close_ready, close_wait) = tokio::sync::oneshot::channel::<()>();
            let models_clock = &clock;
            let collected = async move {
                models_wait.await.unwrap();
                if !models_first {
                    answers.take(listing, || models_clock.get());
                }
                Ok(answers.finish())
            };
            let mut completion = Box::pin(async {
                finish_codex_probe(
                    after_close(collected.await, async {
                        close_wait.await.unwrap();
                    })
                    .await,
                )
            });
            assert_pending(completion.as_mut());
            clock.set(20);
            models_ready.send(()).unwrap();
            assert_pending(completion.as_mut());
            clock.set(40);
            close_ready.send(()).unwrap();
            let Outcome::Answered {
                identity,
                snapshot,
                catalog,
            } = completion.await.unwrap().into_outcome()
            else {
                panic!("the matched collector must answer");
            };
            assert_eq!(
                catalog.unwrap().observed_at,
                if models_first { 3 } else { 20 }
            );
            assert_eq!(snapshot.observed_at, if signed_in { 10 } else { 15 });
            if signed_in {
                assert_eq!(identity.unwrap().plan.as_deref(), Some("prolite"));
                assert_eq!(snapshot.codex_plan_observed_at, Some(15));
                assert_eq!(snapshot.ordinary_usage_allowed, Some(true));
                assert!(!snapshot.windows.is_empty());
            } else {
                assert!(identity.is_none());
                assert_eq!(snapshot.status, UsageStatus::NeedsLogin);
            }
        }
    }
    for classified in [false, true] {
        let mut answers = CodexAnswers::default();
        answers.take(
            serde_json::from_str(include_str!(
                "../../../fixtures/accounts/codex-account-read.json"
            ))
            .unwrap(),
            || 5,
        );
        let error = if classified {
            serde_json::from_str(include_str!(
                "../../../fixtures/accounts/codex-rate-limits-401.json"
            ))
            .unwrap()
        } else {
            json!({"id":3,"error":{"code":-1,"message":"service overloaded"}})
        };
        answers.take(error, || 11);
        // Neither a missing nor an error model response creates a catalog.
        if classified {
            answers.take(json!({"id":4,"error":{"code":-1}}), || 14);
        }
        let result = finish_codex_probe(Ok(answers.finish()));
        if classified {
            let probed = result.unwrap();
            assert_eq!(probed.snapshot.status, UsageStatus::NeedsLogin);
            assert_eq!(probed.snapshot.observed_at, 11);
            assert!(probed.catalog.is_none());
            assert!(probed.identity.is_some());
        } else {
            // Who is signed in was read, and stays read.
            let failure = result.err().unwrap();
            assert_eq!(failure.message, "Codex could not read usage just now");
            let learned = failure.learned.unwrap();
            assert!(learned.identity.unwrap().plan.is_some());
            assert!(learned.catalog.is_none());
        }
    }
}

#[test]
fn codex_probe_stamps_the_response_that_actually_named_the_plan() {
    for (usage_plan, plan_at, plan) in [(None, 10, "plus"), (Some("team"), 20, "team")] {
        let mut answers = CodexAnswers::default();
        answers.take(
            json!({"id": 2, "result": {"account": {
                "type": "chatgpt", "email": "user@example.com", "planType": "plus",
            }}}),
            || 10,
        );
        answers.take(
            json!({"id": 3, "result": {
                "ordinaryUsageAllowed": true, "rateLimits": {"planType": usage_plan},
            }}),
            || 20,
        );
        let snapshot = finish_codex_probe(Ok(answers.finish())).unwrap().snapshot;
        assert_eq!(snapshot.observed_at, 20);
        assert_eq!(snapshot.plan.as_deref(), Some(plan));
        assert_eq!(snapshot.codex_plan_observed_at, Some(plan_at));
    }
}

#[test]
fn unmatched_and_duplicate_frames_keep_value_and_observation_together() {
    let calls = std::cell::Cell::new(0);
    let now = || {
        calls.set(calls.get() + 1);
        calls.get()
    };
    assert!(observed_control_response(&claude_reply("other", json!({})), "usage", now).is_none());
    let mut answers = CodexAnswers::default();
    answers.take(json!({"id":99,"result":{}}), now);
    answers.take(json!({"id":3,"method":"notification","result":{}}), now);
    assert_eq!(calls.get(), 0, "unmatched frames are not observations");
    let first = observed_control_response(
        &claude_reply("usage", json!({"value":"first"})),
        "usage",
        now,
    )
    .unwrap();
    assert_eq!(first.value.unwrap()["value"], "first");
    assert_eq!(first.observed_at, 1);
    answers.take(json!({"id":3,"result":{"value":"old"}}), now);
    answers.take(json!({"id":3,"result":{"value":"current"}}), now);
    let limits = answers.limits.as_ref().unwrap();
    assert_eq!(limits.value.as_ref().unwrap()["value"], "current");
    assert_eq!(
        limits.observed_at, 3,
        "preserve existing same-id overwrite policy"
    );
    let initialized = observed_control_response(
        &json!({"type":"control_response","response":{
        "subtype":"error","request_id":"initialize","error":"Not logged in"}}),
        "initialize",
        now,
    )
    .unwrap();
    assert!(claude_catalog(&initialized).is_none());
    let probed = finish_claude_probe(
        Err("auth failed".into()),
        Ok(ClaudeSession {
            catalog: None,
            usage: initialized,
        }),
    )
    .unwrap();
    assert_eq!(probed.snapshot.status, UsageStatus::NeedsLogin);
    assert_eq!(probed.snapshot.observed_at, 4);
    assert!(probed.catalog.is_none());
    assert_eq!(calls.get(), 4);
}

#[tokio::test(flavor = "current_thread")]
async fn claude_sparse_quota_fails_without_publishing_a_replacement_after_late_auth() {
    for (quota, expected) in [
        (Ok(json!({})), None),
        (Ok(json!({"rate_limits": null})), None),
        (
            Ok(json!({"rate_limits":{"limits":[{"kind":"weekly_scoped","percent":20}]}})),
            None,
        ),
        (
            Ok(json!({"rate_limits": {"limits": []}, "subscription_type": "max"})),
            None,
        ),
        (
            Ok(json!({"rate_limits": {"limits": [{"kind":"session","percent":"unknown"}]}})),
            None,
        ),
        (
            Ok(json!({"rate_limits_available": false, "rate_limits": null})),
            Some(UsageStatus::Unavailable),
        ),
        (
            Ok(json!({"rate_limits": {"five_hour": {"utilization": 25}}})),
            Some(UsageStatus::Ok),
        ),
        (
            Err("Unsupported control request subtype: get_usage"),
            Some(UsageStatus::Unavailable),
        ),
        (Err("Not logged in"), Some(UsageStatus::NeedsLogin)),
    ] {
        // None is an auth-transport failure, not a signed-out answer.
        for signed_in in [Some(true), Some(false), None] {
            let clock = std::cell::Cell::new(5);
            let initialized = observed_control_response(
                &claude_reply("initialize", json!({"models":[{"value":"opus"}]})),
                "initialize",
                || clock.get(),
            )
            .unwrap();
            let catalog = claude_catalog(&initialized);
            clock.set(10);
            let frame = match &quota {
                Ok(value) => claude_reply("usage", value.clone()),
                Err(message) => json!({"type":"control_response", "response": {
                    "subtype":"error", "request_id":"usage", "error": message,
                }}),
            };
            let usage = observed_control_response(&frame, "usage", || clock.get()).unwrap();
            assert_eq!(usage.observed_at, 10);
            let (auth_ready, auth_wait) = tokio::sync::oneshot::channel::<()>();
            let (close_ready, close_wait) = tokio::sync::oneshot::channel::<()>();
            let auth_clock = &clock;
            let auth = async move {
                auth_wait.await.unwrap();
                match signed_in {
                    Some(logged_in) => observed_json(&serde_json::to_vec(&json!({
                        "loggedIn": logged_in, "email":"user@example.com", "subscriptionType":"max",
                    })).unwrap(), || auth_clock.get()),
                    None => Err("synthetic auth transport failure".into()),
                }
            };
            let usage = after_close(Ok(ClaudeSession { catalog, usage }), async {
                close_wait.await.unwrap();
            });
            let mut completion = Box::pin(read_claude_observations(auth, usage));
            assert_pending(completion.as_mut());
            clock.set(30);
            auth_ready.send(()).unwrap();
            assert_pending(completion.as_mut());
            clock.set(40);
            close_ready.send(()).unwrap();
            let outcome = completed_probe(completion.await);
            let expected = if signed_in == Some(false) {
                Some(UsageStatus::NeedsLogin)
            } else {
                expected
            };
            match (expected, outcome) {
                (None, Outcome::Failed(failure)) => assert!(!failure.message.is_empty()),
                (
                    Some(status),
                    Outcome::Answered {
                        identity,
                        snapshot,
                        catalog,
                    },
                ) => {
                    assert_eq!(snapshot.status, status);
                    assert_eq!(
                        snapshot.observed_at,
                        if signed_in == Some(false) { 30 } else { 10 }
                    );
                    assert_eq!(catalog.unwrap().observed_at, 5);
                    assert_eq!(identity.is_some(), signed_in == Some(true));
                }
                (_, other) => panic!("unexpected sparse-quota/auth result: {other:?}"),
            }
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn codex_sparse_quota_fails_without_publishing_a_replacement_after_late_models() {
    for (quota, expected) in [
        (Ok(json!({})), None),
        (Ok(json!({"rateLimits": null})), None),
        (
            Ok(
                json!({"rateLimitsByLimitId":{"spark":{"limitName":"Spark","secondary":{"usedPercent":20,"windowDurationMins":10080}}}}),
            ),
            None,
        ),
        (
            Ok(json!({"rateLimitsByLimitId": {"codex": {"primary":{"usedPercent":"unknown"}}}})),
            None,
        ),
        (
            Ok(json!({"ordinaryUsageAllowed": true, "rateLimits": null})),
            Some(UsageStatus::Ok),
        ),
        (
            Ok(json!({"ordinaryUsageAllowed": false, "rateLimits": null})),
            Some(UsageStatus::Limited),
        ),
        (
            Ok(json!({"rateLimits":{"rateLimitReachedType":"rate_limit_reached"}})),
            Some(UsageStatus::Limited),
        ),
        (
            Ok(json!({"rateLimits":{"primary":{"usedPercent":25}}})),
            Some(UsageStatus::Ok),
        ),
        (
            Err(json!({"code":-32601,"message":"method not found"})),
            Some(UsageStatus::Unavailable),
        ),
        (
            Err(json!({"code":-1,"message":"401 unauthorized"})),
            Some(UsageStatus::NeedsLogin),
        ),
    ] {
        // Signed-in, signed-out, API-key and failed account/read controls.
        for account_kind in 0..4 {
            let clock = std::cell::Cell::new(10);
            let mut answers = CodexAnswers::default();
            answers.take(
                match &quota {
                    Ok(value) => json!({"id":3,"result":value}),
                    Err(error) => json!({"id":3,"error":error}),
                },
                || clock.get(),
            );
            assert_eq!(answers.limits.as_ref().unwrap().observed_at, 10);
            let (nonquota_ready, nonquota_wait) = tokio::sync::oneshot::channel::<()>();
            let (close_ready, close_wait) = tokio::sync::oneshot::channel::<()>();
            let nonquota_clock = &clock;
            let collected = async move {
                nonquota_wait.await.unwrap();
                let account = match account_kind {
                    0 => {
                        json!({"id":2,"result":{"account":{"type":"chatgpt","email":"user@example.com","planType":"pro"}}})
                    }
                    1 => json!({"id":2,"result":{"account":null,"requiresOpenaiAuth":true}}),
                    2 => {
                        json!({"id":2,"result":{"account":{"type":"apiKey"},"requiresOpenaiAuth":true}})
                    }
                    _ => {
                        json!({"id":2,"error":{"code":-1,"message":"synthetic account transport failure"}})
                    }
                };
                answers.take(account, || nonquota_clock.get());
                answers.take(
                    json!({"id":4,"result":{"data":[{"model":"gpt-5"}]}}),
                    || nonquota_clock.get(),
                );
                Ok(answers.finish())
            };
            let mut completion = Box::pin(async {
                finish_codex_probe(
                    after_close(collected.await, async {
                        close_wait.await.unwrap();
                    })
                    .await,
                )
            });
            assert_pending(completion.as_mut());
            clock.set(30);
            nonquota_ready.send(()).unwrap();
            assert_pending(completion.as_mut());
            clock.set(40);
            close_ready.send(()).unwrap();
            let outcome = completed_probe(completion.await);
            let expected = match account_kind {
                1 => Some(UsageStatus::NeedsLogin),
                2 => Some(UsageStatus::Unavailable),
                _ => expected,
            };
            match (expected, outcome) {
                (None, Outcome::Failed(failure)) => assert!(!failure.message.is_empty()),
                (
                    Some(status),
                    Outcome::Answered {
                        identity,
                        snapshot,
                        catalog,
                    },
                ) => {
                    assert_eq!(snapshot.status, status);
                    assert_eq!(
                        snapshot.observed_at,
                        if matches!(account_kind, 1 | 2) {
                            30
                        } else {
                            10
                        }
                    );
                    assert_eq!(catalog.unwrap().observed_at, 30);
                    assert_eq!(snapshot.off_plan, account_kind == 2);
                    // A key is a sign-in, though it names nobody.
                    assert_eq!(identity.is_some(), matches!(account_kind, 0 | 2));
                }
                (_, other) => panic!("unexpected sparse-quota/account result: {other:?}"),
            }
        }
    }
}

/// Codex asks for no login where another provider takes the work. Its
/// settings name that provider, also where a check fails for it.
#[test]
fn codex_on_another_provider_is_not_on_a_plan() {
    let mut answers = CodexAnswers::default();
    answers.take(
        json!({"id":2,"result":{"account":null,"requiresOpenaiAuth":false}}),
        || 1,
    );
    answers.take(json!({"id":3,"error":{"code":-1,"message":"none"}}), || 1);
    answers.take(json!({"id":4,"result":{"data":[]}}), || 1);
    let probed = name_redirect(finish_codex_probe(Ok(answers.finish())), "model_provider").unwrap();
    assert!(probed.snapshot.off_plan && probed.snapshot.pays_by_use());
    assert_eq!(
        probed.snapshot.key_setting.as_deref(),
        Some("model_provider")
    );

    let failed = name_redirect(Err("Codex failed".into()), "openai_base_url")
        .err()
        .unwrap();
    assert_eq!(
        failed.message,
        "Codex failed. Its config.toml sets openai_base_url, which changes how its requests are sent"
    );
}

/// The figures belong to the login a key in the account's settings outranks,
/// so none of them is published, and what was read about the login stays.
#[test]
fn a_key_in_the_settings_stands_in_place_of_the_plans_usage() {
    let status = || {
        Ok(Observed {
            value: json!({"loggedIn":true,"email":"fixture@example.test","subscriptionType":"max"}),
            observed_at: 1,
        })
    };
    let usage = || {
        Ok(ClaudeSession {
            catalog: None,
            usage: Observed {
                value: Ok(json!({"subscription_type":"max","rate_limits":{"limits":[
                    {"kind":"session","group":"session","percent":100,"resets_at":null}]}})),
                observed_at: 2,
            },
        })
    };
    let unchanged = charge_to_setting(finish_claude_probe(status(), usage()), None).unwrap();
    assert_eq!(unchanged.snapshot.status, UsageStatus::Limited);

    let mut read = finish_claude_probe(status(), usage()).unwrap();
    read.resets_unread(
        &Account::system(Provider::Claude),
        reset_transport::UnreadResets::ALL,
        "fixture".into(),
    );
    let failed = finish_claude_probe(status(), Err("no answer".into()));
    assert!(failed.is_err());
    for (probed, plan) in [(Ok(read), Some("max")), (failed, None)] {
        let probed = charge_to_setting(probed, Some("ANTHROPIC_API_KEY")).unwrap();
        assert!(probed.unread_resets.is_none());
        assert_eq!(
            probed.identity.as_ref().unwrap().email.as_deref(),
            Some("fixture@example.test")
        );
        let snapshot = probed.snapshot;
        assert_eq!(snapshot.status, UsageStatus::Unavailable);
        assert_eq!(snapshot.key_setting.as_deref(), Some("ANTHROPIC_API_KEY"));
        assert!(snapshot.windows.is_empty() && snapshot.resets.is_empty());
        assert_eq!(snapshot.unread_resets(), None);
        assert_eq!(snapshot.plan.is_some(), plan.is_some());
        #[cfg(feature = "host")]
        assert!(background::publishable(
            Provider::Claude,
            probed.identity.as_ref(),
            &snapshot,
            None
        ));
    }

    // A gateway leaves the figures: the login may be what pays there.
    let elsewhere =
        name_redirect(finish_claude_probe(status(), usage()), "ANTHROPIC_BASE_URL").unwrap();
    assert!(elsewhere.snapshot.payer_unknown() && !elsewhere.snapshot.plan_unused());
    assert_eq!(elsewhere.snapshot.windows.len(), 1);

    // Claude counts a key as a sign-in, so one it calls signed out is.
    let signed_out = charge_to_setting(
        finish_claude_probe(
            Ok(Observed {
                value: json!({"loggedIn":false}),
                observed_at: 1,
            }),
            usage(),
        ),
        Some("ANTHROPIC_API_KEY"),
    )
    .unwrap();
    assert_eq!(signed_out.snapshot.status, UsageStatus::NeedsLogin);
    assert_eq!(signed_out.snapshot.key_setting, None);
}

/// A fake CLI stands in for the provider's: the probe has to speak the
/// protocol, read only the answer it asked for, and leave nothing running.
#[tokio::test]
async fn a_scripted_claude_answers_through_the_stream_protocol() {
    let directory = tempfile::tempdir().unwrap();
    let script = directory.path().join("claude");
    std::fs::write(
        &script,
        r#"#!/bin/sh
if [ "$1" = auth ]; then
  echo '{"loggedIn": true, "email": "user@example.com", "subscriptionType": "max"}'
  exit 0
fi
read init
echo 'not json'
echo '{"type":"control_response","response":{"subtype":"success","request_id":"cagents-usage-initialize","response":{"models":[{"value":"opus","displayName":"Opus"}]}}}'
read usage
echo '{"type":"control_response","response":{"subtype":"success","request_id":"someone-else","response":{}}}'
echo '{"type":"control_response","response":{"subtype":"success","request_id":"cagents-usage","response":{"subscription_type":"max","rate_limits":{"limits":[{"kind":"session","group":"session","percent":25,"resets_at":null,"is_active":true}]}}}}'
sleep 30
"#,
    )
    .unwrap();
    make_executable(&script);
    let account = Account::system(Provider::Claude);
    let Probed {
        identity,
        snapshot,
        catalog,
        ..
    } = probe_claude(&account, &script).await.unwrap();
    let models = catalog.unwrap().catalog.models;
    assert_eq!(identity.unwrap().email.as_deref(), Some("user@example.com"));
    assert_eq!(models.len(), 1, "initialize listed one model");
    assert_eq!(snapshot.windows.len(), 1);
    assert!(snapshot.windows[0].binding);
    assert_eq!(snapshot.status, UsageStatus::Ok);
}

#[tokio::test]
async fn a_signed_out_claude_finishes_auth_before_reading_its_catalog() {
    let directory = tempfile::tempdir().unwrap();
    let script = directory.path().join("claude");
    std::fs::write(
        &script,
        r#"#!/bin/sh
auth_pid="${0%/*}/auth-pid"
if [ "$1" = auth ]; then
  printf '%s\n' "$$" > "$auth_pid"
  echo '{"loggedIn": false}'
  exit 1
fi
IFS= read -r pid < "$auth_pid" || exit 2
if kill -0 "$pid" 2>/dev/null; then exit 3; fi
IFS= read -r init
echo '{"type":"control_response","response":{"subtype":"success","request_id":"cagents-usage-initialize","response":{"models":[{"value":"opus"}]}}}'
IFS= read -r usage
echo '{"type":"control_response","response":{"subtype":"error","request_id":"cagents-usage","error":"Not logged in"}}'
"#,
    )
    .unwrap();
    make_executable(&script);
    let Probed {
        identity,
        snapshot,
        catalog,
        ..
    } = probe_claude(&Account::system(Provider::Claude), &script)
        .await
        .unwrap();
    assert!(identity.is_none());
    assert_eq!(snapshot.status, UsageStatus::NeedsLogin);
    assert_eq!(catalog.unwrap().catalog.models.len(), 1);
}

#[tokio::test]
async fn a_stale_codex_login_asks_for_a_login() {
    let directory = tempfile::tempdir().unwrap();
    let script = directory.path().join("codex");
    let error = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/accounts/codex-rate-limits-401.json"),
    )
    .unwrap();
    std::fs::write(
        &script,
        format!(
            r#"#!/bin/sh
read initialize
echo '{{"method":"remoteControl/status/changed","params":{{}}}}'
echo '{{"id":1,"result":{{"codexHome":"/tmp"}}}}'
read initialized
read account
read limits
read models
echo '{{"id":4,"result":{{"data":[{{"model":"gpt-5","displayName":"GPT-5"}}]}}}}'
echo '{{"id":2,"result":{{"account":{{"type":"chatgpt","email":"user@example.com","planType":"plus"}},"requiresOpenaiAuth":true}}}}'
printf '%s\n' '{}'
cat >/dev/null
"#,
            error.trim()
        ),
    )
    .unwrap();
    make_executable(&script);
    let Probed {
        identity,
        snapshot,
        catalog,
        ..
    } = probe_codex(&Account::system(Provider::Codex), &script)
        .await
        .unwrap();
    let models = catalog.unwrap().catalog.models;
    assert_eq!(identity.unwrap().plan.as_deref(), Some("plus"));
    assert_eq!(models.len(), 1, "a signed-out Codex still lists its models");
    assert_eq!(snapshot.status, UsageStatus::NeedsLogin);
    assert!(snapshot.windows.is_empty());
}

/// A check that can be killed at any moment asks Codex to renew nothing, and
/// each way Codex 0.177.1 answers for a dead login still asks for a sign-in.
#[tokio::test]
async fn a_routing_check_finds_a_dead_codex_login_without_renewing_it() {
    let account = r#"{"id":2,"result":{"account":{"type":"chatgpt","email":"user@example.com","planType":"plus"},"requiresOpenaiAuth":true}}"#;
    let unauthorized = r#"{"id":2,"error":{"code":-32603,"message":"workspace routing discovery unauthorized (401)"}}"#;
    let revoked = r#"{"id":2,"error":{"code":-32603,"message":"Your access token could not be refreshed because your refresh token was revoked. Please log out and sign in again."}}"#;
    let limits = include_str!("../../../fixtures/accounts/codex-rate-limits-401.json").trim();
    for (answer, identified) in [(account, true), (unauthorized, false), (revoked, false)] {
        let directory = tempfile::tempdir().unwrap();
        let script = directory.path().join("codex");
        std::fs::write(
            &script,
            format!(
                r#"#!/bin/sh
read initialize
echo '{{"id":1,"result":{{}}}}'
read initialized
read account
case "$account" in *refresh*) exit 7 ;; esac
printf '%s\n' '{answer}'
read limits
printf '%s\n' '{limits}'
read models
echo '{{"id":4,"result":{{"data":[]}}}}'
read config
echo '{{"id":5,"result":{{}}}}'
cat >/dev/null
"#
            ),
        )
        .unwrap();
        make_executable(&script);
        let probed = probe_codex_with_path(
            &Account::system(Provider::Codex),
            &script,
            current_search_path().as_deref(),
            true,
        )
        .await
        .unwrap();
        assert_eq!(probed.snapshot.status, UsageStatus::NeedsLogin, "{answer}");
        assert_eq!(probed.identity.is_some(), identified, "{answer}");
    }
}

#[tokio::test]
async fn codex_account_sessions_use_private_temp_directories() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = tempfile::tempdir().unwrap();
    let script = fixture.path().join("codex");
    let record = fixture.path().join("temp-dir");
    std::fs::write(
        &script,
        r#"#!/bin/sh
test "$1" = app-server || exit 1
test "$TMP" = "$TMPDIR" && test "$TEMP" = "$TMPDIR" || exit 1
printf '%s' "$TMPDIR" > "${0%/*}/temp-dir"
printf '%s\n' '{"ready":true}'
exec /bin/cat >/dev/null
"#,
    )
    .unwrap();
    make_executable(&script);
    let account = Account::system(Provider::Codex);
    let start = || {
        let mut command = command_with_path(&account, &script, None);
        command.arg("app-server").env("TMPDIR", fixture.path());
        Session::spawn_inner(command, true)
    };
    let read_temp = || PathBuf::from(OsString::from_vec(std::fs::read(&record).unwrap()));

    let mut first = start().await.unwrap();
    assert_eq!(first.next().await.unwrap()["ready"], true);
    let first_path = read_temp();
    assert!(first_path.is_absolute());
    assert_ne!(first_path, std::env::temp_dir());
    assert_eq!(
        std::fs::metadata(&first_path).unwrap().permissions().mode() & 0o777,
        0o700
    );
    std::fs::write(first_path.join("marker"), b"temporary").unwrap();

    let mut second = start().await.unwrap();
    assert_eq!(second.next().await.unwrap()["ready"], true);
    let second_path = read_temp();
    assert_ne!(first_path, second_path);
    first.close().await;
    assert!(first_path.starts_with(fixture.path().canonicalize().unwrap()));
    assert!(
        first_path.is_dir(),
        "the daemon's sweep finds out who uses it"
    );
    assert!(second_path.is_dir());
    second.close().await;
    assert!(!second_path.exists());
}

#[tokio::test]
async fn a_cli_that_exits_without_answering_is_a_failure() {
    let directory = tempfile::tempdir().unwrap();
    let script = directory.path().join("codex");
    std::fs::write(&script, "#!/bin/sh\nexit 3\n").unwrap();
    make_executable(&script);
    assert!(
        probe_codex(&Account::system(Provider::Codex), &script)
            .await
            .is_err()
    );
}

/// Signing a managed account out runs its CLI's own logout in its home,
/// and never touches the system account.
#[cfg(feature = "host")]
#[tokio::test]
async fn logout_selects_the_managed_home_and_refuses_the_system_account() {
    let directory = tempfile::tempdir().unwrap();
    let home = directory.path().join("home");
    let account = Account::managed(Provider::Codex, uuid::Uuid::new_v4(), home.clone());
    let program = directory.path().join("codex");
    let command = logout_command(&account, &program, None).unwrap();
    let command = command.as_std();
    assert_eq!(command.get_program(), program.as_os_str());
    assert!(command.get_args().eq(["logout"]));
    assert_eq!(
        command
            .get_envs()
            .find_map(|(name, value)| (name == "CODEX_HOME").then_some(value)),
        Some(Some(home.as_os_str()))
    );
    assert!(logout(Account::system(Provider::Codex)).await.is_err());
}

#[cfg(feature = "host")]
#[test]
fn explicit_signed_out_checks_reject_empty_or_malformed_answers() {
    assert!(claude_confirms_signed_out(&json!({"loggedIn": false})));
    for value in [
        json!({}),
        json!(null),
        json!({"loggedIn": true}),
        json!({"loggedIn": null}),
        json!({"loggedIn": "false"}),
    ] {
        assert!(!claude_confirms_signed_out(&value), "{value}");
    }

    for value in [
        json!({"account": null, "requiresOpenaiAuth": true}),
        json!({"account": null, "requiresOpenaiAuth": false}),
    ] {
        assert!(codex_confirms_signed_out(&value), "{value}");
    }
    for value in [
        json!({}),
        json!(null),
        json!({"account": {"type": "chatgpt", "email": "user@example.com"}}),
        json!({"account": {"type": "apiKey"}}),
        json!({"account": false}),
    ] {
        assert!(!codex_confirms_signed_out(&value), "{value}");
    }
}

#[cfg(feature = "host")]
#[test]
fn logout_confirms_signed_out_on_nonzero_exit() {
    use super::super::{
        home::Homes,
        registry::{Registered, Store},
    };
    use std::os::unix::fs::PermissionsExt;

    const CHILD: &str = "CAGENTS_LOGOUT_RECOVERY_FIXTURE";
    let Some(root) = std::env::var_os(CHILD).map(PathBuf::from) else {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let tmp = root.join("tmp");
        std::fs::create_dir(&tmp).unwrap();
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o700)).unwrap();
        let bin = root.join("bin");
        std::fs::create_dir(&bin).unwrap();
        let claude = bin.join("claude");
        std::fs::write(
            &claude,
            r#"#!/bin/sh
if [ "$1 $2" = "auth logout" ]; then
    exit 1
fi
if [ "$1 $2 $3" = "auth status --json" ]; then
    IFS= read -r status < "$CLAUDE_CONFIG_DIR/status" || true
    printf '%s' "$status"
    exit 1
fi
exit 2
"#,
        )
        .unwrap();
        make_executable(&claude);
        let codex = bin.join("codex");
        std::fs::write(
            &codex,
            r#"#!/bin/sh
if [ "$1" = logout ]; then
    exit 1
fi
if [ "$1" = app-server ]; then
    IFS= read -r mode < "$CODEX_HOME/mode" || true
    while IFS= read -r line; do
        case "$line" in
            *'"method":"initialize"'*)
                printf '%s\n' '{"id":1,"result":{"userAgent":"fixture"}}'
                ;;
            *'"method":"account/read"'*)
                case "$mode" in
                    signed-out) printf '%s\n' '{"id":2,"result":{"account":null,"requiresOpenaiAuth":true}}' ;;
                    empty) printf '%s\n' '{"id":2,"result":{}}' ;;
                    error) printf '%s\n' '{"id":2,"error":{"code":-32000,"message":"not logged in"}}' ;;
                    signed-in) printf '%s\n' '{"id":2,"result":{"account":{"type":"chatgpt","email":"user@example.com"}}}' ;;
                    crash) exit 2 ;;
                esac
                ;;
        esac
    done
    exit 0
fi
exit 2
"#,
        )
        .unwrap();
        make_executable(&codex);
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "account::probe::tests::logout_confirms_signed_out_on_nonzero_exit",
            ])
            .env_clear()
            .env(CHILD, &root)
            .env("HOME", &root)
            .env("PATH", "/usr/bin:/bin")
            .env("TMPDIR", &tmp)
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .status()
            .unwrap();
        assert!(status.success());
        return;
    };

    let search = std::env::join_paths([
        root.join("bin"),
        PathBuf::from("/usr/bin"),
        PathBuf::from("/bin"),
    ])
    .unwrap();
    SHELL_PATH.set(Some(search)).unwrap();
    let homes = Homes::installation().unwrap();
    let store = Store::installation().unwrap();
    let register_pending_sign_out = |provider| {
        let (key, home) = homes.create(provider, None).unwrap();
        store
            .update(|registry| {
                registry
                    .register(
                        Registered {
                            key,
                            provider,
                            linked_home: None,
                            label: None,
                            email: None,
                            organization: None,
                            added_at: 1,
                        },
                        &[],
                    )
                    .unwrap();
                registry.record_sign_out_pending(key);
            })
            .unwrap();
        (Account::managed(provider, key, home.clone()), home)
    };
    let (claude_account, claude_home) = register_pending_sign_out(Provider::Claude);
    let (codex_account, codex_home) = register_pending_sign_out(Provider::Codex);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    std::fs::write(claude_home.join("status"), r#"{"loggedIn":false}"#).unwrap();
    assert!(runtime.block_on(logout(claude_account.clone())).is_ok());
    for rejected in [
        "{}",
        r#"{"loggedIn":true,"email":"user@example.com"}"#,
        r#"{"loggedIn":null}"#,
        "not json",
        "",
    ] {
        std::fs::write(claude_home.join("status"), rejected).unwrap();
        let result = runtime.block_on(logout(claude_account.clone()));
        assert!(result.is_err(), "claude must refuse {rejected:?}");
    }

    std::fs::write(codex_home.join("mode"), "signed-out").unwrap();
    assert!(runtime.block_on(logout(codex_account.clone())).is_ok());
    for rejected in ["empty", "error", "signed-in", "crash"] {
        std::fs::write(codex_home.join("mode"), rejected).unwrap();
        let result = runtime.block_on(logout(codex_account.clone()));
        assert!(result.is_err(), "codex must refuse {rejected}");
    }
}

/// A shell's startup files decide where a terminal finds the CLI, and
/// may greet the reader first or leave a job running that holds the
/// output open; a shell that never answers leaves the search to this
/// process's own `PATH`, without holding anything up.
#[cfg(not(target_os = "linux"))]
#[tokio::test]
async fn the_cli_is_looked_for_where_the_readers_shell_would_look() {
    let directory = tempfile::tempdir().unwrap();
    let bin = directory.path().join("shell bin");
    std::fs::create_dir_all(&bin).unwrap();
    let cli = bin.join("codex");
    std::fs::write(&cli, "#!/bin/sh\n").unwrap();
    make_executable(&cli);
    let shell = directory.path().join("shell");
    let asked = directory.path().join("asked");
    let expected_flags = if cfg!(target_os = "macos") {
        "-il -c"
    } else {
        "-i -c"
    };
    std::fs::write(
        &shell,
        format!(
            "#!/bin/sh\n\
                 [ \"$1 $2\" = '{expected_flags}' ] || exit 9\n\
                 [ -z \"${{DISPLAY-}}${{WAYLAND_DISPLAY-}}${{SSH_ASKPASS-}}\" ] || exit 8\n\
                 printf '%s' \"$3\" > '{}'\n\
                 printf 'Welcome back\\0__cagents_path__'\n\
                 sleep 30 &\n\
                 PATH='relative:{}' eval \"$3\"\n",
            asked.display(),
            bin.display()
        ),
    )
    .unwrap();
    make_executable(&shell);
    let path = shell_path(&shell, Duration::from_secs(5)).await.unwrap();
    assert_eq!(std::fs::read_to_string(&asked).unwrap(), SHELL_PATH_COMMAND);
    assert_eq!(path, OsString::from(format!("relative:{}", bin.display())));
    assert_eq!(find_executable("codex", Some(&path)), Some(cli));
    assert_eq!(find_executable("claude", Some(&path)), None);

    let silent = directory.path().join("silent");
    std::fs::write(&silent, "#!/bin/sh\nexec sleep 30\n").unwrap();
    make_executable(&silent);
    let timeout = Duration::from_millis(200);
    let started = std::time::Instant::now();
    assert_eq!(shell_path(&silent, timeout).await, None);
    assert!(
        started.elapsed() < timeout + EXIT_GRACE,
        "a shell out of time is not given a grace to exit"
    );
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn a_shell_that_rejects_login_command_mode_still_supplies_a_path() {
    let directory = tempfile::tempdir().unwrap();
    let shell = directory.path().join("shell");
    std::fs::write(
        &shell,
        r#"#!/bin/sh
[ "$1 $2" = '-i -c' ] || exit 9
PATH=/fixture/bin eval "$3"
"#,
    )
    .unwrap();
    make_executable(&shell);
    assert_eq!(
        shell_path(&shell, Duration::from_secs(5)).await,
        Some("/fixture/bin".into())
    );
}

/// An installer that leaves the startup files alone has still installed.
#[test]
fn the_persons_own_programs_are_searched_last() {
    let own = Path::new("/home/fixture/.local/bin");
    assert_eq!(
        with_directory("/usr/bin:/bin".into(), own),
        "/usr/bin:/bin:/home/fixture/.local/bin"
    );
    let listed = "/home/fixture/.local/bin:/usr/bin";
    assert_eq!(with_directory(listed.into(), own), listed);
}

#[test]
fn the_path_is_read_past_a_greeting() {
    assert_eq!(
        path_from_output(b"Hello\nthere, no newline__cagents_path__5:/a:/b\0"),
        Some(OsString::from("/a:/b"))
    );
    assert_eq!(
        path_from_output(b"a NUL\0and __cagents_path__ named__cagents_path__2:/c\0late"),
        Some(OsString::from("/c")),
        "a greeting's NUL or marker is not the value"
    );
    assert_eq!(
        path_from_output(b"__cagents_path__22:/x__cagents_path__2:/y\0"),
        Some(OsString::from("/x__cagents_path__2:/y")),
        "a PATH that holds the marker is read whole"
    );
    assert_eq!(path_from_output(b"__cagents_path__0:\0"), None);
    assert_eq!(path_from_output(b"/a:/b\0"), None, "no marker, no value");
    assert_eq!(
        path_from_output(b"__cagents_path__4:/d\0"),
        None,
        "a value of the wrong length is not taken"
    );
    assert_eq!(
        path_from_output(b"__cagents_path__4:/d/e"),
        None,
        "a value cut off is not taken"
    );
    assert_eq!(path_from_output(b"__cagents_path__+2:/f\0"), None);
    assert_eq!(path_from_output(b""), None);
}

fn make_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn a_probe_excludes_an_alias_of_its_home_and_keeps_the_legacy_lock() {
    let directory = tempfile::tempdir().unwrap();
    let bin = directory.path().join("bin");
    let home = directory.path().join("home");
    let alias = directory.path().join("alias");
    let unrelated = directory.path().join("unrelated");
    for directory in [&bin, &home, &unrelated] {
        std::fs::create_dir(directory).unwrap();
    }
    std::os::unix::fs::symlink(&home, &alias).unwrap();
    let program = bin.join("codex");
    std::fs::write(&program, "#!/bin/sh\n").unwrap();
    make_executable(&program);

    let primary = Account::managed(Provider::Codex, uuid::Uuid::from_u128(1), home);
    let alias = Account::linked(Provider::Codex, uuid::Uuid::from_u128(2), alias);
    let unrelated = Account::managed(Provider::Codex, uuid::Uuid::from_u128(3), unrelated);
    let cache = Cache::at(directory.path().join("cache"));
    let prepare = |account: &Account| {
        prepare(
            account,
            Some(&cache),
            Reuse::Never,
            0,
            Some(bin.as_os_str()),
        )
    };
    assert_ne!(primary.id(), alias.id());
    assert_eq!(primary.cache_key(), alias.cache_key());

    let held = prepare(&primary);
    assert!(matches!(&held, Prepared::Probe { lock: Some(_), .. }));
    assert!(matches!(prepare(&alias), Prepared::Done(Outcome::Busy)));
    assert!(matches!(
        prepare(&unrelated),
        Prepared::Probe { lock: Some(_), .. }
    ));
    assert!(
        cache
            .try_probe_lock(&primary.lock_name())
            .unwrap()
            .is_none()
    );
    assert!(cache.try_probe_lock(&alias.lock_name()).unwrap().is_some());
    drop(held);
    assert!(matches!(
        prepare(&alias),
        Prepared::Probe { lock: Some(_), .. }
    ));

    let legacy_only = cache
        .try_account_probe_lock(&primary, None)
        .unwrap()
        .unwrap();
    assert!(matches!(prepare(&primary), Prepared::Done(Outcome::Busy)));
    assert!(matches!(
        prepare(&alias),
        Prepared::Probe { lock: Some(_), .. }
    ));
    drop(legacy_only);
}

/// Another window's cached answer stands in for a reading only when it
/// is a complete one: figures a running conversation advanced past the
/// inventory's reading, or an entry from before inventory stamps, would
/// otherwise pass the older plan, credits and windows off as current.
#[test]
fn only_a_complete_cached_reading_answers_an_ordinary_probe_for_usage() {
    let directory = tempfile::tempdir().unwrap();
    let bin = directory.path().join("bin");
    let home = directory.path().join("home");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let account = Account::managed(Provider::Codex, uuid::Uuid::new_v4(), home);
    let program = bin.join(account.provider.executable());
    std::fs::write(&program, "#!/bin/sh\n").unwrap();
    make_executable(&program);
    let cache = Cache::at(directory.path().join("cache"));
    let key = account.cache_key().unwrap();
    let now = now_ms();
    let observed_at = now - 1_000;
    let answers_from_cache = |inventory_observed_at, reuse| {
        cache
            .store(
                &key,
                Entry {
                    identity: None,
                    snapshot: UsageSnapshot::state(UsageStatus::Ok, "", observed_at),
                    inventory_observed_at,
                },
            )
            .unwrap();
        match prepare(&account, Some(&cache), reuse, now, Some(bin.as_os_str())) {
            Prepared::Done(Outcome::Answered { snapshot, .. }) => {
                assert_eq!(snapshot.source, UsageSource::Cache);
                true
            }
            Prepared::Probe { .. } => false,
            Prepared::Done(_) => panic!("neither a cached answer nor a probe"),
        }
    };
    let partial = Some(observed_at - 2 * STALE_AFTER);
    assert!(answers_from_cache(Some(observed_at), Reuse::Reading));
    assert!(!answers_from_cache(Some(observed_at), Reuse::Never));
    assert!(!answers_from_cache(Some(observed_at), Reuse::Refresh));
    assert!(!answers_from_cache(partial, Reuse::Reading));
    assert!(!answers_from_cache(None, Reuse::Reading));
    // Asking only who is signed in, any recent answer serves.
    assert!(answers_from_cache(partial, Reuse::Login));
    assert!(answers_from_cache(None, Reuse::Login));
}

/// An ACP account's answer stands, without starting its CLI, while
/// nothing it depends on changed and it is young enough to trust; an
/// explicit refresh, a changed sign-in record or an answer it does not
/// vouch for is probed. An agent installed but never run is signed out
/// without being started.
#[test]
fn an_acp_account_is_probed_only_when_its_answer_can_have_changed() {
    const CHILD: &str = "CAGENTS_ACP_PREPARE_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        // The child reads its homes from these, never the reader's own.
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "account::probe::tests::an_acp_account_is_probed_only_when_its_answer_can_have_changed",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("HOME", root)
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_DATA_HOME", root.join("data"))
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let root = PathBuf::from(std::env::var_os("HOME").unwrap());
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    for program in ["muse", "agy"] {
        std::fs::write(bin.join(program), "#!/bin/sh\nexit 99\n").unwrap();
        make_executable(&bin.join(program));
    }
    let muse = Account::system(Provider::Muse);
    let sign_in = inputs::muse_sign_in(&muse, &|name| std::env::var(name).ok()).unwrap();
    std::fs::create_dir_all(sign_in.parent().unwrap()).unwrap();
    std::fs::write(&sign_in, b"{}").unwrap();
    let cache = Cache::at(root.join("cache"));
    let key = muse.cache_key().unwrap();
    let path = Some(bin.as_os_str());
    let now = crate::chat::now_ms().unwrap();
    // Answered from the cache, as opposed to probed.
    let reused = |reuse| match prepare(&muse, Some(&cache), reuse, now, path) {
        Prepared::Done(Outcome::Answered { snapshot, .. }) => {
            assert_eq!(snapshot.source, UsageSource::Cache);
            assert_eq!(snapshot.observed_at, now);
            Some(snapshot.status)
        }
        Prepared::Done(_) => panic!("neither answered nor probed"),
        Prepared::Probe { .. } => None,
    };
    let Prepared::Probe { fingerprint, .. } =
        prepare(&muse, Some(&cache), Reuse::Reading, now, path)
    else {
        panic!("a first look did not probe");
    };
    let fingerprint = fingerprint.expect("Muse's inputs are read");
    // Older than another window's answer would be shared for.
    let observed_at = now - STALE_AFTER - 1;
    let store = |status| {
        let mut snapshot = UsageSnapshot::state(status, "probed", observed_at);
        snapshot.source = UsageSource::Probe;
        let entry = Entry {
            identity: None,
            snapshot,
            inventory_observed_at: Some(observed_at),
        };
        cache
            .store_observed(&key, entry, Some(fingerprint.clone()))
            .unwrap();
    };
    store(UsageStatus::Ok);
    assert_eq!(reused(Reuse::Reading), Some(UsageStatus::Ok));
    assert_eq!(reused(Reuse::Never), None);
    assert_eq!(reused(Reuse::Refresh), None);
    store(UsageStatus::NeedsLogin);
    assert_eq!(reused(Reuse::Reading), Some(UsageStatus::NeedsLogin));
    // Someone may have signed in since, so work asks before it goes elsewhere.
    assert_eq!(reused(Reuse::Routing), None);
    // No allowance changes with a subscription bought elsewhere.
    store(UsageStatus::Limited);
    assert_eq!(reused(Reuse::Reading), None);
    store(UsageStatus::Ok);
    std::fs::write(&sign_in, b"{\"signed\": \"again\"}").unwrap();
    assert_eq!(reused(Reuse::Reading), None);

    // Antigravity is installed, but has never run: no ~/.gemini.
    let agy = Account::system(Provider::Antigravity);
    match prepare(&agy, Some(&cache), Reuse::Reading, now, path) {
        Prepared::Done(Outcome::Answered { snapshot, .. }) => {
            assert_eq!(snapshot.status, UsageStatus::NeedsLogin);
            assert_eq!(
                snapshot.detail.as_deref(),
                Some("Not signed in to Antigravity")
            );
        }
        _ => panic!("an Antigravity that never ran was started"),
    }
    // The reader asking, or a sign-in's check, asks the agent anyway.
    for reuse in [Reuse::Refresh, Reuse::Never] {
        assert!(matches!(
            prepare(&agy, Some(&cache), reuse, now, path),
            Prepared::Probe { .. }
        ));
    }
    // A cached sign-in stands when the home is absent. Once the usage
    // schedule is due, even an old input fingerprint cannot skip the probe.
    let mut snapshot = UsageSnapshot::state(
        UsageStatus::Ok,
        "Antigravity does not report usage limits",
        observed_at,
    );
    snapshot.source = UsageSource::Probe;
    let key = agy.cache_key().unwrap();
    cache
        .store_observed(
            &key,
            Entry {
                identity: None,
                snapshot: snapshot.clone(),
                inventory_observed_at: Some(observed_at),
            },
            Some("old probe inputs".into()),
        )
        .unwrap();
    assert!(matches!(
        prepare(&agy, Some(&cache), Reuse::Reading, now, path),
        Prepared::Probe {
            fingerprint: None,
            ..
        }
    ));
    // A recent check is shared with other windows on the ordinary schedule.
    snapshot.observed_at = now - 1;
    cache
        .store(
            &key,
            Entry {
                identity: None,
                inventory_observed_at: Some(snapshot.observed_at),
                snapshot,
            },
        )
        .unwrap();
    assert!(matches!(
        prepare(&agy, Some(&cache), Reuse::Reading, now, path),
        Prepared::Done(Outcome::Answered { snapshot, .. })
            if snapshot.source == UsageSource::Cache
    ));
    assert!(matches!(
        prepare(&agy, Some(&cache), Reuse::Routing, now, path),
        Prepared::Probe { .. }
    ));
    // One answer that nobody is signed in serves every start that waited.
    let signed_out = Entry {
        identity: None,
        snapshot: UsageSnapshot::state(UsageStatus::NeedsLogin, "", now),
        inventory_observed_at: Some(now),
    };
    cache.store(&key, signed_out).unwrap();
    assert!(matches!(
        prepare(&agy, Some(&cache), Reuse::Routing, now, path),
        Prepared::Done(Outcome::Answered { snapshot, .. })
            if snapshot.source == UsageSource::Cache
    ));
}

/// Trying again by hand must not cost the reader the figures they had, while
/// a sign-in's check can't pass off another login's as its own.
#[test]
fn only_a_check_that_may_find_another_login_drops_earlier_figures() {
    for reuse in [Reuse::Reading, Reuse::Refresh, Reuse::Routing] {
        assert!(reuse.keeps_figures(), "{reuse:?}");
    }
    for reuse in [Reuse::Never, Reuse::Login] {
        assert!(!reuse.keeps_figures(), "{reuse:?}");
    }
}

#[test]
fn a_failed_quota_read_keeps_earlier_figures_and_publishes_the_new_plan_and_catalog() {
    let directory = tempfile::tempdir().unwrap();
    let cache = Cache::at(directory.path().join("cache"));
    let key = "agy:fixture";
    let now = now_ms();
    let mut snapshot = UsageSnapshot::state(UsageStatus::Ok, "", now);
    assert!(!cache.retain_antigravity_quota(key, now, None, None, None, None));
    snapshot.windows.push(crate::account::UsageWindow {
        key: "agy:Gemini Models:gemini-5h".into(),
        kind: crate::account::WindowKind::Scoped,
        label: "Gemini Models · 5-hour".into(),
        used: 0.3,
        resets_at: None,
        span_secs: Some(18_000),
        binding: false,
    });
    let mut entry = Entry {
        identity: Some(Identity::default()),
        snapshot,
        inventory_observed_at: Some(now),
    };
    cache
        .store_observed(key, entry.clone(), Some("fixture".into()))
        .unwrap();
    let catalog = Catalog {
        models: vec![Model {
            id: "gemini-fixture".into(),
            label: "Test model".into(),
            reasoning: Vec::new(),
        }],
        observed_at: now,
        default_model: None,
        reasoning_defaults: Default::default(),
        effort_descriptions: Default::default(),
    };
    assert!(cache.retain_antigravity_quota(
        key,
        now + 1,
        Some("Fixture Plan".into()),
        Some(SignInName::Address("me@example.test".into())),
        None,
        Some(catalog.clone().into())
    ));
    entry.snapshot.plan_display_name = Some("Fixture Plan".into());
    let identity = entry.identity.as_mut().unwrap();
    identity.plan = Some("Fixture Plan".into());
    // The figures outlive a sign-in; the name is always the current one's.
    identity.sign_in_name = Some(SignInName::Address("me@example.test".into()));
    assert_eq!(cache.load(now).get(key), Some(&entry));
    assert_eq!(cache.unchanged(key, "fixture", now + 1, 2), Some(entry));
    assert_eq!(
        cache.catalogs(now).get(&Provider::Antigravity),
        Some(&catalog)
    );
}

/// The system Claude login's two records, as the probe reads them: the
/// one in `~/.claude`, which earlier cagents launches kept, disputes the
/// login the CLI reported until a sign-in settles which is right.
#[test]
fn a_second_record_disputes_the_reported_login_until_a_sign_in_settles_it() {
    use super::super::claude::RecordedLogin;
    let directory = tempfile::tempdir().unwrap();
    let cache = Cache::at(directory.path().join("cache"));
    const NOW: u64 = 1_000_000_000;
    let key = "claude:/home/a/.claude";
    let reported = |email: &str| Identity {
        email: Some(email.into()),
        ..Identity::default()
    };
    let names = |email: &str| RecordedLogin::Login(email.into());
    let observe = |identity: Identity, observed_at: u64| {
        cache
            .store(
                key,
                Entry {
                    identity: Some(identity),
                    snapshot: UsageSnapshot::state(UsageStatus::Ok, "", observed_at),
                    inventory_observed_at: Some(observed_at),
                },
            )
            .unwrap();
    };
    let me = || reported("me@example.com");
    // Without a second record there is nothing to dispute.
    assert_eq!(
        dispute(RecordedLogin::Nobody, &cache, key, &me(), NOW),
        None
    );

    let disputed = dispute(names("other@example.com"), &cache, key, &me(), NOW);
    assert_eq!(disputed.as_deref(), Some("other@example.com"));
    observe(
        Identity {
            disputed_by: disputed,
            ..me()
        },
        1,
    );
    assert_eq!(
        dispute(names("other@example.com"), &cache, key, &me(), NOW).as_deref(),
        Some("other@example.com")
    );

    // A sign-in that cagents ran finishes; the next probe settles it.
    cache
        .settle(
            key,
            Some(super::super::cache::Settled::SignedIn { at: NOW - 1_000 }),
        )
        .unwrap();
    assert_eq!(
        dispute(names("other@example.com"), &cache, key, &me(), NOW),
        None
    );
    observe(me(), 2);
    assert_eq!(
        dispute(names("other@example.com"), &cache, key, &me(), NOW),
        None
    );

    // The second record is written by a sign-in of its own: shown again.
    let disputed = dispute(names("third@example.com"), &cache, key, &me(), NOW);
    assert_eq!(disputed.as_deref(), Some("third@example.com"));
    observe(
        Identity {
            disputed_by: disputed,
            ..me()
        },
        3,
    );
    // A record the CLI could not report, or a probe that names no login,
    // says nothing new: what was shown stays.
    assert_eq!(
        dispute(RecordedLogin::Unknown, &cache, key, &me(), NOW).as_deref(),
        Some("third@example.com")
    );
    assert_eq!(
        dispute(
            names("third@example.com"),
            &cache,
            key,
            &Identity::default(),
            NOW
        ),
        None
    );
    assert_eq!(
        dispute(names("third@example.com"), &cache, key, &me(), NOW).as_deref(),
        Some("third@example.com")
    );
    // A sign-in in the reader's own terminal changes the login the CLI's
    // record names, which settles it too.
    assert_eq!(
        dispute(
            names("third@example.com"),
            &cache,
            key,
            &reported("new@example.com"),
            NOW
        ),
        None
    );
    // Records that come to agree leave nothing settled behind.
    assert_eq!(
        dispute(
            names("new@example.com"),
            &cache,
            key,
            &reported("new@example.com"),
            NOW
        ),
        None
    );
    assert_eq!(cache.settled(key), None);
}

/// Only the login that can have a second record has one to settle, and a
/// finished sign-in settles it even when it names the login it named before.
#[test]
fn a_finished_sign_in_settles_only_the_login_with_a_second_record() {
    use super::super::{cache::Settled, claude::RecordedLogin};
    const NOW: u64 = 1_800_000_000_000;
    let directory = tempfile::tempdir().unwrap();
    let cache = Cache::at(directory.path().join("cache"));
    let unset = |name: &str| (name == "HOME").then(|| "/home/me".to_owned());
    let chosen = |name: &str| match name {
        "CLAUDE_CONFIG_DIR" => Some("/home/me/claude-config".to_owned()),
        name => unset(name),
    };
    let system = Account::system(Provider::Claude);
    let linked = Account::linked(
        Provider::Claude,
        uuid::Uuid::from_u128(2),
        "/home/me/.claude".into(),
    );
    let codex = Account::system(Provider::Codex);
    assert!(!record_sign_in_at(&system, &cache, NOW, &chosen).unwrap());
    assert!(!record_sign_in_at(&linked, &cache, NOW, &unset).unwrap());
    assert!(!record_sign_in_at(&codex, &cache, NOW, &unset).unwrap());
    for account in [&system, &linked, &codex] {
        assert_eq!(cache.settled(&account.cache_key().unwrap()), None);
    }

    let key = system.cache_key().unwrap();
    let me = Identity {
        email: Some("me@example.com".into()),
        ..Default::default()
    };
    let other = || RecordedLogin::Login("other@example.com".into());
    for _ in 0..2 {
        assert_eq!(
            dispute(other(), &cache, &key, &me, NOW).as_deref(),
            Some("other@example.com")
        );
    }
    assert!(record_sign_in_at(&system, &cache, NOW, &unset).unwrap());
    assert_eq!(cache.settled(&key), Some(Settled::SignedIn { at: NOW }));
    assert_eq!(dispute(other(), &cache, &key, &me, NOW), None);
}

/// The second record is the one the CLI itself reports with the default
/// home exported, and only the system Claude login without a home of the
/// reader's choosing has one.
#[tokio::test]
async fn the_second_record_is_read_through_the_cli_with_the_default_home_exported() {
    use super::super::claude::RecordedLogin;
    let directory = tempfile::tempdir().unwrap();
    let home = directory.path().join("home");
    std::fs::create_dir_all(home.join(".claude")).unwrap();
    let home_text = home.to_str().unwrap().to_owned();
    let environment = |name: &str| (name == "HOME").then(|| home_text.clone());
    let system = Account::system(Provider::Claude);
    let second = second_home(&system, &environment).unwrap();
    assert_eq!(second, home.join(".claude"));
    let chosen = |name: &str| match name {
        "HOME" => Some(home_text.clone()),
        "CLAUDE_CONFIG_DIR" => Some(format!("{home_text}/claude-config")),
        _ => None,
    };
    assert_eq!(second_home(&system, &chosen), None);
    // The default an earlier cagents terminal exported is no home of the
    // reader's choosing; the same value set by the reader is.
    let spelled = |terminal: bool| {
        let home_text = home_text.clone();
        move |name: &str| match name {
            "HOME" => Some(home_text.clone()),
            "CLAUDE_CONFIG_DIR" => Some(format!("{home_text}/.claude")),
            "CAGENTS_TERMINAL_ID" if terminal => Some("terminal".to_owned()),
            _ => None,
        }
    };
    assert_eq!(
        second_home(&system, &spelled(true)),
        Some(home.join(".claude"))
    );
    assert_eq!(second_home(&system, &spelled(false)), None);
    assert_eq!(
        second_home(&Account::system(Provider::Codex), &environment),
        None
    );
    let linked = Account::linked(Provider::Claude, uuid::Uuid::from_u128(2), home.clone());
    assert_eq!(second_home(&linked, &environment), None);

    let program = directory.path().join("claude");
    std::fs::write(
        &program,
        r#"#!/bin/sh
[ "$1 $2 $3" = "auth status --json" ] || exit 2
case "$CLAUDE_CONFIG_DIR" in
  */home/.claude) printf '{"loggedIn":true,"email":"other@example.com"}' ;;
  *) exit 3 ;;
esac
"#,
    )
    .unwrap();
    make_executable(&program);
    // Claude Code has not kept a record there.
    assert_eq!(
        second_login(&system, &program, None, &second).await,
        RecordedLogin::Nobody
    );
    std::fs::write(second.join(".claude.json"), "{}").unwrap();
    assert_eq!(
        second_login(&system, &program, None, &second).await,
        RecordedLogin::Login("other@example.com".into())
    );
    // A CLI that fails says nothing either way.
    let elsewhere = directory.path().join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    std::fs::write(elsewhere.join(".claude.json"), "{}").unwrap();
    assert_eq!(
        second_login(&system, &program, None, &elsewhere).await,
        RecordedLogin::Unknown
    );
}

#[tokio::test]
async fn overlapping_path_refreshes_share_one_read_and_failure_keeps_owned_readers() {
    use std::future::Future;
    let cache = ShellPathRefresh::new();
    let calls = std::cell::Cell::new(0);
    let (release, released) = tokio::sync::oneshot::channel::<()>();
    let first_path = OsString::from("/first/private/bin");
    let mut first = Box::pin(cache.refresh(|| async {
        calls.set(calls.get() + 1);
        released.await.unwrap();
        Some(first_path.clone())
    }));
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    assert!(first.as_mut().poll(&mut context).is_pending());
    let mut waiting = Box::pin(cache.refresh(|| async {
        calls.set(calls.get() + 1);
        Some(OsString::from("/must/not/read"))
    }));
    assert!(waiting.as_mut().poll(&mut context).is_pending());
    release.send(()).unwrap();
    let (first, waiting) = tokio::join!(first, waiting);
    assert_eq!(
        calls.get(),
        1,
        "overlapping requests share the settled read"
    );
    assert_eq!(first, Some(first_path.clone()));
    assert_eq!(waiting, first);
    let old_reader = cache.path().unwrap();
    let next = OsString::from("/new/installer/bin");
    assert_eq!(
        cache.refresh(|| async { Some(next.clone()) }).await,
        Some(next.clone())
    );
    assert_eq!(
        old_reader, first_path,
        "published readers retain their owned path"
    );
    assert_eq!(cache.refresh(|| async { None }).await, Some(next.clone()));
    assert_eq!(cache.path(), Some(next));
    // No process-global PATH, shell, OnceCell or environment was changed.
}

#[tokio::test]
async fn rediscovery_observes_executable_metadata_on_the_refreshed_path_without_running_it() {
    let directory = tempfile::tempdir().unwrap();
    let first = directory.path().join("old bin");
    let second = directory.path().join("new bin");
    std::fs::create_dir(&first).unwrap();
    std::fs::create_dir(&second).unwrap();
    let cache = ShellPathRefresh::new();
    let old = cache
        .refresh(|| async { Some(first.clone().into_os_string()) })
        .await
        .unwrap();
    assert!(find_executable("codex", Some(&old)).is_none());
    let codex = first.join("codex");
    std::fs::write(&codex, "not an executable program: metadata fixture only").unwrap();
    make_executable(&codex);
    assert_eq!(find_executable("codex", Some(&old)), Some(codex.clone()));
    std::fs::remove_file(codex).unwrap();
    let other = second.join("codex");
    std::fs::write(&other, "not an executable program: metadata fixture only").unwrap();
    make_executable(&other);
    let changed = cache
        .refresh(|| async { Some(second.clone().into_os_string()) })
        .await
        .unwrap();
    assert_eq!(find_executable("codex", Some(&changed)), Some(other));
    assert!(find_executable("codex", Some(&old)).is_none());
    assert_eq!(cache.refresh(|| async { None }).await, Some(changed));
    assert_eq!(
        old,
        first.into_os_string(),
        "existing readers never borrow replaced storage"
    );
}

#[tokio::test]
async fn a_prepared_probe_command_keeps_its_selected_executable_and_path_together() {
    let cache = ShellPathRefresh::new();
    let selected = cache
        .refresh(|| async { Some(OsString::from("/old/node/bin:/old/cli/bin")) })
        .await;
    let _ = cache
        .refresh(|| async { Some(OsString::from("/new/node/bin:/new/cli/bin")) })
        .await;
    let command = command_with_path(
        &Account::system(Provider::Codex),
        Path::new("/old/cli/bin/codex"),
        selected.as_deref(),
    );
    assert_eq!(
        command.as_std().get_program(),
        OsStr::new("/old/cli/bin/codex")
    );
    let path = command
        .as_std()
        .get_envs()
        .find(|(key, _)| *key == OsStr::new("PATH"))
        .unwrap()
        .1;
    assert_eq!(path, selected.as_deref());
    assert_ne!(path, cache.path().as_deref());
    let missing = command_with_path(
        &Account::system(Provider::Codex),
        Path::new("/old/cli/bin/codex"),
        None,
    );
    assert!(
        !missing
            .as_std()
            .get_envs()
            .any(|(key, _)| key == OsStr::new("PATH")),
        "a missing captured path never substitutes a later published shell path"
    );
}

/// Replacing the CLI, as an update outside cagents does, makes the next
/// draft ask the new one what it lists; until then the recent list serves.
#[test]
fn a_replaced_cli_is_asked_for_its_models_again() {
    let directory = tempfile::tempdir().unwrap();
    let bin = directory.path().join("bin");
    let home = directory.path().join("home");
    std::fs::create_dir(&bin).unwrap();
    std::fs::create_dir(&home).unwrap();
    let install = |contents: &str| {
        let staged = bin.join("staged");
        std::fs::write(&staged, contents).unwrap();
        make_executable(&staged);
        std::fs::rename(&staged, bin.join("claude")).unwrap();
    };
    install("#!/bin/sh\n");
    let path = Some(bin.as_os_str());
    let account = Account::linked(Provider::Claude, uuid::Uuid::new_v4(), home);
    let cache = Cache::at(directory.path().join("cache"));
    let now = now_ms();
    let read = || models::prepare(&account, Some(&cache), now, path).unwrap();
    let asks = || matches!(read(), models::Setup::Read(_));
    assert!(asks(), "nothing is known yet");
    let listed = CatalogObservation {
        probed: true,
        ..Catalog {
            models: vec![Model {
                id: "opus".into(),
                label: "Opus".into(),
                reasoning: Vec::new(),
            }],
            observed_at: now,
            default_model: None,
            reasoning_defaults: Default::default(),
            effort_descriptions: Default::default(),
        }
        .into()
    };
    // Another reader has the account until its list is cached.
    let key = account.cache_key();
    let held = cache
        .try_account_probe_lock(&account, key.as_deref())
        .unwrap();
    assert!(matches!(read(), models::Setup::Busy));
    cache
        .store_account_catalog(
            key.as_deref().unwrap(),
            Provider::Claude,
            program_fingerprint(&bin.join("claude")).as_deref(),
            listed.clone(),
        )
        .unwrap();
    assert!(matches!(read(), models::Setup::Listed(current) if current == listed));
    drop(held);
    assert!(matches!(read(), models::Setup::Listed(_)));
    install("#!/bin/sh\n# a newer version\n");
    let reading = read();
    assert!(matches!(reading, models::Setup::Read(_)));
    assert!(matches!(read(), models::Setup::Busy), "one read at a time");
    assert!(
        cache
            .try_account_probe_lock(&account, key.as_deref())
            .unwrap()
            .is_some(),
        "a usage probe need not wait for it"
    );
}

/// A provider that won't report usage just now still lists its models.
#[tokio::test]
async fn models_are_read_without_asking_for_usage() {
    let directory = tempfile::tempdir().unwrap();
    let program = directory.path().join("claude");
    let asked = directory.path().join("asked");
    std::fs::write(
        &program,
        format!(
            "#!/bin/sh\nwhile read -r line; do\n\
             printf '%s\\n' \"$line\" >>'{}'\n\
             printf '%s\\n' '{{\"type\":\"control_response\",\"response\":{{\"subtype\":\"success\",\
             \"request_id\":\"cagents-usage-initialize\",\"response\":{{\"models\":[{{\"value\":\"opus\",\
             \"displayName\":\"Opus\"}}]}}}}}}'\ndone\n",
            asked.display()
        ),
    )
    .unwrap();
    make_executable(&program);
    let account = Account::linked(
        Provider::Claude,
        uuid::Uuid::new_v4(),
        directory.path().to_owned(),
    );
    let listed = models::claude(&account, &program, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(listed.models[0].id, "opus");
    let asked = std::fs::read_to_string(asked).unwrap();
    assert_eq!(asked.lines().count(), 1, "{asked}");
    assert!(asked.contains("initialize"));
}

/// Omp lists its models before any turn, in chunks, and names the model a new
/// session starts on.
#[tokio::test]
async fn omp_lists_its_models_without_a_conversation() {
    use base64::{Engine, engine::general_purpose::STANDARD};

    let directory = tempfile::tempdir().unwrap();
    let program = directory.path().join("omp");
    let asked = directory.path().join("asked");
    let frame = json!({
        "id": "get_available_models", "type": "response",
        "command": "get_available_models", "success": true,
        "data": {"models": [
            {"provider": "anthropic", "id": "opus", "name": "Opus", "reasoning": true,
             "thinking": {"efforts": ["low", "high"]}},
            {"provider": "openai", "id": "mini", "reasoning": false},
        ]},
    })
    .to_string();
    let (first, last) = frame.as_bytes().split_at(frame.len() / 2);
    let chunks: String = [first, last]
        .iter()
        .enumerate()
        .map(|(index, part)| {
            let chunk = json!({
                "type": "rpc_chunk", "chunkId": "rpc-1", "index": index, "count": 2,
                "byteLength": frame.len(), "data": STANDARD.encode(part),
            });
            format!(" '{chunk}'")
        })
        .collect();
    std::fs::write(
        &program,
        format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >'{asked}'
printf '%s\n' '{{"type":"ready"}}' '{{"type":"available_commands_update"}}'
while read -r line; do
    printf '%s\n' "$line" >>'{asked}'
    case "$line" in
        *negotiate_protocol*) printf '%s\n' '{{"type":"response","command":"negotiate_protocol","success":true,"data":{{"protocolVersion":2}}}}' ;;
        *get_state*) printf '%s\n' '{{"type":"response","command":"get_state","success":true,"data":{{"model":{{"provider":"openai","id":"mini"}}}}}}' ;;
        *get_available_models*) printf '%s\n'{chunks} ;;
    esac
done
"#,
            asked = asked.display()
        ),
    )
    .unwrap();
    make_executable(&program);
    let listed = models::omp(&Account::system(Provider::Omp), &program, None)
        .await
        .unwrap()
        .unwrap();
    assert!(listed.probed);
    assert_eq!(listed.default_model.as_deref(), Some("openai/mini"));
    let listed: Vec<_> = listed
        .models
        .iter()
        .map(|model| {
            (
                model.id.as_str(),
                model.label.as_str(),
                model.reasoning.join(" "),
            )
        })
        .collect();
    assert_eq!(
        listed,
        [
            ("anthropic/opus", "Opus", "off auto low high".to_owned()),
            ("openai/mini", "mini", String::new()),
        ]
    );
    let asked = std::fs::read_to_string(asked).unwrap();
    assert!(asked.starts_with("--mode rpc --no-session "), "{asked}");
    assert_eq!(asked.lines().count(), 4, "{asked}");
}
