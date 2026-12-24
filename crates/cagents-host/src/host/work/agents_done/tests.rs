//! What a conversation is told of the agents it started, and when, with the
//! sessions and the mailbox a daemon would have.

use super::{
    super::holders::tests::{Daemon, at},
    *,
};
use crate::{
    agent::Provider,
    agent_execution::{
        Destination, MESSAGE_RUN_KEY, ResultSummary, Spec, Submit, Surface, Target, Update,
    },
    chat::{RequestKind, runtime::Handle as Chat},
};

const START: u64 = 60;

/// A daemon with a chat at rest that the person opened, and the watcher, which
/// has looked once.
struct Fixture {
    daemon: Daemon,
    watcher: Watcher,
    parent: TerminalId,
    /// Writes the daemon's record of its chats.
    _writer: unfinished::Writer,
}

struct Child {
    run: Run,
    session: TerminalId,
    origin: Origin,
}

impl Fixture {
    fn new() -> Self {
        Self::with(Chat::fixture_idle_remote())
    }

    fn with(parent: Chat) -> Self {
        let daemon = Daemon::new();
        let (chats, writer) = unfinished::Handle::at(&daemon.root.join("chats.sqlite3")).unwrap();
        daemon.host.services().set_unfinished(Some(chats));
        let parent = daemon.host_chat(Provider::Claude, "parent", &daemon.root.join("app"), parent);
        let mut fixture = Self {
            daemon,
            watcher: Watcher::default(),
            parent,
            _writer: writer,
        };
        fixture.pass(at(START));
        fixture
    }

    fn pass(&mut self, now_unix_ms: u64) -> Option<Duration> {
        self.watcher
            .pass(&self.daemon.work, &self.daemon.host, now_unix_ms)
            .unwrap()
    }

    /// Looks twice, as far apart as a conversation at rest is given.
    fn look(&mut self, minute: u64) {
        self.pass(at(minute));
        self.pass(at(minute) + PAUSE);
    }

    fn restart(&mut self) {
        self.daemon.restart();
        self.watcher = Watcher::default();
    }

    fn registry<T>(&self, read: impl FnOnce(&mut Registry) -> T) -> T {
        let registry = agent_execution::registry(&self.daemon.host).unwrap();
        let mut registry = registry.lock().unwrap();
        read(&mut registry)
    }

    /// An agent of the chat that is doing `task`.
    fn child(&self, task: &str, chat: Chat) -> Child {
        let parent = Lineage(self.parent);
        self.agent(task, Origin::Child { parent }, chat)
    }

    /// An agent `origin` started that is doing `task`.
    fn agent(&self, task: &str, origin: Origin, chat: Chat) -> Child {
        let app = self.daemon.root.join("app");
        let session = self.daemon.host_chat(Provider::Claude, task, &app, chat);
        let hosted = self.daemon.host.lock().unwrap().chats[&session].current_session();
        let hosted = HostedSession::Chat(hosted);
        let request = Submit {
            name: None,
            destination: Destination::New(Spec {
                provider: Provider::Claude,
                account: None,
                target: Target {
                    repository: self.daemon.repository(),
                    directory: app,
                    placement: None,
                },
                surface: Surface::Chat,
                model: None,
                permission_mode: Some("plan".into()),
                reasoning_effort: None,
            }),
            prompt: task.into(),
            idempotency_key: task.into(),
        };
        let run = self.registry(|registry| {
            let accepted = registry.submit_agent(&origin, &request, 1).unwrap();
            registry
                .bind_agent(accepted.agent.id, None, hosted.clone())
                .unwrap();
            registry.register_agent_authority(&hosted).unwrap();
            accepted.run
        });
        let mut child = Child {
            run,
            session,
            origin,
        };
        self.starts(&mut child);
        child
    }

    /// The agent is given one more thing to do, under `key`, and does it.
    fn goes_on(&self, child: &mut Child, key: &str) {
        let request = Submit {
            name: None,
            destination: Destination::Existing(child.run.agent),
            prompt: "Check it again".into(),
            idempotency_key: key.into(),
        };
        child.run = self
            .registry(|registry| registry.submit_agent(&child.origin, &request, 1).unwrap())
            .run;
        self.starts(child);
    }

