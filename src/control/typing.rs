//! Typing into a terminal for a command: what it types arrives once, although
//! the daemon can go away at any moment meanwhile.

use std::{
    thread,
    time::{Duration, Instant},
};

use uuid::Uuid;

use super::{ControlClient, ControlError, RequestDeadline, unexpected_response};
use crate::{
    model::{HostIncarnation, TerminalId},
    terminal::typing::{Known, NumberedInput, TypedInput, Typing, TypingReply},
    terminal_ipc::{ClientRequest, ServerResponse, capabilities::Capability},
};

/// The number of what a command types. The first daemon it meets notes the one
/// before as settled, which was never used. So a daemon that lacks that note
/// lost the record, and one that has it knows whether this one was written.
const NUMBER: u64 = 2;

/// How long a command waits until the program has its text. One that reads
/// nothing for now can take any time, and gets it later if the daemon that
/// has it is still there.
const ARRIVAL: Duration = Duration::from_secs(2);
const LOOK_AGAIN: Duration = Duration::from_millis(10);

/// What a command types into a terminal, and what is known of it, so that it
/// can be sent again to the daemon that takes over.
pub struct TypedOnce {
    terminal: TerminalId,
    writer: Uuid,
    bytes: Vec<u8>,
    /// What the terminal ran when this met it, for which alone it is meant.
    execution: Option<Uuid>,
    /// The last daemon that may have typed it, or has it on its way.
    sent: Option<HostIncarnation>,
}

/// What a daemon's record says of it.
enum Fate {
    /// The program has it, or an interrupt after it dropped it.
    Settled,
    /// It is still on its way, or went away with the daemon that had it.
    Open,
    Unknown,
}

impl TypedOnce {
    pub fn new(terminal: TerminalId, bytes: Vec<u8>) -> Self {
        Self {
            terminal,
            writer: Uuid::new_v4(),
            bytes,
            execution: None,
            sent: None,
        }
    }

    /// What `error` means once nothing is sent again after it: whoever typed
    /// this has to know if it may have arrived.
    pub fn given_up(&self, error: ControlError) -> ControlError {
        if self.sent.is_some() && !matches!(error, ControlError::Unacknowledged(_)) {
            return ControlError::Unacknowledged(Box::new(error));
        }
        error
    }

    fn message(&self, first: u64, input: Option<NumberedInput>) -> Typing {
        Typing {
            terminal: self.terminal,
            writer: self.writer,
            first,
            input,
        }
    }
}

impl Fate {
    fn by(known: Known) -> Self {
        if known.uncertain >= NUMBER || known.through < NUMBER - 1 {
            Self::Unknown
        } else if known.through >= NUMBER {
            Self::Settled
        } else {
            Self::Open
        }
    }
}

/// Nobody knows whether it arrived, and no other daemon could tell.
fn unknown() -> ControlError {
    ControlError::Unacknowledged(Box::new(ControlError::UnexpectedResponse {
        expected: "the record of what was typed",
        actual: "none",
    }))
}

impl ControlClient {
    /// Types `typed` unless an earlier daemon has. After an error for which
    /// [`ControlError::is_daemon_changing`] holds, this can be called again
    /// with a connection to the daemon that takes over. It waits for as long
    /// as the person takes to approve what a sandboxed session types.
    pub fn type_awaiting_approval(&mut self, typed: &mut TypedOnce) -> Result<(), ControlError> {
        self.attach_and_synchronize(typed.terminal)?;
        let outcome = if self.supports(Capability::TerminalTyping) {
            self.type_recorded(typed)
        } else {
            self.type_unrecorded(typed)
        };
        // What was typed stays typed, whatever becomes of the connection now.
        let _ = self.detach(typed.terminal);
        outcome
    }

