use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    io::{self, IsTerminal, Read, Write},
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
    sync::OnceLock,
    thread,
    time::{Duration, Instant},
};

use cagents::control::{
    ControlClient, ControlError, StartPolicy, TypedOnce, connect_control_socket,
    daemon_autostart_disabled,
    grammar::{standard_input, *},
    io_timeout, is_timeout_error, remote_display, spawn_ui_process, takeover_time,
    unexpected_response,
};
#[cfg(test)]
use clap::Parser;
use clap::error::ErrorKind as ClapErrorKind;
use serde::Serialize;
use serde_json::{Value, json};
mod accounts;
#[cfg(test)]
mod agent_start_authority_tests;
mod agents;
mod artifact;
mod boot;
mod browsers;
mod budget;

#[cfg(test)]
mod automation_work_authority_tests;
mod automations;
mod candidates;
mod channels;
mod chat;
mod closing;
mod commands;
mod compact;
mod completions;
mod daemon_restart;
#[cfg(test)]
mod daemon_stop_tests;
mod device_handles;
mod devices;
mod fields;
mod format;
mod gh;
mod linear;
mod messages;
mod mobile_notify;
mod mobile_phones;
mod models;
mod patience;
#[cfg(test)]
mod project_channel_authority_tests;
mod providers;
mod resume;
mod sessions;
#[cfg(test)]
mod startup_route;
mod terminal_list;
#[cfg(test)]
mod terminal_start_authority_tests;
mod transcript;
mod update;
mod usage;
mod work;
use cagents::{
    agent_execution::Authority,
    instance,
    model::{
        ChannelId, HostSessionProof, LaunchRecipe, TerminalContinuity, TerminalId, TerminalSession,
    },
    serving_version,
    terminal::{
        self, TerminalSpawnOptions,
        ipc::{
            ClientRequest, PROTOCOL_VERSION, ProtocolErrorCode, SHUTDOWN_VERSION, ServerResponse,
            ShutdownCapability, ShutdownOutcome, TerminalDescriptor, daemon_socket_path,
        },
    },
    workspace_model::{
        ModelChannel, ModelEdit, ModelProject, WorkspaceModel, repository_display_name,
    },
};

#[cfg(test)]
use cagents::{
    control::{IO_TIMEOUT, Refusal, RequestError, ordinary_budget},
    terminal::ipc::{
        ClientEnvelope, ServerEnvelope, ServerMessage, ShutdownOperation, ShutdownPreflight,
        read_frame, write_frame,
    },
    workspace_model::canonical_repository,
};
#[cfg(test)]
use std::os::{fd::AsRawFd, unix::net::UnixStream};

const DAEMON_STOP_TIMEOUT: Duration = Duration::from_secs(30);
/// After this long, ask the stopping daemon what it is still waiting on so
/// `daemon stop` does not stay silent for the full timeout.
const DAEMON_STOP_WAIT_REPORT_DELAY: Duration = Duration::from_secs(3);
/// How long `cagents ui` waits for a window that has closed, and so refuses
/// activations, to finish exiting and release its lease. An exiting UI waits
/// for its language servers (bounded at 5s) and its window's removal (2s),
/// then flushes its session, which it tries for 15s when the disk is full.
const UI_PREDECESSOR_EXIT_TIMEOUT: Duration = Duration::from_secs(25);
const UI_PREDECESSOR_EXIT_POLL: Duration = Duration::from_millis(200);
/// An exit this long is worth explaining to a person who waits for it.
const UI_PREDECESSOR_NOTICE_DELAY: Duration = Duration::from_secs(3);
/// A project name or path for the daemon. Only a local daemon shares this
/// shell's current directory and can use it to resolve an argument.
fn project_argument(value: PathBuf) -> Result<PathBuf, AppError> {
    if cagents::device::is_remote() {
        return Ok(value);
    }
    let mut components = value.components();
    let word = matches!(
        (components.next(), components.next()),
        (Some(std::path::Component::Normal(_)), None)
    );
    if word && !value.exists() {
        return Ok(value);
    }
    std::path::absolute(value).map_err(|e| AppError::new("target", e))
}

const MAX_DEFINITION_BYTES: u64 = 2 * 1024 * 1024;

/// A definition that can't be read, and where the shape it should have is.
fn invalid_definition(kind: &'static str, entity: &str, error: impl std::fmt::Display) -> AppError {
    AppError::new(
        kind,
        format!(
            "{error}. `{} {entity} create --help` shows a definition",
            format::program()
        ),
    )
}

/// `error`, about the definition file at `path`, which it names first.
fn in_definition(path: &Path, mut error: AppError) -> AppError {
    let file = if standard_input(path) {
        "Standard input".to_owned()
    } else {
        format::plain(&path.to_string_lossy())
    };
    error.message = format!("{file}: {}", error.message);
    error
}

/// A definition, whose agents may name their provider and surface as commands
/// take them and listings print them, such as `codex`, besides `Codex`, as a
/// definition is saved. Those names aren't aliases on the types themselves
/// because the daemon's protocol records the types' names. `complete` fills in
/// what a new definition may leave out.
fn parse_definition<T: serde::de::DeserializeOwned>(
    bytes: &[u8],
    complete: impl FnOnce(&mut Value),
) -> serde_json::Result<T> {
    let given: Value = serde_json::from_slice(bytes)?;
    let mut definition = given.clone();
    if let Some(agent) = definition.get_mut("agent") {
        saved_names(agent);
    }
    if let Some(variants) = definition.get_mut("variants").and_then(Value::as_array_mut) {
        for variant in variants {
            saved_names(variant);
        }
    }
    complete(&mut definition);
    if definition == given {
        // Names the line of a mistake.
        serde_json::from_slice(bytes)
    } else {
        serde_json::from_value(definition)
    }
}

/// Refuses a definition, whose JSON is `bytes`, with a field that `known`, the
/// same definition as it was understood, lacks.
fn refuse_unknown_fields(bytes: &[u8], known: &Value, kind: &'static str) -> Result<(), AppError> {
    let given: Value = serde_json::from_slice(bytes).map_err(|error| AppError::new(kind, error))?;
    let Some((unknown, fields)) = unknown_field(&given, known) else {
        return Ok(());
    };
    let place = match &unknown[..] {
        [_] => String::new(),
        // A variant is named by its place, counted from one.
        [list, index, _] if index.bytes().all(|byte| byte.is_ascii_digit()) => format!(
            " in {list}, entry {}",
            index.parse::<usize>().map_or(1, |index| index + 1)
        ),
        [parents @ .., _] => format!(" in {}", parents.join(".")),
        [] => unreachable!("an unknown field has a name"),
    };
    Err(AppError::new(
        kind,
        format!(
            "Unknown field {:?}{place}. It takes {}",
            unknown[unknown.len() - 1],
            fields.join(", ")
        ),
    ))
}

/// The path of the first field of `given` that `known`, the same value as it
/// was understood, lacks, and the fields allowed there. `known` has every field
/// that may be given, whether or not it was.
fn unknown_field(given: &Value, known: &Value) -> Option<(Vec<String>, Vec<String>)> {
    let within = |name: String, given: &Value, known: &Value| {
        unknown_field(given, known).map(|(mut path, fields)| {
            path.insert(0, name);
            (path, fields)
        })
    };
    match (given, known) {
        (Value::Object(given), Value::Object(known)) => {
            given
                .iter()
                .find_map(|(name, value)| match known.get(name) {
                    Some(understood) => within(name.clone(), value, understood),
                    None => Some((vec![name.clone()], known.keys().cloned().collect())),
                })
        }
        (Value::Array(given), Value::Array(known)) => given
            .iter()
            .zip(known)
            .enumerate()
            .find_map(|(index, (given, known))| within(index.to_string(), given, known)),
        _ => None,
    }
}

/// Spells the provider and surface of `agent` as definitions are saved.
fn saved_names(agent: &mut Value) {
    use cagents::{agent::Provider, agent_execution::Surface};
    let provider = agent["provider"].as_str().and_then(|name| match name {
        "antigravity" => Some(Provider::Antigravity),
        _ => Provider::ALL
            .into_iter()
            .find(|provider| provider.executable() == name),
    });
    let surface = agent["surface"].as_str().and_then(|name| match name {
        "chat" => Some(Surface::Chat),
        "terminal" => Some(Surface::Terminal),
        _ => None,
    });
    if let Some(provider) = provider {
        agent["provider"] = json!(provider);
    }
    if let Some(surface) = surface {
        agent["surface"] = json!(surface);
    }
}

/// The bytes of the definition file at `path`, or of standard input.
fn definition_bytes(path: &Path, kind: &'static str, entity: &str) -> Result<Vec<u8>, AppError> {
    let reader: Box<dyn Read> = if standard_input(path) {
        Box::new(io::stdin())
    } else {
        Box::new(std::fs::File::open(path).map_err(|error| AppError::new(kind, error))?)
    };
    let mut bytes = Vec::new();
    reader
        .take(MAX_DEFINITION_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| AppError::new(kind, error))?;
    if bytes.len() as u64 > MAX_DEFINITION_BYTES {
        return Err(AppError::new(
            kind,
            format!("The {entity} definition exceeds 2 MiB"),
        ));
    }
    Ok(bytes)
}

struct CommandOutput {
    command: &'static str,
    data: Value,
    human: String,
}

/// Scriptable outcomes shared by commands that wait for work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum WaitOutcome {
    Succeeded,
    Pending,
    TimedOut,
    Failed,
    Waiting,
}

impl WaitOutcome {
    fn exit_code(self) -> u8 {
        match self {
            Self::Succeeded => 0,
            Self::Pending | Self::TimedOut => 3,
            Self::Failed => 4,
            Self::Waiting => 5,
        }
    }
}

impl CommandOutput {
    fn exit_code(&self) -> ExitCode {
        let code = match self.data.get("outcome").and_then(Value::as_str) {
            Some("pending" | "timed_out") => WaitOutcome::TimedOut.exit_code(),
            Some("failed") => WaitOutcome::Failed.exit_code(),
            Some("waiting") => WaitOutcome::Waiting.exit_code(),
            _ => WaitOutcome::Succeeded.exit_code(),
        };
        ExitCode::from(code)
    }
}

#[derive(Debug)]
struct AppError {
    kind: &'static str,
    message: String,
    details: Option<Value>,
}

impl AppError {
    fn new(kind: &'static str, error: impl std::fmt::Display) -> Self {
        Self {
            kind,
            message: error.to_string(),
            details: None,
        }
    }
}

fn error_exit_code(error: &AppError) -> ExitCode {
    match error.kind {
        "timeout" | "shutdown_timeout" => ExitCode::from(3),
        messages::ASKS_FIRST => ExitCode::from(6),
        _ => ExitCode::FAILURE,
    }
}

/// Whether this invocation prints JSON, which human text is not part of.
static JSON_OUTPUT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether the human text a command builds is printed, so a daemon read
/// that only improves that text is worth making.
fn human_output() -> bool {
    !JSON_OUTPUT.load(std::sync::atomic::Ordering::Relaxed)
}

struct OutputPolicy(bool);
impl Drop for OutputPolicy {
    fn drop(&mut self) {
        JSON_OUTPUT.store(self.0, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Only a failed socket connection can mean the daemon is absent. Once the
/// socket connects, a failed handshake is reported as a connection failure.
fn existing_daemon_client(
    socket: &Path,
    connection: Result<ControlClient, ControlError>,
    handshake_error: impl FnOnce(ControlError) -> AppError,
) -> Result<ControlClient, AppError> {
    match connection {
        Err(ControlError::Connect(error)) if daemon_missing(&error) => {
            confirm_daemon_absent(socket)?;
            Err(AppError::new(
                "daemon_not_running",
                "The background service is not running; omit --no-start to start it",
            ))
        }
        Err(error @ ControlError::Connect(_)) => {
            Err(AppError::new("daemon_connection", error.told()))
        }
        connection => connection.map_err(handshake_error),
    }
}

/// Connect to the daemon, starting it when allowed and needed.
fn control_daemon_client() -> Result<ControlClient, AppError> {
    control_daemon_client_as(&effective_authority())
}

/// [`control_daemon_client`], taking the connection that
/// [`cagents::device::prepare_with`] opened for `authority`.
fn control_daemon_client_as(authority: &Authority) -> Result<ControlClient, AppError> {
    if daemon_autostart_disabled() {
        return connect_existing_daemon_client(authority);
    }
    connect_ready_daemon_client(authority)
}

/// [`control_daemon_client`], authenticated as whoever runs this command,
/// for what the daemon lets the person and an agent with Full approvals do.
fn authenticated_daemon_client() -> Result<ControlClient, AppError> {
    let mut client = control_daemon_client()?;
    client
        .authenticate(effective_authority())
        .map_err(protocol_error)?;
    Ok(client)
}

/// `state`, which says that the background service is older than this command,
/// and then what updates it.
fn older_service(state: &str) -> String {
    cagents::device_service::selected_older_service(state)
}

/// A daemon that answered but would not connect. One speaking another
/// protocol is told apart, since a command it lacks fails the same way and
/// the fix is to make the pair match, not to retry.
fn daemon_connection_error(error: ControlError) -> AppError {
    let ControlError::UnsupportedVersion { actual } = error else {
        return AppError::new("daemon_connection", error.told());
    };
    let message = if actual < PROTOCOL_VERSION {
        older_service(&format!(
            "The running cagents background service is older than this cagents command (protocol {actual}; it needs {PROTOCOL_VERSION})."
        ))
    } else {
        format!(
            "The running cagents background service is newer than this cagents command (protocol {actual}; it speaks {PROTOCOL_VERSION}). Run the cagents that came with the background service, or update this one"
        )
    };
    AppError {
        kind: "daemon_incompatible",
        message,
        details: Some(json!({ "protocol": actual, "expected": PROTOCOL_VERSION })),
    }
}

fn connect_existing_daemon_client(authority: &Authority) -> Result<ControlClient, AppError> {
    let socket = daemon_socket_path().map_err(|error| AppError::new("socket_path", error))?;
    if let Some(client) = cagents::device::take_prepared_client(&socket, authority) {
        return Ok(client);
    }
    existing_daemon_client(
        &socket,
        ControlClient::connect_through_takeover(&socket, None),
        daemon_connection_error,
    )
}

/// [`terminal::connect_ready_daemon`], failing as a CLI command reports a
/// daemon that would not start or could not be reached.
fn connect_ready_daemon_client(authority: &Authority) -> Result<ControlClient, AppError> {
    if cagents::device::is_remote()
        && let Ok(socket) = daemon_socket_path()
        && let Some(client) = cagents::device::take_prepared_client(&socket, authority)
    {
        return Ok(client.outlasting(&socket));
    }
    announce_package_upgrade();
    terminal::past_update(terminal::connect_ready_daemon)
        .map(|ready| ready.client.outlasting(&ready.socket))
        .map_err(|error| match error {
            terminal::HostedTerminalStartError::Connect(error) => {
                AppError::new("daemon_connection", error.told())
            }
            error => AppError::new("daemon_start", error),
        })
}

/// Says why this command takes longer and windows close, if it is the first
/// after a package manager put this version over a running one.
fn announce_package_upgrade() {
    // A command uses that one's service as long as it can.
    let unusable = || {
        !cagents::device::is_remote()
            && daemon_socket_path().is_ok_and(|socket| ControlClient::connect(&socket).is_err())
    };
    if human_output() && cagents::update::package_upgrade_waits() && unusable() {
        eprintln!(
            "Switching to cagents {}. Open windows close and open again.",
            cagents::version()
        );
    }
}

fn daemon_missing(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
    )
}

fn confirm_daemon_absent(socket: &Path) -> Result<(), AppError> {
    match cagents::daemon::HostLease::is_held_at(socket) {
        Ok(false) => Ok(()),
        Ok(true) => Err(AppError::new(
            "daemon_busy",
            "The background service still owns its inventory lease but is not accepting connections; retry after startup or shutdown completes",
        )),
        Err(error) => Err(AppError::new("daemon_connection", error)),
    }
}

fn already_stopped() -> CommandOutput {
    CommandOutput {
        command: "daemon.stop",
        data: json!({"state": "already_stopped"}),
        human: "Background service already stopped".into(),
    }
}

/// `daemon status` after the read-only bridge checked the device's lease.
fn remote_daemon_not_serving(daemon_present: bool) -> CommandOutput {
    let device = cagents::device::selected().map(|device| device.name.as_str());
    let state = if daemon_present {
        "is starting or stopping"
    } else {
        "stopped"
    };
    let mut output = CommandOutput {
        command: "daemon.status",
        data: json!({
            "instance": instance::NAME,
            "device": device,
            "running": false,
            "daemon_present": daemon_present,
            "restarting": false,
            "socket": null,
            "daemon_version": null,
            "shutdown": null,
            "cli_version": cagents::version()
        }),
        human: format!(
            "{} background service on {} {state}; cli {}",
            instance::NAME,
            device.unwrap_or("the selected device"),
            cagents::version()
        ),
    };
    add_connection_diagnostics(&mut output.data, &mut output.human);
    output
}

fn add_connection_diagnostics(data: &mut Value, human: &mut String) {
    if let Some(connection) = cagents::device::connection_diagnostics() {
        data["connection"] = json!(connection);
        human.push_str(&format!("\nRemote connection ({connection})"));
    }
}

pub fn run_from<I, T>(arguments: I) -> ExitCode
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    run_from_with_staged_lookup(arguments, |executable, recover| {
        #[cfg(target_os = "macos")]
        let mut progress = |message: &str| {
            if human_output() {
                let _ = writeln!(io::stderr().lock(), "{message}");
            }
        };
        cagents::install_guard::staged_owner_bin(
            executable,
            recover,
            #[cfg(target_os = "macos")]
            Some(cagents::install_guard::ReadyLaunch::Terminal(&mut progress)),
        )
    })
}

/// Whether the command line asks for JSON output before any `--` separator.
/// `--fields` implies `--json`, so its usage errors are JSON too.
fn arguments_want_json(arguments: &[OsString]) -> bool {
    arguments
        .iter()
        .skip(1)
        .take_while(|argument| argument.as_os_str() != OsStr::new("--"))
        .any(|argument| {
            let argument = argument.as_os_str();
            argument == OsStr::new("--json")
                || argument == OsStr::new("--fields")
                || argument.as_encoded_bytes().starts_with(b"--fields=")
        })
}

fn run_from_with_staged_lookup<I, T>(
    arguments: I,
    mut staged_lookup: impl FnMut(&Path, bool) -> io::Result<Option<PathBuf>>,
) -> ExitCode
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let arguments = arguments.into_iter().map(Into::into).collect::<Vec<_>>();
    let wants_json = arguments_want_json(&arguments);
    if let Err(error) = cagents::daemon::lease_handoff::initialize_inherited_lease() {
        emit_error(wants_json, &AppError::new("daemon_startup", error));
        return ExitCode::FAILURE;
    }
    let mut cli = match Cli::parse_arguments(arguments.iter().cloned()) {
        Ok(cli) => cli,
        Err(error)
            if matches!(
                error.kind(),
                ClapErrorKind::DisplayHelp | ClapErrorKind::DisplayVersion
            ) =>
        {
            let _ = error.print();
            return ExitCode::SUCCESS;
        }
        Err(error) => {
            emit_error(wants_json, &AppError::new("usage", error));
            return ExitCode::from(2);
        }
    };
    // As with `gh --json FIELDS`, naming the fields asks for JSON.
    cli.global.json |= cli.command.selects_fields();

    // Grammar-only output must work without device selection, installer routing,
    // daemon startup, or a reachable backend.
    if let TopCommand::Completions { shell } = cli.command {
        emit_success(cli.global.json, completions::execute(shell));
        return ExitCode::SUCCESS;
    }
    if matches!(
        &cli.command,
        TopCommand::Daemon {
            command: DaemonCommand::ProtocolVersion
        }
    ) {
        return match execute_daemon(DaemonCommand::ProtocolVersion) {
            Ok(output) => {
                emit_success(cli.global.json, output);
                ExitCode::SUCCESS
            }
            Err(error) => {
                emit_error(cli.global.json, &error);
                error_exit_code(&error)
            }
        };
    }

