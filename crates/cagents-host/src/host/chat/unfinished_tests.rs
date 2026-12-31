//! What the daemon's own events leave in the record of unfinished chats.
use super::tests::{
    attached_command, completion_wake_host, completion_wake_record, direct_completion_actor,
};
use super::*;
use crate::{
    agent::{
        ActivityState,
        standing::{Failure, Standing},
    },
    chat::Command,
    host::unfinished::Handle as Unfinished,
};
use std::sync::Mutex;

/// Waits, as on an approval, until its next line, then ends.
const AT_WORK: &str = "printf '{}\\n'; IFS= read -r line";

struct Fixture {
    host: SharedHost,
    id: TerminalId,
    handle: Handle,
    unfinished: Unfinished,
    writer: Option<crate::host::unfinished::Writer>,
    directory: tempfile::TempDir,
}

fn wait_until(mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !ready() {
        assert!(Instant::now() < deadline, "the fixture did not advance");
        thread::sleep(Duration::from_millis(5));
    }
}

impl Fixture {
    fn at_work() -> Self {
        Self::at_work_noticing(|| {})
    }

    /// As [`Self::at_work`], doing `noticed` before the daemon hears of anything
    /// its provider does.
    fn at_work_noticing(noticed: impl Fn() + Send + Sync + 'static) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let host = completion_wake_host();
        let (unfinished, writer) = Unfinished::at(&directory.path().join("chats.sqlite3")).unwrap();
        host.services().set_unfinished(Some(unfinished.clone()));
        let id = TerminalId::new();
        let weak = Arc::downgrade(&host);
        let (handle, launch) = direct_completion_actor(AT_WORK, directory.path(), move |update| {
            noticed();
            changed(&weak, id, update);
        });
        completion_wake_record(&host, id, uuid::Uuid::new_v4(), handle.clone(), launch);
        wait_until(|| handle.activity() == ActivityState::Waiting);
        // The provider may have said so before the daemon listed the chat.
        host.lock().unwrap().chat_added(id);
        Self {
            host,
            id,
            handle,
            unfinished,
            writer: Some(writer),
            directory,
        }
    }

    fn left(&self) -> Vec<(TerminalId, String)> {
        self.unfinished
            .chats(&self.host)
            .into_iter()
            .map(|chat| (chat.session, chat.fact.words))
            .collect()
    }
}

#[test]
fn a_provider_that_ends_at_work_leaves_its_chat_crashed() {
    let fixture = Fixture::at_work();
    assert_eq!(fixture.left(), []);
    fixture.handle.command(Command::Refresh).unwrap();
    let crashed = [(fixture.id, "crashed".to_owned())];
    wait_until(|| fixture.left() == crashed);
    let removed = fixture.host.lock().unwrap().remove_chat(fixture.id);
    drop(removed);
    assert_eq!(fixture.left(), crashed);
}

/// A chat that moved between accounts leaves nothing it was asked or said in
/// the sessions it had before, unless one of them is still running.
#[test]
fn a_closed_chat_takes_the_lines_of_its_earlier_sessions_with_it() {
    let fixture = Fixture::at_work();
    let mut registry =
        crate::host::model::Registry::at(&fixture.directory.path().join("model.sqlite3")).unwrap();
    let (first, second, last) = (TerminalId::new(), TerminalId::new(), TerminalId::new());
    let (apart, resumed) = (TerminalId::new(), TerminalId::new());
    for (next, before) in [(second, first), (last, second), (resumed, fixture.id)] {
        drop(registry.succeed(next, before, None, |_| false).unwrap());
    }
    fixture
        .host
        .services()
        .set_execution_registry(Some(Arc::new(crate::host::model::RegistryMutex::new(
            "registry", registry,
        ))));
    let latest = chat::latest::Latest {
        asked: "Rank the results".into(),
        said: "Recency wins.".into(),
        started_at: Some(1),
        finished_at: Some(2),
    };
    for id in [first, second, last, apart, resumed, fixture.id] {
        fixture.unfinished.latest(id, &latest);
    }
    let kept = || {
        let reply = fixture.unfinished.latest_since(Default::default());
        let mut ids: Vec<_> = reply.chats.iter().map(|chat| chat.session).collect();
        ids.sort_unstable();
        ids
    };
    let sorted = |mut ids: Vec<TerminalId>| {
        ids.sort_unstable();
        ids
    };

    crate::host::unfinished::closed(&fixture.host, last);
    assert_eq!(kept(), sorted(vec![apart, resumed, fixture.id]));
    crate::host::unfinished::closed(&fixture.host, resumed);
    assert_eq!(kept(), sorted(vec![apart, fixture.id]), "one still runs");
}

/// A chat whose provider runs in a helper process, as a script tells it. No
/// window shows it, so only what the helper reports is known of it.
struct Helped {
    host: SharedHost,
    source: Session,
    handle: Handle,
    helper: chat::runtime::ScriptedHelper,
    unfinished: Unfinished,
    writer: Option<crate::host::unfinished::Writer>,
    directory: tempfile::TempDir,
}

type Script = chat::runtime::Script;

impl Helped {
    fn new() -> Self {
        let host = completion_wake_host();
        let source = Session {
            id: TerminalId::new(),
            launch: chat::Launch {
                provider: Provider::Claude,
                recipe: crate::model::LaunchRecipe::shell("/".into()).unwrap(),
                session_id: None,
                draft_model: None,
            },
            proof: Some(host.lock().unwrap().proof().clone()),
            terminal: None,
            owned_codex_listener: None,
            native_continuity: chat::NativeContinuity::RetainedClaudeActor { protocol: 2 },
        };
        Self::attached(host, source, tempfile::tempdir().unwrap(), false, |_| {})
    }

