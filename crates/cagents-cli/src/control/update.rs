//! `cagents update`.

use super::*;
use cagents::{
    terminal_ipc::{any_version, named::StartUpdateRequest},
    update::{
        UpdateError,
        direct::{self, Answer},
        face::{Here, Question, Status, precedes},
    },
};

/// How long to wait for a background service that is being replaced.
const AWAY: Duration = Duration::from_secs(60);
/// How long a service may say that it goes nowhere before that is taken for the
/// end. One that has just started hasn't found out yet.
const UNDECIDED: Duration = Duration::from_secs(10);
/// How long a service of another protocol may take to say who it is.
const GREETING: Duration = Duration::from_secs(5);
/// How long to wait before asking a service again.
const AGAIN: Duration = Duration::from_millis(100);
/// How long to wait quietly before telling a human terminal the switch is still
/// underway. Fast switches finish before this and print nothing extra.
const STILL_WAITING: Duration = Duration::from_secs(4);

impl From<UpdateError> for AppError {
    fn from(error: UpdateError) -> Self {
        Self::new("update", error)
    }
}

/// What the background service made of the request.
#[derive(Debug, PartialEq, Eq)]
struct Asked {
    answer: Answer,
    /// The version it runs.
    running: String,
}

impl Asked {
    fn of(answer: Answer, client: &mut ControlClient) -> Self {
        // Only this answer is about that version, and asking takes a moment in
        // which Ctrl-C would leave a started update behind.
        let running = matches!(answer, Answer::Newest)
            .then(|| client.daemon_version().ok())
            .flatten()
            .unwrap_or_else(|| cagents::version().to_owned());
        Self { answer, running }
    }
}

pub(super) fn execute(version: Option<String>, back: bool) -> Result<CommandOutput, AppError> {
    let hosted = std::env::var_os(cagents::agent_execution::AUTHORITY_ENV).is_some();
    let asked = if back {
        Some(go_back(&mut service()?)?)
    } else {
        let request = StartUpdateRequest {
            version: version.clone(),
            back,
        };
        if hosted {
            Some(start_in_service(request)?)
        } else if direct::brings_its_version()? {
            None
        } else {
            ask_running(&request)?
        }
    };
    let silent = !human_output();
    let Asked { answer, running } = match asked {
        Some(Asked { answer, running }) => Asked {
            answer: direct::finish(answer, silent)?,
            running,
        },
        None => Asked {
            answer: direct::run(version.as_deref(), silent)?,
            running: cagents::version().to_owned(),
        },
    };
    match answer {
        Answer::Started(job) => Ok(output(&job.version, true, job.message.clone())),
        Answer::Switching(version) => follow(&version, back),
        Answer::Newest => Ok(match version {
            Some(version) if precedes(&version, &running) => output(
                &running,
                false,
                format!("cagents {running} is running, which is newer than {version}"),
            ),
            Some(version) => output(
                &version,
                false,
                format!("cagents {version} is already installed"),
            ),
            None => output(
                &running,
                false,
                format!("cagents {running} is the newest version"),
            ),
        }),
        Answer::Failed(reason) => Err(AppError::new("update", reason)),
    }
}

fn output(version: &str, updated: bool, human: String) -> CommandOutput {
    CommandOutput {
        command: "update",
        data: json!({ "version": version, "updated": updated }),
        human,
    }
}

/// The background service, asked as whoever runs this command.
fn service() -> Result<ControlClient, AppError> {
    let context = ServiceRequestContext::capture();
    let mut client = context.connect()?;
    if context.scoped() {
        client
            .authenticate(context.authority)
            .map_err(protocol_error)?;
    }
    Ok(client)
}

/// What a chat or terminal runs carries its session's authority, which must
/// not reach an installer. The background service starts the update for it,
/// and refuses an agent whose approvals are limited.
fn start_in_service(request: StartUpdateRequest) -> Result<Asked, AppError> {
    let socket = daemon_socket_path().map_err(|error| AppError::new("socket_path", error))?;
    start_in_service_at(&socket, &effective_authority(), &request)
}

fn start_in_service_at(
    socket: &Path,
    authority: &Authority,
    request: &StartUpdateRequest,
) -> Result<Asked, AppError> {
    let older =
        || older_than_this("Update cagents from its window, or from a terminal outside cagents.");
    let mut away = None;
    loop {
        let mut client = match ControlClient::connect(socket).and_then(|mut client| {
            if authority.token().is_some() {
                client.authenticate(authority.clone())?;
            }
            Ok(client)
        }) {
            Ok(client) => client,
            Err(ControlError::UnsupportedVersion { actual }) => {
                if let Some(asked) = by_name(socket).and_then(|here| gone_on(here, request)) {
                    return Ok(asked);
                }
                return Err(if actual < PROTOCOL_VERSION {
                    older()
                } else {
                    daemon_connection_error(ControlError::UnsupportedVersion { actual })
                });
            }
            Err(error) => {
                let changing = error.is_daemon_changing()
                    && cagents::daemon::HostLease::is_held_at(socket).unwrap_or(false);
                if !changing || away.get_or_insert_with(Instant::now).elapsed() >= AWAY {
                    return Err(protocol_error(error));
                }
                thread::sleep(AGAIN);
                continue;
            }
        };
        match client.start_update(request.clone()) {
            Ok(Some(answer)) => return Ok(Asked::of(answer, &mut client)),
            Ok(None) => return Err(older()),
            Err(error) if error.may_have_been_carried_out() => {
                return underway_as(socket, authority, request)
                    .ok_or_else(|| protocol_error(error));
            }
            Err(error) => {
                let changing = error.is_daemon_changing()
                    && cagents::daemon::HostLease::is_held_at(socket).unwrap_or(false);
                if !changing || away.get_or_insert_with(Instant::now).elapsed() >= AWAY {
                    return Err(protocol_error(error));
                }
                thread::sleep(AGAIN);
            }
        }
    }
}

