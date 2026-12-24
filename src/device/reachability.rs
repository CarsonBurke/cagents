//! Outcomes of contacting a device, and the recovery the carrier can offer.

use std::{fmt, io};

use serde::{Deserialize, Serialize};

#[cfg(feature = "ui")]
use super::ssh_diagnostics::network_failure;
use super::ssh_diagnostics::ssh_remedy;
use super::{Device, Reached, answer_wait, ssh_command_hint};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionPath {
    Direct,
    Relayed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionDiagnostics {
    pub path: ConnectionPath,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rtt_ms: Option<u64>,
}

impl fmt::Display for ConnectionDiagnostics {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self.path {
            ConnectionPath::Direct => "direct",
            ConnectionPath::Relayed => "relayed",
        })?;
        if let Some(rtt) = self.rtt_ms {
            write!(f, ", {rtt} ms")?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reachability {
    Unreachable,
    Unresponsive,
}

impl Reachability {
    pub fn error_kind(self) -> &'static str {
        match self {
            Self::Unreachable => "device_unreachable",
            Self::Unresponsive => "device_unresponsive",
        }
    }

    pub fn from_error_kind(kind: &str) -> Option<Self> {
        [Self::Unreachable, Self::Unresponsive]
            .into_iter()
            .find(|reachability| reachability.error_kind() == kind)
    }

    /// Compatibility with older launchers that only pass back SSH text.
    pub fn from_legacy_message(device: &str, message: &str) -> Option<Self> {
        let message = message.strip_prefix("cagents: ").unwrap_or(message);
        let detail = message.strip_prefix(device)?;
        if detail.starts_with(SSH_UNREACHABLE) {
            Some(Self::Unreachable)
        } else if detail.starts_with(SSH_UNRESPONSIVE) {
            Some(Self::Unresponsive)
        } else {
            None
        }
    }
}

/// Whether `message`, with which a device couldn't be reached, says the
/// network didn't get there, as while it sleeps. Trying again later can help
/// then; a refused login it would only repeat.
#[cfg(feature = "ui")]
pub fn may_be_asleep(reachability: Option<Reachability>, message: &str) -> bool {
    reachability == Some(Reachability::Unreachable)
        && (network_failure(message)
            || message.contains(&UnreachableReason::TimedOut.to_string())
            || message.contains(&UnreachableReason::PeerOffline.to_string()))
}

/// Whether `message`, with which a device that was just found awake couldn't
/// be used, fits one still getting ready: its SSH server hung up before any
/// login, or nothing there answered yet.
#[cfg(feature = "ui")]
pub fn may_be_waking(reachability: Option<Reachability>, message: &str) -> bool {
    const HUNG_UP: [&str; 5] = [
        "Connection closed by",
        "Connection reset by",
        "kex_exchange_identification",
        "ssh_exchange_identification",
        "banner exchange",
    ];
    match reachability {
        Some(Reachability::Unresponsive) => true,
        Some(Reachability::Unreachable) => HUNG_UP.iter().any(|hung_up| message.contains(hung_up)),
        None => false,
    }
}

pub fn reachability_kind(error: &io::Error) -> Option<Reachability> {
    if unreachable(error).is_some() {
        Some(Reachability::Unreachable)
    } else if unresponsive(error).is_some() {
        Some(Reachability::Unresponsive)
    } else {
        startup_failure(error).map(|error| error.reachability)
    }
}

/// The reachability metadata attached to a child window's startup error.
#[derive(Debug, Serialize, Deserialize)]
pub struct StartupFailure {
    pub reachability: Reachability,
    pub device: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection: Option<ConnectionDiagnostics>,
    pub message: String,
}

impl StartupFailure {
    #[cfg(feature = "ui")]
    pub(crate) fn from_error(
        error: &(dyn std::error::Error + 'static),
        message: &str,
    ) -> Option<Self> {
        let error = error.downcast_ref::<io::Error>()?;
        let (reachability, device, recovery, connection) = if let Some(error) = unreachable(error) {
            (
                Reachability::Unreachable,
                &error.device,
                &error.recovery,
                error.connection,
            )
        } else if let Some(error) = unresponsive(error) {
            (
                Reachability::Unresponsive,
                &error.device,
                &error.recovery,
                error.connection,
            )
        } else {
            return None;
        };
        Some(Self {
            reachability,
            device: device.clone(),
            host: recovery.ssh_host().map(str::to_owned),
            connection,
            message: message.replace('\n', " "),
        })
    }
}

pub fn startup_failure(error: &io::Error) -> Option<&StartupFailure> {
    error.get_ref().and_then(|error| error.downcast_ref())
}

impl fmt::Display for StartupFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for StartupFailure {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Recovery {
    Ssh { host: String, executable: String },
    Retry,
}

impl Recovery {
    pub(super) fn ssh(device: &Device) -> Self {
        Self::Ssh {
            host: device.host.clone(),
            executable: device.executable.clone(),
        }
    }

    pub fn ssh_host(&self) -> Option<&str> {
        match self {
            Self::Ssh { host, .. } => Some(host),
            Self::Retry => None,
        }
    }

    pub(super) fn failed_request(
        &self,
        device: &str,
        error: &str,
        diagnostic: Option<&str>,
    ) -> String {
        let mut message = match self {
            Self::Ssh { host, executable } => format!(
                "could not connect to device {device} (SSH host {host}): {error}; verify `{}`",
                ssh_command_hint(host, executable, "daemon start"),
            ),
            Self::Retry => {
                let diagnostic = diagnostic.map_or(String::new(), |detail| format!(" ({detail})"));
                return format!(
                    "could not connect to device {device}: {error}{diagnostic}. Check that its cagents daemon is running, then try again."
                );
            }
        };
        if let Some(diagnostic) = diagnostic {
            message.push_str("; ");
            message.push_str(diagnostic);
        }
        message
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UnreachableReason {
    TimedOut,
    PeerOffline,
    Reported(String),
}

impl fmt::Display for UnreachableReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TimedOut => write!(f, "it did not answer within {}", answer_wait()),
            Self::PeerOffline => f.write_str("peer offline"),
            Self::Reported(reason) => f.write_str(reason),
        }
    }
}

impl std::error::Error for UnreachableReason {}

const SSH_UNREACHABLE: &str = " could not be reached over SSH: ";
const UNREACHABLE: &str = " could not be reached: ";
const SSH_UNRESPONSIVE: &str = " was reached over SSH, but ";
const UNRESPONSIVE: &str = " was reached, but ";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unreachable {
    pub device: String,
    pub reason: UnreachableReason,
    pub recovery: Recovery,
    pub connection: Option<ConnectionDiagnostics>,
}

impl fmt::Display for Unreachable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            device,
            reason,
            recovery,
            connection,
        } = self;
        match recovery {
            Recovery::Ssh { host, .. } => {
                let remedy = ssh_remedy(&reason.to_string(), host);
                write!(f, "{device}{SSH_UNREACHABLE}{reason}. {remedy}")
            }
            Recovery::Retry => {
                write!(f, "{device}{UNREACHABLE}{reason}")?;
                if let Some(connection) = connection {
                    write!(f, " ({connection})")?;
                }
                f.write_str(". Check that the device is online, then try again.")
            }
        }
    }
}