    /// `from` leaves `to` a message. Returns its ID.
    fn writes(&self, from: TerminalId, to: TerminalId, now_unix_ms: u64) -> MessageId {
        let party = |session| Party {
            lineage: Some(Lineage(session)),
            session: Some(session),
            ..Party::user()
        };
        let message = Message {
            id: MessageId::new(),
            from: party(from),
            to: party(to),
            reply_to: None,
            body: "Check it again".into(),
            wait_until_ms: None,
            state: MessageState::Pending,
            created_ms: now_unix_ms,
        };
        self.registry(|registry| registry.post_message(&message).unwrap());
        message.id
    }

    fn starts(&self, child: &mut Child) {
        let provider_key = child.run.id.to_string();
        self.update(child, Update::Started { provider_key }, at(START));
    }

    fn ends(&self, child: &mut Child, state: State, now_unix_ms: u64) {
        let result = ResultSummary::default();
        self.update(child, Update::Finished { state, result }, now_unix_ms);
    }

    fn update(&self, child: &mut Child, update: Update, now_unix_ms: u64) {
        child.run = self.registry(|registry| {
            registry
                .update_agent_run(child.run.id, child.run.revision, update, now_unix_ms)
                .unwrap()
        });
    }

    /// The person writes to the chat.
    fn person_writes(&self) {
        let host = &self.daemon.host;
        let stops = unfinished::stops(host);
        unfinished::wrote(host, self.parent, unfinished::Who::Person, stops);
    }

    /// The messages that wait for `session`, which it now reads.
    fn reads(&self, session: TerminalId) -> Vec<Message> {
        self.registry(|registry| {
            let messages = registry
                .deliverable_to(Lineage(session), at(1_000))
                .unwrap();
            for message in &messages {
                let read = registry.deliver_message(message.id, session, at(START));
                assert!(read.unwrap());
            }
            messages
        })
    }

    /// The lines about agents in the one message that waits for `session`.
    fn news(&self, session: TerminalId) -> Vec<String> {
        let messages = self.reads(session);
        assert_eq!(messages.len(), 1, "{messages:?}");
        assert!(messages[0].from.is_cagents());
        let mut lines = messages[0].body.lines();
        assert_eq!(lines.next(), Some(HEADING));
        lines.map(str::to_owned).collect()
    }
}

fn line(child: &Child, task: &str, happened: &str, command: &str) -> String {
    let id = short(child.run.agent);
    format!("- {id} \"{task}\" {happened}: `cagents agent {command} {id}`")
}

fn request(id: &str, kind: RequestKind) -> chat::Request {
    chat::Request {
        kind,
        id: id.into(),
        title: "Which branch?".into(),
        description: String::new(),
        fields: Vec::new(),
        actions: Vec::new(),
        subject: None,
    }
}

#[test]
fn agents_that_end_together_are_told_of_once_in_one_message() {
    let mut fixture = Fixture::new();
    let mut login = fixture.child("Fix the login", Chat::fixture_ended_remote());
    let mut tests = fixture.child("Check the tests", Chat::fixture_ended_remote());
    fixture.ends(&mut login, State::Succeeded, at(61));
    let pause = Some(Duration::from_millis(PAUSE));
    assert_eq!(fixture.pass(at(61)), pause);
    fixture.ends(&mut tests, State::Failed, at(61) + 2_000);
    assert_eq!(fixture.pass(at(61) + 3_000), pause);
    assert!(fixture.reads(fixture.parent).is_empty());

    fixture.pass(at(61) + 3_000 + PAUSE);
    assert_eq!(
        fixture.news(fixture.parent),
        [
            line(&login, "Fix the login", "finished", "status"),
            line(&tests, "Check the tests", "failed", "status"),
        ]
    );

    fixture.look(63);
    fixture.restart();
    fixture.look(65);
    assert!(fixture.reads(fixture.parent).is_empty());
}

