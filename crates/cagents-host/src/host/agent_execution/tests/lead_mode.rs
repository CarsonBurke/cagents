//! A new agent is held to the permission mode its lead has when it starts.

use super::*;

const LOOSE: &str = "bypassPermissions";
const REFUSED: &str = "so it can't start a child in bypassPermissions.";

fn alone(test: &str) -> bool {
    isolated(&format!("host::agent_execution::tests::lead_mode::{test}")).is_none()
}

/// An agent that a person started, and one it asked for that waits for a slot.
struct Waiting {
    host: SharedHost,
    root: std::path::PathBuf,
    lead: AgentId,
    authority: Authority,
    child: Accepted,
    /// The prompts sent before the child's.
    sent: usize,
}

impl Waiting {
    fn start() -> Self {
        let (host, mut request, path) = fixture();
        let root = path.parent().unwrap().to_owned();
        let Destination::New(spec) = &mut request.destination else {
            unreachable!()
        };
        spec.permission_mode = Some(LOOSE.into());
        let lead = submit(&host, &Authority::default(), request.clone()).unwrap();
        assert_eq!(settled(&host, lead.run.id).state, State::Succeeded);
        let authority = agent_authority(&host, lead.agent.id);
        take_the_only_slot(&host, &request);
        let child = Submit {
            idempotency_key: "child".into(),
            ..request.clone()
        };
        let child = submit(&host, &authority, child).unwrap();
        assert!(waits_for_slot(&host, child.run.id));
        let sent = prompts(&root);
        Self {
            host,
            root,
            lead: lead.agent.id,
            authority,
            child,
            sent,
        }
    }

    /// Lowers the lead's mode as the app does.
    fn lower(&self) {
        let (lead, _) = status(&self.host, &Authority::default(), self.lead).unwrap();
        let handle = self
            .host
            .chat_presentation()
            .handle(lead.session.unwrap().id())
            .unwrap();
        handle
            .command(Command::SetPermissionMode {
                mode: "manual".into(),
            })
            .unwrap();
        eventually(
            || handle.permission_mode().is_some_and(|mode| mode != LOOSE),
            "the lead's mode never changed",
        );
    }

    /// Frees a slot for the child, and how its run came out.
    fn run(&self) -> Run {
        registry(&self.host)
            .unwrap()
            .lock()
            .unwrap()
            .use_concurrency(crate::agent_execution::concurrency::Setting::fixed(2));
        start_queued(&self.host, |accepted| {
            accepted.agent.id != self.child.agent.id
        })
        .unwrap();
        settled(&self.host, self.child.run.id)
    }

    /// The child's run ended with why, and nothing was started for it.
    fn assert_refused(&self, run: &Run) {
        assert_eq!(run.state, State::Failed, "{run:?}");
        let why = run.result.diagnostic.as_deref().unwrap();
        // The person can read it as well as the lead.
        assert!(
            why.starts_with("Not started: The agent that asked for it runs in "),
            "{why}"
        );
        assert!(why.contains(REFUSED), "{why}");
        assert!(
            why.ends_with("Only a person can start it in that mode. That takes a new agent."),
            "{why}"
        );
        let registry = registry(&self.host).unwrap();
        let child = registry.lock().unwrap().agent(self.child.agent.id).unwrap();
        assert!(child.session.is_none());
        assert_eq!(child.spec.permission_mode.as_deref(), Some(LOOSE));
        assert_eq!(prompts(&self.root), self.sent);
    }
}

#[test]
fn a_waiting_agent_starts_while_its_lead_keeps_its_mode() {
    if !alone("a_waiting_agent_starts_while_its_lead_keeps_its_mode") {
        return;
    }
    let waiting = Waiting::start();
    let run = waiting.run();
    assert_eq!(run.state, State::Succeeded, "{run:?}");
    assert_eq!(prompts(&waiting.root), waiting.sent + 1);
}

#[test]
fn a_waiting_agent_is_held_to_the_mode_its_lead_has_when_it_starts() {
    if !alone("a_waiting_agent_is_held_to_the_mode_its_lead_has_when_it_starts") {
        return;
    }
    let waiting = Waiting::start();
    waiting.lower();
    waiting.assert_refused(&waiting.run());

    // So is its next prompt, as it still has to start.
    let error = prompt(
        &waiting.host,
        &waiting.authority,
        Submit {
            name: None,
            destination: Destination::Existing(waiting.child.agent.id),
            prompt: "Again".into(),
            idempotency_key: "again".into(),
        },
        false,
    )
    .map(drop)
    .map_err(String::from)
    .unwrap_err();
    assert!(error.contains(REFUSED), "{error}");
    assert_eq!(prompts(&waiting.root), waiting.sent);
}

