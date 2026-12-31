//! Whether and what an agent is told, on a real repository's board with the
//! sessions, the mailbox and GitHub's answers a daemon would have.

use super::{
    super::{
        forge,
        holders::tests::{Daemon, FIRST, SECOND, append, at, printed, ran, sent},
    },
    *,
};
use crate::{
    agent::Provider,
    agent_execution::{
        Destination, Placement, ResultSummary, Spec, State, Submit, Surface, Target, Update,
        permission::Ceiling,
    },
    chat::runtime::Handle as Chat,
    commands,
    github::GitHubRepoKey,
    host::unfinished,
    model::{CardId, CardKind, TerminalId},
    prompt_data::split,
    repository::{CancellationToken, CommandSpec, ProcessExecutor, ProcessFailure, ProcessOutput},
    work::{ItemKey, Read},
    workspace_model::{ModelEdit, views::Pane},
};
use serde_json::{Value, json};
use std::sync::Arc;

const START: u64 = 60;

/// What GitHub says of every pull request, and how often it was asked.
#[derive(Clone)]
struct Facts {
    pull_request: Value,
    reviews: Vec<Value>,
    /// The checks of the base branch's last commit.
    base: Vec<Value>,
    asked: usize,
}

struct Forge(Mutex<Facts>);

impl ProcessExecutor for Forge {
    fn execute(
        &self,
        command: &CommandSpec,
        _: &CancellationToken,
    ) -> Result<ProcessOutput, ProcessFailure> {
        let mut facts = self.0.lock().unwrap();
        facts.asked += 1;
        let arguments: Vec<_> = command
            .arguments
            .iter()
            .map(|argument| argument.to_string_lossy())
            .collect();
        let value = |name: &str| {
            arguments
                .iter()
                .find_map(|argument| argument.strip_prefix(name)?.strip_prefix('='))
        };
        let query = value("query").unwrap();
        let repository = if query.contains("CagentsBaseChecks") {
            json!({
                "ref": {"target": {"history": {"nodes": [checked(&facts.base)]}}},
                "pullRequest": {"commits": {"nodes": []}},
            })
        } else if query.contains("latestOpinionatedReviews") {
            json!({"pullRequest": {
                "latestOpinionatedReviews": {
                    "nodes": facts.reviews,
                    "pageInfo": {"hasNextPage": false, "endCursor": null},
                },
                "recorded": {
                    "nodes": [],
                    "pageInfo": {"hasPreviousPage": false, "startCursor": null},
                },
                "history": {"nodes": []},
            }})
        } else {
            let number: u64 = value("p0").unwrap().parse().unwrap();
            let mut node = opened(number, "fix/login", &facts.pull_request);
            node["__typename"] = "PullRequest".into();
            let checks = node["statusCheckRollup"].take();
            let checks = checks.as_array().cloned().unwrap_or_default();
            node["commits"] = json!({"nodes": [{"commit": checked(&checks)}]});
            json!({"p0": node})
        };
        Ok(ProcessOutput {
            success: true,
            exit_code: Some(0),
            signal: None,
            stdout: json!({"data": {"repository": repository}})
                .to_string()
                .into_bytes(),
            stderr: Vec::new(),
        })
    }
}

/// A commit with `checks`, as GraphQL lists them.
fn checked(checks: &[Value]) -> Value {
    json!({"statusCheckRollup": {"contexts": {
        "totalCount": checks.len(),
        "pageInfo": {"hasNextPage": false, "endCursor": null},
        "nodes": checks,
    }}})
}

fn run(name: &str, conclusion: &str) -> Value {
    json!({
        "__typename": "CheckRun", "name": name, "status": "COMPLETED",
        "conclusion": conclusion, "detailsUrl": null,
        "startedAt": "2026-11-01T00:00:00Z", "completedAt": null,
    })
}

/// My open pull request from `branch`, with `more` said of it.
fn opened(number: u64, branch: &str, more: &Value) -> Value {
    let mut value = printed(
        number,
        "me",
        branch,
        json!({"state": "OPEN", "mergeable": "MERGEABLE", "statusCheckRollup": []}),
    );
    value
        .as_object_mut()
        .unwrap()
        .extend(more.as_object().unwrap().clone());
    value
}

/// A daemon whose board has pull request #7, the watcher and what GitHub says.
struct Fixture {
    daemon: Daemon,
    forge: Arc<Forge>,
    watcher: Watcher<Forge>,
    /// Writes the daemon's record of its chats.
    writer: Option<unfinished::Writer>,
}

impl Fixture {
    /// GitHub says `more` of #7.
    fn new(more: Value) -> Self {
        let forge = Arc::new(Forge(Mutex::new(Facts {
            pull_request: more,
            reviews: Vec::new(),
            base: Vec::new(),
            asked: 0,
        })));
        let watcher = watcher(&forge);
        let mut fixture = Self {
            daemon: Daemon::new(),
            forge,
            watcher,
            writer: None,
        };
        fixture.reads_chats();
        fixture.list(START);
        fixture
    }

    /// The daemon opens its record of its chats.
    fn reads_chats(&mut self) {
        // The last one is written before another reads it.
        drop(self.writer.take());
        let path = self.daemon.root.join("chats.sqlite3");
        let (chats, writer) = unfinished::Handle::at(&path).unwrap();
        self.daemon.host.services().set_unfinished(Some(chats));
        self.writer = Some(writer);
    }

    fn restart(&mut self) {
        self.reads_chats();
        self.daemon.restart();
        self.watcher = watcher(&self.forge);
    }