#[test]
fn news_does_not_wait_for_ever_for_more() {
    let mut fixture = Fixture::new();
    let mut told = 0;
    for second in 0..=LONGEST / 1_000 {
        let now = at(61) + second * 1_000;
        // One more ends every four seconds.
        if second % 4 == 0 {
            let task = format!("Do part {second}");
            let mut child = fixture.child(&task, Chat::fixture_ended_remote());
            fixture.ends(&mut child, State::Succeeded, now);
            told += 1;
        }
        assert!(fixture.reads(fixture.parent).is_empty());
        fixture.pass(now);
    }
    assert_eq!(fixture.news(fixture.parent).len(), told);
}

#[test]
fn a_conversation_at_work_is_told_after_its_turn_and_before_whoever_started_it() {
    let mut fixture = Fixture::new();
    let mut middle = fixture.child("Fix the login", Chat::fixture_idle_remote());
    let parent = Lineage(middle.session);
    let mut inner = fixture.agent(
        "Check the tests",
        Origin::Child { parent },
        Chat::fixture_ended_remote(),
    );
    fixture.ends(&mut inner, State::Succeeded, at(61));
    fixture.look(62);
    assert!(fixture.reads(middle.session).is_empty());

    fixture.ends(&mut middle, State::Succeeded, at(63));
    fixture.look(64);
    assert_eq!(
        fixture.news(middle.session),
        [line(&inner, "Check the tests", "finished", "status")]
    );
    // It had something to take up first.
    assert!(fixture.reads(fixture.parent).is_empty());
    fixture.look(65);
    assert_eq!(
        fixture.news(fixture.parent),
        [line(&middle, "Fix the login", "finished", "status")]
    );
}

#[test]
fn what_it_read_itself_is_no_news() {
    let mut fixture = Fixture::new();
    let mut child = fixture.child("Fix the login", Chat::fixture_ended_remote());
    fixture.ends(&mut child, State::Succeeded, at(61));
    fixture.daemon.work.owner_read_end(child.run.id);
    fixture.look(62);
    assert!(fixture.reads(fixture.parent).is_empty());

    // What it gives the agent next is.
    fixture.goes_on(&mut child, "again");
    fixture.ends(&mut child, State::Interrupted, at(63));
    fixture.look(64);
    let cut_off = "was cut off, so its work may be incomplete";
    assert_eq!(
        fixture.news(fixture.parent),
        [line(&child, "Fix the login", cut_off, "status")]
    );
}

#[test]
fn an_answer_to_a_message_sets_nothing_off() {
    let mut fixture = Fixture::new();
    let mut child = fixture.child("Fix the login", Chat::fixture_ended_remote());
    fixture.ends(&mut child, State::Succeeded, at(61));
    fixture.look(62);
    assert_eq!(fixture.news(fixture.parent).len(), 1);

    let key = format!("{MESSAGE_RUN_KEY}{}", MessageId::new());
    fixture.goes_on(&mut child, &key);
    fixture.ends(&mut child, State::Succeeded, at(63));
    fixture.look(64);
    assert!(fixture.reads(fixture.parent).is_empty());
}

#[test]
fn work_its_owner_gives_it_in_a_message_is_told_of() {
    let mut fixture = Fixture::new();
    let mut child = fixture.child("Fix the login", Chat::fixture_ended_remote());
    fixture.ends(&mut child, State::Succeeded, at(61));
    fixture.look(62);
    assert_eq!(fixture.news(fixture.parent).len(), 1);

    let message = fixture.writes(fixture.parent, child.session, at(63));
    assert_eq!(fixture.reads(child.session).len(), 1);
    fixture.goes_on(&mut child, &format!("{MESSAGE_RUN_KEY}{message}"));
    fixture.ends(&mut child, State::Succeeded, at(64));
    fixture.look(65);
    assert_eq!(
        fixture.news(fixture.parent),
        [line(&child, "Fix the login", "finished", "status")]
    );
}

