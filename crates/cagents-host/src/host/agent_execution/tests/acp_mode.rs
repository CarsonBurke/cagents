use super::*;
use serde_json::Value;

#[path = "../../../../tests/support/acp_settings.rs"]
mod acp_settings;
mod kept_sandbox;

pub(in crate::host) fn install_fixture_provider(
    root: &Path,
    program: &str,
    shape: &str,
) -> std::path::PathBuf {
    let state = root.join("acp").join(shape);
    std::fs::create_dir_all(&state).unwrap();
    let executable = root.join("bin").join(program);
    std::fs::write(
        &executable,
        format!(
            r#"#!/bin/sh
export FAKE_ACP_SHAPE={shape}
export FAKE_ACP_STATE="$HOME/../acp/{shape}"
export FAKE_ACP_LOG="$FAKE_ACP_STATE/frames.log"
printf '%s\n' "$@" > "$FAKE_ACP_STATE/arguments"
exec /usr/bin/python3 "$HOME/../fake-acp-agent.py" "$@"
"#
        ),
    )
    .unwrap();
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
    state
}

fn frames(state: &Path) -> Vec<Value> {
    std::fs::read_to_string(state.join("frames.log"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

pub(in crate::host) fn install_fixture_scripts(root: &Path) {
    std::fs::write(root.join(".cagents-fixture-root"), "").unwrap();
    std::fs::create_dir(root.join("scripts")).unwrap();
    std::fs::write(
        root.join("scripts/fixture_home.py"),
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../scripts/fixture_home.py"
        )),
    )
    .unwrap();
    std::fs::write(
        root.join("fake-acp-agent.py"),
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/fixtures/fake-acp-agent.py"
        )),
    )
    .unwrap();
}

/// Opportunistic idle retirement returns `Ok(false)` while a trailing control
/// response (such as a follow-up `thought_level` setter) is still in flight or
/// advances the resident generation between reading it and `grant_idle_close`.
/// Retry at the latest generation until the provider settles idle and parks.
fn retire_idle_provider(handle: &chat::runtime::Handle) {
    eventually(
        || {
            handle
                .try_retire_idle_provider(
                    handle.resident_generation(),
                    crate::daemon::owned_children::DetachedWork::Spare,
                )
                .unwrap()
        },
        "idle ACP provider did not retire",
    );
}

