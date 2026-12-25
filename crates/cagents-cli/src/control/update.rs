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
    let answer = direct::run(|| {
        if hosted || back {
            start_in_service(StartUpdateRequest { version, back })
        } else {
            Ok(Answer::of(direct::start(version.as_deref())))
        }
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

fn older_than_this() -> AppError {
    AppError::new(
        "unsupported",
        "The running background service is older than this command. Update cagents from its window, or from a terminal outside cagents",
    )
}

/// Waits until this computer runs `version`, across the end of the service that
/// was asked and the start of the next.
fn follow(version: &str, back: bool) -> Result<CommandOutput, AppError> {
    if back {
        eprintln!("Going back to cagents {version}");
    } else {
        eprintln!("Updating to cagents {version}");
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
