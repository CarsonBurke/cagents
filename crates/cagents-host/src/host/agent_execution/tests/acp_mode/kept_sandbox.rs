//! An agent keeps its sandbox setting whenever it starts.

use super::*;
use crate::{agent_execution::permission::Ceiling, host::work::Handle as WorkBoard};

const NOTICE: &str = "cagents-assumed-sandbox";
const CONVERSATION: &str = "5f0c2c1e-6a0b-4d0e-9a51-2f6c1d1f7a11";

fn alone(test: &str) -> bool {
    isolated(&format!(
        "host::agent_execution::tests::acp_mode::kept_sandbox::{test}"
    ))
    .is_none()
}

/// An Antigravity agent that a person started and that has done its first
/// prompt, in a sandbox that its account's settings turn on.
struct Lead {
    host: SharedHost,
    request: Submit,
    root: std::path::PathBuf,
    state: std::path::PathBuf,
    agent: AgentId,
    authority: Authority,
}

impl Lead {
    fn start() -> Self {
        Self::start_in(fixture())
    }

    fn start_in((host, request, path): (SharedHost, Submit, std::path::PathBuf)) -> Self {
        let root = path.parent().unwrap().to_owned();
        install_fixture_scripts(&root);
        let state = install_fixture_provider(&root, "agy", "agy");
        // The provider adds its arguments here each time it starts.
        std::fs::write(state.join("launches"), "").unwrap();
        let settings = crate::agent::antigravity::settings_path(None, &root.join("home"));
        std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
        std::fs::write(settings, r#"{"enableTerminalSandbox":true}"#).unwrap();
        let board = WorkBoard::kept_at(&root.join("work.sqlite3"));
        host.services().set_work(Some(board));
        let lead = submit(
            &host,
            &Authority::default(),
            new_agent(&request, Provider::Antigravity, Some("auto"), "lead"),
        )
        .unwrap();
        assert_eq!(settled(&host, lead.run.id).state, State::Succeeded);
        let authority = agent_authority(&host, lead.agent.id);
        let lead = Self {
            host,
            request,
            root,
            state,
            agent: lead.agent.id,
            authority,
        };
        assert_eq!(lead.launches(), (1, 0), "a person's agent has no switch");
        lead
    }

    /// How often Antigravity started, and how often of those in its sandbox by
    /// cagents' own switch.
    fn launches(&self) -> (usize, usize) {
        let launches = std::fs::read_to_string(self.state.join("launches")).unwrap();
        let launches = launches
            .lines()
            .map(|line| serde_json::from_str::<Vec<String>>(line).unwrap())
            .collect::<Vec<_>>();
        let sandboxed = launches
            .iter()
            .filter(|arguments| crate::agent::antigravity::names_sandbox(arguments));
        (launches.len(), sandboxed.count())
    }

    fn child(&self, key: &str) -> Accepted {
        let request = new_agent(&self.request, Provider::Antigravity, Some("auto"), key);
        submit(&self.host, &self.authority, request).unwrap()
    }

    /// Another prompt from the lead for `agent`, once it has run.
    fn follow_up(&self, agent: AgentId, key: &str) {
        let (sent, _) = prompt(&self.host, &self.authority, go_on(agent, key), false).unwrap();
        self.succeeded(sent.run.id);
    }

    /// The same from what started `agent`, where that has no session here
    /// whose authority a prompt could carry.
    fn follow_up_from(&self, origin: &Origin, agent: AgentId, key: &str) {
        let sent = registry(&self.host)
            .unwrap()
            .lock()
            .unwrap()
            .submit_agent(origin, &go_on(agent, key), now())
            .unwrap();
        start(&self.host, &sent).unwrap();
        self.succeeded(sent.run.id);
    }

    fn succeeded(&self, run: RunId) {
        let run = settled(&self.host, run);
        assert_eq!(run.state, State::Succeeded, "{run:?}");
    }

    /// The chat that `agent` is in, whoever started it. `status` tells only
    /// that one.
    fn session(&self, agent: AgentId) -> chat::Session {
        let registry = registry(&self.host).unwrap();
        let agent = registry.lock().unwrap().agent(agent).unwrap();
        let Some(HostedSession::Chat(session)) = agent.session else {
            panic!("the agent has no chat");
        };
        session
    }

    fn chat(&self, agent: AgentId) -> chat::runtime::Handle {
        live_chat(&self.host, &self.session(agent)).unwrap()
    }

    /// How often the chat of `agent` says why it is in the sandbox.
    fn notices(&self, agent: AgentId) -> usize {
        self.chat(agent)
            .snapshot(None)
            .unwrap()
            .items
            .iter()
            .filter(|item| item.id == NOTICE)
            .count()
    }

    /// Where the agents that the lead starts say they are from.
    fn origin(&self) -> Origin {
        Origin::Child {
            parent: Lineage(self.session(self.agent).id),
        }
    }

    fn accept(&self, origin: &Origin, mode: Option<&str>, key: &str) -> Accepted {
        let request = new_agent(&self.request, Provider::Antigravity, mode, key);
        registry(&self.host)
            .unwrap()
            .lock()
            .unwrap()
            .submit_agent(origin, &request, now())
            .unwrap()
    }

    /// Leaves the agents as an earlier version did, which kept no sandbox
    /// setting for any.
    fn keep_none(&self) {
        rusqlite::Connection::open(self.root.join("registry.sqlite3"))
            .unwrap()
            .execute("UPDATE agent_policies SET sandbox = NULL", [])
            .unwrap();
    }

    fn kept(&self, agent: AgentId) -> Option<Sandbox> {
        let registry = registry(&self.host).unwrap();
        registry.lock().unwrap().agent_sandbox(agent).unwrap()
    }

    /// An agent from `origin` as an earlier version accepted it, started by
    /// this one.
    fn earlier_agent(&self, origin: &Origin, mode: Option<&str>, key: &str) -> AgentId {
        let accepted = self.accept(origin, mode, key);
        self.keep_none();
        let (agent, run) = (accepted.agent.id, accepted.run.id);
        dispatch_accepted(&self.host, accepted).unwrap();
        self.succeeded(run);
        agent
    }

    /// An agent from `origin` as an earlier version started it, without the
    /// sandbox switch, whose process has ended since.
    fn earlier_conversation(&self, origin: &Origin, mode: Option<&str>, key: &str) -> AgentId {
        let accepted = self.accept(origin, mode, key);
        let (agent, run) = (accepted.agent.id, accepted.run.id);
        registry(&self.host)
            .unwrap()
            .lock()
            .unwrap()
            .keep_agent_sandbox(agent, Sandbox::Unset)
            .unwrap();
        dispatch_accepted(&self.host, accepted).unwrap();
        self.succeeded(run);
        self.keep_none();
        let handle = self.chat(agent);
        retire_idle_provider(&handle);
        assert!(handle.provider_parked());
        agent
    }

    /// The terminal that takes over the chat of `agent`.
    fn terminal(&self, agent: AgentId) -> crate::model::TerminalSession {
        let chat = self.session(agent);
        let launch = crate::model::LaunchRecipe {
            program: "agy".into(),
            arguments: vec!["--conversation".into(), CONVERSATION.into()],
            ..chat.launch.recipe
        };
        crate::model::TerminalSession {
            id: chat.id,
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            launch: launch.clone(),
            transcript_path: None,
            resume_hint: None,
            continuity: crate::model::TerminalContinuity::RelaunchAvailable {
                recipe: launch,
                last_exit: None,
            },
        }
    }

    /// What that terminal runs in place of its own recipe.
    fn in_a_terminal(&self, agent: AgentId) -> Option<Vec<String>> {
        sandbox::terminal_recipe(&self.host, &self.terminal(agent), None)
            .unwrap()
            .map(|recipe| recipe.arguments)
    }

    fn end(self) {
        crate::host::finish_chat_shutdown(&self.host).unwrap();
    }
}

fn go_on(agent: AgentId, key: &str) -> Submit {
    Submit {
        name: None,
        destination: Destination::Existing(agent),
        prompt: "Go on".into(),
        idempotency_key: key.into(),
    }
}

fn new_agent(request: &Submit, provider: Provider, mode: Option<&str>, key: &str) -> Submit {
    let mut request = request.clone();
    let Destination::New(spec) = &mut request.destination else {
        unreachable!()
    };
    spec.provider = provider;
    spec.permission_mode = mode.map(str::to_owned);
    request.idempotency_key = key.into();
    request
}

#[test]
fn an_agent_whose_first_launch_failed_keeps_its_sandbox_setting() {
    if !alone("an_agent_whose_first_launch_failed_keeps_its_sandbox_setting") {
        return;
    }
    let lead = Lead::start();
    let installed = lead.root.join("bin/agy");
    let away = lead.root.join("bin/agy-away");
    std::fs::rename(&installed, &away).unwrap();
    let child = lead.child("child");
    let failed = settled(&lead.host, child.run.id);
    assert_eq!(failed.state, State::Failed, "{failed:?}");
    let (agent, _) = status(&lead.host, &lead.authority, child.agent.id).unwrap();
    assert!(agent.session.is_none());
    std::fs::rename(&away, &installed).unwrap();

    lead.follow_up(child.agent.id, "again");
    assert_eq!(lead.launches(), (2, 1));
    lead.end();
}

#[test]
fn an_agent_that_waited_for_a_slot_keeps_its_sandbox_setting() {
    if !alone("an_agent_that_waited_for_a_slot_keeps_its_sandbox_setting") {
        return;
    }
    let lead = Lead::start();
    take_the_only_slot(&lead.host, &lead.request);
    let child = lead.child("child");
    assert!(waits_for_slot(&lead.host, child.run.id));
    registry(&lead.host)
        .unwrap()
        .lock()
        .unwrap()
        .use_concurrency(crate::agent_execution::concurrency::Setting::fixed(2));
    let others = |accepted: &Accepted| accepted.agent.id != child.agent.id;
    assert!(!start_queued(&lead.host, others).unwrap());
    lead.succeeded(child.run.id);
    assert_eq!(lead.launches(), (2, 1));
    lead.end();
}

#[test]
fn an_agent_from_a_saved_command_keeps_its_sandbox_setting() {
    if !alone("an_agent_from_a_saved_command_keeps_its_sandbox_setting") {
        return;
    }
    use crate::commands::{
        Accepts, Accounts, Definition, Request, Response, RunOutcome, RunRequest, Session, Variant,
    };
    use uuid::Uuid;

    let lead = Lead::start();
    let request = |authority: &Authority, operation| {
        let ServerResponse::Command(response) = crate::host::client::process_request(
            &lead.host,
            1,
            ClientRequest::Command {
                authority: authority.clone(),
                operation,
            },
        )
        .unwrap()
        .0
        else {
            panic!("expected a saved command reply");
        };
        response
    };
    let command = Uuid::new_v4();
    let created = request(
        &Authority::default(),
        Request::Create {
            request: command,
            definition: Definition {
                name: "Check the project".into(),
                description: String::new(),
                accepts: Accepts::Nothing,
                prompt: "Check the project".into(),
                input_label: None,
                variants: vec![Variant {
                    provider: Provider::Antigravity,
                    model: Some("gemini-3.8-flash".into()),
                    reasoning_effort: None,
                    permission_mode: Some("auto".into()),
                }],
                accounts: Accounts::Auto,
                session: Session::Background,
            },
        },
    );
    assert!(matches!(created, Response::Command(_)), "{created:?}");
    let Destination::New(spec) = &lead.request.destination else {
        unreachable!()
    };
    let ran = request(
        &lead.authority,
        Request::Run(RunRequest {
            command,
            revision: 1,
            subject: None,
            input: None,
            project: Some(spec.target.repository.clone()),
            agent: None,
            idempotency_key: Uuid::new_v4(),
            account: None,
        }),
    );
    let Response::Run(outcome) = ran else {
        panic!("the command did not run: {ran:?}");
    };
    let RunOutcome::Started(started) = *outcome else {
        panic!("the command did not start an agent: {outcome:?}");
    };
    lead.succeeded(started.id);
    assert_eq!(lead.launches(), (2, 1));
    lead.end();
}

#[test]
fn a_reopened_agent_keeps_its_sandbox_setting() {
    if !alone("a_reopened_agent_keeps_its_sandbox_setting") {
        return;
    }
    let lead = Lead::start();
    let child = lead.child("child");
    lead.succeeded(child.run.id);
    assert_eq!(lead.launches(), (2, 1));
    let handle = lead.chat(child.agent.id);
    retire_idle_provider(&handle);
    assert!(handle.provider_parked());

    lead.follow_up(child.agent.id, "after-idle");
    assert_eq!(lead.launches(), (3, 2));
    assert_eq!(lead.notices(child.agent.id), 0);
    lead.end();
}

/// The setting goes on through an agent of a provider without that switch.
#[test]
fn an_agent_keeps_the_sandbox_setting_through_one_of_another_provider() {
    if !alone("an_agent_keeps_the_sandbox_setting_through_one_of_another_provider") {
        return;
    }
    let lead = Lead::start();
    let between = submit(
        &lead.host,
        &lead.authority,
        new_agent(&lead.request, Provider::Claude, Some("default"), "between"),
    )
    .unwrap();
    lead.succeeded(between.run.id);
    let last = submit(
        &lead.host,
        &agent_authority(&lead.host, between.agent.id),
        new_agent(&lead.request, Provider::Antigravity, None, "last"),
    )
    .unwrap();
    lead.succeeded(last.run.id);
    assert_eq!(lead.launches(), (2, 1));
    assert_eq!(lead.notices(last.agent.id), 0);
    lead.end();
}

#[test]
fn an_agent_of_an_earlier_version_takes_the_sandbox_setting_of_its_recorded_lead() {
    if !alone("an_agent_of_an_earlier_version_takes_the_sandbox_setting_of_its_recorded_lead") {
        return;
    }
    let lead = Lead::start();
    let child = lead.earlier_agent(&lead.origin(), Some("auto"), "child");
    assert_eq!(lead.launches(), (2, 1));
    assert_eq!(lead.notices(child), 0);
    lead.end();
}

#[test]
fn an_agent_of_an_earlier_version_without_a_recorded_lead_says_why_it_is_sandboxed() {
    if !alone("an_agent_of_an_earlier_version_without_a_recorded_lead_says_why_it_is_sandboxed") {
        return;
    }
    let lead = Lead::start();
    let parent = Lineage(TerminalId::new());
    let child = lead.earlier_agent(&Origin::Child { parent }, Some("auto"), "child");
    assert_eq!(lead.launches(), (2, 1));
    assert_eq!(lead.notices(child), 1);
    lead.end();
}

/// A helper keeps the chat, so it has to be given the notice.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn an_agent_with_a_helper_says_why_it_is_sandboxed() {
    if isolated_retained() {
        return;
    }
    let (host, request, path) = fixture();
    let _lease = lost_helper::leased(&host);
    let _notifications = lost_helper::notified(&host);
    let lead = Lead::start_in((host, request, path));
    let parent = Lineage(TerminalId::new());
    let child = lead.earlier_agent(&Origin::Child { parent }, Some("auto"), "child");
    assert!(lead.chat(child).is_remote());
    assert_eq!(lead.launches(), (2, 1));
    assert_eq!(lead.notices(child), 1);
    lead.end();
}