/// A prompt that interrupted its agent runs ahead of older ones, and its end is
/// still the news, however long before theirs it came.
#[test]
fn an_interrupting_prompt_is_the_last_thing_its_agent_was_given() {
    let mut fixture = Fixture::new();
    let mut first = fixture.child("Fix the login", Chat::fixture_ended_remote());
    let given = |fixture: &Fixture, key: &str, next: bool, now_ms: u64| {
        let request = Submit {
            name: None,
            destination: Destination::Existing(first.run.agent),
            prompt: "Check it again".into(),
            idempotency_key: key.into(),
        };
        let run = fixture.registry(|registry| {
            if next {
                registry.submit_agent_next(&first.origin, &request, now_ms)
            } else {
                registry.submit_agent(&first.origin, &request, now_ms)
            }
            .unwrap()
            .run
        });
        Child {
            run,
            session: first.session,
            origin: first.origin.clone(),
        }
    };
    let mut older = given(&fixture, "older", false, at(61));
    let mut correction = given(&fixture, "correction", true, at(62));
    fixture.ends(&mut first, State::Interrupted, at(62));
    fixture.starts(&mut correction);
    fixture.ends(&mut correction, State::Failed, at(63));
    fixture.look(64);
    assert!(fixture.reads(fixture.parent).is_empty());

    fixture.starts(&mut older);
    fixture.ends(&mut older, State::Succeeded, at(63) + 8 * 24 * 60 * 60_000);
    let ended = fixture.registry(|registry| {
        let ended = registry
            .ended_child_runs(at(63) + 7 * 24 * 60 * 60_000)
            .unwrap();
        let last = registry.last_given_run(first.run.agent).unwrap();
        assert_eq!(last, Some(correction.run.id));
        ended
    });
    assert_eq!(
        ended.iter().map(|child| child.run.id).collect::<Vec<_>>(),
        [correction.run.id]
    );
}

/// What it wrote earlier in the run says how far it was, and what it wrote
/// before the run nothing about it.
#[test]
fn an_agent_that_wrote_how_it_ended_is_told_of_only_if_it_failed() {
    let begins = at(START);
    let cases = [
        (at(61), at(61) + 30_000, State::Succeeded, 0),
        (at(61), at(61) + 30_000, State::Failed, 1),
        (at(61), at(61) + 90_000, State::Succeeded, 1),
        (begins - 5_000, begins + 20_000, State::Succeeded, 1),
    ];
    for (writes, ends, state, told) in cases {
        let mut fixture = Fixture::new();
        let mut child = fixture.child("Fix the login", Chat::fixture_ended_remote());
        fixture.writes(child.session, fixture.parent, writes);
        assert_eq!(fixture.reads(fixture.parent).len(), 1);
        fixture.ends(&mut child, state, ends);
        fixture.look(63);
        let read = fixture.reads(fixture.parent).len();
        assert_eq!(read, told, "wrote {writes}, {state:?} {ends}");
    }
}

#[test]
fn a_failure_waits_for_no_other_agent_and_says_how_many_go_on() {
    let mut fixture = Fixture::new();
    let mut login = fixture.child("Fix the login", Chat::fixture_ended_remote());
    let mut tests = fixture.child("Check the tests", Chat::fixture_ended_remote());
    let _docs = fixture.child("Check the docs", Chat::fixture_ended_remote());
    // It left an agent of its own at work.
    let parent = Lineage(login.session);
    fixture.agent(
        "Check the login",
        Origin::Child { parent },
        Chat::fixture_ended_remote(),
    );
    fixture.ends(&mut login, State::Failed, at(61));
    fixture.look(62);
    assert_eq!(
        fixture.news(fixture.parent),
        [
            line(&login, "Fix the login", "failed", "status"),
            "2 more have not finished.".into(),
        ]
    );
    fixture.ends(&mut tests, State::Succeeded, at(63));
    fixture.look(64);
    assert_eq!(
        fixture.news(fixture.parent),
        [
            line(&tests, "Check the tests", "finished", "status"),
            "One more has not finished.".into(),
        ]
    );
}

