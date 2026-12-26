use super::*;
use crate::{agent_execution::Authority, terminal_ipc::StartupState};

fn starting() -> (Arc<TakingUp>, TerminalId, TerminalId) {
    let taking_up = Arc::new(TakingUp::default());
    taking_up.begin();
    taking_up.expect(2);
    (taking_up, TerminalId::new(), TerminalId::new())
}

/// What [`TakingUp::settled`] does once it looked at the host.
fn arrive(taking_up: &TakingUp, kind: Kind, id: TerminalId) {
    taking_up.lock().taken_up.insert((kind, id));
    taking_up.changed.notify_all();
}

fn attach(terminal_id: TerminalId) -> ClientRequest {
    ClientRequest::Attach {
        terminal_id,
        after_generation: 0,
        after_event_sequence: 0,
    }
}

fn at_once(taking_up: &TakingUp, needs: Needs) -> Result<(), ProtocolError> {
    taking_up.wait_until(needs, Instant::now())
}

fn assert_ask_again(refused: Result<(), ProtocolError>) {
    let error = refused.unwrap_err();
    assert_eq!(error.code, ProtocolErrorCode::TerminalUnavailable);
    assert_eq!(error.message, DAEMON_TAKING_OVER);
    assert!(error.retryable);
}

#[test]
fn a_request_waits_for_what_it_is_about() {
    let id = TerminalId::new();
    let person = Authority::default();
    let session = Authority::session("someone".into());
    for (request, needs) in [
        (ClientRequest::BuildInfo, Needs::Nothing),
        (ClientRequest::StartupState, Needs::Nothing),
        (ClientRequest::DaemonStatus, Needs::Nothing),
        (
            ClientRequest::Authenticate { authority: person },
            Needs::Nothing,
        ),
        (
            ClientRequest::Authenticate { authority: session },
            Needs::Everything,
        ),
        (attach(id), Needs::Session(Kind::Terminal, id)),
        (
            ClientRequest::Snapshot {
                terminal_id: id,
                after_generation: 0,
            },
            Needs::Session(Kind::Terminal, id),
        ),
        (
            ClientRequest::ChatDetach { chat_id: id },
            Needs::Session(Kind::Native, id),
        ),
        (
            ClientRequest::ChatCommand {
                chat_id: id,
                command: crate::chat::Command::Interrupt,
            },
            Needs::Session(Kind::Native, id),
        ),
        (
            ClientRequest::ChatCommand {
                chat_id: id,
                command: crate::chat::Command::StopSubagent { id: "child".into() },
            },
            Needs::Session(Kind::Native, id),
        ),
        (
            ClientRequest::ChatCommand {
                chat_id: id,
                command: crate::chat::Command::Prompt {
                    text: "continue".into(),
                    attachments: Vec::new(),
                    mode: crate::chat::PromptMode::Send,
                },
            },
            Needs::Everything,
        ),
        (ClientRequest::List, Needs::Everything),
        (ClientRequest::ListPage { after: None }, Needs::Everything),
        (ClientRequest::ListResidentTerminals, Needs::Everything),
        (
            ClientRequest::CloseTerminalChecked {
                terminal_id: id,
                allow_active: false,
            },
            Needs::Everything,
        ),
        (ClientRequest::Shutdown, Needs::Everything),
    ] {
        assert_eq!(Needs::of(&request), needs, "{request:?}");
    }
}

#[test]
fn a_session_that_came_back_is_answered_before_the_others() {
    let (taking_up, here, coming) = starting();
    let terminal = |id| Needs::Session(Kind::Terminal, id);
    assert_ask_again(at_once(&taking_up, terminal(here)));
    arrive(&taking_up, Kind::Terminal, here);
    at_once(&taking_up, terminal(here)).unwrap();
    assert_ask_again(at_once(&taking_up, terminal(coming)));
    // A terminal and a chat can share one ID, and only one of them is back.
    assert_ask_again(at_once(&taking_up, Needs::Session(Kind::Native, here)));
    // A list without the other one would say that it ended.
    assert_ask_again(at_once(&taking_up, Needs::Everything));
    at_once(&taking_up, Needs::Nothing).unwrap();

    // Whatever isn't back once all are settled is known not to be.
    taking_up.all_settled();
    at_once(&taking_up, terminal(coming)).unwrap();
    assert_ask_again(at_once(&taking_up, Needs::Everything));
    taking_up.open();
    at_once(&taking_up, Needs::Everything).unwrap();
}