/// Goes back to the version that the service names. Naming it keeps a second
/// request from going on to yet another one.
fn go_back(client: &mut ControlClient) -> Result<Asked, AppError> {
    let older = || older_than_this("It can't go back to an earlier version.");
    let status = client
        .update_status(Question::default())
        .map_err(protocol_error)?
        .ok_or_else(older)?;
    let Here { running, back, .. } = status.here;
    let version = back.ok_or_else(|| {
        AppError::new(
            "update",
            "There is no earlier version on this computer to go back to",
        )
    })?;
    let request = StartUpdateRequest {
        version: Some(version.clone()),
        back: true,
    };
    let answer = match client.start_update(request) {
        Ok(answer) => answer.ok_or_else(older)?,
        // It may be on its way already, which its status tells.
        Err(error) if error.may_have_been_carried_out() => Answer::Switching(version),
        Err(error) => return Err(protocol_error(error)),
    };
    Ok(Asked { answer, running })
}

/// Asks the service that runs: only it knows whether it has just switched, or
/// can switch by itself. `None` if no service can tell, because none runs, or
/// it is older than this command, doesn't know the question or doesn't answer.
fn ask_running(request: &StartUpdateRequest) -> Result<Option<Asked>, AppError> {
    let socket = daemon_socket_path().map_err(|error| AppError::new("socket_path", error))?;
    ask_at(&socket, request)
}

fn ask_at(socket: &Path, request: &StartUpdateRequest) -> Result<Option<Asked>, AppError> {
    let mut away = None;
    loop {
        let error = match ControlClient::connect(socket) {
            Ok(mut client) => match client.start_update(request.clone()) {
                Ok(answer) => return Ok(answer.map(|answer| Asked::of(answer, &mut client))),
                Err(error) if error.may_have_been_carried_out() => {
                    return Ok(underway_as(socket, &Authority::default(), request));
                }
                Err(error) if error.is_daemon_changing() => error,
                Err(error) if error.failure_class().is_some() => {
                    return Err(protocol_error(error));
                }
                Err(_) => return Ok(underway_as(socket, &Authority::default(), request)),
            },
            Err(ControlError::UnsupportedVersion { .. }) => {
                return Ok(by_name(socket).and_then(|here| gone_on(here, request)));
            }
            Err(error) => error,
        };
        // While one service takes over from another, somebody holds the lease,
        // and the next service can be asked the same.
        let changing = error.is_daemon_changing()
            && cagents::daemon::HostLease::is_held_at(socket).unwrap_or(false);
        if !changing || away.get_or_insert_with(Instant::now).elapsed() >= AWAY {
            return Ok(None);
        }
        thread::sleep(AGAIN);
    }
}

/// Whether the service took the request, although its answer didn't arrive or
/// couldn't be read. Polls status across a takeover gap while the lease is held
/// rather than letting callers re-send `start_update`.
fn underway_as(
    socket: &Path,
    authority: &Authority,
    request: &StartUpdateRequest,
) -> Option<Asked> {
    let mut away = None;
    loop {
        let error = match stands(socket, authority, Question::default()) {
            Ok(status) => return gone_on(status?.here, request),
            Err(ControlError::UnsupportedVersion { .. }) => {
                return by_name(socket).and_then(|here| gone_on(here, request));
            }
            Err(error) => error,
        };
        let changing = error.is_daemon_changing()
            && cagents::daemon::HostLease::is_held_at(socket).unwrap_or(false);
        if !changing || away.get_or_insert_with(Instant::now).elapsed() >= AWAY {
            return None;
        }
        thread::sleep(AGAIN);
    }
}

/// Whether this computer goes on to what `request` asks for, or a later
/// version, or already went there: this command may still be the version from
/// before.
fn gone_on(here: Here, request: &StartUpdateRequest) -> Option<Asked> {
    let own = cagents::version();
    let wanted = request.version.as_deref().unwrap_or(own);
    if request.version.is_some() && !precedes(own, wanted) {
        // Somebody wants this version, or an earlier one, whatever runs.
        return None;
    }
    let does = |version: &String| !precedes(version, own) && !precedes(version, wanted);
    let Here {
        running, updating, ..
    } = here;
    let answer = match updating.filter(does) {
        Some(version) => Answer::Switching(version),
        None if does(&running) && precedes(own, &running) => Answer::Newest,
        None => return None,
    };
    Some(Asked { answer, running })
}

fn older_than_this(rest: &str) -> AppError {
    AppError::new(
        "unsupported",
        format!("An older version of cagents is still running. {rest}"),
    )
}

#[derive(Clone, Copy)]
struct FollowWait {
    away: Duration,
    undecided: Duration,
    again: Duration,
    still_waiting: Duration,
}

const FOLLOW_WAIT: FollowWait = FollowWait {
    away: AWAY,
    undecided: UNDECIDED,
    again: AGAIN,
    still_waiting: STILL_WAITING,
};

/// Tracks the single calm progress line a human terminal sees if a switch takes
/// longer than [`STILL_WAITING`].
#[derive(Debug)]
struct Progress {
    human: bool,
    version: String,
    back: bool,
    started: Instant,
    still_waiting: Duration,
    announced: bool,
}