    /// The next daemon isn't hosting `session`, which had ended.
    fn restart_without(&mut self, session: TerminalId) {
        self.daemon.close(session);
        self.restart();
        // It has read what there is to read.
        self.daemon.turn(session);
    }

    /// What `cagents work` says the holder of #7 is doing.
    fn holder_state(&self) -> Standing {
        let held = self.daemon.work.held(&self.daemon.host, &Scope::All);
        let branch = ItemKey::Branch("fix/login".into());
        held.unwrap()
            .of(&self.daemon.repository(), &branch)
            .unwrap()
            .state
    }

    /// The board reads GitHub at `minute`.
    fn list(&self, minute: u64) {
        let more = self.forge.0.lock().unwrap().pull_request.clone();
        self.list_all(minute, vec![opened(7, "fix/login", &more)]);
    }

    fn list_all(&self, minute: u64, pull_requests: Vec<Value>) {
        let ours = GitHubRepoKey::new("github.com", None, "me", "repo").unwrap();
        let repository = self.daemon.repository();
        let mut shared = self.daemon.work.shared();
        let tracked = shared.projects.get_mut(&repository).unwrap();
        tracked.snapshot = Some(Arc::new(forge::Snapshot {
            repository: ours.clone(),
            remotes: vec![ours],
            pull_requests: pull_requests
                .into_iter()
                .map(|value| serde_json::from_value(value).unwrap())
                .collect(),
            others: BTreeMap::new(),
            read: Some(Read {
                at_unix_ms: at(minute),
                reader: 1,
                checks_at_unix_ms: at(minute),
            }),
            others_read: BTreeMap::new(),
            validator: None,
        }));
    }

    fn says(&self, more: Value) {
        self.forge.0.lock().unwrap().pull_request = more;
    }

    /// An agent that `origin` started and that finished its task and exited,
    /// in `conversation`.
    fn finished(&self, conversation: &str, origin: &Origin) -> (AgentId, TerminalId) {
        self.agent(conversation, origin, Chat::fixture_ended_remote())
    }

    fn agent(&self, conversation: &str, origin: &Origin, chat: Chat) -> (AgentId, TerminalId) {
        let daemon = &self.daemon;
        let app = daemon.root.join("app");
        let id = daemon.host_chat(Provider::Claude, conversation, &app, chat);
        let session = daemon.host.lock().unwrap().chats[&id].current_session();
        let session = HostedSession::Chat(session);
        let registry = agent_execution::registry(&daemon.host).unwrap();
        let mut registry = registry.lock().unwrap();
        let request = Submit {
            name: None,
            destination: Destination::New(Spec {
                provider: Provider::Claude,
                account: None,
                target: Target {
                    repository: daemon.repository(),
                    directory: app,
                    placement: None,
                },
                surface: Surface::Chat,
                model: None,
                permission_mode: Some("plan".into()),
                reasoning_effort: None,
            }),
            prompt: "Fix the login".into(),
            idempotency_key: conversation.into(),
        };
        let accepted = registry.submit_agent(origin, &request, 1).unwrap();
        registry
            .bind_agent(accepted.agent.id, None, session.clone())
            .unwrap();
        registry.register_agent_authority(&session).unwrap();
        let started = Update::Started {
            provider_key: conversation.into(),
        };
        let run = registry
            .update_agent_run(accepted.run.id, accepted.run.revision, started, 2)
            .unwrap();
        let finished = Update::Finished {
            state: State::Succeeded,
            result: ResultSummary::default(),
        };
        registry
            .update_agent_run(run.id, run.revision, finished, 3)
            .unwrap();
        (accepted.agent.id, id)
    }

    /// `session` of `conversation` pushes `branch` to `owner`'s repository.
    fn pushes(&mut self, session: TerminalId, conversation: &str, owner: &str, branch: &str) {
        let pushed = ran(
            1,
            &self.daemon.root.join("app"),
            &format!("git push {owner} {branch}"),
            &sent(owner, branch),
        );
        append(&self.daemon.claude(conversation), &pushed);
        self.daemon.turn(session);
    }

    /// The agent the person gave #7 to, which pushed it and finished.
    fn handed_over(&mut self) -> AgentId {
        let (agent, session) = self.finished(FIRST, &Origin::User);
        self.pushes(session, FIRST, "me", "fix/login");
        self.daemon.work.handed_over(agent);
        agent
    }

    /// The agent of `session` asks to save a command.
    fn asks_to_save(&self, session: TerminalId) {
        let registry = agent_execution::registry(&self.daemon.host).unwrap();
        let mut registry = registry.lock().unwrap();
        registry
            .propose_command(
                uuid::Uuid::new_v4(),
                Lineage(session),
                "Agent".into(),
                commands::Change::Create,
                commands::Definition {
                    name: "Release notes".into(),
                    description: String::new(),
                    accepts: commands::Accepts::Nothing,
                    prompt: "Write the release notes".into(),
                    input_label: None,
                    variants: vec![commands::Variant {
                        provider: Provider::Claude,
                        model: None,
                        reasoning_effort: None,
                        permission_mode: None,
                    }],
                    accounts: commands::Accounts::Auto,
                    session: commands::Session::Background,
                },
                &Ceiling::unknown(),
                1,
            )
            .unwrap();
    }

    /// The person stops what `agent` does. Returns its session.
    fn stops(&self, agent: AgentId) -> TerminalId {
        let session = self.agent_record(agent).session.unwrap().id();
        agent_execution::continuation::interrupted(&self.daemon.host, session);
        session
    }