#[test]
fn a_waiting_request_goes_on_as_soon_as_its_session_is_back() {
    let (taking_up, id, _) = starting();
    let waiting = {
        let taking_up = Arc::clone(&taking_up);
        thread::spawn(move || {
            let deadline = Instant::now() + crate::test_timing::EVENTUALLY;
            taking_up.wait_until(Needs::Session(Kind::Terminal, id), deadline)
        })
    };
    arrive(&taking_up, Kind::Terminal, id);
    waiting.join().unwrap().unwrap();
}

#[test]
fn a_start_cut_short_keeps_nobody_waiting() {
    let (taking_up, here, coming) = starting();
    arrive(&taking_up, Kind::Terminal, here);
    let waiting = {
        let taking_up = Arc::clone(&taking_up);
        thread::spawn(move || {
            let deadline = Instant::now() + crate::test_timing::EVENTUALLY;
            let refused = taking_up.wait_until(Needs::Everything, deadline);
            (refused, Instant::now() < deadline)
        })
    };
    taking_up.interrupt();
    let (refused, in_time) = waiting.join().unwrap();
    assert_ask_again(refused);
    assert!(in_time);
    // What it didn't reach is not known to be gone.
    taking_up.all_settled();
    assert_eq!(taking_up.awaiting(), Some(2));
    assert_ask_again(at_once(&taking_up, Needs::Session(Kind::Terminal, coming)));
}

#[test]
fn silent_helpers_share_one_wait() {
    let taking_up = TakingUp::default();
    let given = |longest| {
        let answer = taking_up.ask(longest, |by| Ok::<_, ()>(by - Instant::now()));
        answer.unwrap()
    };
    let assert_given = |longest, most: Duration| {
        let given = given(longest);
        assert!(given <= most && given > most / 2, "{given:?} of {most:?}");
    };
    let longest = FOR_SILENT * 3;
    // Nobody waits for a daemon that took everything up already.
    assert_given(longest, longest);
    taking_up.begin();
    assert_given(longest, FOR_SILENT);
    let short = Duration::from_millis(500);
    assert_given(short, short);

    // What helpers that were asked together share counts once.
    let began = Instant::now();
    let second = Duration::from_secs(1);
    let silent = |from: u32, until: u32| {
        let mut progress = taking_up.lock();
        progress
            .silence
            .add(began + second * from, began + second * until);
    };
    silent(0, 2);
    silent(0, 2);
    silent(1, 3);
    assert_eq!(taking_up.lock().silence.spent, second * 3);
    assert_eq!(taking_up.lock().silence.leaves(longest), second * 7);
    // A slow one that is asked after the silent ones gets enough even so.
    silent(100, 200);
    assert_given(longest, FOR_SILENT_AT_LEAST);
}

#[test]
fn only_a_helper_that_uses_up_its_time_was_silent() {
    let taking_up = TakingUp::default();
    taking_up.begin();
    taking_up.ask(FOR_SILENT, |_| Err::<(), _>(())).unwrap_err();
    taking_up.ask(Duration::ZERO, |_| Ok::<_, ()>(())).unwrap();
    assert_eq!(taking_up.lock().silence.until, None);
    taking_up
        .ask(Duration::ZERO, |_| Err::<(), _>(()))
        .unwrap_err();
    assert!(taking_up.lock().silence.until.is_some());
}

/// A window can ask for a session at any time after it was left.
#[test]
fn a_session_that_was_left_is_waited_for_until_it_is_back() {
    let (taking_up, left, refused) = starting();
    let terminal = |id| Needs::Session(Kind::Terminal, id);
    taking_up.became(Kind::Terminal, left, Some(Left::Returning));
    taking_up.became(Kind::Terminal, refused, Some(Left::Refused));
    for _ in 0..2 {
        // First while the others are taken up, and then once all is open.
        assert_ask_again(at_once(&taking_up, terminal(left)));
        taking_up.all_settled();
        taking_up.open();
    }
    assert!(taking_up.may_return(Kind::Terminal, left));
    // Asking for this one again would get the same refusal.
    at_once(&taking_up, terminal(refused)).unwrap();
    at_once(&taking_up, terminal(TerminalId::new())).unwrap();
    at_once(&taking_up, Needs::Everything).unwrap();
    taking_up.became(Kind::Terminal, left, None);
    at_once(&taking_up, terminal(left)).unwrap();
}