#[test]
fn delegated_acp_provider_confirms_its_mode_before_receiving_a_prompt() {
    if isolated("host::agent_execution::tests::acp_mode::delegated_acp_provider_confirms_its_mode_before_receiving_a_prompt").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    install_fixture_scripts(root);
    let agy = install_fixture_provider(root, "agy", "agy");
    let muse = install_fixture_provider(root, "muse", "muse");
    std::fs::write(agy.join("initial-mode"), "auto").unwrap();
    let agy_settings = crate::agent::antigravity::settings_path(None, &root.join("home"));
    std::fs::create_dir_all(agy_settings.parent().unwrap()).unwrap();
    std::fs::write(agy_settings, r#"{"toolPermission":"always-proceed"}"#).unwrap();
    let person = Authority::default();
    let spawn = |authority: &Authority,
                 key: &str,
                 provider,
                 mode: Option<&str>,
                 settings: Option<(&str, &str)>| {
        let mut request = request.clone();
        let Destination::New(spec) = &mut request.destination else {
            unreachable!()
        };
        spec.provider = provider;
        spec.permission_mode = mode.map(str::to_owned);
        if let Some((model, effort)) = settings {
            spec.model = Some(model.into());
            spec.reasoning_effort = Some(effort.into());
        }
        request.idempotency_key = key.into();
        submit(&host, authority, request).unwrap()
    };
    let parent = spawn(&person, "parent", Provider::Claude, Some("default"), None);
    assert_eq!(settled(&host, parent.run.id).state, State::Succeeded);
    let caller = agent_authority(&host, parent.agent.id);

    for (provider, mode, state, settings, expected) in [
        (
            Provider::Antigravity,
            "default",
            &agy,
            Some(("gemini-3.8-flash", "medium")),
            &[
                ("model", "gemini-3.8-flash"),
                ("thought_level", "medium"),
                ("mode", "default"),
            ][..],
        ),
        (
            Provider::Muse,
            "manual",
            &muse,
            None,
            &[("mode", "promptUnmatched")][..],
        ),
    ] {
        let requested = (provider != Provider::Antigravity).then_some(mode);
        let child = spawn(&caller, mode, provider, requested, settings);
        assert_eq!(child.agent.spec.permission_mode.as_deref(), Some(mode));
        let run = settled(&host, child.run.id);
        assert_eq!(run.state, State::Succeeded, "{run:?}");
        assert!(
            !std::fs::read_to_string(state.join("arguments"))
                .unwrap()
                .lines()
                .any(|argument| argument == crate::agent::antigravity::BYPASS_SWITCH)
        );
        let frames = frames(state);
        let prompt = frames
            .iter()
            .position(|frame| frame["method"] == "session/prompt")
            .unwrap();
        let set = frames[..prompt]
            .iter()
            .filter(|frame| frame["method"] == "session/set_config_option")
            .map(|frame| {
                let params = &frame["params"];
                (
                    params["configId"].as_str().unwrap(),
                    params["value"].as_str().unwrap(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(set, expected);
        assert!(close(&host, &caller, child.agent.id).unwrap().closed);
    }

    let first = frames(&agy).len();
    let planned = spawn(
        &caller,
        "plan",
        Provider::Antigravity,
        Some("plan"),
        Some(("gemini-4-neon", "high")),
    );
    let run = settled(&host, planned.run.id);
    assert_eq!(run.state, State::Succeeded, "{run:?}");
    let followup = "Describe the tradeoffs without making changes.";
    let (sent, _) = prompt(
        &host,
        &caller,
        Submit {
            name: None,
            destination: Destination::Existing(planned.agent.id),
            prompt: followup.into(),
            idempotency_key: "plan-followup".into(),
        },
        false,
    )
    .unwrap();
    let run = settled(&host, sent.run.id);
    assert_eq!(run.state, State::Succeeded, "{run:?}");
    acp_settings::assert_turns(
        &frames(&agy)[first..],
        &[
            ("model", "gemini-4-neon"),
            ("thought_level", "high"),
            ("mode", "plan"),
        ],
        &[request.prompt.as_str(), followup],
    );
    assert!(close(&host, &caller, planned.agent.id).unwrap().closed);

    for (marker, contents, error, requested) in [
        ("unavailable-mode", "plan", "does not offer the mode", false),
        ("reject-mode", "", "Mode change refused by fixture", true),
        ("ignore-mode", "", "did not confirm permission mode", true),
    ] {
        std::fs::write(agy.join(marker), contents).unwrap();
        let first = frames(&agy).len();
        let child = spawn(&caller, marker, Provider::Antigravity, Some("plan"), None);
        let run = settled(&host, child.run.id);
        assert_eq!(run.state, State::Failed, "{run:?}");
        assert!(
            run.result
                .diagnostic
                .as_deref()
                .is_some_and(|text| text.contains(error)),
            "{run:?}"
        );
        assert!(run.provider_key.is_none(), "{run:?}");
        let received = frames(&agy);
        assert!(
            !received[first..]
                .iter()
                .any(|frame| frame["method"] == "session/prompt")
        );
        assert_eq!(
            received[first..].iter().any(|frame| {
                frame["method"] == "session/set_config_option" && frame["params"]["value"] == "plan"
            }),
            requested
        );
        assert!(close(&host, &caller, child.agent.id).unwrap().closed);
        std::fs::remove_file(agy.join(marker)).unwrap();
    }
    assert!(close(&host, &person, parent.agent.id).unwrap().closed);
}

#[test]
fn a_strict_antigravity_lead_delegates_only_children_that_ask() {
    if isolated("host::agent_execution::tests::acp_mode::a_strict_antigravity_lead_delegates_only_children_that_ask").is_some() {
        return;
    }
    use crate::agent_execution::permission::Tier;

    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    install_fixture_scripts(root);
    install_fixture_provider(root, "agy", "agy");
    let provider = Provider::Antigravity;
    let system_settings = crate::agent::antigravity::settings_path(None, &root.join("home"));
    std::fs::create_dir_all(system_settings.parent().unwrap()).unwrap();
    std::fs::write(&system_settings, r#"{"toolPermission":"strict"}"#).unwrap();

    let key = uuid::Uuid::new_v4();
    let linked_home = root.join("linked-agy");
    let token = crate::agent::antigravity::oauth_token(&linked_home);
    std::fs::create_dir_all(token.parent().unwrap()).unwrap();
    std::fs::write(token, "fixture sign-in").unwrap();
    std::fs::create_dir(linked_home.join("fixture")).unwrap();
    Store::installation()
        .unwrap()
        .update(|accounts| {
            accounts
                .register(
                    crate::account::registry::Registered {
                        key,
                        provider,
                        linked_home: Some(linked_home.clone()),
                        label: Some("Other fixture account".into()),
                        email: None,
                        organization: None,
                        added_at: 0,
                    },
                    &[],
                )
                .unwrap();
        })
        .unwrap();
    let system = Account::system(provider).id();
    let linked = Account::linked(provider, key, linked_home).id();
    let auto = |id, account| {
        let mut request = request.clone();
        let Destination::New(spec) = &mut request.destination else {
            unreachable!()
        };
        spec.provider = provider;
        spec.account = Some(account);
        spec.permission_mode = Some("auto".into());
        request.idempotency_key = String::from(id);
        request
    };
    let person = Authority::default();
    let strict = submit(&host, &person, auto("strict-lead", system.clone())).unwrap();
    assert_eq!(settled(&host, strict.run.id).state, State::Succeeded);
    let strict_authority = agent_authority(&host, strict.agent.id);

    // A later account settings edit doesn't change the strict policy this
    // lead runs with, even though its ACP mode itself is Auto: it counts as
    // asking, so it starts a child, on any account, that asks too (#7859).
    std::fs::write(&system_settings, r#"{"toolPermission":"request-review"}"#).unwrap();
    assert_eq!(
        caller_ceiling(&host, &strict_authority)
            .unwrap()
            .unwrap()
            .tier(),
        Tier::Ask
    );
    let failure = submit(&host, &strict_authority, auto("auto", linked.clone())).unwrap_err();
    assert!(String::from(failure).contains("runs in auto mode with strict review"),);
    let mut asking = auto("default", linked.clone());
    let Destination::New(spec) = &mut asking.destination else {
        unreachable!()
    };
    spec.permission_mode = Some("default".into());
    let asking = submit(&host, &strict_authority, asking).unwrap();
    assert_eq!(settled(&host, asking.run.id).state, State::Succeeded);
    assert!(
        close(&host, &strict_authority, asking.agent.id)
            .unwrap()
            .closed
    );

    let ordinary = submit(&host, &person, auto("ordinary-lead", system)).unwrap();
    assert_eq!(settled(&host, ordinary.run.id).state, State::Succeeded);
    let ordinary_authority = agent_authority(&host, ordinary.agent.id);
    assert_eq!(
        caller_ceiling(&host, &ordinary_authority)
            .unwrap()
            .unwrap()
            .tier(),
        Tier::AutoRun
    );
    let child = submit(&host, &ordinary_authority, auto("allowed-child", linked)).unwrap();
    assert_eq!(settled(&host, child.run.id).state, State::Succeeded);

    assert!(
        close(&host, &ordinary_authority, child.agent.id)
            .unwrap()
            .closed
    );
    assert!(close(&host, &person, ordinary.agent.id).unwrap().closed);
    assert!(close(&host, &person, strict.agent.id).unwrap().closed);
}

/// A conversation kept in a helper reports the same mode as one kept here,
/// so what else restricts it has to come from its helper.
#[test]
fn an_antigravity_lead_in_a_helper_gives_its_children_no_more_than_its_helper_says() {
    if isolated("host::agent_execution::tests::acp_mode::an_antigravity_lead_in_a_helper_gives_its_children_no_more_than_its_helper_says").is_some() {
        return;
    }
    use crate::agent_execution::permission::{Restriction, Tier};

    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    install_fixture_scripts(root);
    install_fixture_provider(root, "agy", "agy");
    let auto = |id: &str| {
        let mut request = request.clone();
        let Destination::New(spec) = &mut request.destination else {
            unreachable!()
        };
        spec.provider = Provider::Antigravity;
        spec.permission_mode = Some("auto".into());
        request.idempotency_key = id.to_owned();
        request
    };
    let person = Authority::default();
    let lead = submit(&host, &person, auto("lead")).unwrap();
    assert_eq!(settled(&host, lead.run.id).state, State::Succeeded);
    let lead_authority = agent_authority(&host, lead.agent.id);
    let (record, _) = status(&host, &person, lead.agent.id).unwrap();
    let Some(HostedSession::Chat(session)) = record.session else {
        panic!("the fixture made no conversation");
    };
    let local = live_chat(&host, &session).unwrap();
    let (retained, helper) = crate::chat::runtime::Handle::fixture_scripted(
        &session,
        Err("the fixture has no account".into()),
    );
    helper.script.lock().unwrap().snapshot = local.snapshot(None);
    let keep_by = |handle: &crate::chat::runtime::Handle| {
        let mut state = host.lock().unwrap();
        let record = state.chats.get_mut(&session.id).unwrap();
        record.set_handle_for_test(handle.clone());
    };
    keep_by(&retained);
    let tier = || {
        caller_ceiling(&host, &lead_authority)
            .unwrap()
            .unwrap()
            .tier()
    };
    assert_eq!(tier(), Tier::AutoRun);

    helper.script.lock().unwrap().delegation_restrictions = vec![Restriction::StrictReview];
    assert_eq!(tier(), Tier::Ask);
    let failure = submit(&host, &lead_authority, auto("strict-child")).unwrap_err();
    assert!(String::from(failure).contains("runs in auto mode with strict review"));

    // One that doesn't say may be restricted by anything.
    helper.script.lock().unwrap().predates_restrictions = true;
    assert_eq!(tier(), Tier::Ask);
    let failure = submit(&host, &lead_authority, auto("untold-child")).unwrap_err();
    assert!(
        String::from(failure).contains("runs in auto mode with settings cagents couldn't read")
    );

    keep_by(&local);
    assert!(close(&host, &person, lead.agent.id).unwrap().closed);
}

/// A Muse agent's full access has no sandbox, which only the process that runs
/// can say: one of a release before this keeps it in the same mode.
#[test]
fn a_muse_lead_has_full_access_only_where_its_process_has_no_sandbox() {
    if isolated("host::agent_execution::tests::acp_mode::a_muse_lead_has_full_access_only_where_its_process_has_no_sandbox").is_some() {
        return;
    }
    use crate::agent_execution::permission::{Restriction, Tier};

    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    install_fixture_scripts(root);
    install_fixture_provider(root, "muse", "muse");
    let in_mode = |id: &str, mode: &str| {
        let mut request = request.clone();
        let Destination::New(spec) = &mut request.destination else {
            unreachable!()
        };
        spec.provider = Provider::Muse;
        spec.permission_mode = Some(mode.into());
        request.idempotency_key = id.to_owned();
        request
    };
    let bypass = chat::ANTIGRAVITY_BYPASS;
    let person = Authority::default();
    let lead = submit(&host, &person, in_mode("lead", bypass)).unwrap();
    assert_eq!(settled(&host, lead.run.id).state, State::Succeeded);
    let authority = agent_authority(&host, lead.agent.id);
    let ceiling = || caller_ceiling(&host, &authority).unwrap().unwrap();
    assert_eq!(ceiling().tier(), Tier::Full);
    assert_eq!(ceiling().sandbox(), None);

    let (record, _) = status(&host, &person, lead.agent.id).unwrap();
    let Some(HostedSession::Chat(session)) = record.session else {
        panic!("the fixture made no conversation");
    };
    let local = live_chat(&host, &session).unwrap();
    assert_eq!(local.permission_mode().as_deref(), Some(bypass));
    let (retained, helper) = crate::chat::runtime::Handle::fixture_scripted(
        &session,
        Err("the fixture has no account".into()),
    );
    helper.script.lock().unwrap().snapshot = local.snapshot(None);
    let keep_by = |handle: &crate::chat::runtime::Handle| {
        let mut state = host.lock().unwrap();
        let record = state.chats.get_mut(&session.id).unwrap();
        record.set_handle_for_test(handle.clone());
    };
    keep_by(&retained);
    // An earlier release's helper: nothing restricts it, and no word of the
    // sandbox that it has. Wherever the conversation goes on from there, it is
    // taken to be in the sandbox.
    let sandboxed = crate::agent::muse::SANDBOXED_ALLOW_ALL;
    assert_eq!(retained.permission_mode().as_deref(), Some(sandboxed));
    let offered = retained
        .snapshot(None)
        .unwrap()
        .capabilities
        .permission_modes;
    assert!(offered.iter().any(|mode| mode == sandboxed));
    assert!(!offered.iter().any(|mode| mode == bypass));
    assert_eq!(ceiling().tier(), Tier::AutoEdit);
    assert_eq!(
        ceiling().sandbox().as_deref(),
        Some("inside Muse's sandbox")
    );
    for refused in [bypass, "never"] {
        let failure = submit(&host, &authority, in_mode("open-child", refused)).unwrap_err();
        assert!(
            String::from(failure).contains("inside a sandbox"),
            "{refused}"
        );
    }
    helper.script.lock().unwrap().sandbox_lifted = Some(true);
    retained.refresh_retained_state().unwrap();
    assert_eq!(retained.permission_mode().as_deref(), Some(bypass));
    assert_eq!(ceiling().tier(), Tier::Full);
    let mut script = helper.script.lock().unwrap();
    script.sandbox_lifted = Some(false);
    script.delegation_restrictions = vec![Restriction::Sandbox];
    drop(script);
    assert_eq!(ceiling().tier(), Tier::AutoEdit);

    keep_by(&local);
    assert!(close(&host, &person, lead.agent.id).unwrap().closed);
}

#[test]
fn a_sandboxed_antigravity_lead_passes_sandbox_to_its_antigravity_child() {
    if isolated("host::agent_execution::tests::acp_mode::a_sandboxed_antigravity_lead_passes_sandbox_to_its_antigravity_child").is_some() {
        return;
    }
    use crate::agent_execution::permission::Tier;

    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    install_fixture_scripts(root);
    install_fixture_provider(root, "agy", "agy");
    let system_settings = crate::agent::antigravity::settings_path(None, &root.join("home"));
    std::fs::create_dir_all(system_settings.parent().unwrap()).unwrap();
    std::fs::write(&system_settings, r#"{"enableTerminalSandbox":true}"#).unwrap();

    let agy_auto = |id: &str| {
        let mut req = request.clone();
        let Destination::New(spec) = &mut req.destination else {
            unreachable!()
        };
        spec.provider = Provider::Antigravity;
        spec.permission_mode = Some("auto".into());
        req.idempotency_key = id.to_owned();
        req
    };
    let person = Authority::default();
    let lead = submit(&host, &person, agy_auto("sandboxed-lead")).unwrap();
    assert_eq!(settled(&host, lead.run.id).state, State::Succeeded);
    let lead_authority = agent_authority(&host, lead.agent.id);

    // Sandboxed Antigravity ranks as AutoEdit across providers (#7872).
    let lead_ceiling = caller_ceiling(&host, &lead_authority).unwrap().unwrap();
    assert_eq!(lead_ceiling.tier(), Tier::AutoEdit);
    assert_eq!(
        lead_ceiling.keeps_sandbox(),
        crate::agent_execution::permission::KeepsSandbox::Yes
    );
    assert!(!lead_ceiling.may_approve());

    // It cannot start an unsandboxed Claude bypassPermissions child.
    let mut claude_bypass = request.clone();
    let Destination::New(spec) = &mut claude_bypass.destination else {
        unreachable!()
    };
    spec.provider = Provider::Claude;
    spec.permission_mode = Some("bypassPermissions".into());
    claude_bypass.idempotency_key = "claude-bypass".into();
    assert!(submit(&host, &lead_authority, claude_bypass).is_err());

    // It can start an Antigravity child in `auto`, which inherits `--sandbox`.
    let child = submit(&host, &lead_authority, agy_auto("sandboxed-child")).unwrap();
    assert_eq!(settled(&host, child.run.id).state, State::Succeeded);
    let (record, _) = status(&host, &lead_authority, child.agent.id).unwrap();
    let Some(HostedSession::Chat(session)) = record.session else {
        panic!("expected chat session for Antigravity child");
    };
    assert!(
        crate::agent::antigravity::names_sandbox(&session.launch.recipe.arguments),
        "child launch should inherit --sandbox: {:?}",
        session.launch.recipe.arguments
    );
    let child_authority = agent_authority(&host, child.agent.id);
    assert_eq!(
        caller_ceiling(&host, &child_authority)
            .unwrap()
            .unwrap()
            .tier(),
        Tier::AutoEdit
    );

    assert!(
        close(&host, &lead_authority, child.agent.id)
            .unwrap()
            .closed
    );
    assert!(close(&host, &person, lead.agent.id).unwrap().closed);
}

#[test]
fn a_late_follow_up_interrupt_leaves_the_next_interactive_turn_running() {
    if isolated("host::agent_execution::tests::acp_mode::a_late_follow_up_interrupt_leaves_the_next_interactive_turn_running").is_some() {
        return;
    }
    let (host, mut request, path) = fixture();
    let root = path.parent().unwrap();
    install_fixture_scripts(root);
    let peer = install_fixture_provider(root, "muse", "muse");
    let Destination::New(spec) = &mut request.destination else {
        unreachable!()
    };
    spec.provider = Provider::Muse;
    spec.permission_mode = Some("manual".into());
    let person = Authority::default();
    let first = submit(&host, &person, request.clone()).unwrap();
    assert_eq!(settled(&host, first.run.id).state, State::Succeeded);
    let agent = first.agent.id;
    let (record, _) = status(&host, &person, agent).unwrap();
    let Some(HostedSession::Chat(session)) = record.session else {
        panic!("fixture did not create a conversation");
    };
    let handle = live_chat(&host, &session).unwrap();
    let chat = |request| crate::host::chat::process(&host, 17, request).unwrap();
    chat(ClientRequest::ChatAttach {
        session: session.clone(),
    });
    let command = |command| {
        assert!(matches!(
            chat(ClientRequest::ChatCommand {
                chat_id: session.id,
                command
            }),
            ServerResponse::Accepted,
        ));
    };
    let ask = |text: &str, mode| {
        command(Command::Prompt {
            text: text.into(),
            mode,
            attachments: Vec::new(),
        })
    };
    let answer = |request_id| {
        command(Command::Answer {
            request_id,
            action: "proceed_once".into(),
            answers: Vec::new(),
        })
    };
    let permission = || {
        let [request]: [chat::Request; 1] = pending_requests(&host, agent).try_into().unwrap();
        request.id
    };
    eventually(|| handle.is_idle(), "the initial managed turn stayed busy");

    ask("permission on turn A", PromptMode::Send);
    let a = permission();
    ask("permission on turn B", PromptMode::Queue);
    let follow_up = Submit {
        destination: Destination::Existing(agent),
        prompt: "Managed follow-up".into(),
        idempotency_key: "interactive-late-interrupt".into(),
        ..request
    };
    let (next, decision) = accept(&host, &person, follow_up.clone(), true).unwrap();
    let (receipt, target) = decision.unwrap();
    assert_eq!(receipt, Start::Queued { behind: None });
    let target = target.expect("turn A was observed when the follow-up queued");

    answer(a.clone());
    let mut b = None;
    eventually(
        || {
            b = handle
                .requests()
                .into_iter()
                .find(|request| request.id != a);
            b.is_some()
        },
        "the provider queue did not advance to turn B",
    );
    assert_eq!(
        interrupt_ahead(
            &host,
            agent,
            next.run.id,
            None,
            target,
            Some(chat::StopCause::Person)
        ),
        Err(Rejection::Refused(chat::runtime::ANOTHER_TURN.into())),
        "the turn that began meanwhile was not the one to stop"
    );
    let (retried, receipt) = prompt(&host, &person, follow_up.clone(), true).unwrap();
    assert_eq!((retried.run.id, retried.created), (next.run.id, false));
    assert_eq!(receipt, Start::Queued { behind: None });
    assert!(
        registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .agent_run_is_queued(next.run.id)
            .unwrap()
    );
    answer(b.unwrap().id);
    eventually(
        || handle.is_idle(),
        "turn B did not settle after its approval",
    );

    // Taking a new grant on the current turn must still stop it. This also
    // flushes the provider's input before checking how many cancels it saw.
    ask("permission on turn C", PromptMode::Send);
    let _ = permission();
    let (last, receipt) = prompt(
        &host,
        &person,
        Submit {
            idempotency_key: "interrupt-current-interactive-turn".into(),
            ..follow_up
        },
        true,
    )
    .unwrap();
    // The later of two that interrupt goes first.
    assert_eq!(receipt, Start::Queued { behind: None });
    eventually(|| handle.is_idle(), "turn C was not interrupted");
    assert_eq!(
        frames(&peer)
            .iter()
            .filter(|frame| frame["method"] == "session/cancel")
            .count(),
        1,
        "only the interrupt scoped to the still-current turn should reach the provider",
    );
    assert!(matches!(start(&host, &last).unwrap(), Start::Sent { .. }));
    assert_eq!(settled(&host, last.run.id).state, State::Succeeded);
    assert!(matches!(start(&host, &next).unwrap(), Start::Sent { .. }));
    assert_eq!(settled(&host, next.run.id).state, State::Succeeded);
    assert!(close(&host, &person, agent).unwrap().closed);
}

#[test]
fn muse_asks_nothing_where_the_person_chose_that() {
    use crate::agent_execution::permission::Restriction;

    if isolated(
        "host::agent_execution::tests::acp_mode::muse_asks_nothing_where_the_person_chose_that",
    )
    .is_some()
    {
        return;
    }
    let (host, mut request, path) = fixture();
    let root = path.parent().unwrap();
    install_fixture_scripts(root);
    let peer = install_fixture_provider(root, "muse", "muse");
    let Destination::New(spec) = &mut request.destination else {
        unreachable!()
    };
    spec.provider = Provider::Muse;
    spec.permission_mode = Some("bypassPermissions".into());
    request.prompt = "permission to edit the first file".into();
    let person = Authority::default();
    let first = submit(&host, &person, request.clone()).unwrap();
    // Nobody answers, so a turn that asked would never settle.
    assert_eq!(settled(&host, first.run.id).state, State::Succeeded);
    let agent = first.agent.id;
    let (record, _) = status(&host, &person, agent).unwrap();
    let Some(HostedSession::Chat(session)) = record.session else {
        panic!("fixture did not create a conversation");
    };
    let handle = live_chat(&host, &session).unwrap();
    let chat = |request| crate::host::chat::process(&host, 17, request).unwrap();
    chat(ClientRequest::ChatAttach {
        session: session.clone(),
    });
    let command = |command| {
        assert!(matches!(
            chat(ClientRequest::ChatCommand {
                chat_id: session.id,
                command
            }),
            ServerResponse::Accepted,
        ));
    };
    let choose = |mode: &str| {
        command(Command::SetPermissionMode { mode: mode.into() });
        eventually(
            || handle.permission_mode().as_deref() == Some(mode),
            "the chosen mode was never confirmed",
        );
    };
    let ask = |key: &str| {
        eventually(|| handle.is_idle(), "the last turn stayed busy");
        let follow_up = Submit {
            destination: Destination::Existing(agent),
            prompt: format!("permission to edit the {key} file"),
            idempotency_key: key.into(),
            ..request.clone()
        };
        prompt(&host, &person, follow_up, false).unwrap().0.run.id
    };

    let modes = || -> Vec<String> {
        frames(&peer)
            .iter()
            .filter(|frame| frame["method"] == "session/set_config_option")
            .filter(|frame| frame["params"]["configId"] == "mode")
            .map(|frame| frame["params"]["value"].as_str().unwrap().to_owned())
            .collect()
    };
    // Each crossing starts Muse again with the other choice of sandbox. It asks
    // before that, and the new one is told so too.
    let crossed = |sent: &[&str]| {
        eventually(
            || modes() == sent && handle.snapshot(None).is_some_and(|chat| chat.ready),
            "Muse never started again",
        );
    };
    choose("manual");
    crossed(&["allowAll", "promptUnmatched", "promptUnmatched"]);
    assert_eq!(handle.confinement().restrictions, [Restriction::Sandbox]);
    let asked = ask("second");
    let [question]: [chat::Request; 1] = pending_requests(&host, agent).try_into().unwrap();
    command(Command::Answer {
        request_id: question.id,
        action: "proceed_once".into(),
        answers: Vec::new(),
    });
    assert_eq!(settled(&host, asked).state, State::Succeeded);

    choose("bypassPermissions");
    crossed(&["allowAll", "promptUnmatched", "promptUnmatched", "allowAll"]);
    assert!(handle.confinement().sandbox_lifted);
    assert_eq!(settled(&host, ask("third")).state, State::Succeeded);
    assert!(!handle.is_completed());
    assert!(close(&host, &person, agent).unwrap().closed);
}

#[test]
fn parked_antigravity_reopens_the_confirmed_model_and_permission_mode() {
    if isolated("host::agent_execution::tests::acp_mode::parked_antigravity_reopens_the_confirmed_model_and_permission_mode").is_some() {
        return;
    }
    let (host, mut request, path) = fixture();
    let root = path.parent().unwrap();
    install_fixture_scripts(root);
    let provider = install_fixture_provider(root, "agy", "agy");
    let Destination::New(spec) = &mut request.destination else {
        unreachable!()
    };
    spec.provider = Provider::Antigravity;
    spec.permission_mode = Some("plan".into());

    let person = Authority::default();
    let accepted = submit(&host, &person, request).unwrap();
    assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
    let Some(HostedSession::Chat(source)) = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .agent(accepted.agent.id)
        .unwrap()
        .session
    else {
        panic!("Antigravity did not bind the conversation");
    };
    let handle = host.lock().unwrap().chats[&source.id].handle();
    handle
        .command(Command::SetModel {
            model: "gemini-3.8-flash".into(),
            reasoning: Some("medium".into()),
        })
        .unwrap();
    eventually(
        || {
            handle.local_model_settings()
                == Some((Some("gemini-3.8-flash".into()), Some("medium".into())))
        },
        "Antigravity did not confirm its new model",
    );
    // A window shows the conversation, and asks for nothing from here on.
    let window = host.lock().unwrap().register_client(17);
    let chat = |request| crate::host::chat::process(&host, 17, request).unwrap();
    chat(ClientRequest::ChatAttach {
        session: source.clone(),
    });
    chat(ClientRequest::ChatVisibility {
        chat_id: source.id,
        visible: true,
    });
    let read = |after_generation| match chat(ClientRequest::ChatRead {
        chat_id: source.id,
        after_generation,
    }) {
        ServerResponse::ChatSnapshot {
            snapshot: Some(snapshot),
            ..
        } => snapshot,
        other => panic!("the window was not given the whole conversation: {other:?}"),
    };
    let process = handle.provider_process().unwrap();
    assert!(handle.supports_provider_retirement());
    retire_idle_provider(&handle);
    assert!(process.reaped());
    assert!(handle.provider_parked());
    let paused = read(None);

    let (next, receipt) = prompt(
        &host,
        &person,
        Submit {
            name: None,
            destination: Destination::Existing(accepted.agent.id),
            prompt: "Continue under the confirmed settings".into(),
            idempotency_key: "after-antigravity-idle".into(),
        },
        false,
    )
    .unwrap();
    assert_eq!(receipt, Start::Sent { resumed: true });
    assert_eq!(settled(&host, next.run.id).state, State::Succeeded);
    // The window follows the provider that the prompt woke, whose work is
    // newer than what the window holds of the paused one.
    let followed = read(Some(paused.generation));
    assert!(!followed.exited);
    assert!(followed.generation > paused.generation);
    window.close_after_drain();
    let mut told = false;
    while let Some(outbound) = window.pop() {
        if let crate::terminal_ipc::ServerMessage::ChatActivity { generation, .. } =
            outbound.into_message()
        {
            told |= generation > paused.generation;
        }
    }
    assert!(told, "the window did not hear that the agent works");
    let reopened = host.lock().unwrap().chats[&source.id].handle();
    assert_eq!(
        reopened.confirmed_session_id(),
        handle.confirmed_session_id()
    );
    assert_eq!(reopened.permission_mode().as_deref(), Some("plan"));
    assert_eq!(
        reopened.local_model_settings(),
        handle.local_model_settings()
    );
    let recorded = frames(&provider);
    assert_eq!(
        recorded
            .iter()
            .filter(|frame| frame["method"] == "session/load")
            .count(),
        1
    );
    assert_eq!(
        recorded
            .iter()
            .filter(|frame| frame["method"] == "session/prompt")
            .count(),
        2
    );
    crate::host::finish_chat_shutdown(&host).unwrap();
}

#[test]
fn stopped_named_acp_load_resumes_with_the_exact_identity_and_account() {
    if isolated("host::agent_execution::tests::acp_mode::stopped_named_acp_load_resumes_with_the_exact_identity_and_account").is_some() {
        return;
    }
    let (host, _, path) = fixture();
    let root = path.parent().unwrap();
    install_fixture_scripts(root);
    let provider = install_fixture_provider(root, "agy", "agy");
    let home = root.join("home/.gemini");
    std::fs::create_dir_all(home.join("antigravity-cli")).unwrap();
    let marker = provider.join("signed-out");
    let mut session = chat::fresh_session(
        Provider::Antigravity,
        TerminalId::new(),
        root.join("project"),
        &crate::account::Account::system(Provider::Antigravity),
    )
    .unwrap();
    session.launch.recipe.arguments = vec!["--mode".into(), "plan".into()];
    let request = |request| crate::host::chat::process(&host, 17, request);
    let start = |session| ClientRequest::ChatStart {
        session,
        source: None,
        terminate_source: false,
        execution_environment: Default::default(),
    };
    request(start(session.clone())).unwrap();
    let seed = host.lock().unwrap().chats[&session.id].handle();
    eventually(|| seed.is_ready(), "the Plan fixture did not open");
    assert_eq!(seed.permission_mode().as_deref(), Some("plan"));
    let saved_id = seed.confirmed_session_id().unwrap();
    request(ClientRequest::ChatCommand {
        chat_id: session.id,
        command: Command::Prompt {
            text: "Earlier prompt".into(),
            attachments: Vec::new(),
            mode: PromptMode::Send,
        },
    })
    .unwrap();
    let transcript = provider.join("sessions").join(format!("{saved_id}.jsonl"));
    eventually(
        || seed.is_idle() && transcript.is_file(),
        "the fixture did not record its first turn",
    );
    request(ClientRequest::ChatClose {
        chat_id: session.id,
    })
    .unwrap();
    session.id = TerminalId::new();
    session.proof = Some(host.lock().unwrap().proof().clone());
    session.launch.session_id = Some(saved_id.clone());
    std::fs::write(&marker, "").unwrap();
    request(start(session.clone())).unwrap();
    let failed = host.lock().unwrap().chats[&session.id].handle();
    eventually(
        || failed.is_completed(),
        "the sign-in refusal left a provider",
    );
    let source = host.lock().unwrap().chats[&session.id].current_session();
    assert_eq!(source.launch.session_id.as_deref(), Some(saved_id.as_str()));
    assert!(failed.confirmed_session_id().is_none());
    assert_eq!(failed.antigravity_startup_policy().unwrap().mode(), "plan");
    let current_is_failed = || {
        host.lock().unwrap().chats[&source.id]
            .handle()
            .same_actor(&failed)
    };
    let resume = || ClientRequest::ChatResumeDirect {
        source: source.clone(),
        execution_environment: Default::default(),
    };
    assert!(
        request(start(source.clone())).is_err(),
        "ordinary start ignored the completed failure"
    );
    assert!(
        request(resume()).is_err(),
        "an unsigned account replaced the stopped pane"
    );
    assert!(current_is_failed());
    let mut changed = source.clone();
    changed.launch.recipe.working_directory = root.to_owned();
    assert!(
        request(ClientRequest::ChatResumeDirect {
            source: changed,
            execution_environment: Default::default(),
        })
        .is_err()
    );

    std::fs::remove_file(marker).unwrap();
    let aside = home.with_extension("before");
    std::fs::rename(&home, &aside).unwrap();
    std::fs::create_dir(&home).unwrap();
    assert!(
        request(resume()).is_err(),
        "a swapped home was allowed to take the pane"
    );
    assert!(current_is_failed());
    std::fs::remove_dir(&home).unwrap();
    std::fs::rename(aside, home).unwrap();

    let ServerResponse::ChatAttached {
        session: resumed,
        snapshot,
    } = request(resume()).unwrap()
    else {
        panic!("resume did not attach");
    };
    assert_eq!(resumed, source);
    assert_eq!(snapshot.permission_mode.as_deref(), Some("plan"));
    assert!(snapshot.ready && !snapshot.exited);
    let count_loads = || {
        frames(&provider)
            .iter()
            .filter(|frame| frame["method"] == "session/load")
            .count()
    };
    let before_retry = count_loads();
    request(resume()).unwrap();
    assert_eq!(
        count_loads(),
        before_retry,
        "a lost reply created another writer"
    );
    assert!(!current_is_failed());
    request(ClientRequest::ChatClose {
        chat_id: session.id,
    })
    .unwrap();
}

#[test]
fn stopped_antigravity_recovers_a_mode_confirmed_after_readiness() {
    if isolated("host::agent_execution::tests::acp_mode::stopped_antigravity_recovers_a_mode_confirmed_after_readiness").is_some() {
        return;
    }
    let (host, _, path) = fixture();
    let root = path.parent().unwrap();
    install_fixture_scripts(root);
    let provider = install_fixture_provider(root, "agy", "agy");
    std::fs::create_dir_all(root.join("home/.gemini/antigravity-cli")).unwrap();
    let mut session = chat::fresh_session(
        Provider::Antigravity,
        TerminalId::new(),
        root.join("project"),
        &crate::account::Account::system(Provider::Antigravity),
    )
    .unwrap();
    session.launch.recipe.arguments = vec!["--mode".into(), "auto".into()];
    let id = session.id;
    let request = |request| crate::host::chat::process(&host, 17, request).unwrap();
    request(ClientRequest::ChatStart {
        session,
        source: None,
        terminate_source: false,
        execution_environment: Default::default(),
    });
    let old = host.lock().unwrap().chats[&id].handle();
    eventually(|| old.is_ready(), "the Auto fixture did not open");
    assert_eq!(old.permission_mode().as_deref(), Some("auto"));
    let command = |command| {
        request(ClientRequest::ChatCommand {
            chat_id: id,
            command,
        })
    };
    command(Command::Prompt {
        text: "Record an opening turn".into(),
        attachments: Vec::new(),
        mode: PromptMode::Send,
    });
    let saved_id = old.confirmed_session_id().unwrap();
    let transcript = provider.join("sessions").join(format!("{saved_id}.jsonl"));
    eventually(
        || old.is_idle() && transcript.is_file(),
        "the fixture did not record its opening turn",
    );
    command(Command::SetPermissionMode {
        mode: "plan".into(),
    });
    eventually(
        || old.permission_mode().as_deref() == Some("plan"),
        "the provider did not acknowledge Plan",
    );
    let signed_out = provider.join("signed-out");
    std::fs::write(&signed_out, "").unwrap();
    std::fs::write(provider.join("exit-after-auth-refusal"), "").unwrap();
    let refused = "A prompt refused for sign-in";
    command(Command::Prompt {
        text: refused.into(),
        attachments: Vec::new(),
        mode: PromptMode::Send,
    });
    eventually(
        || old.is_completed(),
        "the provider did not exit after the refusal",
    );
    let failure = old.failure();
    assert!(
        failure
            .as_deref()
            .is_some_and(|failure| chat::requires_sign_in(Provider::Antigravity, failure)),
        "expected the sign-in refusal after clean exit, got {failure:?}"
    );
    assert_eq!(old.stopped_antigravity_policy().unwrap().mode(), "plan");

    let source = host.lock().unwrap().chats[&id].current_session();
    assert!(source.launch.session_id.is_some());
    std::fs::remove_file(signed_out).unwrap();
    let ServerResponse::ChatAttached { session, snapshot } =
        request(ClientRequest::ChatResumeDirect {
            source: source.clone(),
            execution_environment: Default::default(),
        })
    else {
        panic!("the exact stopped chat did not reopen");
    };
    assert_eq!(session, source);
    assert!(snapshot.ready && !snapshot.exited);
    assert_eq!(snapshot.permission_mode.as_deref(), Some("plan"));
    assert_eq!(
        frames(&provider)
            .iter()
            .filter(|frame| frame["method"] == "session/prompt"
                && frame["params"]["prompt"][0]["text"] == refused)
            .count(),
        1
    );

    // Its launch still names Auto the next time.
    let again = host.lock().unwrap().chats[&id].handle();
    std::fs::write(provider.join("signed-out"), "").unwrap();
    command(Command::Prompt {
        text: "Another prompt refused for sign-in".into(),
        attachments: Vec::new(),
        mode: PromptMode::Send,
    });
    eventually(
        || again.is_completed(),
        "the reopened provider did not exit after the refusal",
    );
    std::fs::remove_file(provider.join("signed-out")).unwrap();
    let source = host.lock().unwrap().chats[&id].current_session();
    request(ClientRequest::ChatResumeDirect {
        source,
        execution_environment: Default::default(),
    });
    let last = host.lock().unwrap().chats[&id].handle();
    eventually(
        || last.permission_mode().as_deref() == Some("plan"),
        "the second reopening lost Plan",
    );
    request(ClientRequest::ChatClose { chat_id: id });
}

/// Muse takes its mode from its launch alone. One that left full access has its
/// sandbox from the start, rather than once it is told its mode.
#[test]
fn a_muse_agent_keeps_a_narrower_mode_each_time_it_is_reopened() {
    if isolated("host::agent_execution::tests::acp_mode::a_muse_agent_keeps_a_narrower_mode_each_time_it_is_reopened").is_some() {
        return;
    }
    let (host, mut request, path) = fixture();
    let root = path.parent().unwrap();
    install_fixture_scripts(root);
    install_muse_account();
    let peer = install_fixture_provider(root, "muse", "muse");
    std::fs::write(peer.join("launches"), b"").unwrap();
    let sandbox_off = || -> Vec<bool> {
        std::fs::read_to_string(peer.join("launches"))
            .unwrap()
            .lines()
            .map(|line| {
                let arguments: Vec<String> = serde_json::from_str(line).unwrap();
                arguments
                    .iter()
                    .any(|argument| argument == "--disable-sandbox")
            })
            .collect()
    };
    let Destination::New(spec) = &mut request.destination else {
        unreachable!()
    };
    spec.provider = Provider::Muse;
    spec.permission_mode = Some("bypassPermissions".into());
    let person = Authority::default();
    let accepted = submit(&host, &person, request).unwrap();
    assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
    let handle = || {
        let (agent, _) = status(&host, &person, accepted.agent.id).unwrap();
        let Some(HostedSession::Chat(session)) = agent.session else {
            panic!("Muse did not bind the conversation");
        };
        (session.id, live_chat(&host, &session).unwrap())
    };
    let is_manual = |handle: &chat::runtime::Handle| {
        handle
            .permission_mode()
            .is_some_and(|mode| chat::permission_mode::meaning(Provider::Muse, &mode) == "manual")
    };
    let (id, first) = handle();
    assert!(!is_manual(&first));
    let choosing = continuation::choosing_mode(&host, id, "manual").unwrap();
    first
        .command(Command::SetPermissionMode {
            mode: "manual".into(),
        })
        .unwrap();
    drop(choosing);
    eventually(
        || is_manual(&first) && sandbox_off() == [true, false],
        "Muse did not start again in its new mode",
    );
    eventually(
        || first.snapshot(None).is_some_and(|chat| chat.ready),
        "Muse never got ready again",
    );
    let mut running = first;
    for (earlier, key) in [(2, "first-reopening"), (3, "second-reopening")] {
        running.close().unwrap();
        let (next, _) = prompt(
            &host,
            &person,
            Submit {
                name: None,
                destination: Destination::Existing(accepted.agent.id),
                prompt: "Go on".into(),
                idempotency_key: key.into(),
            },
            false,
        )
        .unwrap();
        let run = settled(&host, next.run.id);
        assert_eq!(run.state, State::Succeeded, "{run:?}");
        running = handle().1;
        assert!(is_manual(&running), "{key}");
        let launches = sandbox_off();
        assert_eq!(launches.len(), earlier + 1, "{key}");
        assert!(!launches[earlier], "{key}");
    }
    crate::host::finish_chat_shutdown(&host).unwrap();
}

/// A parked chat has no process to be told, and wakes in the mode chosen last,
/// also where that never reached the one it had.
#[test]
fn a_parked_chat_wakes_in_the_mode_chosen_before() {
    if isolated(
        "host::agent_execution::tests::acp_mode::a_parked_chat_wakes_in_the_mode_chosen_before",
    )
    .is_some()
    {
        return;
    }
    let (host, mut request, path) = fixture();
    let root = path.parent().unwrap();
    install_fixture_scripts(root);
    let state = install_fixture_provider(root, "agy", "agy");
    let Destination::New(spec) = &mut request.destination else {
        unreachable!()
    };
    spec.provider = Provider::Antigravity;
    spec.permission_mode = Some("auto".into());
    let person = Authority::default();
    let accepted = submit(&host, &person, request).unwrap();
    assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
    let (agent, _) = status(&host, &person, accepted.agent.id).unwrap();
    let Some(HostedSession::Chat(source)) = agent.session else {
        panic!("Antigravity did not bind the conversation");
    };
    let parked = host.lock().unwrap().chats[&source.id].handle();
    assert_eq!(parked.permission_mode().as_deref(), Some("auto"));
    drop(continuation::choosing_mode(&host, source.id, "plan").unwrap());
    retire_idle_provider(&parked);
    assert!(parked.provider_parked());

    let (next, receipt) = prompt(
        &host,
        &person,
        Submit {
            name: None,
            destination: Destination::Existing(accepted.agent.id),
            prompt: "Go on".into(),
            idempotency_key: "after-parking".into(),
        },
        false,
    )
    .unwrap();
    assert_eq!(receipt, Start::Sent { resumed: true });
    assert_eq!(settled(&host, next.run.id).state, State::Succeeded);
    let woken = host.lock().unwrap().chats[&source.id].handle();
    assert_eq!(woken.permission_mode().as_deref(), Some("plan"));
    // The process could act by itself before it is given another mode, so it
    // opens in this one and never has the earlier one.
    let frames = frames(&state);
    let opened = frames
        .iter()
        .rposition(|frame| frame["method"] == "session/load")
        .unwrap();
    assert!(
        frames[opened..]
            .iter()
            .filter(|frame| frame["params"]["configId"] == "mode")
            .all(|frame| frame["params"]["value"] == "plan"),
        "{:?}",
        &frames[opened..]
    );
    crate::host::finish_chat_shutdown(&host).unwrap();
}

#[test]
fn a_parked_acp_chat_resumed_by_id_keeps_changed_settings() {
    if isolated(
        "host::agent_execution::tests::acp_mode::a_parked_acp_chat_resumed_by_id_keeps_changed_settings",
    )
    .is_some()
    {
        return;
    }
    let (host, mut request, path) = fixture();
    let root = path.parent().unwrap();
    install_fixture_scripts(root);
    let state = install_fixture_provider(root, "agy", "agy");
    let Destination::New(spec) = &mut request.destination else {
        unreachable!()
    };
    spec.provider = Provider::Antigravity;
    spec.permission_mode = Some("auto".into());
    let person = Authority::default();
    let accepted = submit(&host, &person, request).unwrap();
    assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
    let (agent, _) = status(&host, &person, accepted.agent.id).unwrap();
    let Some(HostedSession::Chat(source)) = agent.session else {
        panic!("Antigravity did not bind the conversation");
    };
    let parked = host.lock().unwrap().chats[&source.id].handle();
    assert_eq!(parked.permission_mode().as_deref(), Some("auto"));
    drop(continuation::choosing_mode(&host, source.id, "plan").unwrap());
    retire_idle_provider(&parked);
    assert!(parked.provider_parked());

    let Reply::Resumed(resumed) =
        process(&host, person, Operation::Resume(source.id.to_string())).unwrap()
    else {
        panic!("expected resume reply for resting ACP chat");
    };
    assert!(!resumed.already_running);
    let woken = host.lock().unwrap().chats[&resumed.session].handle();
    assert_eq!(woken.permission_mode().as_deref(), Some("plan"));
    let frames = frames(&state);
    let opened = frames
        .iter()
        .rposition(|frame| frame["method"] == "session/load")
        .unwrap();
    assert!(
        frames[opened..]
            .iter()
            .filter(|frame| frame["params"]["configId"] == "mode")
            .all(|frame| frame["params"]["value"] == "plan"),
        "{:?}",
        &frames[opened..]
    );
    crate::host::finish_chat_shutdown(&host).unwrap();
}

/// Ends `handle`'s provider as a crash does, and waits for the chat to know.
fn crash(handle: &chat::runtime::Handle) {
    let process = handle.provider_process().unwrap();
    assert!(process.is_current());
    unsafe { libc::kill(process.pid, libc::SIGKILL) };
    eventually(
        || handle.is_completed(),
        "the chat did not notice its provider crash",
    );
    assert!(process.reaped());
    assert!(handle.owns_work());
}

fn prompts_with(state: &Path, text: &str) -> usize {
    frames(state)
        .iter()
        .filter(|frame| {
            frame["method"] == "session/prompt" && frame["params"]["prompt"][0]["text"] == text
        })
        .count()
}

#[cfg(target_os = "linux")]
fn prompts(state: &Path) -> usize {
    frames(state)
        .iter()
        .filter(|frame| frame["method"] == "session/prompt")
        .count()
}

/// Where Muse keeps its login, which its account is known by.
pub(super) fn install_muse_account() {
    let config = std::env::var_os("XDG_CONFIG_HOME").unwrap();
    std::fs::create_dir_all(Path::new(&config).join("muse")).unwrap();
}

fn loads(state: &Path) -> usize {
    frames(state)
        .iter()
        .filter(|frame| frame["method"] == "session/load")
        .count()
}

#[test]
fn a_crashed_acp_chat_resumes_in_place_without_repeating_its_message() {
    if isolated("host::agent_execution::tests::acp_mode::a_crashed_acp_chat_resumes_in_place_without_repeating_its_message").is_some() {
        return;
    }
    let (host, _, path) = fixture();
    let root = path.parent().unwrap();
    install_fixture_scripts(root);
    std::fs::create_dir_all(root.join("home/.gemini/antigravity-cli")).unwrap();
    install_muse_account();
    for (provider, program, mode) in [
        (Provider::Antigravity, "agy", "plan"),
        (Provider::Muse, "muse", "auto"),
    ] {
        let state = install_fixture_provider(root, program, program);
        let session = chat::fresh_session(
            provider,
            TerminalId::new(),
            root.join("project"),
            &crate::account::Account::system(provider),
        )
        .unwrap();
        let id = session.id;
        let request = |request| crate::host::chat::process(&host, 17, request);
        let command = |command| {
            request(ClientRequest::ChatCommand {
                chat_id: id,
                command,
            })
            .unwrap();
        };
        let say = |text: &str| {
            command(Command::Prompt {
                text: text.into(),
                attachments: Vec::new(),
                mode: PromptMode::Send,
            });
        };
        request(ClientRequest::ChatStart {
            session,
            source: None,
            terminate_source: false,
            execution_environment: Default::default(),
        })
        .unwrap();
        let old = host.lock().unwrap().chats[&id].handle();
        eventually(|| old.is_ready(), "the provider did not open");
        say("Record an opening turn");
        eventually(
            || old.is_idle() && old.finished_at().is_some(),
            "the opening turn did not finish",
        );
        command(Command::SetPermissionMode { mode: mode.into() });
        eventually(
            || old.permission_mode().as_deref() == Some(mode),
            "the provider did not confirm its mode",
        );
        let running = host.lock().unwrap().chats[&id].current_session();
        assert_eq!(
            crate::host::chat::crash_resume(&host, &running),
            None,
            "a running provider was offered a second one"
        );
        assert_eq!(
            crate::host::chat::resumes_after_stop(&host, id),
            Some(false)
        );
        assert_eq!(
            crate::host::agent_execution::resume::reopen(
                &host,
                &running,
                crate::host::agent_execution::resume::Basis::Explicit(&Origin::User),
            )
            .err()
            .as_deref(),
            Some("This conversation is already running")
        );
        let other_window = |request| crate::host::chat::process(&host, 18, request);
        other_window(ClientRequest::ChatAttach {
            session: running.clone(),
        })
        .unwrap();
        say("hold this thought");
        eventually(
            || prompts_with(&state, "hold this thought") == 1,
            "the provider did not take the message",
        );
        crash(&old);
        let loaded = loads(&state);

        let source = host.lock().unwrap().chats[&id].current_session();
        let resume = || {
            request(ClientRequest::ChatResumeDirect {
                source: source.clone(),
                execution_environment: Default::default(),
            })
        };
        // A mode an account move still owes it isn't the one it would get.
        let conversation = source.launch.session_id.as_deref().unwrap();
        let owe = |owed| super::super::owed_modes::owe(&host, conversation, owed).unwrap();
        owe(Some("default"));
        assert!(matches!(
            crate::host::chat::crash_resume(&host, &source),
            Some(crate::host::chat::CrashResume::Refused(_))
        ));
        assert_eq!(
            crate::host::chat::resumes_after_stop(&host, id),
            Some(false)
        );
        assert!(resume().is_err());
        assert_eq!(loads(&state), loaded);
        owe(None);
        assert_eq!(
            crate::host::chat::crash_resume(&host, &source),
            Some(crate::host::chat::CrashResume::Ready)
        );
        assert!(
            request(ClientRequest::ChatStart {
                session: source.clone(),
                source: None,
                terminate_source: false,
                execution_environment: Default::default(),
            })
            .is_err(),
            "an ordinary start replaced the crashed chat"
        );
        let ServerResponse::ChatAttached { session, snapshot } = resume().unwrap() else {
            panic!("the crashed chat did not reopen");
        };
        assert_eq!(session, source);
        assert!(snapshot.ready && !snapshot.exited);
        assert_eq!(snapshot.permission_mode.as_deref(), Some(mode));
        let reopened = host.lock().unwrap().chats[&id].handle();
        assert!(!reopened.same_actor(&old));
        assert_eq!(reopened.local_model_settings(), old.local_model_settings());
        // Another window that showed the chat sends nothing it held until its
        // reader connects it again.
        let refused = other_window(ClientRequest::ChatCommand {
            chat_id: id,
            command: Command::Prompt {
                text: "held in the other window".into(),
                attachments: Vec::new(),
                mode: PromptMode::Send,
            },
        })
        .err()
        .unwrap();
        assert_eq!(
            refused.code,
            crate::terminal_ipc::ProtocolErrorCode::PermissionDenied
        );
        assert_eq!(refused.message, "Client is not attached to this chat");
        assert_eq!(prompts_with(&state, "held in the other window"), 0);
        // A second window, or a reply that got lost, joins the same provider.
        resume().unwrap();
        assert!(
            host.lock().unwrap().chats[&id]
                .handle()
                .same_actor(&reopened)
        );
        assert_eq!(loads(&state), loaded + 1);
        assert_eq!(prompts_with(&state, "hold this thought"), 1);
        request(ClientRequest::ChatClose { chat_id: id }).unwrap();
    }
}

/// A provider that dies before it takes up the mode the person chose last
/// isn't started again in the wider one it had.
#[test]
fn a_crash_before_a_chosen_mode_is_confirmed_does_not_resume() {
    use crate::host::agent_execution::resume;

    if isolated("host::agent_execution::tests::acp_mode::a_crash_before_a_chosen_mode_is_confirmed_does_not_resume").is_some() {
        return;
    }
    let (host, _, path) = fixture();
    let root = path.parent().unwrap();
    install_fixture_scripts(root);
    std::fs::create_dir_all(root.join("home/.gemini/antigravity-cli")).unwrap();
    install_muse_account();
    for (provider, program, had, chosen, sent) in [
        // Antigravity leaves this mode only in a new process, once its turn ends.
        (
            Provider::Antigravity,
            "agy",
            chat::ANTIGRAVITY_BYPASS,
            "plan",
            None,
        ),
        (Provider::Antigravity, "agy", "auto", "plan", Some("plan")),
        (
            Provider::Muse,
            "muse",
            "auto",
            "manual",
            Some("promptUnmatched"),
        ),
    ] {
        let state = install_fixture_provider(root, program, program);
        let held = state.join("hold-mode");
        let _ = std::fs::remove_file(&held);
        let session = chat::fresh_session(
            provider,
            TerminalId::new(),
            root.join("project"),
            &crate::account::Account::system(provider),
        )
        .unwrap();
        let id = session.id;
        let request = |request| crate::host::chat::process(&host, 17, request);
        let command = |command| {
            request(ClientRequest::ChatCommand {
                chat_id: id,
                command,
            })
            .unwrap();
        };
        let say = |text: &str| {
            command(Command::Prompt {
                text: text.into(),
                attachments: Vec::new(),
                mode: PromptMode::Send,
            });
        };
        let choose = |mode: &str| command(Command::SetPermissionMode { mode: mode.into() });
        request(ClientRequest::ChatStart {
            session,
            source: None,
            terminate_source: false,
            execution_environment: Default::default(),
        })
        .unwrap();
        let handle = host.lock().unwrap().chats[&id].handle();
        eventually(|| handle.is_ready(), "the provider did not open");
        say("Record an opening turn");
        eventually(
            || handle.is_idle() && handle.finished_at().is_some(),
            "the opening turn did not finish",
        );
        // Asked for the mode it starts in, it would show that before it answers,
        // and hold that answer back below.
        if handle.permission_mode().as_deref() != Some(had) {
            choose(had);
        }
        eventually(
            || handle.is_ready() && handle.permission_mode().as_deref() == Some(had),
            "the provider did not take the wider mode",
        );
        let thought = format!("hold this {had} thought");
        if sent.is_none() {
            say(&thought);
            eventually(
                || prompts_with(&state, &thought) == 1,
                "the provider did not take the message",
            );
        }
        std::fs::write(&held, "").unwrap();
        let asked = || {
            frames(&state)
                .iter()
                .filter(|frame| {
                    sent.is_some()
                        && (frame["params"]["value"].as_str() == sent
                            || frame["params"]["modeId"].as_str() == sent)
                })
                .count()
        };
        let before = asked();
        choose(chosen);
        if sent.is_some() {
            eventually(|| asked() > before, "the provider was not asked");
        }
        assert_eq!(handle.permission_mode().as_deref(), Some(had));
        crash(&handle);
        std::fs::remove_file(&held).unwrap();

        let loaded = loads(&state);
        let source = host.lock().unwrap().chats[&id].current_session();
        assert!(source.launch.session_id.is_some());
        // A press, `cagents resume` and a message all name the way on.
        let reason = format!(
            "{} stopped, and this chat can't start it again. Close the chat, then reopen it with Resume chat in the new tab (+) menu",
            provider.label()
        );
        let refused = request(ClientRequest::ChatResumeDirect {
            source: source.clone(),
            execution_environment: Default::default(),
        })
        .err()
        .unwrap();
        assert_eq!(refused.message, reason);
        for basis in [
            resume::Basis::Explicit(&Origin::User),
            resume::Basis::Prompt,
        ] {
            assert_eq!(
                resume::reopen(&host, &source, basis).err().as_ref(),
                Some(&reason)
            );
        }
        assert_eq!(loads(&state), loaded);
        request(ClientRequest::ChatClose { chat_id: id }).unwrap();
    }
}

/// Muse makes its account folder itself, so its first chat can start without.
#[test]
fn a_crashed_chat_from_before_its_account_folder_says_how_to_go_on() {
    if isolated("host::agent_execution::tests::acp_mode::a_crashed_chat_from_before_its_account_folder_says_how_to_go_on").is_some() {
        return;
    }
    let (host, _, path) = fixture();
    let root = path.parent().unwrap();
    install_fixture_scripts(root);
    let state = install_fixture_provider(root, "muse", "muse");
    let session = chat::fresh_session(
        Provider::Muse,
        TerminalId::new(),
        root.join("project"),
        &crate::account::Account::system(Provider::Muse),
    )
    .unwrap();
    let id = session.id;
    let request = |request| crate::host::chat::process(&host, 17, request);
    request(ClientRequest::ChatStart {
        session,
        source: None,
        terminate_source: false,
        execution_environment: Default::default(),
    })
    .unwrap();
    let handle = host.lock().unwrap().chats[&id].handle();
    eventually(|| handle.is_ready(), "the provider did not open");
    assert!(handle.launch_account_scope().is_err());
    request(ClientRequest::ChatCommand {
        chat_id: id,
        command: Command::Prompt {
            text: "Record an opening turn".into(),
            attachments: Vec::new(),
            mode: PromptMode::Send,
        },
    })
    .unwrap();
    eventually(
        || handle.is_idle() && handle.finished_at().is_some(),
        "the opening turn did not finish",
    );
    install_muse_account();
    crash(&handle);

    let loaded = loads(&state);
    let source = host.lock().unwrap().chats[&id].current_session();
    let refused = request(ClientRequest::ChatResumeDirect {
        source,
        execution_environment: Default::default(),
    })
    .err()
    .unwrap();
    assert_eq!(
        refused.message,
        "Muse stopped, and this chat can't start it again. Close the chat, then reopen it with Resume chat in the new tab (+) menu"
    );
    assert_eq!(loads(&state), loaded);
    request(ClientRequest::ChatClose { chat_id: id }).unwrap();
}

#[test]
fn a_message_reopens_a_crashed_agent_once_until_it_finishes_a_turn() {
    if isolated("host::agent_execution::tests::acp_mode::a_message_reopens_a_crashed_agent_once_until_it_finishes_a_turn").is_some() {
        return;
    }
    let (host, mut request, path) = fixture();
    let root = path.parent().unwrap();
    install_fixture_scripts(root);
    let provider = install_fixture_provider(root, "agy", "agy");
    let Destination::New(spec) = &mut request.destination else {
        unreachable!()
    };
    spec.provider = Provider::Antigravity;
    spec.permission_mode = Some("plan".into());
    let person = Authority::default();
    let accepted = submit(&host, &person, request).unwrap();
    assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
    let agent = accepted.agent.id;
    let Some(HostedSession::Chat(source)) = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .agent(agent)
        .unwrap()
        .session
    else {
        panic!("Antigravity did not bind the conversation");
    };
    let current = || host.lock().unwrap().chats[&source.id].handle();
    let send = |text: &str| {
        submit(
            &host,
            &person,
            Submit {
                name: None,
                destination: Destination::Existing(agent),
                prompt: text.into(),
                idempotency_key: text.into(),
            },
        )
        .unwrap()
        .run
        .id
    };
    let crash_during = |text: &str| {
        let run = send(text);
        eventually(
            || prompts_with(&provider, text) == 1,
            "the provider did not take the message",
        );
        crash(&current());
        let ended = settled(&host, run);
        assert_ne!(ended.state, State::Succeeded, "{ended:?}");
        run
    };

    let first = crash_during("hold the first thought");
    let loaded = loads(&provider);
    // The next message starts it once, and is the only one delivered.
    crash_during("hold the second thought");
    assert_eq!(loads(&provider), loaded + 1);
    assert_ne!(
        settled(&host, first).state,
        State::Succeeded,
        "the crashed run was run again"
    );
    assert_eq!(prompts_with(&provider, "hold the first thought"), 1);

    // It crashed again before finishing a turn, so no message starts it.
    let refused = settled(&host, send("Carry on by yourself"));
    assert_eq!(refused.state, State::Failed, "{refused:?}");
    assert!(
        refused
            .result
            .diagnostic
            .as_deref()
            .is_some_and(|reason| reason.contains(&format!(
                "stopped again before it finished a turn, so it was not started once more. Run `cagents resume {}`, then send the message again",
                source.id
            ))),
        "{refused:?}"
    );
    assert_eq!(loads(&provider), loaded + 1);
    assert_eq!(prompts_with(&provider, "Carry on by yourself"), 0);

    // Resuming it is asking for it, also for the session that owns the agent.
    let stopped = host.lock().unwrap().chats[&source.id].current_session();
    let owner = Origin::Child {
        parent: Lineage(TerminalId::new()),
    };
    crate::host::agent_execution::resume::reopen(
        &host,
        &stopped,
        crate::host::agent_execution::resume::Basis::Explicit(&owner),
    )
    .map(drop)
    .unwrap();
    assert_eq!(loads(&provider), loaded + 2);
    assert_eq!(current().permission_mode().as_deref(), Some("plan"));
    // The next crash still leaves it to be asked for.
    crash_during("hold the thought once more");
    let refused = settled(&host, send("Go on by yourself"));
    assert_eq!(refused.state, State::Failed, "{refused:?}");
    assert_eq!(loads(&provider), loaded + 2);

    // An attempt that fails to open doesn't make up for the crash.
    let resume =
        || crate::host::agent_execution::resume::resume(&host, &person, &source.id.to_string());
    std::fs::write(provider.join("signed-out"), "").unwrap();
    assert!(resume().is_err());
    std::fs::remove_file(provider.join("signed-out")).unwrap();
    let refused = settled(&host, send("Still by yourself"));
    assert_eq!(refused.state, State::Failed, "{refused:?}");
    assert_eq!(prompts_with(&provider, "Still by yourself"), 0);

    resume().unwrap();
    assert_eq!(current().permission_mode().as_deref(), Some("plan"));
    assert_eq!(
        settled(&host, send("Now finish a turn")).state,
        State::Succeeded
    );
    // A finished turn counts, even with another one running at the crash.
    crash_during("hold the third thought");
    let continued = settled(&host, send("Continue after the third"));
    assert_eq!(continued.state, State::Succeeded, "{continued:?}");
    assert_eq!(current().permission_mode().as_deref(), Some("plan"));
    crate::host::finish_chat_shutdown(&host).unwrap();
}

/// A chat whose provider alone is killed mid-turn stops, and doesn't hold up
/// an update. No helper stands between these providers and the daemon.
#[test]
fn a_killed_provider_does_not_hold_up_an_update() {
    use crate::update::impact::{Disposition, Policy, SessionCause};
    if isolated(
        "host::agent_execution::tests::acp_mode::a_killed_provider_does_not_hold_up_an_update",
    )
    .is_some()
    {
        return;
    }
    let (host, _, path) = fixture();
    let root = path.parent().unwrap();
    install_fixture_scripts(root);
    install_fixture_provider(root, "agy", "agy");
    install_fixture_provider(root, "muse", "muse");
    std::fs::create_dir_all(root.join("home/.gemini/antigravity-cli")).unwrap();
    // Starts a turn for any prompt, and never ends it.
    let omp = root.join("bin/omp");
    std::fs::write(
        &omp,
        r#"#!/bin/sh
set -eu
printf '{"type":"ready"}\n'
while IFS= read -r frame; do
  id=${frame#*'"id":"'}; id=${id%%'"'*}
  kind=${frame#*'"type":"'}; kind=${kind%%'"'*}
  data='{}'
  case "$kind" in
    get_state) data='{"sessionId":"aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa","isStreaming":false}' ;;
    get_available_models) data='{"models":[]}' ;;
    get_available_commands) data='{"commands":[]}' ;;
    get_subagents) data='{"subagents":[]}' ;;
    set_subagent_subscription) data='{"level":"events"}' ;;
    get_messages_page) data='{"messages":[],"nextCursor":null}' ;;
    get_session_stats) data='{"tokens":{"input":1,"output":1},"cost":0}' ;;
    prompt) printf '{"type":"agent_start"}\n' ;;
  esac
  printf '{"type":"response","id":"%s","command":"%s","success":true,"data":%s}\n' "$id" "$kind" "$data"
done
"#,
    )
    .unwrap();
    std::fs::set_permissions(&omp, std::fs::Permissions::from_mode(0o700)).unwrap();
    let request = |request| crate::host::chat::process(&host, 17, request).unwrap();
    for provider in [Provider::Antigravity, Provider::Muse, Provider::Omp] {
        let session = chat::fresh_session(
            provider,
            TerminalId::new(),
            root.join("project"),
            &crate::account::Account::system(provider),
        )
        .unwrap();
        let id = session.id;
        request(ClientRequest::ChatStart {
            session,
            source: None,
            terminate_source: false,
            execution_environment: Default::default(),
        });
        let handle = host.lock().unwrap().chats[&id].handle();
        eventually(|| handle.is_ready(), "the fixture did not open");
        request(ClientRequest::ChatCommand {
            chat_id: id,
            command: Command::Prompt {
                text: "hold this turn open".into(),
                attachments: Vec::new(),
                mode: PromptMode::Send,
            },
        });
        eventually(|| !handle.is_idle(), "the provider started no turn");
        let process = handle.provider_process().unwrap();
        assert_eq!(unsafe { libc::kill(process.pid, libc::SIGKILL) }, 0);
        eventually(
            || handle.is_completed(),
            "the provider's death never reached its chat",
        );
        assert!(handle.attachment_snapshot().exited);
        let impact = host
            .lock()
            .unwrap()
            .upgrade_impact(Policy::WhenIdle)
            .unwrap();
        let session = impact
            .sessions
            .iter()
            .find(|session| session.id == id)
            .unwrap();
        assert_eq!(
            (session.disposition, session.reason.clone()),
            (Disposition::Resumes, SessionCause::ProviderEnded),
            "{provider:?}"
        );
        request(ClientRequest::ChatClose { chat_id: id });
    }
}

/// A daemon that was killed leaves no word of how its agents ended. One that
/// it ran itself ends with it, and then takes its next prompt.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the fixture ends as the system's Python, whose environment Darwin hides"
)]
fn a_prompt_reopens_a_chat_once_the_killed_daemons_provider_has_ended() {
    const NAME: &str = "host::agent_execution::tests::acp_mode::a_prompt_reopens_a_chat_once_the_killed_daemons_provider_has_ended";
    if isolated(NAME).is_some() {
        return;
    }
    let (killed, mut request, path) = fixture();
    let root = path.parent().unwrap();
    install_fixture_scripts(root);
    install_fixture_provider(root, "muse", "muse");
    let Destination::New(spec) = &mut request.destination else {
        unreachable!()
    };
    spec.provider = Provider::Muse;
    let person = Authority::default();
    let accepted = submit(&killed, &person, request).unwrap();
    let first = settled(&killed, accepted.run.id);
    assert_eq!(first.state, State::Succeeded, "{first:?}");
    let named = || {
        let session = super::resume::session_of(&killed, accepted.agent.id);
        session.launch.session_id.is_some().then_some(session)
    };
    eventually(|| named().is_some(), "the conversation got no name");
    let chat = named().unwrap();
    let provider = killed.lock().unwrap().chats[&chat.id].handle();
    // Its pane is saved too, so that its record doesn't say that it stopped.
    super::resume::pane_in_a_new_channel(
        &killed,
        &root.join("project"),
        crate::model::CardId::from_uuid(accepted.agent.id.as_uuid()),
        chat,
    );

    let (next, _, _) = fixture_after_a_restart();
    let ask = |key: &str| {
        let submitted = submit(
            &next,
            &person,
            Submit {
                name: None,
                destination: Destination::Existing(accepted.agent.id),
                prompt: "Carry on".into(),
                idempotency_key: key.into(),
            },
        )
        .unwrap();
        settled(&next, submitted.run.id)
    };
    let refused = ask("while-it-runs");
    assert_eq!(refused.state, State::Failed, "{refused:?}");
    let why = refused.result.diagnostic.unwrap_or_default();
    assert!(why.contains("Once it has ended"), "{why}");

    // The provider ends without a daemon that could record it. A daemon that
    // shuts down does, and takes the chat's authority back.
    let process = provider.provider_process().unwrap();
    assert_eq!(unsafe { libc::kill(process.pid, libc::SIGKILL) }, 0);
    eventually(|| provider.is_completed(), "the provider never ended");
    // A start that fails has given the chat's authority to what it tried to
    // start. That the provider before it ended is still known.
    let source = super::resume::session_of(&next, accepted.agent.id);
    let store = registry(&next).unwrap();
    let ended =
        || crate::host::agent_execution::resume::earlier_provider_ended(&store, &source).unwrap();
    assert!(ended());
    let mut tried = source.clone();
    tried.proof = Some(next.lock().unwrap().proof().clone());
    store
        .lock()
        .unwrap()
        .fresh_agent_authority(&HostedSession::Chat(tried))
        .unwrap();
    assert!(ended());
    let answered = ask("once-it-ended");
    assert_eq!(answered.state, State::Succeeded, "{answered:?}");
    crate::host::finish_chat_shutdown(&next).unwrap();
}