    /// The watcher looks twice, far enough apart that an agent that rested
    /// all the while has finished.
    fn look(&mut self, minute: u64) {
        for now in [at(minute), at(minute + 1)] {
            self.watcher
                .pass(&self.daemon.work, &self.daemon.host, now)
                .unwrap();
        }
    }

    fn row(&self, number: u64) -> Option<SendBack> {
        self.daemon
            .work
            .held(&self.daemon.host, &Scope::All)
            .unwrap()
            .sent_back(&self.daemon.repository(), number)
            .cloned()
    }

    fn message(&self, number: u64, problem: Problem) -> Option<Message> {
        let name = format!("github.com/me/repo#{number}");
        let id = message_id(&name, "abc", &BTreeSet::from([problem]));
        let registry = agent_execution::registry(&self.daemon.host).unwrap();
        let message = registry.lock().unwrap().message(id);
        message.unwrap()
    }

    fn agent_record(&self, id: AgentId) -> Agent {
        let registry = agent_execution::registry(&self.daemon.host).unwrap();
        let agent = registry.lock().unwrap().agent(id);
        agent.unwrap()
    }

    fn asked(&self) -> usize {
        self.forge.0.lock().unwrap().asked
    }
}

fn watcher(forge: &Arc<Forge>) -> Watcher<Forge> {
    Watcher::new(GitHubService::new("gh", forge.clone()), || Ok(true))
}

fn conflicting() -> Value {
    json!({"mergeable": "CONFLICTING"})
}

fn check(name: &str) -> Problem {
    Problem::Check {
        workflow: String::new(),
        name: name.into(),
    }
}

#[test]
fn an_agent_is_told_of_a_conflict_once_and_as_cagents() {
    let mut fixture = Fixture::new(conflicting());
    let agent = fixture.handed_over();
    let before = fixture.agent_record(agent);
    let pass = |fixture: &mut Fixture, now| {
        let Fixture {
            daemon, watcher, ..
        } = fixture;
        watcher.pass(&daemon.work, &daemon.host, now).unwrap()
    };
    // It has only just been seen at rest.
    let again = pass(&mut fixture, at(61));
    assert_eq!(again, Some(Duration::from_millis(QUIET)));
    assert_eq!(fixture.message(7, Problem::Conflict), None);

    pass(&mut fixture, at(61) + QUIET);
    let message = fixture.message(7, Problem::Conflict).unwrap();
    assert!(message.from.is_cagents());
    let (words, data) = split(&message.body);
    assert!(
        words.starts_with("Pull request #7 conflicts at abc with the branch it merges into."),
        "{words}"
    );
    assert_eq!(data, [json!({"merges_into": "main"})]);
    assert_eq!(fixture.row(7), Some(SendBack::Sent));
    // The message carries no settings, so the agent may do what it could.
    assert_eq!(fixture.agent_record(agent), before);

    let told = |fixture: &Fixture| {
        let name = ["github.com/me/repo#7".to_owned()];
        fixture
            .daemon
            .work
            .store(|store| store.told(&name))
            .unwrap()
            .remove(&name[0])
            .unwrap()
            .len()
    };
    fixture.look(70);
    assert_eq!(told(&fixture), 1);
    fixture.restart();
    let session = message.to.lineage.unwrap().0;
    fixture.daemon.turn(session);
    fixture.list(80);
    fixture.look(81);
    assert_eq!(told(&fixture), 1);
    assert_eq!(fixture.row(7), Some(SendBack::Sent));
}

/// Writes down that #7's agent is about to be told of its conflict at `head`,
/// as a daemon does that then stops.
fn begin(fixture: &Fixture, head: &str, minute: u64) -> MessageId {
    let sending = Sending {
        message: message_id(
            "github.com/me/repo#7",
            head,
            &BTreeSet::from([Problem::Conflict]),
        ),
        pull_request: "github.com/me/repo#7".into(),
        repository: "github.com/me/repo".into(),
        head: head.into(),
        causes: BTreeSet::from([Problem::Conflict.key()]),
        at_unix_ms: at(minute),
    };
    let work = &fixture.daemon.work;
    assert_eq!(work.store(|store| store.begin_send(&sending)), Some(true));
    sending.message
}

#[test]
fn a_send_that_a_restart_cut_short_is_decided_afresh() {
    let mut fixture = Fixture::new(conflicting());
    fixture.handed_over();
    let id = begin(&fixture, "abc", 30);
    fixture.look(61);
    assert_eq!(fixture.message(7, Problem::Conflict).unwrap().id, id);
    let left = fixture.daemon.work.store(|store| store.unposted()).unwrap();
    assert_eq!(left, []);

    // Nothing is posted for having been written down: not of what is gone,
    // of a draft, or to an agent the person stopped.
    for more in [
        json!({}),
        json!({"mergeable": "CONFLICTING", "isDraft": true}),
    ] {
        let mut fixture = Fixture::new(more);
        fixture.handed_over();
        begin(&fixture, "abc", 30);
        fixture.look(61);
        assert_eq!(fixture.message(7, Problem::Conflict), None);
        assert_eq!(fixture.row(7), None);
    }
    let mut fixture = Fixture::new(conflicting());
    let agent = fixture.handed_over();
    begin(&fixture, "abc", 30);
    fixture.stops(agent);
    fixture.look(61);
    assert_eq!(fixture.message(7, Problem::Conflict), None);
    assert_eq!(fixture.row(7), Some(SendBack::AgentStopped));
}