    if !cagents::device::is_remote() {
        match device_handles::take(&mut cli.command, cli.global.device.as_deref(), |name| {
            cagents::device::saved(name)
                .map(|device| device.is_some())
                .map_err(|error| AppError::new("device", error))
        }) {
            Ok(Some(device)) => cli.global.device = Some(device),
            Ok(None) => {}
            Err(error) => {
                emit_error(cli.global.json, &error);
                return ExitCode::FAILURE;
            }
        }
    }

    // These operations govern the whole daemon, not a hosted session's own
    // actors. Refuse before staged-owner routing, SSH preparation, autostart or
    // local installer effects. Presence is enough: malformed/non-Unicode
    // authority must never silently become a User connection.
    //
    // When the local daemon confirms from kernel ancestry that this process
    // runs directly in an interactive shell the person opened (#7871), or for
    // an agent with Full approvals, which could do the same outside cagents,
    // lift user-only CLI refusals — while keeping daemon-lifecycle commands
    // refused so a hosted shell cannot stop or upgrade the daemon hosting it.
    let hosted = std::env::var_os(cagents::agent_execution::AUTHORITY_ENV).is_some();
    let local = cli
        .global
        .device
        .as_deref()
        .is_none_or(|name| name == "local")
        && !cagents::device::is_remote();
    // The service may have been replaced by a version that no longer reads this
    // one's messages, while what started this command goes on. The serving
    // version's CLI then does all of it: what this one would refuse, read or
    // ask from here on, it can no longer do.
    if local
        && asks_the_service(&cli.command)
        && let Some(serving) = serving_version::cli(serving_version::WAIT)
    {
        serving_version::become_cli(&serving, &arguments[1..]);
    }
    if hosted
        && let Some(error) = match &cli.command {
            TopCommand::Account { command } => accounts::hosted_refusal(command),
            TopCommand::Linear(command) => linear::hosted_refusal(command),
            _ => None,
        }
        && !(if matches!(
            &cli.command,
            TopCommand::Account {
                command: AccountCommand::Reset { .. }
            }
        ) {
            // A reset can't be taken back, so an agent says that it was asked to.
            caller_is_person_in_shell()
        } else {
            caller_acts_for_person()
        })
    {
        emit_error(cli.global.json, &error);
        return ExitCode::FAILURE;
    }
    let daemon_lifecycle_refusal: Option<std::borrow::Cow<'static, str>> = match &cli.command {
        // A development daemon with a runtime of its own, such as a runner
        // instance, is the caller's to stop unless it hosts the caller or a
        // session above it. Production builds keep refusing.
        TopCommand::Daemon {
            command: DaemonCommand::StopForRebuild { .. },
        } if hosted && local => {
            cagents::daemon::hosting::stop_refusal().map(|refusal| refusal.message().into())
        }
        TopCommand::Daemon {
            command:
                DaemonCommand::Bridge { .. }
                | DaemonCommand::Start
                | DaemonCommand::Stop { .. }
                | DaemonCommand::Restart { .. }
                | DaemonCommand::Preflight
                | DaemonCommand::CaptureUpdateCensus { .. }
                | DaemonCommand::VerifyUpdateCensus { .. }
                | DaemonCommand::InspectUpdateRecovery { .. }
                | DaemonCommand::InspectPendingUpdateRecovery { .. }
                | DaemonCommand::SettleInterruptedUpdate { .. }
                | DaemonCommand::RecoverUpdate { .. }
                | DaemonCommand::ReopenUpdateWindows { .. }
                | DaemonCommand::PrepareUpgrade { .. }
                | DaemonCommand::Upgrade { .. }
                | DaemonCommand::AbandonUpgrade { .. }
                | DaemonCommand::StopForRebuild { .. }
                | DaemonCommand::DowngradeStore { .. },
        } => Some(cagents::daemon::hosting::LIFECYCLE_REFUSAL.into()),
        _ => None,
    };
    let liftable_user_only_message: Option<&'static str> = match &cli.command {
        TopCommand::SelectInstall { .. } | TopCommand::RestartWindows { .. } => {
            Some("install cagents or restart its windows")
        }
        TopCommand::Provider {
            command: ProviderCommand::Storage { clean: true, .. },
        } => Some("clean up provider storage"),
        TopCommand::Artifact {
            command: ArtifactCommand::Remove { .. },
        } => Some("remove saved pages"),
        TopCommand::Mobile { .. } => Some("set up phones and their notifications"),
        TopCommand::Device {
            command: cagents::control::grammar::devices::DeviceCommand::RetireWindow { .. },
        } => Some("retire a device window"),
        TopCommand::Device { command } if command.changes_access() => {
            Some("link or update devices")
        }
        _ => None,
    };
    // Steps of the installer, which an agent has no use for: it runs
    // `cagents update`.
    let installer_step = matches!(
        &cli.command,
        TopCommand::CoordinateInstall { .. } | TopCommand::SettleEditorInstall { .. }
    );
    let reopens_windows = matches!(
        &cli.command,
        TopCommand::RestartWindows { .. }
            | TopCommand::CoordinateInstall {
                stage_only: false,
                publish_only: false,
                ..
            }
    );
    let legacy_caller = matches!(
        &cli.command,
        TopCommand::Mobile { .. }
            | TopCommand::Provider {
                command: ProviderCommand::Storage { clean: true, .. },
            }
            | TopCommand::Artifact {
                command: ArtifactCommand::Remove { .. },
            }
            | TopCommand::Device {
                command: cagents::control::grammar::devices::DeviceCommand::RetireWindow { .. },
            }
    ) && ["CAGENTS_AGENT_TOKEN", "CAGENTS_SESSION_TOKEN"]
        .iter()
        .any(|name| std::env::var_os(name).is_some());
    let refusal_message = if hosted && let Some(message) = daemon_lifecycle_refusal {
        Some(format!("{message}. {OUTSIDE_ONLY}"))
    } else if reopens_windows && window_would_end_with_session() {
        // The windows would end with the session, whoever asks.
        Some(format!(
            "Restarting windows requires your own terminal. {OUTSIDE_ONLY}"
        ))
    } else if installer_step && hosted && !caller_is_person_in_shell() {
        Some(format!(
            "Installing cagents requires your own terminal. {OUTSIDE_ONLY}"
        ))
    } else if let Some(what) = liftable_user_only_message {
        if legacy_caller {
            // Its token names no session whose approvals could allow it.
            Some(format!("Only the person can {what}. {OUTSIDE_ONLY}"))
        } else if hosted && !caller_acts_for_person() {
            Some(needs_full_approvals(what))
        } else {
            None
        }
    } else {
        None
    };
    if let Some(message) = refusal_message {
        emit_error(
            cli.global.json,
            &AppError::new("permission_denied", message),
        );
        return ExitCode::FAILURE;
    }

    // These implementations operate on this installation's files or pidfds.
    // Refuse a remote target before selecting/preparing it or touching local
    // recovery state; the selected remote must never imply local consent.
    if (cli
        .global
        .device
        .as_deref()
        .is_some_and(|name| name != "local")
        || cagents::device::is_remote())
        && matches!(
            &cli.command,
            TopCommand::Daemon {
                command: DaemonCommand::Bridge { .. }
                    | DaemonCommand::Upgrade { .. }
                    | DaemonCommand::LatestUpdate
                    | DaemonCommand::RecoverUpdate { .. }
                    | DaemonCommand::ReopenUpdateWindows { .. }
                    | DaemonCommand::InspectPendingUpdateRecovery { .. }
                    | DaemonCommand::SettleInterruptedUpdate { .. }
                    | DaemonCommand::InspectUpdateRecovery { .. }
                    | DaemonCommand::CaptureUpdateCensus { .. }
                    | DaemonCommand::VerifyUpdateCensus { .. }
                    | DaemonCommand::AbandonUpgrade { .. }
                    | DaemonCommand::StopForRebuild { .. }
                    | DaemonCommand::Restart { .. }
                    | DaemonCommand::StoreSchema
                    | DaemonCommand::DowngradeStore { .. },
            } | TopCommand::Update { .. }
                | TopCommand::Mobile { .. }
                | TopCommand::Provider {
                    command: ProviderCommand::Storage { .. },
                }
                | TopCommand::Artifact {
                    command: ArtifactCommand::Remove { .. },
                }
                | TopCommand::CoordinateInstall { .. }
                | TopCommand::SelectInstall { .. }
                | TopCommand::SettleEditorInstall { .. }
                | TopCommand::RestartWindows { .. }
                | TopCommand::Network
        )
    {
        emit_error(
            cli.global.json,
            &AppError::new(
                "daemon_local_only",
                "This operation manages the local installation; omit --device or select local",
            ),
        );
        return ExitCode::FAILURE;
    }

    // Answers from what is installed here, also while the service is off, being
    // replaced or of another version, so it starts and selects none.
    if matches!(cli.command, TopCommand::Network) {
        return match cagents::device::serve_network() {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("cagents network: {error}");
                ExitCode::FAILURE
            }
        };
    }

    // Page removal shares the artifact store's lock and needs no daemon.
    if let TopCommand::Artifact {
        command: command @ ArtifactCommand::Remove { .. },
    } = cli.command
    {
        return match artifact::execute(command) {
            Ok(output) => {
                emit_success(cli.global.json, output);
                ExitCode::SUCCESS
            }
            Err(error) => {
                emit_error(cli.global.json, &error);
                error_exit_code(&error)
            }
        };
    }

    // Maintenance shares the updater's on-disk lock and stays available
    // when the daemon cannot start. It never prepares a device or recovery.
    if let TopCommand::Provider {
        command: ProviderCommand::Storage { provider, clean },
    } = &cli.command
    {
        return match providers::storage(*provider, *clean) {
            Ok(output) => {
                emit_success(cli.global.json, output);
                ExitCode::SUCCESS
            }
            Err(error) => {
                emit_error(cli.global.json, &error);
                error_exit_code(&error)
            }
        };
    }

    // Physical-device image receipts are user-managed local files. Refuse
    // hosted/remote authority before device preparation, staged-owner routing,
    // daemon recovery, or even opening the image store.
    if let TopCommand::Chat {
        command: ChatCommand::ImageAssets { command },
    } = &cli.command
    {
        let legacy = ["CAGENTS_AGENT_TOKEN", "CAGENTS_SESSION_TOKEN"]
            .iter()
            .any(|name| std::env::var_os(name).is_some());
        let hosted = legacy
            || (std::env::var_os(cagents::agent_execution::AUTHORITY_ENV).is_some()
                && !caller_acts_for_person());
        return match chat::image_assets::execute(
            command,
            cli.global.device.as_deref(),
            cagents::device::is_remote(),
            hosted,
        ) {
            Ok(output) => {
                emit_success(cli.global.json, output);
                ExitCode::SUCCESS
            }
            Err(error) => {
                emit_error(cli.global.json, &error);
                error_exit_code(&error)
            }
        };
    }

    let stopping_daemon = matches!(
        &cli.command,
        TopCommand::Daemon {
            command: DaemonCommand::Stop { .. }
        }
    );
    // Reading status must observe the daemon, never start it to answer.
    let reading_daemon_status = matches!(
        &cli.command,
        TopCommand::Daemon {
            command: DaemonCommand::Status
        }
    );
    // The policy a staged owner must inherit. Status is left out: an owner
    // that predates `--no-start` (v0.1.x) would refuse to parse it, and the
    // installer reads `--json daemon status` from that owner.
    let inherited_no_start = stopping_daemon
        || cli.global.no_start
        || std::env::var("CAGENTS_NO_START")
            .is_ok_and(|value| matches!(value.to_ascii_lowercase().as_str(), "1" | "true" | "yes"));
    let no_start = inherited_no_start || reading_daemon_status;
    let _start_policy = StartPolicy::apply(no_start);
    let _output_policy =
        OutputPolicy(JSON_OUTPUT.swap(cli.global.json, std::sync::atomic::Ordering::Relaxed));

    if let TopCommand::Account {
        command: command @ (AccountCommand::LoginHistory { .. } | AccountCommand::Forecasts),
    } = &cli.command
    {
        let result = match (command, local) {
            (AccountCommand::LoginHistory { named, account }, true) => {
                accounts::login_history(named.as_ref().or(account.as_ref()).cloned())
            }
            (AccountCommand::LoginHistory { .. }, false) => Err(AppError::new(
                "login_history_local_only",
                "Sign-in history is local to this installation. Run this command on that device.",
            )),
            (_, true) => accounts::forecasts(),
            (_, false) => Err(AppError::new(
                "forecasts_local_only",
                "Routing forecasts are local to this installation. Run this command on that device.",
            )),
        };
        return match result {
            Ok(output) => {
                emit_success(cli.global.json, output);
                ExitCode::SUCCESS
            }
            Err(error) => {
                emit_error(cli.global.json, &error);
                error_exit_code(&error)
            }
        };
    }

    // Local evidence must remain readable when a staged owner, backend, or
    // daemon cannot start. Do not select/prepare a device or follow a route.
    if matches!(cli.command, TopCommand::Diagnostics) {
        if !local {
            emit_error(
                cli.global.json,
                &AppError::new(
                    "diagnostics_local_only",
                    "Diagnostics inspect this device; omit --device or select local",
                ),
            );
            return ExitCode::FAILURE;
        }
        return match execute(TopCommand::Diagnostics) {
            Ok(output) => {
                emit_success(cli.global.json, output);
                ExitCode::SUCCESS
            }
            Err(error) => {
                emit_error(cli.global.json, &error);
                error_exit_code(&error)
            }
        };
    }

    // This cache belongs to gh's local credential context, not the daemon.
    // Reading it must not prepare a remote backend or recover a staged owner.
    if let TopCommand::Gh { command } = cli.command {
        if cli
            .global
            .device
            .as_deref()
            .is_some_and(|name| name != "local")
            || cagents::device::is_remote()
        {
            emit_error(
                cli.global.json,
                &AppError::new(
                    "github_status_local_only",
                    "Run GitHub status on the device containing the gh credentials; --device is not supported",
                ),
            );
            return ExitCode::FAILURE;
        }
        return match gh::execute(command) {
            Ok(output) => {
                let code = output.exit_code();
                emit_success(cli.global.json, output);
                code
            }
            Err(error) => {
                emit_error(cli.global.json, &error);
                error_exit_code(&error)
            }
        };
    }

    if matches!(&cli.command, TopCommand::Mobile { command } if !command.uses_daemon()) {
        return match execute(cli.command) {
            Ok(output) => {
                emit_success(cli.global.json, output);
                ExitCode::SUCCESS
            }
            Err(error) => {
                emit_error(cli.global.json, &error);
                error_exit_code(&error)
            }
        };
    }

    // Links are this computer's: the command reaches each device itself.
    if let TopCommand::Device { command } = cli.command {
        if cli
            .global
            .device
            .as_deref()
            .is_some_and(|name| name != "local")
            || cagents::device::is_remote()
        {
            emit_error(
                cli.global.json,
                &AppError::new(
                    "device",
                    "Run `cagents device` without --device; it names the device itself",
                ),
            );
            return ExitCode::FAILURE;
        }
        let _device_cleanup = cagents::device::Cleanup;
        return match devices::execute(command) {
            Ok(output) => {
                emit_success(cli.global.json, output);
                ExitCode::SUCCESS
            }
            Err(error) => {
                emit_error(cli.global.json, &error);
                error_exit_code(&error)
            }
        };
    }

    let _device_cleanup = cagents::device::Cleanup;
    if let Err(error) = cagents::device::select(cli.global.device.as_deref()) {
        emit_error(cli.global.json, &AppError::new("device", error));
        return ExitCode::FAILURE;
    }
    if cagents::device::is_remote() && matches!(cli.command, TopCommand::Linear(_)) {
        emit_error(
            cli.global.json,
            &AppError::new(
                "linear_remote_unsupported",
                "Run Linear commands on the device containing the worktree and API key; --device is not supported for Linear",
            ),
        );
        return ExitCode::FAILURE;
    }
    // Consult only a running registry for an invalid local list filter.
    let existing_only = match &cli.command {
        TopCommand::Channel { command } => match channel_list_path_error(command) {
            Ok(Some(error)) => {
                let absent = match cagents::terminal_ipc::local_daemon_socket_path() {
                    Ok(socket) => {
                        socket
                            .symlink_metadata()
                            .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
                            && confirm_daemon_absent(&socket).is_ok()
                    }
                    Err(error) => error.kind() == io::ErrorKind::NotFound,
                };
                if absent {
                    emit_error(cli.global.json, &error);
                    return ExitCode::FAILURE;
                }
                true
            }
            Ok(None) => false,
            Err(error) => {
                emit_error(cli.global.json, &error);
                return ExitCode::FAILURE;
            }
        },
        _ => false,
    };
    // Retain legacy write scope before installer recovery or an older CLI can
    // handle the command. Legacy reads keep their original routing; a scoped
    // legacy write uses this client's selected host.
    let project_channel_context =
        scoped_model_command(&cli.command).then(ProjectChannelContext::capture);
    // Preserve the original caller before operational recovery or delegation
    // to a staged CLI whose caller-scoped service transport may predate this policy.
    let service_context = (matches!(
        &cli.command,
        TopCommand::Automation { .. }
            | TopCommand::Command { .. }
            | TopCommand::Work { .. }
            | TopCommand::Candidates { .. }
    ) || matches!(
        &cli.command,
        TopCommand::Agent { command } if !matches!(command, AgentCommand::Console { .. })
    ))
    .then(ServiceRequestContext::capture);
    if !cagents::device::is_remote()
        && routes_to_staged_owner_as(&cli.command, project_channel_context.as_ref())
    {
        let scoped = service_context
            .as_ref()
            .is_some_and(ServiceRequestContext::scoped);
        let executable = cagents::process::current_executable().unwrap_or_default();
        let staged_cli = if !scoped {
            let recover =
                !no_start && !existing_only && staged_command_requires_daemon(&cli.command);
            staged_lookup(&executable, recover)
                .map(|bin| bin.map(|bin| bin.join(cagents::companion::Product::Cli.file_name())))
        } else if matches!(
            cli.command,
            TopCommand::Agent {
                command: AgentCommand::List { .. } | AgentCommand::Spawn { .. }
            }
        ) {
            // Use only a live owner whose shipped CLI handles this scoped
            // request. Resolve it before Spawn can read the original stdin.
            let owner = cagents::install_guard::staged_agent_owner_cli(&executable)
                .inspect_err(
                    |error| tracing::debug!(%error, "could not verify staged agent routing"),
                )
                .ok()
                .flatten();
            Ok(owner)
        } else {
            Ok(None)
        };
        match staged_cli {
            Ok(Some(executable)) => {
                use std::os::unix::process::CommandExt;
                let mut command = Command::new(executable);
                // Carry implicit stop policy into the matched CLI. Scoped
                // delegation never starts or recovers a missing service.
                if (inherited_no_start || scoped || existing_only) && !cli.global.no_start {
                    command.arg("--no-start");
                }
                command.args(&arguments[1..]);
                cagents::install_guard::sanitize_child_environment(&mut command);
                let error = command.exec();
                emit_error(cli.global.json, &AppError::new("deferred_install", error));
                return ExitCode::FAILURE;
            }
            Ok(None) => (),
            Err(error) => {
                emit_error(cli.global.json, &AppError::new("deferred_install", error));
                return ExitCode::FAILURE;
            }
        }
    }
    if let TopCommand::Daemon {
        command:
            DaemonCommand::Bridge {
                mobile,
                phone,
                start_work,
                pair,
                multiplex,
                carry,
            },
    } = cli.command
    {
        if let Some(directory) = pair {
            return match cagents::mobile::pairing::serve_pairing(&directory) {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("cagents daemon bridge --pair: {error}");
                    ExitCode::FAILURE
                }
            };
        }
        let served = if mobile {
            use cagents::mobile::access::{Ability, Allowed, Claim};
            crate::mobile_bridge::serve_bridge(match phone {
                Some(phone) => Claim::Phone(phone),
                None if start_work => Claim::Unnamed([Ability::StartWork].into_iter().collect()),
                None => Claim::Unnamed(Allowed::follow()),
            })
        } else if multiplex {
            // Before anything that can wait on the daemon, so the computer
            // that started this knows SSH got this far. It knows already of a
            // session that another version served until now.
            if carry.is_none() {
                cagents::device::report_bridge_started();
            }
            cagents::device::serve_multiplexed(carry)
        } else {
            // Before anything that can wait on the daemon, so the computer
            // that started this knows SSH got this far.
            cagents::device::report_bridge_started();
            cagents::device::serve_stdio()
        };
        return match served {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) if cagents::device::daemon_absent(&error) => {
                cagents::device::report_absent_bridge();
                ExitCode::from(cagents::device::BRIDGE_ABSENT_EXIT)
            }
            Err(error) if cagents::device::daemon_transitioning(&error) => {
                eprintln!("cagents daemon bridge: {error}");
                cagents::device::report_transitioning_bridge(&error);
                ExitCode::from(cagents::device::BRIDGE_TRANSITION_EXIT)
            }
            Err(error) => {
                eprintln!("cagents daemon bridge: {error}");
                ExitCode::FAILURE
            }
        };
    }
    if cagents::device::is_remote()
        && !matches!(cli.command, TopCommand::Ui { .. })
        && let Err(error) = cagents::device::prepare_with(effective_authority())
    {
        if cagents::device::daemon_absent(&error) {
            if stopping_daemon {
                emit_success(cli.global.json, already_stopped());
                return ExitCode::SUCCESS;
            }
            if reading_daemon_status {
                emit_success(cli.global.json, remote_daemon_not_serving(false));
                return ExitCode::SUCCESS;
            }
            emit_error(cli.global.json, &AppError::new("daemon_not_running", error));
            return ExitCode::FAILURE;
        }
        if reading_daemon_status {
            use cagents::device::RemoteStatusRefusal;
            match cagents::device::remote_status_refusal() {
                Some(RemoteStatusRefusal::LeaseHeld { daemon_present }) => {
                    emit_success(cli.global.json, remote_daemon_not_serving(daemon_present));
                    return ExitCode::SUCCESS;
                }
                Some(RemoteStatusRefusal::OldCli) => {
                    let name = &cagents::device::selected()
                        .expect("selected remote device")
                        .name;
                    emit_error(
                        cli.global.json,
                        &AppError::new(
                            "device_cli_too_old",
                            format!(
                                "{name} runs a cagents CLI too old to check background service status over SSH. Run `cagents device update {name}` to update the device."
                            ),
                        ),
                    );
                    return ExitCode::FAILURE;
                }
                None => {}
            }
        }
        emit_error(cli.global.json, &device_app_error(error));
        return ExitCode::FAILURE;
    }
    if let TopCommand::Sessions(arguments) = &cli.command
        && let Some(interval_secs) = arguments.watch
    {
        return match sessions::watch(
            arguments,
            Duration::from_secs(interval_secs),
            cli.global.json,
        ) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                emit_error(cli.global.json, &error);
                error_exit_code(&error)
            }
        };
    }
    let handles = device_handles::handles(&mut cli.command).to_vec();
    match execute_with_model_context(cli.command, project_channel_context, service_context) {
        Ok(output) => {
            let code = output.exit_code();
            emit_success(cli.global.json, output);
            code
        }
        Err(mut error) => {
            device_handles::locate(&mut error.message, &handles);
            emit_error(cli.global.json, &error);
            error_exit_code(&error)
        }
    }
}