#[test]
fn an_agent_of_an_earlier_version_that_a_person_started_uses_their_settings() {
    if !alone("an_agent_of_an_earlier_version_that_a_person_started_uses_their_settings") {
        return;
    }
    let lead = Lead::start();
    let agent = lead.earlier_agent(&Origin::User, Some("auto"), "person");
    assert_eq!(lead.launches(), (2, 0));
    assert_eq!(lead.notices(agent), 0);
    lead.end();
}

/// An earlier version gave the agents that another one started a permission
/// mode, so one without was a person's, whichever session they asked from.
#[test]
fn an_agent_a_person_started_from_their_shell_earlier_uses_their_settings() {
    if !alone("an_agent_a_person_started_from_their_shell_earlier_uses_their_settings") {
        return;
    }
    let lead = Lead::start();
    let from_shell = Origin::Child {
        parent: Lineage(TerminalId::new()),
    };
    let command = format!(
        "{}{}",
        crate::host::model::command_runs::COMMAND_RUN_KEY,
        uuid::Uuid::new_v4()
    );
    for (key, launches) in [("person", 2), (command.as_str(), 3)] {
        let waited = lead.earlier_agent(&from_shell, None, key);
        assert_eq!(lead.launches(), (launches, 0));
        assert_eq!(lead.kept(waited), Some(Sandbox::Unset));
        assert_eq!(lead.notices(waited), 0);
    }

    let opened = lead.earlier_conversation(&from_shell, None, "opened");
    assert_eq!(lead.launches(), (4, 0));
    assert_eq!(lead.in_a_terminal(opened), None);
    lead.keep_none();
    lead.follow_up_from(&from_shell, opened, "opened-again");
    assert_eq!(lead.launches(), (5, 0));
    assert_eq!(lead.kept(opened), Some(Sandbox::Unset));
    assert_eq!(lead.notices(opened), 0);
    lead.end();
}