    /// What `host` knows of the chat once it is attached to a helper that
    /// was `already` so.
    fn attached(
        host: SharedHost,
        source: Session,
        directory: tempfile::TempDir,
        reattached: bool,
        already: impl FnOnce(&mut Script),
    ) -> Self {
        let (weak, id) = (Arc::downgrade(&host), source.id);
        let (handle, helper) = Handle::fixture_scripted_notifying(
            &source,
            Err("fixture has no account".into()),
            move |update| changed(&weak, id, update),
        );
        already(&mut helper.script.lock().unwrap());
        handle.refresh_retained_state().unwrap();
        let (unfinished, writer) = Unfinished::at(&directory.path().join("chats.sqlite3")).unwrap();
        host.services().set_unfinished(Some(unfinished.clone()));
        let instance = handle.actor_identity().unwrap().instance;
        completion_wake_record(&host, id, instance, handle.clone(), source.launch.clone());
        if reattached {
            host.lock().unwrap().chat_reattached(id);
        } else {
            host.lock().unwrap().chat_added(id);
        }
        Self {
            host,
            source,
            handle,
            helper,
            unfinished,
            writer: Some(writer),
            directory,
        }
    }

    /// The daemon's next read of the helper finds it so.
    fn reports(&self, change: impl FnOnce(&mut Script)) {
        change(&mut self.helper.script.lock().unwrap());
        self.handle.refresh_retained_state().unwrap();
    }

    fn works(&self) {
        self.reports(|script| script.activity = Some(ActivityState::Working));
        assert_eq!(self.left(), []);
    }

    /// The daemon goes without a word, and the next one finds the helper
    /// `already` so.
    fn restarts(mut self, already: impl FnOnce(&mut Script)) -> Self {
        let host = completion_wake_host();
        self.unfinished.exiting();
        drop(self.writer.take());
        self.source.proof = Some(host.lock().unwrap().proof().clone());
        let next = Self::attached(host, self.source, self.directory, true, already);
        crate::host::unfinished::restored(&next.host);
        next
    }

    /// What the daemon says the agent is doing.
    fn standing(&self) -> Standing {
        let standings = crate::host::agent_execution::standings(&self.host);
        let [(id, standing)] = standings[..] else {
            panic!("one agent is hosted: {standings:?}");
        };
        assert_eq!(id, self.source.id);
        standing
    }

    fn left(&self) -> Vec<(String, Option<String>)> {
        self.unfinished
            .chats(&self.host)
            .into_iter()
            .map(|chat| (chat.fact.words, chat.fact.detail))
            .collect()
    }
}

fn crashed(detail: Option<&str>) -> [(String, Option<String>); 1] {
    [("crashed".to_owned(), detail.map(str::to_owned))]
}

/// Every listing the daemon serves tells one status of an agent whose build
/// runs on after its turn, and names the build, until its provider says the
/// build is gone. It lost nothing meanwhile, so nothing is marked.
#[test]
fn a_command_left_running_is_listed_until_its_provider_drops_it() {
    use crate::{
        agent::background::{Background, Task, Tasks},
        host::agent_execution,
    };
    let chat = Helped::new();
    let listed = || {
        let live = agent_execution::live_sessions(&chat.host);
        assert_eq!(live.len(), 1);
        let state = live[0].state;
        let background = live[0].background.as_ref();
        let says = background.map(|left| left.sentence(state, 0));
        (state, says, live[0].holds_work())
    };
    chat.works();
    assert_eq!(listed(), (ActivityState::Working, None, true));
    chat.reports(|script| {
        script.activity = Some(ActivityState::Idle);
        script.background = Some(Background {
            tasks: Tasks::new([Task::new(None, "cargo build", true)]),
            ..Default::default()
        });
    });
    assert_eq!(
        listed(),
        (
            ActivityState::LeftRunning,
            Some("A background command is still running: cargo build".into()),
            false
        )
    );
    let tally = agent_execution::tally(&chat.host);
    assert_eq!(tally, crate::tray::AgentTally::default());
    chat.reports(|script| script.background = None);
    assert_eq!(listed(), (ActivityState::Idle, None, false));
    assert_eq!(chat.left(), []);
}

/// A helper from before it recorded what its provider was doing at the end
/// leaves what the daemon last heard.
#[test]
fn a_provider_that_ends_in_its_helper_unwatched_leaves_what_it_was_doing() {
    let left = |activity, commands: &[&str]| {
        let chat = Helped::new();
        chat.reports(|script| {
            script.activity = Some(activity);
            script.background_commands = commands.iter().map(|&c| c.to_owned()).collect();
        });
        assert_eq!(chat.left(), []);
        chat.reports(|script| {
            script.exited = true;
            script.background_commands.clear();
        });
        chat.left()
    };
    assert_eq!(left(ActivityState::Working, &[]), crashed(None));
    assert_eq!(
        left(ActivityState::Idle, &["Run host tests"]),
        [(
            "cut off".to_owned(),
            Some("1 command was still running: Run host tests".to_owned())
        )]
    );
    assert_eq!(left(ActivityState::Idle, &[]), []);
}