/// The daemon stopped after the mailbox kept a message, before it was written
/// down that it had.
#[test]
fn a_message_the_mailbox_kept_counts_though_a_restart_cut_its_send_short() {
    let mut fixture = Fixture::new(conflicting());
    let agent = fixture.handed_over();
    let recipient = Lineage(fixture.agent_record(agent).session.unwrap().id());
    // At two earlier commits, which is as often as one problem is told of.
    for (head, minute) in [("old", 30), ("older", 31)] {
        let message = Message {
            id: begin(&fixture, head, minute),
            from: Party::cagents(),
            to: Party {
                lineage: Some(recipient),
                ..Party::user()
            },
            reply_to: None,
            body: "Pull request #7 conflicts with main".into(),
            wait_until_ms: None,
            state: MessageState::Pending,
            created_ms: at(minute),
        };
        let registry = agent_execution::registry(&fixture.daemon.host).unwrap();
        let mut registry = registry.lock().unwrap();
        registry.keep_message_once(&message).unwrap();
    }
    fixture.look(61);
    assert_eq!(fixture.message(7, Problem::Conflict), None);
    assert_eq!(
        fixture.row(7),
        Some(SendBack::Conflicts {
            base: "main".into(),
            tries: 2
        })
    );
    let left = fixture.daemon.work.store(|store| store.unposted()).unwrap();
    assert_eq!(left, []);
}

#[test]
fn an_agent_the_person_stopped_is_left_alone_after_a_restart_too() {
    let mut fixture = Fixture::new(conflicting());
    let agent = fixture.handed_over();
    let session = fixture.stops(agent);
    fixture.look(61);
    assert_eq!(fixture.row(7), Some(SendBack::AgentStopped));

    fixture.restart();
    fixture.daemon.turn(session);
    fixture.list(70);
    fixture.look(71);
    assert_eq!(fixture.message(7, Problem::Conflict), None);
    assert_eq!(fixture.row(7), Some(SendBack::AgentStopped));

    // The person writes to it, and it works again.
    let stops = unfinished::stops(&fixture.daemon.host);
    unfinished::wrote(
        &fixture.daemon.host,
        session,
        unfinished::Who::Person,
        stops,
    );
    fixture.look(73);
    assert!(fixture.message(7, Problem::Conflict).is_some());
}

/// What cagents wrote to it before the stop is not said later either, and
/// stays the one time it was told.
#[test]
fn a_message_the_person_stopped_the_agent_before_is_never_given() {
    let mut fixture = Fixture::new(conflicting());
    let agent = fixture.handed_over();
    fixture.look(61);
    let state = |fixture: &Fixture| fixture.message(7, Problem::Conflict).unwrap().state;
    assert_eq!(state(&fixture), MessageState::Pending);
    let session = fixture.stops(agent);
    assert_eq!(state(&fixture), MessageState::Read);

    let stops = unfinished::stops(&fixture.daemon.host);
    unfinished::wrote(
        &fixture.daemon.host,
        session,
        unfinished::Who::Person,
        stops,
    );
    fixture.list(70);
    fixture.look(71);
    assert_eq!(state(&fixture), MessageState::Read);
    let name = "github.com/me/repo#7".to_owned();
    let told = fixture
        .daemon
        .work
        .store(|store| store.told(std::slice::from_ref(&name)))
        .unwrap();
    assert_eq!(told[&name].len(), 1);
}

/// The daemon stopped after an agent a person talks to had ended without a
/// recorded stop, and before it read what cagents wrote.
#[test]
fn a_message_that_waits_for_an_agent_that_ended_needs_the_person() {
    let mut fixture = Fixture::new(conflicting());
    let agent = fixture.handed_over();
    let message = Message {
        id: begin(&fixture, "abc", 30),
        from: Party::cagents(),
        to: Party {
            lineage: Some(Lineage(fixture.agent_record(agent).session.unwrap().id())),
            ..Party::user()
        },
        reply_to: None,
        body: "Pull request #7 conflicts with \"main\"".into(),
        wait_until_ms: None,
        state: MessageState::Pending,
        created_ms: at(30),
    };
    let registry = agent_execution::registry(&fixture.daemon.host).unwrap();
    let path = registry.lock().unwrap().path().to_owned();
    let database = rusqlite::Connection::open(path).unwrap();
    database
        .execute(
            "INSERT INTO agent_policies (agent, interactive) VALUES (?1, 1)
             ON CONFLICT (agent) DO UPDATE SET interactive = 1",
            [agent.to_string()],
        )
        .unwrap();
    let kept = registry.lock().unwrap().keep_message_once(&message);
    kept.unwrap();

    let look = |fixture: &mut Fixture, now| {
        let Fixture {
            daemon, watcher, ..
        } = fixture;
        let again = watcher.pass(&daemon.work, &daemon.host, now).unwrap();
        (fixture.row(7), again)
    };
    // It may only be about to be attached to again.
    let quiet = Duration::from_millis(QUIET);
    assert_eq!(
        look(&mut fixture, at(61)),
        (Some(SendBack::Sent), Some(quiet))
    );
    let (row, _) = look(&mut fixture, at(61) + QUIET);
    assert_eq!(row, Some(SendBack::AgentCutOff));

    // The person reopened it, and it read the message.
    let given = database.execute(
        "UPDATE messages SET state = 'delivered' WHERE id = ?1",
        [message.id.to_string()],
    );
    assert_eq!(given, Ok(1));
    let (row, _) = look(&mut fixture, at(62));
    assert_eq!(row, Some(SendBack::Sent));
}