/// A copy is launched as its chat was, which for one that an earlier version
/// started doesn't name the sandbox that its next process gets here.
#[test]
fn a_chat_is_not_copied_out_of_its_sandbox() {
    if !alone("a_chat_is_not_copied_out_of_its_sandbox") {
        return;
    }
    let lead = Lead::start();
    let copies = |agent| sandbox::stays_with_copy(&lead.host, lead.session(agent).id);
    assert!(copies(lead.agent).is_ok(), "a person's agent has no switch");
    // One of this version names it in its own launch, and so does its copy.
    let child = lead.child("child");
    lead.succeeded(child.run.id);
    assert!(copies(child.agent.id).is_ok());
    let earlier = lead.earlier_conversation(&lead.origin(), Some("auto"), "earlier");
    let refused = copies(earlier).unwrap_err();
    assert!(refused.message.contains("sandbox"), "{refused:?}");
    assert!(!refused.retryable);
    lead.end();
}

/// The setting is read wherever its process starts, not only the first time.
#[test]
fn an_earlier_conversation_takes_the_sandbox_setting_when_it_is_reopened() {
    if !alone("an_earlier_conversation_takes_the_sandbox_setting_when_it_is_reopened") {
        return;
    }
    let lead = Lead::start();
    let child = lead.earlier_conversation(&lead.origin(), Some("auto"), "child");
    assert_eq!(lead.launches(), (2, 0));
    lead.follow_up(child, "child-again");
    assert_eq!(lead.launches(), (3, 1));
    assert_eq!(lead.kept(child), Some(Sandbox::On));
    assert_eq!(lead.notices(child), 0);

    // Its chat says why where that can't be told.
    let parent = Lineage(TerminalId::new());
    let elsewhere = Origin::Child { parent };
    let stray = lead.earlier_conversation(&elsewhere, Some("auto"), "stray");
    assert_eq!(lead.launches(), (4, 1));
    lead.follow_up_from(&elsewhere, stray, "stray-again");
    assert_eq!(lead.launches(), (5, 2));
    assert_eq!(lead.kept(stray), Some(Sandbox::Assumed));
    assert_eq!(lead.notices(stray), 1);
    lead.end();
}

