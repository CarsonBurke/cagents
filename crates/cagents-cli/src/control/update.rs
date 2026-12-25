//! `cagents update`.

use super::*;
use cagents::{
    terminal_ipc::named::StartUpdateRequest,
    update::{
        UpdateError,
        direct::{self, Answer},
        face::{Question, Status},
    },
};

/// How long to wait for a background service that is being replaced.
const AWAY: Duration = Duration::from_secs(60);
/// How long a service may say that it goes nowhere before that is taken for the
/// end. One that has just started hasn't found out yet.
const UNDECIDED: Duration = Duration::from_secs(10);

impl From<UpdateError> for AppError {
    fn from(error: UpdateError) -> Self {
        Self::new("update", error)
    }
}

pub(super) fn execute(version: Option<String>, back: bool) -> Result<CommandOutput, AppError> {
    let hosted = std::env::var_os(cagents::agent_execution::AUTHORITY_ENV).is_some();
    let named = version.is_some();
    let request = StartUpdateRequest { version, back };
    let answer = direct::run(!human_output(), || {
        if hosted || back {
            return start_in_service(request);
        }
        if !direct::brings_its_version()?
            && let Some(answer) = ask_running(&request)?
        {
            return Ok(answer);
        }
        Ok(Answer::of(direct::start(request.version.as_deref())))
    })?;
    match answer {
        Answer::Started(job) => Ok(output(&job.version, true, job.message.clone())),
        Answer::Switching(version) => follow(&version, back),
        Answer::Newest => {
            let version = cagents::version();
            let words = if named {
                format!("cagents {version} is already installed")
            } else {
                format!("cagents {version} is the newest version")
            };
            Ok(output(version, false, words))
        }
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

/// What a chat or terminal runs carries its session's authority, which must
/// not reach an installer. The background service starts the update for it,
/// and refuses an agent whose approvals are limited.
fn start_in_service(request: StartUpdateRequest) -> Result<Answer, AppError> {
    let context = ServiceRequestContext::capture();
    let mut client = context.connect()?;
    if context.scoped() {
        client
            .authenticate(context.authority)
            .map_err(protocol_error)?;
    }
    client
        .start_update(request)
        .map_err(protocol_error)?
        .ok_or_else(older_than_this)
}

/// Asks the service that runs: only it knows whether it has just switched, or
/// can switch by itself. `None` if no service can tell, because none runs, or
/// it speaks another protocol, doesn't know the question or doesn't answer.
fn ask_running(request: &StartUpdateRequest) -> Result<Option<Answer>, AppError> {
    let socket = daemon_socket_path().map_err(|error| AppError::new("socket_path", error))?;
    ask_at(&socket, request)
}

fn ask_at(socket: &Path, request: &StartUpdateRequest) -> Result<Option<Answer>, AppError> {
    let since = Instant::now();
    loop {
        let error = match ControlClient::connect(socket) {
            Ok(mut client) => match client.start_update(request.clone()) {
                Ok(answer) => return Ok(answer),
                Err(error) if !error.is_daemon_changing() && error.failure_class().is_some() => {
                    return Err(protocol_error(error));
                }
                Err(error) => error,
            },
            Err(error) => error,
        };
        // While one service takes over from another, somebody holds the lease,
        // and the next service can be asked the same.
        let changing = error.is_daemon_changing()
            && cagents::daemon::HostLease::is_held_at(socket).unwrap_or(false);
        if !changing || since.elapsed() >= AWAY {
            return Ok(None);
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn older_than_this() -> AppError {
    AppError::new(
        "unsupported",
        "The running background service is older than this command. Update cagents from its window, or from a terminal outside cagents",
    )
}

/// Waits until this computer runs `version`, across the end of the service that
/// was asked and the start of the next.
fn follow(version: &str, back: bool) -> Result<CommandOutput, AppError> {
    if human_output() {
        let what = if back { "Going back" } else { "Updating" };
        eprintln!("{what} to cagents {version}");
    }
    let socket = daemon_socket_path().map_err(|error| AppError::new("socket_path", error))?;
    let authority = effective_authority();
    let mut known = None;
    let mut heard = Instant::now();
    let mut idle: Option<Instant> = None;
    loop {
        let hold = if idle.is_some() {
            Duration::from_secs(1)
        } else {
            Question::HOLD
        };
        let question = Question {
            known: known.clone(),
            told: None,
            hold_seconds: hold.as_secs(),
        };
        match stands(&socket, &authority, question) {
            Ok(Some(status)) => {
                heard = Instant::now();
                match status.arrived(version) {
                    Some(Ok(())) => return Ok(output(version, true, arrival(&status, back))),
                    Some(Err(reason)) => return Err(AppError::new("update", reason)),
                    None if status.here.updating.is_some() => idle = None,
                    None if idle.get_or_insert(heard).elapsed() < UNDECIDED => {}
                    None => {
                        let reason = status.here.trouble.unwrap_or_else(|| {
                            format!("cagents {} goes on running", status.here.running)
                        });
                        return Err(AppError::new("update", reason));
                    }
                }
                known = Some(status.revision);
            }
            Ok(None) => return Err(older_than_this()),
            Err(error) if !error.is_daemon_changing() && error.failure_class().is_some() => {
                return Err(protocol_error(error));
            }
            Err(_) if heard.elapsed() < AWAY => {}
            Err(error) => {
                return Err(AppError::new(
                    "daemon_connection",
                    format!(
                        "The background service didn't come back. Open cagents to start it ({error})"
                    ),
                ));
            }
        }
        // Also for a service that answers at once although nothing is new.
        thread::sleep(Duration::from_millis(100));
    }
}

fn stands(
    socket: &Path,
    authority: &Authority,
    question: Question,
) -> Result<Option<Status>, ControlError> {
    // Whichever service serves by now, and none is started for it.
    let mut client = ControlClient::connect(socket)?;
    if authority.token().is_some() {
        client.authenticate(authority.clone())?;
    }
    client.update_status(question)
}

fn arrival(status: &Status, back: bool) -> String {
    let version = &status.here.running;
    let mut lines = vec![if back {
        format!("cagents {version} is back")
    } else {
        format!("Updated to cagents {version}")
    }];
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
            capabilities::Capabilities,
            named::{Frame, NamedEnvelope, Operation as _, StartUpdate, StartUpdateReply},
        },
    };
    use std::fs::{self, File};

    enum Service {
        /// Is from before updates were asked for.
        Unaware,
        Answers(Answer),
        Refuses(ProtocolErrorCode),
    }

    /// Serves one connection for each of `services`, then nobody listens.
    fn serve(socket: &Path, services: Vec<Service>) -> thread::JoinHandle<()> {
        let listener = cagents::descriptor::bind(socket).unwrap();
        let socket = socket.to_owned();
        thread::spawn(move || {
            for service in services {
                let (mut wire, _) = cagents::descriptor::accept(&listener).unwrap();
                wire.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let proof = HostSessionProof {
                    host_session_id: "session".into(),
                    boot_id: "boot".into(),
                    host_incarnation: "incarnation".into(),
                };
                let envelope = |request_id, message| ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(request_id),
                    proof: proof.clone(),
                    message,
                };
                let hello = read_frame::<ClientEnvelope>(&mut wire).unwrap().unwrap();
                let response = ServerResponse::Connected {
                    proof: proof.clone(),
                    resumed: Vec::new(),
                };
                let welcome = envelope(hello.request_id, ServerMessage::Response { response });
                let offer = match service {
                    Service::Unaware => Capabilities::default(),
                    _ => Capabilities::only(StartUpdate::CAPABILITY),
                };
                write_frame(&mut wire, &offer.with_frame(welcome)).unwrap();
                if matches!(service, Service::Unaware) {
                    continue;
                }
                let Some(Frame::Named(request)) = FrameCodec::new(MAX_FRAME_BYTES)
                    .read_decoding(&mut wire, Frame::<ClientEnvelope>::decode)
                    .unwrap()
                else {
                    panic!("only an update is asked for");
                };
                assert_eq!(request.decode_payload::<StartUpdate>().unwrap(), asked());
                match service {
                    Service::Unaware => unreachable!(),
                    Service::Answers(answer) => {
                        let reply = NamedEnvelope::new(
                            PROTOCOL_VERSION,
                            request.request_id,
                            proof.clone(),
                            StartUpdate::CAPABILITY,
                            StartUpdateReply(answer),
                        );
                        write_frame(&mut wire, &reply.unwrap().wire()).unwrap();
                    }
                    Service::Refuses(code) => {
                        let error = ProtocolError::new(code, "Not now", false);
                        let refusal = envelope(request.request_id, ServerMessage::Error(error));
                        write_frame(&mut wire, &refusal).unwrap();
                    }
                }
            }
            fs::remove_file(socket).unwrap();
        })
    }

    fn asked() -> StartUpdate {
        StartUpdate(StartUpdateRequest {
            version: Some("0.2.21".into()),
            back: false,
        })
    }

    #[test]
    fn a_service_that_can_tell_decides_and_any_other_is_left_out() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("cagentsd.sock");
        let ask = |services: Vec<Service>| {
            let served = (!services.is_empty()).then(|| serve(&socket, services));
            let answer = ask_at(&socket, &asked().0);
            if let Some(served) = served {
                served.join().unwrap();
            }
            answer
        };
        let switching = || Answer::Switching("0.2.21".into());

        assert_eq!(ask(vec![]).unwrap(), None);
        assert_eq!(ask(vec![Service::Unaware]).unwrap(), None);
        assert_eq!(
            ask(vec![Service::Answers(switching())]).unwrap(),
            Some(switching())
        );
        let refused = ask(vec![Service::Refuses(ProtocolErrorCode::PermissionDenied)]).unwrap_err();
        assert_eq!(refused.message, "Not now");
        // It stops for good: nobody holds its lease.
        let stopping = || Service::Refuses(ProtocolErrorCode::DaemonShutdownCommitted);
        assert_eq!(ask(vec![stopping()]).unwrap(), None);

        let lease = File::create(directory.path().join("cagentsd.lock")).unwrap();
        lease.try_lock().unwrap();
        assert_eq!(
            ask(vec![stopping(), Service::Answers(Answer::Newest)]).unwrap(),
            Some(Answer::Newest)
        );
    }
}