/// An earlier build whose refused start replaced `agent_authorities` and left a
/// pending row in `native_actor_ownerships` still refuses prompts while that
/// helper runs, and stops refusing once the helper is gone.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the fixture ends as the system's Python, whose environment Darwin hides"
)]
fn abandoned_pending_row_from_earlier_build_does_not_block_earlier_provider_ended() {
    use crate::daemon::holder_registry::{Kind, Process, Record};
    const NAME: &str = "host::agent_execution::tests::acp_mode::abandoned_pending_row_from_earlier_build_does_not_block_earlier_provider_ended";
    if isolated(NAME).is_some() {
        return;
    }
    let (killed, mut request, path) = fixture();
    let root = path.parent().unwrap();
    install_fixture_scripts(root);
    install_fixture_provider(root, "muse", "muse");
    let Destination::New(spec) = &mut request.destination else {
        unreachable!()
    };
    spec.provider = Provider::Muse;
    let person = Authority::default();
    let accepted = submit(&killed, &person, request).unwrap();
    let first = settled(&killed, accepted.run.id);
    assert_eq!(first.state, State::Succeeded, "{first:?}");
    let named = || {
        let session = super::resume::session_of(&killed, accepted.agent.id);
        session.launch.session_id.is_some().then_some(session)
    };
    eventually(|| named().is_some(), "the conversation got no name");
    let chat = named().unwrap();
    let provider = killed.lock().unwrap().chats[&chat.id].handle();
    super::resume::pane_in_a_new_channel(
        &killed,
        &root.join("project"),
        crate::model::CardId::from_uuid(accepted.agent.id.as_uuid()),
        chat,
    );
    let process = provider.provider_process().unwrap();
    assert_eq!(unsafe { libc::kill(process.pid, libc::SIGKILL) }, 0);
    eventually(|| provider.is_completed(), "the provider never ended");

    // Start a fresh daemon so the in-memory `ended_providers` cache is empty.
    let (next, _, _) = fixture_after_a_restart();
    let source = super::resume::session_of(&next, accepted.agent.id);
    let store = registry(&next).unwrap();
    let boot = crate::daemon::read_boot_id().unwrap();
    let mut tried = source.clone();
    tried.proof = Some(crate::model::HostSessionProof {
        host_incarnation: crate::model::HostIncarnation::new("earlier-build"),
        ..next.lock().unwrap().proof().clone()
    });
    store
        .lock()
        .unwrap()
        .fresh_agent_authority(&HostedSession::Chat(tried.clone()))
        .unwrap();

    // While the pending helper is still alive, prompts must still be refused.
    let live_actor = uuid::Uuid::new_v4();
    let live_process = Process::read(std::process::id() as i32).unwrap();
    let live_owner = Record {
        version: 4,
        kind: Kind::Native,
        application: crate::instance::APPLICATION_ID.into(),
        boot: boot.clone(),
        terminal: source.id,
        holder: live_process.clone(),
        root: live_process,
        build: None,
    };
    store
        .lock()
        .unwrap()
        .register_pending_native_actor_ownership(
            live_actor,
            &live_owner,
            &tried,
            Err("fixture scope"),
        )
        .unwrap();
    assert!(
        !crate::host::agent_execution::resume::earlier_provider_ended(&store, &source).unwrap(),
        "a live pending helper must still block prompts"
    );
    store
        .lock()
        .unwrap()
        .forget_uninstalled_native_actor(
            &crate::chat::runtime::ActorIdentity {
                instance: live_actor,
                record: live_owner,
            },
            &tried,
        )
        .unwrap();

    // Once that pending helper has exited, the leftover pending row must not
    // refuse prompts forever.
    let mut child = std::process::Command::new("/bin/sleep")
        .arg("60")
        .spawn()
        .unwrap();
    let dead_process = Process::read(child.id() as i32).unwrap();
    let _ = child.kill();
    let _ = child.wait();
    let dead_actor = uuid::Uuid::new_v4();
    let dead_owner = Record {
        version: 4,
        kind: Kind::Native,
        application: crate::instance::APPLICATION_ID.into(),
        boot,
        terminal: source.id,
        holder: dead_process.clone(),
        root: dead_process,
        build: None,
    };
    store
        .lock()
        .unwrap()
        .register_pending_native_actor_ownership(
            dead_actor,
            &dead_owner,
            &tried,
            Err("fixture scope"),
        )
        .unwrap();
    assert!(
        crate::host::agent_execution::resume::earlier_provider_ended(&store, &source).unwrap(),
        "a proved-gone pending helper must not block prompts"
    );
    let submitted = submit(
        &next,
        &person,
        Submit {
            name: None,
            destination: Destination::Existing(accepted.agent.id),
            prompt: "Carry on".into(),
            idempotency_key: "after-pending-helper-gone".into(),
        },
    )
    .unwrap();
    let answered = settled(&next, submitted.run.id);
    assert_eq!(answered.state, State::Succeeded, "{answered:?}");
    crate::host::finish_chat_shutdown(&next).unwrap();
}