#[test]
fn an_agent_keeps_its_sandbox_setting_in_a_terminal() {
    if !alone("an_agent_keeps_its_sandbox_setting_in_a_terminal") {
        return;
    }
    let lead = Lead::start();
    let child = lead.earlier_conversation(&lead.origin(), Some("auto"), "child");
    // The options that name the conversation stay last.
    assert_eq!(
        lead.in_a_terminal(child),
        Some(vec![
            "--sandbox".into(),
            "--conversation".into(),
            CONVERSATION.into()
        ])
    );
    assert_eq!(lead.in_a_terminal(lead.agent), None);
    lead.end();
}

/// Reopened from the provider's history, a conversation has a session that no
/// agent is in, and the agent it was started for may have closed.
#[test]
fn a_closed_agents_conversation_keeps_its_sandbox_setting_when_it_is_reopened() {
    if !alone("a_closed_agents_conversation_keeps_its_sandbox_setting_when_it_is_reopened") {
        return;
    }
    let lead = Lead::start();
    let child = lead.child("child");
    lead.succeeded(child.run.id);
    assert_eq!(lead.kept(child.agent.id), Some(Sandbox::On));
    let closed = close(&lead.host, &lead.authority, child.agent.id).unwrap();
    assert!(closed.closed);
    let Some(HostedSession::Chat(chat)) = closed.session else {
        panic!("the agent had no chat");
    };
    let conversation = chat.launch.session_id.unwrap();

    let reopened = |conversation: &str| {
        let mut terminal = lead.terminal(lead.agent);
        terminal.id = TerminalId::new();
        terminal.launch.arguments = vec!["--conversation".into(), conversation.into()];
        sandbox::terminal_recipe(&lead.host, &terminal, None)
            .unwrap()
            .map(|recipe| recipe.arguments)
    };
    assert_eq!(
        reopened(&conversation),
        Some(vec![
            "--sandbox".into(),
            "--conversation".into(),
            conversation.clone()
        ])
    );
    // One that no agent was started in is the person's own.
    assert_eq!(reopened(CONVERSATION), None);
    lead.end();
}