/// A provider that has not come up reports itself idle, and one nobody can
/// reach reports nothing.
#[test]
fn an_agent_is_idle_only_once_its_provider_is_up_and_says_so() {
    let chat = Helped::new();
    assert_eq!(chat.standing(), Standing::Idle);
    chat.reports(|script| script.starting = true);
    assert_eq!(chat.standing(), Standing::Starting);
    chat.reports(|script| script.failure = Some("It could not sign in".into()));
    assert_eq!(chat.standing(), Standing::Failed(Failure::Failed));

    let chat = Helped::new();
    chat.handle.fixture_lose_helper();
    assert_eq!(chat.standing(), Standing::NotConnected);

    let chat = Helped::new();
    chat.works();
    assert_eq!(chat.standing(), Standing::Working);
    chat.handle.fixture_lose_helper();
    assert_eq!(chat.standing(), Standing::Failed(Failure::Crashed));
}

/// The tray counts an agent as its row does: one a usage limit stopped is out
/// of usage, though a subagent of its works on.
#[test]
fn the_tray_does_not_count_an_agent_out_of_usage_as_working() {
    use crate::tray::AgentTally;
    let chat = Helped::new();
    let tally = || crate::host::agent_execution::tally(&chat.host);
    chat.works();
    let working = AgentTally {
        working: 1,
        ..AgentTally::default()
    };
    assert_eq!(tally(), working);
    chat.reports(|script| {
        script.failure = Some("You've hit your weekly limit · resets Nov 8, 8am".into());
    });
    assert_eq!(chat.standing(), Standing::Limited);
    let limited = AgentTally {
        limited: 1,
        ..AgentTally::default()
    };
    assert_eq!(tally(), limited);
    chat.reports(|script| script.activity = Some(ActivityState::Question));
    let waiting = AgentTally {
        waiting: 1,
        ..AgentTally::default()
    };
    assert_eq!(tally(), waiting, "the user can still answer");
    chat.reports(|script| {
        script.activity = Some(ActivityState::Working);
        script.failure = None;
    });
    assert_eq!(tally(), working);
}

/// What its provider said of a failure stays after the person settled it.
#[test]
fn a_settled_failure_leaves_an_agent_idle() {
    let chat = Helped::new();
    chat.reports(|script| {
        script.turn = 1;
        script.failure = Some("The provider refused the request".into());
    });
    crate::host::unfinished::failed(&chat.host, &chat.source);
    assert_eq!(chat.standing(), Standing::Failed(Failure::Failed));
    chat.unfinished.serve(
        &chat.host,
        chat::unfinished::Request::Settle(vec![chat.source.id]),
    );
    assert_eq!(chat.standing(), Standing::Idle);
}

#[test]
fn an_agent_is_stopping_only_while_its_stopped_turn_runs() {
    let chat = Helped::new();
    chat.reports(|script| {
        script.activity = Some(ActivityState::Working);
        script.busy = true;
        script.turn = 4;
    });
    assert_eq!(chat.standing(), Standing::Working);
    crate::host::unfinished::stopping(&chat.host, Some(chat.source.id), &chat.handle, || Ok(()))
        .unwrap();
    assert_eq!(chat.standing(), Standing::Stopping);
    // A subagent of its works on.
    chat.reports(|script| script.busy = false);
    assert_eq!(chat.standing(), Standing::Working);
    chat.reports(|script| {
        script.busy = true;
        script.turn = 5;
    });
    assert_eq!(chat.standing(), Standing::Working);
}

/// A phone reads the list again only when told to, and a subagent that works
/// on keeps the activity as it was.
#[test]
fn a_phone_is_told_when_a_stop_is_asked_and_when_the_stopped_turn_ends() {
    use crate::terminal_ipc::MobileWatch;
    let chat = Helped::new();
    chat.reports(|script| {
        script.activity = Some(ActivityState::Working);
        script.busy = true;
        script.turn = 4;
    });
    let _phone = chat.host.lock().unwrap().register_client(1);
    chat.host.watch_mobile(1, MobileWatch::Sessions).unwrap();
    let read = || {
        chat.host
            .watchers()
            .mobile_snapshot_started(1, MobileWatch::Sessions)
    };
    let told = || chat.host.watchers().mobile_pending(1);
    read();
    assert!(!told());
    crate::host::unfinished::stopping(&chat.host, Some(chat.source.id), &chat.handle, || Ok(()))
        .unwrap();
    assert!(told());
    read();
    chat.reports(|script| {
        script.busy = false;
        script.prompts += 1;
    });
    assert!(told());
    assert_eq!(chat.standing(), Standing::Working);
}