#[test]
fn a_waiting_agent_is_held_to_the_last_mode_of_a_closed_lead() {
    if !alone("a_waiting_agent_is_held_to_the_last_mode_of_a_closed_lead") {
        return;
    }
    let waiting = Waiting::start();
    registry(&waiting.host)
        .unwrap()
        .lock()
        .unwrap()
        .choose_agent_mode(waiting.lead, Some("default"))
        .unwrap();
    let lead = close(&waiting.host, &Authority::default(), waiting.lead).unwrap();
    let session = lead.session.unwrap().id();
    eventually(
        || !waiting.host.lock().unwrap().is_live(&session),
        "the lead never ended",
    );
    waiting.assert_refused(&waiting.run());
}

/// Where the mode kept for a lead and the one its chat shows differ, the
/// stricter one counts.
#[test]
fn a_stopped_lead_counts_by_the_stricter_of_its_two_modes() {
    if !alone("a_stopped_lead_counts_by_the_stricter_of_its_two_modes") {
        return;
    }
    let waiting = Waiting::start();
    waiting.lower();
    crate::host::finish_chat_shutdown(&waiting.host).unwrap();
    let registry = registry(&waiting.host).unwrap();
    let Origin::Child { parent } = waiting.child.agent.origin else {
        unreachable!()
    };
    let admits = |kept: &str, mode: &str| {
        registry
            .lock()
            .unwrap()
            .choose_agent_mode(waiting.lead, Some(kept))
            .unwrap();
        ended_ceiling(&waiting.host, &registry, parent)
            .unwrap()
            .unwrap()
            .child(Provider::Claude, Some(mode))
            .is_ok()
    };
    assert!(admits(LOOSE, "default"));
    assert!(!admits(LOOSE, "acceptEdits"));
    assert!(admits("plan", "plan"));
    assert!(!admits("plan", "default"));
}

/// A lead can end before its process took the narrower mode chosen for it. Its
/// next one is given that, so it counts already. A wider one allows nothing
/// more, and one the process had says nothing once that has another.
#[test]
fn a_stopped_lead_counts_by_the_narrower_mode_it_is_still_owed() {
    use crate::workspace_model::{
        ModelEdit,
        views::{Pane, Scope},
    };

    if !alone("a_stopped_lead_counts_by_the_narrower_mode_it_is_still_owed") {
        return;
    }
    let waiting = Waiting::start();
    let host = &waiting.host;
    let registry = registry(host).unwrap();
    let (lead, _) = status(host, &Authority::default(), waiting.lead).unwrap();
    let Some(HostedSession::Chat(session)) = lead.session else {
        unreachable!()
    };
    let Origin::Child { parent } = waiting.child.agent.origin else {
        unreachable!()
    };
    let admits = |mode: &str| {
        ended_ceiling(host, &registry, parent)
            .unwrap()
            .unwrap()
            .child(Provider::Claude, Some(mode))
            .is_ok()
    };
    crate::host::finish_chat_shutdown(host).unwrap();
    // The agent keeps what it was launched with, and the chat what its provider
    // has named since.
    let named = host.lock().unwrap().chats[&session.id].current_session();
    let conversation = named.launch.session_id.clone().unwrap();
    assert_eq!(session.launch.session_id, None);
    let modes = host.services().owed_modes();
    let owe = |mode| owed_modes::owe(host, &conversation, mode).unwrap();

    owe(None);
    assert!(admits(LOOSE), "it had full access");
    owe(Some("plan"));
    assert!(admits("plan"));
    assert!(!admits("default"));
    // Its process had that, and then the wider one it still shows.
    let instance = host.lock().unwrap().chats[&session.id].execution_instance();
    let held = modes.hold(&conversation, Duration::ZERO).unwrap();
    held.has("plan", instance, true, None);
    drop(held);
    assert!(admits(LOOSE));

    registry
        .lock()
        .unwrap()
        .choose_agent_mode(waiting.lead, Some("default"))
        .unwrap();
    owe(Some(LOOSE));
    assert!(admits("default"));
    assert!(!admits("acceptEdits"));

    // Once the daemon has restarted, no chat shows any mode, and only the pane
    // says which conversation it is.
    host.lock().unwrap().chats.remove(&session.id);
    let project = waiting.root.join("project");
    let shows = ModelEdit::SeedView {
        scope: Scope::Worktree {
            repository: project.clone(),
            path: project,
        },
        closed: Vec::new(),
        panes: vec![Pane {
            id: crate::model::CardId::new(),
            title: "Lead".into(),
            user_title: None,
            agent_title: None,
            pending_terminal_start: false,
            width_fraction: 1.0,
            kind: crate::model::CardKind::Chat(named),
            scope: None,
        }],
    };
    registry.lock().unwrap().apply(&shows).unwrap();
    owe(Some("plan"));
    assert!(admits("plan"));
    assert!(!admits("default"));
    owe(Some(LOOSE));
    assert!(!admits("acceptEdits"));
}