/// One whose helper has ended is known to be gone.
#[test]
fn a_session_without_a_helper_is_not_waited_for() {
    let host = super::super::service::test_host();
    let taking_up = host.lifecycle().taking_up();
    let id = TerminalId::new();
    taking_up.settled(&host, Kind::Terminal, id, Left::Returning);
    assert!(taking_up.may_return(Kind::Terminal, id));
    let began = Instant::now();
    taking_up.admit(&host, &attach(id)).unwrap();
    let close = ClientRequest::CloseTerminalChecked {
        terminal_id: id,
        allow_active: false,
    };
    taking_up.admit(&host, &close).unwrap();
    assert!(began.elapsed() < FOR_ONE);
}

#[test]
fn a_start_is_restoring_until_every_session_is_settled() {
    let host = super::super::service::test_host();
    assert_eq!(host.startup_state(), StartupState::Ready);
    let taking_up = host.lifecycle().taking_up();
    taking_up.begin();
    taking_up.expect(2);
    assert_eq!(
        host.startup_state(),
        StartupState::Restoring { awaiting: 2 }
    );
    let missing = TerminalId::new();
    taking_up.settled(&host, Kind::Terminal, missing, Left::Returning);
    taking_up.settled(&host, Kind::Native, missing, Left::Refused);
    assert_eq!(
        host.startup_state(),
        StartupState::Restoring { awaiting: 0 }
    );
    // The services go by the sessions being there, and clients by both.
    taking_up.all_settled();
    assert_eq!(host.startup_state(), StartupState::Ready);
    let told = || host.lifecycle().startup_state_for_clients();
    assert_eq!(told(), StartupState::Restoring { awaiting: 0 });
    taking_up.open();
    assert_eq!(told(), StartupState::Ready);
    // No helper holds either, so neither is still to come.
    assert_eq!(taking_up.still_left(&host), BTreeSet::new());
}

#[test]
fn stopping_an_adopted_chat_does_not_wait_for_other_sessions() {
    let host = super::super::service::test_host();
    let taking_up = host.lifecycle().taking_up();
    let adopted = TerminalId::new();
    let still_adopting = TerminalId::new();
    taking_up.begin();
    taking_up.expect(2);
    arrive(taking_up, Kind::Native, adopted);

    let interrupt_adopted = ClientRequest::ChatCommand {
        chat_id: adopted,
        command: crate::chat::Command::Interrupt,
    };
    let stop_subagent_adopted = ClientRequest::ChatCommand {
        chat_id: adopted,
        command: crate::chat::Command::StopSubagent {
            id: "worker".into(),
        },
    };
    let interrupt_waiting = ClientRequest::ChatCommand {
        chat_id: still_adopting,
        command: crate::chat::Command::Interrupt,
    };
    let prompt_adopted = ClientRequest::ChatCommand {
        chat_id: adopted,
        command: crate::chat::Command::Prompt {
            text: "work".into(),
            attachments: Vec::new(),
            mode: crate::chat::PromptMode::Send,
        },
    };

    let began = Instant::now();
    taking_up.admit(&host, &interrupt_adopted).unwrap();
    taking_up.admit(&host, &stop_subagent_adopted).unwrap();
    assert!(began.elapsed() < FOR_ONE);
    assert_ask_again(at_once(taking_up, Needs::of(&interrupt_waiting)));
    assert_ask_again(at_once(taking_up, Needs::of(&prompt_adopted)));
}

#[test]
fn wait_for_until_respects_an_already_elapsed_or_tight_deadline() {
    let host = super::super::service::test_host();
    let taking_up = host.lifecycle().taking_up();
    taking_up.begin();
    let began = Instant::now();
    assert_ask_again(taking_up.wait_for_until(&host, Needs::Everything, began));
    assert_ask_again(taking_up.wait_for_until(
        &host,
        Needs::Everything,
        Instant::now() + Duration::from_millis(20),
    ));
    assert!(began.elapsed() < FOR_ONE);

    taking_up.open();
    taking_up
        .wait_for_until(&host, Needs::Everything, began)
        .unwrap();
}