/// Whatever its provider does meanwhile, which is all that closing it could
/// lose.
#[test]
fn an_agent_waits_for_the_person_until_its_saved_request_is_decided() {
    use crate::{
        agent_execution::{Authority, Lineage, permission::Ceiling},
        commands::{Accepts, Accounts, Change, Definition, Request, Session, Variant},
        host::{agent_execution, commands, notifications},
        terminal_ipc::MobileWatch,
    };
    let chat = Helped::new();
    let registry =
        crate::host::model::Registry::at(&chat.directory.path().join("model.sqlite3")).unwrap();
    let registry = Arc::new(crate::host::model::RegistryMutex::new("registry", registry));
    chat.host
        .services()
        .set_execution_registry(Some(registry.clone()));
    let _phone = chat.host.lock().unwrap().register_client(1);
    chat.host.watch_mobile(1, MobileWatch::Sessions).unwrap();
    let read = || {
        chat.host
            .watchers()
            .mobile_snapshot_started(1, MobileWatch::Sessions)
    };
    let told = || chat.host.watchers().mobile_pending(1);
    for activity in [ActivityState::Idle, ActivityState::Working] {
        chat.reports(|script| {
            script.activity = Some(activity);
            script.busy = activity == ActivityState::Working;
        });
        let before = chat.standing();
        read();
        assert!(!told());

        let proposal = registry
            .lock()
            .unwrap()
            .propose_command(
                uuid::Uuid::new_v4(),
                Lineage(chat.source.id),
                "Agent".into(),
                Change::Create,
                Definition {
                    name: "Release notes".into(),
                    description: String::new(),
                    accepts: Accepts::Nothing,
                    prompt: "Write the release notes".into(),
                    input_label: None,
                    variants: vec![Variant {
                        provider: Provider::Claude,
                        model: None,
                        reasoning_effort: None,
                        permission_mode: None,
                    }],
                    accounts: Accounts::Auto,
                    session: Session::Background,
                },
                &Ceiling::unknown(),
                1,
            )
            .unwrap();
        notifications::saved_request_waits(&chat.host, chat.source.id);
        assert!(told());
        assert_eq!(chat.standing(), Standing::Approval);
        let live = agent_execution::live_sessions(&chat.host);
        assert_eq!(
            (live[0].state, live[0].holds_work()),
            (activity, activity == ActivityState::Working)
        );

        read();
        assert!(!told());
        commands::manage(
            &chat.host,
            &Authority::default(),
            Request::ResolveProposal {
                id: proposal.id,
                revision: proposal.revision,
                approved: false,
            },
        )
        .unwrap();
        assert!(told());
        assert_eq!(chat.standing(), before);
    }
}

/// A confirmation to stop the daemon can name what would be lost.
#[test]
fn the_daemon_names_the_commands_its_chats_have_running() {
    let chat = Helped::new();
    let running = || chat.host.lock().unwrap().running_commands();
    assert_eq!(running(), []);
    chat.reports(|script| script.background_commands = vec!["Run host tests".into()]);
    let [of_chat] = &running()[..] else {
        panic!("one chat has a command running");
    };
    assert_eq!(of_chat.commands, ["Run host tests"]);
    chat.reports(|script| {
        script.exited = true;
        script.background_commands.clear();
    });
    assert_eq!(running(), []);
}

/// Taking a provider down first settles its turn, which the daemon can read
/// before it reads the end.
#[test]
fn a_run_being_taken_down_is_not_a_run_that_finished() {
    let chat = Helped::new();
    chat.works();
    chat.reports(|script| {
        script.worked_at_exit = Some(true);
        script.activity = Some(ActivityState::Idle);
    });
    assert_eq!(chat.left(), []);
    chat.reports(|script| script.exited = true);
    assert_eq!(chat.left(), crashed(None));
}

/// One read can find both the last thing the provider did and its end.
#[test]
fn what_a_provider_did_last_counts_though_only_its_end_is_read() {
    let chat = Helped::new();
    chat.works();
    chat.reports(|script| {
        script.worked_at_exit = Some(false);
        script.exited = true;
    });
    assert_eq!(chat.left(), []);

    let chat = Helped::new();
    chat.works();
    chat.reports(|script| {
        script.worked_at_exit = Some(true);
        script.background_commands = vec!["Run host tests".into()];
        script.exited = true;
    });
    assert_eq!(
        chat.left(),
        crashed(Some("1 command was still running: Run host tests"))
    );
}

#[test]
fn a_helper_that_dies_at_work_leaves_its_chat_crashed() {
    let chat = Helped::new();
    chat.works();
    chat.handle.fixture_lose_helper();
    assert_eq!(chat.left(), crashed(None));

    let chat = Helped::new();
    chat.handle.fixture_lose_helper();
    assert_eq!(chat.left(), []);
}

/// Nothing of the provider is left to ask, so its record says how it ended,
/// also once its process is forgotten, as after a restart of the daemon.
#[test]
fn a_crashed_agent_is_called_so_once_nothing_of_it_runs() {
    let chat = Helped::new();
    chat.works();
    chat.reports(|script| script.exited = true);
    assert_eq!(chat.standing(), Standing::Failed(Failure::Crashed));
    let removed = chat.host.lock().unwrap().remove_chat(chat.source.id);
    drop(removed);
    assert_eq!(chat.standing(), Standing::Failed(Failure::Crashed));
    // Work lists the agents that run, and is told of no other.
    let live = crate::host::agent_execution::live_sessions(&chat.host);
    let judged = crate::host::agent_execution::standings_of(&chat.host, &live);
    assert_eq!(judged, []);
    chat.unfinished.serve(
        &chat.host,
        chat::unfinished::Request::Settle(vec![chat.source.id]),
    );
    assert_eq!(crate::host::agent_execution::standings(&chat.host), []);
}

/// A provider that outlived the daemon says how it ended meanwhile, if it did.
#[test]
fn a_run_that_ended_between_daemons_is_told_by_its_helper() {
    let after = |already: fn(&mut Script)| {
        let chat = Helped::new();
        chat.works();
        chat.restarts(already).left()
    };
    assert_eq!(
        after(|script| script.activity = Some(ActivityState::Working)),
        []
    );
    assert_eq!(
        after(|script| {
            script.worked_at_exit = Some(false);
            script.exited = true;
        }),
        []
    );
    assert_eq!(
        after(|script| {
            script.worked_at_exit = Some(true);
            script.exited = true;
        }),
        crashed(None)
    );
}

