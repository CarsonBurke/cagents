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
    let longest = Duration::from_secs(20);
    let left = |by: Instant| by.saturating_duration_since(Instant::now());
    // Nobody waits for a daemon that took everything up already.
    taking_up.expect(1);
    assert!(left(taking_up.answer_by(longest)) > FOR_SILENT);
    taking_up.begin();
    assert!(left(taking_up.answer_by(longest)) <= FOR_SILENT);
    let short = Duration::from_millis(500);
    assert!(left(taking_up.answer_by(short)) <= short);
    // One that is asked late gets a moment even so.
    let long_ago = Instant::now().checked_sub(FOR_SILENT * 2).unwrap();
    taking_up.lock().began = Some(long_ago);
    let late = left(taking_up.answer_by(longest));
    assert!(late <= FOR_SILENT_AT_LEAST && late > FOR_SILENT_AT_LEAST / 2);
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
    taking_up.settled(&host, Kind::Terminal, missing);
    taking_up.settled(&host, Kind::Native, missing);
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