/// A version that ran these providers itself leaves its agents without a helper
/// to take up again, whether an update kills it or it stops by itself. The next
/// prompt starts each conversation in one, which the agent then belongs to.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_helper_takes_over_the_agents_of_a_daemon_that_ran_them_itself() {
    take_over_from_a_daemon_that_ran_them_itself(false);
}

/// A provider that can't open the conversation then costs the agent nothing but
/// that prompt.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn agents_stay_open_where_a_helper_cannot_open_their_conversations() {
    take_over_from_a_daemon_that_ran_them_itself(true);
}

fn take_over_from_a_daemon_that_ran_them_itself(refused_first: bool) {
    const HELPERS: &str = "CAGENTS_RETAINED_ACTOR_FIXTURE";
    if isolated_retained() {
        return;
    }
    // SAFETY: this test has its process to itself, and runs no daemon yet.
    unsafe { std::env::remove_var(HELPERS) };
    let (earlier, request, path) = fixture();
    let root = path.parent().unwrap();
    let person = Authority::default();
    let agents = left_by_a_daemon_that_ran_them_itself(&earlier, &request, root);

    // SAFETY: as above. Nothing else here reads or writes the environment now.
    unsafe { std::env::set_var(HELPERS, "1") };
    let (next, _, _) = fixture_after_a_restart();
    let _lease = lost_helper::leased(&next);
    let _notifications = lost_helper::notified(&next);
    let ask = |agent, prompt: &str| {
        let submitted = submit(
            &next,
            &person,
            Submit {
                name: None,
                destination: Destination::Existing(agent),
                prompt: prompt.into(),
                idempotency_key: format!("{agent}: {prompt}"),
            },
        )
        .unwrap();
        settled(&next, submitted.run.id)
    };
    for (agent, held, state) in &agents {
        if refused_first {
            let signed_out = state.join("signed-out");
            std::fs::write(&signed_out, "").unwrap();
            let refused = ask(*agent, "While signed out");
            assert_eq!(refused.state, State::Failed, "{refused:?}");
            std::fs::remove_file(signed_out).unwrap();
            let kept = registry(&next)
                .unwrap()
                .lock()
                .unwrap()
                .agent(*agent)
                .unwrap();
            assert!(!kept.closed, "{refused:?}");
            assert!(
                super::resume::panes(&next).contains(&super::resume::session_of(&next, *agent))
            );
        }
        for prompt in ["Carry on", "And once more"] {
            let answered = ask(*agent, prompt);
            assert_eq!(answered.state, State::Succeeded, "{answered:?}");
            assert_eq!(prompts_with(state, prompt), 1);
        }
        // The same conversation goes on in the same pane, under this daemon.
        let taken = super::resume::session_of(&next, *agent);
        assert!(refused_first || taken.id == held.id);
        assert_eq!(taken.launch.session_id, held.launch.session_id);
        assert_eq!(taken.proof.as_ref(), Some(next.lock().unwrap().proof()));
        assert!(taken.native_continuity.is_retained_actor(), "{taken:?}");
        assert!(super::resume::panes(&next).contains(&taken));
    }
    crate::host::finish_chat_shutdown(&next).unwrap();
}