impl Progress {
    fn new(
        human: bool,
        version: &str,
        back: bool,
        started: Instant,
        still_waiting: Duration,
    ) -> Self {
        Self {
            human,
            version: version.to_owned(),
            back,
            started,
            still_waiting,
            announced: false,
        }
    }

    /// How long remains until the calm progress line is due, if one may still
    /// be printed.
    fn until_notice(&self, now: Instant) -> Option<Duration> {
        (self.human && !self.announced).then(|| {
            self.still_waiting
                .saturating_sub(now.saturating_duration_since(self.started))
        })
    }

    /// Returns the calm status line at most once, once the wait has lasted at
    /// least `still_waiting` in a human terminal.
    fn still_switching(&mut self, now: Instant) -> Option<String> {
        if !self.human
            || self.announced
            || now.saturating_duration_since(self.started) < self.still_waiting
        {
            return None;
        }
        self.announced = true;
        let action = if self.back {
            "Still going back to"
        } else {
            "Still switching to"
        };
        Some(format!("{action} cagents {}…", self.version))
    }
}

fn hold_duration(idle: Option<Instant>, progress: &Progress, now: Instant) -> Duration {
    if idle.is_some() {
        return Duration::from_secs(1);
    }
    match progress.until_notice(now) {
        Some(remaining) => {
            let seconds = remaining
                .as_secs()
                .saturating_add(u64::from(remaining.subsec_nanos() > 0))
                .max(1);
            Duration::from_secs(seconds).min(Question::HOLD)
        }
        None => Question::HOLD,
    }
}

/// Waits until this computer runs `version`, across the end of the service that
/// was asked and the start of the next.
fn follow(version: &str, back: bool) -> Result<CommandOutput, AppError> {
    if human_output() {
        let what = if back { "Going back" } else { "Updating" };
        eprintln!("{what} to cagents {version}");
    }
    let socket = daemon_socket_path().map_err(|error| AppError::new("socket_path", error))?;
    follow_at(&socket, &effective_authority(), version, back)
}

fn follow_at(
    socket: &Path,
    authority: &Authority,
    version: &str,
    back: bool,
) -> Result<CommandOutput, AppError> {
    follow_at_with(
        socket,
        authority,
        version,
        back,
        human_output(),
        FOLLOW_WAIT,
        |line| eprintln!("{line}"),
    )
}

fn follow_at_with(
    socket: &Path,
    authority: &Authority,
    version: &str,
    back: bool,
    human: bool,
    wait: FollowWait,
    mut notice: impl FnMut(&str),
) -> Result<CommandOutput, AppError> {
    let mut known = None;
    // Since when no service serves, and since when the one that does goes
    // nowhere.
    let mut away: Option<Instant> = None;
    let mut idle: Option<Instant> = None;
    let mut progress = Progress::new(human, version, back, Instant::now(), wait.still_waiting);
    loop {
        let hold = hold_duration(idle, &progress, Instant::now());
        let question = Question {
            known: known.clone(),
            told: None,
            hold_seconds: hold.as_secs(),
        };
        let said = stands(socket, authority, question);
        if let Err(ControlError::UnsupportedVersion { .. }) = &said
            && let Some(Here {
                running,
                updating: None,
                ..
            }) = by_name(socket)
        {
            if running == version || (!back && precedes(version, &running)) {
                return Ok(output(
                    &running,
                    true,
                    format!("cagents {running} is running"),
                ));
            }
            if idle.get_or_insert_with(Instant::now).elapsed() >= wait.undecided {
                return Err(goes_on(&running));
            }
            away = None;
            thread::sleep(wait.again);
            continue;
        }
        match said {
            Ok(Some(status)) => {
                away = None;
                match arrived(&status, version, back) {
                    Some(Ok(())) => {
                        return Ok(output(&status.here.running, true, arrival(&status, back)));
                    }
                    Some(Err(reason)) => return Err(AppError::new("update", reason)),
                    None if status.here.updating.is_some() => {
                        idle = None;
                        if let Some(line) = progress.still_switching(Instant::now()) {
                            notice(&line);
                        }
                    }
                    None if idle.get_or_insert_with(Instant::now).elapsed() < wait.undecided => {}
                    None => {
                        let Here {
                            running, trouble, ..
                        } = status.here;
                        return Err(trouble.map_or_else(
                            || goes_on(&running),
                            |trouble| AppError::new("update", trouble),
                        ));
                    }
                }
                known = Some(status.revision);
            }
            Ok(None) => {
                return Err(older_than_this(
                    "It can't report how the update went. Open cagents to see which version is running.",
                ));
            }
            Err(error) if !error.is_daemon_changing() && error.failure_class().is_some() => {
                return Err(protocol_error(error));
            }
            Err(_) if away.get_or_insert_with(Instant::now).elapsed() < wait.away => {
                if let Some(line) = progress.still_switching(Instant::now()) {
                    notice(&line);
                }
            }
            Err(_) => return Err(did_not_return()),
        }
        // Also for a service that answers at once although nothing is new.
        thread::sleep(wait.again);
    }
}

fn arrived(status: &Status, version: &str, back: bool) -> Option<Result<(), String>> {
    if let Some(outcome) = status.arrived(version) {
        return Some(outcome);
    }
    (!back && status.here.updating.is_none() && precedes(version, &status.here.running))
        .then_some(Ok(()))
}

fn did_not_return() -> AppError {
    AppError::new(
        "daemon_connection",
        "Your chats and terminals are saved, but cagents didn't finish restarting. Open cagents to start it.",
    )
}

fn goes_on(running: &str) -> AppError {
    AppError::new(
        "update",
        format!(
            "Your work is still running on cagents {running}. The update didn't start; run `cagents update` to try again."
        ),
    )
}