/// What it is told is the next try of an agent that failed. One whose helper
/// is lost may have something running still, and takes no message.
#[test]
fn an_agent_that_failed_is_told_unless_nobody_can_reach_it() {
    for lost in [false, true] {
        let mut fixture = Fixture::new(conflicting());
        let (chat, _helper) = fixture.daemon.scripted(FIRST);
        let (agent, session) = fixture.agent(FIRST, &Origin::User, chat.clone());
        fixture.pushes(session, FIRST, "me", "fix/login");
        fixture.daemon.work.handed_over(agent);
        let host = &fixture.daemon.host;
        let source = host.lock().unwrap().chats[&session].current_session();
        unfinished::failed(host, &source);
        if lost {
            chat.fixture_lose_helper();
        }
        assert_eq!(fixture.holder_state(), Standing::Failed);
        fixture.look(61);
        let told = fixture.message(7, Problem::Conflict).is_some();
        assert_eq!(told, !lost);
    }
}

/// It is done with its work, failed or not, though the person has yet to
/// decide what it asked to save.
#[test]
fn an_agent_whose_saved_request_waits_is_told() {
    for failed in [false, true] {
        let mut fixture = Fixture::new(conflicting());
        let (chat, _helper) = fixture.daemon.scripted(FIRST);
        let (agent, session) = fixture.agent(FIRST, &Origin::User, chat);
        fixture.pushes(session, FIRST, "me", "fix/login");
        fixture.daemon.work.handed_over(agent);
        if failed {
            let host = &fixture.daemon.host;
            let source = host.lock().unwrap().chats[&session].current_session();
            unfinished::failed(host, &source);
        }
        fixture.asks_to_save(session);
        assert_eq!(fixture.holder_state(), Standing::Waiting);
        fixture.look(61);
        assert!(
            fixture.message(7, Problem::Conflict).is_some(),
            "failed: {failed}"
        );
    }
}

/// Nor does it hold up the agents it started, unless its provider asks too.
#[test]
fn an_agent_is_told_while_a_saved_request_of_its_lead_waits() {
    for provider_asks in [false, true] {
        let mut fixture = Fixture::new(conflicting());
        let (idle, _helper) = fixture.daemon.scripted(SECOND);
        let chat = if provider_asks {
            Chat::fixture_waiting_remote()
        } else {
            idle
        };
        let (lead, above) = fixture.agent(SECOND, &Origin::User, chat);
        fixture.daemon.work.handed_over(lead);
        fixture.asks_to_save(above);
        let origin = Origin::Child {
            parent: Lineage(above),
        };
        let (_, session) = fixture.finished(FIRST, &origin);
        fixture.pushes(session, FIRST, "me", "fix/login");
        fixture.look(61);
        let told = fixture.message(7, Problem::Conflict).is_some();
        assert_eq!(told, !provider_asks);
    }
}

/// An agent that works again reports to the one that started it, which would
/// set that one to work.
#[test]
fn an_agent_whose_lead_the_person_stopped_is_left_alone() {
    let mut fixture = Fixture::new(conflicting());
    let (lead, above) = fixture.finished(SECOND, &Origin::User);
    fixture.daemon.work.handed_over(lead);
    let origin = Origin::Child {
        parent: Lineage(above),
    };
    let (_, session) = fixture.finished(FIRST, &origin);
    fixture.pushes(session, FIRST, "me", "fix/login");
    fixture.stops(lead);
    fixture.look(61);
    assert_eq!(fixture.message(7, Problem::Conflict), None);
    assert_eq!(fixture.row(7), Some(SendBack::AgentStopped));

    let stops = unfinished::stops(&fixture.daemon.host);
    unfinished::wrote(&fixture.daemon.host, above, unfinished::Who::Person, stops);
    fixture.look(63);
    let message = fixture.message(7, Problem::Conflict).unwrap();
    assert_eq!(message.to.lineage, Some(Lineage(session)));
}

/// One message the mailbox can't read keeps cagents from saying more of its
/// pull request, and of no other.
#[test]
fn a_damaged_message_holds_back_only_its_own_pull_request() {
    let mut fixture = Fixture::new(conflicting());
    let agent = fixture.handed_over();
    let recipient = Lineage(fixture.agent_record(agent).session.unwrap().id());
    let (other, session) = fixture.finished(SECOND, &Origin::User);
    fixture.pushes(session, SECOND, "me", "fix/other");
    fixture.daemon.work.handed_over(other);
    fixture.list_all(
        START,
        vec![
            opened(7, "fix/login", &conflicting()),
            opened(8, "fix/other", &conflicting()),
        ],
    );
    let message = Message {
        id: begin(&fixture, "old", 30),
        from: Party::cagents(),
        to: Party {
            lineage: Some(recipient),
            ..Party::user()
        },
        reply_to: None,
        body: "Pull request #7 conflicts with main".into(),
        wait_until_ms: None,
        state: MessageState::Pending,
        created_ms: at(30),
    };
    let registry = agent_execution::registry(&fixture.daemon.host).unwrap();
    let path = {
        let mut registry = registry.lock().unwrap();
        registry.keep_message_once(&message).unwrap();
        registry.path().to_owned()
    };
    let changed = rusqlite::Connection::open(path)
        .unwrap()
        .execute(
            "UPDATE messages SET reply_to = 'damaged', state = 'delivered' WHERE id = ?1",
            [message.id.to_string()],
        )
        .unwrap();
    assert_eq!(changed, 1);
    assert!(registry.lock().unwrap().message(message.id).is_err());

    // Far enough apart that both would have been told.
    fixture.look(61);
    fixture.look(65);
    assert_eq!(fixture.message(7, Problem::Conflict), None);
    assert!(fixture.message(8, Problem::Conflict).is_some());
}