/// What a Stop kept from being said is told once the person writes, and not
/// because something else starts a turn.
#[test]
fn news_a_stop_caught_waits_until_the_person_writes() {
    let mut fixture = Fixture::new();
    let mut child = fixture.child("Fix the login", Chat::fixture_ended_remote());
    fixture.ends(&mut child, State::Succeeded, at(61));
    fixture.look(62);
    let host = fixture.daemon.host.clone();
    agent_execution::continuation::interrupted(&host, fixture.parent);
    assert!(fixture.reads(fixture.parent).is_empty());

    unfinished::turn_started(&host, fixture.parent, 1);
    fixture.look(63);
    assert!(fixture.reads(fixture.parent).is_empty());

    fixture.person_writes();
    fixture.look(64);
    assert_eq!(
        fixture.news(fixture.parent),
        [line(&child, "Fix the login", "finished", "status")]
    );
    fixture.look(65);
    assert!(fixture.reads(fixture.parent).is_empty());
}

/// Opening a chat again to read it is not writing to it. What the close caught
/// on its way, as at a usage limit, is told with the rest once they write.
#[test]
fn a_conversation_opened_again_hears_nothing_until_the_person_writes() {
    let mut fixture = Fixture::new();
    let mut login = fixture.child("Fix the login", Chat::fixture_ended_remote());
    let mut tests = fixture.child("Check the tests", Chat::fixture_ended_remote());
    fixture.ends(&mut login, State::Succeeded, at(61));
    fixture.look(62);
    agent_execution::continuation::closed_for_good(&fixture.daemon.host, fixture.parent);
    assert!(fixture.reads(fixture.parent).is_empty());

    fixture.ends(&mut tests, State::Failed, at(63));
    fixture.look(64);
    fixture.restart();
    fixture.look(65);
    assert!(fixture.reads(fixture.parent).is_empty());

    fixture.person_writes();
    fixture.look(66);
    assert_eq!(
        fixture.news(fixture.parent),
        [
            line(&login, "Fix the login", "finished", "status"),
            line(&tests, "Check the tests", "failed", "status"),
        ]
    );
}

/// Stopped on a Friday and written to on the Monday, a chat is still told.
#[test]
fn an_end_is_news_for_a_week() {
    for (days, told) in [(3, 1), (8, 0)] {
        let mut fixture = Fixture::new();
        let mut child = fixture.child("Fix the login", Chat::fixture_ended_remote());
        fixture.ends(&mut child, State::Succeeded, at(61));
        agent_execution::continuation::interrupted(&fixture.daemon.host, fixture.parent);
        fixture.look(62);
        assert!(fixture.reads(fixture.parent).is_empty());

        fixture.person_writes();
        fixture.look(62 + days * 24 * 60);
        assert_eq!(fixture.reads(fixture.parent).len(), told, "{days} days");
    }
}

#[test]
fn a_message_is_not_given_once_its_conversation_read_all_of_it() {
    let mut fixture = Fixture::new();
    let mut login = fixture.child("Fix the login", Chat::fixture_ended_remote());
    let mut tests = fixture.child("Check the tests", Chat::fixture_ended_remote());
    fixture.ends(&mut login, State::Succeeded, at(61));
    fixture.ends(&mut tests, State::Succeeded, at(61));
    fixture.look(62);
    let message = fixture.registry(|registry| {
        let waiting = registry.deliverable_to(Lineage(fixture.parent), at(63));
        waiting.unwrap()[0].id
    });
    let work = &fixture.daemon.work;
    work.owner_read_end(login.run.id);
    assert!(!work.news_is_read(message));
    work.owner_read_end(tests.run.id);
    assert!(work.news_is_read(message));
}

#[test]
fn an_agent_stopped_on_purpose_is_no_news_but_one_an_update_stopped_is() {
    let mut fixture = Fixture::new();
    let mut stopped = fixture.child("Fix the login", Chat::fixture_ended_remote());
    let mut updated = fixture.child("Check the tests", Chat::fixture_ended_remote());
    fixture.ends(&mut stopped, State::Cancelled, at(61));
    let result = ResultSummary {
        diagnostic: Some("Stopped by a cagents update, which could not continue it".into()),
        ..ResultSummary::default()
    };
    let state = State::Cancelled;
    fixture.update(&mut updated, Update::Finished { state, result }, at(61));
    fixture.look(62);
    let cut_off = "was cut off, so its work may be incomplete";
    assert_eq!(
        fixture.news(fixture.parent),
        [line(&updated, "Check the tests", cut_off, "status")]
    );
}

