use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    io::{self, IsTerminal, Read, Write},
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
    thread,
    time::{Duration, Instant},
};

use cagents::control::{
    ControlClient, ControlError, StartPolicy, connect_control_socket, daemon_autostart_disabled,
    grammar::{standard_input, *},
    io_timeout, is_timeout_error, remote_display, spawn_ui_process, unexpected_response,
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
mod commands;
mod compact;
mod completions;
#[cfg(test)]
mod daemon_stop_tests;
mod devices;
mod fields;
mod format;
mod gh;
mod linear;
mod messages;
mod mobile_notify;
mod permission_review;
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
mod work;
use cagents::{
    agent_execution::Authority,
    instance,
    model::{
        ChannelId, HostSessionProof, LaunchRecipe, TerminalContinuity, TerminalId, TerminalSession,
    },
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
/// How long `cagents ui` waits for a window that has closed, and so refuses
/// activations, to finish exiting and release its lease. An exiting UI waits
/// for its language servers (bounded at 5s) and its window's removal (2s),
/// then flushes its session.
const UI_PREDECESSOR_EXIT_TIMEOUT: Duration = Duration::from_secs(10);
const UI_PREDECESSOR_EXIT_POLL: Duration = Duration::from_millis(200);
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

fn read_json_definition<T: serde::de::DeserializeOwned>(
    path: &Path,
    kind: &'static str,
    entity: &str,
) -> Result<T, AppError> {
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
    serde_json::from_slice(&bytes).map_err(|error| AppError::new(kind, error))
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
                "The daemon is not running; omit --no-start to start it",
            ))
        }
        Err(ControlError::Connect(error)) => Err(AppError::new("daemon_connection", error)),
        connection => connection.map_err(handshake_error),
    }
}

/// Connect to the daemon, starting it when allowed and needed.
fn control_daemon_client() -> Result<ControlClient, AppError> {
    if daemon_autostart_disabled() {
        return connect_existing_daemon_client();
    }
    connect_ready_daemon_client()
}

/// A daemon that answered but would not connect. One speaking another
/// protocol is told apart, since a command it lacks fails the same way and
/// the fix is to make the pair match, not to retry.
fn daemon_connection_error(error: ControlError) -> AppError {
    let ControlError::UnsupportedVersion { actual } = error else {
        return AppError::new("daemon_connection", error);
    };
    let message = if actual < PROTOCOL_VERSION {
        format!(
            "The running cagents daemon is older than this cagents command (protocol {actual}; it needs {PROTOCOL_VERSION}). Restart cagents so the daemon updates, then run the command again"
        )
    } else {
        format!(
            "The running cagents daemon is newer than this cagents command (protocol {actual}; it speaks {PROTOCOL_VERSION}). Run the cagents that came with the daemon, or update this one"
        )
    };
    AppError {
        kind: "daemon_incompatible",
        message,
        details: Some(json!({ "protocol": actual, "expected": PROTOCOL_VERSION })),
    }
}

fn connect_existing_daemon_client() -> Result<ControlClient, AppError> {
    let socket = daemon_socket_path().map_err(|error| AppError::new("socket_path", error))?;
    existing_daemon_client(
        &socket,
        ControlClient::connect(&socket),
        daemon_connection_error,
    )
}

/// [`terminal::connect_ready_daemon`], failing as a CLI command reports a
/// daemon that would not start or could not be reached.
fn connect_ready_daemon_client() -> Result<ControlClient, AppError> {
    terminal::connect_ready_daemon()
        .map(|ready| ready.client)
        .map_err(|error| match error {
            terminal::HostedTerminalStartError::Connect(error) => {
                AppError::new("daemon_connection", error)
            }
            error => AppError::new("daemon_start", error),
        })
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
            "The daemon still owns its inventory lease but is not accepting connections; retry after startup or shutdown completes",
        )),
        Err(error) => Err(AppError::new("daemon_connection", error)),
    }
}