/// Whether `command` is one the running service answers, rather than one that
/// starts, ends or replaces it, or that needs none.
fn asks_the_service(command: &TopCommand) -> bool {
    match command {
        TopCommand::Daemon { .. }
        | TopCommand::Ui { .. }
        | TopCommand::Provider {
            command: ProviderCommand::Storage { .. },
        }
        | TopCommand::Artifact {
            command: ArtifactCommand::Remove { .. },
        }
        | TopCommand::Chat {
            command: ChatCommand::ImageAssets { .. },
        }
        | TopCommand::Account {
            command: AccountCommand::LoginHistory { .. } | AccountCommand::Forecasts,
        } => false,
        TopCommand::Linear(_) => true,
        command => staged_command_requires_daemon(command),
    }
}

fn staged_command_requires_daemon(command: &TopCommand) -> bool {
    match command {
        TopCommand::Mobile { command } => command.uses_daemon(),
        TopCommand::Daemon {
            command: DaemonCommand::Start,
        }
        | TopCommand::Ui { .. }
        | TopCommand::Terminal { .. }
        | TopCommand::Project { .. }
        | TopCommand::Channel { .. }
        | TopCommand::Pane { .. }
        | TopCommand::Browser { .. }
        | TopCommand::Artifact { .. }
        | TopCommand::Automation { .. }
        | TopCommand::Command { .. }
        | TopCommand::Work { .. }
        | TopCommand::Candidates { .. }
        | TopCommand::Account { .. }
        | TopCommand::Models(_)
        | TopCommand::Provider { .. }
        | TopCommand::Chat { .. }
        | TopCommand::Whoami(_)
        | TopCommand::Usage(_)
        | TopCommand::Sessions(_)
        | TopCommand::Transcript(_)
        | TopCommand::Resume(_)
        | TopCommand::Send(_)
        | TopCommand::Compact(_)
        | TopCommand::Ask(_)
        | TopCommand::Reply(_)
        | TopCommand::Inbox(_) => true,
        TopCommand::Agent { command } => !matches!(command, AgentCommand::Console { .. }),
        // These paths do not call ensure_daemon_ready. Internal helpers and new
        // commands remain non-recovering until their actual contract requires it.
        _ => false,
    }
}

fn routes_to_staged_owner(command: &TopCommand) -> bool {
    #[cfg(target_os = "linux")]
    if matches!(
        command,
        TopCommand::FinishPackageUpgrade
            | TopCommand::FinishUpdateHandoff
            | TopCommand::TakeOverUpdate { .. }
    ) {
        return false;
    }
    // `daemon upgrade` enters the served candidate's updater. An older owner's
    // preflight cannot qualify the panes this candidate knows how to carry.
    !matches!(
        command,
        TopCommand::Completions { .. }
            | TopCommand::Diagnostics
            | TopCommand::Update { .. }
            | TopCommand::Gh { .. }
            | TopCommand::Device { .. }
            // A paired console already has its exact daemon endpoint and
            // opaque execution authority. It starts during daemon restore,
            // while the updater still holds the installation launch fence.
            | TopCommand::Agent {
                command: AgentCommand::Console { .. }
            }
            | TopCommand::CoordinateInstall { .. }
            | TopCommand::VerifyInstallGuard { .. }
            | TopCommand::RecordDeferredInstall { .. }
            | TopCommand::SettleEditorInstall { .. }
            | TopCommand::SelectInstall { .. }
            | TopCommand::UpdateWorker { .. }
            | TopCommand::RestartWindows { .. }
            | TopCommand::Daemon {
                command: DaemonCommand::ProtocolVersion
                    | DaemonCommand::VerifyUpdateLease
                    | DaemonCommand::LatestUpdate
                    | DaemonCommand::CaptureUpdateCensus { .. }
                    | DaemonCommand::VerifyUpdateCensus { .. }
                    | DaemonCommand::InspectUpdateRecovery { .. }
                    | DaemonCommand::InspectPendingUpdateRecovery { .. }
                    | DaemonCommand::SettleInterruptedUpdate { .. }
                    | DaemonCommand::RecoverUpdate { .. }
                | DaemonCommand::ReopenUpdateWindows { .. }
                    | DaemonCommand::StopForRebuild { .. }
                    // Its own start routes to the owner; an older owner's
                    // CLI has no verb for the rest.
                    | DaemonCommand::Restart { .. }
                    // An older owner's CLI looks for no running agents. This
                    // one can archive a checkpoint that it can't decode.
                    | DaemonCommand::AbandonUpgrade { .. }
                    | DaemonCommand::Upgrade { .. }
                    // It passes bytes to whichever daemon listens. As an
                    // older one it would never learn of the next update.
                    | DaemonCommand::Bridge {
                        multiplex: true,
                        ..
                    }
                    | DaemonCommand::StoreSchema
                    | DaemonCommand::DowngradeStore { .. }
            }
    )
}

fn execute(command: TopCommand) -> Result<CommandOutput, AppError> {
    execute_with_model_context(command, None, None)
}

fn execute_with_model_context(
    command: TopCommand,
    project_channel_context: Option<ProjectChannelContext>,
    service_context: Option<ServiceRequestContext>,
) -> Result<CommandOutput, AppError> {
    match command {
        TopCommand::Completions { shell } => Ok(completions::execute(shell)),
        TopCommand::Network => unreachable!("answered before a service is looked for"),
        TopCommand::Diagnostics => {
            let report = cagents::diagnostics::inspect().map_err(|_| {
                AppError::new(
                    "diagnostics_unavailable",
                    "Private diagnostics could not be safely read",
                )
            })?;
            let human = report.human();
            Ok(CommandOutput {
                command: "diagnostics",
                data: serde_json::to_value(report).map_err(|_| {
                    AppError::new(
                        "diagnostics_unavailable",
                        "Private diagnostics could not be encoded",
                    )
                })?,
                human,
            })
        }
        TopCommand::Linear(command) => linear::execute(command),
        TopCommand::Gh { command } => gh::execute(command),
        TopCommand::Device { command } => devices::execute(command),
        TopCommand::Automation { command } => match service_context {
            Some(context) => automations::execute_with_context(command, &context),
            None => automations::execute(command),
        },
        TopCommand::Command { command } => match service_context {
            Some(context) => commands::execute(command, &context),
            None => commands::execute(command, &ServiceRequestContext::capture()),
        },
        TopCommand::Work { command, list } => {
            let command = command.unwrap_or(WorkCommand::List(list));
            match service_context {
                Some(context) => work::execute_with_context(command, &context),
                None => work::execute(command),
            }
        }
        TopCommand::Candidates { command } => candidates::execute(
            command,
            &service_context.unwrap_or_else(ServiceRequestContext::capture),
        ),
        TopCommand::Agent { command } => match service_context {
            Some(context) => agents::execute_with_context(command, &context),
            None => agents::execute(command),
        },
        TopCommand::Models(arguments) => models::execute(arguments),
        TopCommand::Whoami(arguments) => sessions::whoami(arguments),
        TopCommand::Account { command } => accounts::execute(command),
        TopCommand::Usage(arguments) => usage::execute(arguments),
        TopCommand::Provider { command } => providers::execute(command),
        TopCommand::Chat { command } => chat::execute(command),
        TopCommand::Sessions(arguments) => sessions::list(arguments),
        TopCommand::Transcript(arguments) => transcript::read(arguments),
        TopCommand::Artifact { command } => artifact::execute(command),
        TopCommand::Resume(arguments) => resume::resume(arguments),
        TopCommand::Send(arguments) => messages::send(arguments),
        TopCommand::Compact(arguments) => compact::execute(arguments),
        TopCommand::Ask(arguments) => messages::ask(arguments),
        TopCommand::Reply(arguments) => messages::reply(arguments),
        TopCommand::Inbox(arguments) => messages::inbox(arguments),
        TopCommand::CoordinateInstall {
            prefix,
            installer,
            stage_only,
            publish_only,
            arguments,
        } => {
            use cagents::install_guard::InstallMode;
            let mode = if publish_only {
                InstallMode::Publish
            } else if stage_only {
                InstallMode::Stage
            } else {
                InstallMode::Replace
            };
            cagents::install_guard::run(&prefix, &installer, &arguments, mode)
                .map_err(|error| AppError::new("install", error))?;
            let selected = stage_only && arguments.iter().any(|argument| argument == "--select");
            Ok(CommandOutput {
                command: "update.coordinate_install",
                data: json!({"reopened": !stage_only && !publish_only, "staged": stage_only, "selected": selected}),
                human: if publish_only {
                    "Installation published"
                } else if selected {
                    "Installed version selected; running windows and background service preserved"
                } else if stage_only {
                    "Update staged; running windows and background service preserved"
                } else {
                    "Installer finished; saved windows reopened"
                }
                .into(),
            })
        }
        TopCommand::VerifyInstallGuard {
            stage_only,
            publish_only,
        } => {
            (if publish_only {
                cagents::install_guard::verify_publication()
            } else if stage_only {
                instance::validate_stage_guard()
            } else {
                instance::validate_install_guard()
            })
            .map_err(|error| AppError::new("install", error))?;
            Ok(CommandOutput {
                command: "update.verify_install_guard",
                data: json!({"valid": true}),
                human: "Installer owns the application update fence".into(),
            })
        }
        TopCommand::RecordDeferredInstall {
            stage_only,
            prefix,
            version_root,
        } => {
            let stage = if stage_only {
                Some((prefix.as_deref().unwrap(), version_root.as_deref().unwrap()))
            } else {
                None
            };
            cagents::install_guard::record_deferred(stage)
                .map_err(|error| AppError::new("install", error))?;
            Ok(CommandOutput {
                command: "update.record_deferred_install",
                data: json!({"deferred":true}),
                human: "Background service replacement deferred".into(),
            })
        }
        TopCommand::SettleEditorInstall { previous, job } => {
            cagents::update::settle_editor_install(&previous, job.as_deref())
                .map_err(|error| AppError::new("install", error))?;
            Ok(CommandOutput {
                command: "update.settle_editor_install",
                data: json!({}),
                human: String::new(),
            })
        }
        TopCommand::SelectInstall {
            prefix,
            version_root,
            expect_current,
        } => {
            cagents::install_guard::select_staged(&prefix, &version_root, &expect_current)
                .map_err(|error| AppError::new("install", error))?;
            Ok(CommandOutput {
                command: "update.select_install",
                data: json!({"selected": true}),
                human: "Installed version selected".into(),
            })
        }
        TopCommand::Ui {
            new_window,
            window,
            source,
            caller_reports_startup_failure,
        } => launch_ui(
            new_window,
            window.as_deref(),
            source.as_deref(),
            caller_reports_startup_failure,
        ),
        TopCommand::Mobile {
            command: cagents::control::grammar::mobile_notify::MobileCommand::Notify { command },
        } => mobile_notify::execute(command, !human_output()),
        TopCommand::Mobile { command } => mobile_phones::execute(command),
        TopCommand::Daemon { command } => execute_daemon(command),
        TopCommand::Terminal { command } => match project_channel_context {
            Some(context) => execute_terminal_as(command, &context),
            None => execute_terminal(command),
        },
        TopCommand::Project { command } => match project_channel_context {
            Some(context) => execute_project_as(command, &context),
            None => execute_project(command),
        },
        TopCommand::Channel { command } => match project_channel_context {
            Some(context) => execute_channel_as(command, &context),
            None => execute_channel(command),
        },
        TopCommand::Pane { command } => channels::execute_pane(
            command,
            &project_channel_context.unwrap_or_else(ProjectChannelContext::capture),
        ),
        TopCommand::Browser { command } => browsers::execute(
            command,
            &project_channel_context.unwrap_or_else(ProjectChannelContext::capture),
        ),
        TopCommand::Update { version, back } => update::execute(version, back),
        TopCommand::UpdateWorker { job_id } => {
            cagents::update::run_worker(&job_id).map_err(|error| AppError::new("update", error))?;
            Ok(CommandOutput {
                command: "update.worker",
                data: json!({ "job_id": job_id, "complete": true }),
                human: "Application update complete".into(),
            })
        }
        #[cfg(target_os = "linux")]
        TopCommand::TakeOverUpdate { job_id } => {
            let taken_over = cagents::update::take_over(&job_id)
                .map_err(|error| AppError::new("update", error))?;
            Ok(CommandOutput {
                command: "update.take_over",
                data: json!({ "job_id": job_id, "taken_over": taken_over }),
                human: String::new(),
            })
        }
        #[cfg(target_os = "linux")]
        TopCommand::FinishPackageUpgrade => {
            let finished = cagents::update::run_package_upgrade()
                .map_err(|error| AppError::new("update", error))?;
            Ok(CommandOutput {
                command: "update.finish_package",
                data: json!({ "finished": finished }),
                human: String::new(),
            })
        }
        #[cfg(target_os = "linux")]
        TopCommand::FinishUpdateHandoff => {
            cagents::update::finish_linux_update_handoff()
                .map_err(|error| AppError::new("update", error))?;
            Ok(CommandOutput {
                command: "update.finish_handoff",
                data: json!({}),
                human: String::new(),
            })
        }
        TopCommand::RestartWindows { instance } => {
            cagents::update::restart_windows(&instance)
                .map_err(|error| AppError::new("update", error))?;
            Ok(CommandOutput {
                command: "update.restart_windows",
                data: json!({ "instance": instance, "reopened": true }),
                human: "Saved windows reopened with the installed build".into(),
            })
        }
    }
}

fn launch_ui(
    new_window: bool,
    slot: Option<&str>,
    source: Option<&str>,
    caller_reports_startup_failure: bool,
) -> Result<CommandOutput, AppError> {
    // What the application menu's entry runs.
    #[cfg(target_os = "linux")]
    let plain = !new_window && slot.is_none();
    let remote_new_window = new_window && cagents::device::is_remote();
    let new_window = new_window && !remote_new_window;
    // A window switched to a device reopens there, unless this computer was
    // asked for by name, as a switch back to it does. Any window already open
    // comes forward first, as it always has.
    let follow_placement =
        !new_window && !cagents::device::is_remote() && !cagents::device::local_chosen();
    // The windows open now are of the version this one was installed over, and
    // the one that starts replaces them.
    let replaces_windows = cagents::update::package_upgrade_waits();
    if follow_placement
        && slot.is_none()
        && !replaces_windows
        && instance::activate_running_ui().map_err(|error| AppError::new("launch", error))?
    {
        return Ok(already_running_ui_output());
    }
    let placed = follow_placement
        .then(|| placed_device(slot.unwrap_or(instance::PRIMARY_WINDOW)))
        .flatten();
    let device = placed
        .clone()
        .or_else(|| cagents::device::selected().map(|device| device.name.clone()));
    let scoped_slot = if remote_new_window {
        Some(cagents::device::fresh_window_slot())
    } else if let Some(placed) = &placed {
        Some(cagents::device::scoped_window_slot(
            placed,
            slot.unwrap_or(instance::PRIMARY_WINDOW),
        ))
    } else {
        cagents::device::window_slot(slot).map_err(|error| AppError::new("device", error))?
    };
    let slot = scoped_slot.as_deref();
    let activate = || match slot {
        Some(slot) => instance::activate_window(slot),
        None => instance::activate_running_ui(),
    };
    if !new_window
        && !replaces_windows
        && activate().map_err(|error| AppError::new("launch", error))?
    {
        return Ok(already_running_ui_output());
    }
    // A screen already says why this device window did not open, and offers
    // to try again; another attempt beside it would only stack a second one.
    // A caller that explains its own failure, such as the device menu, still
    // tries: should the window open, that screen's Try again just raises it.
    if device.is_some()
        && !caller_reports_startup_failure
        && let Some(slot) = slot
        && instance::device_reconnect_showing(slot)
    {
        // It may be behind other windows. One that can't be raised is still
        // the one to use.
        if let Err(error) = instance::activate_device_reconnect(slot) {
            tracing::warn!(%error, slot, "could not raise the reconnect screen");
        }
        return Ok(already_running_ui_output());
    }
    // A window that switches device or opens another reports a failure itself,
    // and the startup error dialog and the tray mark theirs. Only a command
    // someone runs in a session is told to open the window elsewhere.
    let from_app = caller_reports_startup_failure
        || std::env::var_os(instance::UI_LAUNCH_FROM_APP_ENV).is_some();
    if !from_app && window_would_end_with_session() {
        // The entry gets here too, from a panel or launcher that was itself
        // started in a session.
        #[cfg(target_os = "linux")]
        if plain && human_output() {
            cagents::control::tell_desktop(
                "cagents was asked to open from inside one of its own terminals or chats, and \
                 the window would close with that session. If you used a panel or launcher, it \
                 was started from a terminal inside cagents: restart it outside cagents, or run \
                 `cagents ui` in a system terminal.",
            );
        }
        return Err(AppError::new(
            "permission_denied",
            "A window can't be opened from a terminal or chat inside cagents, because it would \
             close with that session. Open cagents from the application menu, or run this command \
             in a system terminal outside cagents.",
        ));
    }
    let executable = cagents::companion::Product::Ui
        .beside_current()
        .map_err(|error| AppError::new("launch", error))?;
    let mut predecessor = PredecessorWait::new();
    let _notice = PredecessorNotice;
    loop {
        let mut command = Command::new(&executable);
        command.args(window_device_arguments(
            device.as_deref(),
            cagents::device::local_chosen(),
        ));
        if new_window {
            command.arg("--new-window");
        }
        if let Some(source) = source {
            command.args(["--from-window", source]);
        }
        if caller_reports_startup_failure {
            command.arg(instance::CALLER_REPORTS_STARTUP_FAILURE_ARGUMENT);
        }

        if let Some(slot) = slot {
            command.args(["--window", slot]);
        }
        let Err(error) = spawn_ui_process(&mut command) else {
            break;
        };
        if new_window || !handshake_reports_already_running(&error) {
            return Err(launch_error(error));
        }
        if activate().map_err(|error| AppError::new("launch", error))? {
            return Ok(already_running_ui_output());
        }
        // The window's lease is held, yet nothing takes an activation: its
        // window has closed and the process is finishing its exit. Wait for
        // it to release the lease rather than report a window nobody sees.
        let raised = predecessor.wait(
            &activate,
            || {
                instance::release_hidden_startup_wait_notice();
                instance::window_running(slot.unwrap_or(instance::PRIMARY_WINDOW)).unwrap_or(false)
            },
            || !caller_reports_startup_failure && tell_person_of_wait(&executable),
        );
        match raised.map_err(|error| AppError::new("launch", error))? {
            PredecessorExit::Raised => return Ok(already_running_ui_output()),
            // A new window explains its own wait, if it has one.
            PredecessorExit::Released => instance::dismiss_startup_wait_notice(),
            PredecessorExit::TimedOut => return Err(AppError::new("launch", error)),
        }
    }
    Ok(CommandOutput {
        command: "ui",
        data: json!({ "launched": true, "executable": executable }),
        human: "cagents-ui started".to_owned(),
    })
}