#[test]
fn what_ended_before_this_was_there_is_no_news() {
    let mut fixture = Fixture::new();
    let mut child = fixture.child("Fix the login", Chat::fixture_ended_remote());
    fixture.ends(&mut child, State::Succeeded, at(START) - 1);
    fixture.look(62);
    assert!(fixture.reads(fixture.parent).is_empty());
}

#[test]
fn a_conversation_the_person_stopped_closed_or_saw_fail_is_not_woken() {
    type End = fn(&Fixture);
    let ends: [End; 3] = [
        |fixture| {
            agent_execution::continuation::interrupted(&fixture.daemon.host, fixture.parent);
        },
        |fixture| fixture.daemon.close(fixture.parent),
        |fixture| {
            let host = &fixture.daemon.host;
            let session = host.lock().unwrap().chats[&fixture.parent].current_session();
            unfinished::failed(host, &session);
        },
    ];
    for end in ends {
        let mut fixture = Fixture::new();
        let mut child = fixture.child("Fix the login", Chat::fixture_ended_remote());
        fixture.ends(&mut child, State::Succeeded, at(61));
        end(&fixture);
        fixture.look(62);
        assert!(fixture.reads(fixture.parent).is_empty());
    }
}

/// The mailbox keeps the message until the conversation can go on.
#[test]
fn a_conversation_at_a_usage_limit_is_told() {
    let failures = [
        ("Claude AI usage limit reached", 1),
        ("API Error: 500 Internal server error", 0),
    ];
    for (failure, told) in failures {
        let mut fixture = Fixture::with(Chat::fixture_refused_remote(failure));
        let host = fixture.daemon.host.clone();
        let session = host.lock().unwrap().chats[&fixture.parent].current_session();
        unfinished::failed(&host, &session);
        let mut child = fixture.child("Fix the login", Chat::fixture_ended_remote());
        fixture.ends(&mut child, State::Succeeded, at(61));
        fixture.look(62);
        assert_eq!(fixture.reads(fixture.parent).len(), told, "{failure}");
    }
}

impl Fixture {
    fn chat(&self) -> (Chat, uuid::Uuid) {
        let host = self.daemon.host.lock().unwrap();
        let stream = host.chats[&self.parent].stream();
        (stream.handle.clone(), stream.execution_instance)
    }

    /// `ends` came in the chat's background, as its process announces.
    fn background_ends(&self, ends: &[crate::agent::background::End], subagents_work: bool) {
        let (chat, execution) = self.chat();
        chat.fixture_background_ends(ends.to_vec(), subagents_work);
        self.daemon
            .work
            .left_running_changed(self.parent, execution, &chat);
    }

    /// Another process carries the chat on, which knows of nothing that ended.
    fn opens_again(&self) {
        let host = self.daemon.host.lock().unwrap();
        let mut stream = host.chats[&self.parent].stream();
        stream.handle = Chat::fixture_idle_remote();
        stream.execution_instance = uuid::Uuid::new_v4();
    }

    /// The one message that waits for the chat, by its lines.
    fn told(&self) -> Vec<String> {
        let messages = self.reads(self.parent);
        assert_eq!(messages.len(), 1, "{messages:?}");
        messages[0].body.lines().map(str::to_owned).collect()
    }
}

fn build(minute: u64) -> crate::agent::background::End {
    crate::agent::background::End {
        id: "build".into(),
        subagent: false,
        label: "make all".into(),
        failed: true,
        at: at(minute),
    }
}

const BUILD_FAILED: &str = "- Command \"make all\" failed";
const OUTPUT_LOST: &str =
    "This chat's process was replaced since, and output from before that is lost.";

/// The daemon stops an idle provider whose cache has expired at any moment,
/// also between an end and the message about it.
#[test]
fn a_provider_retired_right_after_a_build_ends_loses_nothing() {
    for looked in [false, true] {
        let mut fixture = Fixture::new();
        fixture.background_ends(&[build(61)], false);
        if looked {
            fixture.pass(at(61) + 1_000);
        }
        fixture.chat().0.fixture_stop_idle(true);
        fixture.look(62);
        assert_eq!(
            fixture.told(),
            [OWN_HEADING, BUILD_FAILED, OUTPUT_LOST],
            "{looked}"
        );
        fixture.opens_again();
        fixture.look(63);
        fixture.restart();
        fixture.look(65);
        assert!(fixture.reads(fixture.parent).is_empty());
    }
}