fn already_stopped() -> CommandOutput {
    CommandOutput {
        command: "daemon.stop",
        data: json!({"state": "already_stopped"}),
        human: "Daemon already stopped".into(),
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
            "socket": null,
            "daemon_version": null,
            "shutdown": null,
            "cli_version": cagents::version()
        }),
        human: format!(
            "{} daemon on {} {state}; cli {}",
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
            let _ = writeln!(io::stderr().lock(), "{message}");
        };
        cagents::install_guard::staged_owner_bin(
            executable,
            recover,
            #[cfg(target_os = "macos")]
            Some(cagents::install_guard::ReadyLaunch::Terminal(&mut progress)),
        )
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
    // `--fields` implies `--json`, so its usage errors are JSON too.
    let wants_json = arguments.iter().any(|argument| {
        let argument = argument.as_os_str();
        argument == OsStr::new("--json")
            || argument == OsStr::new("--fields")
            || argument.as_encoded_bytes().starts_with(b"--fields=")
    });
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
                ExitCode::FAILURE
            }
        };
    }

    // These operations govern the whole daemon, not a hosted session's own
    // actors. Refuse before staged-owner routing, SSH preparation, autostart or
    // local installer effects. Presence is enough: malformed/non-Unicode
    // authority must never silently become a User connection.
    let hosted = std::env::var_os(cagents::agent_execution::AUTHORITY_ENV).is_some();
    let local = cli
        .global
        .device
        .as_deref()
        .is_none_or(|name| name == "local")
        && !cagents::device::is_remote();
    if hosted
        && let TopCommand::Account { command } = &cli.command
        && let Some(error) = accounts::hosted_refusal(command)
    {
        emit_error(cli.global.json, &error);
        return ExitCode::FAILURE;
    }
    let user_only_message: Option<std::borrow::Cow<'static, str>> = match &cli.command {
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
                | DaemonCommand::Preflight
                | DaemonCommand::CaptureUpdateCensus { .. }
                | DaemonCommand::VerifyUpdateCensus { .. }
                | DaemonCommand::InspectUpdateRecovery { .. }
                | DaemonCommand::InspectPendingUpdateRecovery { .. }
                | DaemonCommand::RecoverUpdate { .. }
                | DaemonCommand::ReopenUpdateWindows { .. }
                | DaemonCommand::PrepareUpgrade { .. }
                | DaemonCommand::Upgrade { .. }
                | DaemonCommand::AbandonUpgrade { .. }
                | DaemonCommand::StopForRebuild { .. }
                | DaemonCommand::DowngradeStore { .. },
        } => Some(cagents::daemon::hosting::LIFECYCLE_REFUSAL.into()),
        TopCommand::CoordinateInstall { .. }
        | TopCommand::SelectInstall { .. }
        | TopCommand::SettleEditorInstall { .. }
        | TopCommand::RestartWindows { .. } => {
            Some("Installation and window restart commands require your own terminal".into())
        }
        TopCommand::Provider {
            command: ProviderCommand::Storage { clean: true, .. },
        } => Some("Provider storage cleanup requires your own terminal".into()),
        TopCommand::Artifact {
            command: ArtifactCommand::Remove { .. },
        } => Some("Removing saved pages requires your own terminal".into()),
        TopCommand::Mobile { .. } => {
            Some("Mobile notification settings require your own terminal".into())
        }
        TopCommand::Device {
            command: cagents::control::grammar::devices::DeviceCommand::RetireWindow { .. },
        } => Some("Device-window retirement requires your own terminal".into()),
        // An agent must never link a device or grant itself access to one.
        TopCommand::Device { command } if command.changes_access() => {
            Some("Device links, grants and updates require your own terminal".into())
        }
        _ => None,
    };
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
    if (hosted || legacy_caller)
        && let Some(message) = user_only_message
    {
        emit_error(
            cli.global.json,
            &AppError::new(
                "permission_denied",
                format!(
                    "{message}. Cagents terminals are hosted sessions. A person must run this command from a system terminal outside cagents."
                ),
            ),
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
                    | DaemonCommand::RecoverUpdate { .. }
                    | DaemonCommand::ReopenUpdateWindows { .. }
                    | DaemonCommand::InspectPendingUpdateRecovery { .. }
                    | DaemonCommand::InspectUpdateRecovery { .. }
                    | DaemonCommand::CaptureUpdateCensus { .. }
                    | DaemonCommand::VerifyUpdateCensus { .. }
                    | DaemonCommand::AbandonUpgrade { .. }
                    | DaemonCommand::StopForRebuild { .. }
                    | DaemonCommand::StoreSchema
                    | DaemonCommand::DowngradeStore { .. },
            } | TopCommand::Mobile { .. }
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
                ExitCode::FAILURE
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
                ExitCode::FAILURE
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
        let hosted = [
            cagents::agent_execution::AUTHORITY_ENV,
            "CAGENTS_AGENT_TOKEN",
            "CAGENTS_SESSION_TOKEN",
        ]
        .iter()
        .any(|name| std::env::var_os(name).is_some());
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
                ExitCode::FAILURE
            }
        };
    }

    if let TopCommand::Account {
        command: AccountCommand::LoginHistory { account },
    } = &cli.command
    {
        let result = if local {
            accounts::login_history(account.as_ref())
        } else {
            Err(AppError::new(
                "login_history_local_only",
                "Sign-in history is local to this installation. Run this command on that device.",
            ))
        };
        return match result {
            Ok(output) => {
                emit_success(cli.global.json, output);
                ExitCode::SUCCESS
            }
            Err(error) => {
                emit_error(cli.global.json, &error);
                ExitCode::FAILURE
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

    // Local evidence must remain readable when a staged owner, backend, or
    // daemon cannot start. Do not select/prepare a device or follow a route.
    if matches!(cli.command, TopCommand::Diagnostics) {
        if cli.global.device.is_some() {
            emit_error(
                cli.global.json,
                &AppError::new(
                    "diagnostics_local_only",
                    "Diagnostics inspect this device; omit --device",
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
                ExitCode::FAILURE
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
                ExitCode::FAILURE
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
                ExitCode::FAILURE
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
                ExitCode::FAILURE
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
                start_work,
                pair,
                multiplex,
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
            crate::mobile_bridge::serve_bridge(crate::mobile_bridge::Scope { start_work })
        } else if multiplex {
            // Before anything that can wait on the daemon, so the computer
            // that started this knows SSH got this far.
            cagents::device::report_bridge_started();
            cagents::device::serve_multiplexed()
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
        && let Err(error) = cagents::device::prepare()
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
                                "{name} runs a cagents CLI too old to check daemon status over SSH. Run `cagents device update {name}` to update the device."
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
    match execute_with_model_context(cli.command, project_channel_context, service_context) {
        Ok(output) => {
            let code = output.exit_code();
            emit_success(cli.global.json, output);
            code
        }
        Err(error) => {
            emit_error(cli.global.json, &error);
            ExitCode::from(if error.kind == "timeout" { 3 } else { 1 })
        }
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
        | TopCommand::PermissionReviewer { .. }
        | TopCommand::Work { .. }
        | TopCommand::Candidates { .. }
        | TopCommand::Account { .. }
        | TopCommand::Provider { .. }
        | TopCommand::Chat { .. }
        | TopCommand::Whoami(_)
        | TopCommand::Sessions(_)
        | TopCommand::Transcript(_)
        | TopCommand::Resume(_)
        | TopCommand::Send(_)
        | TopCommand::Compact(_)
        | TopCommand::Ask(_)
        | TopCommand::Reply(_)
        | TopCommand::Inbox(_) => true,
        TopCommand::Agent { command } => !matches!(
            command,
            AgentCommand::Console { .. } | AgentCommand::Limits { .. }
        ),
        // These paths do not call ensure_daemon_ready. Internal helpers and new
        // commands remain non-recovering until their actual contract requires it.
        _ => false,
    }
}

fn routes_to_staged_owner(command: &TopCommand) -> bool {
    #[cfg(target_os = "linux")]
    if matches!(command, TopCommand::FinishUpdateHandoff) {
        return false;
    }
    // `daemon upgrade` enters the served candidate's updater. An older owner's
    // preflight cannot qualify the panes this candidate knows how to carry.
    !matches!(
        command,
        TopCommand::Completions { .. }
            | TopCommand::Diagnostics
            | TopCommand::Gh { .. }
            | TopCommand::Device { .. }
            // A paired console already has its exact daemon endpoint and
            // opaque execution authority. It starts during daemon restore,
            // while the updater still holds the installation launch fence.
            | TopCommand::Agent {
                command: AgentCommand::Console { .. }
            }
            // The limits are a file in this installation's configuration,
            // written without the daemon; an older owner's CLI has no verb
            // for them.
            | TopCommand::Agent {
                command: AgentCommand::Limits { .. }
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
                    | DaemonCommand::CaptureUpdateCensus { .. }
                    | DaemonCommand::VerifyUpdateCensus { .. }
                    | DaemonCommand::InspectUpdateRecovery { .. }
                    | DaemonCommand::InspectPendingUpdateRecovery { .. }
                    | DaemonCommand::RecoverUpdate { .. }
                | DaemonCommand::ReopenUpdateWindows { .. }
                    | DaemonCommand::StopForRebuild { .. }
                    | DaemonCommand::Upgrade { .. }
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
        TopCommand::PermissionReviewer { command } => permission_review::execute(command),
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
        TopCommand::Whoami(arguments) => sessions::whoami(arguments),
        TopCommand::Account { command } => accounts::execute(command),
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
                    "Installed version selected; running windows and daemon preserved"
                } else if stage_only {
                    "Update staged; running windows and daemon preserved"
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
                human: "Daemon replacement deferred".into(),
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
        TopCommand::Mobile { command } => mobile_notify::execute(command, !human_output()),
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
        TopCommand::UpdateWorker { job_id } => {
            cagents::update::run_worker(&job_id).map_err(|error| AppError::new("update", error))?;
            Ok(CommandOutput {
                command: "update.worker",
                data: json!({ "job_id": job_id, "complete": true }),
                human: "Application update complete".into(),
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
    let remote_new_window = new_window && cagents::device::is_remote();
    let new_window = new_window && !remote_new_window;
    // A window switched to a device reopens there, unless this computer was
    // asked for by name, as a switch back to it does. Any window already open
    // comes forward first, as it always has.
    let follow_placement =
        !new_window && !cagents::device::is_remote() && !cagents::device::local_chosen();
    if follow_placement
        && slot.is_none()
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
    if !new_window && activate().map_err(|error| AppError::new("launch", error))? {
        return Ok(already_running_ui_output());
    }
    // A screen already says why this device window did not open, and offers
    // to try again; another attempt beside it would only stack a second one.
    // A caller that explains its own failure, such as the device menu, still
    // tries: should the window open, that screen's Try again just raises it.
    if device.is_some()
        && !caller_reports_startup_failure
        && slot.is_some_and(instance::device_reconnect_showing)
    {
        return Ok(already_running_ui_output());
    }
    let executable = cagents::companion::Product::Ui
        .beside_current()
        .map_err(|error| AppError::new("launch", error))?;
    let predecessor_deadline = Instant::now() + UI_PREDECESSOR_EXIT_TIMEOUT;
    loop {
        let mut command = Command::new(&executable);
        if let Some(device) = &device {
            command.args(["--device", device, "--device-window-scoped"]);
        }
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
        let now = Instant::now();
        if now >= predecessor_deadline {
            return Err(AppError::new("launch", error));
        }
        thread::sleep(UI_PREDECESSOR_EXIT_POLL.min(predecessor_deadline - now));
    }
    Ok(CommandOutput {
        command: "ui",
        data: json!({ "launched": true, "executable": executable }),
        human: "cagents-ui started".to_owned(),
    })
}

/// The saved device that window `slot` of this computer last switched to.
/// A device no longer saved here leaves the window on this computer.
fn placed_device(slot: &str) -> Option<String> {
    let device = cagents::device::placement::device(slot)
        .inspect_err(|error| tracing::warn!(%error, "could not read which device a window shows"))
        .ok()??;
    let saved = cagents::device::list()
        .inspect_err(|error| tracing::warn!(%error, "could not read the saved devices"))
        .ok()?;
    if saved.iter().any(|saved| saved.name == device) {
        Some(device)
    } else {
        tracing::warn!(
            device,
            slot,
            "the device a window showed is no longer saved"
        );
        None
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

fn handshake_reports_already_running(error: &io::Error) -> bool {
    error.to_string() == instance::ApplicationLeaseError::AlreadyRunning.to_string()
}

/// Retained native conversations that the last daemon upgrade could not
/// reattach and that have not since been reattached or closed, as structured
/// data and a human warning. `None` when nothing needs attention.
fn upgrade_attention() -> Option<(Value, String)> {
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
                    "cannot read retained-conversation upgrade evidence: {}",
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
            "retained native conversation{s} could not be reattached after the daemon update. Nothing was restarted or resent for them and their providers were left as they were; open each in cagents to see why, then recover or close it.",
        ),
        (
            UnattachedDisposition::Stopped,
            "native conversation{s} could not be restarted after the daemon update. Each restart was stopped and nothing was resent; open each in cagents to reopen it.",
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
                        .unwrap_or("(unconfirmed conversation)")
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
                terminal::ensure_daemon_ready().map_err(|e| AppError::new("daemon_start", e))?
            };
            let mut data = json!({ "instance": instance::NAME, "running": true, "socket": socket });
            // Installers discard a successful start's output, but a daemon that
            // came up without some retained conversations must still say so.
            if let Some((attention, warning)) = upgrade_attention() {
                eprintln!("cagents: {warning}");
                data["upgrade_attention"] = attention;
            }
            Ok(CommandOutput {
                command: "daemon.start",
                data,
                human: format!("{} daemon running ({})", instance::NAME, socket.display()),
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
                    human: "Private census validated; daemon readiness has not been verified"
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
                        "No source daemon was running; staging preserved that state".into()
                    }
                    cagents::update::recovery::Outcome::Usable {
                        terminals,
                        chats,
                        paused_terminals,
                        paused_chats,
                        ..
                    } if !paused_terminals.is_empty() || !paused_chats.is_empty() => format!(
                        "Daemon ready; {terminals} terminals and {chats} native chats serving; {} terminals and {} native chats retained as paused panes",
                        paused_terminals.len(),
                        paused_chats.len()
                    ),
                    _ => "Daemon ready; original terminal inventory verified".into(),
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
            let running = match ControlClient::inspect_daemon(socket) {
                Ok(status) => {
                    daemon_version = Some(status.version);
                    startup = Some(status.startup);
                    shutdown = status.shutdown;
                    true
                }
                Err(ControlError::Connect(error))
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                    ) =>
                {
                    // A reservation can belong to the updater or a probe itself.
                    // Only an authenticated serving handshake establishes running.
                    false
                }
                Err(error) => return Err(AppError::new("protocol", error)),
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
                    "{} daemon {} {phase} on {}; cli {}",
                    instance::NAME,
                    daemon_version.as_deref().unwrap_or("starting"),
                    device.name,
                    cagents::version()
                )
            } else if running {
                format!(
                    "{} daemon {} {phase} ({}); cli {}",
                    instance::NAME,
                    daemon_version.as_deref().unwrap_or("starting"),
                    socket.display(),
                    cagents::version()
                )
            } else if daemon_present {
                format!(
                    "{} daemon is starting or stopping ({}); cli {}",
                    instance::NAME,
                    socket.display(),
                    cagents::version()
                )
            } else {
                format!(
                    "{} daemon stopped; cli {}",
                    instance::NAME,
                    cagents::version()
                )
            };
            match &startup {
                Some(terminal::ipc::StartupState::Restoring { awaiting }) => {
                    human.push_str(&format!(
                        "\nstartup: restoring; {awaiting} original owners await their outcome"
                    ))
                }
                Some(terminal::ipc::StartupState::Retained { detail }) => {
                    human.push_str("\nstartup: recovery holds original ownership: ");
                    human.push_str(detail);
                }
                Some(terminal::ipc::StartupState::Ready) | None => {}
            }
            if matches!(shutdown, Some(ShutdownState::CleanupFailed { .. })) {
                human.push_str(
                    "\nThe daemon still holds the lock that keeps another daemon from starting. It could not confirm that all session processes have closed.\n\
                     On the device that is shutting down, run `cagents terminal list` to find open terminals. To close one, run `cagents terminal close <terminal-id>`.\n\
                     The daemon retries automatically. To retry now, run `cagents daemon stop`.\n\
                     Find the log under `daemon-events/` in the directory shown by `cagents diagnostics` on that device.",
                );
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
                        format!("the daemon printed an unreadable store schema: {printed}"),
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
        DaemonCommand::Preflight => {
            let socket =
                daemon_socket_path().map_err(|error| AppError::new("socket_path", error))?;
            let mut client = ControlClient::connect(&socket).map_err(protocol_error)?;
            let preflight = client.shutdown_preflight().map_err(protocol_error)?;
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
                    "full upgrade restarts the daemon: terminals are carried across where supported; other sessions resume in new processes, stopping their active turns and background subagents. Background work will not resume automatically; pass --yes to proceed",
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
            let mut client = ControlClient::connect(&socket).map_err(protocol_error)?;
            let preflight = client.shutdown_preflight().map_err(protocol_error)?;
            let (terminals, chats) = client
                .prepare_upgrade(preflight.capability, relaunch_agents)
                .map_err(protocol_error)?;
            Ok(CommandOutput {
                command: "daemon.prepare_upgrade",
                data: json!({ "terminals": terminals, "chats": chats }),
                human: format!(
                    "Checkpointed {terminals} terminals and {chats} chats; daemon shutdown requested for upgrade"
                ),
            })
        }
        DaemonCommand::AbandonUpgrade { yes } => {
            if !yes {
                return Err(AppError::new(
                    "confirmation_required",
                    "pass --yes to archive the interrupted checkpoint; its conversations will require explicit manual recovery",
                ));
            }
            let abandoned = cagents::upgrade::abandon()
                .map_err(|error| AppError::new("upgrade_recovery", error))?;
            let mut human = format!(
                "Archived checkpoint at {}; no processes resumed. Recover exact conversations manually after checking their existing writers",
                abandoned.archive.display()
            );
            match &abandoned.checkpoint_only {
                Some(identities) if identities.is_empty() => {}
                Some(identities) => {
                    human.push_str(&format!(
                        ".\nOnly the checkpoint records the provider conversation of {} chat(s). The next daemon start saves each to the agent and pane still showing it, and logs any it cannot:",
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
                    ".\nThe checkpoint could not be read, so conversations only it identified may not reconnect",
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
                    format!("{} daemon stopped", instance::NAME)
                } else {
                    format!("{} daemon was not running", instance::NAME)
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
    let mut client = match ControlClient::connect(socket) {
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
                            "--confirm value is not a capability from `cagents daemon preflight`: {error}"
                        ),
                    )
                })?;
            client
                .confirm_shutdown(capability)
                .map_err(protocol_error)?
        }
        Some(None) => {
            if !io::stdin().is_terminal() {
                return Err(AppError::new(
                    "confirmation_required",
                    "interactive confirmation requires a terminal; pass a capability from `cagents daemon preflight` to --confirm, or use --require-empty",
                ));
            }
            let preflight = client.shutdown_preflight().map_err(protocol_error)?;
            eprint!(
                "Stop daemon and terminate {} hosted terminal/chat sessions and all their background subagents ({} currently running or waiting on their own background work; includes pending spawns and unconfirmed provider work)? Type yes to confirm: ",
                preflight.capability.live_terminals, preflight.capability.background_subagents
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
            client
                .confirm_shutdown(preflight.capability)
                .map_err(protocol_error)?
        }
        None => client
            .shutdown_with_policy(require_empty, expected_generation)
            .map_err(protocol_error)?,
    };
    drop(client);
    finish_daemon_stop(outcome, target, timeout)
}

fn finish_daemon_stop(
    outcome: ShutdownOutcome,
    target: Option<Result<cagents::daemon::ShutdownTarget, cagents::daemon::PlatformError>>,
    timeout: Duration,
) -> Result<CommandOutput, AppError> {
    let mut output = shutdown_output(outcome)?;
    if let Some(target) = target {
        let target = match target {
            Ok(target) => target,
            Err(error) => {
                output.data["stopped"] = Value::Null;
                output.human = format!(
                    "Shutdown accepted; could not identify the daemon process to wait for: {error}"
                );
                return Ok(output);
            }
        };
        if io::stderr().is_terminal() {
            eprintln!(
                "Shutdown accepted; waiting up to {} seconds for the daemon to exit…",
                timeout.as_secs()
            );
        }
        let stopped = target
            .wait(timeout)
            .map_err(|error| AppError::new("daemon_process", error))?;
        output.data["stopped"] = json!(stopped);
        if !stopped {
            return Err(AppError {
                kind: "shutdown_timeout",
                message: format!(
                    "Shutdown was accepted, but the daemon did not exit within {} seconds; it may still be draining. Check `cagents daemon status` before restarting.",
                    timeout.as_secs()
                ),
                details: Some(output.data),
            });
        }
        output.human = format!(
            "Daemon stopped: live_terminals_before={}, termination_requested={}",
            output.data["live_terminals_before"], output.data["termination_requested"]
        );
    }
    Ok(output)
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
             hosted sessions still own work — re-run with `cagents daemon stop --confirm`, or \
             `cagents daemon stop --confirm \"$(cagents daemon preflight)\"` when no terminal is attached"
        ),
        ShutdownOutcome::Expired => {
            "Shutdown confirmation expired; refresh confirmation (termination_requested=false)"
                .into()
        }
        ShutdownOutcome::DaemonRestarted => {
            "Daemon restarted; refresh confirmation (termination_requested=false)".into()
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
            let terminals = client.list().map_err(protocol_error)?;
            let terminal = terminals
                .iter()
                .find(|terminal| terminal.session.id == terminal_id)
                .ok_or_else(|| {
                    AppError::new("not_found", format!("Unknown terminal {terminal_id}"))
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
            let session = TerminalSession {
                owned_codex_listener: None,
                recovery_origin: None,
                predecessor: None,
                id: TerminalId::new(),
                launch: recipe.clone(),
                transcript_path: None,
                resume_hint: None,
                continuity: TerminalContinuity::RelaunchAvailable {
                    recipe,
                    last_exit: None,
                },
            };
            let terminal = client
                .spawn(session, TerminalSpawnOptions::default())
                .map_err(protocol_error)?;
            let human = descriptor_line(&terminal);
            Ok(CommandOutput {
                command: "terminal.spawn",
                data: json!({ "terminal": terminal }),
                human,
            })
        }
        TerminalCommand::Write { terminal_id, text } => {
            let bytes = text.into_bytes();
            client.write(terminal_id, bytes).map_err(protocol_error)?;
            Ok(CommandOutput {
                command: "terminal.write",
                data: json!({ "terminal_id": terminal_id, "written": true }),
                human: format!("wrote to {terminal_id}"),
            })
        }
        TerminalCommand::Close { terminal_id } => {
            client.close_terminal(terminal_id).map_err(protocol_error)?;
            Ok(CommandOutput {
                command: "terminal.close",
                data: json!({ "terminal_id": terminal_id, "closed": true }),
                human: format!("closed {terminal_id}"),
            })
        }
        TerminalCommand::Snapshot { terminal_id } => {
            let snapshot = client.snapshot(terminal_id).map_err(protocol_error)?;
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
            let snapshot = client
                .wait_for_text(terminal_id, &text, Duration::from_secs_f64(timeout))
                .map_err(protocol_error)?;
            Ok(CommandOutput {
                command: "terminal.wait",
                data: json!({ "matched": true, "text": text, "snapshot": snapshot }),
                human: format!("text found in {terminal_id}"),
            })
        }
    }
}

fn protocol_error(error: ControlError) -> AppError {
    if let ControlError::Remote {
        code,
        message,
        retryable,
    } = &error
        && let Some(refusal) =
            cagents::agent_execution::concurrency::LimitReached::recognize(message, *retryable)
    {
        return limit_reached(*code, message.clone(), &refusal);
    }
    let kind = match &error {
        ControlError::WaitTimeout { .. }
        | ControlError::SnapshotTimeout { .. }
        | ControlError::TerminalListTimeout => "timeout",
        ControlError::DeviceAccess(_) | ControlError::DeviceIdentity(_) => "permission_denied",
        ControlError::Connect(_)
        | ControlError::Configure(_)
        | ControlError::Frame(_)
        | ControlError::ConnectionClosed
        | ControlError::ConnectionRejected { .. } => "connection",
        _ => "protocol",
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
            ControlError::Remote {
                code,
                message,
                retryable,
            } => remote_display(code, &format::daemon_diagnostic(&message), retryable),
            error => error.to_string(),
        },
        details,
    }
}

/// A submission the daemon refused because the runs holding agent slots
/// reach a limit: `limit_reached`, with the counts and holders as details,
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
            "scope": refusal.scope,
            "running": refusal.running,
            "limit": refusal.limit,
            "yours": refusal.yours,
            "holders": refusal.holders,
        })),
    }
}

/// Agents, Automations, Commands, Work and Candidates share endpoint selection, while
/// retaining their business-envelope and connection-authentication contracts.
#[derive(Clone)]
struct ServiceRequestContext {
    authority: Authority,
}

impl ServiceRequestContext {
    fn capture() -> Self {
        Self {
            authority: Authority::from_environment(),
        }
    }

    fn scoped(&self) -> bool {
        self.authority.token().is_some()
    }

    fn connect(&self) -> Result<ControlClient, AppError> {
        if !self.scoped() {
            return control_daemon_client();
        }
        let socket = daemon_socket_path().map_err(|error| AppError::new("socket_path", error))?;
        ControlClient::connect(&socket).map_err(|error| AppError::new("daemon_connection", error))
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
            authority: Authority::from_environment(),
            no_start: daemon_autostart_disabled(),
        }
    }

    fn connect(&self, mutation: bool) -> Result<ControlClient, AppError> {
        self.connect_with(
            mutation,
            || daemon_socket_path().map_err(|error| AppError::new("socket_path", error)),
            connect_ready_daemon_client,
            ControlClient::connect,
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
        TopCommand::Pane { .. } => true,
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

fn project_command_mutates(command: &ProjectCommand) -> bool {
    match command {
        ProjectCommand::Open { .. } | ProjectCommand::Close { .. } => true,
        ProjectCommand::List => false,
    }
}

fn channel_command_mutates(command: &ChannelCommand) -> bool {
    match command {
        ChannelCommand::Spawn { .. }
        | ChannelCommand::Move { .. }
        | ChannelCommand::Rename { .. }
        | ChannelCommand::Close { .. } => true,
        ChannelCommand::List { .. } => false,
    }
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
                let (location, name) = resolve_named_project(path, model)?;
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
                    "the daemon accepted the project but did not report it",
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
            let human = projects
                .iter()
                .map(|project| project_line(project))
                .collect::<Vec<_>>()
                .join("\n");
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
fn close_project(
    client: &mut ControlClient,
    repository: PathBuf,
    confirmed: bool,
) -> Result<CommandOutput, AppError> {
    let mut attempt = 0;
    let (project, channels) = loop {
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
        if !shown.is_empty() && !confirmed {
            let listed = shown
                .iter()
                .map(|channel| channel_line(channel))
                .collect::<Vec<_>>()
                .join("\n");
            return Err(AppError {
                kind: "confirmation",
                message: format!(
                    "closing `{}` deletes {} channel(s) in every window; pass --yes to confirm:\n{listed}",
                    repository.display(),
                    shown.len(),
                ),
                details: Some(json!({ "channels": shown })),
            });
        }
        match client.edit_workspace_model(ModelEdit::CloseConfirmedProject {
            repository: repository.clone(),
            channels: channels.iter().map(|channel| channel.id).collect(),
        }) {
            Ok(_) => break (project, channels),
            Err(ControlError::Remote {
                code: ProtocolErrorCode::ViewConflict,
                ..
            }) if attempt < 2 => attempt += 1,
            Err(error) => return Err(protocol_error(error)),
        }
    };
    // Exactly what was removed, in the spellings `project list` and
    // `channel list` print: the project's own line, then one line per channel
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
    Ok(CommandOutput {
        command: "project.close",
        data: json!({
            "repository": repository,
            "closed": project.is_some(),
            "project": project,
            "channels": channels,
        }),
        human,
    })
}

/// One project per line: repository, name.
///
/// The key comes first, following `channel_line`, so the `cut -f1` that names a
/// channel names a project - and names it in the spelling `project close`
/// takes.
fn project_line(project: &ModelProject) -> String {
    format!("{}\t{}", project.repository.display(), project.name)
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
            connect_existing_daemon_client()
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
    let model = selected
        .map(|_| client.read_workspace_model())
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
    },
    Rename {
        channel: Option<ChannelId>,
        name: String,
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
                        cagents::workspace_model::PaneDestination::Channel(channel)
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
            Self::Close { channel_id } => ResolvedChannel::Close { channel_id },
            Self::Rename { name, channel, .. } => ResolvedChannel::Rename {
                channel,
                name: name.unwrap_or_default(),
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
                    "the daemon accepted the channel but did not report it",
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
                again.push_str(&format::shell_word(&repository.display().to_string()));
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
        ResolvedChannel::Close { channel_id } => {
            client
                .edit_workspace_model(ModelEdit::DeleteChannel { id: channel_id })
                .map_err(protocol_error)?;
            Ok(CommandOutput {
                command: "channel.close",
                data: json!({ "channel_id": channel_id, "closed": true }),
                human: format!("closed {channel_id}"),
            })
        }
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
                    format::location(&channel.repository, None),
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

/// One channel per line: id, repository, title.
///
/// Tab separated and in that order, following `descriptor_line`, so the same
/// `cut -f1` that names a terminal names a channel.
fn channel_line(channel: &ModelChannel) -> String {
    format!(
        "{}\t{}\t{}",
        channel.id,
        channel.repository.display(),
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
        return match cagents::device_service::request(
            cagents::device_service::Operation::Discover { path: from },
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
        .map_err(|error| AppError::new("repository", error))?;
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
    use cagents::{
        device_service::{Operation, Reply},
        model::ProjectKind,
    };
    let from = project_directory(path)?;
    let location = resolve_project_at(&from, model)?;
    let key = &location.key;
    let primary = if location.kind == ProjectKind::Folder {
        Some(key.clone())
    } else if cagents::device::is_remote() {
        match cagents::device_service::request(Operation::ProjectNavigation {
            repository: from,
            kind: location.kind,
        }) {
            Ok(Reply::ProjectNavigation(navigation)) if navigation.repository == *key => navigation
                .separate_primary_checkout()
                .map(Path::to_path_buf),
            _ => None,
        }
    } else {
        cagents::project_location::primary_git_checkout(
            &from,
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
        if let Some(project) = model.and_then(|model| model.project(from)) {
            return Ok(cagents::project_location::ProjectLocation {
                key: from.to_path_buf(),
                kind: project.kind,
            });
        }
        return match cagents::device_service::request(
            cagents::device_service::Operation::Discover {
                path: from.to_path_buf(),
            },
        ) {
            Ok(cagents::device_service::Reply::Project { key, kind, .. }) => {
                Ok(cagents::project_location::ProjectLocation { key, kind })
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
                cagents::device::prepare()?;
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
        println!(
            "{}",
            json!({ "ok": true, "command": output.command, "data": output.data })
        );
    } else if !output.human.is_empty() {
        println!("{}", output.human);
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
mod tests {

    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "self-update is Linux-only: it relies on memfd seals and /proc"
    )]
    #[test]
    fn inherited_daemon_lease_is_not_a_serving_daemon() {
        #[cfg(target_os = "linux")]
        if cagents::retained_fixture::run_isolated() {
            return;
        }
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

        const CHILD: &str = "CAGENTS_TEST_INHERITED_STATUS";
        if let Ok(descriptor) = std::env::var(CHILD) {
            use std::os::fd::{AsRawFd, FromRawFd};
            let descriptor: i32 = descriptor.parse().unwrap();
            cagents::daemon::lease_handoff::initialize_inherited_lease().unwrap();
            let output = super::execute_daemon(super::DaemonCommand::Status).unwrap();
            assert_eq!(output.data["running"], false);
            assert_eq!(output.data["inherited_lease"], true);
            assert!(output.data["daemon_version"].is_null());
            assert!(!output.human.contains("running"));
            let verified = super::execute_daemon(super::DaemonCommand::VerifyUpdateLease).unwrap();
            assert_eq!(verified.data["inherited_lease"], true);
            // Startup seals either transport even without a child sealing hook.
            assert_ne!(
                unsafe { libc::fcntl(descriptor, libc::F_GETFD) } & libc::FD_CLOEXEC,
                0
            );
            assert!(
                std::process::Command::new("/bin/sh")
                    .args([
                        "-c",
                        "test ! -e /proc/self/fd/199 && test ! -e /proc/self/fd/3"
                    ])
                    .status()
                    .unwrap()
                    .success()
            );
            if descriptor == 3 {
                // The installer's low slot grants no authority to overwrite a
                // different resource already present in the daemon's slot.
                assert_eq!(unsafe { libc::fcntl(199, libc::F_GETFD) }, -1);
                let unrelated = std::fs::File::open("/dev/null").unwrap();
                assert_eq!(unsafe { libc::dup2(unrelated.as_raw_fd(), 199) }, 199);
                let reserved = unsafe { std::fs::File::from_raw_fd(199) };
                let error = cagents::daemon::lease_handoff::inherit_daemon_lease(
                    &mut std::process::Command::new("true"),
                )
                .unwrap_err();
                assert_eq!(error.raw_os_error(), Some(libc::EBUSY));
                drop(reserved);
            }
            // Repeated queries use the startup result, not fd/path inspection.
            let paths = cagents::daemon::RuntimePaths::discover().unwrap();
            std::fs::rename(&paths.lock, paths.lock.with_extension("saved")).unwrap();
            assert!(cagents::daemon::lease_handoff::has_inherited_lease().unwrap());
            return;
        }
        for descriptor in [3, 199] {
            let runtime = tempfile::tempdir().unwrap();
            let directory = runtime
                .path()
                .join(cagents::instance::runtime_subdirectory());
            std::fs::create_dir(&directory).unwrap();
            std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
            let paths = cagents::daemon::RuntimePaths {
                socket: directory.join(cagents::terminal_ipc::SOCKET_FILE_NAME),
                lock: directory.join("cagentsd.lock"),
                directory,
            };
            let mut lock = std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(&paths.lock)
                .unwrap();
            use std::io::Write;
            write!(lock, "{{\"pid\":{}}}", std::process::id()).unwrap();
            drop(lock);
            let handoff =
                cagents::daemon::lease_handoff::LeaseHandoff::wait(&paths, std::process::id())
                    .unwrap();
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "control::tests::inherited_daemon_lease_is_not_a_serving_daemon",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env(CHILD, descriptor.to_string())
                .env("XDG_RUNTIME_DIR", runtime.path())
                .env("XDG_CONFIG_HOME", runtime.path().join("config"))
                .env("XDG_STATE_HOME", runtime.path().join("state"))
                .env("HOME", runtime.path());
            if descriptor == 3 {
                handoff.inherit_for_installer(&mut command).unwrap();
            } else {
                handoff.inherit(&mut command).unwrap();
            }
            let output = command.output().unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        }
    }

    #[test]
    fn a_daemon_refusal_reaches_a_person_as_its_own_sentence() {
        let refusal = ControlError::Remote {
            code: cagents::terminal_ipc::ProtocolErrorCode::InvalidRequest,
            message: "This run's details are no longer available.".into(),
            retryable: false,
        };
        assert_eq!(
            refusal.reason(),
            "This run's details are no longer available."
        );
        let other = ControlError::Connect(std::io::Error::other("refused"));
        assert_eq!(other.reason(), "could not connect to the daemon: refused");
    }

    /// Every caller that formats a refusal (CLI, tray, stop dialog, update)
    /// shows a busy daemon as busy, not as a rejected request with an
    /// internal-error code. Anything else keeps its code.
    #[test]
    fn a_busy_refusal_displays_as_the_daemons_wait_and_retry_sentence() {
        use cagents::terminal_ipc::{DAEMON_BUSY, ProtocolErrorCode};
        let remote = |code, message: &str, retryable| ControlError::Remote {
            code,
            message: message.into(),
            retryable,
        };
        let busy = remote(ProtocolErrorCode::DaemonBusy, DAEMON_BUSY, true);
        assert!(busy.is_daemon_busy());
        assert_eq!(busy.to_string(), DAEMON_BUSY);
        assert_eq!(
            RequestError::from(busy),
            RequestError::Refused(Refusal::Busy)
        );
        for other in [
            remote(ProtocolErrorCode::Internal, DAEMON_BUSY, false),
            remote(ProtocolErrorCode::Internal, DAEMON_BUSY, true),
            remote(ProtocolErrorCode::Internal, "registry is unavailable", true),
        ] {
            assert!(!other.is_daemon_busy());

            assert!(
                other
                    .to_string()
                    .starts_with("daemon rejected the request (Internal): "),
                "{other}"
            );
            let shown = other.to_string();
            assert_eq!(RequestError::from(other), RequestError::Failed(shown));
        }
    }

    /// A daemon that found the account list held refused before it changed
    /// anything, in its own words, which are neither a busy daemon nor a
    /// rejected request.
    #[test]
    fn a_held_account_list_is_a_refusal_in_its_own_words() {
        use cagents::{account::remote::ListHeld, terminal_ipc::ProtocolErrorCode};
        let remote = |code, message: String, retryable| ControlError::Remote {
            code,
            message,
            retryable,
        };
        for (held, code) in [
            (ListHeld::Registry, ProtocolErrorCode::AccountRegistryBusy),
            (ListHeld::Lifecycle, ProtocolErrorCode::AccountLifecycleBusy),
        ] {
            let refusal = remote(code, held.to_string(), true);
            assert!(!refusal.is_daemon_busy());
            assert_eq!(refusal.refusal(), Some(Refusal::AccountList(held)));
            assert_eq!(refusal.to_string(), held.to_string());
            let error = RequestError::from(refusal);
            assert_eq!(error, RequestError::Refused(Refusal::AccountList(held)));
            assert_eq!(error.to_string(), held.to_string());
            // Only a retryable refusal says nothing was done.
            let final_answer = remote(code, held.to_string(), false);
            assert_eq!(final_answer.refusal(), None);
            assert!(matches!(
                RequestError::from(final_answer),
                RequestError::Failed(_)
            ));
        }
        assert_eq!(
            Refusal::Busy.cause(),
            "The cagents daemon was busy finishing another operation"
        );
    }

    /// The installed coordinator, not an older owner's updater, chooses who
    /// performs the update: an older updater would apply its own preflight.
    /// Daemon lifecycle verbs still reach the owner's matched CLI.
    #[test]
    fn upgrade_is_never_handed_to_an_older_owner_cli() {
        use clap::Parser;
        let routed = |argv: &[&str]| {
            super::routes_to_staged_owner(&super::Cli::try_parse_from(argv).unwrap().command)
        };
        assert!(!routed(&["cagents", "daemon", "upgrade", "--yes"]));
        assert!(!routed(&[
            "cagents",
            "daemon",
            "upgrade",
            "--yes",
            "--interrupt"
        ]));
        assert!(routed(&["cagents", "daemon", "prepare-upgrade", "--yes"]));
        assert!(routed(&["cagents", "daemon", "abandon-upgrade", "--yes"]));
        assert!(routed(&["cagents", "daemon", "start"]));
        // The installer asks the replacement it names, never a staged owner.
        assert!(!routed(&["cagents", "daemon", "store-schema"]));
        assert!(!routed(&["cagents", "daemon", "downgrade-store", "22"]));
    }

    #[test]
    fn final_recovery_retirement_uses_the_explicit_verifier_and_never_validation_only() {
        use clap::Parser;
        let argv = [
            "cagents",
            "--no-start",
            "daemon",
            "verify-update-census",
            "--census",
            "/private/original-census.json",
            "--outcome",
            "/private/outcome.json",
            "--retire",
        ];
        let parsed = super::Cli::try_parse_from(argv).unwrap();
        assert!(matches!(
            &parsed.command,
            super::TopCommand::Daemon {
                command: super::DaemonCommand::VerifyUpdateCensus { retire: true, .. }
            }
        ));
        assert!(!super::routes_to_staged_owner(&parsed.command));
        assert!(!super::staged_command_requires_daemon(&parsed.command));
        let mut contradictory = argv.to_vec();
        contradictory.push("--validate-only");
        assert!(super::Cli::try_parse_from(contradictory).is_err());
    }

    #[test]
    fn every_listing_that_selects_fields_implies_json() {
        use clap::Parser;
        let parsed = |argv: &[&str]| {
            super::Cli::try_parse_from(std::iter::once("cagents").chain(argv.iter().copied()))
                .and_then(super::Cli::validated)
        };
        for argv in [
            &["ls", "--fields", "id,state"][..],
            &["ls", "--channel", "--fields=channel"],
            &["whoami", "--fields", "id"],
            &["transcript", "abc", "--fields", "kind,text"],
            &["work", "--fields", "card"],
            &["work", "ls", "--all", "--fields", "card,column"],
            &["agent", "list", "--fields", "id,state"],
        ] {
            assert!(parsed(argv).unwrap().command.selects_fields(), "{argv:?}");
        }
        for argv in [
            &["ls"][..],
            &["work"],
            &["agent", "list"],
            &["transcript", "abc"],
        ] {
            assert!(!parsed(argv).unwrap().command.selects_fields(), "{argv:?}");
        }
        // A field a listing does not report is refused, naming those it does.
        let error = parsed(&["ls", "--fields", "id,bogus"]).unwrap_err();
        assert_eq!(error.kind(), clap::error::ErrorKind::InvalidValue);
        assert!(error.to_string().contains("active_at"), "{error}");
        // Only the board's listing takes fields.
        assert!(parsed(&["work", "--fields", "card", "ls"]).is_err());
    }

    #[test]
    fn pending_recovery_uses_the_exact_candidate_without_autostart_or_owner_routing() {
        use clap::Parser;
        for argv in [
            vec![
                "cagents",
                "--no-start",
                "daemon",
                "recover-update",
                "--checkpoint",
                "abcd",
                "--yes",
            ],
            vec![
                "cagents",
                "daemon",
                "inspect-pending-update-recovery",
                "--candidate-cli",
                "/private/candidate/bin/cagents",
            ],
        ] {
            let command = super::Cli::try_parse_from(argv).unwrap().command;
            assert!(!super::routes_to_staged_owner(&command));
            assert!(!super::staged_command_requires_daemon(&command));
        }
        // Confirmation and the exact hash are checked before installation or
        // daemon state can be opened, even when a person omits --no-start.
        let error = super::execute_daemon(super::DaemonCommand::RecoverUpdate {
            checkpoint: "abcd".into(),
            yes: true,
            census: None,
        })
        .err()
        .expect("an incomplete hash cannot authorize recovery");
        assert_eq!(error.kind, "update_recovery");
        assert!(error.message.contains("--checkpoint SHA256 --yes"));
    }

    #[test]
    fn paired_console_attaches_without_staged_install_routing_or_daemon_recovery() {
        use clap::Parser;
        const CHILD: &str = "CAGENTS_TEST_CONSOLE_ENTRY_ROUTE";
        let name = thread::current().name().unwrap().to_owned();
        if std::env::var(CHILD).as_deref() != Ok(name.as_str()) {
            let root = tempfile::tempdir().unwrap();
            for leaf in ["home", "runtime", "config", "data", "cache"] {
                std::fs::create_dir(root.path().join(leaf)).unwrap();
            }
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &name, "--nocapture", "--test-threads=1"])
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("HOME", root.path().join("home"))
                .env("XDG_RUNTIME_DIR", root.path().join("runtime"))
                .env("XDG_CONFIG_HOME", root.path().join("config"))
                .env("XDG_DATA_HOME", root.path().join("data"))
                .env("XDG_CACHE_HOME", root.path().join("cache"))
                .env(CHILD, &name)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "console entry child failed: {}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                String::from_utf8_lossy(&output.stderr)
                    .contains("Open consoles through agent spawn --surface terminal")
            );
            return;
        }
        // Model the installed updater's exclusive launch fence at the actual
        // entry-point hook. Reaching it would reject this console before its
        // existing-only capability check, exactly as the installed build did.
        assert_eq!(
            run_from_with_staged_lookup(
                [
                    "cagents",
                    "--json",
                    "--no-start",
                    "agent",
                    "console",
                    "abcdef00-0000-4000-8000-000000000001",
                ],
                |_, _| panic!("paired console consulted the staged installation launch fence"),
            ),
            ExitCode::FAILURE
        );
        let console = super::Cli::try_parse_from([
            "cagents",
            "agent",
            "console",
            "abcdef00-0000-4000-8000-000000000001",
        ])
        .unwrap()
        .command;
        assert!(!super::routes_to_staged_owner(&console));
        assert!(!super::staged_command_requires_daemon(&console));
        let user = super::Cli::try_parse_from(["cagents", "agent", "list"])
            .unwrap()
            .command;
        assert!(super::routes_to_staged_owner(&user));
        assert!(super::staged_command_requires_daemon(&user));
    }

    #[test]
    fn release_upgrade_preserves_the_selected_version_and_review_options() {
        use clap::Parser;
        let command = super::Cli::try_parse_from([
            "cagents",
            "daemon",
            "upgrade",
            "--version",
            "0.2.3",
            "--yes",
            "--interrupt",
        ])
        .unwrap()
        .command;
        assert!(!super::routes_to_staged_owner(&command));
        assert!(
            matches!(command, super::TopCommand::Daemon { command: super::DaemonCommand::Upgrade {
            version: Some(version), yes: true, interrupt: true, ..
        }} if version == "0.2.3")
        );
    }

    /// A hosted session stops a development daemon with a runtime of its own,
    /// as `scripts/run-development --stop-instance` does, unless that daemon
    /// hosts it. The daemon here is a process holding the instance's lock.
    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "the fixture holds its lock with util-linux flock(1)"
    )]
    fn hosted_stop_for_rebuild_ends_only_a_development_daemon_that_does_not_host_it() {
        use std::os::unix::{fs::PermissionsExt, process::ExitStatusExt};
        const CHILD: &str = "CAGENTS_TEST_HOSTED_STOP_FOR_REBUILD";
        let name = thread::current().name().unwrap().to_owned();
        // A production build refuses every hosted stop; see the test above.
        if !cagents::instance::IS_DEVELOPMENT {
            return;
        }
        struct Daemon(std::process::Child);
        impl Drop for Daemon {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let Some(host) = std::env::var_os(CHILD) else {
            for host in ["elsewhere", "itself"] {
                let directory = tempfile::Builder::new().prefix("hs-").tempdir().unwrap();
                for leaf in ["home", "runtime"] {
                    let path = directory.path().join(leaf);
                    std::fs::create_dir(&path).unwrap();
                    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
                        .unwrap();
                }
                let runtime = directory.path().join("runtime/cagents-development");
                std::fs::create_dir(&runtime).unwrap();
                let lock = runtime.join("cagentsd.lock");
                std::fs::write(&lock, "").unwrap();
                let mut daemon = Daemon(
                    Command::new("/bin/sh")
                        .args(["-c", "exec 9>>\"$1\" && flock -x 9 && exec sleep 60", "sh"])
                        .arg(&lock)
                        .spawn()
                        .unwrap(),
                );
                let deadline = Instant::now() + Duration::from_secs(10);
                while Command::new("flock")
                    .args(["-n", "-x"])
                    .arg(&lock)
                    .arg("true")
                    .status()
                    .unwrap()
                    .success()
                {
                    assert!(
                        Instant::now() < deadline,
                        "fixture daemon never took its lock"
                    );
                    thread::sleep(Duration::from_millis(5));
                }
                std::fs::write(&lock, format!("{{\"pid\":{}}}", daemon.0.id())).unwrap();
                let out = directory.path().join("stdout");
                let err = directory.path().join("stderr");
                let status = Command::new(std::env::current_exe().unwrap())
                    .env_clear()
                    .args(["--exact", &name, "--nocapture", "--test-threads=1"])
                    .current_dir(directory.path())
                    .env(CHILD, host)
                    .env("PATH", "/usr/bin:/bin")
                    .env("HOME", directory.path().join("home"))
                    .env("XDG_RUNTIME_DIR", directory.path().join("runtime"))
                    .env(
                        cagents::agent_execution::AUTHORITY_ENV,
                        "inert-fixture-role",
                    )
                    .stdin(Stdio::null())
                    .stdout(std::fs::File::create(&out).unwrap())
                    .stderr(std::fs::File::create(&err).unwrap())
                    .status()
                    .unwrap();
                let stdout = std::fs::read_to_string(out).unwrap();
                let stderr = std::fs::read_to_string(err).unwrap();
                assert!(status.success(), "{host}: {stdout}\n{stderr}");
                assert!(stdout.contains("1 passed; 0 failed; 0 ignored;"));
                assert_eq!(
                    stderr.contains("This development daemon hosts this session"),
                    host == "itself",
                    "{stderr}"
                );
                assert!(
                    !stdout.contains("inert-fixture-role")
                        && !stderr.contains("inert-fixture-role")
                );
                let deadline = Instant::now() + Duration::from_secs(10);
                let ended = loop {
                    if let Some(status) = daemon.0.try_wait().unwrap() {
                        break Some(status);
                    }
                    if host == "itself" || Instant::now() >= deadline {
                        break None;
                    }
                    thread::sleep(Duration::from_millis(5));
                };
                if host == "elsewhere" {
                    assert_eq!(
                        ended.and_then(|status| status.signal()),
                        Some(libc::SIGTERM)
                    );
                } else {
                    assert!(ended.is_none(), "the hosting daemon was stopped");
                }
            }
            return;
        };
        let runtime = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap());
        let tree = std::env::current_dir().unwrap().join("proc");
        let host_runtime = if host == "itself" {
            runtime
        } else {
            PathBuf::from("/fixture/production-runtime")
        };
        cagents::daemon::hosting::fake_process_tree(&tree, &host_runtime, None);
        *cagents::daemon::hosting::TEST_PROC_ROOT.lock().unwrap() = Some(tree);
        let argv = [
            "cagents",
            "--json",
            "daemon",
            "stop-for-rebuild",
            "--including-subagents",
        ];
        if host == "itself" {
            assert_eq!(run_from(argv), ExitCode::FAILURE);
        } else {
            assert_eq!(run_from(argv), ExitCode::SUCCESS);
        }
    }

    #[test]
    fn hosted_daemon_lifecycle_refuses_before_routing_and_user_framing_stays_usable() {
        use std::os::unix::{
            ffi::OsStringExt,
            fs::{MetadataExt, PermissionsExt},
            net::UnixListener,
        };
        const CHILD: &str = "CAGENTS_TEST_DAEMON_LIFECYCLE_ORIGIN";
        let name = thread::current().name().unwrap().to_owned();
        let Some(case) = std::env::var_os(CHILD) else {
            for case in ["hosted", "empty", "non-unicode", "user"] {
                let directory = tempfile::Builder::new().prefix("da-").tempdir().unwrap();
                for leaf in ["home", "runtime", "config", "data", "cache"] {
                    let path = directory.path().join(leaf);
                    std::fs::create_dir(&path).unwrap();
                    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
                        .unwrap();
                }
                let out = directory.path().join("stdout");
                let err = directory.path().join("stderr");
                let mut command = Command::new(std::env::current_exe().unwrap());
                // Predetermined roles against a fake peer only. Never inspect
                // or copy the invoking session's real opaque capability.
                command
                    .env_clear()
                    .args(["--exact", &name, "--nocapture", "--test-threads=1"])
                    .current_dir(directory.path())
                    .env(CHILD, case)
                    .env("PATH", "/usr/bin:/bin")
                    .env("HOME", directory.path().join("home"))
                    .env("XDG_RUNTIME_DIR", directory.path().join("runtime"))
                    .env("XDG_CONFIG_HOME", directory.path().join("config"))
                    .env("XDG_DATA_HOME", directory.path().join("data"))
                    .env("XDG_CACHE_HOME", directory.path().join("cache"))
                    .stdin(Stdio::null())
                    .stdout(std::fs::File::create(&out).unwrap())
                    .stderr(std::fs::File::create(&err).unwrap());
                match case {
                    "hosted" => {
                        command.env(
                            cagents::agent_execution::AUTHORITY_ENV,
                            "inert-fixture-role",
                        );
                    }
                    "empty" => {
                        command.env(cagents::agent_execution::AUTHORITY_ENV, "");
                    }
                    "non-unicode" => {
                        command.env(
                            cagents::agent_execution::AUTHORITY_ENV,
                            OsString::from_vec(vec![0xff]),
                        );
                    }
                    "user" => {}
                    _ => unreachable!(),
                }
                let mut child = command.spawn().unwrap();
                let deadline = Instant::now() + Duration::from_secs(30);
                let status = loop {
                    if let Some(status) = child.try_wait().unwrap() {
                        break status;
                    }
                    if Instant::now() >= deadline {
                        child.kill().unwrap();
                        child.wait().unwrap();
                        panic!("isolated daemon-origin fixture timed out: {case}");
                    }
                    thread::sleep(Duration::from_millis(5));
                };
                let stdout = std::fs::read_to_string(out).unwrap();
                let stderr = std::fs::read_to_string(err).unwrap();
                assert!(status.success(), "{case}: {stdout}\n{stderr}");
                assert!(stdout.contains(&format!("test {name} ...")));
                assert!(stdout.contains("1 passed; 0 failed; 0 ignored;"));
                assert!(!stdout.contains("inert-fixture-role"));
                assert!(!stderr.contains("inert-fixture-role"));
                let errors = stderr
                    .lines()
                    .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                    .collect::<Vec<_>>();
                assert_eq!(errors.len(), if case == "user" { 7 } else { 30 });
                assert!(errors.iter().all(|error| {
                    error["ok"] == false
                        && error["error"]["kind"]
                            == if case == "user" {
                                "daemon_local_only"
                            } else {
                                "permission_denied"
                            }
                }));
                if case != "user" {
                    assert!(errors.iter().all(|error| {
                        let message = error["error"]["message"].as_str().unwrap();
                        message.contains("Cagents terminals are hosted sessions.")
                            && message.contains(
                                "A person must run this command from a system terminal outside cagents.",
                            )
                    }));
                }
            }
            return;
        };
        let case = case.to_str().unwrap();
        // This fixture's own daemon hosts it, so a development build refuses
        // to stop it as it does any lifecycle command.
        if case != "user" {
            let tree = std::env::current_dir().unwrap().join("proc");
            cagents::daemon::hosting::fake_process_tree(
                &tree,
                &PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap()),
                None,
            );
            *cagents::daemon::hosting::TEST_PROC_ROOT.lock().unwrap() = Some(tree);
        }
        let socket = daemon_socket_path().unwrap();
        std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
        let listener = cagents::descriptor::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let before = std::fs::symlink_metadata(&socket).unwrap();
        let pinned = proof("fixture-host", "fixture-boot", "fixture-incarnation");
        for no_start in [false, true] {
            let mut argv = vec![
                "cagents",
                "--json",
                "--device",
                "unknown-must-not-be-selected",
            ];
            if no_start {
                argv.push("--no-start");
            }
            argv.extend(["daemon", "protocol-version"]);
            assert_eq!(
                run_from_with_staged_lookup(argv, |_, _| panic!("local protocol query routed")),
                ExitCode::SUCCESS
            );
        }

        fn accept(listener: &UnixListener) -> UnixStream {
            accept_at(listener, PROTOCOL_VERSION)
        }
        fn accept_at(listener: &UnixListener, protocol: u16) -> UnixStream {
            let mut event = libc::pollfd {
                fd: listener.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            assert_eq!(unsafe { libc::poll(&mut event, 1, 5000) }, 1);
            let (mut stream, _) = cagents::descriptor::accept(listener).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let request: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
            assert_eq!(request.version, protocol);
            assert_eq!(request.request_id, 1);
            assert_eq!(request.proof, None);
            assert!(matches!(request.request, ClientRequest::Connect { .. }));
            stream
        }
        fn response(
            stream: &mut UnixStream,
            pinned: &HostSessionProof,
            request_id: u64,
            response: ServerResponse,
        ) {
            write_frame(
                stream,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(request_id),
                    proof: pinned.clone(),
                    message: ServerMessage::Response { response },
                },
            )
            .unwrap();
        }

        if case != "user" {
            let commands: [&[&str]; 15] = [
                &["daemon", "start"],
                &["daemon", "downgrade-store", "22"],
                &["daemon", "stop", "--require-empty"],
                &["daemon", "preflight"],
                &["daemon", "prepare-upgrade", "--yes", "--no-relaunch-agents"],
                &["daemon", "upgrade", "--yes"],
                &["daemon", "abandon-upgrade", "--yes"],
                &["daemon", "stop-for-rebuild", "--including-subagents"],
                &["daemon", "bridge"],
                &[
                    "coordinate-install",
                    "--prefix",
                    "/missing-prefix",
                    "--installer",
                    "/missing-installer",
                ],
                &["restart-windows", "--instance", "missing-instance"],
                &["account", "default", "claude", "automatic"],
                &["account", "link", "codex", "/missing-home"],
                &["account", "remove", "claude/system", "--yes"],
                &["artifact", "remove", "80000000-0000-4000-8000-000000000001"],
            ];
            for device in ["local", "fixture-device-must-not-be-selected"] {
                for command in commands {
                    let mut argv = vec!["cagents", "--json", "--device", device];
                    argv.extend_from_slice(command);
                    assert_eq!(
                        run_from_with_staged_lookup(argv, |_, _| panic!(
                            "scoped initiator reached staged routing"
                        )),
                        ExitCode::FAILURE
                    );
                }
            }
            // Test the bridge's own admission as well as public CLI dispatch.
            // The private EOF peer keeps a missing guard a bounded failure;
            // no-start prevents even a broken entry from spawning a daemon.
            {
                let _policy = StartPolicy::apply(true);
                let stopped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                let stop = stopped.clone();
                let observed = listener.try_clone().unwrap();
                let peer = thread::spawn(move || {
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                        match cagents::descriptor::accept(&observed) {
                            Ok((stream, _)) => {
                                drop(stream);
                                return true;
                            }
                            Err(error) if error.kind() == io::ErrorKind::WouldBlock => (),
                            Err(error) => panic!("private bridge peer: {error}"),
                        }
                        assert!(Instant::now() < deadline);
                        thread::sleep(Duration::from_millis(1));
                    }
                    false
                });
                let result = cagents::device::serve_stdio();
                stopped.store(true, std::sync::atomic::Ordering::Relaxed);
                assert!(!peer.join().unwrap(), "scoped bridge connected");
                assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
            }
            assert!(
                matches!(cagents::descriptor::accept(&listener), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
            );
            let after = std::fs::symlink_metadata(&socket).unwrap();
            assert_eq!((after.dev(), after.ino()), (before.dev(), before.ino()));
            for variable in ["XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME"] {
                assert_eq!(
                    std::fs::read_dir(std::env::var_os(variable).unwrap())
                        .unwrap()
                        .count(),
                    0
                );
            }
            assert_eq!(
                run_from(["cagents", "--json", "daemon", "protocol-version"]),
                ExitCode::SUCCESS
            );
            // Reads remain available to hosted callers through the same real
            // CLI and framed connection; this fake peer never owns a process.
            let server = thread::spawn(move || {
                for _ in 0..2 {
                    let mut stream = accept(&listener);
                    write_frame(
                        &mut stream,
                        &connected_envelope(1, pinned.clone(), pinned.clone()),
                    )
                    .unwrap();
                    let request: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
                    assert_eq!(request.request, ClientRequest::DaemonStatus);
                    assert_eq!(request.proof, Some(pinned.clone()));
                    response(
                        &mut stream,
                        &pinned,
                        request.request_id,
                        ServerResponse::DaemonStatus(terminal::ipc::DaemonStatus {
                            version: "fixture".into(),
                            startup: terminal::ipc::StartupState::Ready,
                            shutdown: Some(terminal::ipc::ShutdownState::CleanupFailed {
                                failed_attempts: 3,
                            }),
                        }),
                    );
                    assert!(read_frame::<ClientEnvelope>(&mut stream).unwrap().is_none());
                }

                // An older daemon refuses the current hello. The next
                // connection must use only the two legacy inspection requests.
                for protocol in [266, 267] {
                    let mut incompatible = accept(&listener);
                    write_frame(
                        &mut incompatible,
                        &ServerEnvelope {
                            version: protocol,
                            request_id: Some(1),
                            proof: pinned.clone(),
                            message: ServerMessage::Error(terminal::ipc::ProtocolError::new(
                                ProtocolErrorCode::UnsupportedVersion,
                                format!("Expected protocol {protocol}"),
                                false,
                            )),
                        },
                    )
                    .unwrap();
                    drop(incompatible);
                    let mut legacy = accept_at(&listener, protocol);
                    let mut connected = connected_envelope(1, pinned.clone(), pinned.clone());
                    connected.version = protocol;
                    write_frame(&mut legacy, &connected).unwrap();
                    for (expected, reply) in [
                        (
                            ClientRequest::BuildInfo,
                            ServerResponse::BuildInfo {
                                version: "legacy".into(),
                            },
                        ),
                        (
                            ClientRequest::StartupState,
                            ServerResponse::StartupState(terminal::ipc::StartupState::Ready),
                        ),
                    ] {
                        let request: ClientEnvelope = read_frame(&mut legacy).unwrap().unwrap();
                        assert_eq!(request.version, protocol);
                        assert_eq!(request.proof, Some(pinned.clone()));
                        assert_eq!(request.request, expected);
                        write_frame(
                            &mut legacy,
                            &ServerEnvelope {
                                version: protocol,
                                request_id: Some(request.request_id),
                                proof: pinned.clone(),
                                message: ServerMessage::Response { response: reply },
                            },
                        )
                        .unwrap();
                    }
                    assert!(read_frame::<ClientEnvelope>(&mut legacy).unwrap().is_none());
                }
            });
            assert_eq!(
                run_from(["cagents", "--json", "--no-start", "daemon", "status"]),
                ExitCode::SUCCESS
            );
            let output = super::execute_daemon(super::DaemonCommand::Status).unwrap();
            assert_eq!(output.data["running"], true);
            assert_eq!(output.data["daemon_present"], true);
            assert_eq!(
                output.data["shutdown"],
                json!({"state": "cleanup_failed", "failed_attempts": 3})
            );
            assert!(output.human.contains("shutdown blocked"));
            assert!(output.human.lines().any(|line| line ==
                "On the device that is shutting down, run `cagents terminal list` to find open terminals. To close one, run `cagents terminal close <terminal-id>`."));
            assert!(output.human.lines().any(|line| line
                == "The daemon retries automatically. To retry now, run `cagents daemon stop`."));
            assert!(output.human.contains("`daemon-events/`"));
            for _ in [266, 267] {
                let legacy = super::execute_daemon(super::DaemonCommand::Status).unwrap();
                assert_eq!(legacy.data["daemon_version"], "legacy");
                assert_eq!(legacy.data["shutdown"], Value::Null);
            }
            server.join().unwrap();
            return;
        }

        let server = thread::spawn(move || {
            for operation in ["preflight", "prepare", "stop"] {
                let mut stream = accept(&listener);
                write_frame(
                    &mut stream,
                    &connected_envelope(1, pinned.clone(), pinned.clone()),
                )
                .unwrap();
                let capability = ShutdownCapability {
                    proof: pinned.clone(),
                    token: "fake-counted-consent".into(),
                    inventory_generation: 7,
                    live_terminals: 0,
                    background_subagents: 0,
                    background_identity: "fixture-empty".into(),
                    expires_at_unix_ms: i64::MAX,
                };
                let request: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
                assert_eq!(request.proof, Some(pinned.clone()));
                if operation == "stop" {
                    assert!(matches!(
                        request.request,
                        ClientRequest::ShutdownV1 {
                            version: SHUTDOWN_VERSION,
                            operation: ShutdownOperation::Stop {
                                require_empty: true,
                                expected_generation: None
                            }
                        }
                    ));
                    response(
                        &mut stream,
                        &pinned,
                        request.request_id,
                        ServerResponse::ShutdownOutcome(ShutdownOutcome::Accepted {
                            live_terminals_before: 0,
                            termination_requested: true,
                        }),
                    );
                } else {
                    assert!(matches!(
                        request.request,
                        ClientRequest::ShutdownV1 {
                            version: SHUTDOWN_VERSION,
                            operation: ShutdownOperation::Preflight
                        }
                    ));
                    response(
                        &mut stream,
                        &pinned,
                        request.request_id,
                        ServerResponse::ShutdownPreflight(ShutdownPreflight {
                            capability: capability.clone(),
                        }),
                    );
                    if operation == "prepare" {
                        let request: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
                        assert_eq!(request.proof, Some(pinned.clone()));
                        assert!(
                            matches!(request.request, ClientRequest::PrepareUpgrade { capability: actual, relaunch_agents: false } if actual == capability)
                        );
                        response(
                            &mut stream,
                            &pinned,
                            request.request_id,
                            ServerResponse::UpgradePrepared {
                                terminals: 0,
                                chats: 0,
                            },
                        );
                    }
                }
                assert!(read_frame::<ClientEnvelope>(&mut stream).unwrap().is_none());
            }
        });
        for command in [
            vec!["preflight"],
            vec!["prepare-upgrade", "--yes", "--no-relaunch-agents"],
            vec!["stop", "--require-empty", "--no-wait"],
        ] {
            let mut argv = vec!["cagents", "--json", "--no-start", "daemon"];
            argv.extend(command);
            assert_eq!(run_from(argv), ExitCode::SUCCESS);
        }
        server.join().unwrap();
        for command in [
            vec!["daemon", "upgrade", "--yes"],
            vec!["daemon", "abandon-upgrade", "--yes"],
            vec!["daemon", "stop-for-rebuild", "--including-subagents"],
            vec!["daemon", "bridge"],
            vec![
                "coordinate-install",
                "--prefix",
                "/missing-prefix",
                "--installer",
                "/missing-installer",
            ],
            vec!["restart-windows", "--instance", "missing-instance"],
            vec!["artifact", "remove", "80000000-0000-4000-8000-000000000001"],
        ] {
            let mut argv = vec![
                "cagents",
                "--json",
                "--device",
                "unknown-must-not-be-selected",
            ];
            argv.extend(command);
            assert_eq!(
                run_from_with_staged_lookup(argv, |_, _| panic!("local-only operation routed")),
                ExitCode::FAILURE
            );
        }

        let directory = cagents::artifact::store_directory().unwrap();
        let page = cagents::artifact::store::save(
            &directory,
            cagents::artifact::store::Page {
                title: "Retired page",
                source: "report.html",
                session: uuid::Uuid::new_v4(),
                bytes: b"<p>Retired</p>",
            },
        )
        .unwrap();
        let id = page.id.to_string();
        assert_eq!(
            run_from_with_staged_lookup(
                ["cagents", "--json", "--no-start", "artifact", "remove", &id],
                |_, _| panic!("store maintenance routed")
            ),
            ExitCode::SUCCESS
        );
        assert!(!page.path.exists());
        assert!(cagents::artifact::store::record(&directory, page.id).is_err());
    }

    #[test]
    fn readable_channel_list_has_headers_and_a_plain_empty_state() {
        assert_eq!(channel_list_human(&[], 120), "No channels");
        let channel = ModelChannel {
            id: ChannelId::new(),
            repository: "/repo/.git".into(),
            title: "Build\nlogs".into(),
            title_source: Default::default(),
            ordinal: 1,
            checkout: None,
            internal: false,
            agent_title: None,
        };
        let human = channel_list_human(&[&channel], 120);
        assert_eq!(human.lines().count(), 2);
        assert_eq!(
            human
                .lines()
                .next()
                .unwrap()
                .split_whitespace()
                .collect::<Vec<_>>(),
            ["CHANNEL", "REPOSITORY", "TITLE"]
        );
        assert!(human.ends_with("Build logs"));
        assert!(human.contains(&channel.id.to_string()));
        // Channel repository identity is retained; it is not asserted to be a checkout path.
        assert!(human.contains("/repo/.git"));
        let linked = ModelChannel {
            checkout: Some("/repo/worktrees/feature".into()),
            ..channel.clone()
        };
        let human = channel_list_human(&[&channel, &linked], 120);
        assert_eq!(
            human
                .lines()
                .next()
                .unwrap()
                .split_whitespace()
                .collect::<Vec<_>>(),
            ["CHANNEL", "REPOSITORY", "TITLE", "CHECKOUT"]
        );
        assert!(human.ends_with("/repo/worktrees/feature"));
    }

    #[test]
    fn a_rebuild_stop_timeout_reports_an_unfinished_stop() {
        let message = "the daemon (process 7) did not exit within 30 seconds of SIGTERM";
        let timeout = rebuild_stop_error(io::Error::new(io::ErrorKind::TimedOut, message).into());
        assert_eq!(timeout.kind, "shutdown_timeout");
        assert_eq!(timeout.message, message, "no runtime-preparation prefix");
        assert_eq!(timeout.details.unwrap()["stopped"], json!(false));
        let other = rebuild_stop_error(io::Error::other("refused").into());
        assert_eq!(other.kind, "daemon_process");
        assert_eq!(other.message, "refused");
    }

    #[test]
    fn rebuild_stop_requires_explicit_permission_before_touching_a_daemon() {
        let error = execute_daemon(DaemonCommand::StopForRebuild {
            including_subagents: false,
        })
        .err()
        .expect("unconfirmed rebuild must refuse before process lookup");
        assert_eq!(error.kind, "confirmation_required");
        assert!(error.message.contains("--including-subagents"));
        let cli = Cli::try_parse_from([
            "cagents",
            "daemon",
            "stop-for-rebuild",
            "--including-subagents",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            TopCommand::Daemon {
                command: DaemonCommand::StopForRebuild {
                    including_subagents: true
                }
            }
        ));
    }

    #[test]
    fn a_device_ssh_cannot_reach_is_reported_by_kind_with_what_ssh_said() {
        let error = io::Error::new(
            io::ErrorKind::HostUnreachable,
            cagents::device::Unreachable {
                device: "build-host".into(),
                recovery: cagents::device::Recovery::Ssh {
                    host: "me@build-host".into(),
                    executable: "cagents".into(),
                },
                reason: cagents::device::UnreachableReason::Reported(
                    "connect to host build-host port 22: Connection timed out".into(),
                ),
                connection: None,
            },
        );
        let error = device_app_error(error);
        assert_eq!(error.kind, "device_unreachable");
        assert_eq!(
            error.details,
            Some(json!({
                "device": "build-host",
                "host": "me@build-host",
                "reason": "connect to host build-host port 22: Connection timed out",
            }))
        );
        assert_eq!(device_app_error(io::Error::other("lost")).kind, "device");
    }

    /// A device SSH reached that said nothing in time is reported as slow,
    /// not unreachable, by a command and by a window that didn't start
    /// (#4486).
    #[test]
    fn a_slow_device_is_reported_apart_from_an_unreachable_one() {
        let slow = || {
            io::Error::new(
                io::ErrorKind::TimedOut,
                cagents::device::Unresponsive {
                    device: "build-host".into(),
                    recovery: cagents::device::Recovery::Ssh {
                        host: "me@build-host".into(),
                        executable: "cagents".into(),
                    },
                    reached: cagents::device::Reached::BridgeStarted,
                    connection: None,
                },
            )
        };
        let error = device_app_error(slow());
        assert_eq!(error.kind, "device_unresponsive");
        assert_eq!(
            error.details,
            Some(json!({
                "device": "build-host",
                "host": "me@build-host",
                "reached": "bridge_started",
            }))
        );
        let device = cagents::device::Device {
            name: "build-host".into(),
            host: "me@build-host".into(),
            executable: "cagents".into(),
        };
        // A window passes its failure back as text.
        let window = |error: &io::Error| io::Error::other(format!("cagents: {error}"));
        assert_eq!(
            launch_error_on(Some(&device), window(&slow())).kind,
            "device_unresponsive"
        );
        let unreachable = io::Error::new(
            io::ErrorKind::HostUnreachable,
            cagents::device::Unreachable {
                device: "build-host".into(),
                recovery: cagents::device::Recovery::Ssh {
                    host: "me@build-host".into(),
                    executable: "cagents".into(),
                },
                reason: cagents::device::UnreachableReason::TimedOut,
                connection: None,
            },
        );
        let launched = launch_error_on(Some(&device), window(&unreachable));
        assert_eq!(launched.kind, "device_unreachable");
        assert_eq!(
            launched.details,
            Some(json!({ "device": "build-host", "host": "me@build-host" }))
        );
        assert_eq!(launch_error_on(None, window(&unreachable)).kind, "launch");
        assert_eq!(
            launch_error_on(Some(&device), io::Error::other("no display")).kind,
            "launch"
        );
    }

    #[test]
    fn peer_failures_report_the_path_or_reason_without_an_ssh_host() {
        use cagents::device::{
            ConnectionDiagnostics, ConnectionPath, Reached, Recovery, Unreachable,
            UnreachableReason, Unresponsive,
        };

        let offline = device_app_error(io::Error::new(
            io::ErrorKind::HostUnreachable,
            Unreachable {
                device: "office".into(),
                reason: UnreachableReason::PeerOffline,
                recovery: Recovery::Retry,
                connection: Some(ConnectionDiagnostics {
                    path: ConnectionPath::Relayed,
                    rtt_ms: Some(80),
                }),
            },
        ));
        assert_eq!(offline.kind, "device_unreachable");
        assert_eq!(
            offline.details,
            Some(json!({
                "device": "office", "reason": "peer offline", "cause": "peer_offline",
                "connection": { "path": "relayed", "rtt_ms": 80 },
            }))
        );

        let relay = device_app_error(io::Error::new(
            io::ErrorKind::TimedOut,
            Unresponsive {
                device: "office".into(),
                reached: Reached::PeerReached,
                recovery: Recovery::Retry,
                connection: Some(ConnectionDiagnostics {
                    path: ConnectionPath::Relayed,
                    rtt_ms: Some(80),
                }),
            },
        ));
        assert_eq!(relay.kind, "device_unresponsive");
        assert_eq!(
            relay.details,
            Some(json!({
                "device": "office", "reached": "peer_reached",
                "connection": { "path": "relayed", "rtt_ms": 80 },
            }))
        );
        assert!(relay.message.contains("(relayed, 80 ms)"));
    }

    use std::{os::unix::net::UnixStream, thread};

    use cagents::model::{BootId, HostIncarnation, HostSessionId};

    use super::*;

    #[test]
    fn printable_escapes_terminal_and_bidirectional_controls() {
        assert_eq!(
            printable("a\u{1b}[2Jb\u{202E}c\u{2066}d\u{061C}e\u{200F}f"),
            "a\\u{1b}[2Jb\\u{202e}c\\u{2066}d\\u{61c}e\\u{200f}f"
        );
        assert_eq!(printable("plain é 日本"), "plain é 日本");
    }

    #[test]
    fn unattached_upgrade_conversations_are_named_with_their_reasons() {
        let conversation = |reason: &str| cagents::upgrade::handoff::UnattachedSummary {
            id: TerminalId::new(),
            provider: cagents::agent::Provider::Codex,
            conversation: Some("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa".into()),
            working_directory: "/work/project".into(),
            reason: reason.into(),
            disposition: cagents::upgrade::handoff::UnattachedDisposition::Retained,
        };
        let one = describe_unattached(
            &[conversation("no rollout found for thread id")],
            Some(Path::new("/data/daemon-upgrade.unattached.json")),
        );
        assert!(
            one.starts_with("1 retained native conversation could not be reattached"),
            "{one}"
        );
        assert!(one.contains("Nothing was restarted or resent"), "{one}");
        assert!(
            one.contains(
                "\n  Codex aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa in /work/project: no rollout found for thread id"
            ),
            "{one}"
        );
        assert!(
            one.ends_with("\n  evidence: /data/daemon-upgrade.unattached.json"),
            "{one}"
        );
        let mut unconfirmed = conversation("The durable native holder is unavailable");
        unconfirmed.conversation = None;
        let two = describe_unattached(&[conversation("unavailable"), unconfirmed], None);
        assert!(two.starts_with("2 retained native conversations"), "{two}");
        assert!(two.contains("(unconfirmed conversation)"), "{two}");
        assert!(!two.contains("evidence:"), "{two}");
        let hostile =
            describe_unattached(&[conversation("refused\u{1b}]52;c;x\u{7}\nforged")], None);
        assert!(
            hostile.contains("refused\\u{1b}]52;c;x\\u{7}\\nforged"),
            "{hostile}"
        );
        assert!(
            !hostile.chars().any(|c| c.is_control() && c != '\n'),
            "{hostile}"
        );
        assert_eq!(hostile.lines().count(), 2, "{hostile}");

        // A restart the update stopped is described as stopped, never as a
        // provider that was left running, and is grouped apart from those.
        let mut stopped =
            conversation("Codex server did not open its local socket within 15 seconds");
        stopped.disposition = cagents::upgrade::handoff::UnattachedDisposition::Stopped;
        let mixed = describe_unattached(&[conversation("unavailable"), stopped], None);
        let lines = mixed.lines().collect::<Vec<_>>();
        assert!(
            lines[0].starts_with("1 retained native conversation could not be reattached"),
            "{mixed}"
        );
        assert!(lines[1].ends_with(": unavailable"), "{mixed}");
        assert!(
            lines[2].starts_with("1 native conversation could not be restarted"),
            "{mixed}"
        );
        assert!(lines[2].contains("Each restart was stopped"), "{mixed}");
        assert!(lines[3].ends_with("within 15 seconds"), "{mixed}");
    }

    fn parsed_confirm<const N: usize>(arguments: [&str; N]) -> Option<Option<String>> {
        match Cli::try_parse_from(arguments).unwrap().command {
            TopCommand::Daemon {
                command: DaemonCommand::Stop { confirm, .. },
            } => confirm,
            other => panic!("expected a daemon stop command, got {other:?}"),
        }
    }

    #[test]
    fn upgrade_relaunch_choice_is_explicit_either_way_or_left_to_settings() {
        let parsed = |arguments: &[&str]| {
            let arguments = ["cagents", "daemon", "prepare-upgrade", "--yes"]
                .into_iter()
                .chain(arguments.iter().copied());
            match Cli::try_parse_from(arguments).map(|cli| cli.command) {
                Ok(TopCommand::Daemon {
                    command:
                        DaemonCommand::PrepareUpgrade {
                            relaunch_agents,
                            no_relaunch_agents,
                            ..
                        },
                }) => Some((relaunch_agents, no_relaunch_agents)),
                Ok(other) => panic!("expected an upgrade command, got {other:?}"),
                Err(_) => None,
            }
        };
        assert_eq!(parsed(&[]), Some((false, false)));
        assert_eq!(parsed(&["--relaunch-agents"]), Some((true, false)));
        assert_eq!(parsed(&["--no-relaunch-agents"]), Some((false, true)));
        assert_eq!(parsed(&["--relaunch-agents", "--no-relaunch-agents"]), None);
    }

    #[test]
    fn shutdown_cli_policies_and_no_wait_results_preserve_acceptance_not_completion() {
        let cli = Cli::try_parse_from([
            "cagents",
            "daemon",
            "stop",
            "--require-empty",
            "--expected-generation",
            "9",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            TopCommand::Daemon {
                command: DaemonCommand::Stop {
                    require_empty: true,
                    expected_generation: Some(9),
                    confirm: None,
                    no_wait: false,
                }
            }
        ));
        assert!(
            Cli::try_parse_from(["cagents", "daemon", "stop", "--require-empty", "--confirm"])
                .is_err()
        );
        // A service unit has no terminal, so `--confirm` must also accept the
        // counted capability that replaces the prompt.
        assert_eq!(
            parsed_confirm(["cagents", "daemon", "stop", "--confirm", "{\"token\":1}"]),
            Some(Some("{\"token\":1}".to_owned()))
        );
        assert_eq!(
            parsed_confirm(["cagents", "daemon", "stop", "--confirm"]),
            Some(None)
        );
        assert_eq!(parsed_confirm(["cagents", "daemon", "stop"]), None);
        let cli = Cli::try_parse_from(["cagents", "daemon", "stop", "--no-wait"]).unwrap();
        assert!(matches!(
            cli.command,
            TopCommand::Daemon {
                command: DaemonCommand::Stop { no_wait: true, .. }
            }
        ));
        let output = shutdown_output(ShutdownOutcome::Accepted {
            live_terminals_before: 7,
            termination_requested: true,
        })
        .unwrap();
        assert_eq!(
            output.data,
            json!({ "outcome": "accepted", "live_terminals_before": 7, "termination_requested": true })
        );
        assert!(output.data.get("stopped").is_none());
        let error = shutdown_output(ShutdownOutcome::InventoryChanged { current_count: 1 })
            .err()
            .unwrap();
        assert_eq!(error.details.unwrap()["outcome"], "inventory_changed");
    }

    fn proof(session: &str, boot: &str, incarnation: &str) -> HostSessionProof {
        HostSessionProof {
            host_session_id: HostSessionId::new(session),
            boot_id: BootId::new(boot),
            host_incarnation: HostIncarnation::new(incarnation),
        }
    }

    fn connected_envelope(
        request_id: u64,
        envelope_proof: HostSessionProof,
        response_proof: HostSessionProof,
    ) -> ServerEnvelope {
        ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(request_id),
            proof: envelope_proof,
            message: ServerMessage::Response {
                response: ServerResponse::Connected {
                    proof: response_proof,
                    resumed: Vec::new(),
                },
            },
        }
    }

    /// `channel spawn` opens the project before creating the channel in it,
    /// mints the id itself, and reports the created channel under the
    /// `channel.spawn` envelope every automation keys on.
    ///
    /// The fixture is a real repository because the key is whatever `git`
    /// resolves, not the path the user named: a fixture that never ran `git`
    /// could not tell the two apart, which is how a key no window could match
    /// shipped.
    #[test]
    fn channel_spawn_opens_the_project_then_creates_the_channel_it_minted() {
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let peer_proof = proof("session", "boot", "incarnation");
        // No usable `git` means there is no key to derive and nothing this test
        // can assert. Every lane that runs it has one.
        let Some(checkout) = git_checkout() else {
            return;
        };
        let repository = checkout.path().to_path_buf();
        // The common Git directory, which is what a window stores for a project
        // and therefore what the channel has to be keyed on.
        let expected =
            cagents::workspace_model::canonical_repository(&repository.join(".git")).unwrap();
        let server_repository = expected.clone();
        // Derived the same way the CLI derives it, from the checkout the key's
        // Git directory belongs to.
        let expected_name = checkout
            .path()
            .file_name()
            .expect("the fixture checkout is named")
            .to_string_lossy()
            .into_owned();
        let server = thread::spawn(move || {
            let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            write_frame(
                &mut server_stream,
                &connected_envelope(1, peer_proof.clone(), peer_proof.clone()),
            )
            .unwrap();
            let opened: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert_eq!(
                opened.request,
                ClientRequest::EditWorkspaceModel {
                    edit: ModelEdit::OpenProject {
                        kind: Default::default(),
                        repository: server_repository.clone(),
                        // The checkout's name, never the key's own last
                        // component, which is `.git` and names nothing.
                        name: expected_name.clone(),
                    },
                },
                "the project a channel needs is opened first"
            );
            write_frame(
                &mut server_stream,
                &model_envelope(
                    opened.request_id,
                    peer_proof.clone(),
                    WorkspaceModel::default(),
                ),
            )
            .unwrap();
            let created: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            let ClientRequest::EditWorkspaceModel {
                edit:
                    ModelEdit::CreateChannel {
                        id,
                        repository: asked,
                        title,
                        ..
                    },
            } = created.request
            else {
                panic!("expected a channel creation, got {:?}", created.request);
            };
            assert_eq!(asked, server_repository);
            assert_eq!(title, "probe");
            let model = WorkspaceModel {
                project_order: Vec::new(),
                browser_agents: Vec::new(),
                navigation_orders: Vec::new(),
                identity: uuid::Uuid::new_v4(),
                sequence: 2,
                projects: Vec::new(),
                channels: vec![ModelChannel {
                    title_source: Default::default(),
                    id,
                    repository: server_repository,
                    title,
                    ordinal: 4,
                    checkout: None,
                    internal: false,
                    agent_title: None,
                }],
                closed_projects: Vec::new(),
                views: Vec::new(),
                agents: Vec::new(),
            };
            write_frame(
                &mut server_stream,
                &model_envelope(created.request_id, peer_proof, model),
            )
            .unwrap();
            id
        });
        let mut client = ControlClient::from_stream(client_stream).unwrap();
        // Through the real resolution, so the test proves the key the CLI sends
        // is the one `git` derives rather than the one the test hands it.
        let resolved = ChannelCommand::Spawn {
            repository: Some(repository),
            title: "probe".into(),
            checkout: None,
        }
        .resolved()
        .unwrap();
        let output = channel_output(&mut client, resolved).unwrap();
        let id = server.join().unwrap();
        assert_eq!(output.command, "channel.spawn");
        assert_eq!(output.data["channel"]["id"], json!(id.to_string()));
        assert_eq!(output.data["channel"]["ordinal"], json!(4));
        assert_eq!(output.data["sequence"], json!(2));
        assert_eq!(
            output.human,
            format!("{id}\t{}\tprobe", expected.display()),
            "one tab-separated line: id, repository, title"
        );
    }

    fn model_envelope(
        request_id: u64,
        envelope_proof: HostSessionProof,
        model: WorkspaceModel,
    ) -> ServerEnvelope {
        ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(request_id),
            proof: envelope_proof,
            message: ServerMessage::Response {
                response: ServerResponse::WorkspaceModel { model },
            },
        }
    }

    /// A real repository, because every key here is whatever `git` resolves
    /// rather than the path the test names. `None` when there is no usable
    /// `git`, so the suite skips instead of failing on a machine without one.
    fn git_checkout() -> Option<tempfile::TempDir> {
        let checkout = tempfile::tempdir().unwrap();
        let initialized = Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(checkout.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        initialized
            .is_ok_and(|status| status.success())
            .then_some(checkout)
    }

    fn git(checkout: &Path, arguments: &[&str]) {
        let status = Command::new("git")
            .args(arguments)
            .current_dir(checkout)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_AUTHOR_NAME", "Cagents")
            .env("GIT_AUTHOR_EMAIL", "cagents@example.invalid")
            .env("GIT_COMMITTER_NAME", "Cagents")
            .env("GIT_COMMITTER_EMAIL", "cagents@example.invalid")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("git runs");
        assert!(status.success(), "git {arguments:?}");
    }

    /// The project a shell opens is the project a window opens, from wherever
    /// the shell happened to be standing.
    ///
    /// A linked worktree is the case that discriminates: its own Git directory
    /// is `<common>/worktrees/<name>`, so keying on that would give one
    /// checkout one project per worktree the user ever ran the verb from, and
    /// the sidebar would fill with duplicates of the same repository.
    #[test]
    fn project_open_keys_one_project_from_every_worktree_of_one_checkout() {
        let Some(checkout) = git_checkout() else {
            return;
        };
        std::fs::write(checkout.path().join("file"), b"one\n").unwrap();
        git(checkout.path(), &["add", "-A"]);
        git(checkout.path(), &["commit", "--quiet", "-m", "initial"]);
        let linked = checkout.path().join("linked");
        git(
            checkout.path(),
            &["worktree", "add", "-b", "linked", linked.to_str().unwrap()],
        );

        let key = |path: &Path| {
            let ResolvedProject::Open { repository, .. } = ProjectCommand::Open {
                path: Some(path.to_path_buf()),
            }
            .resolved()
            .unwrap_or_else(|error| panic!("{} resolves: {}", path.display(), error.message)) else {
                panic!("`project open` resolves to an open");
            };
            repository
        };

        let expected = canonical_repository(&checkout.path().join(".git")).unwrap();
        assert_eq!(key(checkout.path()), expected);
        assert_eq!(
            key(&linked),
            expected,
            "a linked worktree is the same project as the checkout it belongs to"
        );
    }

    #[test]
    fn project_and_channel_open_name_a_separate_git_directory_from_its_checkout() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let primary = root.join("primary");
        let metadata = root.join("metadata");
        let linked = root.join("linked");
        git(
            &root,
            &[
                "init",
                "--template=",
                "--separate-git-dir",
                "metadata",
                "primary",
            ],
        );
        git(&primary, &["commit", "--allow-empty", "-m", "initial"]);
        git(&primary, &["worktree", "add", "--detach", "../linked"]);

        let ResolvedProject::Open {
            repository, name, ..
        } = (ProjectCommand::Open {
            path: Some(primary.clone()),
        })
        .resolved()
        .unwrap()
        else {
            panic!("expected a project open");
        };
        assert_eq!(repository, metadata);
        assert_eq!(name, "primary");

        let mut model = model_with_channels(&metadata, &[]);
        model.projects[0].name = name;
        let ResolvedChannel::Spawn {
            repository, name, ..
        } = (ChannelCommand::Spawn {
            repository: None,
            title: "Work".into(),
            checkout: Some(linked.clone()),
        })
        .resolved_with_model(Some(&model))
        .unwrap()
        else {
            panic!("expected a channel spawn");
        };
        assert_eq!(repository, metadata);
        assert_eq!(name, "primary");

        git(&primary, &["config", "core.worktree", "../primary"]);
        let (_, name) = resolve_named_project(Some(linked), None).unwrap();
        assert_eq!(name, "primary");
    }

    /// Both argument errors are settled by the argument alone, so they answer
    /// without a daemon: starting one for a command that cannot succeed leaves
    /// a process behind that the user never asked for and did not get a result
    /// from. `ResolvedProject` is the proof this ordering cannot drift -
    /// `project_output` takes nothing else, and only `resolved` makes one.
    #[test]
    fn open_folder_identity_survives_git_initialization_for_projects_and_channels() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let mut model = WorkspaceModel::default();
        model.projects.push(ModelProject {
            kind: cagents::model::ProjectKind::Folder,
            repository: root.clone(),
            name: "Folder".into(),
            ordinal: 0,
        });
        // Broken metadata deliberately proves the existing key is consulted
        // before attempting Git rediscovery, not only corrected afterwards.
        std::fs::create_dir(root.join(".git")).unwrap();
        std::fs::write(root.join(".git/HEAD"), "invalid ref\n").unwrap();
        let ResolvedProject::Open { repository, .. } = (ProjectCommand::Open {
            path: Some(root.clone()),
        })
        .resolved_with_model(Some(&model))
        .unwrap() else {
            panic!("expected open");
        };
        assert_eq!(repository, root);
        assert_eq!(
            resolve_project_location(Some(root.clone()), Some(&model))
                .unwrap()
                .kind,
            cagents::model::ProjectKind::Folder
        );
        let ResolvedChannel::Spawn { repository, .. } = (ChannelCommand::Spawn {
            repository: Some(root.clone()),
            title: "Work".into(),
            checkout: None,
        })
        .resolved_with_model(Some(&model))
        .unwrap() else {
            panic!("expected channel");
        };
        assert_eq!(repository, root);
        model.projects.clear();
        assert!(resolve_repository(Some(root), Some(&model)).is_err());
    }

    #[test]
    fn project_resolution_rejects_files_and_accepts_plain_folders() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("file");
        std::fs::write(&file, b"not a directory\n").unwrap();

        let Err(error) = (ProjectCommand::Open {
            path: Some(file.clone()),
        })
        .resolved() else {
            panic!("a file is not a repository");
        };
        assert_eq!(error.kind, "repository");
        assert_eq!(
            error.message,
            format!(
                "`{}` is not a directory",
                std::fs::canonicalize(&file).unwrap().display()
            )
        );

        if Command::new("git").arg("--version").output().is_err() {
            return;
        }
        let ResolvedProject::Close { repository, .. } = (ProjectCommand::Close {
            path: Some(directory.path().to_path_buf()),
            yes: true,
        })
        .resolved()
        .unwrap() else {
            panic!("expected a resolved close");
        };
        assert_eq!(repository, directory.path().canonicalize().unwrap());
    }

    /// `project open` is the upsert a window publishes, with the key `git`
    /// resolves and the name the checkout carries, and it reports the project
    /// the registry ended up holding - including the rank, which only the
    /// registry knows.
    #[test]
    fn project_open_publishes_the_upsert_a_window_would_and_reports_the_row() {
        let Some(checkout) = git_checkout() else {
            return;
        };
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let peer_proof = proof("session", "boot", "incarnation");
        let expected = canonical_repository(&checkout.path().join(".git")).unwrap();
        let name = checkout
            .path()
            .file_name()
            .expect("the fixture checkout is named")
            .to_string_lossy()
            .into_owned();
        let served = expected.clone();
        let served_name = name.clone();
        let server = thread::spawn(move || {
            let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            write_frame(
                &mut server_stream,
                &connected_envelope(1, peer_proof.clone(), peer_proof.clone()),
            )
            .unwrap();
            let opened: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert_eq!(
                opened.request,
                ClientRequest::EditWorkspaceModel {
                    edit: ModelEdit::ReopenProject {
                        kind: Default::default(),
                        repository: served.clone(),
                        // The checkout's name, never the key's own last
                        // component, which is `.git` and names nothing.
                        name: served_name.clone(),
                    },
                },
                "the CLI opens a project exactly as a window publishes one"
            );
            let model = WorkspaceModel {
                project_order: Vec::new(),
                browser_agents: Vec::new(),
                navigation_orders: Vec::new(),
                identity: uuid::Uuid::new_v4(),
                sequence: 4,
                projects: vec![ModelProject {
                    kind: Default::default(),
                    repository: served,
                    name: served_name,
                    ordinal: 2,
                }],
                channels: Vec::new(),
                closed_projects: Vec::new(),
                views: Vec::new(),
                agents: Vec::new(),
            };
            write_frame(
                &mut server_stream,
                &model_envelope(opened.request_id, peer_proof, model),
            )
            .unwrap();
        });
        let mut client = ControlClient::from_stream(client_stream).unwrap();
        let resolved = ProjectCommand::Open {
            path: Some(checkout.path().to_path_buf()),
        }
        .resolved()
        .unwrap();
        let output = project_output(&mut client, resolved).unwrap();
        server.join().unwrap();
        assert_eq!(output.command, "project.open");
        assert_eq!(output.data["project"]["ordinal"], json!(2));
        assert_eq!(output.data["sequence"], json!(4));
        assert_eq!(
            output.human,
            format!("{}\t{name}", expected.display()),
            "one tab-separated line: repository, name"
        );
    }

    /// A listing is of the registry, which records no source: a project a
    /// window opened and one a shell opened are the same row, listed in the
    /// order every sidebar shows: the arranged projects first, then the rest
    /// by path.
    #[test]
    fn project_list_answers_in_sidebar_order_and_tells_no_source_apart() {
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let peer_proof = proof("session", "boot", "incarnation");
        let project = |repository: &str, name: &str, ordinal| ModelProject {
            kind: Default::default(),
            repository: PathBuf::from(repository),
            name: name.into(),
            ordinal,
        };
        let window_opened = project("/window/.git", "window", 1);
        let cli_opened = project("/shell/.git", "shell", 2);
        let newest = project("/alpha/.git", "alpha", 3);
        let served = vec![window_opened.clone(), cli_opened.clone(), newest.clone()];
        let server = thread::spawn(move || {
            let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            write_frame(
                &mut server_stream,
                &connected_envelope(1, peer_proof.clone(), peer_proof.clone()),
            )
            .unwrap();
            let listed: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert_eq!(listed.request, ClientRequest::ReadWorkspaceModel);
            let model = WorkspaceModel {
                navigation_orders: Vec::new(),
                identity: uuid::Uuid::new_v4(),
                sequence: 7,
                projects: served,
                channels: Vec::new(),
                closed_projects: Vec::new(),
                views: Vec::new(),
                agents: Vec::new(),
                project_order: vec![PathBuf::from("/window/.git")],
                browser_agents: Vec::new(),
            };
            write_frame(
                &mut server_stream,
                &model_envelope(listed.request_id, peer_proof, model),
            )
            .unwrap();
        });
        let mut client = ControlClient::from_stream(client_stream).unwrap();
        let output = project_output(&mut client, ProjectCommand::List.resolved().unwrap()).unwrap();
        server.join().unwrap();
        assert_eq!(output.command, "project.list");
        assert_eq!(
            output.human, "/window/.git\twindow\n/alpha/.git\talpha\n/shell/.git\tshell",
            "the arranged project, then the rest by path, one tab-separated line each, whoever \
             opened them"
        );
        assert_eq!(
            output.data["projects"],
            json!([window_opened, newest, cli_opened])
        );
    }

    /// Closing a project deletes every channel in it, in every window, and the
    /// shell it was asked from has no sidebar to see them in. So a project that
    /// still holds channels is refused until `--yes`, the refusal names them,
    /// and no edit is sent - the daemon never hears about a close the user did
    /// not confirm.
    #[test]
    fn project_close_refuses_to_take_channels_with_it_unconfirmed() {
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let peer_proof = proof("session", "boot", "incarnation");
        let repository = PathBuf::from("/repo/.git");
        let doomed = ChannelId::new();
        let served = model_with_channels(&repository, &[(doomed, "review", 3)]);
        let server = thread::spawn(move || {
            let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            write_frame(
                &mut server_stream,
                &connected_envelope(1, peer_proof.clone(), peer_proof.clone()),
            )
            .unwrap();
            let read: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert_eq!(read.request, ClientRequest::ReadWorkspaceModel);
            write_frame(
                &mut server_stream,
                &model_envelope(read.request_id, peer_proof, served),
            )
            .unwrap();
            // Nothing else may arrive: the client drops the connection without
            // ever sending an edit.
            read_frame::<ClientEnvelope>(&mut server_stream).unwrap()
        });
        let mut client = ControlClient::from_stream(client_stream).unwrap();
        let Err(error) = project_output(
            &mut client,
            ResolvedProject::Close {
                repository,
                confirmed: false,
            },
        ) else {
            panic!("an unconfirmed close of a project with channels is refused");
        };
        drop(client);
        assert_eq!(
            server.join().unwrap(),
            None,
            "a refused close sends the daemon no edit at all"
        );
        assert_eq!(error.kind, "confirmation");
        assert!(
            error.message.contains(&doomed.to_string()),
            "the refusal names the channels rather than counting them: {}",
            error.message
        );
        assert_eq!(error.details.unwrap()["channels"][0]["title"], "review");
    }

    /// Confirmed, the close reports exactly what it removed: the project and
    /// every channel that went with it, in the spellings `project list` and
    /// `channel list` print. The registry's answer cannot say - the cascade has
    /// already taken them - so the report is read first.
    #[test]
    fn a_confirmed_project_close_reports_the_channels_it_took() {
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let peer_proof = proof("session", "boot", "incarnation");
        let repository = PathBuf::from("/repo/.git");
        let older = ChannelId::new();
        let newer = ChannelId::new();
        let served = model_with_channels(&repository, &[(older, "older", 1), (newer, "newer", 5)]);
        let closed = repository.clone();
        let server = thread::spawn(move || {
            let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            write_frame(
                &mut server_stream,
                &connected_envelope(1, peer_proof.clone(), peer_proof.clone()),
            )
            .unwrap();
            let read: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            write_frame(
                &mut server_stream,
                &model_envelope(read.request_id, peer_proof.clone(), served),
            )
            .unwrap();
            let edit: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert_eq!(
                edit.request,
                ClientRequest::EditWorkspaceModel {
                    edit: ModelEdit::CloseConfirmedProject {
                        repository: closed.clone(),
                        channels: [older, newer].into(),
                    },
                },
                "the close carries exactly the channels it will report"
            );
            // What the registry is left with: the project and its channels are
            // gone together, through the store's own cascade.
            write_frame(
                &mut server_stream,
                &model_envelope(
                    edit.request_id,
                    peer_proof,
                    WorkspaceModel {
                        project_order: Vec::new(),
                        browser_agents: Vec::new(),
                        navigation_orders: Vec::new(),
                        identity: uuid::Uuid::new_v4(),
                        sequence: 9,
                        projects: Vec::new(),
                        channels: Vec::new(),
                        closed_projects: Vec::new(),
                        views: Vec::new(),
                        agents: Vec::new(),
                    },
                ),
            )
            .unwrap();
        });
        let mut client = ControlClient::from_stream(client_stream).unwrap();
        let output = project_output(
            &mut client,
            ResolvedProject::Close {
                repository: repository.clone(),
                confirmed: true,
            },
        )
        .unwrap();
        server.join().unwrap();
        assert_eq!(output.command, "project.close");
        assert_eq!(output.data["closed"], json!(true));
        assert_eq!(
            output.human,
            format!("/repo/.git\trepo\n{newer}\t/repo/.git\tnewer\n{older}\t/repo/.git\tolder"),
            "the project's line, then every channel it took, newest first"
        );
        let channels = output.data["channels"].as_array().unwrap();
        assert_eq!(
            channels
                .iter()
                .map(|channel| channel["id"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>(),
            vec![newer.to_string(), older.to_string()],
            "and names them under the field name `channel list` uses"
        );
    }

    /// Another window can create a channel between the read `project close`
    /// confirms and the close itself. The daemon refuses a close whose channels
    /// changed; the CLI reads the project again, then either refuses and names
    /// the new channel, or with `--yes` closes again and reports it.
    #[test]
    fn a_channel_created_during_project_close_is_never_taken_unreported() {
        for confirmed in [false, true] {
            let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
            let peer_proof = proof("session", "boot", "incarnation");
            let repository = PathBuf::from("/repo/.git");
            let late = ChannelId::new();
            let empty = model_with_channels(&repository, &[]);
            let raced = model_with_channels(&repository, &[(late, "late", 2)]);
            let closed = repository.clone();
            let server = thread::spawn(move || {
                let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                write_frame(
                    &mut server_stream,
                    &connected_envelope(1, peer_proof.clone(), peer_proof.clone()),
                )
                .unwrap();
                let read: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                assert_eq!(read.request, ClientRequest::ReadWorkspaceModel);
                write_frame(
                    &mut server_stream,
                    &model_envelope(read.request_id, peer_proof.clone(), empty.clone()),
                )
                .unwrap();
                let edit: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                assert_eq!(
                    edit.request,
                    ClientRequest::EditWorkspaceModel {
                        edit: ModelEdit::CloseConfirmedProject {
                            repository: closed.clone(),
                            channels: Default::default(),
                        },
                    },
                    "an empty project is closed only while it is still empty"
                );
                // The window's channel landed first, so the registry refuses.
                write_frame(
                    &mut server_stream,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: Some(edit.request_id),
                        proof: peer_proof.clone(),
                        message: ServerMessage::Error(cagents::terminal_ipc::ProtocolError::new(
                            ProtocolErrorCode::ViewConflict,
                            "The project's channels changed since they were confirmed",
                            true,
                        )),
                    },
                )
                .unwrap();
                let read: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                assert_eq!(read.request, ClientRequest::ReadWorkspaceModel);
                write_frame(
                    &mut server_stream,
                    &model_envelope(read.request_id, peer_proof.clone(), raced),
                )
                .unwrap();
                if confirmed {
                    let edit: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                    assert_eq!(
                        edit.request,
                        ClientRequest::EditWorkspaceModel {
                            edit: ModelEdit::CloseConfirmedProject {
                                repository: closed,
                                channels: [late].into(),
                            },
                        },
                    );
                    write_frame(
                        &mut server_stream,
                        &model_envelope(edit.request_id, peer_proof, WorkspaceModel::default()),
                    )
                    .unwrap();
                }
                read_frame::<ClientEnvelope>(&mut server_stream).unwrap()
            });
            let mut client = ControlClient::from_stream(client_stream).unwrap();
            let result = project_output(
                &mut client,
                ResolvedProject::Close {
                    repository: repository.clone(),
                    confirmed,
                },
            );
            drop(client);
            assert_eq!(server.join().unwrap(), None, "nothing else is sent");
            if confirmed {
                let output = result.unwrap();
                assert_eq!(
                    output.human,
                    format!("/repo/.git\trepo\n{late}\t/repo/.git\tlate"),
                    "the report names the channel the close actually took"
                );
            } else {
                let Err(error) = result else {
                    panic!("a channel nobody confirmed is not closed");
                };
                assert_eq!(error.kind, "confirmation");
                assert!(
                    error.message.contains(&late.to_string()),
                    "{}",
                    error.message
                );
            }
        }
    }

    /// A project whose channels keep changing is not chased forever: after the
    /// third refused close the command fails, having closed nothing.
    #[test]
    fn a_project_close_gives_up_while_its_channels_keep_changing() {
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let peer_proof = proof("session", "boot", "incarnation");
        let repository = PathBuf::from("/repo/.git");
        let empty = model_with_channels(&repository, &[]);
        let server = thread::spawn(move || {
            let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            write_frame(
                &mut server_stream,
                &connected_envelope(1, peer_proof.clone(), peer_proof.clone()),
            )
            .unwrap();
            for _ in 0..3 {
                let read: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                assert_eq!(read.request, ClientRequest::ReadWorkspaceModel);
                write_frame(
                    &mut server_stream,
                    &model_envelope(read.request_id, peer_proof.clone(), empty.clone()),
                )
                .unwrap();
                let edit: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                assert!(matches!(
                    edit.request,
                    ClientRequest::EditWorkspaceModel {
                        edit: ModelEdit::CloseConfirmedProject { .. }
                    }
                ));
                write_frame(
                    &mut server_stream,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: Some(edit.request_id),
                        proof: peer_proof.clone(),
                        message: ServerMessage::Error(cagents::terminal_ipc::ProtocolError::new(
                            ProtocolErrorCode::ViewConflict,
                            "The project's channels changed since they were confirmed",
                            true,
                        )),
                    },
                )
                .unwrap();
            }
            read_frame::<ClientEnvelope>(&mut server_stream).unwrap()
        });
        let mut client = ControlClient::from_stream(client_stream).unwrap();
        let result = project_output(
            &mut client,
            ResolvedProject::Close {
                repository,
                confirmed: true,
            },
        );
        drop(client);
        assert_eq!(server.join().unwrap(), None, "three attempts, then none");
        let Err(error) = result else {
            panic!("a close that never held is not reported as done");
        };
        assert_eq!(
            error.details.unwrap(),
            json!({"code": ProtocolErrorCode::ViewConflict, "retryable": true})
        );
    }

    /// A project whose checkout was removed is still closed, and its channels
    /// still listed, by the key `project list` printed for it, or by the
    /// checkout directory that held its `.git`. Nothing on disk has to exist.
    #[test]
    fn a_removed_checkout_is_named_by_its_registered_key() {
        let directory = tempfile::tempdir().unwrap();
        let checkout = directory.path().canonicalize().unwrap().join("removed");
        let repository = checkout.join(".git");
        let folder = directory
            .path()
            .canonicalize()
            .unwrap()
            .join("removed-folder");
        let mut model = model_with_channels(&repository, &[]);
        model.projects.push(ModelProject {
            kind: cagents::model::ProjectKind::Folder,
            repository: folder.clone(),
            name: "removed-folder".into(),
            ordinal: 2,
        });
        for (named, expected) in [
            (repository.clone(), &repository),
            // `project list` output pasted with a trailing slash still names
            // the row, and the registry's own spelling is what is sent.
            (
                PathBuf::from(format!("{}/", repository.display())),
                &repository,
            ),
            (checkout.clone(), &repository),
            (checkout.join("../removed"), &repository),
            (folder.clone(), &folder),
        ] {
            let ResolvedProject::Close { repository, .. } = (ProjectCommand::Close {
                path: Some(named.clone()),
                yes: false,
            })
            .resolved_with_model(Some(&model))
            .unwrap_or_else(|error| panic!("{}: {}", named.display(), error.message)) else {
                panic!("expected a resolved close");
            };
            assert_eq!(&repository, expected, "{}", named.display());
            assert_eq!(repository.as_os_str(), expected.as_os_str());
            let ResolvedChannel::List {
                repository: Some(repository),
                ..
            } = (ChannelCommand::List {
                repository: Some(named.clone()),
                limit: None,
            })
            .resolved_with_model(Some(&model))
            .unwrap()
            else {
                panic!("expected a filtered channel list");
            };
            assert_eq!(&repository, expected);
        }
        // A path the registry does not hold is still discovered, and a missing
        // one is still refused as one.
        let Err(error) = (ProjectCommand::Close {
            path: Some(directory.path().join("never-registered")),
            yes: true,
        })
        .resolved_with_model(Some(&model)) else {
            panic!("an unknown missing path names no project");
        };
        assert_eq!(error.kind, "repository");
    }

    #[test]
    fn project_close_resolves_a_stored_alias_before_its_symlink_target() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let stored = root.join("old");
        let target = root.join("other");
        std::fs::create_dir(&target).unwrap();
        std::os::unix::fs::symlink(&target, &stored).unwrap();
        let mut model = model_with_channels(&stored, &[]);
        model
            .projects
            .extend(model_with_channels(&target, &[]).projects);

        for (path, was_closed) in [(&stored, false), (&target, false), (&stored, true)] {
            if was_closed {
                model
                    .projects
                    .retain(|project| project.repository != stored);
                model.closed_projects.push(stored.clone());
            }
            let ResolvedProject::Close { repository, .. } = (ProjectCommand::Close {
                path: Some(path.clone()),
                yes: true,
            })
            .resolved_with_model(Some(&model))
            .unwrap() else {
                panic!("expected a resolved close");
            };
            assert_eq!(repository.as_os_str(), path.as_os_str());
        }
    }

    #[test]
    fn project_close_and_channel_list_can_name_a_missing_linked_checkout() {
        let (Some(left_checkout), Some(right_checkout)) = (git_checkout(), git_checkout()) else {
            return;
        };
        let left = left_checkout.path().canonicalize().unwrap();
        let right = right_checkout.path().canonicalize().unwrap();
        let mut model = WorkspaceModel::default();
        for repository in [&left, &right] {
            git(repository, &["commit", "--allow-empty", "-m", "initial"]);
            let linked = repository.join("removed");
            git(
                repository,
                &["worktree", "add", "--detach", linked.to_str().unwrap()],
            );
            std::fs::remove_dir_all(&linked).unwrap();
            model.projects.push(ModelProject {
                repository: repository.join(".git"),
                kind: cagents::model::ProjectKind::Git,
                name: "Repository".into(),
                ordinal: 1,
            });
        }
        let child = right.join("child");
        std::fs::create_dir(&child).unwrap();
        std::os::unix::fs::symlink(child, left.join("link")).unwrap();
        let named = left.join("link/../removed");
        let key = right.join(".git");

        let ResolvedProject::Close { repository, .. } = (ProjectCommand::Close {
            path: Some(named.clone()),
            yes: true,
        })
        .resolved_with_model(Some(&model))
        .unwrap() else {
            panic!("expected a resolved close");
        };
        assert_eq!(repository, key);
        let ResolvedChannel::List { repository, .. } = (ChannelCommand::List {
            repository: Some(named.clone()),
            limit: None,
        })
        .resolved_with_model(Some(&model))
        .unwrap() else {
            panic!("expected a filtered channel list");
        };
        assert_eq!(repository, Some(key));
        git(&right, &["worktree", "prune", "--expire", "now"]);
        assert!(resolve_registered_repository(Some(named), Some(&model)).is_err());
    }

    #[test]
    fn channel_list_reports_invalid_filters_without_starting_a_daemon() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("file");
        std::fs::write(&file, "").unwrap();

        for path in [
            file.clone(),
            file.join(".git"),
            directory.path().join("missing"),
        ] {
            let error = execute_channel_with(
                ChannelCommand::List {
                    repository: Some(path),
                    limit: None,
                },
                |mutation, existing_only| {
                    assert!(!mutation);
                    assert!(existing_only);
                    Err(AppError::new("daemon_not_running", "daemon absent"))
                },
            )
            .err()
            .unwrap();
            assert_eq!(error.kind, "repository");
        }
    }

    #[test]
    fn channel_list_reads_stored_keys_after_a_checkout_becomes_a_file() {
        let directory = tempfile::tempdir().unwrap();
        let checkout = directory.path().canonicalize().unwrap().join("checkout");
        std::fs::write(&checkout, "").unwrap();

        for repository in [checkout.clone(), checkout.join(".git")] {
            let id = ChannelId::new();
            let model = model_with_channels(&repository, &[(id, "review", 1)]);
            let expected = json!(model.channels);
            let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
            let peer_proof = proof("session", "boot", "incarnation");
            let server = thread::spawn(move || {
                let hello: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                write_frame(
                    &mut server_stream,
                    &connected_envelope(hello.request_id, peer_proof.clone(), peer_proof.clone()),
                )
                .unwrap();
                for _ in 0..2 {
                    let read: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                    assert_eq!(read.request, ClientRequest::ReadWorkspaceModel);
                    write_frame(
                        &mut server_stream,
                        &model_envelope(read.request_id, peer_proof.clone(), model.clone()),
                    )
                    .unwrap();
                }
            });
            let output = execute_channel_with(
                ChannelCommand::List {
                    repository: Some(repository),
                    limit: None,
                },
                |mutation, existing_only| {
                    assert!(!mutation);
                    assert!(existing_only);
                    ControlClient::from_stream(client_stream).map_err(protocol_error)
                },
            )
            .unwrap();
            server.join().unwrap();
            assert_eq!(output.data["channels"], expected);
        }
    }

    /// A `..` after a symbolic link in a path that exists climbs out of the
    /// link's target, as the filesystem resolves it, so the registered project
    /// the folded spelling would name is not the one closed.
    #[test]
    fn an_existing_path_through_a_link_names_the_project_it_resolves_to() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("real/target")).unwrap();
        std::fs::create_dir_all(root.join("real/sibling")).unwrap();
        std::os::unix::fs::symlink(root.join("real/target"), root.join("link")).unwrap();
        let mut model = model_with_channels(&root.join("unrelated/.git"), &[]);
        // `folded` is what `link/../sibling` would name if its `..` were
        // folded lexically; `resolved` is the directory it names.
        let folded = root.join("sibling");
        let resolved = root.join("real/sibling");
        for (ordinal, repository) in [(2, &folded), (3, &resolved)] {
            model.projects.push(ModelProject {
                kind: cagents::model::ProjectKind::Folder,
                repository: repository.clone(),
                name: "sibling".into(),
                ordinal,
            });
        }
        let named = root.join("link/../sibling");
        let ResolvedProject::Close { repository, .. } = (ProjectCommand::Close {
            path: Some(named.clone()),
            yes: false,
        })
        .resolved_with_model(Some(&model))
        .unwrap_or_else(|error| panic!("{}: {}", named.display(), error.message)) else {
            panic!("expected a resolved close");
        };
        assert_eq!(repository, resolved, "{}", named.display());
    }

    /// A registry holding one project and the channels named in it.
    fn model_with_channels(
        repository: &Path,
        channels: &[(ChannelId, &str, u32)],
    ) -> WorkspaceModel {
        WorkspaceModel {
            project_order: Vec::new(),
            browser_agents: Vec::new(),
            navigation_orders: Vec::new(),
            identity: uuid::Uuid::new_v4(),
            sequence: 8,
            projects: vec![ModelProject {
                kind: Default::default(),
                repository: repository.to_path_buf(),
                name: repository_display_name(repository, None),
                ordinal: 1,
            }],
            channels: channels
                .iter()
                .map(|(id, title, ordinal)| ModelChannel {
                    title_source: Default::default(),
                    id: *id,
                    repository: repository.to_path_buf(),
                    title: (*title).to_owned(),
                    ordinal: *ordinal,
                    checkout: None,
                    internal: false,
                    agent_title: None,
                })
                .collect(),
            closed_projects: Vec::new(),
            views: Vec::new(),
            agents: Vec::new(),
        }
    }

    /// A launch recipe carrying a credential in its environment.
    fn credential_recipe(program: &str) -> cagents::model::LaunchRecipe {
        cagents::model::LaunchRecipe {
            program: program.into(),
            arguments: vec!["--model".into(), "haiku".into()],
            working_directory: "/repo".into(),
            environment: [("PROVIDER_TOKEN".into(), "ENVIRONMENT_SECRET_VALUE".into())].into(),
            unset_environment: ["CLAUDE_CONFIG_DIR".into()].into(),
        }
    }

    /// An open agent whose chat, its terminal and its console each carry a
    /// recipe with a credential, as the daemon's replies hold them.
    pub(super) fn agent_with_credentials() -> cagents::agent_execution::Agent {
        use cagents::model::{TerminalContinuity, TerminalId, TerminalSession};
        let terminal = |program: &str| TerminalSession {
            id: TerminalId::new(),
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            launch: credential_recipe(program),
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::RelaunchAvailable {
                recipe: credential_recipe(program),
                last_exit: None,
            },
        };
        let mut agent =
            cagents::agent_execution::Agent::fixture_placed_in(cagents::model::ChannelId::new());
        agent.session = Some(cagents::agent_execution::HostedSession::Chat(
            cagents::chat::Session {
                id: TerminalId::new(),
                launch: cagents::chat::Launch {
                    provider: cagents::agent::Provider::Claude,
                    recipe: credential_recipe("claude"),
                    session_id: None,
                    draft_model: None,
                },
                proof: None,
                terminal: Some(Box::new(terminal("claude"))),
                owned_codex_listener: None,
                native_continuity: Default::default(),
            },
        ));
        agent.console = Some(terminal("cagents"));
        agent
    }

    #[test]
    fn json_output_names_no_launch_environment_values() {
        let agent = agent_with_credentials();
        let mut data = serde_json::json!({
            "agent": agent,
            "agents": [{"agent": agent, "state": "Running"}],
        });
        assert!(data.to_string().contains("ENVIRONMENT_SECRET_VALUE"));
        super::withhold_launch_environments(&mut data);
        let printed = data.to_string();
        assert!(!printed.contains("ENVIRONMENT_SECRET_VALUE"), "{printed}");
        assert!(!printed.contains("\"environment\""), "{printed}");
        // Everything else about each launch is still stated.
        assert!(printed.contains("CLAUDE_CONFIG_DIR"), "{printed}");
        let chat = &data["agent"]["session"]["Chat"];
        assert_eq!(chat["launch"]["recipe"]["program"], "claude");
        assert_eq!(chat["terminal"]["launch"]["arguments"][1], "haiku");
        assert_eq!(
            data["agents"][0]["agent"]["console"]["launch"]["program"],
            "cagents"
        );
    }

    /// The filter recognizes a recipe by the fields `LaunchRecipe`
    /// serializes, so a renamed field must be renamed there too.
    #[test]
    fn launch_recipe_fields_identify_a_serialized_recipe() {
        let recipe = serde_json::to_value(credential_recipe("claude")).unwrap();
        let mut fields = recipe.as_object().unwrap().keys().collect::<Vec<_>>();
        fields.retain(|field| *field != "unset_environment");
        fields.sort_unstable();
        let mut expected = super::LAUNCH_RECIPE_FIELDS.to_vec();
        expected.sort_unstable();
        assert_eq!(fields, expected.iter().collect::<Vec<_>>());
    }
}
