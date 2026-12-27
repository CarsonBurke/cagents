//! Bounded local control for the process owner. Provider JSON goes directly
//! between the daemon and app-server; this process never sees a prompt.

use super::{ProjectLimits, Recovery};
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
/// Stays as it is: a holder runs on across updates and the way back, and an
/// earlier version takes no holder with a later number.
const PROTOCOL: u32 = 3;
const TIMEOUT: Duration = Duration::from_secs(5);
// Final teardown during Drop bounds each SQLite busy wait to a slice of this
// window so a single busy lock or transient discovery-removal error still
// gets multiple retries without hanging unboundedly when runtime storage is
// unavailable.
const FINAL_RELEASE_TIMEOUT: Duration = Duration::from_secs(10);
const FINAL_RELEASE_BUSY_SLICE: Duration = Duration::from_secs(2);
// RPCs that fsync durable lineage records to XDG_DATA_HOME need headroom beyond
// the 5s memory-only control budget when the host disk is busy (#8650).
const PERSIST_TIMEOUT: Duration = Duration::from_secs(15);
// Release RPCs wait for SIGTERM grace + SIGKILL reap (`2 * TERMINATE_GRACE`)
// plus close-receipt publication (up to `Store::BUSY_TIMEOUT`) and margin.
const CLOSE_TIMEOUT: Duration = crate::chat::TERMINATE_GRACE
    .saturating_mul(2)
    .saturating_add(Duration::from_secs(15));