impl std::error::Error for Unreachable {}

pub fn unreachable(error: &io::Error) -> Option<&Unreachable> {
    error.get_ref().and_then(|error| error.downcast_ref())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unresponsive {
    pub device: String,
    pub reached: Reached,
    pub recovery: Recovery,
    pub connection: Option<ConnectionDiagnostics>,
}

impl fmt::Display for Unresponsive {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            device,
            reached,
            recovery,
            connection,
        } = self;
        let wait = answer_wait();
        match (recovery, reached) {
            (Recovery::Ssh { host, executable }, Reached::BridgeStarted) => {
                let status = ssh_command_hint(host, executable, "daemon status");
                write!(
                    f,
                    "{device}{SSH_UNRESPONSIVE}its cagents daemon did not answer within {wait}. It may be busy or stuck: try again, or check it with `{status}`."
                )
            }
            (Recovery::Ssh { host, executable }, Reached::PeerReached) => {
                let status = ssh_command_hint(host, executable, "daemon status");
                write!(
                    f,
                    "{device}{SSH_UNRESPONSIVE}nothing came back from cagents there within {wait}. A slow login, such as a shell profile or home directory that hangs, or a stuck cagents daemon can cause this: check that `ssh {host} true` returns quickly and that `{status}` answers, then try again."
                )
            }
            (Recovery::Retry, reached) => {
                let service = match reached {
                    Reached::PeerReached => "cagents there",
                    Reached::BridgeStarted => "its cagents daemon",
                };
                write!(
                    f,
                    "{device}{UNRESPONSIVE}{service} did not answer within {wait}"
                )?;
                if let Some(connection) = connection {
                    write!(f, " ({connection})")?;
                }
                f.write_str(". Try again, or check that cagents is running on the device.")
            }
        }
    }
}

impl std::error::Error for Unresponsive {}

pub fn unresponsive(error: &io::Error) -> Option<&Unresponsive> {
    error.get_ref().and_then(|error| error.downcast_ref())
}