/// A terminal that has ended, or shows no mode, has that of the agent that
/// started it, while that one runs and after it has ended.
#[test]
fn a_terminal_without_a_mode_has_the_one_of_the_agent_that_started_it() {
    if !alone("a_terminal_without_a_mode_has_the_one_of_the_agent_that_started_it") {
        return;
    }
    let waiting = Waiting::start();
    let registry = registry(&waiting.host).unwrap();
    let Origin::Child { parent } = waiting.child.agent.origin else {
        unreachable!()
    };
    let shell = Lineage(TerminalId::new());
    let inner = Lineage(TerminalId::new());
    {
        let mut registry = registry.lock().unwrap();
        registry.own_terminal(shell, parent).unwrap();
        registry.own_terminal(inner, shell).unwrap();
    }
    let admits = |mode: &str| {
        lead_ceiling(&waiting.host, &registry, inner)
            .unwrap()
            .unwrap()
            .child(Provider::Claude, Some(mode))
            .is_ok()
    };
    assert!(admits(LOOSE));
    waiting.lower();
    assert!(admits("default"));
    assert!(!admits(LOOSE));
    registry
        .lock()
        .unwrap()
        .choose_agent_mode(waiting.lead, Some("default"))
        .unwrap();
    crate::host::finish_chat_shutdown(&waiting.host).unwrap();
    assert!(admits("default"));
    assert!(!admits(LOOSE));
    // Nothing is known of one that nobody recorded.
    let nowhere = Lineage(TerminalId::new());
    assert_eq!(
        lead_ceiling(&waiting.host, &registry, nowhere).unwrap(),
        None
    );
}

/// An Oh My Pi chat that runs without a mode couldn't read its settings. They
/// may have been tightened since a looser mode was kept for it, so it asks.
#[test]
fn a_running_oh_my_pi_lead_without_a_mode_asks_whatever_was_kept() {
    if !alone("a_running_oh_my_pi_lead_without_a_mode_asks_whatever_was_kept") {
        return;
    }
    let (host, mut request, path) = fixture();
    let program = path.parent().unwrap().join("bin/omp");
    std::fs::write(
        &program,
        r#"#!/bin/sh
set -eu
[ "$1" != config ] || exit 1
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
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    let Destination::New(spec) = &mut request.destination else {
        unreachable!()
    };
    spec.provider = Provider::Omp;
    let lead = submit(&host, &Authority::default(), request).unwrap();
    let session = || {
        let (lead, _) = status(&host, &Authority::default(), lead.agent.id).unwrap();
        lead.session.map(|session| session.id())
    };
    eventually(|| session().is_some(), "the lead never started");
    let session = session().unwrap();
    let handle = || host.chat_presentation().handle(session);
    eventually(
        || handle().is_some_and(|handle| handle.is_ready()),
        "the lead never opened",
    );
    assert_eq!(handle().unwrap().permission_mode(), None);
    let registry = registry(&host).unwrap();
    let lineage = {
        let mut registry = registry.lock().unwrap();
        registry
            .choose_agent_mode(lead.agent.id, Some("yolo"))
            .unwrap();
        registry.session_lineage(session).unwrap().unwrap()
    };
    let ceiling = lead_ceiling(&host, &registry, lineage).unwrap().unwrap();
    assert!(ceiling.child(Provider::Claude, Some(LOOSE)).is_err());
    assert!(ceiling.child(Provider::Claude, Some("default")).is_ok());
    close(&host, &Authority::default(), lead.agent.id).unwrap();
}

/// One accepted from a session nothing is known of any more, such as a chat
/// closed since, starts in the mode it was accepted in.
#[test]
fn an_agent_whose_lead_is_unknown_starts_in_the_mode_it_was_accepted_in() {
    if !alone("an_agent_whose_lead_is_unknown_starts_in_the_mode_it_was_accepted_in") {
        return;
    }
    let (host, request, _path) = fixture();
    let accept = |key: &str, mode: Option<&str>, within_lead| {
        let mut request = request.clone();
        let Destination::New(spec) = &mut request.destination else {
            unreachable!()
        };
        spec.permission_mode = mode.map(str::to_owned);
        request.idempotency_key = key.into();
        registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .submit_agent_with_spec(
                &Origin::Child {
                    parent: Lineage(TerminalId::new()),
                },
                &request,
                Selection {
                    led: Led {
                        sandbox: Some(Sandbox::Unset),
                        within_lead,
                    },
                    ..Default::default()
                },
                None,
                now(),
            )
            .unwrap()
    };
    // An earlier version didn't keep which of the two asked, but gave the
    // agents that another one started a mode.
    for (key, mode, within_lead) in [
        ("led", Some(LOOSE), Some(true)),
        ("earlier", Some(LOOSE), None),
        ("plan", Some("plan"), Some(true)),
        ("default", Some("default"), Some(true)),
        ("person", Some(LOOSE), Some(false)),
        ("earlier-person", None, None),
    ] {
        let accepted = accept(key, mode, within_lead);
        start(&host, &accepted).unwrap();
        let run = settled(&host, accepted.run.id);
        assert_eq!(run.state, State::Succeeded, "{key}: {run:?}");
    }
}