#[test]
fn a_build_that_ends_after_a_stop_is_told_of_once_the_person_writes() {
    let mut fixture = Fixture::new();
    agent_execution::continuation::interrupted(&fixture.daemon.host, fixture.parent);
    fixture.background_ends(&[build(61)], false);
    fixture.look(62);
    fixture.chat().0.fixture_stop_idle(true);
    fixture.look(100);
    fixture.restart();
    fixture.look(101);
    assert!(fixture.reads(fixture.parent).is_empty());

    fixture.opens_again();
    fixture.person_writes();
    fixture.look(102);
    assert_eq!(fixture.told(), [OWN_HEADING, BUILD_FAILED, OUTPUT_LOST]);
    fixture.look(103);
    assert!(fixture.reads(fixture.parent).is_empty());
}

/// A chat the daemon stopped to make room starts again only when somebody
/// opens it, and hears of the end then.
#[test]
fn a_chat_stopped_to_make_room_is_told_once_it_is_opened_again() {
    let mut fixture = Fixture::new();
    fixture.background_ends(&[build(61)], false);
    fixture.chat().0.fixture_stop_idle(false);
    fixture.look(62);
    fixture.restart();
    fixture.look(64);
    assert!(fixture.reads(fixture.parent).is_empty());

    fixture.opens_again();
    fixture.look(65);
    assert_eq!(fixture.told(), [OWN_HEADING, BUILD_FAILED, OUTPUT_LOST]);
}

/// What a turn read before the message about it was due isn't told.
#[test]
fn an_end_a_turn_read_first_is_no_news() {
    let mut fixture = Fixture::new();
    fixture.background_ends(&[build(61)], false);
    fixture.pass(at(61));
    fixture.background_ends(&[], false);
    fixture.look(62);
    fixture.chat().0.fixture_stop_idle(true);
    fixture.look(63);
    assert!(fixture.reads(fixture.parent).is_empty());
}

/// What finished waits until the subagents still at work are done, and what
/// failed doesn't.
#[test]
fn only_a_failure_is_told_of_while_a_subagent_still_works() {
    for failed in [true, false] {
        let mut fixture = Fixture::new();
        let review = crate::agent::background::End {
            id: "review".into(),
            subagent: true,
            label: "Arendt".into(),
            failed,
            at: at(61),
        };
        fixture.background_ends(std::slice::from_ref(&review), true);
        fixture.look(62);
        let messages = fixture.reads(fixture.parent).len();
        assert_eq!(messages, usize::from(failed));
        fixture.background_ends(&[review], false);
        fixture.look(63);
        let messages = messages + fixture.reads(fixture.parent).len();
        assert_eq!(messages, 1, "{failed}");
    }
}

/// A provider that lists an end again, as after a restart, repeats nothing.
#[test]
fn what_it_left_running_itself_is_told_of_once() {
    let end = |id: &str, subagent, failed, minute| crate::agent::background::End {
        id: id.into(),
        subagent,
        label: format!("run \"{id}\""),
        failed,
        at: at(minute),
    };
    let ends = vec![
        end("before", false, false, START - 1),
        end("build", false, true, 61),
        end("review", true, false, 61),
    ];
    let mut fixture = Fixture::with(Chat::fixture_ends_remote(ends));
    fixture.look(62);
    let messages = fixture.reads(fixture.parent);
    assert_eq!(messages.len(), 1, "{messages:?}");
    assert!(messages[0].from.is_cagents());
    assert_eq!(
        messages[0].body.lines().collect::<Vec<_>>(),
        [
            OWN_HEADING,
            "- Command \"run 'build'\" failed",
            "- Subagent \"run 'review'\" finished",
            "Read a command's output from its session.",
            "A subagent's report is in this conversation.",
        ]
    );
    fixture.look(63);
    fixture.restart();
    fixture.look(65);
    assert!(fixture.reads(fixture.parent).is_empty());
}