/// An Antigravity and a Muse agent that `earlier` ran itself, each shown in a
/// pane, whose providers have ended: with the conversation it holds of each and
/// where its provider keeps what it was asked.
fn left_by_a_daemon_that_ran_them_itself(
    earlier: &SharedHost,
    request: &Submit,
    root: &Path,
) -> [(AgentId, chat::Session, std::path::PathBuf); 2] {
    install_fixture_scripts(root);
    std::fs::create_dir_all(root.join("home/.gemini")).unwrap();
    install_muse_account();
    let agents =
        [(Provider::Antigravity, "agy"), (Provider::Muse, "muse")].map(|(provider, program)| {
            let state = install_fixture_provider(root, program, program);
            let mut request = request.clone();
            request.idempotency_key = program.into();
            let Destination::New(spec) = &mut request.destination else {
                unreachable!()
            };
            spec.provider = provider;
            let accepted = submit(earlier, &Authority::default(), request).unwrap();
            let first = settled(earlier, accepted.run.id);
            assert_eq!(first.state, State::Succeeded, "{first:?}");
            let agent = accepted.agent.id;
            let held = || super::resume::session_of(earlier, agent);
            eventually(
                || held().launch.session_id.is_some(),
                "the conversation got no name",
            );
            super::resume::pane_in_a_new_channel(
                earlier,
                &root.join("project"),
                crate::model::CardId::from_uuid(agent.as_uuid()),
                held(),
            );
            (agent, held(), state)
        });
    for (_, held, _) in &agents {
        assert!(!held.native_continuity.retains_provider());
        let provider = earlier.lock().unwrap().chats[&held.id].handle();
        let process = provider.provider_process().unwrap();
        assert_eq!(unsafe { libc::kill(process.pid, libc::SIGKILL) }, 0);
        eventually(|| provider.is_completed(), "the provider never ended");
    }
    agents
}