/// How a wait for a closed window's process ended.
#[derive(Debug, PartialEq, Eq)]
enum PredecessorExit {
    /// Another launch opened the window meanwhile, and it came forward.
    Raised,
    /// The window's lease looks free: starting it again is worth trying.
    Released,
    TimedOut,
}

/// The wait for closed windows to finish exiting, over one launch.
struct PredecessorWait {
    since: Instant,
    /// Whether a person sees why it takes a while, once that was tried.
    told: Option<bool>,
}

impl PredecessorWait {
    fn new() -> Self {
        Self {
            since: Instant::now(),
            told: None,
        }
    }

    /// Waits until the closed window's process has gone. An exit is bounded,
    /// except that it never cuts off work already begun, such as a checkout,
    /// whose hooks and filters can take minutes. So a person who was told what
    /// goes on waits as long as the process does; a program gets its answer
    /// after the usual exit.
    fn wait(
        &mut self,
        mut activate: impl FnMut() -> io::Result<bool>,
        running: impl Fn() -> bool,
        tell: impl Fn() -> bool,
    ) -> io::Result<PredecessorExit> {
        loop {
            let waited = self.since.elapsed();
            let held = running();
            if held && self.told.is_none() && waited >= UI_PREDECESSOR_NOTICE_DELAY {
                self.told = Some(tell());
            }
            // Past the usual exit, a free lease is worth one more start after
            // a wait; a start refused with nothing to wait for ends here.
            if waited >= UI_PREDECESSOR_EXIT_TIMEOUT && self.told != Some(true) {
                return Ok(PredecessorExit::TimedOut);
            }
            thread::sleep(UI_PREDECESSOR_EXIT_POLL);
            if activate()? {
                return Ok(PredecessorExit::Raised);
            }
            if !held {
                self.told = None;
                return Ok(PredecessorExit::Released);
            }
        }
    }
}

/// Tells whoever opened cagents why its window takes a while. `false` when
/// nobody would see it.
fn tell_person_of_wait(executable: &Path) -> bool {
    use std::io::IsTerminal as _;
    if !human_output() {
        return false;
    }
    if io::stderr().is_terminal() {
        eprintln!(
            "The window you closed is still finishing something, such as creating a worktree. \
             cagents opens as soon as that is done."
        );
        return true;
    }
    let display = !cfg!(target_os = "linux")
        || ["WAYLAND_DISPLAY", "DISPLAY"]
            .iter()
            .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()));
    display
        && instance::show_startup_wait_notice(|| {
            instance::spawn_startup_wait_notice(executable, &[instance::STARTUP_WAIT_CLOSING])
        })
        .inspect_err(|error| tracing::warn!(%error, "could not show the startup notice"))
        .is_ok()
}

/// Closes the notice of a wait however the launch ends.
struct PredecessorNotice;

impl Drop for PredecessorNotice {
    fn drop(&mut self) {
        instance::dismiss_startup_wait_notice();
    }
}

/// Whether a window started by this process would belong to the cagents
/// session it runs in, and so end with it. On Linux a window stays in the
/// session's scope and process tree; on macOS it leaves both.
fn window_would_end_with_session() -> bool {
    cfg!(target_os = "linux") && std::env::var_os(cagents::agent_execution::AUTHORITY_ENV).is_some()
}

/// The saved device that window `slot` of this computer last switched to.
/// A device no longer saved here, or that this version can't connect to,
/// leaves the window on this computer.
fn placed_device(slot: &str) -> Option<String> {
    let device = cagents::device::placement::device(slot)
        .inspect_err(|error| tracing::warn!(%error, "could not read which device a window shows"))
        .ok()??;
    match cagents::device::saved(&device) {
        Ok(Some(_)) => Some(device),
        Ok(None) => {
            tracing::warn!(
                device,
                slot,
                "the device a window showed is no longer saved"
            );
            None
        }
        Err(error) => {
            tracing::warn!(device, slot, %error, "could not use the device a window showed");
            None
        }
    }
}

/// The error a command reports when the selected device could not be
/// prepared, with what a caller needs to act on it without reading the
/// sentence: protocols for a mismatch, or the carrier's failure details.
fn device_app_error(error: io::Error) -> AppError {
    let mismatch = cagents::device::incompatible(&error).map(|mismatch| {
        json!({
            "device": mismatch.device,
            "protocol": mismatch.actual,
            "expected": cagents::terminal_ipc::PROTOCOL_VERSION,
        })
    });
    let unreachable = cagents::device::unreachable(&error).map(|unreachable| {
        let mut details = json!({
            "device": unreachable.device,
            "reason": unreachable.reason.to_string(),
        });
        if let Some(host) = unreachable.recovery.ssh_host() {
            details["host"] = json!(host);
        }
        if let Some(connection) = unreachable.connection {
            details["connection"] = json!(connection);
        }
        if unreachable.reason == cagents::device::UnreachableReason::PeerOffline {
            details["cause"] = json!("peer_offline");
        }
        details
    });
    let unresponsive = cagents::device::unresponsive(&error).map(|unresponsive| {
        use cagents::device::Reached;
        let mut details = json!({"device": unresponsive.device});
        let ssh_host = unresponsive.recovery.ssh_host();
        if let Some(host) = ssh_host {
            details["host"] = json!(host);
        }
        details["reached"] = json!(match unresponsive.reached {
            Reached::PeerReached if ssh_host.is_some() => "logged_in",
            Reached::PeerReached => "peer_reached",
            Reached::BridgeStarted => "bridge_started",
        });
        if let Some(connection) = unresponsive.connection {
            details["connection"] = json!(connection);
        }
        details
    });
    let kind = if error.kind() == io::ErrorKind::PermissionDenied {
        "permission_denied"
    } else if mismatch.is_some() {
        "device_incompatible"
    } else if let Some(reachability) = cagents::device::reachability_kind(&error) {
        reachability.error_kind()
    } else {
        "device"
    };
    AppError {
        details: mismatch.or(unreachable).or(unresponsive),
        ..AppError::new(kind, error)
    }
}

/// Reports the child's reachability failure by kind, including through an
/// older companion that still sends plain SSH text.
fn launch_error(error: io::Error) -> AppError {
    launch_error_on(cagents::device::selected(), error)
}

fn launch_error_on(device: Option<&cagents::device::Device>, error: io::Error) -> AppError {
    use cagents::device::{Reachability, startup_failure};
    if let Some(failure) = startup_failure(&error) {
        let mut details = json!({ "device": failure.device });
        if let Some(host) = &failure.host {
            details["host"] = json!(host);
        }
        if let Some(connection) = failure.connection {
            details["connection"] = json!(connection);
        }
        return AppError {
            details: Some(details),
            ..AppError::new(failure.reachability.error_kind(), error)
        };
    }
    if let Some(device) = device
        && let Some(reachability) =
            Reachability::from_legacy_message(&device.name, &error.to_string())
    {
        return AppError {
            details: Some(json!({ "device": device.name, "host": device.host })),
            ..AppError::new(reachability.error_kind(), error)
        };
    }
    AppError::new("launch", error)
}
fn already_running_ui_output() -> CommandOutput {
    CommandOutput {
        command: "ui",
        data: json!({ "launched": true, "already_running": true }),
        human: "cagents is already running".to_owned(),
    }
}

/// The arguments that tell a new window where it runs. One asked for on this
/// computer is told so: it says nothing of a device it may have been on.
fn window_device_arguments(device: Option<&str>, local_chosen: bool) -> Vec<&str> {
    match device {
        Some(device) => vec!["--device", device, "--device-window-scoped"],
        None if local_chosen => vec!["--device", "local"],
        None => Vec::new(),
    }
}

fn handshake_reports_already_running(error: &io::Error) -> bool {
    error.to_string() == instance::ApplicationLeaseError::AlreadyRunning.to_string()
}

/// Retained native conversations that the last daemon upgrade could not
/// reattach and that have not since been reattached or closed, as structured
/// data and a human warning. `None` when nothing needs attention, and for
/// another device, whose record this computer doesn't have.
fn upgrade_attention() -> Option<(Value, String)> {
    if cagents::device::is_remote() {
        return None;
    }
    let (evidence, conversations) = match cagents::upgrade::handoff::Store::existing() {
        Ok(None) => return None,
        Ok(Some(store)) => (Some(store.unattached_path()), store.unattached()),
        Err(error) => (None, Err(error)),
    };
    let conversations = match conversations {
        Ok(conversations) if conversations.is_empty() => return None,
        Ok(conversations) => conversations,
        Err(error) => {
            return Some((
                json!({ "evidence": evidence, "error": error }),
                format!(
                    "cannot read the update's record of retained chats: {}",
                    printable(&error)
                ),
            ));
        }
    };
    Some((
        json!({ "evidence": evidence, "unattached_conversations": conversations }),
        describe_unattached(&conversations, evidence.as_deref()),
    ))
}

fn describe_unattached(
    conversations: &[cagents::upgrade::handoff::UnattachedSummary],
    evidence: Option<&Path>,
) -> String {
    use cagents::upgrade::handoff::UnattachedDisposition;
    let plural = |count: usize| if count == 1 { "" } else { "s" };
    let mut text = String::new();
    for (disposition, headline) in [
        (
            UnattachedDisposition::Retained,
            "retained chat{s} could not be reattached after the background service update. Nothing was restarted or resent for them and their providers were left as they were; open each in cagents to see why, then recover or close it.",
        ),
        (
            UnattachedDisposition::Stopped,
            "chat{s} could not be restarted after the background service update. The update left none of them running and resent nothing; open each in cagents to reopen it, unless its line below names another way.",
        ),
    ] {
        let group = conversations
            .iter()
            .filter(|conversation| conversation.disposition == disposition)
            .collect::<Vec<_>>();
        if group.is_empty() {
            continue;
        }
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&format!(
            "{} {}",
            group.len(),
            headline.replace("{s}", plural(group.len()))
        ));
        for conversation in group {
            text.push_str(&format!(
                "\n  {} {} in {}: {}",
                conversation.provider.label(),
                printable(
                    conversation
                        .conversation
                        .as_deref()
                        .unwrap_or("(unconfirmed chat)")
                ),
                printable(&conversation.working_directory.to_string_lossy()),
                printable(&conversation.reason),
            ));
        }
    }
    if let Some(evidence) = evidence {
        text.push_str(&format!(
            "\n  evidence: {}",
            printable(&evidence.to_string_lossy())
        ));
    }
    text
}

/// Escapes control characters, such as terminal escape sequences in a
/// provider's error, and bidirectional formatting characters, which can
/// visually reorder what follows them, before text recorded by the daemon
/// reaches a terminal.
fn printable(text: &str) -> String {
    let mut printable = String::with_capacity(text.len());
    for character in text.chars() {
        if character.is_control()
            || matches!(
                character,
                '\u{061C}' | '\u{200E}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
            )
        {
            printable.extend(character.escape_default());
        } else {
            printable.push(character);
        }
    }
    printable
}