    fn type_recorded(&mut self, typed: &mut TypedOnce) -> Result<(), ControlError> {
        let met = self.meet(typed)?;
        if let Some(daemon) = &typed.sent {
            match Fate::by(met.known) {
                Fate::Settled => return Ok(()),
                Fate::Unknown => return Err(unknown()),
                // It is still on its way there.
                Fate::Open if *daemon == self.run.proof.host_incarnation => {}
                Fate::Open => typed.sent = None,
            }
        }
        let before = typed.sent.clone();
        let input = NumberedInput {
            number: NUMBER,
            after: 0,
            execution: Some(*typed.execution.get_or_insert(met.execution)),
            input: TypedInput::Bytes(typed.bytes.clone()),
        };
        let message = typed.message(NUMBER, Some(input));
        let reply = self.sending(typed, |client| {
            client
                .request_named_awaiting_approval(message)
                .and_then(answered)
        })?;
        if !reply.taken {
            typed.sent = before;
            return Err(ControlError::NotSent(Box::new(
                ControlError::UnexpectedResponse {
                    expected: "the terminal to take what was typed",
                    actual: "that it took nothing",
                },
            )));
        }
        self.await_arrival(typed, reply.known)
    }

    /// Until then a daemon that is replaced can still lose it, and only this
    /// command could send it again.
    fn await_arrival(&mut self, typed: &TypedOnce, mut known: Known) -> Result<(), ControlError> {
        let until = Instant::now() + ARRIVAL;
        loop {
            match Fate::by(known) {
                Fate::Settled => return Ok(()),
                Fate::Unknown => return Err(unknown()),
                Fate::Open if Instant::now() >= until => return Ok(()),
                Fate::Open => thread::sleep(LOOK_AGAIN),
            }
            known = match self.meet(typed) {
                Ok(met) => met.known,
                Err(error) if error.is_daemon_changing() => return Err(error),
                // The terminal took it, and is gone since, as after `exit`.
                Err(_) => return Ok(()),
            };
        }
    }

    /// Asks what the daemon knows of `typed`, which it has to be asked over
    /// each connection before it takes anything.
    fn meet(&mut self, typed: &TypedOnce) -> Result<TypingReply, ControlError> {
        // Only what was not sent yet makes the note that `Fate` looks for.
        let first = if typed.sent.is_some() {
            NUMBER - 1
        } else {
            NUMBER
        };
        self.request_named(typed.message(first, None))
            .and_then(answered)
    }

    /// Types it for a daemon that keeps no record. Another one can't tell what
    /// became of it.
    fn type_unrecorded(&mut self, typed: &mut TypedOnce) -> Result<(), ControlError> {
        if typed.sent.is_some() {
            return Err(unknown());
        }
        let request = ClientRequest::Input {
            terminal_id: typed.terminal,
            bytes: typed.bytes.clone(),
        };
        let terminal = typed.terminal;
        let answer = self.sending(typed, |client| {
            client.request_until(request, Some(terminal), RequestDeadline::AwaitApproval)
        })?;
        match answer {
            ServerResponse::Accepted => Ok(()),
            response => Err(unexpected_response("request acceptance", &response)),
        }
    }

    /// Sends it by `send`, and notes this daemon if it may have it now.
    fn sending<T>(
        &mut self,
        typed: &mut TypedOnce,
        send: impl FnOnce(&mut Self) -> Result<T, ControlError>,
    ) -> Result<T, ControlError> {
        let written = self.requests_written;
        let answer = send(self);
        let refused = matches!(answer, Err(ControlError::Remote { .. }));
        if self.requests_written != written && !refused {
            typed.sent = Some(self.run.proof.host_incarnation.clone());
        }
        answer
    }
}