/// A chat stopped before a daemon restart stays stopping for that exact turn
/// while its helper winds down or after it exited, without swallowing failures
/// from refused stops or later unstopped turns on a halted chat.
#[test]
fn a_stopped_chat_stays_stopping_and_unfailed_across_a_daemon_restart() {
    use crate::host::unfinished::{self, Who, tests::on_disk};

    let stopped_before_restart = |commands: &[&str]| {
        let chat = Helped::new();
        chat.reports(|script| {
            script.activity = Some(ActivityState::Working);
            script.busy = true;
            script.turn = 4;
            script.background_commands = commands.iter().map(|&c| c.to_owned()).collect();
        });
        unfinished::interrupted(&chat.host, chat.source.id, Who::Person);
        unfinished::stopping(&chat.host, Some(chat.source.id), &chat.handle, || Ok(())).unwrap();
        assert_eq!(chat.standing(), Standing::Stopping);
        chat
    };

    // Still winding down on reattach: initialized as stopping, nothing on disk,
    // turn failure suppressed, and exit leaves nothing crashed.
    let chat = stopped_before_restart(&[]).restarts(|script| {
        script.activity = Some(ActivityState::Working);
        script.busy = true;
        script.turn = 4;
    });
    assert_eq!(chat.standing(), Standing::Stopping);
    assert_eq!(chat.left(), []);
    chat.unfinished.keep();
    assert_eq!(
        on_disk(&chat.directory.path().join("chats.sqlite3"), "unfinished"),
        0
    );
    unfinished::failed(&chat.host, &chat.source);
    assert_eq!(chat.left(), []);
    chat.reports(|script| {
        script.worked_at_exit = Some(true);
        script.exited = true;
    });
    assert_eq!(chat.left(), []);

    // Already idle on reattach: late turn failure of turn 4 is suppressed, a
    // next turn starting `Working` before `turn_started(5)` is not marked
    // stopping, and turn 5 can fail.
    let chat = stopped_before_restart(&[]).restarts(|script| {
        script.activity = Some(ActivityState::Idle);
        script.turn = 4;
    });
    unfinished::failed(&chat.host, &chat.source);
    assert_eq!(chat.left(), []);
    unfinished::turn_started(&chat.host, chat.source.id, 5);
    unfinished::failed(&chat.host, &chat.source);
    assert_eq!(chat.left(), [("failed".to_owned(), None)]);

    let chat = stopped_before_restart(&[]).restarts(|script| {
        script.activity = Some(ActivityState::Idle);
        script.turn = 4;
    });
    chat.reports(|script| {
        script.activity = Some(ActivityState::Working);
        script.busy = true;
    });
    chat.reports(|script| {
        script.worked_at_exit = Some(true);
        script.exited = true;
    });
    assert_eq!(chat.left(), crashed(None));

    // Exited before reattach with a background command still running: marked
    // cut off for the command, not crashed for the stopped turn.
    let chat = stopped_before_restart(&["Run host tests"]).restarts(|script| {
        script.turn = 4;
        script.worked_at_exit = Some(true);
        script.background_commands = vec!["Run host tests".into()];
        script.exited = true;
    });
    assert_eq!(
        chat.left(),
        [(
            "cut off".to_owned(),
            Some("1 command was still running: Run host tests".to_owned()),
        )]
    );

    // Exited before reattach after its background command finished: nothing lost.
    let chat = stopped_before_restart(&["Run host tests"]).restarts(|script| {
        script.turn = 4;
        script.worked_at_exit = Some(true);
        script.exited = true;
    });
    assert_eq!(chat.left(), []);

    // A later unstopped turn already running on reattach clears `stopped` even
    // while `halted` stands, so its crash still reports.
    let chat = stopped_before_restart(&[]).restarts(|script| {
        script.activity = Some(ActivityState::Working);
        script.busy = true;
        script.turn = 5;
    });
    assert_eq!(chat.standing(), Standing::Working);
    chat.reports(|script| {
        script.worked_at_exit = Some(true);
        script.exited = true;
    });
    assert_eq!(chat.left(), crashed(None));

    // A refused Stop rolls back `stopped` even while `halted` stands, so a
    // failure after restart still shows.
    let chat = Helped::new();
    chat.reports(|script| {
        script.activity = Some(ActivityState::Working);
        script.busy = true;
        script.turn = 4;
    });
    unfinished::interrupted(&chat.host, chat.source.id, Who::Person);
    let refused = Err(chat::runtime::Rejection::Refused("unavailable".into()));
    assert_eq!(
        unfinished::stopping(&chat.host, Some(chat.source.id), &chat.handle, || {
            refused.clone()
        }),
        refused
    );
    let chat = chat.restarts(|script| {
        script.activity = Some(ActivityState::Working);
        script.busy = true;
        script.turn = 4;
    });
    assert_eq!(chat.standing(), Standing::Working);
    unfinished::failed(&chat.host, &chat.source);
    assert_eq!(chat.left(), [("failed".to_owned(), None)]);

    // Live upgrade confirms exit and removes chat records during shutdown:
    // `stopped` survives and keeps the reattached turn stopping.
    let chat = stopped_before_restart(&[]);
    chat.unfinished.exit_confirmed();
    let removed = chat.host.lock().unwrap().remove_chat(chat.source.id);
    drop(removed);
    let chat = chat.restarts(|script| {
        script.activity = Some(ActivityState::Working);
        script.busy = true;
        script.turn = 4;
    });
    assert_eq!(chat.standing(), Standing::Stopping);
    unfinished::failed(&chat.host, &chat.source);
    assert_eq!(chat.left(), []);

    // Reattached while activity is still Unknown: a later Working update keeps
    // `stopping = true`, so exiting while winding down is not marked crashed.
    let chat = stopped_before_restart(&[]).restarts(|script| {
        script.activity = Some(ActivityState::Unknown);
        script.turn = 4;
    });
    assert_eq!(chat.left(), []);
    chat.reports(|script| {
        script.activity = Some(ActivityState::Working);
        script.busy = true;
    });
    assert_eq!(chat.standing(), Standing::Stopping);
    chat.reports(|script| {
        script.worked_at_exit = Some(true);
        script.exited = true;
    });
    assert_eq!(chat.left(), []);

    // Fresh replacement at turn 0 clears a prior turn-0 stop instead of
    // colliding with it.
    let fixture = Fixture::at_work();
    unfinished::stopping(&fixture.host, Some(fixture.id), &fixture.handle, || Ok(())).unwrap();
    fixture.host.lock().unwrap().chat_added(fixture.id);
    let session = fixture.host.lock().unwrap().chats[&fixture.id].session();
    unfinished::failed(&fixture.host, &session);
    assert_eq!(fixture.left(), [(fixture.id, "failed".to_owned())]);
    fixture.handle.close().unwrap();

    // Adopted local provider (such as Codex) resets turns on reconnect;
    // `chat_reattached` rebases the stored stopped turn onto the new handle.
    let fixture = Fixture::at_work();
    let session = fixture.host.lock().unwrap().chats[&fixture.id].session();
    assert!(fixture.unfinished.stop(fixture.id, 3));
    fixture.host.lock().unwrap().chat_reattached(fixture.id);
    assert_eq!(
        fixture.unfinished.known()[&fixture.id].stopped,
        Some(fixture.handle.turn_generation())
    );
    unfinished::failed(&fixture.host, &session);
    assert_eq!(fixture.left(), []);
    unfinished::turn_started(
        &fixture.host,
        fixture.id,
        fixture.handle.turn_generation() + 1,
    );
    unfinished::failed(&fixture.host, &session);
    assert_eq!(fixture.left(), [(fixture.id, "failed".to_owned())]);
    fixture.handle.close().unwrap();

    // Adopted local provider reattached while already Idle clears `stopped`,
    // so a subsequent failure without `turn_started` is reported.
    let directory = tempfile::tempdir().unwrap();
    let host = completion_wake_host();
    let (unfinished, _writer) = Unfinished::at(&directory.path().join("chats.sqlite3")).unwrap();
    host.services().set_unfinished(Some(unfinished.clone()));
    let id = TerminalId::new();
    let (handle, launch) = direct_completion_actor("exec /bin/cat", directory.path(), |_| {});
    let session = completion_wake_record(&host, id, uuid::Uuid::new_v4(), handle.clone(), launch);
    assert_eq!(handle.activity(), ActivityState::Idle);
    unfinished::activity(&host, &session, ActivityState::Working);
    assert!(unfinished.stop(id, 3));
    host.lock().unwrap().chat_reattached(id);
    assert!(!unfinished.known().contains_key(&id));
    unfinished::failed(&host, &session);
    assert_eq!(
        unfinished
            .chats(&host)
            .into_iter()
            .map(|chat| (chat.session, chat.fact.words))
            .collect::<Vec<_>>(),
        [(id, "failed".to_owned())]
    );
    handle.close().unwrap();
}