/// A window that shows such a chat gets it open again without asking for that,
/// where an update ended the daemon, and nothing is sent to it.
#[cfg(target_os = "linux")]
#[test]
fn a_window_gets_the_chats_open_that_an_update_ended() {
    use crate::terminal_ipc::ProtocolErrorCode;

    let Some(ended) = EndedWithUpdate::isolated() else {
        return;
    };
    let next = &ended.next;
    for (_, held, _) in &ended.agents {
        // Nothing says yet that an update ended them.
        let refused = ended.resolve(WINDOW, held).unwrap_err();
        assert_eq!(refused.code, ProtocolErrorCode::TerminalNotFound);
        assert!(refused.retryable);
        assert!(!next.lock().unwrap().chats.contains_key(&held.id));
    }
    ended.note();
    for (agent, held, state) in &ended.agents {
        let asked = prompts(state);
        let opened = ended.open(WINDOW, held);
        assert!(chat::is_upgrade_recovery(held, &opened), "{opened:?}");
        assert!(opened.native_continuity.is_retained_actor(), "{opened:?}");
        assert_eq!(super::resume::session_of(next, *agent), opened);
        assert!(super::resume::panes(next).contains(&opened));
        assert_eq!(ended.open(WINDOW + 1, held), opened);
        assert_eq!(prompts(state), asked);

        ended.carry_on(*agent, state);
        assert_eq!(super::resume::session_of(next, *agent), opened);
    }
    crate::host::finish_chat_shutdown(next).unwrap();
}

/// Where its provider can't open the conversation, every window still offers to
/// reopen it, which works once the provider can.
#[cfg(target_os = "linux")]
#[test]
fn a_chat_that_an_update_ended_can_be_reopened_after_it_did_not_open() {
    use crate::terminal_ipc::ProtocolErrorCode;

    let Some(ended) = EndedWithUpdate::isolated() else {
        return;
    };
    let next = &ended.next;
    ended.note();
    // The person reopens one of them, and only writes to the other.
    for ((agent, held, state), reopens) in ended.agents.iter().zip([true, false]) {
        let signed_out = state.join("signed-out");
        std::fs::write(&signed_out, "").unwrap();
        for window in [WINDOW, WINDOW + 1] {
            let refused = ended.resolve(window, held).unwrap_err();
            assert_eq!(refused.code, ProtocolErrorCode::TerminalNotFound);
            assert!(refused.retryable);
            assert!(!next.lock().unwrap().chats.contains_key(&held.id));
            assert_eq!(super::resume::session_of(next, *agent), *held);
            assert!(super::resume::panes(next).contains(held));
        }
        std::fs::remove_file(signed_out).unwrap();

        if reopens {
            // What a window asks then.
            let mut session = held.clone();
            session.proof = Some(next.lock().unwrap().proof().clone());
            let reopened = crate::host::chat::process(
                next,
                WINDOW,
                ClientRequest::ChatStart {
                    session,
                    source: None,
                    terminate_source: false,
                    execution_environment: Default::default(),
                },
            );
            let Ok(ServerResponse::ChatAttached { session, .. }) = reopened else {
                panic!("the chat did not reopen: {reopened:?}")
            };
            assert!(chat::is_upgrade_recovery(held, &session), "{session:?}");
            assert_eq!(super::resume::session_of(next, *agent), session);
        }
        ended.carry_on(*agent, state);
        let opened = super::resume::session_of(next, *agent);
        assert!(opened.native_continuity.is_retained_actor(), "{opened:?}");
        assert_eq!(ended.open(WINDOW + 1, held), opened);
    }
    crate::host::finish_chat_shutdown(next).unwrap();
}

#[cfg(target_os = "linux")]
const WINDOW: ClientId = 41;

/// The daemon after one that ran its agents itself, which two windows ask.
#[cfg(target_os = "linux")]
struct EndedWithUpdate {
    next: SharedHost,
    root: std::path::PathBuf,
    agents: [(AgentId, chat::Session, std::path::PathBuf); 2],
    _lease: crate::daemon::HostLease,
    _notifications: crate::host::notifications::Broker,
}

#[cfg(target_os = "linux")]
impl EndedWithUpdate {
    /// `None` in the process that only runs the test in another one.
    fn isolated() -> Option<Self> {
        const HELPERS: &str = "CAGENTS_RETAINED_ACTOR_FIXTURE";
        if isolated_retained() {
            return None;
        }
        // SAFETY: this test has its process to itself, and runs no daemon yet.
        unsafe { std::env::remove_var(HELPERS) };
        let (earlier, request, path) = fixture();
        let root = path.parent().unwrap().to_path_buf();
        let agents = left_by_a_daemon_that_ran_them_itself(&earlier, &request, &root);
        // SAFETY: as above. Nothing else here reads or writes the environment now.
        unsafe { std::env::set_var(HELPERS, "1") };
        let (next, _, _) = fixture_after_a_restart();
        for window in [WINDOW, WINDOW + 1] {
            next.lock().unwrap().register_client(window);
        }
        Some(Self {
            _lease: lost_helper::leased(&next),
            _notifications: lost_helper::notified(&next),
            next,
            root,
            agents,
        })
    }