const MAX_FRAME: usize = 16 << 20;
/// How long a server may take to end after its socket closed. One still
/// running by then only lost its connection.
const SERVER_EXIT_GRACE: Duration = Duration::from_millis(500);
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
        // Seal every inherited descriptor above stdio before exec so the
        // provider never inherits holder control sockets, watches, or
        // `directory_fd` (which remains open for `fchdir` below and closes on
        // exec). On Linux the helper's signalfd owns SIGCHLD, blocked in every
        // thread; its provider must receive the usual unblocked child-exit
        // signals after exec. Darwin's kqueue blocks nothing, so there this
        // usually has nothing to undo.
        unsafe {
            command.pre_exec(crate::daemon::seal_inherited_descriptors);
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

    /// Whether the server that confirmed this conversation is proved to have
    /// ended, so that nothing is left to hold. One that can't be inspected may
    /// run on, and so may one whose launcher is all that is known here.
    pub(in crate::chat) fn server_ended(&self) -> bool {
        self.durable
            && self.identity.server_process.as_ref().is_some_and(|server| {
                super::super::runtime::wait_for_exact_exit(server, SERVER_EXIT_GRACE)
                    .unwrap_or(false)
            })
    }

    /// How this holder's server ended, or `None` while it runs on. This is
    /// only for what is said: it takes one that can't be inspected for ended,
    /// which [`Self::server_ended`] doesn't.
    pub(in crate::chat) fn provider_exit(&self) -> Option<super::ProviderExit> {
        let server = self
            .identity
            .server_process
            .as_ref()
            .unwrap_or(self.server());
        super::exit::of(&self.identity.record, server, SERVER_EXIT_GRACE)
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
        let report = send(
            control,
            &Request::Confirm {
                thread,
                identity,
                process: process.clone(),
            },
            TIMEOUT,
        )
        .and_then(|()| receive(control, PERSIST_TIMEOUT));
        match report {
            Ok(Some(Report::Confirmed)) => {
                self.identity.server_process = Some(process);
                self.durable = true;
                Ok(())
            }
            Ok(Some(Report::Failed(error))) => Err(error),
            Ok(_) => {
                self.control_poisoned = true;
                Err("Native holder did not acknowledge provider identity".into())
            }
            Err(error) => {
                self.control_poisoned = true;
                Err(error)
            }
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
        let report = send(
            control,
            &Request::UpdateSource {
                source,
                execution_console,
                paired_holder,
            },
            TIMEOUT,
        )
        .and_then(|()| receive(control, PERSIST_TIMEOUT));
        match report {
            Ok(Some(Report::SourceUpdated)) => Ok(()),
            Ok(Some(Report::Failed(error))) => Err(error),
            Ok(_) => {
                self.control_poisoned = true;
                Err("Native holder did not acknowledge paired view ownership".into())
            }
            Err(error) => {
                self.control_poisoned = true;
                Err(error)
            }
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

    pub fn close_retaining_receipt_with(&mut self, detached: DetachedWork) -> Result<(), String> {
        self.close_inner(true, detached)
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
        let report =
            send(control, &request, TIMEOUT).and_then(|()| receive(control, CLOSE_TIMEOUT));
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
                    .and_then(|()| receive::<Report>(control, CLOSE_TIMEOUT))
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

/// `project_limits` go with the server, for whoever takes its conversation up.
pub fn spawn(
    mut spec: ProcessSpec,
    source: Session,
    project_limits: ProjectLimits,
) -> Result<Holder, String> {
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
        project_limits,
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

fn connect(record: &Record, deadline: Instant) -> Result<UnixStream, String> {
    let directory = registry::directory(Kind::Native)?;
    let socket = registry::socket(&directory, record.terminal);
    if registry::recovery_candidate(&socket, Kind::Native)?.as_ref() != Some(record)
        || !record.holder.is_current()
    {
        return Err("Native holder discovery evidence changed".into());
    }
    let control = crate::daemon::holder_registry::connect_until(&socket, deadline)
        .map_err(|error| error.to_string())?;
    let credentials = peer(&control)?;
    if !is_peer(credentials, &record.holder) || !record.holder.is_current() {
        return Err("Native holder endpoint belongs to another process".into());
    }
    Ok(control)
}

pub fn inspect(record: &Record, proof: &HostSessionProof) -> Result<(Recovery, bool), String> {
    inspect_with_capabilities(record, proof, None, None)
        .map(|(recovery, exited, _)| (recovery, exited))
}

/// Return current recovery data and only the exact historical sources named
/// by the caller. An empty query reads just the current source.
pub fn inspect_sources(
    record: &Record,
    proof: &HostSessionProof,
    sources: &[Session],
) -> Result<(Recovery, bool), String> {
    inspect_with_capabilities(record, proof, Some(sources), None)
        .map(|(recovery, exited, _)| (recovery, exited))
}

/// [`inspect_sources`] of a holder that has until `deadline` to answer.
pub fn inspect_sources_until(
    record: &Record,
    proof: &HostSessionProof,
    sources: &[Session],
    deadline: Instant,
) -> Result<(Recovery, bool), String> {
    inspect_with_capabilities(record, proof, Some(sources), Some(deadline))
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
    deadline: Option<Instant>,
) -> Result<(Recovery, bool, Capabilities), String> {
    let within = |longest: Duration| {
        let by = Instant::now() + longest;
        deadline.map_or(by, |deadline| by.min(deadline))
    };
    let send_deadline = within(TIMEOUT);
    let control = connect(record, send_deadline)?;
    send_until(
        &control,
        &Request::Inspect {
            proof: proof.clone(),
            sources: sources.map(<[Session]>::to_vec),
            archive_reference: true,
        },
        send_deadline,
    )?;
    let answer_in = within(PERSIST_TIMEOUT).saturating_duration_since(Instant::now());
    match receive(&control, answer_in)? {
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
        inspect_with_capabilities(record, proof, Some(std::slice::from_ref(source)), None)?;
    if !original.recognizes(source) {
        return Err("Native role transition does not recognize the exact issued source".into());
    }
    let original_role = registry::OriginalRole::authenticated(
        record,
        source.proof.as_ref().ok_or("Native source has no proof")?,
        proof,
    )?;
    let send_deadline = Instant::now() + TIMEOUT;
    let control = connect(record, send_deadline)?;
    if record.is_outdated() {
        tracing::warn!(terminal = %record.terminal, holder_pid = record.holder.pid,
            helper_version = ?record.build.as_ref().map(|build| &build.version),
            daemon_version = crate::version(),
            zombies = ?record.zombie_children().ok(),
            "adopting a native conversation running on an outdated helper");
    }
    send_until(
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
        send_deadline,
    )?;
    let (report, memory) = receive_with_memory(&control, PERSIST_TIMEOUT)?;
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
    exit: super::exit::Watch,
    released: Option<super::cleanup::ReceiptKind>,
    /// Whether teardown has begun signalling the provider, so control loss
    /// must drop `Residence` to finish reaping and publish any accepted
    /// receipt (including a timed Codex park) instead of returning to `orphan`.
    release_started: bool,
    /// Whether a release has stopped the provider, recorded or not.
    provider_stopped: bool,
    /// Whether `finish_release` has already run its bounded final retry loop,
    /// so `Drop` does not repeat a failed final release after `serve_if_requested`.
    final_release_attempted: bool,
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
        let (exit, stderr) = super::exit::Watch::new();
        let mut command = spawn.command();
        command
            .envs(TEMP_ENV_KEYS.map(|key| (key, temp.path())))
            .stderr(stderr);
        let child = match crate::daemon::owned_children::OwnedChildren::spawn(command) {
            Ok(child) => Server(child),
            Err(error) => {
                return Err(error.to_string());
            }
        };
        on_spawn();
        temp.launched();
        let mut build = registry::BuildIdentity::current(Kind::Native);
        build.capabilities.push(super::exit::CAPABILITY.into());
        #[cfg(target_os = "linux")]
        if holder_releases_codex_helpers() {
            build.capabilities.push(CODEX_HELPER_SPARE.into());
            build.capabilities.push(CODEX_TIMED_PARK.into());
        }
        #[cfg(target_os = "macos")]
        build.capabilities.extend([
            super::cleanup::SCOPED_SPARE.into(),
            super::cleanup::UPDATE_RELEASE.into(),
        ]);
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
            exit,
            released: None,
            release_started: false,
            provider_stopped: false,
            final_release_attempted: false,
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

    fn exited(&self) -> bool {
        self.provider_stopped || self.provider_pidfd.exited().unwrap_or(false)
    }

    fn release(&mut self) -> Result<super::cleanup::ReceiptKind, String> {
        self.release_with_busy_timeout(None)
    }

    fn release_with_busy_timeout(
        &mut self,
        busy_timeout: Option<Duration>,
    ) -> Result<super::cleanup::ReceiptKind, String> {
        use super::cleanup::ReceiptKind;
        if let Some(kind) = self.released {
            return Ok(kind);
        }
        self.release_started = true;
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
        self.provider_stopped = true;
        if let Some(temp) = self.temp.take() {
            let path = temp.path().to_path_buf();
            if let Err(error) = temp.close() {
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
            busy_timeout,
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

    fn finish_release(&mut self) -> bool {
        if self.released.is_some() || self.final_release_attempted {
            return self.released.is_some();
        }
        self.final_release_attempted = true;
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
            return false;
        }
        // Only that wait is unbounded. Once the provider is gone, a release
        // that cannot be recorded (its runtime directory removed, say) would
        // otherwise retry forever. Without the receipt, a daemon still
        // settles the close from the ended holder and provider, as for a
        // holder that was killed.
        let deadline = Instant::now() + FINAL_RELEASE_TIMEOUT;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let busy_timeout = remaining.clamp(Duration::from_millis(1), FINAL_RELEASE_BUSY_SLICE);
            match self.release_with_busy_timeout(Some(busy_timeout)) {
                Ok(_) => return true,
                Err(error) => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        eprintln!("Native holder could not record its release: {error}");
                        return false;
                    }
                    std::thread::sleep(Duration::from_millis(100).min(remaining));
                }
            }
        }
    }

    fn pinned_launch_directory(
        &self,
    ) -> Result<(crate::agent_execution::DirectoryIdentity, &std::fs::File), String> {
        if self.released.is_some() || self.release_started {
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

    /// Waits for a message on `fd`, reaping tools and noting how the provider
    /// ended meanwhile.
    fn wait(&self, fd: RawFd) -> io::Result<()> {
        wait_for_control(fd, &self.child, &self.child_events, || {
            self.exit
                .observe(&self.child, &self.record, &self.directory);
        })
    }

    /// Whether to wait for another daemon once this one's connection is gone.
    /// Once teardown has started or the provider is stopped there is nothing to
    /// keep for another daemon, and its socket may be gone too. Ending lets
    /// `finish_release` / [`Drop`] complete reaping and receipt publication.
    fn outlives_control(&self) -> bool {
        self.recovery.is_durable() && !self.provider_stopped && !self.release_started
    }

    fn attend(&mut self, control: UnixStream) -> bool {
        loop {
            if self.wait(control.as_raw_fd()).is_err() {
                return self.outlives_control();
            }
            let request = match receive(&control, TIMEOUT) {
                Ok(Some(request)) => request,
                _ => return self.outlives_control(),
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
                    return self.outlives_control();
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
                                self.exit.confirmed(&self.record, &self.directory);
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
                return self.outlives_control();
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
            if self.wait(self.listener.socket.as_raw_fd()).is_err() {
                return false;
            }
            let (control, _) = match crate::descriptor::accept(&self.listener.socket) {
                Ok(pair) => pair,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                // Giving up here would end the provider.
                Err(error) if crate::descriptor::transient_accept_error(&error) => {
                    std::thread::sleep(Duration::from_millis(100));
                    continue;
                }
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
    mut reaped: impl FnMut(),
) -> io::Result<()> {
    wait_for_control_with_reaper(fd, child_events, children.descendant_events(), || {
        let result = children.reap_exited_descendants();
        reaped();
        result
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
        let _ = self.finish_release();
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
    send_until(control, value, Instant::now() + timeout)
}

fn send_until(
    control: &UnixStream,
    value: &impl Serialize,
    deadline: Instant,
) -> Result<(), String> {
    let data = serde_json::to_vec(value).map_err(|error| error.to_string())?;
    if data.len() > MAX_FRAME {
        return Err("Native holder control frame is too large".into());
    }
    for mut bytes in [&(data.len() as u32).to_be_bytes()[..], &data[..]] {
        while !bytes.is_empty() {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .filter(|remaining| !remaining.is_zero())
                .ok_or("Native holder write timed out")?;
            crate::descriptor::set_write_timeout_or_hangup(control, Some(remaining))
                .map_err(|error| error.to_string())?;
            match (&*control).write(bytes) {
                Ok(0) => return Err("Native holder control closed".into()),
                Ok(count) => bytes = &bytes[count..],
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    if !crate::descriptor::wait_for_activity(
                        control.as_fd(),
                        libc::POLLOUT,
                        Some(deadline),
                    )
                    .map_err(|error| error.to_string())?
                    {
                        return Err("Native holder write timed out".into());
                    }
                }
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
            .filter(|remaining| !remaining.is_zero())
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
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                if !crate::descriptor::wait_for_activity(
                    control.as_fd(),
                    libc::POLLIN,
                    Some(deadline),
                )
                .map_err(|error| error.to_string())?
                {
                    return Err("Native holder read timed out".into());
                }
            }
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
    enum ExitProof {
        Proved,
        #[cfg(target_os = "macos")]
        ReleasedUnproved,
        Failed,
    }
    let result: Result<ExitProof, String> = (|| {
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
        if residence
            .send_with_memory(
                &control,
                &Report::Started {
                    protocol: PROTOCOL,
                    record: residence.record.clone(),
                    directory_pin: true,
                    sparing_release: true,
                },
                memory_observation,
                START_TIMEOUT,
            )
            .is_ok()
            && residence.attend(control.try_clone().map_err(|error| error.to_string())?)
        {
            drop(control);
            while residence.orphan() {}
        }
        let released = residence.finish_release();
        #[cfg(target_os = "linux")]
        let proof = if released {
            ExitProof::Proved
        } else {
            ExitProof::Failed
        };
        #[cfg(target_os = "macos")]
        let proof = if !released {
            ExitProof::Failed
        } else if residence.child.cleanup_proved() {
            ExitProof::Proved
        } else {
            ExitProof::ReleasedUnproved
        };
        Ok(proof)
    })();
    if provider_started {
        let code = match result {
            Ok(ExitProof::Proved) => CLEANUP_PROVED,
            #[cfg(target_os = "macos")]
            Ok(ExitProof::ReleasedUnproved) => 0,
            Ok(ExitProof::Failed) | Err(_) => 1,
        };
        std::process::exit(code);
    }
    // No provider process was spawned; cleanup is vacuously proved.
    std::process::exit(CLEANUP_PROVED);
}

#[cfg(test)]
mod tests;