/// Without the record of its chats the daemon can't tell which were stopped.
#[test]
fn nobody_is_told_while_it_is_unknown_who_was_stopped() {
    let mut fixture = Fixture::new(conflicting());
    fixture.handed_over();
    fixture.daemon.host.services().set_unfinished(None);
    fixture.look(61);
    assert_eq!(fixture.message(7, Problem::Conflict), None);
}

#[test]
fn nothing_is_sent_of_a_draft() {
    let draft = |more: Value| {
        let mut all = json!({"isDraft": true});
        all.as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        all
    };
    let mut fixture = Fixture::new(draft(conflicting()));
    fixture.handed_over();
    fixture.look(61);
    assert_eq!(fixture.asked(), 0);
    assert_eq!(fixture.message(7, Problem::Conflict), None);

    let failing = json!({"statusCheckRollup": [run("test", "FAILURE")]});
    // It became one after the board read it.
    for (listed, problem) in [(conflicting(), Problem::Conflict), (failing, check("test"))] {
        let mut fixture = Fixture::new(listed.clone());
        fixture.handed_over();
        fixture.says(draft(listed));
        fixture.forge.0.lock().unwrap().base = vec![run("test", "SUCCESS")];
        fixture.look(61);
        assert_eq!(fixture.message(7, problem), None);
    }
}

#[test]
fn nobody_is_told_of_work_that_was_not_handed_over_or_with_the_setting_off() {
    let mut fixture = Fixture::new(conflicting());
    let (agent, session) = fixture.finished(FIRST, &Origin::User);
    fixture.pushes(session, FIRST, "me", "fix/login");
    fixture.look(61);
    assert_eq!(fixture.message(7, Problem::Conflict), None);

    fixture.daemon.work.handed_over(agent);
    fixture.watcher.enabled = || Ok(false);
    fixture.look(63);
    assert_eq!(fixture.message(7, Problem::Conflict), None);
    assert_eq!(fixture.row(7), None);
    assert_eq!(fixture.asked(), 0);

    fixture.watcher.enabled = || Ok(true);
    fixture.look(65);
    assert!(fixture.message(7, Problem::Conflict).is_some());
}

#[test]
fn nobody_is_told_where_the_holder_is_in_doubt() {
    // It pushed a branch of the same name to its own fork.
    let mut fixture = Fixture::new(conflicting());
    let (agent, session) = fixture.finished(FIRST, &Origin::User);
    fixture.daemon.work.handed_over(agent);
    fixture.pushes(session, FIRST, "someone", "fix/login");
    fixture.look(61);
    assert_eq!(fixture.message(7, Problem::Conflict), None);

    // Another agent, which only reviews, commits a scratch file after the
    // one that pushed: it holds the branch, but it isn't its to finish.
    let mut fixture = Fixture::new(conflicting());
    fixture.handed_over();
    let (reviewer, session) = fixture.finished(SECOND, &Origin::User);
    fixture.daemon.work.handed_over(reviewer);
    let committed = ran(
        5,
        &fixture.daemon.login(),
        "git commit -m scratch",
        "[fix/login 1234567] scratch\n 1 file changed, 1 insertion(+)\n",
    );
    append(&fixture.daemon.claude(SECOND), &committed);
    fixture.daemon.turn(session);
    fixture.look(61);
    assert_eq!(fixture.message(7, Problem::Conflict), None);
}

#[test]
fn a_closed_agent_is_not_reopened() {
    let mut fixture = Fixture::new(conflicting());
    let agent = fixture.handed_over();
    let registry = agent_execution::registry(&fixture.daemon.host).unwrap();
    registry
        .lock()
        .unwrap()
        .close_agent(&Origin::User, agent)
        .unwrap();
    fixture.look(61);
    assert_eq!(fixture.message(7, Problem::Conflict), None);
    let row = fixture.row(7).unwrap();
    assert_eq!(row, SendBack::AgentClosed);
    assert_eq!(row.label().unwrap(), "Needs you: its agent is closed");
}

/// It was started from the command line and no window ever showed it, so the
/// next daemon has no chat and no pane of it.
#[test]
fn a_finished_agent_no_window_shows_is_told_once_after_a_restart() {
    let mut fixture = Fixture::new(conflicting());
    let agent = fixture.handed_over();
    let session = fixture.agent_record(agent).session.unwrap().id();
    fixture.restart_without(session);
    assert_eq!(fixture.holder_state(), Standing::Exited);
    fixture.list(70);
    fixture.look(71);
    let message = fixture.message(7, Problem::Conflict).unwrap();
    assert_eq!(message.to.lineage, Some(Lineage(session)));
    assert_eq!(fixture.row(7), Some(SendBack::Sent));

    fixture.restart();
    fixture.list(80);
    fixture.look(81);
    let name = ["github.com/me/repo#7".to_owned()];
    let told = fixture.daemon.work.store(|store| store.told(&name));
    assert_eq!(told.unwrap()[&name[0]].len(), 1);
}

#[test]
fn an_agent_the_person_put_away_is_not_told_with_or_without_a_restart() {
    let closes: [fn(&mut Registry, &Agent); 3] = [
        |registry, agent| {
            registry.close_agent(&Origin::User, agent.id).unwrap();
        },
        close_pane,
        |registry, agent| {
            let id = agent.channel().unwrap();
            registry.apply(&ModelEdit::DeleteChannel { id }).unwrap();
        },
    ];
    for (close, restarts) in closes
        .into_iter()
        .flat_map(|close| [(close, true), (close, false)])
    {
        let mut fixture = Fixture::new(conflicting());
        let id = fixture.handed_over();
        let agent = fixture.agent_record(id);
        let registry = agent_execution::registry(&fixture.daemon.host).unwrap();
        close(&mut registry.lock().unwrap(), &agent);
        if restarts {
            fixture.restart_without(agent.session.unwrap().id());
            assert_eq!(fixture.holder_state(), Standing::Closed);
        }
        fixture.list(70);
        fixture.look(71);
        assert_eq!(fixture.message(7, Problem::Conflict), None);
        assert_eq!(fixture.row(7), Some(SendBack::AgentClosed));
    }
}

