//! Bounded local control for the process owner. Provider JSON goes directly
//! between the daemon and app-server; this process never sees a prompt.

use super::Recovery;
use crate::{
    chat::{
        NATIVE_HOLDER_START_IO_TIMEOUT as START_TIMEOUT, Session,
        protocol::{LaunchCleanup, LaunchOutcome, ProcessSpec, TransportSpec},
    },
    daemon::{
        child_events::ChildEvents,
        codex_temp::{PrivateDir, TEMP_ENV_KEYS},
        holder_registry::{self as registry, Kind, Process, Record},
        owned_children::DetachedWork,
        process_scope::{CommandStop, CommandStopReporter, ProviderScope},
    },
    model::HostSessionProof,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    collections::BTreeMap,
    io::{self, Read, Write},
    os::{
        fd::{AsFd, AsRawFd, FromRawFd, RawFd},
        unix::{
            fs::MetadataExt,
            net::{UnixDatagram, UnixListener, UnixStream},
            process::CommandExt,
        },
    },
    path::PathBuf,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

#[cfg(target_os = "linux")]
mod codex_helpers;

const ARGUMENT: &str = "--cagents-native-holder";
const PROTOCOL: u32 = 3;
const TIMEOUT: Duration = Duration::from_secs(5);
const MAX_FRAME: usize = 16 << 20;
// This status is emitted only after the helper's owned descendants have all
// been reaped. Signals, panics and ordinary setup exits are not cleanup proof.
const CLEANUP_PROVED: i32 = 73;
#[cfg(target_os = "linux")]
const CODEX_HELPER_SPARE: &str = "codex-helper-spare-1";
#[cfg(target_os = "linux")]
const CODEX_TIMED_PARK: &str = "codex-timed-park-1";
#[cfg(all(target_os = "linux", test))]
const LEGACY_CODEX_HELPER_TEST: &str = "CAGENTS_LEGACY_CODEX_HELPER_TEST";

#[cfg(target_os = "linux")]
fn holder_releases_codex_helpers() -> bool {
    #[cfg(test)]
    if std::env::var_os(LEGACY_CODEX_HELPER_TEST).is_some() {
        return false;
    }
    true
}

struct StartupOwner {
    control: UnixStream,
    child: std::sync::Mutex<Option<std::process::Child>>,
    outcome: std::sync::Arc<std::sync::Mutex<LaunchOutcome>>,
    receipt: std::sync::Arc<std::sync::Mutex<Option<super::cleanup::Startup>>>,
    retiring: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl LaunchCleanup for StartupOwner {
    fn cleanup(&self) -> Result<LaunchOutcome, String> {
        self.retiring
            .store(true, std::sync::atomic::Ordering::Release);
        // A failed startup never became durable. EOF requests its teardown;
        // don't reuse a stream whose startup response may be partially read.
        let _ = self.control.shutdown(std::net::Shutdown::Both);
        let mut child = self.child.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(process) = child.as_mut() {
            // Only a stopped reaper before handoff leaves a Child here.
            // No Spawn request has been sent on that path.
            let _ = process.kill();
            if process
                .try_wait()
                .map_err(|error| error.to_string())?
                .is_some()
            {
                child.take();
                *self.outcome.lock().unwrap_or_else(|p| p.into_inner()) = LaunchOutcome::NoProvider;
            }
        }
        if let Some(receipt) = self
            .receipt
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            && receipt.consume()?
        {
            *self.outcome.lock().unwrap_or_else(|p| p.into_inner()) = LaunchOutcome::TeardownProved;
        }
        Ok(*self.outcome.lock().unwrap_or_else(|p| p.into_inner()))
    }
}

#[derive(Serialize, Deserialize)]
struct Spawn {
    program: String,
    arguments: Vec<String>,
    directory: PathBuf,
    environment: BTreeMap<String, String>,
    recovery: Recovery,
    directory_fd: Option<RawFd>,
    #[serde(default)]
    indexed_receipts: bool,
}

impl Spawn {
    fn command(&self) -> Command {
        let mut command = Command::new(&self.program);
        command
            .args(&self.arguments)
            .env_clear()
            .envs(&self.environment)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        #[cfg(target_os = "linux")]
        command.current_dir(&self.directory);
        #[cfg(target_os = "macos")]
        if self.directory_fd.is_none() {
            command.current_dir(&self.directory);
        }
        crate::descriptor_limit::inherit(&mut command);
        // On Linux the helper's signalfd owns SIGCHLD, blocked in every
        // thread; its provider must receive the usual unblocked child-exit
        // signals after exec. Darwin's kqueue blocks nothing, so there this
        // usually has nothing to undo.
        unsafe {
            command.pre_exec(crate::daemon::child_events::unblock_sigchld_for_exec);
        }
        if let Some(fd) = self.directory_fd {
            // The dedicated holder keeps this validated directory alive. Only
            // async-signal-safe syscalls run between fork and provider exec.
            unsafe {
                command.pre_exec(move || {
                    if libc::fchdir(fd) == -1 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        command
    }
}

#[derive(Serialize, Deserialize)]
enum Request {
    Spawn {
        protocol: u32,
        spawn: Box<Spawn>,
        #[serde(default)]
        memory_observation: bool,
    },
    Confirm {
        thread: String,
        identity: crate::chat::protocol::ServerIdentity,
        process: Process,
    },
    UpdateSource {
        source: Session,
        execution_console: Option<crate::model::LaunchRecipe>,
        paired_holder: Option<crate::terminal::holder::Record>,
    },
    Inspect {
        proof: HostSessionProof,
        /// None retains the original full-history reply. Older holders ignore
        /// this field, and the caller bounds their reply before returning it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sources: Option<Vec<Session>>,
        #[serde(default)]
        archive_reference: bool,
    },
    Adopt {
        source: Session,
        proof: HostSessionProof,
        #[serde(default)]
        application: Option<String>,
        #[serde(default)]
        only_requested_source: bool,
        #[serde(default)]
        archive_reference: bool,
        #[serde(default)]
        indexed_receipts: bool,
        #[serde(default)]
        memory_observation: bool,
    },
    PinnedLaunchDirectory,
    /// Stop the provider and every child of the holder.
    Release,
    /// Stop the provider but leave running the work it had already detached.
    /// Sent only to a holder reporting `sparing_release`.
    ReleaseSparing,
    /// Retire the exact timed-out owned provider with a durable resume proof.
    #[cfg(target_os = "linux")]
    ReleaseParked(Box<super::CodexParkedProof>),
    #[cfg(target_os = "macos")]
    ReleaseSparingScoped,
    #[cfg(target_os = "macos")]
    ObserveUpdateServer(Process),
    #[cfg(target_os = "macos")]
    ReleasePreparedUpdate,
}

#[derive(Serialize, Deserialize)]
enum Report {
    Started {
        protocol: u32,
        record: Record,
        #[serde(default)]
        directory_pin: bool,
        #[serde(default)]
        sparing_release: bool,
    },
    Confirmed,
    SourceUpdated,
    Released,
    #[cfg(target_os = "macos")]
    ReleasedSparing,
    #[cfg(target_os = "macos")]
    ReleasedForUpdate,
    #[cfg(target_os = "macos")]
    UpdateServerObserved,
    Inspected {
        protocol: u32,
        record: Record,
        recovery: Recovery,
        exited: bool,
        #[serde(default)]
        directory_pin: bool,
        #[serde(default)]
        sparing_release: bool,
    },
    Adopted(Recovery),
    Failed(String),
}

/// Dropping an intentionally closed actor releases its server. An unexpected
/// daemon exit instead closes the socket without sending Release.
pub struct Holder {
    control: Option<UnixStream>,
    release_on_drop: bool,
    durable: bool,
    directory_pin: bool,
    /// Whether the holder accepts `ReleaseSparing`.
    sparing_release: bool,
    /// A timed release follows this owner through teardown retries, even
    /// when its caller no longer has the actor's original request.
    pending_codex_park: Option<super::CodexParkedProof>,
    #[cfg(target_os = "linux")]
    legacy_repls: Vec<crate::pinned_process::PinnedProcess>,
    control_peer: Process,
    control_poisoned: bool,
    memory: Option<MemoryObservation>,
    #[cfg(target_os = "macos")]
    update_server: Option<Process>,
    #[cfg(target_os = "macos")]
    releasing_update: bool,
    identity: super::Detached,
}

struct MemoryObservation {
    /// The holder retains this socket too, keeping queued reports through
    /// a daemon handoff. Only the attached daemon consumes them.
    reports: Option<UnixDatagram>,
    directory: std::fs::File,
}

impl Holder {
    pub(in crate::chat) fn can_park_codex_on_idle(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.durable
                && self.sparing_release
                && !self.control_poisoned
                && self.control.is_some()
                && super::cleanup::supports_capability(&self.identity.record, CODEX_TIMED_PARK)
        }
        #[cfg(target_os = "macos")]
        {
            false
        }
    }

    pub(in crate::chat) fn codex_park_pending(&self) -> bool {
        self.pending_codex_park.is_some()
    }

    #[cfg(target_os = "linux")]
    fn finish_legacy_repls(&mut self) {
        let deadline = Instant::now() + TIMEOUT;
        for pin in &self.legacy_repls {
            let _ = pin.signal(libc::SIGKILL);
        }
        for pin in self.legacy_repls.drain(..) {
            if !pin.wait_for_exit_until(deadline).unwrap_or(false) {
                tracing::debug!("could not confirm the retired Codex helper exited");
            }
        }
    }
    pub(in crate::chat) fn command_stop_fd(&self) -> RawFd {
        self.memory
            .as_ref()
            .and_then(|memory| memory.reports.as_ref())
            .map_or(-1, AsRawFd::as_raw_fd)
    }

    pub(in crate::chat) fn take_command_stops(&mut self) -> Vec<CommandStop> {
        let Some(memory) = &mut self.memory else {
            return Vec::new();
        };
        let Some(reports) = &memory.reports else {
            return Vec::new();
        };
        let mut stops = Vec::new();
        let mut packet = [0; 128];
        // Leave further packets readable so ordinary WebSocket traffic gets a turn.
        for _ in 0..64 {
            match reports.recv(&mut packet) {
                Ok(bytes) => {
                    stops.extend(serde_json::from_slice::<CommandStop>(&packet[..bytes]).ok())
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => {
                    tracing::debug!(%error, "Native holder memory notices are unavailable");
                    memory.reports = None;
                    break;
                }
            }
        }
        stops
    }

    pub(in crate::chat) fn memory_exit(&self) -> bool {
        let Some(memory) = &self.memory else {
            return false;
        };
        if !ProviderScope::provider_oomd_marked(&memory.directory) {
            return false;
        }
        #[cfg(target_os = "linux")]
        {
            use super::super::runtime::{PROTOCOL_EXIT_GRACE, wait_for_exact_exit};
            let server = self
                .identity
                .server_process
                .as_ref()
                .unwrap_or(self.server());
            // The socket can disappear just before the pidfd becomes ready.
            wait_for_exact_exit(server, PROTOCOL_EXIT_GRACE).unwrap_or(false)
        }
        #[cfg(target_os = "macos")]
        {
            false
        }
    }

    pub(crate) fn pinned_launch_directory(
        &mut self,
    ) -> Result<
        (
            crate::agent_execution::DirectoryIdentity,
            std::sync::Arc<std::fs::File>,
        ),
        String,
    > {
        if self.control_poisoned {
            return Err(
                "Native holder control framing is uncertain; only exact cleanup is available"
                    .into(),
            );
        }
        if !self.directory_pin {
            return Err(
                "This native holder does not support original launch-directory descriptors".into(),
            );
        }
        if !self.identity.record.holder.is_current() {
            return Err("Original native holder is no longer live".into());
        }
        let control = self.control.as_ref().ok_or("Native holder is detached")?;
        let credentials = peer(control)?;
        if !is_peer(credentials, &self.control_peer) || !self.control_peer.is_current() {
            return Err("Native holder directory endpoint belongs to another process".into());
        }
        let deadline = Instant::now() + TIMEOUT;
        let exchange = (|| {
            crate::descriptor_frame::send_json_with_fds_until(
                control,
                &Request::PinnedLaunchDirectory,
                &[],
                deadline,
                MAX_FRAME,
                0,
                crate::descriptor_frame::FrameByteOrder::BigEndian,
            )?;
            crate::descriptor_frame::receive_json_with_fds_until::<
                Result<crate::agent_execution::DirectoryIdentity, String>,
            >(
                control,
                deadline,
                MAX_FRAME,
                1,
                crate::descriptor_frame::FrameByteOrder::BigEndian,
            )
        })();
        let (response, mut descriptors) = match exchange {
            Ok(response) => response,
            Err(error) => {
                // Keep the original provider owned. A partial frame cannot be
                // reused for another lifecycle acknowledgement; explicit Close
                // reconciles through the existing exact detached-owner path.
                self.control_poisoned = true;
                return Err(error);
            }
        };
        let identity = response?;
        if descriptors.len() != 1 || !self.identity.record.holder.is_current() {
            return Err(
                "Native holder did not transfer one live original directory descriptor".into(),
            );
        }
        let directory = std::sync::Arc::new(std::fs::File::from(descriptors.remove(0)));
        crate::chat::protocol::validate_launch_directory(&directory, identity)?;
        Ok((identity, directory))
    }
    /// The provider server this holder launched, which leads its own
    /// process group.
    pub(crate) fn server(&self) -> &Process {
        &self.identity.record.root
    }

    #[cfg(target_os = "linux")]
    pub(in crate::chat) fn observe_server(&mut self, server: Process) {
        self.identity.server_process = Some(server);
    }

    #[cfg(target_os = "linux")]
    pub(in crate::chat) fn retire_after_transport_loss(
        &mut self,
    ) -> Result<super::NativeExit, String> {
        let exit = self.identity.retire_after_transport_loss()?;
        if matches!(exit, super::NativeExit::Exited) {
            self.control.take();
            self.release_on_drop = false;
        }
        Ok(exit)
    }

    pub fn is_durable(&self) -> bool {
        self.durable
    }
    pub fn confirm(
        &mut self,
        thread: String,
        identity: crate::chat::protocol::ServerIdentity,
        process: Process,
    ) -> Result<(), String> {
        if self.control_poisoned {
            return Err(
                "Native holder control framing is uncertain; only exact cleanup is available"
                    .into(),
            );
        }
        let control = self.control.as_ref().ok_or("Native holder is detached")?;
        send(
            control,
            &Request::Confirm {
                thread,
                identity,
                process,
            },
            TIMEOUT,
        )?;
        match receive(control, TIMEOUT)? {
            Some(Report::Confirmed) => {
                self.durable = true;
                Ok(())
            }
            Some(Report::Failed(error)) => Err(error),
            _ => Err("Native holder did not acknowledge provider identity".into()),
        }
    }

    /// The owner a Close holds once it has adopted this holder, while this
    /// handle keeps the holder's channel open. A holder whose provider was
    /// never confirmed ends with its channel, so a test that cannot confirm a
    /// provider keeps it here to stand in for the durable holder a Close
    /// adopts.
    #[cfg(any(test, feature = "test-support"))]
    pub fn owner(&self) -> super::Detached {
        self.identity.clone()
    }

    pub fn preserve(mut self) -> super::Detached {
        self.release_on_drop = false;
        self.control.take();
        self.identity.clone()
    }

    pub fn update_source(
        &mut self,
        source: Session,
        execution_console: Option<crate::model::LaunchRecipe>,
        paired_holder: Option<crate::terminal::holder::Record>,
    ) -> Result<(), String> {
        if self.control_poisoned {
            return Err(
                "Native holder control framing is uncertain; only exact cleanup is available"
                    .into(),
            );
        }
        let control = self.control.as_ref().ok_or("Native holder is detached")?;
        send(
            control,
            &Request::UpdateSource {
                source,
                execution_console,
                paired_holder,
            },
            TIMEOUT,
        )?;
        match receive(control, TIMEOUT)? {
            Some(Report::SourceUpdated) => Ok(()),
            Some(Report::Failed(error)) => Err(error),
            _ => Err("Native holder did not acknowledge paired view ownership".into()),
        }
    }

    /// Record the owned socket peer while its ancestry is observable, without
    /// choosing a release policy. This private capability is optional during
    /// ordinary provider startup.
    #[cfg(target_os = "macos")]
    pub(in crate::chat) fn observe_update_server(
        &mut self,
        server: &Process,
    ) -> Result<(), String> {
        use super::cleanup::{UPDATE_RELEASE, supports_capability};

        if !supports_capability(&self.identity.record, UPDATE_RELEASE)
            || self.identity.source.terminal.is_some()
        {
            return Ok(());
        }
        let control = self.control.as_ref().ok_or("Native holder is detached")?;
        match send(
            control,
            &Request::ObserveUpdateServer(server.clone()),
            TIMEOUT,
        )
        .and_then(|()| receive(control, TIMEOUT))
        {
            Ok(Some(Report::UpdateServerObserved)) => {
                self.update_server = Some(server.clone());
                Ok(())
            }
            Ok(Some(Report::Failed(error))) => Err(error),
            _ => {
                self.control_poisoned = true;
                Err("Native holder did not acknowledge its observed app-server".into())
            }
        }
    }

    #[cfg(target_os = "macos")]
    pub(in crate::chat) fn verify_update_release(&self) -> Result<(), String> {
        if self.durable
            || self.control_poisoned
            || self.control.is_none()
            || !self.identity.record.holder.is_current()
            || !self.update_server.as_ref().is_some_and(Process::is_current)
        {
            return Err(
                "This native holder cannot verify preservation of detached work during an update"
                    .into(),
            );
        }
        Ok(())
    }

    pub fn close(&mut self) -> Result<(), String> {
        self.close_inner(false, DetachedWork::Stop)
    }

    /// A holder too old to spare detached work stops it, as it always did.
    pub(in crate::chat) fn close_inner(
        &mut self,
        retain: bool,
        detached: DetachedWork,
    ) -> Result<(), String> {
        self.close_with_parked_proof(retain, detached, None)
    }

    pub(in crate::chat) fn close_with_parked_proof(
        &mut self,
        retain: bool,
        detached: DetachedWork,
        parked: Option<&super::CodexParkedProof>,
    ) -> Result<(), String> {
        if let Some(parked) = parked {
            if let Some(pending) = &self.pending_codex_park {
                if pending != parked {
                    return Err("The timed Codex release already has different settings".into());
                }
            } else if detached == DetachedWork::Spare && self.can_park_codex_on_idle() {
                self.pending_codex_park = Some(parked.clone());
            } else {
                return Err("The native Codex holder cannot prove a timed idle release".into());
            }
        }
        let pending_park = self.pending_codex_park.clone();
        let parked = pending_park
            .as_ref()
            .filter(|_| detached == DetachedWork::Spare);
        let retain = retain || pending_park.is_some();
        #[cfg(target_os = "macos")]
        if self.releasing_update {
            return self.close_for_update();
        }
        if self.identity.release_receipt(retain, detached, parked)? {
            #[cfg(target_os = "linux")]
            self.finish_legacy_repls();
            self.control.take();
            self.release_on_drop = false;
            return Ok(());
        }
        if self.control_poisoned {
            self.control.take();
        }
        if self.control.is_none()
            && let Some(parked) = parked
        {
            let new = adopt_for_close(
                &self.identity.record,
                &self.identity.source,
                &self.identity.proof,
            );
            match new {
                Ok(mut new) => {
                    new.pending_codex_park = self.pending_codex_park.take();
                    self.release_on_drop = false;
                    *self = new;
                }
                Err(error) => {
                    // Release can settle while the new control connection
                    // is trying to reach the original holder.
                    if self
                        .identity
                        .release_receipt(true, detached, Some(parked))?
                    {
                        self.release_on_drop = false;
                        return Ok(());
                    }
                    return Err(error);
                }
            }
        }
        let Some(control) = self.control.as_ref() else {
            self.identity.close_with(retain, detached)?;
            #[cfg(target_os = "linux")]
            self.finish_legacy_repls();
            return Ok(());
        };
        let request = if detached == DetachedWork::Spare && self.sparing_release {
            #[cfg(target_os = "linux")]
            {
                match parked {
                    Some(proof) => Request::ReleaseParked(Box::new(proof.clone())),
                    None => Request::ReleaseSparing,
                }
            }
            #[cfg(target_os = "macos")]
            {
                if super::cleanup::supports_scoped_spare(&self.identity.record) {
                    Request::ReleaseSparingScoped
                } else {
                    Request::ReleaseSparing
                }
            }
        } else {
            Request::Release
        };
        #[cfg(target_os = "linux")]
        if matches!(request, Request::ReleaseSparing)
            && self.legacy_repls.is_empty()
            && !super::cleanup::supports_capability(&self.identity.record, CODEX_HELPER_SPARE)
            && let Some(server) = self.identity.server_process.as_ref()
        {
            // Legacy holders spared all detached groups. Pin only bundled
            // stdio helpers while their exact server can still identify them.
            self.legacy_repls.extend(
                codex_helpers::node_repls(server)
                    .iter()
                    .filter_map(|process| pin_provider_process(process).ok()),
            );
        }
        let report = send(control, &request, TIMEOUT).and_then(|()| receive(control, TIMEOUT));
        let unanswered = match report {
            Ok(Some(Report::Released)) => {
                let evidence =
                    if cfg!(target_os = "macos") && matches!(request, Request::ReleaseSparing) {
                        DetachedWork::Spare
                    } else {
                        DetachedWork::Stop
                    };
                if !self.identity.release_receipt(retain, evidence, parked)? {
                    return Err("Native holder released without durable cleanup evidence".into());
                }
                #[cfg(target_os = "linux")]
                self.finish_legacy_repls();
                self.control.take();
                self.release_on_drop = false;
                return Ok(());
            }
            #[cfg(target_os = "macos")]
            Ok(Some(Report::ReleasedSparing))
                if matches!(request, Request::ReleaseSparingScoped) =>
            {
                if !self.identity.receipt(retain, DetachedWork::Spare)? {
                    return Err(
                        "Native holder spared work without durable provider-close evidence".into(),
                    );
                }
                self.control.take();
                self.release_on_drop = false;
                return Ok(());
            }
            Ok(Some(Report::Failed(error))) => return Err(error),
            Ok(Some(_)) => {
                return Err("Native holder did not acknowledge server teardown".into());
            }
            Ok(None) => "Native holder did not acknowledge server teardown".to_owned(),
            Err(error) => error,
        };
        // A holder that exited with its provider closes its control connection
        // without answering, and never will. If it wrote its receipt first,
        // that receipt settles the close as a reply would have.
        if parked.is_some() {
            // A partial frame cannot be continued after retry. The next
            // attempt can read the original receipt or adopt the exact holder.
            self.control.take();
            self.release_on_drop = false;
        }
        if !self.identity.release_receipt(retain, detached, parked)? {
            if parked.is_some() {
                return Err(unanswered);
            }
            #[cfg(target_os = "linux")]
            let abandoned = if self.identity.server_process.is_some() {
                matches!(
                    self.retire_after_transport_loss()?,
                    super::NativeExit::Exited
                )
            } else {
                self.identity.retire_exited()?
            };
            #[cfg(target_os = "macos")]
            let abandoned = self.identity.retire_exited()?;
            if !abandoned {
                return Err(unanswered);
            }
        }
        #[cfg(target_os = "linux")]
        self.finish_legacy_repls();
        self.control.take();
        self.release_on_drop = false;
        Ok(())
    }
    #[cfg(target_os = "macos")]
    pub(in crate::chat) fn close_for_update(&mut self) -> Result<(), String> {
        self.releasing_update = true;
        if !self.identity.update_release_receipt()? {
            if self.control_poisoned {
                self.control.take();
            }
            let report = self.control.as_ref().map(|control| {
                send(control, &Request::ReleasePreparedUpdate, TIMEOUT)
                    .and_then(|()| receive::<Report>(control, TIMEOUT))
            });
            if matches!(&report, Some(Err(_)) | Some(Ok(None))) {
                self.control.take();
            }
            if !self.identity.update_release_receipt()? {
                return Err(match report {
                    Some(Ok(Some(Report::Failed(error)))) | Some(Err(error)) => error,
                    _ => "Native holder has not recorded its prepared update release".into(),
                });
            }
        }
        self.control.take();
        self.release_on_drop = false;
        Ok(())
    }
}

impl Drop for Holder {
    fn drop(&mut self) {
        if self.release_on_drop {
            let detached = if self.codex_park_pending() {
                DetachedWork::Spare
            } else {
                DetachedWork::Stop
            };
            let _ = self.close_inner(false, detached);
        }
    }
}

pub fn spawn(mut spec: ProcessSpec, source: Session) -> Result<Holder, String> {
    // Every image that can start a holder has to be able to serve as one.
    // Referencing the initializer keeps the linker from discarding the object
    // that holds its entry. Not the entry itself: Apple's linker turns
    // `__mod_init_func` entries into `__init_offsets` and leaves the entry no
    // address to reference.
    std::hint::black_box(serve_if_requested as extern "C" fn());
    spec.withhold_environment();
    if source.native_continuity != crate::chat::NativeContinuity::ReconnectOnly {
        return Err(
            "A durable native source requires verified adoption, never another server launch"
                .into(),
        );
    }
    let TransportSpec::OwnedUnixWebSocket { socket } = &spec.transport else {
        return Err("Native holder requires an owned provider listener".into());
    };
    if source
        .owned_codex_listener
        .as_ref()
        .is_none_or(|owned| &owned.socket != socket)
    {
        return Err("Provider listener does not match its ownership evidence".into());
    }
    let retained_source = source.clone();
    let recovery = Recovery {
        source,
        execution_console: None,
        paired_holder: None,
        previous_sources: Vec::new(),
        archive_head: None,
        archive_enabled: false,
        confirmed_thread: None,
        server_version: None,
        server_identity: None,
        server_process: None,
        execution_environment: crate::terminal_ipc::ChatExecutionEnvironment(
            spec.environment.clone(),
        ),
    };
    recovery.validate(&crate::daemon::read_boot_id().map_err(|error| error.to_string())?)?;
    let source_proof = retained_source
        .proof
        .clone()
        .ok_or("Native holder source has no daemon proof")?;
    let execution = spec.execution.clone();
    let original = execution
        .as_ref()
        .map(|context| {
            let descriptor = context.directory_descriptor();
            if descriptor.is_none() && context.directory_identity()?.is_some() {
                return Err(
                    "Admitted native context has no original directory descriptor".to_owned(),
                );
            }
            Ok(descriptor)
        })
        .transpose()?
        .flatten();
    let directory = match original {
        Some(directory) => directory,
        None => {
            use std::os::unix::fs::OpenOptionsExt;
            std::sync::Arc::new(
                std::fs::OpenOptions::new()
                    .read(true)
                    .custom_flags(crate::fs_safety::DIRECTORY_HANDLE | libc::O_CLOEXEC)
                    .open(&spec.working_directory)
                    .map_err(|error| error.to_string())?,
            )
        }
    };
    let directory_fd = Some(directory.as_raw_fd());
    let request = Spawn {
        directory_fd,
        indexed_receipts: true,
        program: spec.program,
        arguments: spec.arguments,
        directory: spec.working_directory,
        environment: spec.environment,
        recovery,
    };
    // Hold the account lease through the actual child creation and its ACK.
    // The holder receives this exact final environment, never an inherited one.
    let command = request.command();
    let _account =
        crate::account::registry::authorize_command(&command).map_err(|error| error.to_string())?;
    let (control, remote) = UnixStream::pair().map_err(|error| error.to_string())?;
    // The peer of the holder's end of the pair: see `handed_end_peer`.
    let creator = Process::read(std::process::id() as i32).map_err(|error| error.to_string())?;
    let fd = remote.as_raw_fd();
    // Held until the spawn below has executed it.
    let image = crate::process::own_image().map_err(|error| error.to_string())?;
    let mut holder = Command::new(image.path());
    holder
        .arg0("cagents-native")
        .arg(ARGUMENT)
        .arg(fd.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    crate::descriptor_limit::inherit(&mut holder);
    unsafe {
        holder.pre_exec(move || {
            crate::daemon::seal_inherited_descriptors()?;
            if libc::setsid() == -1 || libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            if let Some(directory) = directory_fd
                && libc::fcntl(directory, libc::F_SETFD, 0) == -1
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let owner = std::sync::Arc::new(StartupOwner {
        control: control.try_clone().map_err(|error| error.to_string())?,
        child: std::sync::Mutex::new(None),
        outcome: std::sync::Arc::new(std::sync::Mutex::new(LaunchOutcome::Uncertain)),
        receipt: Default::default(),
        retiring: Default::default(),
    });
    // Allocate the reaper before creating any child. Once the helper exists,
    // publishing its exact owner and handing it to this thread cannot require
    // another thread allocation.
    let (publish, incoming) = std::sync::mpsc::sync_channel(1);
    let (reaping, ready) = std::sync::mpsc::sync_channel(1);
    let watch = owner.clone();
    std::thread::Builder::new()
        .name("native-holder-reap".into())
        .spawn(move || {
            if incoming.recv().is_err() {
                return;
            }
            let child = watch.child.lock().unwrap_or_else(|p| p.into_inner()).take();
            let outcome = watch.outcome.clone();
            let receipt = watch.receipt.clone();
            let retiring = watch.retiring.clone();
            drop(watch); // Reaping must not keep the control connection alive.
            let _ = reaping.send(());
            if let Some(mut child) = child {
                let proved = child
                    .wait()
                    .is_ok_and(|status| status.code() == Some(CLEANUP_PROVED));
                let receipt_proved = retiring.load(std::sync::atomic::Ordering::Acquire)
                    && receipt
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .as_ref()
                        .is_some_and(|receipt| receipt.consume().unwrap_or(false));
                if proved || receipt_proved {
                    *outcome.lock().unwrap_or_else(|p| p.into_inner()) =
                        LaunchOutcome::TeardownProved;
                }
            }
        })
        .map_err(|error| error.to_string())?;
    // Only the daemon starts holders. A process that sweeps adopted orphans
    // would have to register this child through `adopted_orphans`.
    debug_assert!(!crate::daemon::adopted_orphans::sweeping());
    let child = holder.spawn().map_err(|error| error.to_string())?;
    let pid = child.id() as i32;
    *owner.child.lock().unwrap_or_else(|p| p.into_inner()) = Some(child);
    if let Some(context) = &execution {
        context.claim_owner(owner.clone());
    }
    if let Ok(holder) = Process::read(pid) {
        *owner.receipt.lock().unwrap_or_else(|p| p.into_inner()) = Some(super::cleanup::Startup {
            terminal: retained_source.id,
            holder,
            proof: source_proof.clone(),
        });
    }
    drop(remote);
    if publish.send(()).is_err() || ready.recv().is_err() {
        let _ = owner.cleanup();
        return Err("Native holder reaper stopped before provider startup".into());
    }
    let result = (|| {
        send(
            &control,
            &Request::Spawn {
                protocol: PROTOCOL,
                spawn: Box::new(request),
                memory_observation: true,
            },
            START_TIMEOUT,
        )?;
        let (report, memory) = receive_with_memory(&control, START_TIMEOUT)?;
        match report {
            Report::Started {
                protocol,
                record,
                directory_pin,
                sparing_release,
            } if protocol == PROTOCOL && record.holder.pid == pid && record.holder.is_current() => {
                crate::daemon::process_scope::warn_if_shared(
                    record.holder.pid as u32,
                    record.root.pid as u32,
                );
                Ok((
                    record,
                    Capabilities {
                        directory_pin,
                        sparing_release,
                    },
                    memory,
                ))
            }
            Report::Failed(error) => Err(error),
            _ => Err("Native holder did not acknowledge its server".into()),
        }
    })();
    match result {
        Ok((record, capabilities, memory)) => Ok(Holder {
            control: Some(control),
            release_on_drop: true,
            durable: false,
            directory_pin: capabilities.directory_pin,
            sparing_release: capabilities.sparing_release,
            pending_codex_park: None,
            #[cfg(target_os = "linux")]
            legacy_repls: Vec::new(),
            // The holder has already answered on its end.
            control_peer: crate::pinned_process::handed_end_peer(creator, record.holder.clone()),
            control_poisoned: false,
            memory,
            #[cfg(target_os = "macos")]
            update_server: None,
            #[cfg(target_os = "macos")]
            releasing_update: false,
            identity: super::Detached {
                record,
                proof: source_proof.clone(),
                source: retained_source,
                original_role: None,
                server_process: None,
                receipt_proof: source_proof.clone(),
            },
        }),
        Err(error) => {
            // The execution context may retain a control clone. Explicit
            // shutdown starts cleanup before a later Close reconciles it.
            let _ = owner.cleanup();
            drop(control);
            Err(error)
        }
    }
}

fn connect(record: &Record) -> Result<UnixStream, String> {
    let directory = registry::directory(Kind::Native)?;
    let socket = registry::socket(&directory, record.terminal);
    if registry::recovery_candidate(&socket, Kind::Native)?.as_ref() != Some(record)
        || !record.holder.is_current()
    {
        return Err("Native holder discovery evidence changed".into());
    }
    let control =
        crate::daemon::holder_registry::connect(&socket).map_err(|error| error.to_string())?;
    let credentials = peer(&control)?;
    if !is_peer(credentials, &record.holder) || !record.holder.is_current() {
        return Err("Native holder endpoint belongs to another process".into());
    }
    Ok(control)
}

pub fn inspect(record: &Record, proof: &HostSessionProof) -> Result<(Recovery, bool), String> {
    inspect_with_capabilities(record, proof, None).map(|(recovery, exited, _)| (recovery, exited))
}

/// Return current recovery data and only the exact historical sources named
/// by the caller. An empty query reads just the current source.
pub fn inspect_sources(
    record: &Record,
    proof: &HostSessionProof,
    sources: &[Session],
) -> Result<(Recovery, bool), String> {
    inspect_with_capabilities(record, proof, Some(sources))
        .map(|(recovery, exited, _)| (recovery, exited))
}

/// What a holder reports it supports beyond its protocol version.
#[derive(Clone, Copy)]
struct Capabilities {
    directory_pin: bool,
    sparing_release: bool,
}

fn inspect_with_capabilities(
    record: &Record,
    proof: &HostSessionProof,
    sources: Option<&[Session]>,
) -> Result<(Recovery, bool, Capabilities), String> {
    let control = connect(record)?;
    send(
        &control,
        &Request::Inspect {
            proof: proof.clone(),
            sources: sources.map(<[Session]>::to_vec),
            archive_reference: true,
        },
        TIMEOUT,
    )?;
    match receive(&control, TIMEOUT)? {
        Some(Report::Inspected {
            protocol,
            record: actual,
            mut recovery,
            exited,
            directory_pin,
            sparing_release,
        }) if matches!(protocol, 2 | PROTOCOL) && actual == *record => {
            recovery = recovery.import_history()?;
            recovery.validate_original_role(&record.boot, &record.application)?;
            retain_inspected_sources(&mut recovery, sources);
            Ok((
                recovery,
                exited,
                Capabilities {
                    directory_pin,
                    sparing_release,
                },
            ))
        }
        Some(Report::Failed(error)) => Err(error),
        _ => Err("Native holder did not return its exact discovery evidence".into()),
    }
}

fn retain_inspected_sources(recovery: &mut Recovery, sources: Option<&[Session]>) {
    if let Some(sources) = sources {
        // Protocol 2 and 3 holders from earlier builds do not project lineage.
        recovery.previous_sources.retain(|issued| {
            sources
                .iter()
                .any(|source| super::issued_source_matches(issued, source))
        });
    }
}

pub fn adopt(
    record: &Record,
    source: &Session,
    proof: &HostSessionProof,
) -> Result<(Holder, Recovery), String> {
    adopt_with_history(record, source, proof, true)
}

/// A close needs the caller's ownership but never imports its complete
/// lineage into a live daemon inventory.
pub fn adopt_for_close(
    record: &Record,
    source: &Session,
    proof: &HostSessionProof,
) -> Result<Holder, String> {
    adopt_with_history(record, source, proof, false).map(|(holder, _)| holder)
}

fn adopt_with_history(
    record: &Record,
    source: &Session,
    proof: &HostSessionProof,
    import_history: bool,
) -> Result<(Holder, Recovery), String> {
    // Inspect is read-only. A candidate role does not authorize Adopt: first
    // authenticate this live holder's complete issued source on its own lease-
    // checked channel, and retain the exact original Record through cleanup.
    let (original, _, capabilities) =
        inspect_with_capabilities(record, proof, Some(std::slice::from_ref(source)))?;
    if !original.recognizes(source) {
        return Err("Native role transition does not recognize the exact issued source".into());
    }
    let original_role = registry::OriginalRole::authenticated(
        record,
        source.proof.as_ref().ok_or("Native source has no proof")?,
        proof,
    )?;
    let control = connect(record)?;
    if record.is_outdated() {
        tracing::warn!(terminal = %record.terminal, holder_pid = record.holder.pid,
            helper_version = ?record.build.as_ref().map(|build| &build.version),
            daemon_version = crate::version(),
            zombies = ?record.zombie_children().ok(),
            "adopting a native conversation running on an outdated helper");
    }
    send(
        &control,
        &Request::Adopt {
            source: source.clone(),
            proof: proof.clone(),
            application: Some(crate::instance::APPLICATION_ID.into()),
            only_requested_source: !import_history,
            archive_reference: true,
            indexed_receipts: true,
            memory_observation: true,
        },
        TIMEOUT,
    )?;
    let (report, memory) = receive_with_memory(&control, TIMEOUT)?;
    match report {
        Report::Adopted(recovery) => {
            let mut recovery = recovery.import_history()?;
            recovery.validate_original_role(&record.boot, &record.application)?;
            if recovery.source.id != source.id
                || recovery.source.proof.as_ref() != Some(proof)
                || !recovery.recognizes(source)
            {
                return Err("Native holder did not preserve exact adoption lineage".into());
            }
            if !import_history {
                retain_inspected_sources(&mut recovery, Some(std::slice::from_ref(source)));
            }
            Ok((
                Holder {
                    control: Some(control),
                    release_on_drop: false,
                    durable: true,
                    directory_pin: capabilities.directory_pin,
                    sparing_release: capabilities.sparing_release,
                    pending_codex_park: None,
                    #[cfg(target_os = "linux")]
                    legacy_repls: Vec::new(),
                    control_peer: record.holder.clone(),
                    control_poisoned: false,
                    memory,
                    #[cfg(target_os = "macos")]
                    update_server: None,
                    #[cfg(target_os = "macos")]
                    releasing_update: false,
                    identity: super::Detached {
                        record: record.clone(),
                        source: recovery.source.clone(),
                        proof: proof.clone(),
                        original_role,
                        server_process: recovery.server_process.clone(),
                        receipt_proof: proof.clone(),
                    },
                },
                recovery,
            ))
        }
        Report::Failed(error) => Err(error),
        _ => Err("Native holder did not acknowledge adoption".into()),
    }
}

/// Bind the exact already-validated provider incarnation, never its cwd path.
/// An exited zombie can still pass Process::is_current; only the pin
/// establishes the kernel-live observation used by a directory-pin reply.
fn pin_provider_process(process: &Process) -> Result<crate::pinned_process::PinnedProcess, String> {
    if !process.is_current() {
        return Err("Original native provider identity changed".into());
    }
    let pin = crate::pinned_process::PinnedProcess::open_unreaped(process.pid as u32)
        .map_err(|error| format!("Pin original native provider: {error}"))?;
    if !process.is_current() {
        return Err("Original native provider identity changed during pinning".into());
    }
    Ok(pin)
}

fn ensure_provider_live(pin: &crate::pinned_process::PinnedProcess) -> Result<(), String> {
    match pin.exited() {
        Ok(false) => Ok(()),
        Ok(true) => {
            Err("Original native provider has exited or its observation is unavailable".into())
        }
        Err(error) => Err(format!("Observe original native provider: {error}")),
    }
}

struct Residence {
    directory: PathBuf,
    listener: Listener,
    record: Record,
    recovery: Recovery,
    child: Server,
    child_events: ChildEvents,
    released: Option<super::cleanup::ReceiptKind>,
    _working_directory: Option<std::fs::File>,
    provider_pidfd: crate::pinned_process::PinnedProcess,
    owner_application: String,
    indexed_receipts: bool,
    codex_parked: Option<super::CodexParkedProof>,
    #[cfg(target_os = "macos")]
    update_server: Option<Process>,
    #[cfg(target_os = "macos")]
    release_scope: Option<ReleaseScope>,
    /// This holder's divided cgroup scope, when the user manager gave one.
    /// The commands of the confirmed server are kept apart from it.
    scope: Option<ProviderScope>,
    memory_reports: Option<(UnixDatagram, Option<UnixDatagram>)>,
    // The holder, which outlives daemon handoffs, owns this directory.
    temp: Option<PrivateDir>,
}

#[cfg(target_os = "macos")]
#[derive(Clone, Copy, PartialEq, Eq)]
enum ReleaseScope {
    Ordinary,
    Update,
}

impl Residence {
    fn start(
        spawn: Spawn,
        scope: Option<ProviderScope>,
        on_spawn: impl FnOnce(),
    ) -> Result<Self, String> {
        // Watch for child exits before creating children so even a very
        // short-lived tool cannot disappear between the initial reap and the
        // blocking poll.
        let child_events = ChildEvents::new().map_err(|error| error.to_string())?;
        let working_directory = spawn
            .directory_fd
            .map(|fd| {
                // The parent deliberately inherited this descriptor. Validate it
                // before taking ownership; never accept the control socket as cwd.
                let mut metadata = std::mem::MaybeUninit::<libc::stat>::uninit();
                if fd <= 2 || unsafe { libc::fstat(fd, metadata.as_mut_ptr()) } == -1 {
                    return Err("Invalid retained execution directory".to_owned());
                }
                if unsafe { metadata.assume_init() }.st_mode & libc::S_IFMT != libc::S_IFDIR {
                    return Err("Retained execution descriptor is not a directory".into());
                }
                if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
                    return Err(io::Error::last_os_error().to_string());
                }
                Ok(unsafe { std::fs::File::from_raw_fd(fd) })
            })
            .transpose()?;
        let boot = crate::daemon::read_boot_id().map_err(|error| error.to_string())?;
        spawn.recovery.validate(&boot)?;
        let directory = registry::directory(Kind::Native)?;
        crate::secure_file::prepare_private_directory(&directory)
            .map_err(|error| error.to_string())?;
        let socket = registry::socket(&directory, spawn.recovery.source.id);
        let listener = Listener::bind(socket)?;
        let inherited = spawn.environment.get("TMPDIR").map(std::ffi::OsStr::new);
        let mut temp =
            PrivateDir::create_for_launch(inherited, working_directory.as_ref(), &spawn.directory)
                .map_err(|error| {
                    format!("Cannot create private Codex temporary directory: {error}")
                })?;
        let mut command = spawn.command();
        command.envs(TEMP_ENV_KEYS.map(|key| (key, temp.path())));
        let child = match crate::daemon::owned_children::OwnedChildren::spawn(command) {
            Ok(child) => Server(child),
            Err(error) => {
                return Err(error.to_string());
            }
        };
        on_spawn();
        temp.launched();
        let build = registry::BuildIdentity::current(Kind::Native);
        #[cfg(target_os = "linux")]
        let build = {
            let mut build = build;
            if holder_releases_codex_helpers() {
                build.capabilities.push(CODEX_HELPER_SPARE.into());
                build.capabilities.push(CODEX_TIMED_PARK.into());
            }
            build
        };
        #[cfg(target_os = "macos")]
        let build = {
            let mut build = build;
            build.capabilities.push(super::cleanup::SCOPED_SPARE.into());
            build
                .capabilities
                .push(super::cleanup::UPDATE_RELEASE.into());
            build
        };
        let record = Record {
            version: 4,
            build: Some(build),
            kind: Kind::Native,
            application: crate::instance::APPLICATION_ID.into(),
            boot,
            terminal: spawn.recovery.source.id,
            holder: Process::read(std::process::id() as i32).map_err(|error| error.to_string())?,
            root: Process::read(child.id()).map_err(|error| error.to_string())?,
        };
        let provider_pidfd = pin_provider_process(&record.root)?;
        let memory_reports = scope.as_ref().and_then(|_| {
            let (read, write) = UnixDatagram::pair().ok()?;
            read.set_nonblocking(true).ok()?;
            write.set_nonblocking(true).ok()?;
            Some((read, Some(write)))
        });
        let residence = Self {
            scope,
            memory_reports,
            provider_pidfd,
            owner_application: crate::instance::APPLICATION_ID.into(),
            indexed_receipts: spawn.indexed_receipts,
            codex_parked: None,
            directory,
            listener,
            record,
            recovery: Recovery {
                archive_enabled: true,
                ..spawn.recovery
            },
            child,
            child_events,
            released: None,
            #[cfg(target_os = "macos")]
            update_server: None,
            #[cfg(target_os = "macos")]
            release_scope: None,
            _working_directory: working_directory,
            temp: Some(temp),
        };
        residence
            .record
            .create(&residence.directory)
            .map_err(|error| error.to_string())?;
        Ok(residence)
    }

    #[cfg(target_os = "linux")]
    fn exited(&self) -> bool {
        self.recovery
            .server_process
            .as_ref()
            .map_or_else(|| self.child.exited(), |server| !server.is_current())
    }

    #[cfg(target_os = "macos")]
    fn exited(&self) -> bool {
        self.provider_pidfd.exited().unwrap_or(false)
    }

    fn release(&mut self) -> Result<super::cleanup::ReceiptKind, String> {
        use super::cleanup::ReceiptKind;
        if let Some(kind) = self.released {
            return Ok(kind);
        }
        if !self
            .child
            .terminate(Duration::from_secs(2))
            .map_err(|error| error.to_string())?
        {
            return Err(
                "Provider descendants are still stopping; ownership remains with the native holder"
                    .into(),
            );
        }
        #[cfg(target_os = "macos")]
        if !self.child.release_complete() {
            return Err("Cannot prove cleanup of detached provider work on macOS".into());
        }
        if let Some(temp) = self.temp.take() {
            let path = temp.path().to_path_buf();
            if let Err(error) = temp.close_if_unused() {
                eprintln!(
                    "Could not remove Codex temporary directory {}: {error}",
                    path.display()
                );
            }
        }
        if let Some(owned) = &self.recovery.source.owned_codex_listener {
            let _ = std::fs::remove_file(&owned.socket);
            if let Some(parent) = owned.socket.parent() {
                let _ = std::fs::remove_dir(parent);
            }
        }
        #[cfg(target_os = "linux")]
        if self.codex_parked.is_none() {
            self.listener.retire()?;
        }
        #[cfg(target_os = "linux")]
        let kind = ReceiptKind::Exact;
        #[cfg(target_os = "macos")]
        let kind = if self.release_scope == Some(ReleaseScope::Update) {
            ReceiptKind::Update
        } else if self.child.cleanup_proved() {
            ReceiptKind::Exact
        } else {
            ReceiptKind::Spared
        };
        super::cleanup::publish(
            &self.record,
            self.recovery
                .source
                .proof
                .as_ref()
                .ok_or("Native holder has no release proof")?,
            &self.recovery,
            kind,
            self.indexed_receipts,
            self.codex_parked.as_ref(),
        )?;
        #[cfg(target_os = "linux")]
        if self.codex_parked.is_some() {
            self.listener.retire()?;
        }
        #[cfg(target_os = "macos")]
        self.listener.retire()?;
        self.record
            .remove_record(&self.directory)
            .map_err(|error| error.to_string())?;
        self.released = Some(kind);
        Ok(kind)
    }

    fn pinned_launch_directory(
        &self,
    ) -> Result<(crate::agent_execution::DirectoryIdentity, &std::fs::File), String> {
        if self.released.is_some() {
            return Err("Original native provider was released".into());
        }
        ensure_provider_live(&self.provider_pidfd)?;
        let directory = self
            ._working_directory
            .as_ref()
            .ok_or("Native provider has no original launch-directory descriptor")?;
        let identity = crate::agent_execution::DirectoryIdentity::from_metadata(
            &directory.metadata().map_err(|error| error.to_string())?,
        );
        crate::chat::protocol::validate_launch_directory(directory, identity)?;
        Ok((identity, directory))
    }
    #[cfg(target_os = "macos")]
    fn observe_update_server(
        &mut self,
        control: &UnixStream,
        server: Process,
    ) -> Result<(), String> {
        let source = &self.recovery.source;
        if self.recovery.is_durable()
            || source.owned_codex_listener.is_none()
            || source.terminal.is_some()
            || self.recovery.paired_holder.is_some()
            || self.release_scope.is_some()
        {
            return Err(
                "Only a standalone reconnecting Codex holder can record this app-server".into(),
            );
        }
        authorize(
            control,
            source
                .proof
                .as_ref()
                .ok_or("Native holder has no source lease")?,
        )?;
        if let Some(previous) = &self.update_server {
            return if previous == &server {
                Ok(())
            } else {
                Err("Native update release cannot change its original app-server".into())
            };
        }
        self.verify_server(&server)?;
        self.child
            .record_update_server(&server)
            .map_err(|error| error.to_string())?;
        self.update_server = Some(server);
        Ok(())
    }

    #[cfg(target_os = "macos")]
    fn decide_release_scope(&mut self, scope: ReleaseScope) -> Result<(), String> {
        if self.release_scope.is_some_and(|existing| existing != scope) {
            return Err("Native holder has a different release scope in progress".into());
        }
        if scope == ReleaseScope::Update {
            if self.update_server.is_none()
                || self.recovery.is_durable()
                || self.recovery.source.terminal.is_some()
                || self.recovery.paired_holder.is_some()
            {
                return Err(
                    "No exact standalone app-server is available for update release".into(),
                );
            }
            self.child.spare_update_server();
        }
        self.release_scope = Some(scope);
        Ok(())
    }

    /// Source death can close the control socket after the approved
    /// checkpoint becomes durable and before the typed release arrives.
    /// The old holder still owns its process pins and can settle that release.
    #[cfg(target_os = "macos")]
    fn recover_committed_release(&mut self) {
        if self.release_scope.is_some()
            || self.update_server.is_none()
            || self.recovery.is_durable()
            || self.recovery.source.terminal.is_some()
            || self.recovery.paired_holder.is_some()
        {
            return;
        }
        use crate::upgrade::handoff::{Phase, Store};
        let observed = Store::observe_existing()
            .and_then(|store| store.map_or(Ok(None), |store| store.load()));
        match observed {
            Ok(Some(checkpoint))
                if checkpoint.phase == Phase::Prepared
                    && checkpoint.preserve_carried
                    && self.recovery.source.proof.as_ref() == Some(&checkpoint.proof)
                    && checkpoint
                        .chats
                        .iter()
                        .any(|chat| self.recovery.recognizes(&chat.source)) =>
            {
                self.child.spare_update_server();
                self.release_scope = Some(ReleaseScope::Update);
            }
            Err(error) => {
                // Unreadable evidence grants no update receipt. It also
                // gives no new authority to kill independently detached work.
                self.child.spare_update_server();
                tracing::warn!(%error, "native holder could not read its prepared release evidence");
            }
            _ => {}
        }
    }

    fn attend(&mut self, control: UnixStream) -> bool {
        loop {
            if wait_for_control(control.as_raw_fd(), &self.child, &self.child_events).is_err() {
                return self.recovery.is_durable();
            }
            let request = match receive(&control, TIMEOUT) {
                Ok(Some(request)) => request,
                _ => return self.recovery.is_durable(),
            };
            if matches!(&request, Request::PinnedLaunchDirectory) {
                let pin = self.pinned_launch_directory();
                let response = pin
                    .as_ref()
                    .map(|(identity, _)| *identity)
                    .map_err(Clone::clone);
                let descriptors: Vec<_> = pin
                    .as_ref()
                    .ok()
                    .map(|(_, file)| vec![file.as_fd()])
                    .unwrap_or_default();
                if crate::descriptor_frame::send_json_with_fds_until(
                    &control,
                    &response,
                    &descriptors,
                    Instant::now() + TIMEOUT,
                    MAX_FRAME,
                    1,
                    crate::descriptor_frame::FrameByteOrder::BigEndian,
                )
                .is_err()
                {
                    return self.recovery.is_durable();
                }
                continue;
            }
            #[cfg(target_os = "macos")]
            let prepared = matches!(request, Request::ReleasePreparedUpdate);
            #[cfg(target_os = "linux")]
            let prepared = false;
            #[cfg(target_os = "linux")]
            let parked = match &request {
                Request::ReleaseParked(proof) => Some(proof.as_ref()),
                _ => None,
            };
            let detached = match request {
                Request::Release => Some(DetachedWork::Stop),
                #[cfg(target_os = "linux")]
                Request::ReleaseSparing | Request::ReleaseParked(_) => Some(DetachedWork::Spare),
                #[cfg(target_os = "macos")]
                Request::ReleaseSparingScoped => Some(DetachedWork::Spare),
                _ => None,
            };
            // After we accepted a timed park, any sparing request continues
            // its original cleanup policy and exact persisted settings.
            let retrying_park =
                self.codex_parked.is_some() && detached == Some(DetachedWork::Spare);
            let response = if prepared || detached.is_some() {
                let result = (|| {
                    #[cfg(target_os = "linux")]
                    if let Some(proof) = parked
                        && !(super::cleanup::supports_capability(&self.record, CODEX_TIMED_PARK)
                            && self.indexed_receipts
                            && self.recovery.is_durable()
                            && self.recovery.source.owns_codex_listener()
                            && self.recovery.source.terminal.is_none()
                            && self.recovery.paired_holder.is_none()
                            && self
                                .codex_parked
                                .as_ref()
                                .is_none_or(|pending| pending == proof)
                            && proof.names_thread(self.recovery.confirmed_thread.as_deref()))
                    {
                        return Err("Timed release does not match the confirmed Codex owner".into());
                    }
                    #[cfg(target_os = "macos")]
                    self.decide_release_scope(if prepared {
                        ReleaseScope::Update
                    } else {
                        ReleaseScope::Ordinary
                    })?;
                    if let Some(detached) = detached.filter(|_| !retrying_park) {
                        // A server its launcher started is the provider's own.
                        let server: Vec<Process> =
                            self.recovery.server_process.iter().cloned().collect();
                        self.child
                            .decide_detached(detached, &server)
                            .map_err(|error| error.to_string())?;
                        #[cfg(target_os = "linux")]
                        if detached == DetachedWork::Spare
                            && holder_releases_codex_helpers()
                            && let Some(server) = self.recovery.server_process.as_ref()
                        {
                            let repls = codex_helpers::node_repls(server);
                            if let Err(error) = self.child.spare_with_provider(&repls) {
                                tracing::debug!(%error, "could not pin Codex's bundled MCP helpers");
                            }
                        }
                    }
                    #[cfg(target_os = "linux")]
                    if !retrying_park {
                        self.codex_parked = parked.cloned();
                    }
                    self.release()
                })();
                match result {
                    Ok(kind) => {
                        let report = match kind {
                            super::cleanup::ReceiptKind::Exact => Report::Released,
                            #[cfg(target_os = "macos")]
                            super::cleanup::ReceiptKind::Spared => Report::ReleasedSparing,
                            #[cfg(target_os = "macos")]
                            super::cleanup::ReceiptKind::Update => Report::ReleasedForUpdate,
                        };
                        let _ = send(&control, &report, TIMEOUT);
                        return false;
                    }
                    Err(error) => Report::Failed(error),
                }
            } else {
                match request {
                    #[cfg(target_os = "macos")]
                    Request::ObserveUpdateServer(server) => {
                        match self.observe_update_server(&control, server) {
                            Ok(()) => Report::UpdateServerObserved,
                            Err(error) => Report::Failed(error),
                        }
                    }
                    #[cfg(target_os = "macos")]
                    Request::ReleaseSparing => Report::Failed(
                        "This caller cannot acknowledge a scoped native close".into(),
                    ),
                    Request::Confirm {
                        thread,
                        identity,
                        process,
                    } => {
                        match self
                            .verify_server(&process)
                            .and_then(|()| pin_provider_process(&process))
                            .and_then(|pidfd| {
                                let watched = process.clone();
                                self.recovery.confirm(thread, identity, process)?;
                                self.child.watch_server(watched);
                                self.provider_pidfd = pidfd;
                                self.keep_commands_apart();
                                Ok(())
                            }) {
                            Ok(()) => Report::Confirmed,
                            Err(error) => Report::Failed(error),
                        }
                    }
                    Request::UpdateSource {
                        source,
                        execution_console,
                        paired_holder,
                    } => match self.recovery.update_source_for_role(
                        source,
                        execution_console,
                        paired_holder,
                        &self.owner_application,
                    ) {
                        Ok(()) => Report::SourceUpdated,
                        Err(error) => Report::Failed(error),
                    },
                    _ => Report::Failed("Unexpected request on an owned native holder".into()),
                }
            };
            if send(&control, &response, TIMEOUT).is_err() {
                return self.recovery.is_durable();
            }
        }
    }

    /// Give each command the confirmed server starts a cgroup of its own, so
    /// a memory kill ends the command rather than the conversation. The
    /// server is only known here: a launcher may have spawned it. Without a
    /// divided scope its commands stay with it, as before.
    fn keep_commands_apart(&mut self) {
        if let Some(scope) = &mut self.scope
            && !scope.keeps_commands_apart()
        {
            let reporter = self
                .memory_reports
                .as_ref()
                .and_then(|(_, sender)| sender.as_ref())
                .map(UnixDatagram::try_clone)
                .transpose();
            let started = reporter.and_then(|sender| {
                scope.keep_commands_apart(
                    &self.provider_pidfd,
                    &[self.record.holder.clone(), self.record.root.clone()],
                    sender.map_or(
                        CommandStopReporter::Local(None),
                        CommandStopReporter::Holder,
                    ),
                )
            });
            if started.is_ok()
                && let Some((_, sender)) = &mut self.memory_reports
            {
                *sender = None;
            }
        }
    }

    fn send_with_memory(
        &self,
        control: &UnixStream,
        report: &Report,
        requested: bool,
        timeout: Duration,
    ) -> Result<(), String> {
        let observation = self.scope.as_ref().zip(self.memory_reports.as_ref());
        if let Some((scope, (reports, _))) = observation.filter(|_| requested) {
            return crate::descriptor_frame::send_json_with_fds_until(
                control,
                report,
                &[reports.as_fd(), scope.provider_directory()],
                Instant::now() + timeout,
                MAX_FRAME,
                2,
                crate::descriptor_frame::FrameByteOrder::BigEndian,
            );
        }
        send(control, report, timeout)
    }

    fn verify_server(&self, server: &Process) -> Result<(), String> {
        match &self.recovery.server_process {
            Some(confirmed) if confirmed != server => {
                Err("The retained app-server process changed".into())
            }
            #[cfg(target_os = "macos")]
            // The exact, already-authenticated app-server can be reparented
            // to launchd when its launcher exits. Its pin still identifies it.
            Some(_) => ensure_provider_live(&self.provider_pidfd),
            _ => verify_server_ancestry(server, &self.record.holder),
        }
    }

    fn orphan(&mut self) -> bool {
        loop {
            if wait_for_control(
                self.listener.socket.as_raw_fd(),
                &self.child,
                &self.child_events,
            )
            .is_err()
            {
                return false;
            }
            let (control, _) = match crate::descriptor::accept(&self.listener.socket) {
                Ok(pair) => pair,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return false,
            };
            let request = match receive(&control, TIMEOUT) {
                Ok(Some(request)) => request,
                _ => continue,
            };
            let proof = match &request {
                Request::Inspect { proof, .. } | Request::Adopt { proof, .. } => proof,
                _ => continue,
            };
            if authorize(&control, proof).is_err() {
                continue;
            }
            match request {
                Request::Inspect {
                    sources,
                    archive_reference,
                    ..
                } => {
                    let report = match self
                        .recovery
                        .select_sources(sources.as_deref(), archive_reference)
                    {
                        Ok(recovery) => Report::Inspected {
                            protocol: PROTOCOL,
                            record: self.record.clone(),
                            recovery,
                            exited: self.exited(),
                            directory_pin: true,
                            sparing_release: true,
                        },
                        Err(error) => Report::Failed(error),
                    };
                    let _ = send(&control, &report, TIMEOUT);
                }
                Request::Adopt {
                    source,
                    proof,
                    application,
                    only_requested_source,
                    archive_reference,
                    indexed_receipts,
                    memory_observation,
                } => {
                    let application =
                        application.unwrap_or_else(|| self.record.application.clone());
                    if application != self.record.application
                        && !registry::production_role_pair(&self.record.application, &application)
                    {
                        let _ = send(
                            &control,
                            &Report::Failed("Unsupported original holder role transition".into()),
                            TIMEOUT,
                        );
                        continue;
                    }
                    match self.recovery.adopt(&source, proof) {
                        Ok(()) => {
                            self.owner_application = application;
                            // A previous daemon may read only the flat format
                            // when a staged update rolls back.
                            self.indexed_receipts = indexed_receipts;
                            let sources =
                                only_requested_source.then(|| std::slice::from_ref(&source));
                            let report =
                                match self.recovery.select_sources(sources, archive_reference) {
                                    Ok(recovery) => Report::Adopted(recovery),
                                    Err(error) => Report::Failed(error),
                                };
                            let adopted = matches!(report, Report::Adopted(_));
                            if self
                                .send_with_memory(
                                    &control,
                                    &report,
                                    memory_observation && adopted,
                                    TIMEOUT,
                                )
                                .is_ok()
                                && adopted
                            {
                                return self.attend(control);
                            }
                        }
                        Err(error) => {
                            let _ = send(&control, &Report::Failed(error), TIMEOUT);
                        }
                    }
                }
                _ => unreachable!(),
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn verify_server_ancestry(server: &Process, holder: &Process) -> Result<(), String> {
    let mut current = server.clone();
    // A launcher may exec the server or spawn it. This dedicated holder
    // owns only that provider tree, including reparented descendants.
    for _ in 0..1024 {
        let stat = std::fs::read(format!("/proc/{}/stat", current.pid))
            .map_err(|error| error.to_string())?;
        let (_, start) = crate::model::agent_recovery::process_identity(&stat)
            .ok_or("Invalid app-server ancestry")?;
        let parent: i32 = std::str::from_utf8(&stat)
            .ok()
            .and_then(|stat| stat.rsplit_once(')'))
            .and_then(|(_, fields)| fields.split_whitespace().nth(1))
            .and_then(|parent| parent.parse().ok())
            .ok_or("Invalid app-server parent")?;
        if start != current.start {
            break;
        }
        if parent == holder.pid && holder.is_current() && server.is_current() {
            return Ok(());
        }
        if parent <= 1 {
            break;
        }
        current = Process::read(parent).map_err(|error| error.to_string())?;
    }
    Err("Codex socket peer is not owned by this native holder".into())
}

#[cfg(target_os = "macos")]
fn verify_server_ancestry(server: &Process, holder: &Process) -> Result<(), String> {
    use crate::pinned_process::PinnedProcess;

    let peer = pin_provider_process(server)?;
    let mut parent = peer.parent_pid().map_err(|error| error.to_string())?;
    let mut child_start = peer.started_ticks();
    // Darwin sends orphaned grandchildren to launchd. A launcher must keep
    // its server within the observed ancestry until the first confirmation.
    for _ in 0..1024 {
        if parent <= 1 {
            break;
        }
        let pin = PinnedProcess::open(parent).map_err(|error| error.to_string())?;
        let start = pin.started_ticks();
        if start > child_start {
            break;
        }
        if parent as i32 == holder.pid {
            if start == holder.start {
                return ensure_provider_live(&peer);
            }
            break;
        }
        parent = pin.parent_pid().map_err(|error| error.to_string())?;
        child_start = start;
    }
    Err("Codex socket peer is not owned by this native holder".into())
}

/// A child exit or control message is the only source of idle wakeups. Reap
/// once before blocking as well, including orphans already pending at startup.
fn wait_for_control(
    fd: RawFd,
    children: &crate::daemon::owned_children::OwnedChildren,
    child_events: &ChildEvents,
) -> io::Result<()> {
    wait_for_control_with_reaper(fd, child_events, children.descendant_events(), || {
        children.reap_exited_descendants()
    })
}

fn wait_for_control_with_reaper(
    fd: RawFd,
    child_events: &ChildEvents,
    descendant_events: Option<RawFd>,
    mut reap: impl FnMut() -> io::Result<()>,
) -> io::Result<()> {
    let mut reported = false;
    let mut inspect_children = || match reap() {
        Ok(()) => reported = false,
        Err(error) => {
            // Inspection grants no release authority. Treat the same transient
            // failure identically before poll and after a child wakeup, and
            // report a continuing failure only once until inspection recovers.
            if !reported {
                eprintln!("Native holder could not reap exited tools: {error}");
                reported = true;
            }
        }
    };
    loop {
        inspect_children();
        let mut poll = [
            libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: child_events.fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: descendant_events.unwrap_or(-1),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: the array and each borrowed descriptor remain live
        // throughout poll. Absent watches use an ignored negative fd. No
        // timer is armed: an idle holder sleeps indefinitely.
        match unsafe { libc::poll(poll.as_mut_ptr(), poll.len() as libc::nfds_t, -1) } {
            result if result > 0 => {
                if poll[1].revents != 0 {
                    child_events.drain()?;
                }
                if poll[1].revents != 0 || poll[2].revents != 0 {
                    // A simultaneous control event must not postpone reaping.
                    inspect_children();
                }
                if poll[0].revents != 0 {
                    return Ok(());
                }
            }
            _ => {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
        }
    }
}

/// Removes even an unregistered startup endpoint, but never a replacement
/// created after this owner's endpoint was retired.
struct Listener {
    socket: UnixListener,
    path: PathBuf,
    device: u64,
    inode: u64,
}

impl Listener {
    fn bind(path: PathBuf) -> Result<Self, String> {
        let socket =
            crate::daemon::holder_registry::bind(&path).map_err(|error| error.to_string())?;
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) => {
                let _ = std::fs::remove_file(path);
                return Err(error.to_string());
            }
        };
        Ok(Self {
            socket,
            path,
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }

    fn retire(&self) -> Result<(), String> {
        match std::fs::symlink_metadata(&self.path) {
            Ok(metadata) if metadata.dev() == self.device && metadata.ino() == self.inode => {
                match std::fs::remove_file(&self.path) {
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    result => result.map_err(|error| error.to_string())?,
                }
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.to_string()),
        }
        Ok(())
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = self.retire();
    }
}

impl Drop for Residence {
    fn drop(&mut self) {
        if self.released.is_some() {
            return;
        }
        // No completion receipt or discovery retirement until every owned
        // descendant is reaped. A stuck child leaves this small owner alive.
        #[cfg(target_os = "linux")]
        while !self
            .child
            .terminate(Duration::from_secs(2))
            .unwrap_or(false)
        {
            std::thread::sleep(Duration::from_millis(100));
        }
        #[cfg(target_os = "macos")]
        self.recover_committed_release();
        // This helper can lose sight of detached work. Bound its final
        // attempt and preserve the discovery record when proof is unavailable.
        #[cfg(target_os = "macos")]
        if !self
            .child
            .terminate(Duration::from_secs(2))
            .unwrap_or(false)
            || !self.child.release_complete()
        {
            return;
        }
        // Only that wait is unbounded. Once the provider is gone, a release
        // that cannot be recorded (its runtime directory removed, say) would
        // otherwise retry forever. Without the receipt, a daemon still
        // settles the close from the ended holder and provider, as for a
        // holder that was killed.
        let deadline = Instant::now() + TIMEOUT;
        while let Err(error) = self.release() {
            if Instant::now() >= deadline {
                eprintln!("Native holder could not record its release: {error}");
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

struct Server(crate::daemon::owned_children::OwnedChildren);
impl std::ops::Deref for Server {
    type Target = crate::daemon::owned_children::OwnedChildren;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl std::ops::DerefMut for Server {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        while !self.terminate(Duration::from_secs(2)).unwrap_or(false) {
            std::thread::sleep(Duration::from_millis(100));
        }
        #[cfg(target_os = "macos")]
        let _ = self.terminate(Duration::from_secs(2));
    }
}

fn authorize(control: &UnixStream, proof: &HostSessionProof) -> Result<(), String> {
    let credentials = peer(control)?;
    let paths = crate::daemon::RuntimePaths::discover().map_err(|error| error.to_string())?;
    let owner =
        crate::daemon::lease_owner(&paths.lock, proof).map_err(|error| error.to_string())?;
    if credentials.uid != crate::daemon::current_uid() || credentials.pid != owner {
        return Err("Native holder caller does not own the daemon lease".into());
    }
    Ok(())
}

/// The peer's credentials. On Darwin the pid is only a candidate, which every
/// caller compares to a process it has already proven.
fn peer(control: &UnixStream) -> Result<crate::pinned_process::PeerCredentials, String> {
    crate::pinned_process::peer_credentials(control).map_err(|error| error.to_string())
}

/// Whether `credentials` name this user and exactly `process`.
fn is_peer(credentials: crate::pinned_process::PeerCredentials, process: &Process) -> bool {
    credentials.uid == crate::daemon::current_uid()
        && u32::try_from(process.pid).is_ok_and(|pid| pid == credentials.pid)
}

fn send(control: &UnixStream, value: &impl Serialize, timeout: Duration) -> Result<(), String> {
    let data = serde_json::to_vec(value).map_err(|error| error.to_string())?;
    if data.len() > MAX_FRAME {
        return Err("Native holder control frame is too large".into());
    }
    let deadline = Instant::now() + timeout;
    for mut bytes in [&(data.len() as u32).to_be_bytes()[..], &data[..]] {
        while !bytes.is_empty() {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .ok_or("Native holder write timed out")?;
            control
                .set_write_timeout(Some(remaining))
                .map_err(|error| error.to_string())?;
            match (&*control).write(bytes) {
                Ok(0) => return Err("Native holder control closed".into()),
                Ok(count) => bytes = &bytes[count..],
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error.to_string()),
            }
        }
    }
    Ok(())
}

fn receive<T: DeserializeOwned>(
    control: &UnixStream,
    timeout: Duration,
) -> Result<Option<T>, String> {
    let deadline = Instant::now() + timeout;
    let mut header = [0; 4];
    if !read_exact(control, &mut header, deadline)? {
        return Ok(None);
    }
    let length = u32::from_be_bytes(header) as usize;
    if length == 0 || length > MAX_FRAME {
        return Err("Invalid native holder control frame length".into());
    }
    let mut data = vec![0; length];
    if !read_exact(control, &mut data, deadline)? {
        return Err("Incomplete native holder control frame".into());
    }
    serde_json::from_slice(&data)
        .map(Some)
        .map_err(|error| error.to_string())
}

/// Old holders acknowledge without descriptors using the same frame format.
fn receive_with_memory(
    control: &UnixStream,
    timeout: Duration,
) -> Result<(Report, Option<MemoryObservation>), String> {
    let (report, descriptors) = crate::descriptor_frame::receive_json_with_fds_until(
        control,
        Instant::now() + timeout,
        MAX_FRAME,
        2,
        crate::descriptor_frame::FrameByteOrder::BigEndian,
    )?;
    let memory = if descriptors.is_empty() {
        None
    } else {
        let [reports, directory] = descriptors
            .try_into()
            .map_err(|_| "Native holder returned incomplete memory observation")?;
        Some(MemoryObservation {
            reports: Some(reports.into()),
            directory: directory.into(),
        })
    };
    Ok((report, memory))
}

fn read_exact(
    control: &UnixStream,
    mut bytes: &mut [u8],
    deadline: Instant,
) -> Result<bool, String> {
    let mut read = false;
    while !bytes.is_empty() {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .ok_or("Native holder read timed out")?;
        crate::descriptor::set_read_timeout_or_hangup(control, Some(remaining))
            .map_err(|error| error.to_string())?;
        match (&*control).read(bytes) {
            Ok(0) if !read => return Ok(false),
            Ok(0) => return Err("Incomplete native holder control frame".into()),
            Ok(count) => {
                read = true;
                bytes = &mut bytes[count..];
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.to_string()),
        }
    }
    Ok(true)
}

#[used]
#[cfg_attr(target_os = "linux", unsafe(link_section = ".init_array"))]
#[cfg_attr(
    target_os = "macos",
    unsafe(link_section = "__DATA,__mod_init_func,mod_init_funcs")
)]
static SERVE: extern "C" fn() = serve_if_requested;

extern "C" fn serve_if_requested() {
    let Some(arguments) = crate::process::command_line() else {
        return;
    };
    let mut arguments = arguments.iter().map(Vec::as_slice).skip(1);
    if arguments.next() != Some(ARGUMENT.as_bytes()) {
        return;
    }
    let fd = arguments
        .next()
        .and_then(|fd| std::str::from_utf8(fd).ok()?.parse::<RawFd>().ok())
        .filter(|fd| *fd > 2);
    let Some(fd) = fd else {
        std::process::exit(2);
    };
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        libc::signal(libc::SIGCHLD, libc::SIG_DFL);
    }
    crate::process::set_name(c"cagents-native");
    if crate::daemon::owned_children::initialize_provider_owner().is_err() {
        std::process::exit(2);
    }
    // Nothing this holder was handed may outlive it in its provider: a
    // provider holding the daemon's end of this channel open would hide the
    // holder's death from the daemon, which then waits on it forever.
    if crate::daemon::seal_inherited_descriptors().is_err() {
        std::process::exit(2);
    }
    let control = unsafe { UnixStream::from_raw_fd(fd) };
    let mut provider_started = false;
    let result = (|| {
        let Some(Request::Spawn {
            protocol: PROTOCOL,
            spawn,
            memory_observation,
        }) = receive(&control, START_TIMEOUT)?
        else {
            return Err("Missing native holder spawn request".to_owned());
        };
        // This is an execed holder, not a post-fork pre_exec hook. Complete
        // scope enrollment before the provider's first process can exist.
        // Divided, so the commands the provider starts can get cgroups of
        // their own once its server is confirmed.
        let residence = crate::daemon::process_scope::enroll_dividing_holder()
            .map_err(|error| format!("Cannot isolate hosted provider: {error}"))
            .and_then(|scope| Residence::start(*spawn, scope, || provider_started = true));
        let mut residence = match residence {
            Ok(residence) => residence,
            Err(error) => {
                // Only startup has no Started response yet. Preserve the
                // original failure on its existing control channel; sending
                // diagnostics grants no ownership or cleanup authority.
                let _ = send(
                    &control,
                    &Report::Failed(format!("Native holder startup failed: {error}")),
                    START_TIMEOUT,
                );
                return Err(error);
            }
        };
        residence.send_with_memory(
            &control,
            &Report::Started {
                protocol: PROTOCOL,
                record: residence.record.clone(),
                directory_pin: true,
                sparing_release: true,
            },
            memory_observation,
            START_TIMEOUT,
        )?;
        if residence.attend(control.try_clone().map_err(|error| error.to_string())?) {
            drop(control);
            while residence.orphan() {}
        }
        #[cfg(target_os = "linux")]
        return Ok(());
        #[cfg(target_os = "macos")]
        return Ok(residence.child.cleanup_proved());
    })();
    #[cfg(target_os = "macos")]
    if provider_started {
        // The watch must cover the whole executed lifetime with no unknown
        // fork. Regular teardown cannot infer that from an empty wait set.
        std::process::exit(if result == Ok(true) {
            CLEANUP_PROVED
        } else {
            i32::from(result.is_err())
        });
    }
    #[cfg(target_os = "linux")]
    let _ = (provider_started, result);
    // Returning from the closure drops Residence/Server, whose teardown waits
    // for ECHILD. This is an explicit receipt, not an inference from PID death.
    std::process::exit(CLEANUP_PROVED);
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "macos")]
    #[test]
    fn app_server_ancestry_requires_the_exact_live_holder() {
        let mut child = Command::new("/bin/cat")
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let socket_peer = Process::read(child.id() as i32).unwrap();
        let owner = Process::read(std::process::id() as i32).unwrap();
        let mut wrong_epoch = owner.clone();
        wrong_epoch.start += 1;
        let exact = verify_server_ancestry(&socket_peer, &owner);
        let reused = verify_server_ancestry(&socket_peer, &wrong_epoch);
        let wrong_tree = verify_server_ancestry(&owner, &socket_peer);
        drop(child.stdin.take());
        child.wait().unwrap();
        assert!(exact.is_ok(), "{exact:?}");
        assert!(reused.is_err());
        assert!(wrong_tree.is_err());
        assert!(verify_server_ancestry(&socket_peer, &owner).is_err());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn confirmed_app_server_can_outlive_its_launcher_and_is_still_closed() {
        const CASE: &str = "CAGENTS_REPARENTED_SERVER_TEST";
        if std::env::var_os(CASE).is_none() {
            let runtime = tempfile::tempdir_in("/private/tmp").unwrap();
            let name = std::thread::current().name().unwrap().to_owned();
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &name, "--nocapture"])
                .env(CASE, "1")
                .env("XDG_RUNTIME_DIR", runtime.path())
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        let workspace = tempfile::tempdir().unwrap();
        let mut source = super::super::tests::recovery().source;
        let boot = crate::daemon::read_boot_id().unwrap();
        source.proof.as_mut().unwrap().boot_id = boot.clone();
        let listener = source.owned_codex_listener.as_mut().unwrap();
        listener.allocator.boot_id = boot;
        let spec = ProcessSpec {
            stdout_noise: None,
            followed: false,
            execution: None,
            messages: None,
            transport: TransportSpec::OwnedUnixWebSocket {
                socket: listener.socket.clone(),
            },
            program: "/usr/bin/python3".into(),
            arguments: vec![
                "-c".into(),
                r#"
import os, pathlib, time
if os.fork() == 0:
    os.setsid()
    pathlib.Path('server').write_text(str(os.getpid()))
    os.execl('/bin/sleep', 'sleep', '20')
deadline = time.monotonic() + 15
while not pathlib.Path('exit-launcher').exists() and time.monotonic() < deadline:
    time.sleep(0.02)
"#
                .into(),
            ],
            working_directory: workspace.path().into(),
            environment: Default::default(),
            unset_environment: Default::default(),
        };
        let paths = crate::daemon::RuntimePaths::discover().unwrap();
        let _lease =
            crate::daemon::HostLease::acquire(&paths, source.proof.as_ref().unwrap()).unwrap();
        let mut holder = spawn(spec, source).unwrap();
        let launcher = holder.identity.record.root.clone();
        let launcher_pin = pin_provider_process(&launcher).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let server = loop {
            if let Ok(pid) = std::fs::read_to_string(workspace.path().join("server"))
                && let Ok(pid) = pid.parse()
            {
                break Process::read(pid).unwrap();
            }
            assert!(
                Instant::now() < deadline,
                "the fixture did not publish the server PID"
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        let server_pin = pin_provider_process(&server).unwrap();
        let thread = uuid::Uuid::new_v4().to_string();
        let confirm = |holder: &mut Holder| {
            holder.confirm(
                thread.clone(),
                super::super::tests::server_identity(),
                server.clone(),
            )
        };
        confirm(&mut holder).unwrap();
        std::fs::write(workspace.path().join("exit-launcher"), b"").unwrap();
        assert!(launcher_pin.wait_for_exit(Duration::from_secs(5)).unwrap());
        confirm(&mut holder).unwrap();
        holder.close_inner(false, DetachedWork::Spare).unwrap();
        assert!(server_pin.reaped().unwrap());
        assert!(launcher_pin.reaped().unwrap());
    }

    #[test]
    fn native_holder_inspect_projects_exact_sources_and_accepts_legacy_requests() {
        #[derive(Serialize, Deserialize)]
        enum LegacyRequest {
            Inspect { proof: HostSessionProof },
        }

        let mut recovery = super::super::tests::recovery();
        recovery
            .source
            .launch
            .recipe
            .environment
            .insert("FIXTURE_LARGE".into(), "x".repeat(64 * 1024));
        let proof = recovery.source.proof.clone().unwrap();
        for rotation in 0..40 {
            let mut former = recovery.source.clone();
            former.proof.as_mut().unwrap().host_incarnation =
                crate::model::HostIncarnation::new(format!("former-{rotation:02}"));
            recovery.previous_sources.push(former);
        }
        let first = recovery.previous_sources[0].clone();
        let mut forged = first.clone();
        forged.launch.recipe.arguments.push("--not-issued".into());
        let request = Request::Inspect {
            proof: proof.clone(),
            sources: Some(vec![first.clone(), forged.clone()]),
            archive_reference: false,
        };
        let legacy: LegacyRequest =
            serde_json::from_slice(&serde_json::to_vec(&request).unwrap()).unwrap();
        assert!(matches!(&legacy, LegacyRequest::Inspect { proof: actual } if actual == &proof));
        assert!(matches!(
            serde_json::from_slice::<Request>(&serde_json::to_vec(&legacy).unwrap()).unwrap(),
            Request::Inspect { sources: None, .. }
        ));

        let Request::Inspect { sources, .. } = request else {
            unreachable!();
        };
        let selected = recovery.select_sources(sources.as_deref(), false).unwrap();
        assert_eq!(selected.source, recovery.source);
        assert_eq!(selected.previous_sources, vec![first]);
        assert!(!selected.recognizes(&forged));
        let mut old_reply = recovery.clone();
        retain_inspected_sources(&mut old_reply, sources.as_deref());
        assert_eq!(old_reply.previous_sources, selected.previous_sources);

        let bytes = |recovery: Recovery| {
            let record = Record {
                version: PROTOCOL,
                build: None,
                kind: Kind::Native,
                application: crate::instance::APPLICATION_ID.into(),
                boot: proof.boot_id.clone(),
                terminal: recovery.source.id,
                holder: Process { pid: 42, start: 1 },
                root: Process { pid: 43, start: 2 },
            };
            serde_json::to_vec(&Report::Inspected {
                protocol: PROTOCOL,
                record,
                recovery,
                exited: false,
                directory_pin: true,
                sparing_release: true,
            })
            .unwrap()
            .len()
        };
        let before = bytes(recovery.select_sources(None, false).unwrap());
        let after = bytes(selected);
        let current_only = bytes(recovery.select_sources(Some(&[]), false).unwrap());
        recovery.previous_sources.truncate(1);
        assert_eq!(
            after,
            bytes(recovery.select_sources(sources.as_deref(), false).unwrap())
        );
        println!(
            "Native holder inspection payload: {before} to {after} bytes ({current_only} current-only)"
        );
        assert!(before > 2 * 1024 * 1024);
        assert!(current_only < 70 * 1024);
        assert!(after < 140 * 1024);
    }

    #[test]
    fn legacy_adopt_json_keeps_exact_source_and_proof_without_claiming_a_new_role() {
        let source = super::super::tests::recovery().source;
        let proof = source.proof.clone().unwrap();
        let legacy = serde_json::json!({"Adopt": {"source": source, "proof": proof}});
        let decoded: Request = serde_json::from_value(legacy.clone()).unwrap();
        let Request::Adopt {
            source: actual,
            proof: actual_proof,
            application,
            only_requested_source,
            memory_observation,
            ..
        } = decoded
        else {
            panic!("legacy request changed operation");
        };
        assert_eq!(actual, source);
        assert_eq!(actual_proof, proof);
        assert!(!only_requested_source);
        assert!(!memory_observation);
        assert!(
            application.is_none(),
            "legacy request invented successor-role authority"
        );
        let mut current = legacy.clone();
        current["Adopt"]["application"] = serde_json::json!(crate::instance::APPLICATION_ID);
        current["Adopt"]["only_requested_source"] = serde_json::json!(true);
        let Request::Adopt {
            source: actual,
            proof: actual_proof,
            application,
            only_requested_source,
            ..
        } = serde_json::from_value::<Request>(current).unwrap()
        else {
            panic!("current request changed operation");
        };
        assert_eq!(actual, source);
        assert_eq!(actual_proof, proof);
        assert!(only_requested_source);
        assert_eq!(
            application.as_deref(),
            Some(crate::instance::APPLICATION_ID)
        );
        let mut missing_proof = legacy;
        missing_proof["Adopt"]
            .as_object_mut()
            .unwrap()
            .remove("proof");
        assert!(serde_json::from_value::<Request>(missing_proof).is_err());
    }

    use super::*;

    #[cfg(target_os = "linux")] // Beneath a private subreaper, which only Linux has.
    #[test]
    fn idle_control_and_orphan_listener_reap_tools_without_reaping_or_killing_provider() {
        const STAGE: &str = "CAGENTS_NATIVE_HOLDER_IDLE_REAPER_TEST";
        if std::env::var_os(STAGE).is_none() {
            let mut fixture = Command::new(std::env::current_exe().unwrap());
            fixture.args([
                "--exact",
                "chat::native_holder::transport::tests::idle_control_and_orphan_listener_reap_tools_without_reaping_or_killing_provider",
                "--nocapture",
            ]).env(STAGE, "1");
            // All libtest threads must inherit the blocked signal. Blocking
            // only this test thread would let the harness consume SIGCHLD.
            unsafe {
                fixture.pre_exec(crate::daemon::child_events::block_sigchld_for_exec);
            }
            let output = fixture.output().unwrap();
            assert!(output.status.success(), "{output:?}");
            return;
        }
        // Isolate subreaper state and wait ownership from the test harness's
        // other tests. The fixture launcher exits without waiting for its tools.
        assert_eq!(unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1) }, 0);
        let child_events = ChildEvents::new().unwrap();
        for orphan in [false, true] {
            let directory = tempfile::tempdir_in("/var/tmp").unwrap();
            let child = Command::new("/bin/sh")
                .args([
                    "-c",
                    "sleep 60 & echo $! > \"$1/live\"; sleep 0.2 & echo $! > \"$1/tool\"",
                    "fixture",
                ])
                .arg(directory.path())
                .process_group(0)
                .spawn()
                .unwrap();
            let mut server = Server(crate::daemon::owned_children::OwnedChildren::new(child));
            crate::test_timing::eventually("the fixture launcher's exit", || server.exited());
            let read_pid = |name| {
                std::fs::read_to_string(directory.path().join(name))
                    .unwrap()
                    .trim()
                    .parse::<i32>()
                    .unwrap()
            };
            let live = Process::read(read_pid("live")).unwrap();
            let tool = read_pid("tool");
            let tool_identity = Process::read(tool).unwrap();

            let observed_tool = tool_identity.clone();
            if orphan {
                let path = directory.path().join("control.sock");
                let listener = crate::descriptor::bind(&path).unwrap();
                let connector = std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(500));
                    let reaped = !observed_tool.is_current();
                    let stream = UnixStream::connect(path).unwrap();
                    assert!(reaped, "orphan was not reaped on SIGCHLD");
                    stream
                });
                wait_for_control(listener.as_raw_fd(), &server, &child_events).unwrap();
                let _peer = connector.join().unwrap();
                let _accepted = crate::descriptor::accept(&listener).unwrap();
            } else {
                let (reader, mut writer) = UnixStream::pair().unwrap();
                let sender = std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(500));
                    assert!(
                        !observed_tool.is_current(),
                        "tool was not reaped on SIGCHLD"
                    );
                    writer.write_all(b"x").unwrap();
                });
                wait_for_control(reader.as_raw_fd(), &server, &child_events).unwrap();
                sender.join().unwrap();
            }

            assert!(server.exited(), "provider leader status was consumed");
            assert!(live.is_current(), "idle reaping killed a live tool");
            let mut status: libc::siginfo_t = unsafe { std::mem::zeroed() };
            assert_eq!(
                unsafe {
                    libc::waitid(
                        libc::P_PID,
                        live.pid as u32,
                        &mut status,
                        libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                    )
                },
                0
            );
            assert_eq!(unsafe { status.si_pid() }, 0, "live tool exited");
            assert_eq!(
                unsafe { libc::waitpid(tool, std::ptr::null_mut(), libc::WNOHANG) },
                -1
            );
            assert_eq!(
                io::Error::last_os_error().raw_os_error(),
                Some(libc::ECHILD)
            );
            assert!(!tool_identity.is_current());
            assert!(server.terminate(Duration::from_secs(2)).unwrap());
            assert!(!live.is_current());
        }
    }

    #[cfg(target_os = "linux")]
    fn assert_live_adopted_fixture_process(process: &Process) {
        assert!(process.is_current(), "fixture child identity changed");
        let stat = std::fs::read_to_string(format!("/proc/{}/stat", process.pid)).unwrap();
        let parent = stat
            .rsplit_once(')')
            .unwrap()
            .1
            .split_whitespace()
            .nth(1)
            .unwrap();
        assert_eq!(
            parent.parse::<u32>().unwrap(),
            std::process::id(),
            "fixture child was not adopted"
        );
        let mut status: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let result = unsafe {
            libc::waitid(
                libc::P_PID,
                process.pid as u32,
                &mut status,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        assert_eq!(
            result,
            0,
            "fixture child observation failed: {}",
            io::Error::last_os_error()
        );
        assert_eq!(
            unsafe { status.si_pid() },
            0,
            "fixture child exited before gate release"
        );
    }

    #[cfg(target_os = "linux")] // Beneath a private subreaper, which only Linux has.
    #[test]
    fn idle_reaping_preserves_a_live_provider_and_its_live_adopted_tool() {
        const STAGE: &str = "CAGENTS_NATIVE_HOLDER_LIVE_REAPER_TEST";
        if std::env::var_os(STAGE).is_none() {
            let mut fixture = Command::new(std::env::current_exe().unwrap());
            fixture
                .args([
                    "--exact",
                    "chat::native_holder::transport::tests::idle_reaping_preserves_a_live_provider_and_its_live_adopted_tool",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env(STAGE, "1");
            // Isolate subreaper/wait ownership and block SIGCHLD in every
            // libtest thread, as in the existing idle-reaper fixture.
            unsafe {
                fixture.pre_exec(crate::daemon::child_events::block_sigchld_for_exec);
            }
            let output = fixture.output().unwrap();
            assert!(output.status.success(), "{output:?}");
            return;
        }
        assert_eq!(unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1) }, 0);
        let child_events = ChildEvents::new().unwrap();
        for orphan in [false, true] {
            let directory = tempfile::tempdir_in("/var/tmp").unwrap();
            // The intermediate shell exits, adopting both tools into this
            // holder. The actual provider leader stays alive. Only the short
            // tool reads the test-owned pipe; no duration determines its exit.
            let script = r#"
while IFS=: read -r field value; do
    if [ "$field" = SigBlk ]; then printf '%s\n' "$value" > "$1/provider-mask"; fi
done < "/proc/$$/status"
/bin/sh -c '
    exec 3<&0
    /bin/sleep 60 </dev/null 3<&- &
    echo $! > "$1/live"
    /bin/sh -c "echo ready > \"\$1/tool-ready\"; read -r token" fixture "$1" <&3 3<&- &
    echo $! > "$1/tool"
' fixture "$1"
echo ready > "$1/ready"
exec /bin/sleep 60
"#;
            // Exercise the production pre-exec mask restoration, not a second
            // test-only unblocking implementation. Other Spawn fields are not
            // consulted by command(); no native registry/provider is opened.
            let spawn = Spawn {
                program: "/bin/sh".into(),
                arguments: vec![
                    "-c".into(),
                    script.into(),
                    "fixture".into(),
                    directory.path().to_str().unwrap().into(),
                ],
                directory: directory.path().to_owned(),
                environment: BTreeMap::new(),
                recovery: super::super::tests::recovery(),
                directory_fd: None,
                indexed_receipts: false,
            };
            let mut child = spawn.command().stdin(Stdio::piped()).spawn().unwrap();
            let mut tool_gate = child.stdin.take().unwrap();
            let mut server = Server(crate::daemon::owned_children::OwnedChildren::new(child));
            let provider = Process::read(server.id()).unwrap();
            let deadline = Instant::now() + Duration::from_secs(3);
            while !directory.path().join("ready").exists()
                || !directory.path().join("tool-ready").exists()
            {
                assert!(!server.exited(), "provider exited during fixture startup");
                assert!(Instant::now() < deadline, "provider fixture did not start");
                std::thread::sleep(Duration::from_millis(5));
            }
            let read_pid = |name| {
                std::fs::read_to_string(directory.path().join(name))
                    .unwrap()
                    .trim()
                    .parse::<i32>()
                    .unwrap()
            };
            let tool = Process::read(read_pid("tool")).unwrap();
            let live = Process::read(read_pid("live")).unwrap();
            for process in [&tool, &live] {
                assert_live_adopted_fixture_process(process);
            }
            let mask = std::fs::read_to_string(directory.path().join("provider-mask")).unwrap();
            let mask = u64::from_str_radix(mask.trim(), 16).unwrap();
            assert_eq!(mask & (1_u64 << (libc::SIGCHLD - 1)), 0);
            assert!(!server.exited(), "provider must be live before idle wait");

            let observed_tool = tool.clone();
            let release_and_observe = move || {
                let released = tool_gate.write_all(b"exit\n").is_ok();
                drop(tool_gate);
                if !released {
                    return false;
                }
                let deadline = Instant::now() + Duration::from_secs(3);
                while observed_tool.is_current() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(5));
                }
                !observed_tool.is_current()
            };
            let reaped = if orphan {
                let path = directory.path().join("control.sock");
                let listener = crate::descriptor::bind(&path).unwrap();
                let connector = std::thread::spawn(move || {
                    let reaped = release_and_observe();
                    // Always wake the real wait path, even on a failed oracle.
                    let stream = UnixStream::connect(path).unwrap();
                    (stream, reaped)
                });
                wait_for_control(listener.as_raw_fd(), &server, &child_events).unwrap();
                let (_peer, reaped) = connector.join().unwrap();
                let _accepted = crate::descriptor::accept(&listener).unwrap();
                reaped
            } else {
                let (reader, mut writer) = UnixStream::pair().unwrap();
                let sender = std::thread::spawn(move || {
                    let reaped = release_and_observe();
                    writer.write_all(b"x").unwrap();
                    reaped
                });
                wait_for_control(reader.as_raw_fd(), &server, &child_events).unwrap();
                sender.join().unwrap()
            };
            assert!(
                reaped,
                "adopted tool was not reaped before control activity"
            );
            assert!(!server.exited(), "idle wait consumed the live provider");
            for process in [&provider, &live] {
                assert!(process.is_current(), "idle reaping changed a live process");
                let mut status: libc::siginfo_t = unsafe { std::mem::zeroed() };
                assert_eq!(
                    unsafe {
                        libc::waitid(
                            libc::P_PID,
                            process.pid as u32,
                            &mut status,
                            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                        )
                    },
                    0
                );
                assert_eq!(unsafe { status.si_pid() }, 0, "live process exited");
            }
            assert_eq!(
                unsafe { libc::waitpid(tool.pid, std::ptr::null_mut(), libc::WNOHANG) },
                -1
            );
            assert_eq!(
                io::Error::last_os_error().raw_os_error(),
                Some(libc::ECHILD)
            );
            assert!(server.terminate(Duration::from_secs(2)).unwrap());
            assert!(!provider.is_current());
            assert!(!live.is_current());
            assert_eq!(
                unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) },
                -1
            );
            assert_eq!(
                io::Error::last_os_error().raw_os_error(),
                Some(libc::ECHILD)
            );
        }
    }

    #[cfg(target_os = "linux")] // Beneath a private subreaper, which only Linux has.
    #[test]
    fn post_child_census_failure_preserves_live_ownership_and_services_control() {
        const STAGE: &str = "CAGENTS_NATIVE_HOLDER_CENSUS_FAILURE_TEST";
        if std::env::var_os(STAGE).is_none() {
            let mut fixture = Command::new(std::env::current_exe().unwrap());
            fixture
                .args([
                    "--exact",
                    "chat::native_holder::transport::tests::post_child_census_failure_preserves_live_ownership_and_services_control",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env(STAGE, "1");
            unsafe {
                fixture.pre_exec(crate::daemon::child_events::block_sigchld_for_exec);
            }
            let output = fixture.output().unwrap();
            assert!(output.status.success(), "{output:?}");
            return;
        }
        assert_eq!(unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1) }, 0);
        let child_events = ChildEvents::new().unwrap();
        for orphan in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let spawn = Spawn {
                program: "/bin/sh".into(),
                arguments: vec![
                    "-c".into(),
                    r#"/bin/sh -c '
                        exec 3<&0
                        /bin/sleep 60 </dev/null 3<&- & echo $! > "$1/live"
                        /bin/sh -c "echo ready > \"\$1/tool-ready\"; read -r token" fixture "$1" <&3 3<&- & echo $! > "$1/tool"
                    ' fixture "$1"
                    echo ready > "$1/ready"
                    exec /bin/sleep 60"#
                        .into(),
                    "fixture".into(),
                    directory.path().to_str().unwrap().into(),
                ],
                directory: directory.path().to_owned(),
                environment: BTreeMap::new(),
                recovery: super::super::tests::recovery(),
                directory_fd: None,
                indexed_receipts: false,
            };
            let mut child = spawn.command().stdin(Stdio::piped()).spawn().unwrap();
            let gate = child.stdin.take().unwrap();
            let mut server = Server(crate::daemon::owned_children::OwnedChildren::new(child));
            let provider = Process::read(server.id()).unwrap();
            let deadline = Instant::now() + Duration::from_secs(3);
            while !directory.path().join("ready").exists()
                || !directory.path().join("tool-ready").exists()
            {
                assert!(!server.exited());
                assert!(Instant::now() < deadline, "provider fixture did not start");
                std::thread::sleep(Duration::from_millis(5));
            }
            let identity = |name| {
                let pid = std::fs::read_to_string(directory.path().join(name))
                    .unwrap()
                    .trim()
                    .parse::<i32>()
                    .unwrap();
                Process::read(pid).unwrap()
            };
            let tool = identity("tool");
            let live = identity("live");
            for process in [&tool, &live] {
                assert_live_adopted_fixture_process(process);
            }
            // Clear setup notifications before inducing the exact child-exit
            // boundary. The short tool still waits for this original pipe.
            child_events.drain().unwrap();
            let listener = orphan
                .then(|| crate::descriptor::bind(directory.path().join("control.sock")).unwrap());
            let (reader, peer) = if let Some(listener) = &listener {
                (
                    None,
                    UnixStream::connect(listener.local_addr().unwrap().as_pathname().unwrap())
                        .unwrap(),
                )
            } else {
                let (reader, peer) = UnixStream::pair().unwrap();
                (Some(reader), peer)
            };
            let fd = listener
                .as_ref()
                .map_or_else(|| reader.as_ref().unwrap().as_raw_fd(), AsRawFd::as_raw_fd);
            let proof = spawn.recovery.source.proof.clone().unwrap();
            send(
                &peer,
                &Request::Inspect {
                    proof: proof.clone(),
                    sources: None,
                    archive_reference: false,
                },
                TIMEOUT,
            )
            .unwrap();
            let mut calls = 0;
            let mut released = false;
            let mut observed_exit = false;
            let mut release_error = None;
            let mut observation_error = None;
            let mut gate = Some(gate);
            let waited = wait_for_control_with_reaper(fd, &child_events, None, || {
                calls += 1;
                if calls == 1 {
                    server.reap_exited_descendants()?;
                    let mut original = gate.take().unwrap();
                    match original.write_all(b"exit\n") {
                        Ok(()) => released = true,
                        Err(error) => release_error = Some(error),
                    }
                    drop(original);
                    let deadline = Instant::now() + Duration::from_secs(3);
                    while released && Instant::now() < deadline {
                        let mut status: libc::siginfo_t = unsafe { std::mem::zeroed() };
                        let result = unsafe {
                            libc::waitid(
                                libc::P_PID,
                                tool.pid as u32,
                                &mut status,
                                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                            )
                        };
                        if result != 0 {
                            observation_error = Some(io::Error::last_os_error());
                            break;
                        }
                        if unsafe { status.si_pid() } == tool.pid {
                            observed_exit = true;
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    return Ok(());
                }
                if calls == 2 {
                    // This is the post-SIGCHLD census, never a control,
                    // authentication, child-event FD or teardown failure.
                    return Err(io::Error::from_raw_os_error(libc::EIO));
                }
                server.reap_exited_descendants()
            });
            assert!(
                waited.is_ok(),
                "inspection failure abandoned control: {waited:?}"
            );
            assert!(
                released,
                "original tool gate write failed: {release_error:?}"
            );
            assert!(
                observed_exit,
                "gated tool exit was not observed: {observation_error:?}"
            );
            assert_eq!(calls, 2, "fault must occur after the real SIGCHLD wake");
            let control = if let Some(listener) = listener {
                crate::descriptor::accept(&listener).unwrap().0
            } else {
                reader.unwrap()
            };
            let Some(Request::Inspect { proof: actual, .. }) = receive(&control, TIMEOUT).unwrap()
            else {
                panic!("the original framed control request was lost");
            };
            assert_eq!(actual, proof);
            let mut stopped: libc::siginfo_t = unsafe { std::mem::zeroed() };
            assert_eq!(
                unsafe {
                    libc::waitid(
                        libc::P_PID,
                        tool.pid as u32,
                        &mut stopped,
                        libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                    )
                },
                0
            );
            assert_eq!(unsafe { stopped.si_pid() }, tool.pid);
            assert!(!server.exited(), "inspection failure consumed the provider");
            for process in [&provider, &live] {
                assert!(
                    process.is_current(),
                    "inspection failure changed a live owner"
                );
                let mut status: libc::siginfo_t = unsafe { std::mem::zeroed() };
                assert_eq!(
                    unsafe {
                        libc::waitid(
                            libc::P_PID,
                            process.pid as u32,
                            &mut status,
                            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                        )
                    },
                    0
                );
                assert_eq!(unsafe { status.si_pid() }, 0);
            }
            // The next genuine control wake retries ordinary reaping, without
            // replacing any owner or manufacturing a completion receipt.
            send(
                &peer,
                &Request::Inspect {
                    proof,
                    sources: None,
                    archive_reference: false,
                },
                TIMEOUT,
            )
            .unwrap();
            wait_for_control(control.as_raw_fd(), &server, &child_events).unwrap();
            assert!(matches!(
                receive(&control, TIMEOUT).unwrap(),
                Some(Request::Inspect { .. })
            ));
            assert_eq!(
                unsafe { libc::waitpid(tool.pid, std::ptr::null_mut(), libc::WNOHANG) },
                -1
            );
            assert_eq!(
                io::Error::last_os_error().raw_os_error(),
                Some(libc::ECHILD)
            );
            assert!(!tool.is_current());
            assert!(provider.is_current() && live.is_current());
            assert!(server.terminate(Duration::from_secs(2)).unwrap());
            assert!(!provider.is_current() && !live.is_current());
            assert_eq!(
                unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) },
                -1
            );
            assert_eq!(
                io::Error::last_os_error().raw_os_error(),
                Some(libc::ECHILD)
            );
        }
    }

    #[cfg(target_os = "linux")] // Requires procfs inspection and proof after the provider forks.
    #[test]
    fn spawned_owner_keeps_exact_server_on_failed_adoption_then_acknowledges_close() {
        use crate::{daemon::codex_temp::cleanup_fixture, test_timing::eventually};
        use std::os::unix::ffi::OsStrExt;

        const STAGE: &str = "CAGENTS_NATIVE_HOLDER_TRANSPORT_TEST";
        if std::env::var_os(STAGE).is_none() {
            let directory = tempfile::tempdir().unwrap();
            let census = directory.path().join("proc");
            std::fs::create_dir(&census).unwrap();
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "chat::native_holder::transport::tests::spawned_owner_keeps_exact_server_on_failed_adoption_then_acknowledges_close", "--nocapture"])
                .env(STAGE, "1").env("XDG_RUNTIME_DIR", directory.path())
                .env("XDG_DATA_HOME", directory.path().join("data"))
                .env(cleanup_fixture::PROC_ROOT, census)
                .output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let mut source = super::super::tests::recovery().source;
        let boot = crate::daemon::read_boot_id().unwrap();
        source.proof.as_mut().unwrap().boot_id = boot.clone();
        source
            .owned_codex_listener
            .as_mut()
            .unwrap()
            .allocator
            .boot_id = boot;
        let socket = source.owned_codex_listener.as_ref().unwrap().socket.clone();
        let working = tempfile::tempdir().unwrap();
        let temp_base = working.path().join("tmp-base");
        std::fs::create_dir(&temp_base).unwrap();
        let context = std::sync::Arc::new(crate::chat::protocol::ExecutionContext::new(Some(
            std::sync::Arc::new(std::fs::File::open(working.path()).unwrap()),
        )));
        let spec = ProcessSpec {
            stdout_noise: None,
            followed: false,
            execution: Some(context.clone()),
            messages: None,
            transport: TransportSpec::OwnedUnixWebSocket { socket },
            // A provider running one command, so its cgroup and release
            // cover the commands a provider starts.
            program: "/bin/sh".into(),
            // Keep the provider shell in place while the test reads its
            // environment. A second exec can race the procfs read.
            arguments: vec![
                "-c".into(),
                "/bin/sleep 60 & command=$!; echo \"$command\" > command.pid; wait \"$command\"; exec /bin/sleep 60".into(),
            ],
            working_directory: working.path().to_owned(),
            environment: BTreeMap::from([("TMPDIR".into(), "tmp-base".into())]),
            unset_environment: Default::default(),
        };
        let paths = crate::daemon::RuntimePaths::discover().unwrap();
        let first = source.proof.clone().unwrap();
        let lease = crate::daemon::HostLease::acquire(&paths, &first).unwrap();
        let limit = crate::descriptor_limit::test_support::raise_with_fixture_limit();
        let mut holder = spawn(spec.clone(), source.clone()).unwrap();
        assert!(
            context.outcome() == LaunchOutcome::Uncertain,
            "holder creation owns the launch before acknowledgment"
        );
        context.installed(); // The fixture now owns the returned Holder.
        let record = registry::evidence(
            &registry::socket(&registry::directory(Kind::Native).unwrap(), source.id),
            Kind::Native,
        )
        .unwrap()
        .unwrap();
        assert!(record.root.is_current());
        let environment = std::fs::read(format!("/proc/{}/environ", record.root.pid)).unwrap();
        let temp = environment
            .split(|byte| *byte == 0)
            .find_map(|entry| entry.strip_prefix(b"TMPDIR="))
            .map(|path| std::path::Path::new(std::ffi::OsStr::from_bytes(path)))
            .unwrap();
        assert_eq!(temp.parent().unwrap(), temp_base.canonicalize().unwrap());
        for key in ["TMP", "TEMP"] {
            let prefix = format!("{key}=");
            assert_eq!(
                environment
                    .split(|byte| *byte == 0)
                    .find_map(|entry| entry.strip_prefix(prefix.as_bytes())),
                Some(temp.as_os_str().as_bytes())
            );
        }
        assert_eq!(std::fs::metadata(temp).unwrap().mode() & 0o777, 0o700);
        std::fs::create_dir(temp.join(".git")).unwrap();
        crate::descriptor_limit::test_support::assert_process_limit(record.root.pid as u32, &limit);
        crate::descriptor_limit::test_support::assert_process_limit(
            record.holder.pid as u32,
            &limit,
        );
        crate::descriptor_limit::test_support::assert_daemon_limit_remains_raised(&limit);
        crate::daemon::process_scope::test_support::assert_separate(
            record.holder.pid as u32,
            record.root.pid as u32,
        );
        assert_eq!(
            std::fs::read_link(format!("/proc/{}/cwd", record.root.pid)).unwrap(),
            working.path()
        );
        let records = registry::discover(
            &registry::directory(Kind::Native).unwrap(),
            &first.boot_id,
            Kind::Native,
        )
        .unwrap();
        assert_eq!(
            records,
            vec![record.clone()],
            "discovery precedes startup acknowledgment"
        );
        let thread = uuid::Uuid::new_v4().to_string();
        holder
            .confirm(
                thread.clone(),
                super::super::tests::server_identity(),
                record.root.clone(),
            )
            .unwrap();
        // The confirmed server's commands get cgroups of their own.
        crate::daemon::process_scope::test_support::assert_commands_apart(record.root.pid as u32);
        holder.preserve();
        let cgroup = |pid: i32| {
            let content = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).unwrap();
            content
                .lines()
                .find_map(|line| line.strip_prefix("0::"))
                .unwrap()
                .to_owned()
        };
        let provider = cgroup(record.root.pid);
        let can_stop_command = if let Some(scope) = provider.strip_suffix("/provider") {
            let command: i32 = std::fs::read_to_string(working.path().join("command.pid"))
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            let command = cgroup(command);
            assert!(
                command
                    .strip_prefix(scope)
                    .is_some_and(|leaf| leaf.starts_with("/command-")),
                "{command} is not a fixture command in {scope}"
            );
            let leaf = std::path::Path::new("/sys/fs/cgroup").join(command.trim_start_matches('/'));
            let path = std::ffi::CString::new(leaf.as_os_str().as_encoded_bytes()).unwrap();
            for name in [c"user.oomd_ooms", c"user.oomd_kill"] {
                // SAFETY: the path, key and one-byte value are valid for this call.
                let result = unsafe {
                    libc::setxattr(path.as_ptr(), name.as_ptr(), b"1".as_ptr().cast(), 1, 0)
                };
                assert_eq!(result, 0, "{}", io::Error::last_os_error());
            }
            std::fs::write(leaf.join("cgroup.kill"), "1").unwrap();
            true
        } else {
            false
        };
        drop(lease);
        let mut successor = first;
        successor.host_incarnation = crate::model::HostIncarnation::new("native-successor");
        assert!(
            inspect(&record, &successor).is_err(),
            "same UID without daemon lease is insufficient"
        );
        let _lease = crate::daemon::HostLease::acquire(&paths, &successor).unwrap();
        let (saved, exited) = inspect(&record, &successor).unwrap();
        assert!(!exited);
        assert_eq!(saved.confirmed_thread.as_ref(), Some(&thread));
        let (uncommitted, _) = adopt(&record, &source, &successor).unwrap();
        drop(uncommitted); // Simulate a failed local actor allocation.
        assert!(record.root.is_current());
        let (mut adopted, saved) = adopt(&record, &source, &successor).unwrap();
        assert_eq!(saved.confirmed_thread.as_ref(), Some(&thread));
        if can_stop_command {
            let mut event = libc::pollfd {
                fd: adopted.command_stop_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            assert!(
                event.fd >= 0,
                "the successor has a command-stop wake descriptor"
            );
            assert_eq!(unsafe { libc::poll(&mut event, 1, 5_000) }, 1);
            assert_ne!(event.revents & libc::POLLIN, 0);
            assert_eq!(
                adopted.take_command_stops(),
                vec![CommandStop {
                    killer: crate::daemon::process_scope::Killer::Oomd,
                    processes: Some(1)
                }]
            );
            assert!(adopted.take_command_stops().is_empty());
            assert!(
                !record.root.exited(),
                "a stopped command leaves Codex running"
            );
            assert!(!adopted.memory_exit());
        }
        assert!(temp.join(".git").is_dir());
        assert_eq!(saved.execution_environment.0["TMPDIR"], "tmp-base");
        let detached = adopted.preserve();
        assert!(record.root.is_current());
        let mut stale = detached.clone();
        stale.proof.host_incarnation = crate::model::HostIncarnation::new("stale-owner");
        assert!(stale.close().is_err());
        assert!(record.root.is_current());
        // This sibling of the holder is outside its subreaper tree. It can
        // still use the directory after the holder has reaped its provider.
        // Give reclamation that real process without a census of the build host.
        let mut outside = Command::new("/bin/cat")
            .env("TMPDIR", temp)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        cleanup_fixture::include_provider(outside.id() as i32);
        detached.close().unwrap();
        assert!(!record.root.is_current());
        let preserved = temp.join(".git").is_dir();
        assert!(outside.wait().unwrap().success());
        assert!(preserved);
        assert!(
            registry::discover(
                &registry::directory(Kind::Native).unwrap(),
                &successor.boot_id,
                Kind::Native
            )
            .unwrap()
            .is_empty()
        );
        // Teardown may finish after the daemon loses the Release reply. Its
        // exact durable receipt must permit retry without guessing from EOF.
        source.proof = Some(successor);
        let mut lost_reply = spawn(spec.clone(), source.clone()).unwrap();
        context.installed();
        let root = lost_reply.identity.record.root.clone();
        let control = lost_reply.control.as_ref().unwrap();
        control.shutdown(std::net::Shutdown::Read).unwrap();
        send(control, &Request::Release, TIMEOUT).unwrap();
        eventually("the exact lost Release receipt", || {
            lost_reply
                .identity
                .receipt(true, DetachedWork::Stop)
                .unwrap()
        });
        lost_reply.close().unwrap();
        assert!(!root.is_current());
        assert!(!lost_reply.identity.consume_receipt().unwrap());
        // Simulate losing local startup installation after the helper created
        // its record. The startup owner consumes its own late receipt too.
        let mut uninstalled = spawn(spec, source).unwrap();
        let root = uninstalled.identity.record.root.clone();
        uninstalled.release_on_drop = false;
        drop(uninstalled);
        eventually("proved startup cleanup", || {
            context.reconcile_cleanup().unwrap() != LaunchOutcome::Uncertain
        });
        assert_eq!(context.outcome(), LaunchOutcome::TeardownProved);
        assert!(!root.is_current());
        assert!(
            std::fs::read_dir(registry::directory(Kind::Native).unwrap())
                .unwrap()
                .all(|entry| entry
                    .unwrap()
                    .path()
                    .extension()
                    .is_none_or(|extension| extension != "closed"))
        );
    }

    #[test]
    fn original_directory_pin_survives_native_adoption_and_path_replacement() {
        const STAGE: &str = "CAGENTS_NATIVE_DIRECTORY_PIN_TEST";
        if std::env::var_os(STAGE).is_none() {
            let root = tempfile::tempdir().unwrap();
            let name = std::thread::current().name().unwrap().to_owned();
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &name, "--nocapture"])
                .env(STAGE, "1")
                .env("XDG_RUNTIME_DIR", root.path())
                .env("XDG_DATA_HOME", root.path().join("data"))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "stdout={} stderr={}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().join("cwd");
        std::fs::create_dir(&cwd).unwrap();
        std::fs::write(cwd.join("marker"), "original").unwrap();
        std::fs::write(
            cwd.join("provider"),
            "#!/bin/sh\nIFS= read -r marker < marker\nprintf '%s' \"$marker\" > observed\nexec /bin/sleep 60\n",
        )
        .unwrap();
        std::fs::set_permissions(cwd.join("provider"), std::fs::Permissions::from_mode(0o700))
            .unwrap();
        struct RestorePermissions([PathBuf; 2]);
        impl Drop for RestorePermissions {
            fn drop(&mut self) {
                for path in &self.0 {
                    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
                }
            }
        }
        let _permissions = RestorePermissions([cwd.clone(), root.path().join("moved")]);
        // Existing executable/file access needs traversal, not list permission.
        std::fs::write(cwd.join("observed"), "").unwrap();
        std::fs::set_permissions(&cwd, std::fs::Permissions::from_mode(0o111)).unwrap();
        let expected = crate::agent_execution::DirectoryIdentity::from_metadata(
            &std::fs::metadata(&cwd).unwrap(),
        );
        let mut source = super::super::tests::recovery().source;
        let boot = crate::daemon::read_boot_id().unwrap();
        source.proof.as_mut().unwrap().boot_id = boot.clone();
        source
            .owned_codex_listener
            .as_mut()
            .unwrap()
            .allocator
            .boot_id = boot;
        source.launch.recipe.program = "./provider".into();
        source.launch.recipe.working_directory = cwd.clone();
        // The published source keeps its exact issued --remote ownership;
        // only the executable ProcessSpec below is the local test fixture.
        assert!(source.owns_codex_listener());
        let mut stripped = source.clone();
        stripped.launch.recipe.arguments.clear();
        assert!(!stripped.owns_codex_listener());
        let spec = ProcessSpec {
            stdout_noise: None,
            followed: false,
            execution: None,
            messages: None,
            transport: TransportSpec::OwnedUnixWebSocket {
                socket: source.owned_codex_listener.as_ref().unwrap().socket.clone(),
            },
            program: "./provider".into(),
            arguments: Vec::new(),
            working_directory: cwd.clone(),
            environment: Default::default(),
            unset_environment: Default::default(),
        };
        let paths = crate::daemon::RuntimePaths::discover().unwrap();
        let proof = source.proof.clone().unwrap();
        let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
        assert_eq!(
            spawn(spec.clone(), stripped).err().as_deref(),
            Some("Native holder has inconsistent ownership evidence"),
            "a source without the issued listener must still fail before provider creation"
        );
        let mut holder = spawn(spec, source.clone()).unwrap();
        let record = holder.identity.record.clone();
        let deadline = Instant::now() + TIMEOUT;
        while std::fs::read_to_string(cwd.join("observed"))
            .ok()
            .as_deref()
            != Some("original")
        {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        std::fs::rename(&cwd, root.path().join("moved")).unwrap();
        std::fs::create_dir(&cwd).unwrap();
        std::fs::write(cwd.join("marker"), "replacement").unwrap();
        // Missing additive capability fields decode as unsupported for old peers.
        let mut legacy = serde_json::to_value(Report::Started {
            protocol: PROTOCOL,
            record: record.clone(),
            directory_pin: true,
            sparing_release: true,
        })
        .unwrap();
        let started = legacy["Started"].as_object_mut().unwrap();
        started.remove("directory_pin");
        started.remove("sparing_release");
        assert!(matches!(
            serde_json::from_value::<Report>(legacy).unwrap(),
            Report::Started {
                directory_pin: false,
                sparing_release: false,
                ..
            }
        ));
        // A legacy capability refuses locally; the original control remains usable.
        holder.directory_pin = false;
        assert!(holder.pinned_launch_directory().is_err());
        holder.directory_pin = true;
        assert_eq!(holder.pinned_launch_directory().unwrap().0, expected);
        let thread = uuid::Uuid::new_v4().to_string();
        holder
            .confirm(
                thread.clone(),
                super::super::tests::server_identity(),
                record.root.clone(),
            )
            .unwrap();
        let detached = holder.preserve();
        struct Cleanup(super::super::Detached);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = self.0.close();
            }
        }
        let _cleanup = Cleanup(detached);
        let (mut adopted, _) = adopt(&record, &source, &proof).unwrap();
        let (identity, pin) = adopted.pinned_launch_directory().unwrap();
        assert_eq!(identity, expected);
        #[cfg(target_os = "linux")]
        assert_ne!(
            unsafe { libc::fcntl(pin.as_raw_fd(), libc::F_GETFL) } & libc::O_PATH,
            0
        );
        let fd = unsafe {
            libc::openat(
                pin.as_raw_fd(),
                c"marker".as_ptr(),
                libc::O_RDONLY | libc::O_CLOEXEC,
            )
        };
        assert!(fd >= 0);
        let mut text = String::new();
        unsafe { std::fs::File::from_raw_fd(fd) }
            .read_to_string(&mut text)
            .unwrap();
        assert_eq!(text, "original");
        assert_eq!(
            std::fs::read_to_string(cwd.join("marker")).unwrap(),
            "replacement"
        );
        // Relay one real holder pin reply, then deliberately expose only a
        // partial header to the client. Timeout must poison this stream without
        // sending Release or losing the real provider's original owner.
        let (control, mut partial) = UnixStream::pair().unwrap();
        let original = adopted.control.replace(control).unwrap();
        adopted.control_peer = Process::read(std::process::id() as i32).unwrap();
        let (finish, release) = std::sync::mpsc::sync_channel(1);
        let relay = std::thread::spawn(move || {
            assert!(matches!(
                receive::<Request>(&partial, TIMEOUT).unwrap(),
                Some(Request::PinnedLaunchDirectory)
            ));
            send(&original, &Request::PinnedLaunchDirectory, TIMEOUT).unwrap();
            let (reply, rights) = crate::descriptor_frame::receive_json_with_fds_until::<
                Result<crate::agent_execution::DirectoryIdentity, String>,
            >(
                &original,
                Instant::now() + TIMEOUT,
                MAX_FRAME,
                1,
                crate::descriptor_frame::FrameByteOrder::BigEndian,
            )
            .unwrap();
            assert_eq!(reply.unwrap(), expected);
            assert_eq!(rights.len(), 1);
            partial.write_all(&20_u32.to_be_bytes()[..2]).unwrap();
            release
                .recv_timeout(TIMEOUT + Duration::from_secs(5))
                .unwrap();
            let mut byte = 0_u8;
            assert_eq!(
                unsafe {
                    libc::recv(
                        partial.as_raw_fd(),
                        (&raw mut byte).cast(),
                        1,
                        libc::MSG_DONTWAIT,
                    )
                },
                -1
            );
            assert_eq!(io::Error::last_os_error().kind(), io::ErrorKind::WouldBlock);
            // Dropping the original control preserves the confirmed holder.
        });
        assert!(adopted.pinned_launch_directory().is_err());
        assert!(adopted.control_poisoned);
        assert!(record.root.is_current());
        assert!(
            adopted
                .confirm(
                    thread,
                    super::super::tests::server_identity(),
                    record.root.clone()
                )
                .unwrap_err()
                .contains("framing")
        );
        assert!(
            adopted
                .update_source(source, None, None)
                .unwrap_err()
                .contains("framing")
        );
        finish.send(()).unwrap();
        relay.join().unwrap();
        assert!(record.root.is_current());
        adopted.close().unwrap();
        assert!(adopted.pinned_launch_directory().is_err());
        assert!(!record.root.is_current());
    }

    #[test]
    fn native_directory_pin_refuses_an_exited_original_before_reap() {
        const STAGE: &str = "CAGENTS_NATIVE_DIRECTORY_EXIT_TEST";
        if std::env::var_os(STAGE).is_none() {
            let root = tempfile::tempdir().unwrap();
            let name = std::thread::current().name().unwrap().to_owned();
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &name, "--nocapture"])
                .env(STAGE, "1")
                .env("XDG_RUNTIME_DIR", root.path())
                .env("XDG_DATA_HOME", root.path().join("data"))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "stdout={} stderr={}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let fifo = directory.path().join("finish");
        use std::os::unix::ffi::OsStrExt;
        let path = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        let mut source = super::super::tests::recovery().source;
        let boot = crate::daemon::read_boot_id().unwrap();
        source.proof.as_mut().unwrap().boot_id = boot.clone();
        source
            .owned_codex_listener
            .as_mut()
            .unwrap()
            .allocator
            .boot_id = boot;
        let spec = ProcessSpec {
            stdout_noise: None,
            followed: false,
            execution: None,
            messages: None,
            transport: TransportSpec::OwnedUnixWebSocket {
                socket: source.owned_codex_listener.as_ref().unwrap().socket.clone(),
            },
            program: "/bin/sh".into(),
            arguments: vec!["-c".into(), "read line < finish".into()],
            working_directory: directory.path().into(),
            environment: Default::default(),
            unset_environment: Default::default(),
        };
        let paths = crate::daemon::RuntimePaths::discover().unwrap();
        let _lease =
            crate::daemon::HostLease::acquire(&paths, source.proof.as_ref().unwrap()).unwrap();
        let mut holder = spawn(spec, source).unwrap();
        let root = holder.identity.record.root.clone();
        holder
            .confirm(
                uuid::Uuid::new_v4().to_string(),
                super::super::tests::server_identity(),
                root.clone(),
            )
            .unwrap();
        assert!(holder.pinned_launch_directory().is_ok());
        let original = pin_provider_process(&root).unwrap();
        ensure_provider_live(&original).unwrap();
        // Nonblocking opens only once the actual original shell is reading.
        use std::os::unix::fs::OpenOptionsExt;
        let deadline = Instant::now() + TIMEOUT;
        let mut writer = loop {
            match std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
                .open(&fifo)
            {
                Ok(writer) => break writer,
                Err(error) if error.raw_os_error() == Some(libc::ENXIO) => {
                    assert!(Instant::now() < deadline);
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("{error}"),
            }
        };
        writer.write_all(b"finish\n").unwrap();
        drop(writer);
        while ensure_provider_live(&original).is_ok() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            root.is_current(),
            "the original zombie is retained by its sole holder"
        );
        assert!(
            holder.pinned_launch_directory().is_err(),
            "process identity alone must not pass a kernel-exited root"
        );
        assert!(
            !holder.control_poisoned,
            "fully consumed semantic refusal is not a framing failure"
        );
        holder.close().unwrap();
        assert!(!root.is_current());
    }

    #[test]
    fn lost_startup_connection_remains_uncertain_without_cleanup_receipt() {
        let (control, peer) = UnixStream::pair().unwrap();
        let outcome = std::sync::Arc::new(std::sync::Mutex::new(LaunchOutcome::Uncertain));
        let owner = StartupOwner {
            control,
            child: std::sync::Mutex::new(None),
            outcome: outcome.clone(),
            receipt: Default::default(),
            retiring: Default::default(),
        };
        drop(peer);
        assert_eq!(owner.cleanup().unwrap(), LaunchOutcome::Uncertain);
        assert_eq!(owner.cleanup().unwrap(), LaunchOutcome::Uncertain);
        // A late exact reaper receipt resolves the same retained owner.
        *outcome.lock().unwrap() = LaunchOutcome::TeardownProved;
        assert_eq!(owner.cleanup().unwrap(), LaunchOutcome::TeardownProved);
    }

    #[test]
    fn failed_provider_spawn_retains_a_proven_cleanup_receipt() {
        const STAGE: &str = "CAGENTS_NATIVE_HOLDER_FAILED_SPAWN_TEST";
        if std::env::var_os(STAGE).is_none() {
            let directory = tempfile::tempdir_in("/var/tmp").unwrap();
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "chat::native_holder::transport::tests::failed_provider_spawn_retains_a_proven_cleanup_receipt", "--nocapture"])
                .env(STAGE, "1")
                .env("XDG_RUNTIME_DIR", directory.path())
                .env("XDG_DATA_HOME", directory.path().join("data"))
                .output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let mut source = super::super::tests::recovery().source;
        let boot = crate::daemon::read_boot_id().unwrap();
        source.proof.as_mut().unwrap().boot_id = boot.clone();
        source
            .owned_codex_listener
            .as_mut()
            .unwrap()
            .allocator
            .boot_id = boot;
        let context = std::sync::Arc::new(crate::chat::protocol::ExecutionContext::default());
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let spec = ProcessSpec {
            stdout_noise: None,
            followed: false,
            execution: Some(context.clone()),
            messages: None,
            transport: TransportSpec::OwnedUnixWebSocket {
                socket: source.owned_codex_listener.as_ref().unwrap().socket.clone(),
            },
            program: directory
                .path()
                .join("missing-provider")
                .to_string_lossy()
                .into_owned(),
            arguments: vec![],
            working_directory: directory.path().to_owned(),
            environment: Default::default(),
            unset_environment: Default::default(),
        };
        let startup_error = spawn(spec, source)
            .err()
            .expect("the missing provider must fail in the actual helper");
        let deadline = Instant::now() + Duration::from_secs(3);
        while context.reconcile_cleanup().unwrap() == LaunchOutcome::Uncertain {
            assert!(
                Instant::now() < deadline,
                "failed startup lost its exact cleanup owner"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(context.outcome(), LaunchOutcome::TeardownProved);
        assert_eq!(
            context.reconcile_cleanup().unwrap(),
            LaunchOutcome::TeardownProved
        );
        assert!(
            registry::discover(
                &registry::directory(Kind::Native).unwrap(),
                &crate::daemon::read_boot_id().unwrap(),
                Kind::Native,
            )
            .unwrap()
            .is_empty()
        );
        assert_eq!(
            startup_error,
            format!(
                "Native holder startup failed: {}",
                io::Error::from_raw_os_error(libc::ENOENT)
            ),
            "the real helper must expose its original spawn failure, not an EOF acknowledgement"
        );
    }

    #[test]
    fn partial_control_frames_obey_one_deadline_and_reject_oversized_allocation() {
        let (reader, mut writer) = UnixStream::pair().unwrap();
        writer.write_all(&10_u32.to_be_bytes()).unwrap();
        writer.write_all(b"{").unwrap();
        // The writer stays open, so only the deadline can end the receive.
        assert!(crate::test_timing::returns(
            "the partial receive",
            move || { receive::<Request>(&reader, Duration::from_millis(30)).is_err() }
        ));
        let (reader, mut writer) = UnixStream::pair().unwrap();
        writer
            .write_all(&((MAX_FRAME + 1) as u32).to_be_bytes())
            .unwrap();
        assert!(
            receive::<Request>(&reader, TIMEOUT)
                .err()
                .unwrap()
                .contains("length")
        );
    }

    /// A holder killed without its receipt, and so never able to answer a
    /// Release, settles its close once its provider is gone too (#2426).
    /// While the provider outlives it, the provider may still be running a
    /// turn, and the close keeps refusing.
    #[test]
    fn a_holder_lost_with_its_provider_settles_its_close() {
        const STAGE: &str = "CAGENTS_NATIVE_HOLDER_LOST_TEST";
        if std::env::var_os(STAGE).is_none() {
            let directory = tempfile::tempdir_in("/var/tmp").unwrap();
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "chat::native_holder::transport::tests::a_holder_lost_with_its_provider_settles_its_close", "--nocapture"])
                .env(STAGE, "1").env("XDG_RUNTIME_DIR", directory.path())
                .env("XDG_DATA_HOME", directory.path().join("data"))
                .output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let mut source = super::super::tests::recovery().source;
        let boot = crate::daemon::read_boot_id().unwrap();
        source.proof.as_mut().unwrap().boot_id = boot.clone();
        source
            .owned_codex_listener
            .as_mut()
            .unwrap()
            .allocator
            .boot_id = boot;
        let socket = source.owned_codex_listener.as_ref().unwrap().socket.clone();
        let working = tempfile::tempdir_in("/var/tmp").unwrap();
        let context = std::sync::Arc::new(crate::chat::protocol::ExecutionContext::new(Some(
            std::sync::Arc::new(std::fs::File::open(working.path()).unwrap()),
        )));
        let spec = ProcessSpec {
            stdout_noise: None,
            followed: false,
            execution: Some(context.clone()),
            messages: None,
            transport: TransportSpec::OwnedUnixWebSocket { socket },
            program: "/bin/sleep".into(),
            arguments: vec!["60".into()],
            working_directory: working.path().to_owned(),
            environment: Default::default(),
            unset_environment: Default::default(),
        };
        let paths = crate::daemon::RuntimePaths::discover().unwrap();
        let proof = source.proof.clone().unwrap();
        let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
        let mut holder = spawn(spec, source.clone()).unwrap();
        context.installed();
        let record = holder.identity.record.clone();
        let kill = |process: &Process| {
            unsafe { libc::kill(process.pid, libc::SIGKILL) };
            let deadline = Instant::now() + Duration::from_secs(10);
            while process.is_current() {
                assert!(Instant::now() < deadline, "the killed process never exited");
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        let evidence = || {
            registry::evidence(
                &registry::socket(&registry::directory(Kind::Native).unwrap(), source.id),
                Kind::Native,
            )
            .unwrap()
        };
        kill(&record.holder);
        assert!(record.root.is_current(), "the provider outlived its holder");
        holder.close_inner(false, DetachedWork::Stop).unwrap_err();
        assert_eq!(evidence(), Some(record.clone()));
        kill(&record.root);
        let result = holder.close_inner(false, DetachedWork::Stop);
        #[cfg(target_os = "linux")]
        {
            result.unwrap();
            assert_eq!(evidence(), None, "its record is retired as discovery would");
        }
        #[cfg(target_os = "macos")]
        {
            result.unwrap_err();
            assert_eq!(
                evidence(),
                Some(record),
                "a dead watcher cannot prove cleanup"
            );
        }
        drop(holder);
    }

    /// A holder whose daemon is lost without a Release still exits once its
    /// provider is stopped, even when it can no longer record the release:
    /// a removed runtime directory once kept one retrying for 20 hours.
    #[test]
    fn a_lost_holder_exits_when_its_release_cannot_be_recorded() {
        const STAGE: &str = "CAGENTS_NATIVE_HOLDER_UNRECORDED_TEST";
        if std::env::var_os(STAGE).is_none() {
            let directory = tempfile::tempdir_in("/var/tmp").unwrap();
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "chat::native_holder::transport::tests::a_lost_holder_exits_when_its_release_cannot_be_recorded", "--nocapture"])
                .env(STAGE, "1").env("XDG_RUNTIME_DIR", directory.path())
                .env("XDG_DATA_HOME", directory.path().join("data"))
                .output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let mut source = super::super::tests::recovery().source;
        let boot = crate::daemon::read_boot_id().unwrap();
        source.proof.as_mut().unwrap().boot_id = boot.clone();
        source
            .owned_codex_listener
            .as_mut()
            .unwrap()
            .allocator
            .boot_id = boot;
        let socket = source.owned_codex_listener.as_ref().unwrap().socket.clone();
        let working = tempfile::tempdir_in("/var/tmp").unwrap();
        let context = std::sync::Arc::new(crate::chat::protocol::ExecutionContext::new(Some(
            std::sync::Arc::new(std::fs::File::open(working.path()).unwrap()),
        )));
        let spec = ProcessSpec {
            stdout_noise: None,
            followed: false,
            execution: Some(context.clone()),
            messages: None,
            transport: TransportSpec::OwnedUnixWebSocket { socket },
            program: "/bin/sleep".into(),
            arguments: vec!["60".into()],
            working_directory: working.path().to_owned(),
            environment: Default::default(),
            unset_environment: Default::default(),
        };
        let mut holder = spawn(spec, source).unwrap();
        context.installed();
        assert!(
            !holder.is_durable(),
            "an unconfirmed server ends with its daemon"
        );
        let record = holder.identity.record.clone();
        // Where the receipt and record would go is gone, as when a test's
        // fixture is removed while its holder is still stopping.
        std::fs::remove_dir_all(registry::directory(Kind::Native).unwrap()).unwrap();
        // The daemon is lost: its control connection closes without a Release.
        holder.release_on_drop = false;
        drop(holder);
        let deadline = Instant::now() + Duration::from_secs(15);
        while record.holder.is_current() {
            if Instant::now() >= deadline {
                // Only processes that are still these exact ones: a reaped
                // root's pid may already belong to something else.
                for process in [&record.holder, &record.root] {
                    if process.is_current() {
                        unsafe { libc::kill(process.pid, libc::SIGKILL) };
                    }
                }
                panic!("the holder kept retrying a release it cannot record");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(record.root.reaped(), "the holder stopped its provider");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn an_explicit_spare_keeps_resume_evidence_separate_from_exact_cleanup() {
        const STAGE: &str = "CAGENTS_NATIVE_SCOPED_SPARE_TEST";
        if std::env::var_os(STAGE).is_none() {
            let directory = tempfile::tempdir_in("/var/tmp").unwrap();
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "chat::native_holder::transport::tests::an_explicit_spare_keeps_resume_evidence_separate_from_exact_cleanup", "--nocapture"])
                .env(STAGE, "1").env("XDG_RUNTIME_DIR", directory.path())
                .env("XDG_DATA_HOME", directory.path().join("data"))
                .output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let mut source = super::super::tests::recovery().source;
        let boot = crate::daemon::read_boot_id().unwrap();
        source.proof.as_mut().unwrap().boot_id = boot.clone();
        let listener = source.owned_codex_listener.as_mut().unwrap();
        listener.allocator.boot_id = boot;
        let socket = listener.socket.clone();
        let working = tempfile::tempdir().unwrap();
        let context = std::sync::Arc::new(crate::chat::protocol::ExecutionContext::new(Some(
            std::sync::Arc::new(std::fs::File::open(working.path()).unwrap()),
        )));
        let proof = source.proof.clone().unwrap();
        let paths = crate::daemon::RuntimePaths::discover().unwrap();
        let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
        let working = working.path();
        let spec = ProcessSpec {
            program: "/bin/sh".into(),
            arguments: vec![
                "-c".into(),
                "/bin/sleep 10 & echo ready > ready; wait".into(),
            ],
            working_directory: working.to_owned(),
            environment: Default::default(),
            unset_environment: Default::default(),
            execution: Some(context.clone()),
            transport: TransportSpec::OwnedUnixWebSocket { socket },
            messages: None,
            stdout_noise: None,
            followed: false,
        };
        let mut holder = spawn(spec, source.clone()).unwrap();
        context.installed();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !working.join("ready").exists() {
            assert!(
                Instant::now() < deadline,
                "provider did not start its child"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let control = holder.control.as_ref().unwrap();
        send(control, &Request::ReleaseSparing, TIMEOUT).unwrap();
        assert!(matches!(
            receive(control, TIMEOUT).unwrap(),
            Some(Report::Failed(_))
        ));
        assert!(holder.identity.record.root.is_current());
        holder.close_inner(true, DetachedWork::Spare).unwrap();
        let receipt = super::super::closed_source(&source, &proof)
            .unwrap()
            .unwrap();
        assert_eq!(receipt.0, holder.identity.record);
        assert!(super::super::closed_source_for_stop(&source, &proof).is_err());
        assert!(holder.identity.receipt(true, DetachedWork::Spare).unwrap());
        assert!(!holder.identity.receipt(true, DetachedWork::Stop).unwrap());
        let startup = super::super::cleanup::Startup {
            terminal: source.id,
            holder: holder.identity.record.holder.clone(),
            proof,
        };
        assert!(!startup.consume().unwrap());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn prepared_update_retires_the_peer_and_preserves_detached_work_without_a_reply() {
        verify_prepared_update_release(false);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn prepared_update_retires_the_peer_after_source_eof_before_release() {
        verify_prepared_update_release(true);
    }

    #[cfg(target_os = "macos")]
    fn verify_prepared_update_release(source_lost_before_release: bool) {
        use crate::upgrade::handoff::{Chat, Checkpoint, Store};
        use std::os::unix::process::CommandExt;

        const STAGE: &str = "CAGENTS_SCOPED_UPDATE_RELEASE_TEST";
        let thread = std::thread::current();
        let test = thread.name().unwrap();
        let dir_key = "CAGENTS_SCOPED_UPDATE_RELEASE_TEST_DIR";
        match std::env::var(STAGE).as_deref() {
            Ok("provider") => {
                let mut server = Command::new("/bin/sleep")
                    .arg("30")
                    .process_group(0)
                    .spawn()
                    .unwrap();
                let mut detached = Command::new("/bin/sleep");
                detached.arg("30");
                // SAFETY: the child just enters a private session before exec.
                unsafe {
                    detached.pre_exec(|| {
                        if libc::setsid() < 0 {
                            return Err(io::Error::last_os_error());
                        }
                        Ok(())
                    })
                };
                #[expect(
                    clippy::zombie_processes,
                    reason = "the detached child must outlive this stage; the parent test stops it through its pinned identity"
                )]
                let detached = detached.spawn().unwrap();
                let working = PathBuf::from(std::env::var_os(dir_key).unwrap());
                std::fs::write(
                    working.join("children.tmp"),
                    format!("{} {}", server.id(), detached.id()),
                )
                .unwrap();
                std::fs::rename(working.join("children.tmp"), working.join("children")).unwrap();
                server.wait().unwrap();
                return;
            }
            Ok("test") => {}
            _ => {
                let directory = tempfile::tempdir_in("/var/tmp").unwrap();
                let home = directory.path().join("home");
                std::fs::create_dir(&home).unwrap();
                let output = Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", test, "--nocapture"])
                    .env("HOME", home)
                    .env(STAGE, "test")
                    .env(dir_key, directory.path())
                    .env("XDG_RUNTIME_DIR", directory.path())
                    .env("XDG_DATA_HOME", directory.path().join("data"))
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
                return;
            }
        }
        let working = PathBuf::from(std::env::var_os(dir_key).unwrap());
        let mut source = super::super::tests::recovery().source;
        let boot = crate::daemon::read_boot_id().unwrap();
        source.proof.as_mut().unwrap().boot_id = boot.clone();
        let listener = source.owned_codex_listener.as_mut().unwrap();
        listener.allocator.boot_id = boot;
        let socket = listener.socket.clone();
        let proof = source.proof.clone().unwrap();
        let paths = crate::daemon::RuntimePaths::discover().unwrap();
        let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
        let context = std::sync::Arc::new(crate::chat::protocol::ExecutionContext::new(Some(
            std::sync::Arc::new(std::fs::File::open(&working).unwrap()),
        )));
        let spec = ProcessSpec {
            program: std::env::current_exe()
                .unwrap()
                .into_os_string()
                .into_string()
                .unwrap(),
            arguments: ["--exact", test, "--nocapture"].map(str::to_owned).into(),
            working_directory: working.clone(),
            environment: [
                (STAGE.to_owned(), "provider".to_owned()),
                (dir_key.to_owned(), working.display().to_string()),
            ]
            .into(),
            unset_environment: Default::default(),
            execution: Some(context.clone()),
            transport: TransportSpec::OwnedUnixWebSocket { socket },
            messages: None,
            stdout_noise: None,
            followed: false,
        };
        let mut holder = spawn(spec, source.clone()).unwrap();
        context.installed();
        let deadline = Instant::now() + Duration::from_secs(5);
        let children = loop {
            if let Ok(children) = std::fs::read_to_string(working.join("children")) {
                break children;
            }
            assert!(
                Instant::now() < deadline,
                "provider did not start its children"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        let mut children = children
            .split_whitespace()
            .map(|pid| Process::read(pid.parse().unwrap()).unwrap());
        let server = children.next().unwrap();
        let detached = children.next().unwrap();
        let pinned_detached = pin_provider_process(&detached).unwrap();
        struct StopDetached(crate::pinned_process::PinnedProcess);
        impl Drop for StopDetached {
            fn drop(&mut self) {
                let _ = self.0.signal(libc::SIGKILL);
            }
        }
        let _cleanup = StopDetached(pinned_detached);
        assert_ne!(server.pid, holder.identity.record.root.pid);
        let foreign = Process::read(std::process::id() as i32).unwrap();
        holder.observe_update_server(&foreign).unwrap_err();
        holder.verify_update_release().unwrap_err();
        holder.observe_update_server(&server).unwrap();
        holder.verify_update_release().unwrap();
        let control = holder.control.take().unwrap();
        if source_lost_before_release {
            let mut launch = source.launch.clone();
            launch.session_id = Some(uuid::Uuid::new_v4().to_string());
            crate::chat::protocol::align_resume_identity(&mut launch).unwrap();
            let mut checkpoint = Checkpoint::new(
                proof.clone(),
                vec![],
                vec![],
                vec![Chat {
                    source: source.clone(),
                    launch,
                    previous_sources: vec![],
                }],
            );
            checkpoint.preserve_carried = true;
            Store::discover().unwrap().save(&checkpoint).unwrap();
        } else {
            send(&control, &Request::ReleasePreparedUpdate, TIMEOUT).unwrap();
        }
        drop(control);
        let deadline = Instant::now() + Duration::from_secs(5);
        while holder.identity.record.holder.is_current() {
            assert!(
                Instant::now() < deadline,
                "prepared holder did not finish after EOF"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        holder.close_for_update().unwrap();
        assert!(server.reaped());
        assert!(holder.identity.record.root.reaped());
        assert!(detached.is_current());
        assert!(holder.identity.update_release_receipt().unwrap());
        let native = registry::directory(Kind::Native).unwrap();
        // Repeat the new receipt namespace beyond the ordinary per-pane scan
        // limit. Exact Stop still sees none of this scoped update evidence.
        for start in 1..=129 {
            std::fs::File::create(native.join(format!("{}-42-{start}.update-release", source.id)))
                .unwrap();
        }
        assert!(
            super::super::closed_source_for_stop(&source, &proof)
                .unwrap()
                .is_none()
        );
    }

    #[cfg(target_os = "linux")] // The fixture asserts reparenting to the holder as a subreaper.
    #[test]
    fn an_ordinary_release_leaves_what_the_provider_leaves() {
        const STAGE: &str = "CAGENTS_NATIVE_HOLDER_SPARING_TEST";
        if std::env::var_os(STAGE).is_none() {
            let directory = tempfile::tempdir_in("/var/tmp").unwrap();
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "chat::native_holder::transport::tests::an_ordinary_release_leaves_what_the_provider_leaves", "--nocapture"])
                .env(STAGE, "1").env("XDG_RUNTIME_DIR", directory.path())
                .env("XDG_DATA_HOME", directory.path().join("data"))
                .output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let mut source = super::super::tests::recovery().source;
        let boot = crate::daemon::read_boot_id().unwrap();
        source.proof.as_mut().unwrap().boot_id = boot.clone();
        source
            .owned_codex_listener
            .as_mut()
            .unwrap()
            .allocator
            .boot_id = boot;
        let socket = source.owned_codex_listener.as_ref().unwrap().socket.clone();
        let working = tempfile::tempdir_in("/var/tmp").unwrap();
        let context = std::sync::Arc::new(crate::chat::protocol::ExecutionContext::new(Some(
            std::sync::Arc::new(std::fs::File::open(working.path()).unwrap()),
        )));
        let fixture = crate::daemon::owned_children::test_support::provider_with_detached_work(
            working.path(),
        );
        let spec = ProcessSpec {
            stdout_noise: None,
            followed: false,
            execution: Some(context.clone()),
            messages: None,
            transport: TransportSpec::OwnedUnixWebSocket { socket },
            program: fixture.get_program().to_str().unwrap().into(),
            arguments: fixture
                .get_args()
                .map(|argument| argument.to_str().unwrap().into())
                .collect(),
            working_directory: working.path().to_owned(),
            environment: Default::default(),
            unset_environment: Default::default(),
        };
        let paths = crate::daemon::RuntimePaths::discover().unwrap();
        let proof = source.proof.clone().unwrap();
        let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
        let mut holder = spawn(spec, source).unwrap();
        context.installed();
        assert!(holder.sparing_release);
        let holder_pid = holder.identity.record.holder.pid;
        let work = crate::daemon::owned_children::test_support::detached_work_under(
            working.path(),
            holder_pid,
        );
        let (detached, running, left) = (work.detached, work.running, work.left);
        let detached = Process::read(detached).unwrap();
        let running = Process::read(running).unwrap();
        let left = Process::read(left).unwrap();
        let holder_process = holder.identity.record.holder.clone();
        holder.close_inner(false, DetachedWork::Spare).unwrap();
        // Through the holder's own exit, after its last teardown.
        let deadline = Instant::now() + Duration::from_secs(10);
        while holder_process.is_current() {
            assert!(Instant::now() < deadline, "the holder did not exit");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            running.reaped(),
            "the provider stopped its own command as it quit"
        );
        assert!(
            [&detached, &left].into_iter().all(|process| {
                process.is_current()
                    && crate::daemon::owned_children::test_support::alive(process.pid)
            }),
            "what the provider leaves running keeps running"
        );
        for process in [detached, left] {
            unsafe { libc::kill(process.pid, libc::SIGKILL) };
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn timed_park_requires_the_holder_capability_and_survives_a_lost_reply() {
        use crate::{account::scope::LaunchAccountScope, agent::Provider};

        const STAGE: &str = "CAGENTS_NATIVE_TIMED_PARK_TEST";
        if std::env::var_os(STAGE).is_none() {
            let name = std::thread::current().name().unwrap().to_owned();
            for legacy in [false, true] {
                let directory = tempfile::tempdir_in("/var/tmp").unwrap();
                let mut fixture = Command::new(std::env::current_exe().unwrap());
                fixture
                    .args(["--exact", &name, "--nocapture"])
                    .env(STAGE, "1")
                    .env("XDG_RUNTIME_DIR", directory.path())
                    .env("XDG_DATA_HOME", directory.path().join("data"));
                if legacy {
                    fixture.env(LEGACY_CODEX_HELPER_TEST, "1");
                }
                let output = fixture.output().unwrap();
                assert!(
                    output.status.success(),
                    "legacy={legacy}\n{}\n{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr),
                );
            }
            return;
        }

        let workspace = tempfile::tempdir_in("/var/tmp").unwrap();
        let mut source = super::super::tests::recovery().source;
        let boot = crate::daemon::read_boot_id().unwrap();
        source.proof.as_mut().unwrap().boot_id = boot.clone();
        let listener = source.owned_codex_listener.as_mut().unwrap();
        listener.allocator.boot_id = boot;
        let thread = uuid::Uuid::new_v4().to_string();
        source.launch.session_id = Some(thread.clone());
        let spec = ProcessSpec {
            transport: TransportSpec::OwnedUnixWebSocket {
                socket: listener.socket.clone(),
            },
            ..ProcessSpec::from(&crate::model::LaunchRecipe {
                program: "/usr/bin/sleep".into(),
                arguments: vec!["15".into()],
                working_directory: workspace.path().into(),
                environment: Default::default(),
                unset_environment: Default::default(),
            })
        };
        let paths = crate::daemon::RuntimePaths::discover().unwrap();
        let proof = source.proof.clone().unwrap();
        let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
        let mut holder = spawn(spec, source.clone()).unwrap();
        let server = holder.identity.record.root.clone();
        let identity = super::super::tests::server_identity();
        let provider_version = super::super::verified_codex_version(&identity.user_agent)
            .unwrap()
            .to_owned();
        holder
            .confirm(thread.clone(), identity, server.clone())
            .unwrap();
        source.native_continuity = crate::chat::NativeContinuity::Durable { provider_version };

        let scope = LaunchAccountScope {
            provider: Provider::Codex,
            canonical_home: workspace.path().into(),
            device: 1,
            inode: 2,
            registered_id: None,
            purge_ids: vec![],
        };
        let launch = super::super::CodexParkedLaunch::capture(&scope, &BTreeMap::new());
        let park = |thread| {
            launch.park(
                thread,
                Some("fixture-model".into()),
                Some("medium".into()),
                serde_json::from_value(serde_json::json!({
                    "approval": "on-request",
                    "sandbox": {"type": "workspaceWrite"},
                    "service_tier": null
                }))
                .unwrap(),
            )
        };
        let parked = park(thread);
        let capable = holder_releases_codex_helpers();
        assert_eq!(holder.can_park_codex_on_idle(), capable);
        if capable {
            let control = holder.control.take().unwrap();
            let wrong = Request::ReleaseParked(Box::new(park("another-thread".into())));
            send(&control, &wrong, TIMEOUT).unwrap();
            assert!(matches!(
                receive(&control, TIMEOUT).unwrap(),
                Some(Report::Failed(_))
            ));
            assert!(server.is_current());
            send(
                &control,
                &Request::ReleaseParked(Box::new(parked.clone())),
                TIMEOUT,
            )
            .unwrap();
            // The holder must persist the settings without a daemon reading
            // the reply or writing to the receipt.
            drop(control);
            holder.pending_codex_park = Some(parked.clone());
            holder.release_on_drop = false;
        } else {
            assert!(
                holder
                    .close_with_parked_proof(false, DetachedWork::Spare, Some(&parked))
                    .is_err()
            );
            assert!(server.is_current());
            holder.close_inner(true, DetachedWork::Spare).unwrap();
        }

        let deadline = Instant::now() + TIMEOUT;
        while holder.identity.record.holder.is_current() {
            assert!(Instant::now() < deadline, "the holder did not exit");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(server.reaped());
        if capable {
            // Runtime teardown retries with the usual flags after the actor
            // has gone. The retained exact owner must keep the timed receipt.
            holder.close_inner(false, DetachedWork::Spare).unwrap();
            holder.close_inner(false, DetachedWork::Spare).unwrap();
        }
        assert!(
            super::super::closed_source(&source, &proof)
                .unwrap()
                .is_some()
        );
        assert!(
            super::super::parked_codex_source(&source, &proof).unwrap()
                == capable.then_some(parked)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn sparing_close_reaps_the_bundled_codex_repl_but_spares_a_user_command() {
        const STAGE: &str = "CAGENTS_NATIVE_HOLDER_REPL_TEST";
        if std::env::var_os(STAGE).is_none() {
            let name = std::thread::current().name().unwrap().to_owned();
            for legacy in [false, true] {
                let directory = tempfile::tempdir_in("/var/tmp").unwrap();
                let mut fixture = Command::new(std::env::current_exe().unwrap());
                fixture
                    .args(["--exact", &name, "--nocapture"])
                    .env(STAGE, "1")
                    .env("XDG_RUNTIME_DIR", directory.path())
                    .env("XDG_DATA_HOME", directory.path().join("data"));
                if legacy {
                    fixture.env(LEGACY_CODEX_HELPER_TEST, "1");
                }
                let output = fixture.output().unwrap();
                assert!(
                    output.status.success(),
                    "legacy={legacy}\n{}\n{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr),
                );
            }
            return;
        }

        let workspace = tempfile::tempdir_in("/var/tmp").unwrap();
        let repl = workspace.path().join("cua_node/bin/node_repl");
        std::fs::create_dir_all(repl.parent().unwrap()).unwrap();
        std::fs::copy("/usr/bin/sleep", &repl).unwrap();
        let mut source = super::super::tests::recovery().source;
        let boot = crate::daemon::read_boot_id().unwrap();
        source.proof.as_mut().unwrap().boot_id = boot.clone();
        let listener = source.owned_codex_listener.as_mut().unwrap();
        listener.allocator.boot_id = boot;
        let spec = ProcessSpec {
            stdout_noise: None,
            followed: false,
            execution: None,
            messages: None,
            transport: TransportSpec::OwnedUnixWebSocket {
                socket: listener.socket.clone(),
            },
            program: "/usr/bin/python3".into(),
            arguments: vec![
                "-c".into(),
                r#"
import pathlib, subprocess, time
program = 'cua_node/bin/node_repl'
helper = subprocess.Popen([program, '20'], stdin=subprocess.PIPE, stdout=subprocess.PIPE, process_group=0)
command = subprocess.Popen([program, '20'], stdin=subprocess.PIPE, stdout=subprocess.PIPE, start_new_session=True)
pathlib.Path('children.pending').write_text(f'{helper.pid} {command.pid}')
pathlib.Path('children.pending').rename('children')
time.sleep(20)
"#.into(),
            ],
            working_directory: workspace.path().into(),
            environment: Default::default(),
            unset_environment: Default::default(),
        };
        let paths = crate::daemon::RuntimePaths::discover().unwrap();
        let _lease =
            crate::daemon::HostLease::acquire(&paths, source.proof.as_ref().unwrap()).unwrap();
        let mut holder = spawn(spec, source).unwrap();
        let server = holder.identity.record.root.clone();
        assert_eq!(
            super::super::cleanup::supports_capability(&holder.identity.record, CODEX_HELPER_SPARE),
            holder_releases_codex_helpers()
        );
        // The runtime records its WebSocket peer before confirming the thread.
        holder.observe_server(server.clone());
        holder
            .confirm(
                uuid::Uuid::new_v4().to_string(),
                super::super::tests::server_identity(),
                server.clone(),
            )
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let children = loop {
            if let Ok(children) = std::fs::read_to_string(workspace.path().join("children")) {
                break children;
            }
            assert!(
                Instant::now() < deadline,
                "the provider did not start its children"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        let mut children = children
            .split_whitespace()
            .map(|pid| Process::read(pid.parse().unwrap()).unwrap());
        let helper = children.next().unwrap();
        let helper_pin = pin_provider_process(&helper).unwrap();
        let command = children.next().unwrap();
        struct EndCommand(crate::pinned_process::PinnedProcess);
        impl Drop for EndCommand {
            fn drop(&mut self) {
                let _ = self.0.signal(libc::SIGKILL);
            }
        }
        let command = EndCommand(pin_provider_process(&command).unwrap());
        assert_eq!(
            codex_helpers::node_repls(&server).as_slice(),
            std::slice::from_ref(&helper)
        );

        holder.close_inner(false, DetachedWork::Spare).unwrap();
        assert!(server.reaped());
        assert!(helper_pin.exited().unwrap());
        if holder_releases_codex_helpers() {
            assert!(helper.reaped());
        }
        assert!(!command.0.exited().unwrap());
    }

    #[cfg(target_os = "linux")] // Beneath a private subreaper, which only Linux has.
    #[test]
    fn subreaper_close_reaps_tools_that_left_the_original_group() {
        const STAGE: &str = "CAGENTS_NATIVE_HOLDER_SUBREAPER_TEST";
        if std::env::var_os(STAGE).is_none() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "chat::native_holder::transport::tests::subreaper_close_reaps_tools_that_left_the_original_group", "--nocapture"])
                .env(STAGE, "1").output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        assert_eq!(unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1) }, 0);
        let directory = tempfile::tempdir().unwrap();
        let ready = directory.path().join("ready");
        let child = Command::new("/bin/sh")
            .args([
                "-c",
                "setsid sh -c 'echo $$ > \"$1\"; exec sleep 60' fixture \"$1\" & wait",
                "fixture",
            ])
            .arg(&ready)
            .process_group(0)
            .spawn()
            .unwrap();
        let mut server = Server(crate::daemon::owned_children::OwnedChildren::new(child));
        let deadline = Instant::now() + Duration::from_secs(3);
        let descendant = loop {
            if let Some(pid) = std::fs::read_to_string(&ready)
                .ok()
                .and_then(|raw| raw.trim().parse::<i32>().ok())
            {
                break pid;
            }
            assert!(
                Instant::now() < deadline,
                "provider tool never became ready"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        let identity = Process::read(descendant).unwrap();
        assert!(server.terminate(Duration::from_secs(2)).unwrap());
        assert!(!identity.is_current());
        let mut status = 0;
        assert_eq!(unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) }, -1);
        assert_eq!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
    }
}