/// A wait that outlives the turn it began in reads the agent's end with nobody
/// there to hear it. The wait's own end is what brings the chat back.
#[test]
fn a_wait_left_running_wakes_the_chat_though_it_read_the_end() {
    let wait = crate::agent::background::End {
        id: "wait".into(),
        subagent: false,
        label: "cagents agent wait 1a2b3c4d".into(),
        failed: false,
        at: at(61),
    };
    let mut fixture = Fixture::with(Chat::fixture_ends_remote(vec![wait]));
    let mut child = fixture.child("Fix the login", Chat::fixture_ended_remote());
    fixture.ends(&mut child, State::Succeeded, at(61));
    fixture.daemon.work.owner_read_end(child.run.id);
    fixture.look(62);
    let messages = fixture.reads(fixture.parent);
    assert_eq!(messages.len(), 1, "{messages:?}");
    assert_eq!(
        messages[0].body.lines().collect::<Vec<_>>(),
        [
            OWN_HEADING,
            "- Command \"cagents agent wait 1a2b3c4d\" finished",
            "Read a command's output from its session.",
        ]
    );
    fixture.look(63);
    assert!(fixture.reads(fixture.parent).is_empty());
}

#[test]
fn a_question_is_told_of_but_not_an_approval_it_may_not_give() {
    let mut fixture = Fixture::new();
    let asks = |requests| Chat::fixture_asking_remote(requests);
    let questions = vec![
        request("1", RequestKind::Question),
        request("2", RequestKind::Question),
    ];
    let mut login = fixture.child("Fix the login", asks(questions.clone()));
    let approval = vec![request("1", RequestKind::Approval)];
    let mut tests = fixture.child("Check the tests", asks(approval));
    let mut read = fixture.child("Check the docs", asks(questions.clone()));
    for child in [&mut login, &mut tests, &mut read] {
        fixture.update(child, Update::Waiting, at(61));
    }
    let work = &fixture.daemon.work;
    work.owner_read_requests(read.run.id, &questions);
    fixture.look(62);
    assert_eq!(
        fixture.news(fixture.parent),
        [
            line(&login, "Fix the login", "asks something", "requests"),
            "2 more have not finished.".into(),
        ]
    );
    fixture.look(63);
    assert!(fixture.reads(fixture.parent).is_empty());
}

#[test]
fn a_message_cut_short_by_a_restart_is_sent_once() {
    for posted in [false, true] {
        let mut fixture = Fixture::new();
        let mut child = fixture.child("Fix the login", Chat::fixture_ended_remote());
        fixture.ends(&mut child, State::Succeeded, at(61));
        let parent = Lineage(fixture.parent);
        let agent = fixture.registry(|registry| registry.agent(child.run.agent).unwrap());
        let news = [News {
            key: end_key(child.run.id),
            subject: Subject::Agent(Box::new(agent)),
            outcome: Outcome::Finished,
            ran_unix_ms: child.run.finished_ms.map(|ended| at(START)..=ended),
        }];
        let telling = Telling {
            message: MessageId::new(),
            parent,
            news: BTreeSet::from([news[0].key.clone()]),
            at_unix_ms: at(61),
        };
        let work = &fixture.daemon.work;
        assert_eq!(
            work.store(|store| store.begin_telling(&telling)),
            Some(true)
        );
        if posted {
            fixture.registry(|registry| {
                let message = Message {
                    id: telling.message,
                    from: Party::cagents(),
                    to: Party {
                        lineage: Some(parent),
                        ..Party::user()
                    },
                    reply_to: None,
                    body: body(
                        registry,
                        &Batch {
                            news: &news,
                            unfinished: 0,
                            running: 0,
                        },
                    )
                    .unwrap(),
                    wait_until_ms: None,
                    state: MessageState::Pending,
                    created_ms: at(61),
                };
                registry.keep_relayed_message(&message).unwrap();
            });
        }
        fixture.restart();
        fixture.look(62);
        assert_eq!(
            fixture.news(fixture.parent),
            [line(&child, "Fix the login", "finished", "status")]
        );
        fixture.look(63);
        assert!(fixture.reads(fixture.parent).is_empty());
    }
}