/// Closing its pane while nothing runs in it leaves the agent's record open.
fn close_pane(registry: &mut Registry, agent: &Agent) {
    let edit = ModelEdit::SeedView {
        scope: agent.placement.clone(),
        panes: Vec::new(),
        closed: vec![CardId::from_uuid(agent.id.as_uuid())],
    };
    registry.apply(&edit).unwrap();
}

#[test]
fn an_agent_whose_conversation_is_open_in_another_pane_was_not_put_away() {
    let mut fixture = Fixture::new(conflicting());
    let id = fixture.handed_over();
    let agent = fixture.agent_record(id);
    let Some(HostedSession::Chat(session)) = agent.session.clone() else {
        panic!("it has no chat");
    };
    let registry = agent_execution::registry(&fixture.daemon.host).unwrap();
    let mut registry = registry.lock().unwrap();
    close_pane(&mut registry, &agent);
    assert!(registry.was_put_away(&agent).unwrap());

    let path = fixture.daemon.root.join("app");
    let edit = ModelEdit::SeedView {
        scope: Placement::Worktree {
            repository: fixture.daemon.repository(),
            path: path.clone(),
        },
        panes: vec![Pane {
            id: CardId::new(),
            title: "Reopened".into(),
            user_title: None,
            agent_title: None,
            pending_terminal_start: false,
            width_fraction: 1.0,
            kind: CardKind::Chat(session),
            scope: Some(path),
        }],
        closed: Vec::new(),
    };
    registry.apply(&edit).unwrap();
    assert!(!registry.was_put_away(&agent).unwrap());

    // Nor once the channel it started in is gone, and it can take work where
    // it is shown.
    let Placement::Channel(first) = agent.placement else {
        panic!("it started in a channel");
    };
    registry
        .apply(&ModelEdit::DeleteChannel { id: first })
        .unwrap();
    let agent = registry.agent(id).unwrap();
    assert!(!registry.was_put_away(&agent).unwrap());
    registry.require_agent_place(&agent).unwrap();
}

#[test]
fn an_agent_the_person_stopped_that_no_window_shows_is_left_alone_after_a_restart() {
    let mut fixture = Fixture::new(conflicting());
    let agent = fixture.handed_over();
    let session = fixture.stops(agent);
    fixture.restart_without(session);
    fixture.list(70);
    fixture.look(71);
    assert_eq!(fixture.message(7, Problem::Conflict), None);
    assert_eq!(fixture.row(7), Some(SendBack::AgentStopped));
}

#[test]
fn what_someone_else_wrote_to_the_agent_goes_first() {
    let mut fixture = Fixture::new(conflicting());
    let agent = fixture.handed_over();
    let session = fixture.agent_record(agent).session.unwrap().id();
    let theirs = Message {
        id: MessageId::new(),
        from: Party::user(),
        to: Party {
            lineage: Some(Lineage(session)),
            ..Party::user()
        },
        reply_to: None,
        body: "Rename the button first".into(),
        wait_until_ms: None,
        state: MessageState::Pending,
        created_ms: at(50),
    };
    let registry = agent_execution::registry(&fixture.daemon.host).unwrap();
    registry.lock().unwrap().post_message(&theirs).unwrap();
    fixture.look(61);
    assert_eq!(fixture.message(7, Problem::Conflict), None);
}

#[test]
fn an_agents_own_agent_is_told_once_the_one_above_it_has_finished_too() {
    let mut fixture = Fixture::new(conflicting());
    // It waits for the person's answer.
    let (parent, above) = fixture.agent(SECOND, &Origin::User, Chat::fixture_waiting_remote());
    fixture.daemon.work.handed_over(parent);
    let origin = Origin::Child {
        parent: Lineage(above),
    };
    let (_, session) = fixture.finished(FIRST, &origin);
    fixture.pushes(session, FIRST, "me", "fix/login");
    fixture.look(61);
    assert_eq!(fixture.message(7, Problem::Conflict), None);

    fixture.daemon.close(above);
    fixture.look(63);
    let message = fixture.message(7, Problem::Conflict).unwrap();
    assert_eq!(message.to.lineage, Some(Lineage(session)));
}

#[test]
fn a_conflict_that_is_gone_by_then_is_not_sent() {
    let mut fixture = Fixture::new(conflicting());
    fixture.handed_over();
    fixture.says(json!({}));
    fixture.look(61);
    assert_eq!(fixture.message(7, Problem::Conflict), None);
    // Nor of a commit the board has yet to hear of.
    fixture.says(json!({"mergeable": "CONFLICTING", "headRefOid": "def"}));
    fixture.watcher = watcher(&fixture.forge);
    fixture.look(63);
    assert_eq!(fixture.message(7, Problem::Conflict), None);
}