    /// Has the daemon read what an update noted of these agents.
    fn note(&self) {
        let mut noted = crate::update::Hosted::default();
        for (_, held, _) in &self.agents {
            noted.names.push(crate::update::EndedName {
                chat: held.id,
                provider: held.launch.provider,
                conversation: held.launch.session_id.clone().unwrap(),
            });
        }
        let note = self.root.join("hosted.json");
        std::fs::write(&note, serde_json::to_vec(&noted).unwrap()).unwrap();
        crate::host::update_recovery::continue_ended(&self.next, &note).unwrap();
    }

    fn resolve(
        &self,
        window: ClientId,
        source: &chat::Session,
    ) -> Result<chat::Session, crate::terminal_ipc::ProtocolError> {
        crate::host::chat::upgrade_resolution::resolve_existing(&self.next, window, source)
    }

    /// Has the window ask for the chat and show what it is given.
    fn open(&self, window: ClientId, source: &chat::Session) -> chat::Session {
        let session = self.resolve(window, source).unwrap();
        let ServerResponse::ChatAttached { session, snapshot } =
            crate::host::chat::process(&self.next, window, ClientRequest::ChatAttach { session })
                .unwrap()
        else {
            panic!("the chat did not attach")
        };
        assert!(snapshot.ready && !snapshot.exited, "{snapshot:?}");
        assert_eq!(snapshot.session_id, source.launch.session_id);
        session
    }

    /// Sends the agent a prompt, which its conversation answers once.
    fn carry_on(&self, agent: AgentId, state: &Path) {
        let submitted = submit(
            &self.next,
            &Authority::default(),
            Submit {
                name: None,
                destination: Destination::Existing(agent),
                prompt: "Carry on".into(),
                idempotency_key: format!("{agent}: carry on"),
            },
        )
        .unwrap();
        let answered = settled(&self.next, submitted.run.id);
        assert_eq!(answered.state, State::Succeeded, "{answered:?}");
        assert_eq!(prompts_with(state, "Carry on"), 1);
    }
}

#[test]
fn cli_resume_retries_the_unnamed_acp_agents_initial_prompt_once() {
    resume_unnamed_acp_agent(
        "host::agent_execution::tests::acp_mode::cli_resume_retries_the_unnamed_acp_agents_initial_prompt_once",
        false,
    );
}

#[test]
fn native_resume_retries_the_unnamed_acp_agents_initial_prompt_once() {
    resume_unnamed_acp_agent(
        "host::agent_execution::tests::acp_mode::native_resume_retries_the_unnamed_acp_agents_initial_prompt_once",
        true,
    );
}

/// In a helper of its own, such a chat goes on as another chat, which owes the
/// person the same first prompt.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_resume_sends_a_held_agent_the_first_prompt_its_sign_in_refused() {
    first_prompt_follows_the_sign_in(false, resumed);
}

/// The first task an agent session gave, sent again once the session that
/// started the agent resumes it, is still that session's message.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_first_task_a_session_gave_stays_its_message_after_sign_in() {
    first_prompt_follows_the_sign_in(true, resumed);
}

/// The caller that started `agent` reopens it: only it may give its first
/// prompt again.
fn resumed(
    host: &SharedHost,
    caller: &Authority,
    agent: crate::model::AgentId,
    _: chat::Session,
) -> crate::model::TerminalId {
    let resumed =
        crate::host::agent_execution::resume::resume(host, caller, &agent.to_string()).unwrap();
    assert!(resumed.note.is_none(), "{:?}", resumed.note);
    assert_eq!(resumed.agent, Some(agent));
    resumed.session
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_window_sends_a_held_agent_the_first_prompt_its_sign_in_refused() {
    first_prompt_follows_the_sign_in(false, |host, _, _, stopped| {
        const WINDOW: crate::host::state::ClientId = 17;
        let _window = host.lock().unwrap().register_client(WINDOW);
        let ServerResponse::ChatResumePrepared { session } = crate::host::chat::process(
            host,
            WINDOW,
            ClientRequest::ChatPrepareResume { source: stopped },
        )
        .unwrap() else {
            panic!("the window was not given a chat to start");
        };
        let id = session.id;
        crate::host::chat::process(
            host,
            WINDOW,
            ClientRequest::ChatStart {
                session,
                source: None,
                terminate_source: false,
                execution_environment: Default::default(),
            },
        )
        .unwrap();
        id
    });
}

/// An agent's first prompt, which its sign-in refused, is sent once its chat
/// reopens signed in; `by_session` has an agent session, not the person,
/// start that agent.
fn first_prompt_follows_the_sign_in(
    by_session: bool,
    reopen: impl FnOnce(
        &SharedHost,
        &Authority,
        crate::model::AgentId,
        chat::Session,
    ) -> crate::model::TerminalId,
) {
    if isolated_retained() {
        return;
    }
    let (host, mut request, path) = fixture();
    let _lease = lost_helper::leased(&host);
    let _notifications = lost_helper::notified(&host);
    let root = path.parent().unwrap();
    install_fixture_scripts(root);
    let provider = install_fixture_provider(root, "agy", "agy");
    std::fs::create_dir_all(root.join("home/.gemini")).unwrap();
    let signed_out = provider.join("signed-out");
    std::fs::write(&signed_out, "").unwrap();
    let registry = registry(&host).unwrap();
    let asker = by_session.then(|| {
        let parent = submit(&host, &Authority::default(), request.clone()).unwrap();
        assert_eq!(settled(&host, parent.run.id).state, State::Succeeded);
        let registry = registry.lock().unwrap();
        let session = registry
            .agent(parent.agent.id)
            .unwrap()
            .session
            .unwrap()
            .id();
        (session, registry.retained_agent_authority(session).unwrap())
    });
    let Destination::New(spec) = &mut request.destination else {
        unreachable!()
    };
    spec.provider = Provider::Antigravity;
    spec.permission_mode = Some("plan".into());
    request.idempotency_key = "signed-out agent".into();
    let caller = asker
        .as_ref()
        .map_or_else(Authority::default, |(_, authority)| authority.clone());
    let accepted = submit(&host, &caller, request.clone()).unwrap();
    let refused = settled(&host, accepted.run.id);
    assert_eq!(refused.state, State::Failed, "{refused:?}");
    let bound = || {
        let agent = registry.lock().unwrap().agent(accepted.agent.id).unwrap();
        let Some(HostedSession::Chat(session)) = agent.session else {
            panic!("the agent has no chat")
        };
        session
    };
    let stopped = bound();
    assert!(stopped.launch.session_id.is_none());
    let sent = || -> Vec<Value> {
        frames(&provider)
            .into_iter()
            .filter(|frame| frame["method"] == "session/prompt")
            .collect()
    };
    assert!(sent().is_empty());

    std::fs::remove_file(signed_out).unwrap();
    let reopened = reopen(&host, &caller, accepted.agent.id, stopped.clone());
    assert_ne!(reopened, stopped.id);
    assert_eq!(bound().id, reopened);
    let latest = || {
        registry
            .lock()
            .unwrap()
            .latest_agent_run(accepted.agent.id)
            .unwrap()
    };
    eventually(
        || latest().id != accepted.run.id,
        "the first prompt was not sent again",
    );
    let answered = settled(&host, latest().id);
    assert_eq!(answered.state, State::Succeeded, "{answered:?}");
    let [prompt]: [Value; 1] = sent().try_into().unwrap();
    let text = prompt["params"]["prompt"][0]["text"].as_str().unwrap();
    let retry = registry
        .lock()
        .unwrap()
        .agent_request(answered.id)
        .unwrap()
        .idempotency_key;
    let tail = format!(
        "{}{}",
        crate::host::model::RESUMED_SIGN_IN_KEY,
        accepted.run.id
    );
    match asker {
        Some((session, _)) => {
            let from = crate::agent_execution::mailbox::short(session);
            assert!(
                text.starts_with(&format!("[cagents task from session {from}"))
                    && text.contains(&format!("]\n{}\n[", request.prompt)),
                "{text}"
            );
            assert_eq!(retry, crate::agent_execution::owner_run_key(session, &tail));
        }
        None => {
            assert_eq!(text, request.prompt);
            assert_eq!(retry, tail);
        }
    }
    crate::host::finish_chat_shutdown(&host).unwrap();
}

fn resume_unnamed_acp_agent(test: &str, native: bool) {
    if isolated(test).is_some() {
        return;
    }
    let (host, mut request, path) = fixture();
    let root = path.parent().unwrap();
    install_fixture_scripts(root);
    let provider = install_fixture_provider(root, "agy", "agy");
    std::fs::create_dir_all(root.join("home/.gemini")).unwrap();
    let settings = crate::agent::antigravity::settings_path(None, &root.join("home"));
    if native {
        std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
        std::fs::write(&settings, r#"{"toolPermission":"request-review"}"#).unwrap();
        std::fs::write(provider.join("permission-follows-settings"), "").unwrap();
        request.prompt = "permission to edit the fixture configuration".into();
    }
    let marker = provider.join("signed-out");
    std::fs::write(&marker, "").unwrap();
    let Destination::New(spec) = &mut request.destination else {
        unreachable!()
    };
    spec.provider = Provider::Antigravity;
    spec.permission_mode = (!native).then(|| "plan".into());
    let person = Authority::default();
    let accepted = submit(&host, &person, request.clone()).unwrap();
    let failed = settled(&host, accepted.run.id);
    assert_eq!(failed.state, State::Failed, "{failed:?}");
    assert!(failed.provider_key.is_none());
    let registry = registry(&host).unwrap();
    let agent = registry.lock().unwrap().agent(accepted.agent.id).unwrap();
    let Some(HostedSession::Chat(stopped)) = agent.session else {
        panic!("agent owns no stopped chat")
    };
    let old = host.lock().unwrap().chats[&stopped.id].handle();
    eventually(|| old.is_completed(), "the failed provider never completed");
    assert!(old.confirmed_session_id().is_none());
    assert!(old.permission_mode().is_none());
    assert_eq!(
        old.antigravity_startup_policy().unwrap().mode(),
        if native { "default" } else { "plan" }
    );

    let followup = submit(
        &host,
        &person,
        Submit {
            name: None,
            destination: Destination::Existing(agent.id),
            prompt: "This follow-up cannot reopen the signed-out provider".into(),
            idempotency_key: "still-signed-out".into(),
        },
    )
    .unwrap();
    assert_eq!(settled(&host, followup.run.id).state, State::Failed);

    let id = agent.id.to_string();
    let source = host.lock().unwrap().chats[&stopped.id].current_session();
    let resume_pane = || {
        crate::host::chat::process(
            &host,
            17,
            ClientRequest::ChatResumeDirect {
                source: source.clone(),
                execution_environment: Default::default(),
            },
        )
    };
    let resume_cli = || crate::host::agent_execution::resume::resume(&host, &person, &id);
    if native {
        assert!(resume_pane().is_err());
    } else {
        assert!(resume_cli().is_err());
    }
    assert!(
        host.lock().unwrap().chats[&stopped.id]
            .handle()
            .same_actor(&old)
    );
    assert!(
        frames(&provider)
            .iter()
            .all(|frame| frame["method"] != "session/prompt")
    );
    if native {
        std::fs::write(&settings, r#"{"toolPermission":"always-proceed"}"#).unwrap();
    }
    std::fs::remove_file(marker).unwrap();
    if native {
        // Accept but do not dispatch other work so the reply has to preserve
        // the initial prompt until the person's next attempt can take a slot.
        let held = {
            let mut store = registry.lock().unwrap();
            let mut other = request.clone();
            (0..crate::agent_execution::concurrency::DEFAULT_TOTAL)
                .map(|index| {
                    other.idempotency_key = format!("held-slot-{index}");
                    store.submit_agent(&Origin::User, &other, now()).unwrap()
                })
                .collect::<Vec<_>>()
        };
        let failure = resume_pane().unwrap_err();
        assert_eq!(
            failure.code,
            crate::terminal_ipc::ProtocolErrorCode::TerminalUnavailable
        );
        assert!(failure.retryable);
        assert!(
            failure
                .message
                .contains(crate::agent_execution::concurrency::REFUSAL)
        );
        assert_eq!(
            registry
                .lock()
                .unwrap()
                .latest_agent_run(agent.id)
                .unwrap()
                .id,
            followup.run.id
        );
        assert!(
            host.lock().unwrap().chats[&stopped.id]
                .handle()
                .same_actor(&old)
        );
        assert_eq!(
            registry.lock().unwrap().agent(agent.id).unwrap().session,
            Some(HostedSession::Chat(stopped.clone())),
            "a refused prompt must not change the agent's saved provider identity"
        );
        let other_window = crate::host::chat::process(
            &host,
            18,
            ClientRequest::ChatAttach {
                session: source.clone(),
            },
        )
        .unwrap();
        assert!(matches!(other_window,
            ServerResponse::ChatAttached { session, snapshot }
                if session == source && snapshot.exited && !snapshot.ready
        ));
        assert!(matches!(
            crate::host::chat::process(
                &host,
                17,
                ClientRequest::ChatReadExitedQueue { source: source.clone(), execution: None },
            ),
            Ok(ServerResponse::ChatExitedQueue { source: id, .. }) if id == stopped.id
        ));
        let released = &held[0].run;
        registry
            .lock()
            .unwrap()
            .update_agent_run(
                released.id,
                released.revision,
                Update::Finished {
                    state: State::Cancelled,
                    result: Default::default(),
                },
                now(),
            )
            .unwrap();
        let ServerResponse::ChatAttached { session, snapshot } = resume_pane().unwrap() else {
            panic!("the pane did not reopen");
        };
        let installed = host.lock().unwrap().chats[&stopped.id].handle();
        assert!(!installed.same_actor(&old));
        assert_eq!(session.id, stopped.id);
        assert!(snapshot.ready && session.launch.session_id.is_some());
        assert_eq!(
            registry.lock().unwrap().agent(agent.id).unwrap().session,
            Some(HostedSession::Chat(session)),
            "the learned provider identity was not saved with the existing agent"
        );
        assert!(matches!(
            resume_pane().unwrap(),
            ServerResponse::ChatAttached { .. }
        ));
        assert!(
            host.lock().unwrap().chats[&stopped.id]
                .handle()
                .same_actor(&installed)
        );
    } else {
        let resumed = resume_cli().unwrap();
        assert!(!resumed.already_running);
        assert_eq!(resumed.session, stopped.id);
        assert_eq!(resumed.agent, Some(agent.id));
        assert!(resume_cli().unwrap().already_running);
    }
    let replay = registry.lock().unwrap().latest_agent_run(agent.id).unwrap();
    assert_ne!(replay.id, accepted.run.id);
    assert_ne!(replay.id, followup.run.id);
    if native {
        let [approval]: [chat::Request; 1] = pending_requests(&host, agent.id).try_into().unwrap();
        crate::host::chat::process(
            &host,
            17,
            ClientRequest::ChatCommand {
                chat_id: stopped.id,
                command: Command::Answer {
                    request_id: approval.id,
                    action: "cancel".into(),
                    answers: Vec::new(),
                },
            },
        )
        .unwrap();
    }
    let replay = settled(&host, replay.id);
    assert_eq!(replay.state, State::Succeeded);
    if native {
        assert!(
            replay.result.text.contains("Left config.toml unchanged."),
            "{replay:?}"
        );
    }

    let prompts: Vec<_> = frames(&provider)
        .into_iter()
        .filter(|frame| frame["method"] == "session/prompt")
        .collect();
    assert_eq!(prompts.len(), 1);
    assert_eq!(prompts[0]["params"]["prompt"][0]["text"], request.prompt);
    assert!(close(&host, &person, agent.id).unwrap().closed);
}

/// `agent set`: only the owner changes the model and effort, only to what
/// the provider lists, through the commands the pane's model picker sends,
/// so the conversation's snapshot, which the picker shows, carries it. A
/// conversation whose provider stopped while idle is reopened to take it.
#[test]
fn an_owner_changes_its_agent_s_model_and_effort_between_runs() {
    if isolated("host::agent_execution::tests::acp_mode::an_owner_changes_its_agent_s_model_and_effort_between_runs").is_some() {
        return;
    }
    use crate::agent_execution::Settings;
    let (host, mut request, path) = fixture();
    let root = path.parent().unwrap();
    install_fixture_scripts(root);
    install_fixture_provider(root, "agy", "agy");
    let Destination::New(spec) = &mut request.destination else {
        unreachable!()
    };
    spec.provider = Provider::Antigravity;
    let person = Authority::default();
    let accepted = submit(&host, &person, request).unwrap();
    assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
    let agent = accepted.agent.id;
    let Some(HostedSession::Chat(source)) = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .agent(agent)
        .unwrap()
        .session
    else {
        panic!("Antigravity did not bind the conversation");
    };
    let change = |authority: &Authority, model: Option<&str>, effort: Option<&str>| {
        super::super::settings::change(
            &host,
            authority,
            agent,
            Settings {
                model: model.map(Into::into),
                reasoning_effort: effort.map(Into::into),
                fast: None,
            },
        )
    };

    // The agent is its owner's to change, not its own.
    let itself = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .retained_agent_authority(source.id)
        .unwrap();
    use crate::terminal_ipc::ProtocolErrorCode;
    let error = change(&itself, Some("gemini-4-neon"), None).unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::InvalidRequest);
    assert!(!error.retryable);
    assert!(error.message.contains("does not own"), "{}", error.message);

    let error = change(&person, Some("gpt-5"), None).unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::InvalidRequest);
    assert!(!error.retryable);
    assert!(
        error
            .message
            .starts_with("Antigravity doesn't offer the model \"gpt-5\". Choose one of: ")
            && error.message.contains("gemini-3.8-flash (Fixture Flash)")
            && error.message.contains("gemini-4-neon (Fixture Neon)"),
        "{}",
        error.message
    );
    let error = change(&person, Some("gemini-3.8-flash"), Some("xhigh")).unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::InvalidRequest);
    assert!(!error.retryable);
    assert!(
        error.message.ends_with("Choose one of: low, medium, high"),
        "{}",
        error.message
    );

    let applied = change(&person, Some("gemini-4-neon"), Some("xhigh")).unwrap();
    assert_eq!(
        (
            applied.model.as_deref(),
            applied.reasoning_effort.as_deref()
        ),
        (Some("gemini-4-neon"), Some("xhigh"))
    );
    assert!(
        applied.confirmed && !applied.reopened && !applied.busy,
        "{applied:?}"
    );
    // Recorded agent spec, status/list, and `launch_options(spec)` stay in step.
    let (recorded, _) = status(&host, &person, agent).unwrap();
    assert_eq!(recorded.spec.model.as_deref(), Some("gemini-4-neon"));
    assert_eq!(recorded.spec.reasoning_effort.as_deref(), Some("xhigh"));
    let relaunch_args = super::super::launch_options(&recorded.spec);
    assert!(
        relaunch_args
            .windows(2)
            .any(|pair| pair == ["--model", "gemini-4-neon"]),
        "{relaunch_args:?}"
    );
    assert!(
        relaunch_args.windows(2).any(|pair| pair[1] == "xhigh"),
        "{relaunch_args:?}"
    );
    let handle = host.lock().unwrap().chats[&source.id].handle();
    let snapshot = handle.snapshot(None).unwrap();
    assert_eq!(
        (snapshot.selected_model, snapshot.reasoning),
        (Some("gemini-4-neon".into()), Some("xhigh".into()))
    );
    // Changing it on its owner's behalf takes nothing over.
    assert!(
        !registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .agent_is_interactive(agent)
            .unwrap()
    );

    // Switching to a model that does not support `xhigh` drops `reasoning_effort`
    // from `agent.spec` as well.
    let applied = change(&person, Some("gemini-3.8-flash"), None).unwrap();
    assert!(applied.confirmed, "{applied:?}");
    let (recorded, _) = status(&host, &person, agent).unwrap();
    assert_eq!(recorded.spec.model.as_deref(), Some("gemini-3.8-flash"));
    assert_eq!(recorded.spec.reasoning_effort, None);
    let relaunch_args = super::super::launch_options(&recorded.spec);
    assert!(
        relaunch_args
            .windows(2)
            .any(|pair| pair == ["--model", "gemini-3.8-flash"])
            && !relaunch_args.iter().any(|arg| arg == "xhigh"),
        "{relaunch_args:?}"
    );

    // Switch back to `gemini-4-neon` + `xhigh` before testing idle park + reopen.
    let applied = change(&person, Some("gemini-4-neon"), Some("xhigh")).unwrap();
    assert!(applied.confirmed, "{applied:?}");

    // An effort alone is the current model's, and a provider stopped while
    // idle is reopened to take it; while retiring or under update hold,
    // `agent.settings.v1` refuses as retryable `TerminalUnavailable`.
    host.lock().unwrap().retiring_providers.insert(
        source.id,
        Arc::new(crate::host::chat::capacity::provider_retirement::Completion::default()),
    );
    let retiring_error = change(&person, None, Some("low")).unwrap_err();
    assert_eq!(retiring_error.code, ProtocolErrorCode::TerminalUnavailable);
    assert!(retiring_error.retryable, "{retiring_error:?}");
    host.lock().unwrap().retiring_providers.remove(&source.id);

    retire_idle_provider(&handle);
    assert!(handle.provider_parked());
    let runtime = crate::instance::runtime_directory().unwrap();
    let drain = crate::instance::UpdateDrain::acquire_in(&runtime).unwrap();
    let hold_error = change(&person, None, Some("low")).unwrap_err();
    assert_eq!(hold_error.code, ProtocolErrorCode::TerminalUnavailable);
    assert!(hold_error.retryable, "{hold_error:?}");
    drop(drain);

    let applied = change(&person, None, Some("low")).unwrap();
    assert!(applied.confirmed && applied.reopened, "{applied:?}");
    let (recorded, _) = status(&host, &person, agent).unwrap();
    assert_eq!(recorded.spec.model.as_deref(), Some("gemini-4-neon"));
    assert_eq!(recorded.spec.reasoning_effort.as_deref(), Some("low"));
    let reopened = host.lock().unwrap().chats[&source.id].handle();
    assert_eq!(
        reopened.local_model_settings(),
        Some((Some("gemini-4-neon".into()), Some("low".into())))
    );
    let (next, _) = prompt(
        &host,
        &person,
        Submit {
            name: None,
            destination: Destination::Existing(agent),
            prompt: "Carry on under the new effort".into(),
            idempotency_key: "after-settings".into(),
        },
        false,
    )
    .unwrap();
    assert_eq!(settled(&host, next.run.id).state, State::Succeeded);

    // Partial failure (`SetModel` succeeds, subsequent `SetFastMode(true)`
    // fails because Antigravity has no fast mode): the model change that
    // succeeded on the live provider must still be persisted to `agent.spec`.
    let partial_err = super::super::settings::change(
        &host,
        &person,
        agent,
        Settings {
            model: Some("gemini-3.8-flash".into()),
            reasoning_effort: Some("high".into()),
            fast: Some(true),
        },
    )
    .unwrap_err();
    assert_eq!(partial_err.code, ProtocolErrorCode::InvalidRequest);
    assert!(!partial_err.retryable, "{partial_err:?}");
    let (recorded, _) = status(&host, &person, agent).unwrap();
    assert_eq!(recorded.spec.model.as_deref(), Some("gemini-3.8-flash"));
    assert_eq!(recorded.spec.reasoning_effort.as_deref(), Some("high"));

    // Changing model via the native picker (`ChatCommand::SetModel`), including
    // clearing `reasoning` to `None`, also keeps the recorded agent spec in step.
    const WINDOW: u64 = 77;
    host.lock().unwrap().register_client(WINDOW);
    crate::host::chat::process(
        &host,
        WINDOW,
        ClientRequest::ChatAttach {
            session: source.clone(),
        },
    )
    .unwrap();
    crate::host::chat::process(
        &host,
        WINDOW,
        ClientRequest::ChatCommand {
            chat_id: source.id,
            command: crate::chat::Command::SetModel {
                model: "gemini-4-neon".into(),
                reasoning: Some("medium".into()),
            },
        },
    )
    .unwrap();
    let (recorded, _) = status(&host, &person, agent).unwrap();
    assert_eq!(recorded.spec.model.as_deref(), Some("gemini-4-neon"));
    assert_eq!(recorded.spec.reasoning_effort.as_deref(), Some("medium"));

    crate::host::chat::process(
        &host,
        WINDOW,
        ClientRequest::ChatCommand {
            chat_id: source.id,
            command: crate::chat::Command::SetModel {
                model: "gemini-3.8-flash".into(),
                reasoning: None,
            },
        },
    )
    .unwrap();
    let (recorded, _) = status(&host, &person, agent).unwrap();
    assert_eq!(recorded.spec.model.as_deref(), Some("gemini-3.8-flash"));
    assert_eq!(recorded.spec.reasoning_effort, None);

    // Once a person takes the agent over, its controls are theirs.
    registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .claim_agent_interaction(agent, None)
        .unwrap();
    let taken_over = change(&person, None, Some("high")).unwrap_err();
    assert_eq!(taken_over.code, ProtocolErrorCode::InvalidRequest);
    assert!(!taken_over.retryable);
    assert_eq!(taken_over.message, super::super::settings::TAKEN_OVER);
    crate::host::finish_chat_shutdown(&host).unwrap();
}