/// A new conversation is named after it starts, and is known by that name
/// when another chat carries it on.
#[test]
fn a_new_conversation_is_known_by_the_name_its_provider_gives_it() {
    let chat = Helped::new();
    chat.works();
    chat.reports(|script| script.session_id = Some("conversation".into()));
    chat.reports(|script| script.exited = true);
    let [left] = &chat.unfinished.chats(&chat.host)[..] else {
        panic!("the chat crashed at work");
    };
    assert_eq!(left.conversation.as_deref(), Some("conversation"));
}

#[test]
fn a_stop_that_was_refused_was_none() {
    use chat::runtime::Rejection;
    let left = |outcome: Result<(), Rejection>| {
        let chat = Helped::new();
        chat.works();
        let id = Some(chat.source.id);
        assert_eq!(
            crate::host::unfinished::stopping(&chat.host, id, &chat.handle, || outcome.clone()),
            outcome
        );
        chat.reports(|script| script.exited = true);
        chat.left()
    };
    assert_eq!(left(Ok(())), []);
    // The provider may still have been told to stop.
    assert_eq!(left(Err(Rejection::Unacknowledged("no answer".into()))), []);
    assert_eq!(
        left(Err(Rejection::Refused("unavailable".into()))),
        crashed(None)
    );
}