fn execute_daemon(command: DaemonCommand) -> Result<CommandOutput, AppError> {
    if cagents::device::is_remote()
        && matches!(
            command,
            DaemonCommand::Upgrade { .. } | DaemonCommand::RecoverUpdate { .. }
        )
    {
        return Err(AppError::new(
            "device",
            "run installation upgrades in a terminal on the selected device",
        ));
    }
    if cagents::device::is_remote() && matches!(command, DaemonCommand::Boot { .. }) {
        return Err(AppError::new(
            "device",
            "Set up starting at boot in a shell on that device, such as `ssh HOST cagents daemon boot enable`",
        ));
    }
    match command {
        DaemonCommand::Bridge { .. } => Err(AppError::new(
            "bridge",
            "stdio bridge must run before command output",
        )),
        DaemonCommand::Upgrade {
            version,
            yes,
            wait_for_idle,
            interrupt: _,
            require_release,
            require_protocol,
        } => {
            let policy = if wait_for_idle {
                cagents::update::impact::Policy::WhenIdle
            } else {
                cagents::update::impact::Policy::Interrupt
            };
            let job = match version {
                Some(version) => cagents::update::upgrade_release(
                    &version,
                    yes,
                    policy,
                    require_release.as_deref().zip(require_protocol),
                ),
                None => cagents::update::upgrade_installed(yes, policy),
            }
            .map_err(|error| AppError::new("update", error))?;
            Ok(CommandOutput {
                command: "daemon.upgrade",
                human: job.message.clone(),
                data: serde_json::to_value(job)
                    .map_err(|error| AppError::new("serialization", error))?,
            })
        }
        DaemonCommand::Boot { command } => boot::execute(command),
        DaemonCommand::Start => {
            let socket = if daemon_autostart_disabled() {
                let socket = daemon_socket_path().map_err(|e| AppError::new("socket_path", e))?;
                // Readiness still requires the matched protocol; a listener
                // alone does not prove this daemon can serve CLI requests.
                existing_daemon_client(&socket, ControlClient::connect(&socket), protocol_error)?;
                socket
            } else {
                terminal::start_daemon().map_err(|e| AppError::new("daemon_start", e))?
            };
            let mut data = json!({ "instance": instance::NAME, "running": true, "socket": socket });
            // Installers discard a successful start's output, but a daemon that
            // came up without some retained conversations must still say so.
            // Under --json, stdout already carries `upgrade_attention`, so
            // stderr stays silent on success.
            if let Some((attention, warning)) = upgrade_attention() {
                if human_output() {
                    eprintln!("cagents: {warning}");
                }
                data["upgrade_attention"] = attention;
            }
            Ok(CommandOutput {
                command: "daemon.start",
                data,
                human: format!(
                    "{} background service running ({})",
                    instance::NAME,
                    socket.display()
                ),
            })
        }
        DaemonCommand::CaptureUpdateCensus {
            output,
            candidate_cli,
        } => {
            cagents::update::recovery::capture_file_with_candidate(
                &output,
                candidate_cli.as_deref(),
            )
            .map_err(|e| AppError::new("update_census", e))?;
            Ok(CommandOutput {
                command: "daemon.capture_update_census",
                data: json!({"captured":true}),
                human: "Pre-update service census saved".into(),
            })
        }
        DaemonCommand::VerifyUpdateCensus {
            retire,
            census,
            outcome,
            allow_absent,
            require_original,
            validate_only,
            require_absent,
        } => {
            if validate_only {
                cagents::update::recovery::validate_file(&census)
                    .map_err(|e| AppError::new("update_census", e))?;
                return Ok(CommandOutput {
                    command: "daemon.verify_update_census",
                    data: json!({"validated":true,"usable":false}),
                    human: "Private census validated; background service readiness has not been verified"
                        .into(),
                });
            }
            let receipt = if retire {
                cagents::update::recovery::verify_file_retiring(
                    &census,
                    &outcome,
                    allow_absent,
                    require_original,
                    require_absent,
                )
            } else {
                cagents::update::recovery::verify_file(
                    &census,
                    &outcome,
                    false,
                    allow_absent,
                    require_original,
                    require_absent,
                )
            }
            .map_err(|e| AppError::new("update_recovery", e))?;
            Ok(CommandOutput {
                command: "daemon.verify_update_census",
                data: serde_json::to_value(&receipt)
                    .map_err(|e| AppError::new("update_recovery", e))?,
                human: match &receipt.outcome {
                    cagents::update::recovery::Outcome::NoSource => {
                        "No source background service was running; staging preserved that state"
                            .into()
                    }
                    cagents::update::recovery::Outcome::Usable {
                        terminals,
                        chats,
                        paused_terminals,
                        paused_chats,
                        ..
                    } if !paused_terminals.is_empty() || !paused_chats.is_empty() => format!(
                        "Background service ready; {terminals} terminals and {chats} chats serving; {} terminals and {} chats retained as paused panes",
                        paused_terminals.len(),
                        paused_chats.len()
                    ),
                    _ => "Background service ready; original terminal inventory verified".into(),
                },
            })
        }
        DaemonCommand::InspectUpdateRecovery {
            census,
            outcome,
            candidate_cli,
        } => {
            let receipt = cagents::update::recovery::verify_file_with_candidate(
                &census,
                &outcome,
                candidate_cli.as_deref(),
            )
            .map_err(|e| AppError::new("update_recovery", e))?;
            Ok(CommandOutput {
                command: "daemon.inspect_update_recovery",
                data: serde_json::to_value(receipt)
                    .map_err(|e| AppError::new("update_recovery", e))?,
                human: "Checkpoint permits one ordinary startup attempt".into(),
            })
        }
        DaemonCommand::InspectPendingUpdateRecovery {
            candidate_cli,
            census,
        } => {
            cagents::update::inspect_pending_recovery(&candidate_cli, census.as_deref())
                .map_err(|error| AppError::new("update_recovery", error))?;
            Ok(CommandOutput {
                command: "daemon.inspect_pending_update_recovery",
                data: json!({"pending":false}),
                human: "No pending update recovery".into(),
            })
        }
        DaemonCommand::RecoverUpdate {
            checkpoint,
            yes,
            census,
        } => {
            let report = cagents::update::recover_pending(&checkpoint, yes, census.as_deref())
                .map_err(|error| AppError::new("update_recovery", error))?;
            Ok(CommandOutput {
                command: "daemon.recover_update",
                data: json!({"verified":true,"report":report}),
                human: report,
            })
        }
        DaemonCommand::ReopenUpdateWindows { job } => {
            let notes = cagents::update::reopen_update_windows(&job)
                .map_err(|error| AppError::new("update_recovery", error))?;
            let message = "Saved windows reopened with the selected version";
            Ok(CommandOutput {
                command: "daemon.reopen_update_windows",
                data: json!({"reopened":true,"notes":notes}),
                human: notes
                    .map_or_else(|| message.into(), |notes| format!("{message}\n\n{notes}")),
            })
        }
        DaemonCommand::SettleInterruptedUpdate {
            prefix,
            yes,
            ignore_running_agents,
        } => {
            let set_aside =
                cagents::update::settle_for_installer(&prefix, yes, ignore_running_agents)
                    .map_err(|error| AppError::new("interrupted_update", error))?;
            Ok(CommandOutput {
                command: "daemon.settle_interrupted_update",
                data: json!({ "set_aside": set_aside }),
                // The installer reads this. Nothing in the way says nothing.
                human: if set_aside {
                    "set-aside".into()
                } else {
                    String::new()
                },
            })
        }
        DaemonCommand::VerifyUpdateLease => {
            let inherited = cagents::daemon::lease_handoff::has_inherited_lease()
                .map_err(|error| AppError::new("daemon_lease", error))?;
            if !inherited {
                return Err(AppError::new("daemon_lease", "no inherited update lease"));
            }
            Ok(CommandOutput {
                command: "daemon.verify_update_lease",
                data: json!({ "inherited_lease": true }),
                human: "Update lease verified".into(),
            })
        }
        DaemonCommand::Status => {
            let selected_socket =
                daemon_socket_path().map_err(|error| AppError::new("socket_path", error))?;
            let socket = &selected_socket;
            let mut daemon_version = None;
            let mut startup = None;
            let mut shutdown = None;
            let mut shutdown_waiting = None;
            // One that isn't there yet would only answer once it is.
            let returns = cagents::control::daemon_returns(socket);
            let running = match (!returns).then(|| {
                match cagents::device::take_prepared_client(socket, &effective_authority()) {
                    Some(mut client) => {
                        let status = client.daemon_status()?;
                        let waiting = if matches!(
                            status.shutdown,
                            Some(
                                terminal::ipc::ShutdownState::Draining
                                    | terminal::ipc::ShutdownState::CleanupFailed { .. }
                            )
                        ) {
                            client.daemon_shutdown_waiting().ok().flatten().flatten()
                        } else {
                            None
                        };
                        Ok((status, waiting))
                    }
                    None => ControlClient::inspect_daemon_with_waiting(socket),
                }
            }) {
                None => false,
                Some(Ok((status, waiting))) => {
                    daemon_version = Some(status.version);
                    startup = Some(status.startup);
                    shutdown = status.shutdown;
                    shutdown_waiting = waiting;
                    true
                }
                Some(Err(ControlError::Connect(error)))
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                    ) =>
                {
                    // A reservation can belong to the updater or a probe itself.
                    // Only an authenticated serving handshake establishes running.
                    false
                }
                // It left instead of answering. Of another device this may be
                // the link that ended.
                Some(Err(error))
                    if cagents::device::selected().is_none()
                        && (error.is_connection_closed()
                            || matches!(error, ControlError::NotSent(_))) =>
                {
                    false
                }
                Some(Err(error)) => return Err(AppError::new("protocol", error.told())),
            };
            let daemon_present = running
                || cagents::daemon::daemon_process_alive_at(&cagents::daemon::RuntimePaths {
                    directory: socket.parent().unwrap_or(Path::new("/")).to_owned(),
                    lock: socket.with_file_name("cagentsd.lock"),
                    socket: socket.clone(),
                })
                .map_err(|error| AppError::new("daemon_status", error))?;
            use terminal::ipc::ShutdownState;
            let shutdown_data = shutdown.map(|shutdown| match shutdown {
                ShutdownState::Running => json!({"state": "running"}),
                ShutdownState::Draining => json!({"state": "draining"}),
                ShutdownState::CleanupFailed { failed_attempts } => {
                    json!({"state": "cleanup_failed", "failed_attempts": failed_attempts})
                }
            });
            let mut data = json!({
                "instance": instance::NAME,
                "device": cagents::device::selected().map(|device| device.name.as_str()),
                "running": running,
                "daemon_present": daemon_present,
                "restarting": returns,
                "socket": socket,
                "daemon_version": daemon_version,
                "startup": startup,
                "shutdown": shutdown_data,
                "inherited_lease": cagents::daemon::lease_handoff::has_inherited_lease()
                    .map_err(|error| AppError::new("daemon_status", error))?,
                "cli_version": cagents::version()
            });
            let phase = match shutdown {
                Some(terminal::ipc::ShutdownState::Draining) => "shutting down",
                Some(terminal::ipc::ShutdownState::CleanupFailed { .. }) => "shutdown blocked",
                Some(terminal::ipc::ShutdownState::Running) | None => "running",
            };
            let mut human = if let Some(device) = cagents::device::selected().filter(|_| running) {
                format!(
                    "{} background service {} {phase} on {}; cli {}",
                    instance::NAME,
                    daemon_version.as_deref().unwrap_or("starting"),
                    device.name,
                    cagents::version()
                )
            } else if running {
                format!(
                    "{} background service {} {phase} ({}); cli {}",
                    instance::NAME,
                    daemon_version.as_deref().unwrap_or("starting"),
                    socket.display(),
                    cagents::version()
                )
            } else if returns {
                format!(
                    "{} background service ended unexpectedly and is about to start again ({}); cli {}",
                    instance::NAME,
                    socket.display(),
                    cagents::version()
                )
            } else if daemon_present {
                format!(
                    "{} background service is starting or stopping ({}); cli {}",
                    instance::NAME,
                    socket.display(),
                    cagents::version()
                )
            } else {
                format!(
                    "{} background service stopped; cli {}",
                    instance::NAME,
                    cagents::version()
                )
            };
            match &startup {
                Some(terminal::ipc::StartupState::Restoring { awaiting }) => {
                    human.push_str(&format!(
                        "\nstartup: still reopening earlier chats and terminals ({awaiting} left)"
                    ))
                }
                Some(terminal::ipc::StartupState::Retained { detail }) => {
                    human.push_str("\nstartup: some chats and terminals couldn't be reopened after the update: ");
                    human.push_str(detail);
                }
                Some(terminal::ipc::StartupState::Ready) | None => {}
            }
            if let Some(waiting) = &shutdown_waiting {
                data["shutdown_waiting"] = json!(waiting);
                human.push_str(&format!("\nwaiting: {waiting}"));
            }
            if matches!(shutdown, Some(ShutdownState::CleanupFailed { .. })) {
                let program = format::program();
                human.push_str(&format!(
                    "\nThe background service still holds the lock that keeps another background service from starting. It could not confirm that every process of its chats and terminals has closed.\n\
                     Run `{program} terminal list` to find open terminals. To close one, run `{program} terminal close <terminal-id>`.\n\
                     The background service retries automatically. To retry now, run `{program} daemon stop`.\n\
                     Find the log under `daemon-events/` in the directory shown by `cagents diagnostics` on that device.",
                ));
            }
            if running {
                add_connection_diagnostics(&mut data, &mut human);
            }
            if let Some((attention, warning)) = upgrade_attention() {
                data["upgrade_attention"] = attention;
                human.push_str("\nwarning: ");
                human.push_str(&warning);
            }
            Ok(CommandOutput {
                command: "daemon.status",
                data,
                human,
            })
        }
        DaemonCommand::StoreSchema => {
            let printed = run_store_maintenance(&["--stored-schema"])?;
            let schema = if printed.is_empty() {
                None
            } else {
                Some(printed.parse::<u32>().map_err(|_| {
                    AppError::new(
                        "store",
                        format!(
                            "the background service printed an unreadable store schema: {printed}"
                        ),
                    )
                })?)
            };
            Ok(CommandOutput {
                command: "daemon.store_schema",
                data: json!({ "schema": schema }),
                human: schema.map(|schema| schema.to_string()).unwrap_or_default(),
            })
        }
        DaemonCommand::DowngradeStore { schema } => {
            let printed = run_store_maintenance(&["--downgrade-store", &schema.to_string()])?;
            Ok(CommandOutput {
                command: "daemon.downgrade_store",
                data: json!({ "schema": schema, "converted": !printed.is_empty() }),
                human: printed,
            })
        }
        DaemonCommand::LatestUpdate => {
            let update = cagents::update::status()
                .map_err(|error| AppError::new("update", error))?
                .map(cagents::device::provision::LatestUpdate::from);
            Ok(CommandOutput {
                command: "daemon.latest_update",
                human: update
                    .as_ref()
                    .map_or_else(|| "Nothing was updated.".into(), ToString::to_string),
                data: json!({ "update": update }),
            })
        }
        DaemonCommand::ProtocolVersion => Ok(CommandOutput {
            command: "daemon.protocol_version",
            data: json!({ "protocol_version": PROTOCOL_VERSION, "shutdown_version": SHUTDOWN_VERSION }),
            human: PROTOCOL_VERSION.to_string(),
        }),
        DaemonCommand::Stop {
            require_empty,
            expected_generation,
            confirm,
            no_wait,
        } => {
            let socket =
                daemon_socket_path().map_err(|error| AppError::new("socket_path", error))?;
            stop_daemon_at(
                &socket,
                require_empty,
                expected_generation,
                confirm,
                no_wait,
                DAEMON_STOP_TIMEOUT,
            )
        }
        DaemonCommand::Restart { check, confirm } => daemon_restart::execute(check, confirm),
        DaemonCommand::Preflight => {
            let socket =
                daemon_socket_path().map_err(|error| AppError::new("socket_path", error))?;
            let mut client =
                match cagents::device::take_prepared_client(&socket, &effective_authority()) {
                    Some(client) => client,
                    None => patience::until_taken_up(DAEMON_STOP_TIMEOUT, || {
                        ControlClient::connect(&socket)
                    })
                    .map_err(protocol_error)?,
                };
            // A script's stop begins with this, so it waits as the stop does.
            let preflight =
                patience::until_taken_up(DAEMON_STOP_TIMEOUT, || client.shutdown_preflight())
                    .map_err(protocol_error)?;
            let capability = serde_json::to_string(&preflight.capability)
                .map_err(|error| AppError::new("serialization", error))?;
            Ok(CommandOutput {
                command: "daemon.preflight",
                data: json!({ "capability": preflight.capability }),
                // The human form is the exact argument for `stop --confirm`.
                human: capability,
            })
        }
        DaemonCommand::PrepareUpgrade {
            yes,
            relaunch_agents,
            no_relaunch_agents,
        } => {
            if !yes {
                return Err(AppError::new(
                    "confirmation_required",
                    "full upgrade restarts the background service: terminals are carried across where supported; everything else resumes in new processes, stopping its active turns and background subagents. Background work will not resume automatically; pass --yes to proceed",
                ));
            }
            let relaunch_agents = if relaunch_agents || no_relaunch_agents {
                relaunch_agents
            } else {
                cagents::instance::settings_path()
                    .ok_or_else(|| "no settings directory is available".to_owned())
                    .and_then(|settings| cagents::upgrade::relaunch_agents_by_default(&settings))
                    .map_err(|error| {
                        AppError::new(
                            "settings",
                            format!(
                                "{error}; pass --relaunch-agents or --no-relaunch-agents to choose explicitly"
                            ),
                        )
                    })?
            };
            let socket =
                daemon_socket_path().map_err(|error| AppError::new("socket_path", error))?;
            let mut client =
                match cagents::device::take_prepared_client(&socket, &effective_authority()) {
                    Some(client) => client,
                    None => ControlClient::connect(&socket).map_err(protocol_error)?,
                };
            let preflight = client.shutdown_preflight().map_err(protocol_error)?;
            let (terminals, chats) = client
                .prepare_upgrade(preflight.capability, relaunch_agents)
                .map_err(protocol_error)?;
            Ok(CommandOutput {
                command: "daemon.prepare_upgrade",
                data: json!({ "terminals": terminals, "chats": chats }),
                human: format!(
                    "Checkpointed {terminals} terminals and {chats} chats; background service shutdown requested for upgrade"
                ),
            })
        }
        DaemonCommand::AbandonUpgrade {
            yes,
            ignore_running_agents,
        } => {
            if !yes {
                return Err(AppError::new(
                    "confirmation_required",
                    "pass --yes to set the interrupted update aside; its chats and terminals are then not reopened for you",
                ));
            }
            let agents = if ignore_running_agents {
                cagents::upgrade::RunningAgents::Ignore
            } else {
                cagents::upgrade::RunningAgents::Refuse
            };
            let abandoned = cagents::upgrade::abandon(agents)
                .map_err(|error| AppError::new("upgrade_recovery", error))?;
            let mut human = format!(
                "Set the interrupted update aside. Its checkpoint is archived at {}. Start cagents and open a chat to continue it. Terminals that were running need to be started again",
                abandoned.archive.display()
            );
            match &abandoned.checkpoint_only {
                Some(identities) if identities.is_empty() => {}
                Some(identities) => {
                    human.push_str(&format!(
                        ".\nOnly the checkpoint records which saved history {} chat(s) continue. The next background service start saves each to the agent and pane still showing it, and logs any it cannot:",
                        identities.len()
                    ));
                    for identity in identities {
                        human.push_str(&format!(
                            "\n  {} {} {} in {}",
                            identity.id,
                            identity.provider.label(),
                            identity.conversation,
                            identity.working_directory.display()
                        ));
                    }
                }
                None => human.push_str(
                    ".\nThe checkpoint could not be read, so chats only it identified may not reconnect",
                ),
            }
            Ok(CommandOutput {
                command: "daemon.abandon_upgrade",
                data: json!({
                    "archive": abandoned.archive,
                    "resumed": false,
                    "checkpoint_only_identities": abandoned.checkpoint_only,
                }),
                human,
            })
        }
        DaemonCommand::StopForRebuild {
            including_subagents,
        } => {
            if !including_subagents {
                return Err(AppError::new(
                    "confirmation_required",
                    "Rebuilding stops all development terminal/chat jobs and their background subagents; pass --including-subagents to permit this.",
                ));
            }
            // Returns only once the original process has exited, so a caller
            // can start its replacement at once without polling the socket.
            let stopped = cagents::daemon::terminate_daemon_from_lock(DAEMON_STOP_TIMEOUT)
                .map_err(rebuild_stop_error)?;
            Ok(CommandOutput {
                command: "daemon.stop_for_rebuild",
                data: json!({ "instance": instance::NAME, "stopped": stopped }),
                human: if stopped {
                    format!("{} background service stopped", instance::NAME)
                } else {
                    format!("{} background service was not running", instance::NAME)
                },
            })
        }
    }
}

/// A stop that times out is the same condition as an accepted `daemon stop`
/// that does not finish, so it reports the same kind. Stopping prepares no
/// runtime, so an I/O failure is reported without that platform prefix.
fn rebuild_stop_error(error: cagents::daemon::PlatformError) -> AppError {
    match error {
        cagents::daemon::PlatformError::Io(io) => AppError {
            kind: if io.kind() == std::io::ErrorKind::TimedOut {
                "shutdown_timeout"
            } else {
                "daemon_process"
            },
            message: io.to_string(),
            details: Some(json!({ "instance": instance::NAME, "stopped": false })),
        },
        error => AppError::new("daemon_process", error),
    }
}

/// Runs the matched daemon's store maintenance flag. The store belongs to
/// the host build, which this command-line build does not link.
fn run_store_maintenance(arguments: &[&str]) -> Result<String, AppError> {
    let daemon = cagents::companion::Product::Daemon
        .beside_current()
        .map_err(|error| AppError::new("daemon_executable", error.to_string()))?;
    run_store_maintenance_at(&daemon, arguments)
}