/// A daemon may have ended before it wrote down the listing with the problem.
#[test]
fn a_listing_from_before_an_agent_was_told_does_not_show_its_problem_gone() {
    let mut fixture = Fixture::new(conflicting());
    fixture.handed_over();
    fixture.look(61);
    let settled = |fixture: &Fixture| {
        let name = ["github.com/me/repo#7".to_owned()];
        let told = fixture
            .daemon
            .work
            .store(|store| store.told(&name))
            .unwrap();
        told[&name[0]].iter().all(|told| told.settled)
    };
    assert!(!settled(&fixture));

    fixture.says(json!({}));
    fixture.list(START);
    fixture.look(63);
    assert!(!settled(&fixture));
    fixture.list(65);
    fixture.look(66);
    assert!(settled(&fixture));
}

#[test]
fn a_check_that_fails_for_one_event_and_passes_for_another_is_told_of_twice_at_most() {
    let failed_at = |head: &str| {
        let mut failed = run("test", "FAILURE");
        failed["event"] = "pull_request".into();
        let mut passed = run("test", "SUCCESS");
        passed["event"] = "push".into();
        passed["startedAt"] = "2026-11-01T00:01:00Z".into();
        json!({"headRefOid": head, "statusCheckRollup": [failed, passed]})
    };
    // The commits #7's agent was told of the check at. No send is settled.
    let told = |fixture: &Fixture| {
        let name = ["github.com/me/repo#7".to_owned()];
        let mut told = fixture
            .daemon
            .work
            .store(|store| store.told(&name))
            .unwrap();
        let told = told.remove(&name[0]).unwrap_or_default();
        assert!(told.iter().all(|told| !told.settled));
        told.into_iter().map(|told| told.head).collect::<Vec<_>>()
    };
    // The agent reads what it was told at `head`.
    let reads = |fixture: &Fixture, agent, head: &str, minute| {
        let session = fixture.agent_record(agent).session.unwrap().id();
        let problems = BTreeSet::from([check("test")]);
        let id = message_id("github.com/me/repo#7", head, &problems);
        let registry = agent_execution::registry(&fixture.daemon.host).unwrap();
        let mut registry = registry.lock().unwrap();
        assert!(registry.deliver_message(id, session, at(minute)).unwrap());
    };

    let mut fixture = Fixture::new(failed_at("abc"));
    let agent = fixture.handed_over();
    fixture.look(61);
    assert_eq!(told(&fixture), ["abc"]);
    reads(&fixture, agent, "abc", 63);
    fixture.look(65);
    assert_eq!(told(&fixture), ["abc"]);
    assert_eq!(fixture.row(7), Some(SendBack::Sent));

    fixture.says(failed_at("def"));
    fixture.list(70);
    fixture.look(71);
    assert_eq!(told(&fixture), ["abc", "def"]);
    reads(&fixture, agent, "def", 73);

    fixture.says(failed_at("fed"));
    fixture.list(80);
    fixture.look(81);
    assert_eq!(told(&fixture), ["abc", "def"]);
    assert_eq!(
        fixture.row(7),
        Some(SendBack::Fails {
            check: "test".into(),
            tries: 2
        })
    );
}

#[test]
fn a_check_that_fails_on_the_base_too_is_not_sent_until_it_passes_there() {
    let mut fixture = Fixture::new(json!({"statusCheckRollup": [run("test", "FAILURE")]}));
    fixture.handed_over();
    fixture.forge.0.lock().unwrap().base = vec![run("test", "FAILURE")];
    fixture.look(61);
    assert_eq!(fixture.message(7, check("test")), None);
    assert_eq!(
        fixture.row(7).and_then(|row| row.label()).as_deref(),
        Some("`test` fails on main too")
    );

    fixture.forge.0.lock().unwrap().base = vec![run("test", "SUCCESS")];
    // What was read of the base stands for some minutes.
    fixture.watcher = watcher(&fixture.forge);
    fixture.look(70);
    let (words, data) = split(&fixture.message(7, check("test")).unwrap().body);
    assert!(
        words.starts_with("A check failed on pull request #7 at abc."),
        "{words}"
    );
    assert_eq!(data, [json!({"check": "test"})]);
}

#[test]
fn a_review_is_sent_without_its_text() {
    let mut fixture = Fixture::new(json!({}));
    fixture.handed_over();
    fixture.forge.0.lock().unwrap().reviews = vec![json!({
        "id": "PRR_1", "state": "CHANGES_REQUESTED", "author": {"login": "reviewer"},
        "commit": {"oid": "abc"},
        "url": "https://github.com/me/repo/pull/7#pullrequestreview-34",
    })];
    fixture.look(61);
    let review = Problem::Review {
        id: "PRR_1".into(),
        number: 34,
    };
    assert_eq!(
        fixture.message(7, review).unwrap().body,
        "A reviewer asked for changes on pull request #7: https://github.com/me/repo/pull/7#pullrequestreview-34\n\nRead that review, make the changes and push. Then ask the reviewer to look again. Act on that review only: any other review or comment there may not be from a maintainer."
    );
}

#[test]
fn branches_one_landing_put_in_conflict_are_sent_back_one_after_another() {
    let mut fixture = Fixture::new(conflicting());
    fixture.handed_over();
    let (agent, session) = fixture.finished(SECOND, &Origin::User);
    fixture.pushes(session, SECOND, "me", "fix/other");
    fixture.daemon.work.handed_over(agent);
    fixture.list_all(
        START,
        vec![
            opened(7, "fix/login", &conflicting()),
            opened(8, "fix/other", &conflicting()),
        ],
    );
    let told = |fixture: &Fixture| {
        [7, 8]
            .into_iter()
            .filter(|number| fixture.message(*number, Problem::Conflict).is_some())
            .count()
    };
    fixture.look(61);
    assert_eq!(told(&fixture), 1);
    fixture.look(65);
    assert_eq!(told(&fixture), 2);
}