/// A registry in which the chat of `fixture` is that of an agent `parent`
/// started, and the run it was started for.
fn started_by(
    fixture: &Fixture,
    parent: TerminalId,
) -> (crate::host::model::Registry, crate::model::RunId) {
    use crate::{
        agent_execution::{
            Destination, HostedSession, Lineage, Origin, Spec, Submit, Surface, Target,
        },
        host::model::Registry,
        workspace_model::ModelEdit,
    };

    let directory = fixture.directory.path().to_owned();
    let mut registry = Registry::at(&directory.join("registry.sqlite3")).unwrap();
    registry
        .apply(&ModelEdit::OpenProject {
            repository: directory.clone(),
            name: "Fixture".into(),
            kind: crate::model::ProjectKind::Folder,
        })
        .unwrap();
    let started = registry
        .submit_agent(
            &Origin::Child {
                parent: Lineage(parent),
            },
            &Submit {
                name: None,
                destination: Destination::New(Spec {
                    provider: Provider::Claude,
                    account: None,
                    target: Target {
                        repository: directory.clone(),
                        directory,
                        placement: None,
                    },
                    surface: Surface::Chat,
                    model: None,
                    permission_mode: None,
                    reasoning_effort: None,
                }),
                prompt: "Review the fix".into(),
                idempotency_key: "helper".into(),
            },
            1,
        )
        .unwrap();
    let helper = fixture.host.lock().unwrap().chats[&fixture.id].session();
    assert!(registry.claim_agent_dispatch(&started, 1).unwrap());
    registry
        .bind_agent(started.agent.id, None, HostedSession::Chat(helper))
        .unwrap();
    (registry, started.run.id)
}

/// What becomes of a helper is its coordinator's to say, until that one stops.
#[test]
fn a_crashed_helper_shows_once_the_chat_that_started_it_is_at_rest() {
    use crate::host::unfinished::{activity, commands};

    let fixture = Fixture::at_work();
    let helper = fixture.host.lock().unwrap().chats[&fixture.id].session();
    let coordinator = Session {
        id: TerminalId::new(),
        ..helper
    };
    let (registry, _) = started_by(&fixture, coordinator.id);
    fixture
        .host
        .services()
        .set_execution_registry(Some(Arc::new(crate::host::model::RegistryMutex::new(
            "registry", registry,
        ))));

    let crashed = [(fixture.id, "crashed".to_owned())];
    fixture.handle.command(Command::Refresh).unwrap();
    wait_until(|| fixture.left() == crashed);
    activity(&fixture.host, &coordinator, ActivityState::Working);
    assert_eq!(fixture.left(), []);
    // Its turn is over, but not its wait for what it runs meanwhile.
    commands(&fixture.host, &coordinator, &["Wait for the review".into()]);
    activity(&fixture.host, &coordinator, ActivityState::Idle);
    assert_eq!(fixture.left(), []);
    commands(&fixture.host, &coordinator, &[]);
    assert_eq!(fixture.left(), crashed);
}

#[test]
fn a_stop_leaves_nothing_though_the_provider_ends_with_it() {
    let fixture = Fixture::at_work();
    attached_command(&fixture.host, 1, fixture.id, Command::Interrupt).unwrap();
    wait_until(|| fixture.handle.is_completed());
    fixture.handle.close().unwrap();
    assert_eq!(fixture.left(), []);
}

/// The person confirmed the update, which stops every chat at work.
#[test]
fn an_updates_stop_leaves_nothing_though_the_provider_ends_with_it() {
    use crate::{
        agent_execution::{Operation, mailbox::Seal},
        host::{
            agent_execution::{mailbox::Courier, process},
            model::Registry,
        },
    };

    let fixture = Fixture::at_work();
    let runtime = fixture.directory.path().join("run");
    std::fs::create_dir(&runtime).unwrap();
    let registry = Registry::at(&fixture.directory.path().join("registry.sqlite3")).unwrap();
    let services = fixture.host.services();
    services.set_execution_registry(Some(Arc::new(crate::host::model::RegistryMutex::new(
        "registry", registry,
    ))));
    services.set_mailbox_seal(Some(Arc::new(Seal::new([7; 32]))));
    let _courier = Courier::start_in(&fixture.host, Some(runtime.clone())).unwrap();
    let _update = crate::instance::UpdateDrain::acquire_in(&runtime).unwrap();
    let suspend = Operation::SuspendForUpdate { chat: fixture.id };
    process(&fixture.host, Default::default(), suspend).unwrap();
    wait_until(|| fixture.handle.is_completed());
    fixture.handle.close().unwrap();
    assert_eq!(fixture.left(), []);
}

#[test]
fn closing_a_chat_at_work_leaves_nothing() {
    let fixture = Fixture::at_work();
    let target = {
        let state = fixture.host.lock().unwrap();
        CloseTarget::from_record(&state.chats[&fixture.id])
    };
    close_captured(&fixture.host, target).unwrap();
    assert!(!fixture.host.lock().unwrap().chats.contains_key(&fixture.id));
    assert_eq!(fixture.left(), []);
}

