//! `cagents update`.

use super::*;
use cagents::{
    terminal_ipc::{any_version, named::StartUpdateRequest},
    update::{
        UpdateError,
        direct::{self, Answer},
        face::{Here, Question, Status},
    },
};

/// How long to wait for a background service that is being replaced.
const AWAY: Duration = Duration::from_secs(60);
/// How long a service may say that it goes nowhere before that is taken for the
/// end. One that has just started hasn't found out yet.
const UNDECIDED: Duration = Duration::from_secs(10);
/// How long a service of another protocol may take to say who it is.
const GREETING: Duration = Duration::from_secs(5);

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
        let running = client
            .daemon_version()
            .unwrap_or_else(|_| cagents::version().to_owned());
        Self { answer, running }
    }
}

pub(super) fn execute(version: Option<String>, back: bool) -> Result<CommandOutput, AppError> {
    let hosted = std::env::var_os(cagents::agent_execution::AUTHORITY_ENV).is_some();
    let asked = if back {
        Some(go_back()?)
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
    let mut client = service()?;
    let answer = client
        .start_update(request)
        .map_err(protocol_error)?
        .ok_or_else(|| {
            older_than_this("Update cagents from its window, or from a terminal outside cagents")
        })?;
    Ok(Asked::of(answer, &mut client))
}

/// Goes back to the version that the service names. Naming it keeps a second
/// request from going on to yet another one.
fn go_back() -> Result<Asked, AppError> {
    let older = || older_than_this("It can't go back to an earlier version");
    let mut client = service()?;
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
/// it speaks another protocol, doesn't know the question or doesn't answer.
fn ask_running(request: &StartUpdateRequest) -> Result<Option<Asked>, AppError> {
    let socket = daemon_socket_path().map_err(|error| AppError::new("socket_path", error))?;
    ask_at(&socket, request)
}

fn ask_at(socket: &Path, request: &StartUpdateRequest) -> Result<Option<Asked>, AppError> {
    let since = Instant::now();
    loop {
        let error = match ControlClient::connect(socket) {
            Ok(mut client) => match client.start_update(request.clone()) {
                Ok(answer) => return Ok(answer.map(|answer| Asked::of(answer, &mut client))),
                Err(error) if error.is_daemon_changing() => error,
                Err(error) if error.failure_class().is_some() => {
                    return Err(protocol_error(error));
                }
                Err(_) => return Ok(underway(socket, request)),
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

/// Whether the service took the request, although its answer didn't arrive or
/// couldn't be read.
fn underway(socket: &Path, request: &StartUpdateRequest) -> Option<Asked> {
    let status = stands(socket, &Authority::default(), Question::default()).ok()??;
    let Here {
        running, updating, ..
    } = status.here;
    let version = updating.filter(|version| {
        request
            .version
            .as_ref()
            .is_none_or(|wanted| wanted == version)
    })?;
    Some(Asked {
        answer: Answer::Switching(version),
        running,
    })
}

fn older_than_this(rest: &str) -> AppError {
    AppError::new(
        "unsupported",
        format!("The running background service is older than this command. {rest}"),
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
            Ok(None) => {
                return Err(older_than_this(
                    "It can't tell how the update went. Open cagents to see which version runs",
                ));
            }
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

/// What the service behind `socket` says, whichever serves by now. None is
/// started for it.
fn stands(
    socket: &Path,
    authority: &Authority,
    question: Question,
) -> Result<Option<Status>, ControlError> {
    let mut client = match ControlClient::connect(socket) {
        Err(ControlError::UnsupportedVersion { actual }) => {
            return by_name(socket)
                .map(Some)
                .ok_or(ControlError::UnsupportedVersion { actual });
        }
        client => client?,
    };
    if authority.token().is_some() {
        client.authenticate(authority.clone())?;
    }
    client.update_status(question)
}

/// A service of another protocol, as the next version's often is, still says
/// which version it is and whether it serves.
fn by_name(socket: &Path) -> Option<Status> {
    let hello = any_version::hello(socket, Instant::now() + GREETING).ok()?;
    let here = Here {
        updating: (!hello.serving).then(|| hello.version.clone()),
        running: hello.version,
        ..Here::default()
    };
    Some(Status {
        here,
        ..Status::default()
    })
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
            any_version::Hello,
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
            answer.map(|asked| asked.map(|asked| asked.answer))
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
    #[test]
    fn a_service_of_another_protocol_arrives_once_it_serves() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("cagentsd.sock");
        let listener = cagents::descriptor::bind(&socket).unwrap();
        let served = thread::spawn(move || {
            for serving in [false, true] {
                let (mut wire, _) = cagents::descriptor::accept(&listener).unwrap();
                wire.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let question = FrameCodec::new(MAX_FRAME_BYTES)
                    .read_decoding(&mut wire, |payload| {
                        Ok(any_version::is_any_version(payload))
                    });
                assert_eq!(question.unwrap(), Some(true));
                let hello = Hello {
                    version: "0.2.21".into(),
                    serving,
                    ..Hello::default()
                };
                let answer = any_version::Answer {
                    hello: Some(hello),
                    ..any_version::Answer::default()
                };
                any_version::write_any_version(&mut wire, &answer).unwrap();
            }
        });
        let arrived = || by_name(&socket).unwrap().arrived("0.2.21");
        assert_eq!(arrived(), None);
        assert_eq!(arrived(), Some(Ok(())));
        served.join().unwrap();
        assert_eq!(by_name(&socket), None);
    }
}