#[test]
fn an_antigravity_process_waits_for_the_registry_that_keeps_its_setting() {
    if !alone("an_antigravity_process_waits_for_the_registry_that_keeps_its_setting") {
        return;
    }
    let lead = Lead::start();
    let terminal = lead.terminal(lead.agent);
    let mut other = terminal.clone();
    other.launch.program = "claude".into();
    let registry = registry(&lead.host).unwrap();
    lead.host.services().set_execution_registry(None);
    let error = sandbox::terminal_recipe(&lead.host, &terminal, None).unwrap_err();
    assert!(error.retryable, "{error:?}");
    let mut recipe = terminal.launch.clone();
    assert!(sandbox::keep(&lead.host, [terminal.id], None, &mut recipe).is_err());
    assert_eq!(recipe, terminal.launch);
    assert_eq!(
        sandbox::terminal_recipe(&lead.host, &other, None).unwrap(),
        None
    );
    lead.host.services().set_execution_registry(Some(registry));
    assert_eq!(lead.in_a_terminal(lead.agent), None);
    lead.end();
}

/// Nothing is kept for an agent while the agents that a person gave their task
/// can't be read, unless it makes no difference.
#[test]
fn a_sandbox_setting_that_cannot_be_told_yet_is_not_kept() {
    if !alone("a_sandbox_setting_that_cannot_be_told_yet_is_not_kept") {
        return;
    }
    let lead = Lead::start();
    lead.host.services().set_work(None);
    let parent = Lineage(TerminalId::new());
    let child = lead.earlier_agent(&Origin::Child { parent }, Some("auto"), "child");
    assert_eq!(lead.launches(), (2, 1));
    assert_eq!(lead.kept(child), None);
    assert_eq!(lead.notices(child), 1);
    let person = lead.earlier_agent(&Origin::User, Some("auto"), "person");
    assert_eq!(lead.launches(), (3, 1));
    assert_eq!(lead.kept(person), Some(Sandbox::Unset));
    lead.end();
}