/// The daemon can be killed as soon as the provider has ended, and the next one
/// doesn't take the chat for one that was cut off, nor sets it to work.
#[test]
fn a_stop_or_a_close_is_on_disk_before_the_provider_ends_by_it() {
    use crate::host::unfinished::tests::{on_a_busy_disk, on_disk};

    // The chats stopped and at work on disk, each time the daemon heard of the
    // provider while `act` ended it.
    let seen_from = |act: fn(&Fixture)| {
        let watched = Arc::new(Mutex::new((
            None::<(std::path::PathBuf, Handle)>,
            Vec::new(),
        )));
        let fixture = {
            let watched = Arc::clone(&watched);
            Fixture::at_work_noticing(move || {
                let (ending, seen) = &mut *watched.lock().unwrap();
                if let Some((path, handle)) = ending
                    && handle.is_ending()
                {
                    seen.push((on_disk(path, "halted"), on_disk(path, "unfinished")));
                }
            })
        };
        fixture.unfinished.keep();
        let path = fixture.directory.path().join("chats.sqlite3");
        assert_eq!(on_disk(&path, "unfinished"), 1);
        on_a_busy_disk(&path, || {
            watched.lock().unwrap().0 = Some((path.clone(), fixture.handle.clone()));
            act(&fixture);
        });
        wait_until(|| fixture.handle.is_completed());
        fixture.handle.close().unwrap();
        let mut watched = watched.lock().unwrap();
        watched.0 = None;
        std::mem::take(&mut watched.1)
    };
    let stopped = seen_from(|fixture: &Fixture| {
        attached_command(&fixture.host, 1, fixture.id, Command::Interrupt).unwrap();
    });
    assert!(!stopped.is_empty());
    assert!(stopped.iter().all(|seen| *seen == (1, 0)), "{stopped:?}");
    let closed = seen_from(|fixture: &Fixture| {
        let target = {
            let state = fixture.host.lock().unwrap();
            CloseTarget::from_record(&state.chats[&fixture.id])
        };
        close_captured(&fixture.host, target).unwrap();
    });
    assert!(!closed.is_empty());
    assert!(closed.iter().all(|seen| *seen == (0, 0)), "{closed:?}");
}

/// An agent whose pane was closed doesn't go on in a daemon that starts before
/// the close is through: that it was asked to stop is saved before its run ends.
#[test]
fn an_agent_closed_at_work_was_asked_to_stop_before_its_run_ended() {
    use crate::agent_execution::Update;

    let asked_at_the_end = |close: fn(&SharedHost, CloseTarget)| -> Vec<bool> {
        let fixture = Fixture::at_work();
        let (mut registry, run) = started_by(&fixture, TerminalId::new());
        let revision = registry.agent_run(run).unwrap().revision;
        let provider_key = "turn".into();
        registry
            .update_agent_run(run, revision, Update::Started { provider_key }, 2)
            .unwrap();
        let services = fixture.host.services();
        services.set_execution_registry(Some(Arc::new(crate::host::model::RegistryMutex::new(
            "registry", registry,
        ))));
        let other =
            rusqlite::Connection::open(fixture.directory.path().join("registry.sqlite3")).unwrap();
        other
            .execute_batch(
                "CREATE TABLE ended(stop_asked INTEGER);
                 CREATE TRIGGER ends AFTER UPDATE OF state ON agent_runs
                 WHEN OLD.state = 'running' AND NEW.state != 'running' BEGIN
                     INSERT INTO ended VALUES (OLD.stop_asked);
                 END;",
            )
            .unwrap();
        let target = {
            let state = fixture.host.lock().unwrap();
            CloseTarget::from_record(&state.chats[&fixture.id])
        };
        close(&fixture.host, target);
        other
            .prepare("SELECT stop_asked FROM ended")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    let pane = |host: &SharedHost, target: CloseTarget| {
        let source = target.source.clone();
        background_close::stop(host, &source, Some(target)).unwrap();
    };
    assert_eq!(asked_at_the_end(pane), [true]);
    // One that cagents closes for itself is nobody's word.
    let itself = |host: &SharedHost, target: CloseTarget| {
        close_captured(host, target).unwrap();
    };
    assert_eq!(asked_at_the_end(itself), [false]);
}

/// A close can fail once the provider has ended, and the chat be resumed where
/// it was. A daemon lost after that cuts it off like any other.
#[test]
fn a_chat_resumed_after_its_close_failed_can_be_cut_off() {
    use crate::host::unfinished::{closing, tests::on_disk};

    let fixture = Fixture::at_work();
    let path = fixture.directory.path().join("chats.sqlite3");
    closing(&fixture.host, fixture.id, true);
    assert_eq!(on_disk(&path, "unfinished"), 0);
    fixture.host.lock().unwrap().chat_added(fixture.id);
    fixture.unfinished.keep();
    assert_eq!(on_disk(&path, "unfinished"), 1);
}

/// What the next daemon finds after this one exits by `exit`.
fn left_after(exit: impl FnOnce(&mut HostState)) -> Vec<String> {
    let mut fixture = Fixture::at_work();
    exit(&mut fixture.host.lock().unwrap());
    // Its provider ends with it.
    fixture.handle.close().unwrap();
    let removed = fixture.host.lock().unwrap().remove_chat(fixture.id);
    drop(removed);
    drop(fixture.writer.take());
    let (unfinished, _writer) =
        Unfinished::at(&fixture.directory.path().join("chats.sqlite3")).unwrap();
    let next = completion_wake_host();
    next.services().set_unfinished(Some(unfinished.clone()));
    crate::host::unfinished::restored(&next);
    unfinished
        .chats(&next)
        .into_iter()
        .map(|chat| chat.fact.words)
        .collect()
}

#[test]
fn a_chat_lost_with_the_daemon_is_cut_off_unless_the_person_confirmed_the_exit() {
    use crate::terminal_ipc::{ShutdownOperation, ShutdownOutcome};

    let confirmed = left_after(|state| {
        let now = Instant::now();
        let capability = state.shutdown_preflight(now).unwrap().capability;
        let outcome = state.shutdown(ShutdownOperation::Confirm { capability }, now);
        assert!(
            matches!(outcome, ShutdownOutcome::Accepted { .. }),
            "{outcome:?}"
        );
    });
    assert_eq!(confirmed, Vec::<String>::new());

    // As a signal does.
    assert_eq!(left_after(HostState::request_shutdown), ["cut off"]);
}