fn answered(reply: Option<TypingReply>) -> Result<TypingReply, ControlError> {
    reply.ok_or(ControlError::UnexpectedResponse {
        expected: "an answer about what was typed",
        actual: "none",
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::{HostSessionProof, LaunchRecipe},
        terminal_ipc::{
            ClientEnvelope, DAEMON_TAKING_OVER, FrameCodec, MAX_FRAME_BYTES, PROTOCOL_VERSION,
            ProtocolError, ProtocolErrorCode, ServerEnvelope, ServerMessage, TerminalDescriptor,
            capabilities::Capabilities,
            named::{Frame, NamedEnvelope, Operation},
            read_frame, write_frame,
        },
    };
    use std::{
        os::unix::net::UnixStream,
        sync::{Arc, Mutex},
    };

    const TEXT: &[u8] = b"yes\r";

    /// What a daemon does with the text once it has read it.
    #[derive(Clone, Copy, Debug)]
    enum Then {
        Type,
        /// The text ends the program and its terminal.
        TypeAndClose,
        TypeAndLeave,
        /// It answers, and goes away before the program has the text.
        TakeAndLeave,
        Leave,
        /// It dies while it writes the text.
        Tear,
        /// It turns the text away, as it leaves.
        TurnAway,
        /// It can't read what the daemon before it recorded. It types.
        LostRecord,
        /// The terminal runs another program since. It types.
        AnotherProgram,
    }

    /// What the program has, and what the daemons of its terminal leave each
    /// other about that.
    #[derive(Default)]
    struct Terminal {
        execution: Uuid,
        met: bool,
        through: u64,
        uncertain: u64,
        program: Vec<Vec<u8>>,
    }

    impl Terminal {
        fn reply(&self) -> TypingReply {
            TypingReply {
                execution: self.execution,
                taken: true,
                known: Known {
                    before: self.through >= NUMBER || self.uncertain > 0,
                    through: self.through,
                    uncertain: self.uncertain,
                },
            }
        }
    }

    struct Daemon {
        stream: UnixStream,
        proof: HostSessionProof,
    }

    impl Daemon {
        fn envelope(&self, request_id: Option<u64>, message: ServerMessage) -> ServerEnvelope {
            ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id,
                proof: self.proof.clone(),
                message,
            }
        }

        fn respond(&mut self, request_id: u64, response: ServerResponse) {
            let message = ServerMessage::Response { response };
            let envelope = self.envelope(Some(request_id), message);
            write_frame(&mut self.stream, &envelope).unwrap();
        }

        fn refuse(&mut self, request_id: u64, message: &str) {
            let error = ProtocolError::new(ProtocolErrorCode::TerminalUnavailable, message, true);
            let envelope = self.envelope(Some(request_id), ServerMessage::Error(error));
            write_frame(&mut self.stream, &envelope).unwrap();
        }

        fn answer(&mut self, request_id: u64, reply: TypingReply) {
            let reply = NamedEnvelope::new(
                PROTOCOL_VERSION,
                request_id,
                self.proof.clone(),
                Typing::CAPABILITY,
                reply,
            )
            .unwrap();
            write_frame(&mut self.stream, &reply.wire()).unwrap();
        }

        fn greet(&mut self, capabilities: Capabilities) {
            let connect: ClientEnvelope = read_frame(&mut self.stream).unwrap().unwrap();
            let response = ServerResponse::Connected {
                proof: self.proof.clone(),
                resumed: Vec::new(),
            };
            let welcome = self.envelope(
                Some(connect.request_id),
                ServerMessage::Response { response },
            );
            write_frame(&mut self.stream, &capabilities.with_frame(welcome)).unwrap();
        }

        fn attach(&mut self, request_id: u64, terminal_id: TerminalId) {
            let recipe = LaunchRecipe {
                program: "/bin/sh".into(),
                arguments: Vec::new(),
                working_directory: "/".into(),
                environment: Default::default(),
                unset_environment: Default::default(),
            };
            let terminal = TerminalDescriptor::relaunchable(terminal_id, recipe, None);
            self.respond(request_id, ServerResponse::Attached { terminal });
            let synchronized = ServerMessage::Synchronized {
                terminal_id,
                generation: 0,
                event_sequence: 0,
            };
            let envelope = self.envelope(None, synchronized);
            write_frame(&mut self.stream, &envelope).unwrap();
        }

        /// Serves one client until either goes away.
        fn serve(mut self, then: Then, capabilities: Capabilities, state: &Mutex<Terminal>) {
            {
                let mut terminal = state.lock().unwrap();
                terminal.met &= !matches!(then, Then::LostRecord | Then::AnotherProgram);
                if matches!(then, Then::AnotherProgram) {
                    terminal.execution = Uuid::from_u128(1);
                }
            }
            self.greet(capabilities);
            let mut codec = FrameCodec::new(MAX_FRAME_BYTES);
            let mut closed = false;
            while let Ok(Some(frame)) =
                codec.read_decoding(&mut self.stream, Frame::<ClientEnvelope>::decode)
            {
                let mut terminal = state.lock().unwrap();
                let (request_id, text) = match &frame {
                    Frame::Named(frame) => {
                        let typing: Typing = frame.decode_payload().unwrap();
                        if closed {
                            self.refuse(frame.request_id, "The terminal has ended");
                            continue;
                        }
                        if !std::mem::replace(&mut terminal.met, true) {
                            terminal.through = typing.first - 1;
                        }
                        let Some(input) = typing.input else {
                            self.answer(frame.request_id, terminal.reply());
                            continue;
                        };
                        assert_eq!(input.execution, Some(terminal.execution));
                        assert_eq!((input.number, input.after), (NUMBER, 0));
                        let TypedInput::Bytes(bytes) = input.input else {
                            panic!("a command types bytes");
                        };
                        (frame.request_id, bytes)
                    }
                    Frame::Baseline(envelope) => match &envelope.request {
                        ClientRequest::Attach { terminal_id, .. } => {
                            self.attach(envelope.request_id, *terminal_id);
                            continue;
                        }
                        ClientRequest::Detach { .. } => {
                            self.respond(envelope.request_id, ServerResponse::Detached);
                            continue;
                        }
                        ClientRequest::Input { bytes, .. } => (envelope.request_id, bytes.clone()),
                        request => panic!("unexpected {request:?}"),
                    },
                };
                match then {
                    Then::TurnAway => {
                        self.refuse(request_id, DAEMON_TAKING_OVER);
                        continue;
                    }
                    Then::Leave => return,
                    Then::TakeAndLeave => {
                        self.answer(request_id, terminal.reply());
                        return;
                    }
                    Then::Tear => terminal.uncertain = NUMBER,
                    Then::TypeAndClose => closed = true,
                    Then::Type | Then::TypeAndLeave | Then::LostRecord | Then::AnotherProgram => {
                        terminal.through = NUMBER;
                    }
                }
                terminal.program.push(text);
                if matches!(then, Then::Tear | Then::TypeAndLeave) {
                    return;
                }
                match frame {
                    Frame::Named(_) => self.answer(request_id, terminal.reply()),
                    Frame::Baseline(_) => self.respond(request_id, ServerResponse::Accepted),
                }
            }
        }
    }

    /// Types [`TEXT`] over one connection after another, each to the daemon it
    /// names, and returns what came of it and what the program got.
    fn over(
        connections: &[(&str, Then)],
        capabilities: Capabilities,
    ) -> (Result<(), ControlError>, Vec<Vec<u8>>) {
        let terminal = Arc::new(Mutex::new(Terminal::default()));
        let mut typed = TypedOnce::new(TerminalId::new(), TEXT.to_vec());
        let mut outcome = Err(ControlError::ConnectionClosed);
        for (name, then) in connections {
            let (client, stream) = UnixStream::pair().unwrap();
            let daemon = Daemon {
                stream,
                proof: HostSessionProof {
                    host_session_id: "session".into(),
                    boot_id: "boot".into(),
                    host_incarnation: (*name).into(),
                },
            };
            let served = thread::spawn({
                let (then, terminal) = (*then, Arc::clone(&terminal));
                move || daemon.serve(then, capabilities, &terminal)
            });
            let mut client = ControlClient::from_stream(client).unwrap();
            outcome = client.type_awaiting_approval(&mut typed);
            drop(client);
            served.join().unwrap();
            if !outcome
                .as_ref()
                .is_err_and(ControlError::is_daemon_changing)
            {
                break;
            }
        }
        let program = std::mem::take(&mut terminal.lock().unwrap().program);
        (outcome.map_err(|error| typed.given_up(error)), program)
    }

    /// Whether the caller hears that it may have arrived, and that no other
    /// daemon can tell.
    fn is_unknown(outcome: &Result<(), ControlError>) -> bool {
        matches!(outcome, Err(error @ ControlError::Unacknowledged(_)) if !error.is_daemon_changing())
    }

    #[test]
    fn a_text_arrives_once_whenever_its_daemon_goes_away() {
        let all = Capabilities::supported();
        for first in [
            Then::TypeAndLeave,
            Then::TakeAndLeave,
            Then::Leave,
            Then::TurnAway,
        ] {
            for connections in [
                vec![("a", first), ("b", Then::Type)],
                vec![("a", first), ("b", first), ("c", Then::Type)],
                // Only the connection went away.
                vec![("a", first), ("a", Then::Type)],
            ] {
                let (outcome, program) = over(&connections, all);
                assert!(outcome.is_ok(), "{connections:?}: {outcome:?}");
                assert_eq!(program, [TEXT], "{connections:?}");
            }
        }
    }

    #[test]
    fn a_text_that_may_have_arrived_is_said_to_be_and_not_sent_again() {
        let all = Capabilities::supported();
        let (outcome, program) = over(&[("a", Then::Tear), ("b", Then::Type)], all);
        assert!(is_unknown(&outcome), "{outcome:?}");
        assert_eq!(program, [TEXT]);

        for next in [Then::LostRecord, Then::AnotherProgram] {
            let (outcome, program) = over(&[("a", Then::Leave), ("b", next)], all);
            assert!(is_unknown(&outcome), "{next:?}: {outcome:?}");
            assert!(program.is_empty(), "{next:?}");
        }

        let (outcome, program) = over(&[("a", Then::TypeAndLeave)], all);
        assert!(matches!(outcome, Err(ControlError::Unacknowledged(_))));
        assert_eq!(program, [TEXT]);
    }

    /// The first one is still on its way there when the second is turned away.
    #[test]
    fn a_text_its_daemon_turns_away_the_second_time_may_have_arrived() {
        let all = Capabilities::supported();
        let taken = [("a", Then::TakeAndLeave), ("a", Then::TurnAway)];
        let (outcome, _) = over(&taken, all);
        assert!(matches!(outcome, Err(ControlError::Unacknowledged(_))));

        let connections = [taken[0], taken[1], ("b", Then::LostRecord)];
        let (outcome, program) = over(&connections, all);
        assert!(is_unknown(&outcome), "{outcome:?}");
        assert!(program.is_empty());
    }

    #[test]
    fn a_daemon_without_a_record_is_sent_a_text_again_only_if_it_turned_it_away() {
        let older = Capabilities::supported().without(Capability::TerminalTyping);
        let (outcome, program) = over(&[("a", Then::TurnAway), ("b", Then::Type)], older);
        assert!(outcome.is_ok(), "{outcome:?}");
        assert_eq!(program, [TEXT]);

        let (outcome, program) = over(&[("a", Then::TypeAndLeave), ("b", Then::Type)], older);
        assert!(is_unknown(&outcome), "{outcome:?}");
        assert_eq!(program, [TEXT]);
    }

    #[test]
    fn a_text_that_ends_its_program_was_typed() {
        let all = Capabilities::supported();
        let (outcome, program) = over(&[("a", Then::TypeAndClose)], all);
        assert!(outcome.is_ok(), "{outcome:?}");
        assert_eq!(program, [TEXT]);
    }
}