/// What the service behind `socket` says, whichever serves by now. None is
/// started for it.
fn stands(
    socket: &Path,
    authority: &Authority,
    question: Question,
) -> Result<Option<Status>, ControlError> {
    let mut client = ControlClient::connect(socket)?;
    if authority.token().is_some() {
        client.authenticate(authority.clone())?;
    }
    client.update_status(question)
}

/// A service of another protocol still says which version it is and whether it
/// serves yet, but not whether that version has proven itself. One that ends
/// closes the connection instead, as one from before 0.2.20 always does.
fn by_name(socket: &Path) -> Option<Here> {
    let deadline = Instant::now() + GREETING;
    let ask = || any_version::hello(socket, deadline).ok();
    let again = || {
        thread::sleep(AGAIN);
        ask()
    };
    let hello = ask().or_else(again).or_else(again)?;
    Some(Here {
        updating: (!hello.serving).then(|| hello.version.clone()),
        running: hello.version,
        ..Here::default()
    })
}

fn arrival(status: &Status, back: bool) -> String {
    let version = &status.here.running;
    let headline = if back {
        format!("cagents {version} is back")
    } else {
        match status.computer_counts() {
            Some((done, total)) if done == total && total == 2 => {
                format!("Both computers run cagents {version}")
            }
            Some((done, total)) if done == total => {
                format!("All {total} computers run cagents {version}")
            }
            Some((done, total)) => {
                format!("Updated to cagents {version} ({done} of {total} computers)")
            }
            None => format!("Updated to cagents {version}"),
        }
    };
    let mut lines = vec![headline];
    lines.extend(status.exceptions());
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use cagents::{
        model::HostSessionProof,
        terminal_ipc::{
            FrameCodec, MAX_FRAME_BYTES, ProtocolError,
            any_version::Hello,
            capabilities::Capabilities,
            named::{
                Frame, NamedEnvelope, Operation, StartUpdate, StartUpdateReply, UpdateStatus,
                UpdateStatusReply,
            },
        },
    };
    use std::{
        fs::{self, File},
        os::unix::net::UnixStream,
    };

    /// Later than whatever version this command is.
    const NEXT: &str = "999.0.1";

    /// One connection, as the service sees it.
    struct Wire {
        stream: UnixStream,
        /// The request that wants an answer.
        request: u64,
    }

    impl Wire {
        fn proof() -> HostSessionProof {
            HostSessionProof {
                host_session_id: "session".into(),
                boot_id: "boot".into(),
                host_incarnation: "incarnation".into(),
            }
        }

        fn envelope(&self, version: u16, message: ServerMessage) -> ServerEnvelope {
            ServerEnvelope {
                version,
                request_id: Some(self.request),
                proof: Self::proof(),
                message,
            }
        }

        fn met(&mut self) {
            let hello = read_frame::<ClientEnvelope>(&mut self.stream);
            self.request = hello.unwrap().unwrap().request_id;
        }

        /// Lets the client in and says what else it can ask.
        fn greet(&mut self, offers: Capabilities) {
            self.met();
            let response = ServerResponse::Connected {
                proof: Self::proof(),
                resumed: Vec::new(),
            };
            let welcome = self.envelope(PROTOCOL_VERSION, ServerMessage::Response { response });
            write_frame(&mut self.stream, &offers.with_frame(welcome)).unwrap();
        }

        fn asked<R: Operation>(&mut self) -> R {
            let Some(Frame::Named(request)) = FrameCodec::new(MAX_FRAME_BYTES)
                .read_decoding(&mut self.stream, Frame::<ClientEnvelope>::decode)
                .unwrap()
            else {
                panic!("only updates are asked about");
            };
            self.request = request.request_id;
            request.decode_payload().unwrap()
        }

        fn answer<R: Operation>(&mut self, payload: impl serde::Serialize) {
            let reply = NamedEnvelope::new(
                PROTOCOL_VERSION,
                self.request,
                Self::proof(),
                R::CAPABILITY,
                payload,
            );
            write_frame(&mut self.stream, &reply.unwrap().wire()).unwrap();
        }

        fn refuse(&mut self, version: u16, code: ProtocolErrorCode) {
            let error = ProtocolError::new(code, "Not now", false);
            let refusal = self.envelope(version, ServerMessage::Error(error));
            write_frame(&mut self.stream, &refusal).unwrap();
        }
    }

    type Connection = Box<dyn FnOnce(&mut Wire) + Send>;

    /// Serves `connections` one after the other, then nobody listens.
    fn serve(socket: &Path, connections: Vec<Connection>) -> thread::JoinHandle<()> {
        let listener = cagents::descriptor::bind(socket).unwrap();
        let socket = socket.to_owned();
        thread::spawn(move || {
            for connection in connections {
                let (stream, _) = cagents::descriptor::accept(&listener).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                connection(&mut Wire { stream, request: 0 });
            }
            fs::remove_file(socket).unwrap();
        })
    }

    fn asked() -> StartUpdateRequest {
        StartUpdateRequest {
            version: Some("999.0.0".into()),
            back: false,
        }
    }

    /// Takes the request to update, and does `then`.
    fn takes(then: impl FnOnce(&mut Wire) + Send + 'static) -> Connection {
        Box::new(|wire| {
            wire.greet(Capabilities::only(StartUpdate::CAPABILITY));
            assert_eq!(wire.asked::<StartUpdate>().0, asked());
            then(wire);
        })
    }

    fn answers(answer: Answer) -> Connection {
        takes(|wire| wire.answer::<StartUpdate>(StartUpdateReply(answer)))
    }

    fn refuses(code: ProtocolErrorCode) -> Connection {
        takes(move |wire| wire.refuse(PROTOCOL_VERSION, code))
    }

    /// Is from before updates were asked for.
    fn unaware() -> Connection {
        Box::new(|wire| wire.greet(Capabilities::default()))
    }

    /// Answers in a way this command can't read.
    fn mumbles() -> Connection {
        takes(|wire| wire.answer::<StartUpdate>(0_u8))
    }

    fn stands_at(here: Here) -> Connection {
        Box::new(|wire| {
            wire.greet(Capabilities::only(UpdateStatus::CAPABILITY));
            wire.asked::<UpdateStatus>();
            let status = Status {
                here,
                ..Status::default()
            };
            wire.answer::<UpdateStatus>(UpdateStatusReply(status));
        })
    }

    /// A service that speaks another protocol turns the client away.
    fn foreign() -> Connection {
        Box::new(|wire| {
            wire.met();
            wire.refuse(PROTOCOL_VERSION + 1, ProtocolErrorCode::UnsupportedVersion);
        })
    }

    /// Any service says who it is.
    fn named(version: &str, serving: bool) -> Connection {
        let hello = Hello {
            version: version.into(),
            serving,
            ..Hello::default()
        };
        Box::new(|wire| {
            let question = FrameCodec::new(MAX_FRAME_BYTES)
                .read_decoding(&mut wire.stream, |payload| {
                    Ok(any_version::is_any_version(payload))
                });
            assert_eq!(question.unwrap(), Some(true));
            let answer = any_version::Answer {
                hello: Some(hello),
                ..any_version::Answer::default()
            };
            any_version::write_any_version(&mut wire.stream, &answer).unwrap();
        })
    }

    /// What `ask` learns from a service that takes exactly `connections`.
    fn learns<T>(socket: &Path, connections: Vec<Connection>, ask: impl FnOnce() -> T) -> T {
        let served = (!connections.is_empty()).then(|| serve(socket, connections));
        let learned = ask();
        if let Some(served) = served {
            served.join().unwrap();
        }
        learned
    }

    fn switching(version: &str) -> Option<Answer> {
        Some(Answer::Switching(version.into()))
    }

    #[test]
    fn a_service_that_can_tell_decides_and_any_other_is_left_out() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("cagentsd.sock");
        let ask = |connections| {
            learns(&socket, connections, || ask_at(&socket, &asked()))
                .map(|asked| asked.map(|asked| asked.answer))
        };

        assert_eq!(ask(vec![]).unwrap(), None);
        assert_eq!(ask(vec![unaware()]).unwrap(), None);
        let accepted = ask(vec![answers(Answer::Switching(NEXT.into()))]);
        assert_eq!(accepted.unwrap(), switching(NEXT));
        let refused = ask(vec![refuses(ProtocolErrorCode::PermissionDenied)]).unwrap_err();
        assert_eq!(refused.message, "Not now");
        // It stops for good: nobody holds its lease.
        let stopping = || refuses(ProtocolErrorCode::DaemonShutdownCommitted);
        assert_eq!(ask(vec![stopping()]).unwrap(), None);

        let lease = File::create(directory.path().join("cagentsd.lock")).unwrap();
        lease.try_lock().unwrap();
        let next = ask(vec![stopping(), answers(Answer::Newest)]);
        assert_eq!(next.unwrap(), Some(Answer::Newest));
    }

    #[test]
    fn an_update_goes_on_although_its_answer_was_lost() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("cagentsd.sock");
        let ask = |connections| {
            learns(&socket, connections, || ask_at(&socket, &asked()))
                .unwrap()
                .map(|asked| asked.answer)
        };
        let here = |running: &str, updating: Option<&str>| {
            stands_at(Here {
                running: running.into(),
                updating: updating.map(Into::into),
                ..Here::default()
            })
        };
        let own = cagents::version();

        // The service takes it further than it was asked to.
        assert_eq!(ask(vec![mumbles(), here(own, Some(NEXT))]), switching(NEXT));
        assert_eq!(ask(vec![mumbles(), here(NEXT, None)]), Some(Answer::Newest));
        // It goes elsewhere, or nowhere.
        assert_eq!(ask(vec![mumbles(), here(own, Some("0.0.1"))]), None);
        assert_eq!(ask(vec![mumbles(), here(own, None)]), None);

        // The next version speaks another protocol.
        let lease = File::create(directory.path().join("cagentsd.lock")).unwrap();
        lease.try_lock().unwrap();
        let gone = || takes(|_| ());
        assert_eq!(
            ask(vec![gone(), foreign(), named(NEXT, false)]),
            switching(NEXT)
        );
        assert_eq!(
            ask(vec![gone(), foreign(), named(NEXT, true)]),
            Some(Answer::Newest)
        );
    }

    #[test]
    fn a_service_from_before_this_command_does_not_decide() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("cagentsd.sock");
        for serving in [false, true] {
            let connections = vec![foreign(), named("0.0.1", serving)];
            let answer = learns(&socket, connections, || ask_at(&socket, &asked()));
            assert_eq!(answer.unwrap(), None);
        }
        // Whoever names a version that this one is past gets it.
        let earlier = StartUpdateRequest {
            version: Some("0.0.2".into()),
            back: false,
        };
        let answer = learns(&socket, vec![foreign(), named(NEXT, true)], || {
            ask_at(&socket, &earlier)
        });
        assert_eq!(answer.unwrap(), None);
        // Before 0.2.20 none says who it is.
        let silent: Connection = Box::new(|_| ());
        let answer = learns(&socket, vec![foreign(), silent], || {
            ask_at(&socket, &asked())
        });
        assert_eq!(answer.unwrap(), None);
    }

    #[test]
    fn a_switch_to_another_protocol_ends_once_that_version_serves() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("cagentsd.sock");
        let connections = vec![foreign(), named(NEXT, false), foreign(), named(NEXT, true)];
        let arrived = learns(&socket, connections, || {
            follow_at(&socket, &Authority::default(), NEXT, false)
        })
        .unwrap();
        // Whether it stays isn't known yet, so nothing says that it does.
        assert_eq!(arrived.human, format!("cagents {NEXT} is running"));
        assert_eq!(arrived.data["updated"], true);
    }

    #[test]
    fn going_back_names_the_version_that_the_service_would_go_back_to() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("cagentsd.sock");
        let service = |back: Option<&'static str>, then: fn(&mut Wire)| -> Connection {
            Box::new(move |wire| {
                let offers = Capabilities::only(UpdateStatus::CAPABILITY);
                wire.greet(offers.with(StartUpdate::CAPABILITY));
                wire.asked::<UpdateStatus>();
                let here = Here {
                    running: NEXT.into(),
                    back: back.map(Into::into),
                    ..Here::default()
                };
                wire.answer::<UpdateStatus>(UpdateStatusReply(Status {
                    here,
                    ..Status::default()
                }));
                if let Some(back) = back {
                    let request = wire.asked::<StartUpdate>().0;
                    assert_eq!(request.version.as_deref(), Some(back));
                    assert!(request.back);
                    then(wire);
                }
            })
        };
        let go = |connection| {
            learns(&socket, vec![connection], || {
                go_back(&mut ControlClient::connect(&socket).unwrap())
            })
        };

        let accepted = go(service(Some("999.0.0"), |wire| {
            let answer = Answer::Switching("999.0.0".into());
            wire.answer::<StartUpdate>(StartUpdateReply(answer));
        }));
        let expected = Asked {
            answer: Answer::Switching("999.0.0".into()),
            running: NEXT.into(),
        };
        assert_eq!(accepted.unwrap(), expected);
        // The service was gone before it could answer.
        let lost = go(service(Some("999.0.0"), |_| ()));
        assert_eq!(lost.unwrap(), expected);
        let refused = go(service(Some("999.0.0"), |wire| {
            wire.refuse(PROTOCOL_VERSION, ProtocolErrorCode::PermissionDenied);
        }));
        assert_eq!(refused.unwrap_err().message, "Not now");
        let nothing = go(service(None, |_| ()));
        assert_eq!(
            nothing.unwrap_err().message,
            "There is no earlier version on this computer to go back to"
        );
    }

    fn stands_refusing(code: ProtocolErrorCode) -> Connection {
        Box::new(move |wire| {
            wire.greet(Capabilities::only(UpdateStatus::CAPABILITY));
            wire.asked::<UpdateStatus>();
            wire.refuse(PROTOCOL_VERSION, code);
        })
    }

    #[test]
    fn hosted_press_retries_through_a_switch_and_follows_lost_reply() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("cagentsd.sock");
        let lease = File::create(directory.path().join("cagentsd.lock")).unwrap();
        lease.try_lock().unwrap();
        let stopping = || refuses(ProtocolErrorCode::DaemonShutdownCommitted);
        let accepted = learns(
            &socket,
            vec![stopping(), answers(Answer::Switching(NEXT.into()))],
            || start_in_service_at(&socket, &Authority::default(), &asked()),
        )
        .unwrap();
        assert_eq!(accepted.answer, Answer::Switching(NEXT.into()));

        // When the old service disconnects after accepting the press, poll
        // status across transient takeover errors rather than re-sending
        // start_update.
        let gone = || takes(|_| ());
        let running_next = stands_at(Here {
            running: NEXT.into(),
            updating: Some(NEXT.into()),
            ..Here::default()
        });
        let followed = learns(
            &socket,
            vec![
                gone(),
                stands_refusing(ProtocolErrorCode::DaemonShutdownCommitted),
                running_next,
            ],
            || start_in_service_at(&socket, &Authority::default(), &asked()),
        )
        .unwrap();
        assert_eq!(followed.answer, Answer::Switching(NEXT.into()));
    }

    #[test]
    fn unhosted_lost_reply_polls_status_across_switch_gap_without_resending() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("cagentsd.sock");
        let lease = File::create(directory.path().join("cagentsd.lock")).unwrap();
        lease.try_lock().unwrap();
        let gone = || takes(|_| ());
        let running_next = stands_at(Here {
            running: NEXT.into(),
            updating: Some(NEXT.into()),
            ..Here::default()
        });
        let followed = learns(
            &socket,
            vec![
                gone(),
                stands_refusing(ProtocolErrorCode::DaemonShutdownCommitted),
                running_next,
            ],
            || ask_at(&socket, &asked()),
        )
        .unwrap()
        .unwrap();
        assert_eq!(followed.answer, Answer::Switching(NEXT.into()));
    }

    #[test]
    fn forward_follow_succeeds_when_superseded_by_a_newer_version() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("cagentsd.sock");
        let newer = "999.0.2";
        let arrived = learns(
            &socket,
            vec![stands_at(Here {
                running: newer.into(),
                updating: None,
                ..Here::default()
            })],
            || follow_at(&socket, &Authority::default(), NEXT, false),
        )
        .unwrap();
        assert_eq!(arrived.human, format!("Updated to cagents {newer}"));
        assert_eq!(arrived.data["version"], newer);
        assert_eq!(arrived.data["updated"], true);
    }

    #[test]
    fn plain_errors_avoid_machinery_jargon_and_guide_recovery() {
        let older = older_than_this("It can't go back to an earlier version.");
        assert_eq!(older.kind, "unsupported");
        assert_eq!(
            older.message,
            "An older version of cagents is still running. It can't go back to an earlier version."
        );
        assert!(!older.message.contains("background service"));

        let stayed = goes_on("0.2.20");
        assert_eq!(stayed.kind, "update");
        assert_eq!(
            stayed.message,
            "Your work is still running on cagents 0.2.20. The update didn't start; run `cagents update` to try again."
        );

        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("cagentsd.sock");
        let fast_timeout = FollowWait {
            away: Duration::ZERO,
            undecided: Duration::ZERO,
            again: Duration::from_millis(1),
            still_waiting: STILL_WAITING,
        };

        // Missing service after the away window reports saved work without raw
        // transport tails or "background service".
        let mut notices = Vec::new();
        let missing = follow_at_with(
            &socket,
            &Authority::default(),
            NEXT,
            false,
            true,
            fast_timeout,
            |line| notices.push(line.to_owned()),
        )
        .err()
        .expect("missing service should fail");
        assert_eq!(missing.kind, "daemon_connection");
        assert_eq!(
            missing.message,
            "Your chats and terminals are saved, but cagents didn't finish restarting. Open cagents to start it."
        );
        assert!(!missing.message.contains("background service"));
        assert!(notices.is_empty());

        // An undecided service that never starts updating reports `goes_on`.
        let unchanged = learns(
            &socket,
            vec![stands_at(Here {
                running: "0.2.20".into(),
                updating: None,
                ..Here::default()
            })],
            || {
                follow_at_with(
                    &socket,
                    &Authority::default(),
                    NEXT,
                    false,
                    true,
                    fast_timeout,
                    |_| (),
                )
            },
        )
        .err()
        .expect("undecided service should fail");
        assert_eq!(unchanged.kind, "update");
        assert_eq!(unchanged.message, stayed.message);

        // An older service lacking UpdateStatus uses the plain older message.
        let legacy = learns(&socket, vec![unaware()], || {
            follow_at_with(
                &socket,
                &Authority::default(),
                NEXT,
                false,
                true,
                fast_timeout,
                |_| (),
            )
        })
        .err()
        .expect("legacy service should fail");
        assert_eq!(legacy.kind, "unsupported");
        assert_eq!(
            legacy.message,
            "An older version of cagents is still running. It can't report how the update went. Open cagents to see which version is running."
        );
        assert!(!legacy.message.contains("background service"));

        // Hosted update and rollback against an older service also avoid
        // "background service".
        let hosted_legacy = learns(&socket, vec![unaware()], || {
            start_in_service_at(&socket, &Authority::default(), &asked())
        })
        .unwrap_err();
        assert_eq!(hosted_legacy.kind, "unsupported");
        assert_eq!(
            hosted_legacy.message,
            "An older version of cagents is still running. Update cagents from its window, or from a terminal outside cagents."
        );

        let back_legacy = learns(&socket, vec![unaware()], || {
            go_back(&mut ControlClient::connect(&socket).unwrap())
        })
        .unwrap_err();
        assert_eq!(back_legacy.kind, "unsupported");
        assert_eq!(
            back_legacy.message,
            "An older version of cagents is still running. It can't go back to an earlier version."
        );
    }

    #[test]
    fn progress_is_quiet_when_fast_and_speaks_once_when_slow() {
        let started = Instant::now();

        // Fast human switches stay silent; hold stays bounded to the notice window.
        let mut forward = Progress::new(true, "0.2.21", false, started, STILL_WAITING);
        assert_eq!(forward.still_switching(started), None);
        assert_eq!(
            hold_duration(None, &forward, started + Duration::from_millis(500)),
            Duration::from_secs(4)
        );
        assert_eq!(
            forward.still_switching(started + Duration::from_millis(3999)),
            None
        );
        assert_eq!(
            hold_duration(None, &forward, started + Duration::from_millis(3999)),
            Duration::from_secs(1)
        );

        // Once the threshold passes, emit one calm line and never repeat.
        assert_eq!(
            forward.still_switching(started + STILL_WAITING),
            Some("Still switching to cagents 0.2.21…".into())
        );
        assert_eq!(
            forward.still_switching(started + Duration::from_secs(10)),
            None
        );
        assert_eq!(
            hold_duration(None, &forward, started + Duration::from_secs(10)),
            Question::HOLD
        );

        // Going back uses matching phrasing and still prints at most once.
        let mut rollback = Progress::new(true, "0.2.20", true, started, STILL_WAITING);
        assert_eq!(
            rollback.still_switching(started + STILL_WAITING),
            Some("Still going back to cagents 0.2.20…".into())
        );
        assert_eq!(
            rollback.still_switching(started + Duration::from_secs(12)),
            None
        );

        // Non-human (--json) output stays completely silent and holds normally.
        let mut json_mode = Progress::new(false, "0.2.21", false, started, STILL_WAITING);
        assert_eq!(json_mode.still_switching(started), None);
        assert_eq!(json_mode.still_switching(started + STILL_WAITING), None);
        assert_eq!(
            json_mode.still_switching(started + Duration::from_secs(30)),
            None
        );
        assert_eq!(hold_duration(None, &json_mode, started), Question::HOLD);
    }

    #[test]
    fn follow_emits_calm_progress_once_only_when_human_and_slow() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("cagentsd.sock");
        let switching_next = || {
            stands_at(Here {
                running: "0.2.20".into(),
                updating: Some(NEXT.into()),
                ..Here::default()
            })
        };
        let arrived_next = || {
            stands_at(Here {
                running: NEXT.into(),
                updating: None,
                ..Here::default()
            })
        };

        // Fast human switch (< 4 s) emits nothing extra.
        let mut fast_notices = Vec::new();
        let fast_wait = FollowWait {
            again: Duration::from_millis(1),
            ..FOLLOW_WAIT
        };
        let fast = learns(&socket, vec![switching_next(), arrived_next()], || {
            follow_at_with(
                &socket,
                &Authority::default(),
                NEXT,
                false,
                true,
                fast_wait,
                |line| fast_notices.push(line.to_owned()),
            )
        })
        .unwrap();
        assert_eq!(fast.human, format!("Updated to cagents {NEXT}"));
        assert!(fast_notices.is_empty());

        // Slow human switch emits once across repeated switching + away polls.
        let slow_wait = FollowWait {
            away: Duration::from_secs(5),
            undecided: Duration::from_secs(5),
            again: Duration::from_millis(1),
            still_waiting: Duration::ZERO,
        };
        let mut slow_notices = Vec::new();
        let slow = learns(
            &socket,
            vec![
                switching_next(),
                stands_refusing(ProtocolErrorCode::DaemonShutdownCommitted),
                switching_next(),
                arrived_next(),
            ],
            || {
                follow_at_with(
                    &socket,
                    &Authority::default(),
                    NEXT,
                    false,
                    true,
                    slow_wait,
                    |line| slow_notices.push(line.to_owned()),
                )
            },
        )
        .unwrap();
        assert_eq!(slow.human, format!("Updated to cagents {NEXT}"));
        assert_eq!(
            slow_notices,
            vec![format!("Still switching to cagents {NEXT}…")]
        );

        // Slow human rollback across an away gap emits the rollback line once.
        let previous = "999.0.0";
        let mut back_notices = Vec::new();
        let went_back = learns(
            &socket,
            vec![
                stands_refusing(ProtocolErrorCode::DaemonShutdownCommitted),
                stands_at(Here {
                    running: previous.into(),
                    updating: None,
                    ..Here::default()
                }),
            ],
            || {
                follow_at_with(
                    &socket,
                    &Authority::default(),
                    previous,
                    true,
                    true,
                    slow_wait,
                    |line| back_notices.push(line.to_owned()),
                )
            },
        )
        .unwrap();
        assert_eq!(went_back.human, format!("cagents {previous} is back"));
        assert_eq!(
            back_notices,
            vec![format!("Still going back to cagents {previous}…")]
        );

        // Slow switch with non-human (--json) output emits nothing to stderr.
        let mut json_notices = Vec::new();
        let silent = learns(
            &socket,
            vec![
                switching_next(),
                stands_refusing(ProtocolErrorCode::DaemonShutdownCommitted),
                arrived_next(),
            ],
            || {
                follow_at_with(
                    &socket,
                    &Authority::default(),
                    NEXT,
                    false,
                    false,
                    slow_wait,
                    |line| json_notices.push(line.to_owned()),
                )
            },
        )
        .unwrap();
        assert_eq!(silent.data["version"], NEXT);
        assert_eq!(silent.data["updated"], true);
        assert!(json_notices.is_empty());
    }

    #[test]
    fn arrival_reports_linked_computer_counts_and_keeps_single_and_rollback_unchanged() {
        use cagents::update::face::Computer;

        let computer = |name: &str, state: &str| Computer {
            name: name.into(),
            state: state.into(),
            says: None,
        };
        let status_with = |computers: Vec<Computer>| Status {
            here: Here {
                running: "0.2.21".into(),
                ..Here::default()
            },
            computers,
            ..Status::default()
        };

        // Single computer (and apart-only): unchanged.
        assert_eq!(
            arrival(&status_with(vec![]), false),
            "Updated to cagents 0.2.21"
        );
        assert_eq!(
            arrival(
                &status_with(vec![computer("server", Computer::APART)]),
                false
            ),
            "Updated to cagents 0.2.21"
        );

        // Two computers: partial and complete.
        assert_eq!(
            arrival(
                &status_with(vec![computer("laptop", Computer::ASLEEP)]),
                false
            ),
            "Updated to cagents 0.2.21 (1 of 2 computers)\nlaptop updates when it's back"
        );
        assert_eq!(
            arrival(
                &status_with(vec![computer("laptop", Computer::UPDATED)]),
                false
            ),
            "Both computers run cagents 0.2.21"
        );

        // Three computers: partial (1 of 3, 2 of 3) and complete.
        assert_eq!(
            arrival(
                &status_with(vec![
                    computer("workstation", "updating"),
                    computer("laptop", Computer::ASLEEP),
                ]),
                false
            ),
            "Updated to cagents 0.2.21 (1 of 3 computers)\nlaptop updates when it's back"
        );
        assert_eq!(
            arrival(
                &status_with(vec![
                    computer("workstation", Computer::UPDATED),
                    computer("laptop", Computer::ASLEEP),
                    computer("server", Computer::APART),
                ]),
                false
            ),
            "Updated to cagents 0.2.21 (2 of 3 computers)\nlaptop updates when it's back"
        );
        assert_eq!(
            arrival(
                &status_with(vec![
                    computer("workstation", Computer::UPDATED),
                    computer("laptop", Computer::UPDATED),
                ]),
                false
            ),
            "All 3 computers run cagents 0.2.21"
        );

        // Going back keeps its own line.
        assert_eq!(
            arrival(
                &status_with(vec![
                    computer("workstation", Computer::UPDATED),
                    computer("laptop", Computer::ASLEEP),
                ]),
                true
            ),
            "cagents 0.2.21 is back\nlaptop updates when it's back"
        );
    }
}