#[test]
fn dispatch_accepts_confirmed_identity_learned_between_accept_and_send() {
    if isolated(
        "host::agent_execution::tests::acp_mode::dispatch_accepts_confirmed_identity_learned_between_accept_and_send",
    )
    .is_some()
    {
        return;
    }
    let (host, mut request, path) = fixture();
    let root = path.parent().unwrap();
    install_fixture_scripts(root);
    let provider = install_fixture_provider(root, "agy", "agy");
    std::fs::create_dir_all(root.join("home/.gemini")).unwrap();
    let Destination::New(spec) = &mut request.destination else {
        unreachable!()
    };
    spec.provider = Provider::Antigravity;
    spec.permission_mode = Some("plan".into());
    let person = Authority::default();
    let initial = submit(&host, &person, request).unwrap();
    let first = settled(&host, initial.run.id);
    assert_eq!(first.state, State::Succeeded, "{first:?}");
    let store = registry(&host).unwrap();
    let named = {
        let agent = store.lock().unwrap().agent(initial.agent.id).unwrap();
        let Some(HostedSession::Chat(session)) = agent.session else {
            panic!("expected the Antigravity chat session");
        };
        session
    };
    assert!(
        named.launch.session_id.is_some(),
        "first turn should persist the confirmed ACP conversation ID"
    );
    let handle = host.lock().unwrap().chats[&named.id].handle();
    eventually(|| handle.is_idle(), "first turn stayed busy");

    let follow_up = {
        let mut store = store.lock().unwrap();
        store
            .submit_agent(
                &Origin::User,
                &Submit {
                    name: None,
                    destination: Destination::Existing(initial.agent.id),
                    prompt: "Prompt accepted before identity commit".into(),
                    idempotency_key: "confirmed-identity-dispatch-race".into(),
                },
                now(),
            )
            .unwrap()
    };
    let mut unnamed = named.clone();
    unnamed.launch.session_id = None;
    let mut accepted_before_identity = follow_up.clone();
    accepted_before_identity.agent.session = Some(HostedSession::Chat(unnamed));

    // A mismatch against a different already-bound conversation must still fail.
    let mut different_conversation = follow_up.clone();
    let mut other = named.clone();
    other.launch.session_id = Some("different-acp-conversation".into());
    different_conversation.agent.session = Some(HostedSession::Chat(other));
    assert!(
        store
            .lock()
            .unwrap()
            .validate_agent_dispatch(&different_conversation)
            .is_err()
    );

    // Validation accepts the learned identity and returns the current agent.
    let validated = store
        .lock()
        .unwrap()
        .validate_agent_dispatch(&accepted_before_identity)
        .unwrap();
    assert_eq!(validated.session, Some(HostedSession::Chat(named.clone())));

    // Keep the presentation stream unnamed (as retained helpers do) while the
    // agent row holds the confirmed identity, then claim and dispatch.
    host.lock()
        .unwrap()
        .chats
        .get_mut(&named.id)
        .unwrap()
        .set_launch_session_id(None);
    let claim = store
        .lock()
        .unwrap()
        .claim_agent_dispatch_staged(&accepted_before_identity, host.proof(), now())
        .unwrap()
        .expect("staged claim should accept confirmed identity learning");
    let mut active_claim = Some(claim);
    super::super::dispatch_with_claim(&host, &accepted_before_identity, None, &mut active_claim)
        .unwrap();
    let second = settled(&host, follow_up.run.id);
    assert_eq!(second.state, State::Succeeded, "{second:?}");
    let prompts: Vec<Value> = frames(&provider)
        .into_iter()
        .filter(|frame| frame["method"] == "session/prompt")
        .collect();
    assert_eq!(prompts.len(), 2, "{prompts:?}");
    assert_eq!(
        prompts[1]["params"]["prompt"][0]["text"],
        "Prompt accepted before identity commit"
    );
    crate::host::finish_chat_shutdown(&host).unwrap();
}