/// What a new agent is given agrees with what is worked out for one that has
/// no setting: both follow what led to it.
#[test]
fn a_new_agent_takes_the_sandbox_setting_of_what_led_to_it() {
    if !alone("a_new_agent_takes_the_sandbox_setting_of_what_led_to_it") {
        return;
    }
    let lead = Lead::start();
    let Origin::Child { parent } = lead.origin() else {
        unreachable!()
    };
    let shell = Lineage(TerminalId::new());
    registry(&lead.host)
        .unwrap()
        .lock()
        .unwrap()
        .own_terminal(shell, parent)
        .unwrap();
    let asked = |origin: &Origin, ceiling: Option<Ceiling>| {
        let person = Authority::default();
        sandbox::asked(&lead.host, &person, origin, ceiling.as_ref())
            .unwrap()
            .sandbox
    };
    let other = Ceiling::confirmed(Provider::Claude, Some("default"));
    let in_shell = Origin::Child { parent: shell };
    let nowhere = Origin::Child {
        parent: Lineage(TerminalId::new()),
    };
    assert_eq!(lead.kept(lead.agent), Some(Sandbox::Unset));
    // Another provider in a terminal the lead opened, then the same once the
    // lead has closed and its settings can't be told from what runs.
    assert_eq!(asked(&in_shell, Some(other.clone())), Some(Sandbox::On));
    assert_eq!(
        asked(&in_shell, Some(Ceiling::unknown())),
        Some(Sandbox::On)
    );
    // A person's own shell, and what an unknown one started.
    assert_eq!(asked(&nowhere, None), Some(Sandbox::Unset));
    assert_eq!(asked(&nowhere, Some(other)), Some(Sandbox::Unset));
    assert_eq!(
        asked(&nowhere, Some(Ceiling::unknown())),
        Some(Sandbox::Assumed)
    );

    // Settings that can't be read give the same answer both ways.
    let settings = crate::agent::antigravity::settings_path(None, &lead.root.join("home"));
    std::fs::write(settings, "{").unwrap();
    assert_eq!(
        asked(&lead.origin(), Some(Ceiling::unknown())),
        Some(Sandbox::Assumed)
    );
    let child = lead.accept(&lead.origin(), Some("auto"), "child").agent;
    lead.keep_none();
    let mut recipe = crate::model::LaunchRecipe {
        program: "agy".into(),
        arguments: Vec::new(),
        working_directory: lead.root.join("project"),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    let agents = registry(&lead.host).unwrap();
    assert!(sandbox::keep_for(&lead.host, &agents, &child, &mut recipe).unwrap());
    assert_eq!(recipe.arguments, ["--sandbox"]);
    assert_eq!(lead.kept(child.id), Some(Sandbox::Assumed));
    lead.end();
}