fn run_store_maintenance_at(daemon: &Path, arguments: &[&str]) -> Result<String, AppError> {
    let mut command = Command::new(daemon);
    command.args(arguments).stdin(Stdio::null());
    cagents::install_guard::sanitize_child_environment(&mut command);
    // SAFETY: the hook only seals descriptors before explicit forwarding.
    unsafe { command.pre_exec(cagents::daemon::seal_inherited_descriptors) };
    cagents::instance::inherit_daemon_fence(&mut command)
        .and_then(|()| cagents::daemon::lease_handoff::inherit_daemon_lease(&mut command))
        .map_err(|error| AppError::new("daemon_startup", error))?;
    let output = command.output().map_err(|error| {
        AppError::new(
            "daemon_executable",
            format!("cannot run {}: {error}", daemon.display()),
        )
    })?;
    if !output.status.success() {
        let message = String::from_utf8_lossy(&output.stderr);
        let message = message.trim().trim_start_matches("cagentsd: ");
        return Err(AppError::new(
            "store",
            if message.is_empty() {
                format!("{} failed with {}", daemon.display(), output.status)
            } else {
                message.to_owned()
            },
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn stop_daemon_at(
    socket: &Path,
    require_empty: bool,
    expected_generation: Option<u64>,
    confirm: Option<Option<String>>,
    no_wait: bool,
    timeout: Duration,
) -> Result<CommandOutput, AppError> {
    stop_daemon_at_with_report_delay(
        socket,
        require_empty,
        expected_generation,
        confirm,
        no_wait,
        timeout,
        DAEMON_STOP_WAIT_REPORT_DELAY,
    )
}

fn stop_daemon_at_with_report_delay(
    socket: &Path,
    require_empty: bool,
    expected_generation: Option<u64>,
    confirm: Option<Option<String>>,
    no_wait: bool,
    timeout: Duration,
    report_delay: Duration,
) -> Result<CommandOutput, AppError> {
    let mut reached = match cagents::device::take_prepared_client(socket, &effective_authority()) {
        Some(client) => Ok(client),
        None => patience::until_taken_up(timeout, || ControlClient::connect(socket)),
    };
    if matches!(reached, Err(ControlError::UnsupportedVersion { .. }))
        && !cagents::device::is_remote()
    {
        // Only this version's service can say what a stop would end.
        announce_package_upgrade();
        if cagents::update::finish_package_upgrade()
            .map_err(|error| AppError::new("update", error))?
        {
            reached = patience::until_taken_up(timeout, || ControlClient::connect(socket));
        }
    }
    let mut client = match reached {
        Ok(client) => client,
        Err(ControlError::Connect(error)) if daemon_missing(&error) => {
            confirm_daemon_absent(socket)?;
            return Ok(already_stopped());
        }
        Err(error) => return Err(protocol_error(error)),
    };
    // Try to pin before requesting termination: neither a closed socket nor
    // an unlocked lease proves this exact process exited. Older daemons may
    // not expose a recognizable lease, so inability to wait must not prevent
    // the authenticated shutdown request itself.
    let target = (!no_wait).then(|| cagents::daemon::ShutdownTarget::pin(socket, client.proof()));
    let outcome = match confirm {
        // A capability is already a counted, daemon-bound, expiring
        // authority over one observed inventory, so a script that
        // obtained one has confirmed exactly what a prompt would.
        Some(Some(capability)) => {
            let capability: ShutdownCapability = serde_json::from_str(&capability)
                .map_err(|error| {
                    AppError::new(
                        "invalid_capability",
                        format!(
                            "--confirm value is not a capability from `{} daemon preflight`: {error}",
                            format::program()
                        ),
                    )
                })?;
            patience::until_taken_up(timeout, || client.confirm_shutdown(capability.clone()))
                .map_err(protocol_error)?
        }
        Some(None) => {
            if !io::stdin().is_terminal() {
                return Err(AppError::new(
                    "confirmation_required",
                    format!(
                        "interactive confirmation requires a terminal; pass a capability from `{} daemon preflight` to --confirm, or use --require-empty",
                        format::program()
                    ),
                ));
            }
            let preflight = patience::until_taken_up(timeout, || client.shutdown_preflight())
                .map_err(protocol_error)?;
            // Naming them must not stand in the way of the stop.
            let commands: Vec<String> = client
                .chat_running_commands()
                .unwrap_or_default()
                .into_iter()
                .flat_map(|chat| chat.commands)
                .collect();
            if let Some(commands) = cagents::chat::running_commands::will_stop(&commands) {
                eprintln!("{commands}.");
            }
            eprint!(
                "Stop the background service? That closes {} and stops their agents, with {} background subagents at work or about to start. Type yes to confirm: ",
                cagents::control::chats_and_terminals(preflight.capability.live_terminals),
                preflight.capability.background_subagents
            );
            io::stderr()
                .flush()
                .map_err(|error| AppError::new("confirmation_input", error))?;
            let mut answer = String::new();
            io::stdin()
                .read_line(&mut answer)
                .map_err(|error| AppError::new("confirmation_input", error))?;
            if answer.trim() != "yes" {
                return Ok(CommandOutput {
                    command: "daemon.stop",
                    data: json!({ "outcome": "cancelled", "termination_requested": false }),
                    human: "Shutdown cancelled; no termination requested".into(),
                });
            }
            patience::until_taken_up(timeout, || {
                client.confirm_shutdown(preflight.capability.clone())
            })
            .map_err(protocol_error)?
        }
        None => patience::until_taken_up(timeout, || {
            client.shutdown_with_policy(require_empty, expected_generation)
        })
        .map_err(protocol_error)?,
    };
    drop(client);
    finish_daemon_stop(socket, outcome, target, timeout, report_delay)
}

fn finish_daemon_stop(
    socket: &Path,
    outcome: ShutdownOutcome,
    target: Option<Result<cagents::daemon::ShutdownTarget, cagents::daemon::PlatformError>>,
    timeout: Duration,
    report_delay: Duration,
) -> Result<CommandOutput, AppError> {
    let mut output = shutdown_output(outcome)?;
    if let Some(target) = target {
        let target = match target {
            Ok(target) => target,
            Err(error) => {
                output.data["stopped"] = Value::Null;
                output.human = format!(
                    "Shutdown accepted; could not identify the background service process to wait for: {error}"
                );
                return Ok(output);
            }
        };
        if let Some(notice) = stop_wait_notice(human_output(), io::stderr().is_terminal(), timeout)
        {
            eprintln!("{notice}");
        }
        let deadline = Instant::now() + timeout;
        let report_slice = report_delay.max(Duration::from_millis(10));
        let mut last_waiting: Option<String> = None;
        let mut stopped = false;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let slice = remaining.min(report_slice);
            if target
                .wait(slice)
                .map_err(|error| AppError::new("daemon_process", error))?
            {
                stopped = true;
                break;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let probe_deadline = Instant::now() + remaining.min(Duration::from_secs(1));
            if let Some(waiting) = probe_shutdown_waiting(socket, probe_deadline)
                && last_waiting.as_deref() != Some(waiting.as_str())
            {
                if human_output() {
                    eprintln!("Still waiting for the background service to stop: {waiting}");
                }
                last_waiting = Some(waiting);
            }
        }
        output.data["stopped"] = json!(stopped);
        if !stopped {
            let detail = match &last_waiting {
                Some(waiting) => {
                    output.data["waiting_for"] = json!(waiting);
                    format!(" (waiting on: {waiting})")
                }
                None => String::new(),
            };
            return Err(AppError {
                kind: "shutdown_timeout",
                message: format!(
                    "Shutdown was accepted, but the background service did not exit within {} seconds{detail}; it may still be draining. Check `{} daemon status` before restarting.",
                    timeout.as_secs(),
                    format::program()
                ),
                details: Some(output.data),
            });
        }
        output.human = format!(
            "Background service stopped: live_terminals_before={}, termination_requested={}",
            output.data["live_terminals_before"], output.data["termination_requested"]
        );
    }
    Ok(output)
}

fn probe_shutdown_waiting(socket: &Path, deadline: Instant) -> Option<String> {
    let mut client = ControlClient::connect_before(socket, deadline).ok()?;
    if let Ok(Some(Some(waiting))) = client.daemon_shutdown_waiting_before(deadline) {
        return Some(waiting);
    }
    let status = client.daemon_status_before(deadline).ok()?;
    match status.shutdown {
        Some(terminal::ipc::ShutdownState::CleanupFailed { failed_attempts }) => Some(format!(
            "cleanup retry after {failed_attempts} failed attempt(s)"
        )),
        _ => None,
    }
}

fn stop_wait_notice(human: bool, stderr_is_terminal: bool, timeout: Duration) -> Option<String> {
    (human && stderr_is_terminal).then(|| {
        format!(
            "Shutdown accepted; waiting up to {} seconds for the background service to exit…",
            timeout.as_secs()
        )
    })
}

fn shutdown_output(outcome: ShutdownOutcome) -> Result<CommandOutput, AppError> {
    let data = shutdown_outcome_json(&outcome);
    let human = shutdown_outcome_message(&outcome);
    if matches!(outcome, ShutdownOutcome::Accepted { .. }) {
        Ok(CommandOutput {
            command: "daemon.stop",
            data,
            human,
        })
    } else {
        Err(AppError {
            kind: "shutdown_rejected",
            message: human,
            details: Some(data),
        })
    }
}

pub fn shutdown_outcome_json(outcome: &ShutdownOutcome) -> Value {
    match outcome {
        ShutdownOutcome::Accepted {
            live_terminals_before,
            termination_requested,
        } => json!({
            "outcome": "accepted", "live_terminals_before": live_terminals_before,
            "termination_requested": termination_requested
        }),
        ShutdownOutcome::EmptyRequired { current_count } => {
            json!({ "outcome": "empty_required", "current_count": current_count, "termination_requested": false })
        }
        ShutdownOutcome::InventoryChanged { current_count } => {
            json!({ "outcome": "inventory_changed", "current_count": current_count, "termination_requested": false })
        }
        // Exhaustive by construction: a new rejection reason must be named
        // here rather than collapse into an `unreachable!` catch-all.
        ShutdownOutcome::ConfirmationRequired { current_count } => {
            json!({ "outcome": "confirmation_required", "current_count": current_count, "termination_requested": false })
        }
        ShutdownOutcome::Expired => {
            json!({ "outcome": "expired", "termination_requested": false })
        }
        ShutdownOutcome::DaemonRestarted => {
            json!({ "outcome": "daemon_restarted", "termination_requested": false })
        }
        ShutdownOutcome::InvalidCapability => {
            json!({ "outcome": "invalid_capability", "termination_requested": false })
        }
        ShutdownOutcome::AlreadyShuttingDown => {
            json!({ "outcome": "already_shutting_down", "termination_requested": false })
        }
    }
}

pub fn shutdown_outcome_message(outcome: &ShutdownOutcome) -> String {
    match outcome {
        ShutdownOutcome::Accepted {
            live_terminals_before,
            termination_requested,
        } => format!(
            "Shutdown accepted: live_terminals_before={live_terminals_before}, termination_requested={termination_requested}; termination has not been confirmed complete"
        ),
        ShutdownOutcome::EmptyRequired { current_count } => format!(
            "Shutdown rejected: empty_required, current_count={current_count}, termination_requested=false"
        ),
        ShutdownOutcome::InventoryChanged { current_count } => format!(
            "Shutdown rejected: inventory_changed, current_count={current_count}, termination_requested=false; refresh confirmation"
        ),
        ShutdownOutcome::ConfirmationRequired { current_count } => format!(
            "Shutdown rejected: confirmation_required, current_count={current_count}, termination_requested=false; \
             chats or terminals are still open — re-run with `{program} daemon stop --confirm`, or \
             `{program} daemon stop --confirm \"$({program} daemon preflight)\"` when no terminal is attached",
            program = format::program()
        ),
        ShutdownOutcome::Expired => {
            "Shutdown confirmation expired; refresh confirmation (termination_requested=false)"
                .into()
        }
        ShutdownOutcome::DaemonRestarted => {
            "Background service restarted; refresh confirmation (termination_requested=false)"
                .into()
        }
        ShutdownOutcome::InvalidCapability => {
            "Invalid shutdown confirmation; refresh confirmation (termination_requested=false)"
                .into()
        }
        ShutdownOutcome::AlreadyShuttingDown => {
            "Shutdown already requested; termination is not yet confirmed complete".into()
        }
    }
}

fn execute_terminal(command: TerminalCommand) -> Result<CommandOutput, AppError> {
    if terminal_command_mutates(&command) {
        return execute_terminal_as(command, &ProjectChannelContext::capture());
    }
    // Keep the four global read verbs on their existing unauthenticated route.
    terminal_output(command, control_daemon_client()?)
}

fn execute_terminal_as(
    command: TerminalCommand,
    context: &ProjectChannelContext,
) -> Result<CommandOutput, AppError> {
    let client = context.connect(true)?;
    terminal_output(command, client)
}

fn terminal_output(
    command: TerminalCommand,
    mut client: ControlClient,
) -> Result<CommandOutput, AppError> {
    match command {
        TerminalCommand::List { all, exited, limit } => {
            let terminals = client.list().map_err(protocol_error)?;
            Ok(terminal_list::list(
                &terminals,
                client.proof(),
                all,
                exited,
                limit,
            ))
        }
        TerminalCommand::Show { terminal_id } => {
            let terminal_id = channels::terminal_id(&mut client, terminal_id)?;
            let terminals = client.list().map_err(protocol_error)?;
            let terminal = terminals
                .iter()
                .find(|terminal| terminal.session.id == terminal_id)
                .ok_or_else(|| {
                    AppError::new(
                        "not_found",
                        format!(
                            "Unknown terminal {terminal_id}; `{} terminal list --all` lists them",
                            format::program()
                        ),
                    )
                })?;
            Ok(terminal_list::show(terminal, client.proof()))
        }
        TerminalCommand::Spawn { cwd, argv } => {
            let cwd = absolute_working_directory(cwd)
                .map_err(|error| AppError::new("working_directory", error))?;
            let recipe = if argv.is_empty() {
                let mut recipe = LaunchRecipe::shell(cwd)
                    .map_err(|error| AppError::new("login_shell", error))?;
                if let Some(shell) = cagents::device::shell() {
                    recipe.program = shell.to_owned();
                }
                recipe
            } else {
                LaunchRecipe {
                    unset_environment: Default::default(),
                    program: argv[0].clone(),
                    arguments: argv[1..].to_vec(),
                    working_directory: cwd,
                    environment: BTreeMap::new(),
                }
            };
            let id = TerminalId::new();
            // As in a window, the output is kept so that it is still there after
            // the computer restarts, except for a sign-in, whose screen can
            // carry an authorization code. A terminal is worth starting without.
            let transcript_path = if cagents::account::login::is_sign_in(&recipe) {
                None
            } else {
                match client.prepare_terminal_transcript(id, None) {
                    Ok(path) => path,
                    Err(ControlError::Remote { .. }) => None,
                    // Its late answer would be taken for the next request's.
                    Err(error) => return Err(protocol_error(error)),
                }
            };
            let session = TerminalSession {
                owned_codex_listener: None,
                recovery_origin: None,
                predecessor: None,
                id,
                launch: recipe.clone(),
                transcript_path,
                resume_hint: None,
                continuity: TerminalContinuity::RelaunchAvailable {
                    recipe,
                    last_exit: None,
                },
            };
            let terminal = client
                .spawn_awaiting_approval(session, TerminalSpawnOptions::default())
                .map_err(protocol_error)?;
            let human = descriptor_line(&terminal);
            Ok(CommandOutput {
                command: "terminal.spawn",
                data: json!({ "terminal": terminal }),
                human,
            })
        }
        TerminalCommand::Write {
            terminal_id,
            text,
            file,
            enter,
        } => {
            let bytes = terminal_input(text, file, enter)?;
            let terminal_id = channels::terminal_id(&mut client, terminal_id)?;
            let mut typed = TypedOnce::new(terminal_id, bytes);
            patience::repeating(&mut client, |client| {
                client.type_awaiting_approval(&mut typed)
            })
            .map_err(|error| protocol_error(typed.given_up(error)))?;
            Ok(CommandOutput {
                command: "terminal.write",
                data: json!({ "terminal_id": terminal_id, "written": true }),
                human: format!("wrote to {terminal_id}"),
            })
        }
        TerminalCommand::Close { terminal_id } => {
            let terminal_id = channels::terminal_id(&mut client, terminal_id)?;
            client.close_terminal(terminal_id).map_err(protocol_error)?;
            Ok(CommandOutput {
                command: "terminal.close",
                data: json!({ "terminal_id": terminal_id, "closed": true }),
                human: format!("closed {terminal_id}"),
            })
        }
        TerminalCommand::Snapshot { terminal_id } => {
            let terminal_id = channels::terminal_id(&mut client, terminal_id)?;
            let until = Some(Instant::now() + takeover_time());
            let snapshot =
                patience::patiently(&mut client, until, |client| client.snapshot(terminal_id))
                    .map_err(protocol_error)?;
            let human = snapshot.text.clone();
            Ok(CommandOutput {
                command: "terminal.snapshot",
                data: json!({ "snapshot": snapshot }),
                human,
            })
        }
        TerminalCommand::Wait {
            terminal_id,
            text,
            timeout,
        } => {
            let deadline = Instant::now() + Duration::from_secs_f64(timeout);
            let terminal_id = channels::terminal_id(&mut client, terminal_id)?;
            let snapshot = patience::patiently(&mut client, Some(deadline), |client| {
                let remaining = deadline.saturating_duration_since(Instant::now());
                client.wait_for_text(terminal_id, &text, remaining)
            })
            .map_err(|error| {
                protocol_error(if is_timeout_error(&error) && Instant::now() >= deadline {
                    ControlError::WaitTimeout {
                        terminal_id,
                        text: text.clone(),
                    }
                } else {
                    error
                })
            })?;
            Ok(CommandOutput {
                command: "terminal.wait",
                data: json!({ "matched": true, "text": text, "snapshot": snapshot }),
                human: format!("text found in {terminal_id}"),
            })
        }
    }
}

fn protocol_error(mut error: ControlError) -> AppError {
    let mut not_sent = false;
    while let ControlError::NotSent(inner) = error {
        not_sent = true;
        error = *inner;
    }
    let mut app_error = if let ControlError::Remote {
        code,
        message,
        retryable,
    } = &error
        && let Some(refusal) =
            cagents::agent_execution::concurrency::LimitReached::recognize(message, *retryable)
    {
        limit_reached(*code, message.clone(), &refusal)
    } else if matches!(error, ControlError::UnsupportedVersion { .. }) {
        daemon_connection_error(error)
    } else if matches!(error, ControlError::Unacknowledged(_)) {
        AppError::new(
            "connection",
            format!("{error}, so this may have been done. Check before you run it again"),
        )
    } else if error.is_connection_closed() {
        AppError::new(
            "connection",
            if not_sent {
                "The background service went away before it got this, so nothing was done. Try again in a moment"
            } else {
                "The background service went away before it answered. If this was to change something, check whether it did before you run it again"
            },
        )
    } else {
        let kind = if is_timeout_error(&error) {
            "timeout"
        } else {
            match &error {
                ControlError::DeviceAccess(_) | ControlError::DeviceIdentity(_) => {
                    "permission_denied"
                }
                ControlError::Connect(_)
                | ControlError::Configure(_)
                | ControlError::Frame(_)
                | ControlError::ConnectionRejected { .. } => "connection",
                _ => "protocol",
            }
        };
        let details = match &error {
            ControlError::Remote {
                code, retryable, ..
            }
            | ControlError::ConnectionRejected {
                code, retryable, ..
            } => Some(json!({ "code": code, "retryable": retryable })),
            ControlError::WaitTimeout { terminal_id, text } => {
                Some(json!({ "terminal_id": terminal_id, "text": text }))
            }
            _ => None,
        };
        AppError {
            kind,
            message: match error {
                ControlError::Remote { code, message, .. } => {
                    remote_display(code, &format::daemon_diagnostic(&message))
                }
                error => error.told(),
            },
            details,
        }
    };
    if not_sent {
        match &mut app_error.details {
            Some(Value::Object(map)) => {
                map.insert("sent".into(), Value::Bool(false));
            }
            _ => app_error.details = Some(json!({ "sent": false })),
        }
    }
    app_error
}

/// A submission the daemon refused because the runs holding agent slots
/// reach the limit: `limit_reached`, with the counts and holders as details,
/// and retryable, since nothing was accepted.
fn limit_reached(
    code: ProtocolErrorCode,
    message: String,
    refusal: &cagents::agent_execution::concurrency::LimitReached,
) -> AppError {
    AppError {
        kind: "limit_reached",
        message,
        details: Some(json!({
            "code": code,
            "retryable": true,
            "running": refusal.running,
            "limit": refusal.limit,
            "yours": refusal.yours,
            "interrupted": refusal.interrupted,
            "holders": refusal.holders,
        })),
    }
}

/// Asks the local daemon (without autostarting it) whether this CLI process
/// runs directly inside an interactive shell the person opened (#7871). Any
/// missing/malformed authority, absent daemon lease, or connection/handshake
/// failure fails closed (`false`) without touching an unserved socket.
///
/// Asked once per process: a command makes several requests, which must all
/// carry the same identity.
fn caller_is_person_in_shell() -> bool {
    static PERSON: OnceLock<bool> = OnceLock::new();
    *PERSON.get_or_init(local_daemon_confirms_person)
}

fn local_daemon_confirms_person() -> bool {
    local_daemon_for_hosted_caller().is_some_and(|client| {
        client.supports(cagents::terminal_ipc::capabilities::Capability::PersonStanding)
    })
}

/// Asks the local daemon, as [`caller_is_person_in_shell`] does, whether the
/// agent this process belongs to has Full approvals on this computer. Only the
/// daemon knows: it resolves the session's authority and reads its approvals.
/// Any failure is a no. Asked once per process, as that is.
fn caller_has_full_approvals() -> bool {
    static FULL: OnceLock<bool> = OnceLock::new();
    *FULL.get_or_init(|| {
        local_daemon_for_hosted_caller()
            .is_some_and(|client| has_full_approvals(client, Authority::from_environment()))
    })
}

/// Whether this process, which carries a session's authority, may do here
/// what the person may: they typed the command in a shell they opened, or its
/// agent has Full approvals. Such an agent runs as the person's user with
/// nothing asking it, so refusing it protects nothing.
fn caller_acts_for_person() -> bool {
    caller_is_person_in_shell() || caller_has_full_approvals()
}

/// What only a terminal outside cagents can do adds this to its refusal.
const OUTSIDE_ONLY: &str = "A terminal inside cagents doesn't count: a person must run this command from a system terminal outside cagents.";

/// The refusal of a command that neither the person nor an agent with Full
/// approvals is known to have run. `what` is what it does, as a verb.
fn needs_full_approvals(what: &str) -> String {
    format!(
        "Only the person, or an agent with Full approvals on this computer, can {what}. Ask the person to run this command in a system terminal outside cagents, or to give this agent Full approvals, such as YOLO in its chat's permissions menu."
    )
}

fn has_full_approvals(mut client: ControlClient, authority: Authority) -> bool {
    client.authenticate(authority).is_ok() && confirm_shared_reach(&mut client).is_ok()
}

/// A connection to the local daemon that is already running, for a process
/// that carries a session's authority.
fn local_daemon_for_hosted_caller() -> Option<ControlClient> {
    let valid_authority = std::env::var_os(cagents::agent_execution::AUTHORITY_ENV)
        .and_then(|value| value.into_string().ok())
        .is_some_and(|value| !value.is_empty());
    if !valid_authority {
        return None;
    }
    let paths = cagents::daemon::RuntimePaths::discover().ok()?;
    if !cagents::daemon::HostLease::is_held(&paths).unwrap_or(false) {
        return None;
    }
    // One that is there but hangs answers nobody, and holds up no command for
    // longer than one that is replaced.
    let deadline = Instant::now() + takeover_time();
    ControlClient::connect_through_takeover(&paths.socket, Some(deadline)).ok()
}

/// Asks the daemon whether the caller `client` connected as may change more
/// than its own sessions, as the person and an agent with Full approvals may.
/// It is a quick read that only they get; anyone else is refused in the
/// daemon's own words.
fn confirm_shared_reach(client: &mut ControlClient) -> Result<(), ControlError> {
    let deadline = Instant::now() + Duration::from_secs(10);
    match client.request_with_deadline(ClientRequest::ChatCapacityInspect, deadline)? {
        ServerResponse::ChatCapacity { .. } => Ok(()),
        response => Err(unexpected_response("chat capacity", &response)),
    }
}

/// The authority to present to the active daemon: when a command runs from the
/// person's local cagents shell against a remote `--device`, omit the local
/// shell's session token so the remote daemon treats it as the person. An
/// agent's command, or one the local daemon can't confirm, keeps the token and
/// needs a link that allows agents.
fn effective_authority() -> Authority {
    if cagents::device::is_remote() && caller_is_person_in_shell() {
        Authority::default()
    } else {
        Authority::from_environment()
    }
}

/// Agents, Automations, Commands, Work and Candidates share endpoint selection, while
/// retaining their business-envelope and connection-authentication contracts.
#[derive(Clone)]
struct ServiceRequestContext {
    authority: Authority,
    person_in_shell: Option<bool>,
}

impl ServiceRequestContext {
    fn capture() -> Self {
        Self {
            authority: effective_authority(),
            person_in_shell: cagents::device::is_remote().then(caller_is_person_in_shell),
        }
    }

    fn scoped(&self) -> bool {
        self.authority.token().is_some()
    }

    /// True when the caller carries a hosted session token and is NOT confirmed
    /// by the local daemon as the person typing in their own interactive shell.
    /// Probes standing lazily only when a command actually hits a user-only
    /// CLI gate so ordinary requests never open an extra connection.
    fn hosted_agent(&self) -> bool {
        self.scoped()
            && !self
                .person_in_shell
                .unwrap_or_else(caller_is_person_in_shell)
    }

    fn connect(&self) -> Result<ControlClient, AppError> {
        if !self.scoped() {
            return control_daemon_client();
        }
        let socket = daemon_socket_path().map_err(|error| AppError::new("socket_path", error))?;
        if let Some(client) = cagents::device::take_prepared_client(&socket, &self.authority) {
            return Ok(client);
        }
        ControlClient::connect_through_takeover(&socket, None).map_err(daemon_connection_error)
    }
}

/// Caller scope for legacy terminal and shared-model CLI mutations.
struct ProjectChannelContext {
    authority: Authority,
    no_start: bool,
}

impl ProjectChannelContext {
    fn capture() -> Self {
        Self {
            authority: effective_authority(),
            no_start: daemon_autostart_disabled(),
        }
    }

    fn connect(&self, mutation: bool) -> Result<ControlClient, AppError> {
        let scoped_mutation = self.authority.token().is_some() && mutation;
        if cagents::device::is_remote() && (scoped_mutation || self.no_start) {
            let socket =
                daemon_socket_path().map_err(|error| AppError::new("socket_path", error))?;
            if let Some(client) = cagents::device::take_prepared_client(&socket, &self.authority) {
                return Ok(client);
            }
        }
        self.connect_with(
            mutation,
            || daemon_socket_path().map_err(|error| AppError::new("socket_path", error)),
            || connect_ready_daemon_client(&self.authority),
            |socket| ControlClient::connect_through_takeover(socket, None),
        )
    }

    /// `ready` connects to the daemon on the connection that proved it
    /// ready; `connect` reaches the `existing` one.
    fn connect_with(
        &self,
        mutation: bool,
        existing: impl FnOnce() -> Result<PathBuf, AppError>,
        ready: impl FnOnce() -> Result<ControlClient, AppError>,
        connect: impl FnOnce(&Path) -> Result<ControlClient, ControlError>,
    ) -> Result<ControlClient, AppError> {
        let scoped_mutation = self.authority.token().is_some() && mutation;
        let connection_error = daemon_connection_error;
        let mut client = if scoped_mutation {
            connect(&existing()?).map_err(connection_error)?
        } else if self.no_start {
            let socket = existing()?;
            existing_daemon_client(&socket, connect(&socket), connection_error)?
        } else {
            ready()?
        };
        // Lists are deliberately global reads, including for an invalid or
        // empty inherited capability. Only legacy mutations bind the stream.
        if scoped_mutation {
            client
                .authenticate(self.authority.clone())
                .map_err(protocol_error)?;
        }
        Ok(client)
    }
}

fn legacy_model_command_mutates(command: &TopCommand) -> bool {
    match command {
        TopCommand::Terminal { command } => terminal_command_mutates(command),
        TopCommand::Project { command } => project_command_mutates(command),
        TopCommand::Channel { command } => channel_command_mutates(command),
        TopCommand::Pane { command } => pane_command_mutates(command),
        _ => false,
    }
}

/// Commands the daemon scopes to the calling session, which keep its
/// authority: the legacy mutations, and every browser pane request, since
/// even a list is of the caller's panes.
fn scoped_model_command(command: &TopCommand) -> bool {
    legacy_model_command_mutates(command) || matches!(command, TopCommand::Browser { .. })
}

fn routes_to_staged_owner_as(
    command: &TopCommand,
    context: Option<&ProjectChannelContext>,
) -> bool {
    routes_to_staged_owner(command)
        && !(scoped_model_command(command)
            && context.is_some_and(|context| context.authority.token().is_some()))
}

fn terminal_command_mutates(command: &TerminalCommand) -> bool {
    match command {
        TerminalCommand::Spawn { .. }
        | TerminalCommand::Write { .. }
        | TerminalCommand::Close { .. } => true,
        TerminalCommand::List { .. }
        | TerminalCommand::Show { .. }
        | TerminalCommand::Snapshot { .. }
        | TerminalCommand::Wait { .. } => false,
    }
}

/// What `terminal write` types: its text, then Enter where asked for, which a
/// line break ending text read from a file does not come before.
fn terminal_input(
    text: Option<String>,
    file: Option<PathBuf>,
    enter: bool,
) -> Result<Vec<u8>, AppError> {
    let mut text = if text.is_none() && file.is_none() {
        String::new()
    } else {
        agents::read_text(
            text,
            file,
            "text",
            "Give the text, --file FILE, or - to read standard input",
            cagents::terminal::ipc::MAX_INPUT_BYTES - 1,
        )?
    };
    if enter {
        if text.ends_with('\n') {
            text.pop();
            if text.ends_with('\r') {
                text.pop();
            }
        }
        text.push('\r');
    }
    Ok(text.into_bytes())
}

fn project_command_mutates(command: &ProjectCommand) -> bool {
    match command {
        ProjectCommand::Open { .. }
        | ProjectCommand::Close { .. }
        | ProjectCommand::Order { .. } => true,
        ProjectCommand::List => false,
    }
}

/// Whether a channel is given other than by its whole ID, and so is looked up
/// in the shared model.
fn channel_command_names_one(command: &ChannelCommand) -> bool {
    let named = |handle: &Option<Handle<ChannelId>>| matches!(handle, Some(Handle::Named(_)));
    match command {
        ChannelCommand::Move { to, .. } => named(to),
        ChannelCommand::Close { channel_id, .. } => matches!(channel_id, Handle::Named(_)),
        ChannelCommand::Rename { channel, .. } => named(channel),
        ChannelCommand::Order {
            channel,
            before,
            after,
            ..
        } => [channel, before, after].into_iter().any(named),
        ChannelCommand::Spawn { .. } | ChannelCommand::List { .. } => false,
    }
}

fn channel_command_mutates(command: &ChannelCommand) -> bool {
    match command {
        ChannelCommand::Spawn { .. }
        | ChannelCommand::Move { .. }
        | ChannelCommand::Rename { .. }
        | ChannelCommand::Order { .. }
        | ChannelCommand::Close { .. } => true,
        ChannelCommand::List { .. } => false,
    }
}

fn pane_command_mutates(command: &PaneCommand) -> bool {
    !matches!(command, PaneCommand::List { .. })
}

/// Runs a shared-project verb against the daemon's registry.
///
/// A project is a registry row rather than a window instruction, exactly as a
/// channel is: the sidebar shows what the registry holds, whether or not a
/// window was running when it was put there. No request of its own was needed
/// for any of this - the shared model travels as `ReadWorkspaceModel` and
/// `EditWorkspaceModel`, which carry whichever [`ModelEdit`] the verb means, so
/// the wire protocol and the daemon's handler are untouched.
fn execute_project(command: ProjectCommand) -> Result<CommandOutput, AppError> {
    let context = ProjectChannelContext::capture();
    execute_project_as(command, &context)
}

fn execute_project_as(
    command: ProjectCommand,
    context: &ProjectChannelContext,
) -> Result<CommandOutput, AppError> {
    execute_project_with(command, |mutation| context.connect(mutation))
}

fn execute_project_with(
    command: ProjectCommand,
    connect: impl FnOnce(bool) -> Result<ControlClient, AppError>,
) -> Result<CommandOutput, AppError> {
    let mutation = project_command_mutates(&command);
    // Reject invalid filesystem paths before starting a daemon. The shared
    // registry then takes precedence over fresh Git discovery for open folders.
    // A close may name a project whose checkout is gone, which only the
    // registry can recognize, so it is only checked for shape here.
    let selected = match &command {
        ProjectCommand::Open { path } => Some(project_directory(path.clone())?),
        ProjectCommand::Close { path, .. } => Some(registered_project_path(path.clone())?),
        ProjectCommand::Order { path, .. } => Some(registered_project_path(Some(path.clone()))?),
        ProjectCommand::List => None,
    };
    let mut client = connect(mutation)?;
    let model = selected
        .map(|_| client.read_workspace_model())
        .transpose()
        .map_err(protocol_error)?;
    let command = command.resolved_with_model(model.as_ref())?;
    project_output(&mut client, command)
}

/// A project verb whose repository is already the shared key.
enum ResolvedProject {
    Open {
        repository: PathBuf,
        name: String,
        kind: cagents::model::ProjectKind,
    },
    List,
    Close {
        repository: PathBuf,
        confirmed: bool,
    },
    Order {
        repository: PathBuf,
        place: cagents::workspace_model::arrange::Place<PathBuf>,
    },
}

trait ResolveProject {
    #[cfg(test)]
    fn resolved(self) -> Result<ResolvedProject, AppError>;
    fn resolved_with_model(
        self,
        model: Option<&WorkspaceModel>,
    ) -> Result<ResolvedProject, AppError>;
}

impl ResolveProject for ProjectCommand {
    #[cfg(test)]
    fn resolved(self) -> Result<ResolvedProject, AppError> {
        self.resolved_with_model(None)
    }

    fn resolved_with_model(
        self,
        model: Option<&WorkspaceModel>,
    ) -> Result<ResolvedProject, AppError> {
        Ok(match self {
            Self::Open { path } => {
                let from = project_directory(path)?;
                let (location, name) = resolve_named_directory(&from, model)?;
                if location.kind == cagents::model::ProjectKind::Git
                    && !cagents::device::is_remote()
                {
                    cagents::project_location::remember_opened_checkout(&from, &location.key);
                }
                ResolvedProject::Open {
                    repository: location.key,
                    name,
                    kind: location.kind,
                }
            }
            Self::List => ResolvedProject::List,
            Self::Close { path, yes } => ResolvedProject::Close {
                repository: resolve_registered_repository(path, model)?,
                confirmed: yes,
            },
            Self::Order {
                path,
                before,
                after,
                first,
                ..
            } => ResolvedProject::Order {
                repository: resolve_registered_repository(Some(path), model)?,
                place: channels::place(before, after, first)
                    .map(|anchor| resolve_registered_repository(Some(anchor), model))
                    .transpose()?,
            },
        })
    }
}

fn project_output(
    client: &mut ControlClient,
    command: ResolvedProject,
) -> Result<CommandOutput, AppError> {
    match command {
        ResolvedProject::Open {
            repository,
            name,
            kind,
        } => {
            let model = client
                .edit_workspace_model(ModelEdit::ReopenProject {
                    kind,
                    repository: repository.clone(),
                    name,
                })
                .map_err(protocol_error)?;
            let project = model.project(&repository).cloned().ok_or_else(|| {
                AppError::new(
                    "protocol",
                    "the background service accepted the project but did not report it",
                )
            })?;
            let human = project_line(&project);
            Ok(CommandOutput {
                command: "project.open",
                data: json!({ "project": project, "sequence": model.sequence }),
                human,
            })
        }
        ResolvedProject::List => {
            let model = client.read_workspace_model().map_err(protocol_error)?;
            // The order every window's sidebar lists them in.
            let projects = model.projects_in_order();
            let human = format::table(
                ["PROJECT", "NAME"],
                projects
                    .iter()
                    .map(|project| {
                        [
                            format::project_location(&project.repository),
                            project.name.clone(),
                        ]
                    })
                    .collect(),
                "No projects",
            );
            Ok(CommandOutput {
                command: "project.list",
                data: json!({ "projects": projects, "sequence": model.sequence }),
                human,
            })
        }
        ResolvedProject::Close {
            repository,
            confirmed,
        } => close_project(client, repository, confirmed),
        ResolvedProject::Order { repository, place } => channels::arrange(
            client,
            cagents::workspace_model::arrange::Arrangement::ProjectOrder { repository, place },
            false,
        ),
    }
}

/// Closes a project and reports every row that went with it.
///
/// The read comes first because the answer to the close cannot name what the
/// close destroyed: the registry removes the project's channels through its
/// foreign key's cascade, and every window folds the same edit and retires
/// those channels - tombstoning the cards inside them. That is real work
/// disappearing from windows the caller cannot see, so a project that still
/// holds channels is refused until `--yes` confirms it, and the refusal names
/// the channels rather than counting them. An empty project is not destructive
/// at all and needs no flag: a confirmation demanded where nothing can be lost
/// is a confirmation the user learns to pass without reading.
///
/// The close carries the channels that read found, and the registry refuses it
/// in the deleting transaction if they are no longer exactly those: another
/// window may create a channel between the read and the close. Then the
/// project is read again. Without `--yes`, a channel that appeared is refused
/// and named as if it had been there all along; with it, the close is retried,
/// so the report still names exactly what went.
///
/// The project's chats and terminals stop first, as [`closing`] stops a
/// channel's: the daemon would leave them running where nothing shows them.
fn close_project(
    client: &mut ControlClient,
    repository: PathBuf,
    confirmed: bool,
) -> Result<CommandOutput, AppError> {
    let mut closing = closing::Closing::new(effective_authority(), confirmed);
    remove_project(client, &mut closing, repository, confirmed).map_err(|error| closing.told(error))
}

fn remove_project(
    client: &mut ControlClient,
    closing: &mut closing::Closing,
    repository: PathBuf,
    confirmed: bool,
) -> Result<CommandOutput, AppError> {
    use cagents::workspace_model::views::Scope;

    let mut attempt = 0;
    let (project, channels, left) = loop {
        let model = client.read_workspace_model().map_err(protocol_error)?;
        let project = model.project(&repository).cloned();
        let mut channels = model
            .project_channels(&repository)
            .cloned()
            .collect::<Vec<_>>();
        channels.sort_by(|left, right| right.ordinal.cmp(&left.ordinal));
        // An automation's internal channel goes with the project, but it
        // holds none of the person's work, so it asks no confirmation.
        let shown = channels
            .iter()
            .filter(|channel| !channel.internal)
            .collect::<Vec<_>>();
        let closes = |scope: &Scope| match scope {
            Scope::Channel(id) => channels.iter().any(|channel| channel.id == *id),
            Scope::Worktree {
                repository: owner, ..
            } => *owner == repository,
        };
        // Sessions can only be in a view of the project.
        let found = if channels.is_empty() && !model.views.iter().any(|view| closes(&view.scope)) {
            closing::Found::default()
        } else {
            closing.find(client, &model, closes)?
        };
        found.may_stop("project")?;
        let running = found.running();
        if !confirmed && !(shown.is_empty() && running.is_empty()) {
            let mut effects = Vec::new();
            let mut listed = Vec::new();
            let mut details = json!({ "channels": shown });
            if !shown.is_empty() {
                effects.push(format!(
                    "deletes {} channel(s) in every window",
                    shown.len()
                ));
                listed.extend(shown.iter().map(|channel| channel_line(channel)));
            }
            if !running.is_empty() {
                effects.push(format!(
                    "stops {} session(s) that may still be running in it",
                    running.len()
                ));
                listed.push(closing::lines(&running));
                details["sessions"] = json!(running);
            }
            return Err(AppError {
                kind: "confirmation",
                message: format!(
                    "closing `{}` {}; pass --yes to confirm:\n{}",
                    format::project_folder(&repository).display(),
                    effects.join(" and "),
                    listed.join("\n"),
                ),
                details: Some(details),
            });
        }
        if !found.stop.is_empty() {
            closing.stop(client, found, "project")?;
            continue;
        }
        match client.edit_workspace_model(ModelEdit::CloseConfirmedProject {
            repository: repository.clone(),
            channels: channels.iter().map(|channel| channel.id).collect(),
        }) {
            Ok(_) => break (project, channels, found.left),
            Err(ControlError::Remote {
                code: ProtocolErrorCode::ViewConflict,
                ..
            }) if attempt < 2 => attempt += 1,
            Err(error) => return Err(protocol_error(error)),
        }
    };
    // Exactly what was removed: the project's own line, then one line per channel
    // that went with it. A project the registry did not hold removed nothing
    // and prints nothing.
    let human = project
        .iter()
        .map(project_line)
        .chain(
            channels
                .iter()
                .filter(|channel| !channel.internal)
                .map(channel_line),
        )
        .collect::<Vec<_>>()
        .join("\n");
    let mut output = CommandOutput {
        command: "project.close",
        data: json!({
            "repository": repository,
            "closed": project.is_some(),
            "project": project,
            "channels": channels,
        }),
        human,
    };
    closing.report(&left, &mut output);
    Ok(output)
}

/// One project per line: its checkout, which `project close` takes, and name.
fn project_line(project: &ModelProject) -> String {
    format!(
        "{}\t{}",
        format::project_folder(&project.repository).display(),
        project.name
    )
}

/// Runs a shared-channel verb against the daemon's registry.
///
/// Every verb here is a registry edit or read, never a window instruction: the
/// point of the shared model is that a channel exists whether or not a window
/// is running to show it.
fn execute_channel(command: ChannelCommand) -> Result<CommandOutput, AppError> {
    let context = ProjectChannelContext::capture();
    execute_channel_as(command, &context)
}

fn execute_channel_as(
    command: ChannelCommand,
    context: &ProjectChannelContext,
) -> Result<CommandOutput, AppError> {
    execute_channel_with(command, |mutation, existing_only| {
        if existing_only {
            connect_existing_daemon_client(&effective_authority())
        } else {
            context.connect(mutation)
        }
    })
}

fn execute_channel_with(
    command: ChannelCommand,
    connect: impl FnOnce(bool, bool) -> Result<ControlClient, AppError>,
) -> Result<CommandOutput, AppError> {
    let mutation = channel_command_mutates(&command);
    // An invalid local directory can still be a stored project key. Only
    // consult a running registry for it.
    let path_error = channel_list_path_error(&command)?;
    let selected = match &command {
        ChannelCommand::Spawn {
            repository,
            checkout,
            ..
        } => Some(project_directory(
            repository.clone().or_else(|| checkout.clone()),
        )?),
        ChannelCommand::List {
            repository: Some(path),
            ..
        } => Some(path.clone()),
        _ => None,
    };
    let mut client = connect(mutation, path_error.is_some()).map_err(|error| {
        if error.kind == "daemon_not_running" {
            path_error.unwrap_or(error)
        } else {
            error
        }
    })?;
    let model = (selected.is_some() || channel_command_names_one(&command))
        .then(|| client.read_workspace_model())
        .transpose()
        .map_err(protocol_error)?;
    let command = command.resolved_with_model(model.as_ref())?;
    channel_output(&mut client, command)
}

/// A channel verb whose repository is already the shared key.
///
/// The output path consumes resolved keys; it never rediscovers a project or
/// changes an open folder's identity.
enum ResolvedChannel {
    Move {
        target: Option<String>,
        to: cagents::workspace_model::PaneDestination,
    },
    Spawn {
        repository: PathBuf,
        name: String,
        title: String,
        kind: cagents::model::ProjectKind,
        checkout: Option<PathBuf>,
    },
    List {
        repository: Option<PathBuf>,
        limit: Option<usize>,
    },
    Close {
        channel_id: ChannelId,
        confirmed: bool,
    },
    Rename {
        channel: Option<ChannelId>,
        name: String,
    },
    RemoveAgentName {
        channel: ChannelId,
    },
    Order {
        channel: Option<ChannelId>,
        place: cagents::workspace_model::arrange::Place<ChannelId>,
    },
}

trait ResolveChannel {
    #[cfg(test)]
    fn resolved(self) -> Result<ResolvedChannel, AppError>;
    fn resolved_with_model(
        self,
        model: Option<&WorkspaceModel>,
    ) -> Result<ResolvedChannel, AppError>;
}

impl ResolveChannel for ChannelCommand {
    #[cfg(test)]
    fn resolved(self) -> Result<ResolvedChannel, AppError> {
        self.resolved_with_model(None)
    }

    fn resolved_with_model(
        self,
        model: Option<&WorkspaceModel>,
    ) -> Result<ResolvedChannel, AppError> {
        let id = |handle| channels::channel_in(model, handle);
        Ok(match self {
            Self::Move {
                target,
                to,
                new,
                project,
            } => ResolvedChannel::Move {
                target,
                to: match (to, new) {
                    (Some(channel), _) => {
                        cagents::workspace_model::PaneDestination::Channel(id(channel)?)
                    }
                    (None, Some(title)) => match project {
                        // The daemon finds the open project holding this
                        // folder; here it only becomes the absolute path the
                        // caller meant, which the daemon cannot know.
                        Some(project) => {
                            cagents::workspace_model::PaneDestination::NewChannelInProject {
                                id: ChannelId::new(),
                                title,
                                repository: project_directory(Some(project))?,
                            }
                        }
                        None => cagents::workspace_model::PaneDestination::NewChannel {
                            id: ChannelId::new(),
                            title,
                        },
                    },
                    (None, None) => {
                        return Err(AppError::new(
                            "invalid_target",
                            "Choose where the pane goes: `--to CHANNEL` or `--new TITLE`",
                        ));
                    }
                },
            },
            Self::Spawn {
                repository,
                title,
                checkout,
            } => {
                // The daemon checks that the checkout is a worktree of the
                // project; here it only becomes the absolute directory the
                // caller meant, which the daemon cannot know.
                let checkout = checkout
                    .map(|checkout| project_directory(Some(checkout)))
                    .transpose()?;
                let (location, name) =
                    resolve_named_project(repository.or_else(|| checkout.clone()), model)?;
                ResolvedChannel::Spawn {
                    repository: location.key,
                    name,
                    kind: location.kind,
                    title,
                    checkout,
                }
            }
            // Only an explicit filter is resolved: no `--repository` means every
            // repository, so defaulting to the one containing the current
            // directory would silently hide channels the user asked to see.
            Self::List { repository, limit } => ResolvedChannel::List {
                repository: repository
                    .map(|path| resolve_registered_repository(Some(path), model))
                    .transpose()?,
                limit,
            },
            Self::Close { channel_id, yes } => ResolvedChannel::Close {
                channel_id: id(channel_id)?,
                confirmed: yes,
            },
            Self::Rename {
                channel: Some(channel),
                agent_name: true,
                ..
            } => ResolvedChannel::RemoveAgentName {
                channel: id(channel)?,
            },
            Self::Rename { name, channel, .. } => ResolvedChannel::Rename {
                channel: channel.map(id).transpose()?,
                name: name.unwrap_or_default(),
            },
            Self::Order {
                channel,
                before,
                after,
                first,
                ..
            } => ResolvedChannel::Order {
                channel: channel.map(id).transpose()?,
                place: channels::place(before, after, first).map(id).transpose()?,
            },
        })
    }
}

fn channel_output(
    client: &mut ControlClient,
    command: ResolvedChannel,
) -> Result<CommandOutput, AppError> {
    match command {
        ResolvedChannel::Move { target, to } => channels::move_pane(client, target.as_deref(), to),
        ResolvedChannel::Rename { channel, name } => {
            channels::rename_channel(client, channel, &name)
        }
        ResolvedChannel::Order { channel, place } => channels::arrange(
            client,
            cagents::workspace_model::arrange::Arrangement::ChannelOrder { channel, place },
            channel.is_none(),
        ),
        ResolvedChannel::RemoveAgentName { channel } => channels::remove_agent_name(
            client,
            cagents::terminal_ipc::named::RemoveAgentName::Channel(channel),
        ),
        ResolvedChannel::Spawn {
            repository,
            name,
            title,
            kind,
            checkout,
        } => {
            // The project comes first: a channel in a repository no project owns
            // is reachable from no window's sidebar. `OpenProject` is an upsert,
            // so this is a no-op when a window already has the project open.
            client
                .edit_workspace_model(ModelEdit::OpenProject {
                    kind,
                    repository: repository.clone(),
                    name,
                })
                .map_err(protocol_error)?;
            // The id is minted here, exactly as `terminal spawn` mints its
            // `TerminalId`, so the caller names what it created without having
            // to correlate a server-assigned identity back to its request.
            let id = ChannelId::new();
            let model = client
                .edit_workspace_model(ModelEdit::CreateChannel {
                    id,
                    repository,
                    title,
                    title_source: Default::default(),
                    checkout,
                })
                .map_err(protocol_error)?;
            let channel = model.channel(id).cloned().ok_or_else(|| {
                AppError::new(
                    "protocol",
                    "the background service accepted the channel but did not report it",
                )
            })?;
            let human = channel_line(&channel);
            Ok(CommandOutput {
                command: "channel.spawn",
                data: json!({ "channel": channel, "sequence": model.sequence }),
                human,
            })
        }
        ResolvedChannel::List {
            repository: filter,
            limit,
        } => {
            let model = client.read_workspace_model().map_err(protocol_error)?;
            // Newest first, which is the order the sidebar renders: a listing
            // that disagreed with the window about which channel is on top would
            // be a second answer to a question with one.
            let mut channels = model
                .channels
                .iter()
                .filter(|channel| {
                    filter.as_ref().is_none_or(|repository| {
                        channel.repository.as_os_str() == repository.as_os_str()
                    })
                })
                .collect::<Vec<_>>();
            channels.sort_by(|left, right| right.ordinal.cmp(&left.ordinal));
            // The table is what a window's sidebar shows, so an automation's
            // internal channel stays out of it; the JSON keeps it, marked.
            let shown = channels
                .iter()
                .copied()
                .filter(|channel| !channel.internal)
                .collect::<Vec<_>>();
            let (shown, omitted) = budget::page(shown, limit);
            let mut human = channel_list_human(&shown, budget::line_width());
            let mut again = format!("{} channel list", format::program());
            if let Some(repository) = &filter {
                again.push_str(" --repository ");
                again.push_str(&format::shell_word(
                    &cagents::workspace_model::primary_checkout(repository)
                        .display()
                        .to_string(),
                ));
            }
            if let Some(ending) = budget::ending(omitted, ["channel", "channels"], &again) {
                human.push('\n');
                human.push_str(&ending);
            }
            // Scripts get every channel unless they ask for fewer.
            let mut data = json!({ "channels": channels, "sequence": model.sequence });
            if limit.is_some() {
                let (channels, omitted) = budget::page(channels, limit);
                data = json!({
                    "channels": channels,
                    "sequence": model.sequence,
                    "omitted": omitted,
                });
            }
            Ok(CommandOutput {
                command: "channel.list",
                data,
                human,
            })
        }
        ResolvedChannel::Close {
            channel_id,
            confirmed,
        } => closing::close_channel(client, effective_authority(), channel_id, confirmed),
    }
}

/// `channels` in a table whose lines fit in `width` columns, their titles
/// cut to fit, then their paths.
fn channel_list_human(channels: &[&ModelChannel], width: usize) -> String {
    // Most channels work in the main checkout, so the column appears only when
    // one does not.
    budget::fitted_table(
        ["CHANNEL", "REPOSITORY", "TITLE", "CHECKOUT"],
        channels
            .iter()
            .map(|channel| {
                [
                    channel.id.to_string(),
                    format::project_location(&channel.repository),
                    channel.title.clone(),
                    channel
                        .checkout
                        .as_ref()
                        .map(|checkout| format::location(checkout, None))
                        .unwrap_or_default(),
                ]
            })
            .collect(),
        budget::Fit {
            flex: 2,
            paths: &[1, 3],
        },
        width,
        "No channels",
    )
}

/// One channel per line: id, its project's checkout, title.
///
/// Tab separated and in that order, following `descriptor_line`, so the same
/// `cut -f1` that names a terminal names a channel.
fn channel_line(channel: &ModelChannel) -> String {
    format!(
        "{}\t{}\t{}",
        channel.id,
        format::project_folder(&channel.repository).display(),
        channel.title,
    )
}

/// Resolves the directory a project or channel verb refers to into the shared
/// key.
///
/// Git projects use their common metadata directory; folder projects use their
/// canonical directory. An already-open folder keeps its identity until closed.
fn project_directory(path: Option<PathBuf>) -> Result<PathBuf, AppError> {
    let from =
        absolute_working_directory(path).map_err(|error| AppError::new("repository", error))?;
    if cagents::device::is_remote() {
        return match cagents::device_service::request_with(
            cagents::device_service::Operation::Discover { path: from },
            effective_authority(),
        ) {
            Ok(cagents::device_service::Reply::Project { path, .. }) => Ok(path),
            Ok(_) => Err(AppError::new(
                "repository",
                "unexpected remote project response",
            )),
            Err(error) => Err(AppError::new("repository", error)),
        };
    }
    let canonical = from
        .canonicalize()
        .map_err(|error| AppError::new("repository", format!("{}: {error}", from.display())))?;
    if !canonical.is_dir() {
        return Err(AppError::new(
            "repository",
            format!("`{}` is not a directory", canonical.display()),
        ));
    }
    Ok(canonical)
}

/// The absolute path a verb names for a project the registry may hold, before
/// anything about it is known: it may name a checkout that no longer exists.
fn registered_project_path(path: Option<PathBuf>) -> Result<PathBuf, AppError> {
    absolute_working_directory(path).map_err(|error| AppError::new("repository", error))
}

/// A local filesystem error limits listing to a running registry, where an
/// exact key can still identify a project after its checkout changes on disk.
fn channel_list_path_error(command: &ChannelCommand) -> Result<Option<AppError>, AppError> {
    let ChannelCommand::List {
        repository: Some(path),
        ..
    } = command
    else {
        return Ok(None);
    };
    let path = registered_project_path(Some(path.clone()))?;
    if cagents::device::is_remote() {
        return Ok(None);
    }
    Ok(match std::fs::metadata(&path) {
        Ok(metadata) if metadata.is_dir() => None,
        Ok(_) => Some(AppError::new(
            "repository",
            format!("`{}` is not a directory", path.display()),
        )),
        Err(error) => Some(AppError::new("repository", error)),
    })
}

/// Resolves a path naming a project the registry may already hold.
///
/// The key `project list` prints names its project as stored, even if that
/// spelling now resolves elsewhere. A missing checkout can also be named by
/// its directory when its main key or Git's worktree registration identifies it.
fn resolve_registered_repository(
    path: Option<PathBuf>,
    model: Option<&WorkspaceModel>,
) -> Result<PathBuf, AppError> {
    let given = registered_project_path(path.clone())?;
    if let Some(model) = model {
        if model
            .projects
            .iter()
            .any(|project| project.repository.as_os_str() == given.as_os_str())
            || model
                .closed_projects
                .iter()
                .any(|closed| closed.as_os_str() == given.as_os_str())
        {
            // A repeated close must still name the same key if a symlink now
            // points from the already-closed key at another open project.
            return Ok(given);
        }
        let registered = if cagents::device::is_remote() {
            // The selected device owns discovery for paths that exist.
            model.project(&given)
        } else {
            match given.canonicalize() {
                // Do not fold a `..` after a symlink in an existing path.
                Ok(existing) => model.project(&existing),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    let named = cagents::project_location::canonicalize_with_missing_tail(&given)
                        .map_err(|error| AppError::new("repository", error))?;
                    match model
                        .project(&named)
                        .or_else(|| model.project(&named.join(".git")))
                    {
                        Some(project) => Some(project),
                        None => removed_linked_worktree_project(model, &named)?,
                    }
                }
                Err(_) => None,
            }
        };
        if let Some(project) = registered {
            return Ok(project.repository.clone());
        }
        // Discovery also selects a stored key when the caller names the
        // checkout and Git reports its (canonical) common directory.
        let resolved = resolve_repository(path, Some(model))?;
        return Ok(model
            .project(&resolved)
            .map_or(resolved, |project| project.repository.clone()));
    }
    resolve_repository(path, None)
}

fn removed_linked_worktree_project<'a>(
    model: &'a WorkspaceModel,
    checkout: &Path,
) -> Result<Option<&'a ModelProject>, AppError> {
    let mut matches = model.projects.iter().filter(|project| {
        project.kind == cagents::model::ProjectKind::Git
            && cagents::workspace_model::registered_linked_worktree(&project.repository, checkout)
                .is_some()
    });
    let project = matches.next();
    if matches.next().is_some() {
        return Err(AppError::new(
            "repository",
            format!(
                "`{}` is registered in multiple projects; use the key from `project list`",
                checkout.display()
            ),
        ));
    }
    Ok(project)
}

fn resolve_repository(
    repository: Option<PathBuf>,
    model: Option<&WorkspaceModel>,
) -> Result<PathBuf, AppError> {
    resolve_project_location(repository, model).map(|location| location.key)
}

fn resolve_project_location(
    repository: Option<PathBuf>,
    model: Option<&WorkspaceModel>,
) -> Result<cagents::project_location::ProjectLocation, AppError> {
    resolve_project_at(&project_directory(repository)?, model)
}

fn resolve_named_project(
    path: Option<PathBuf>,
    model: Option<&WorkspaceModel>,
) -> Result<(cagents::project_location::ProjectLocation, String), AppError> {
    resolve_named_directory(&project_directory(path)?, model)
}

/// [`resolve_named_project`] from what [`project_directory`] answered.
fn resolve_named_directory(
    from: &Path,
    model: Option<&WorkspaceModel>,
) -> Result<(cagents::project_location::ProjectLocation, String), AppError> {
    use cagents::{
        device_service::{Operation, Reply},
        model::ProjectKind,
    };
    let location = resolve_project_at(from, model)?;
    let key = &location.key;
    let primary = if location.kind == ProjectKind::Folder {
        Some(key.clone())
    } else if cagents::device::is_remote() {
        match cagents::device_service::request_with(
            Operation::ProjectNavigation {
                repository: from.to_path_buf(),
                kind: location.kind,
            },
            effective_authority(),
        ) {
            Ok(Reply::ProjectNavigation(navigation)) if navigation.repository == *key => navigation
                .separate_primary_checkout()
                .map(Path::to_path_buf),
            _ => None,
        }
    } else {
        cagents::project_location::primary_git_checkout(
            from,
            key,
            &cagents::process::CancellationToken::new(),
        )
        .filter(|root| !cagents::workspace_model::main_checkout_location(key, root))
    };
    let name = if let Some(project) = model.and_then(|model| model.project(key))
        && primary.is_none()
    {
        project.name.clone()
    } else {
        repository_display_name(key, primary.as_deref())
    };
    Ok((location, name))
}

fn resolve_project_at(
    from: &Path,
    model: Option<&WorkspaceModel>,
) -> Result<cagents::project_location::ProjectLocation, AppError> {
    if cagents::device::is_remote() {
        let open = |path: &Path| {
            model
                .and_then(|model| model.project(path))
                .map(|project| project.kind)
        };
        if let Some(kind) = open(from) {
            return Ok(open_device_project(from, kind, &open));
        }
        return match cagents::device_service::request_with(
            cagents::device_service::Operation::Discover {
                path: from.to_path_buf(),
            },
            effective_authority(),
        ) {
            Ok(cagents::device_service::Reply::Project { key, kind, .. }) => {
                let standing = cagents::project_location::main_checkout_of(&key)
                    .filter(|_| open(&key).is_none())
                    .and_then(|folder| Some(open_device_project(folder, open(folder)?, &open)))
                    .filter(|location| location.kind == cagents::model::ProjectKind::Git);
                Ok(standing.unwrap_or(cagents::project_location::ProjectLocation { key, kind }))
            }
            Ok(_) => Err(AppError::new(
                "repository",
                "unexpected remote project response",
            )),
            Err(error) => Err(AppError::new("repository", error)),
        };
    }
    cagents::project_location::resolve(from, model)
        .map_err(|error| AppError::new("repository", error))
}

/// [`cagents::project_location::ProjectLocation::recorded`] for a folder only
/// the device can read.
fn open_device_project(
    folder: &Path,
    kind: cagents::model::ProjectKind,
    open: cagents::project_location::OpenProjects,
) -> cagents::project_location::ProjectLocation {
    use cagents::{
        device_service::{Operation, Reply},
        model::ProjectKind,
    };
    let has_become_git = kind == ProjectKind::Folder
        && open(&folder.join(".git")).is_none()
        && matches!(
            cagents::device_service::request(Operation::ProjectNavigation {
                repository: folder.to_path_buf(),
                kind,
            }),
            Ok(Reply::ProjectNavigation(navigation)) if navigation.is_of_checkout(folder)
        );
    cagents::project_location::ProjectLocation {
        key: folder.to_path_buf(),
        kind: if has_become_git {
            ProjectKind::Git
        } else {
            kind
        },
    }
}

fn descriptor_line(terminal: &TerminalDescriptor) -> String {
    format!(
        "{}\t{}\t{}\t{}",
        terminal.session.id,
        if terminal.attached {
            "attached"
        } else {
            "detached"
        },
        terminal.session.launch.program,
        terminal.session.launch.working_directory.display(),
    )
}

fn absolute_working_directory(cwd: Option<PathBuf>) -> io::Result<PathBuf> {
    if cagents::device::is_remote() {
        return match cwd {
            Some(path) if path.is_absolute() => Ok(path),
            Some(_) => Err(io::Error::other(
                "remote working directory must be absolute",
            )),
            None => {
                if cagents::device::home().is_none() {
                    cagents::device::prepare_with(effective_authority())?;
                }
                cagents::device::home()
                    .cloned()
                    .ok_or_else(|| io::Error::other("remote HOME is unavailable"))
            }
        };
    }
    let current = std::env::current_dir()?;
    Ok(match cwd {
        Some(path) if path.is_absolute() => path,
        Some(path) => current.join(path),
        None => current,
    })
}

/// Leaves out the environment of every launch recipe in `value`, for output
/// that leaves this process.
///
/// The daemon's replies carry each recipe whole, because it relaunches and
/// identifies processes from them. A launch environment can hold provider
/// credentials, and callers copy `--json` output into transcripts, logs and
/// pull requests, so no command prints its values. A recipe is an object with
/// the fields [`LaunchRecipe`] serializes; its `unset_environment` names stay.
fn withhold_launch_environments(value: &mut Value) {
    match value {
        Value::Object(object) => {
            if LAUNCH_RECIPE_FIELDS
                .iter()
                .all(|field| object.contains_key(*field))
            {
                object.remove("environment");
            }
            object.values_mut().for_each(withhold_launch_environments);
        }
        Value::Array(values) => values.iter_mut().for_each(withhold_launch_environments),
        _ => {}
    }
}

/// The fields that make a serialized object a [`LaunchRecipe`].
const LAUNCH_RECIPE_FIELDS: [&str; 4] =
    ["program", "arguments", "working_directory", "environment"];

fn emit_success(json_output: bool, mut output: CommandOutput) {
    if json_output {
        withhold_launch_environments(&mut output.data);
        print_line(
            &json!({ "ok": true, "command": output.command, "data": output.data }).to_string(),
        );
    } else if !output.human.is_empty() {
        print_line(&output.human);
    }
}

/// Prints a command's result. A reader that has closed the pipe, such as
/// `head`, has what it wanted; output lost any other way fails the command.
fn print_line(text: &str) {
    let mut stdout = io::stdout().lock();
    if let Err(error) = writeln!(stdout, "{text}").and_then(|()| stdout.flush())
        && error.kind() != io::ErrorKind::BrokenPipe
    {
        eprintln!("cagents: The result couldn't be written: {error}");
        std::process::exit(1);
    }
}

fn emit_error(json_output: bool, error: &AppError) {
    if json_output {
        let mut details = error.details.clone();
        if let Some(details) = &mut details {
            withhold_launch_environments(details);
        }
        eprintln!(
            "{}",
            json!({
                "ok": false,
                "error": {
                    "kind": error.kind,
                    "message": error.message,
                    "details": details,
                }
            })
        );
    } else {
        eprintln!("cagents: {}", error.message);
    }
}

#[cfg(all(test, unix))]
mod authority_environment_tests;

#[cfg(test)]
mod tests;
