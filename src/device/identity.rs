//! Stable daemon identity and the first connection that binds a saved label.

use super::{Device, persist_binding, read_configuration, sync_bindings_file};
use std::{
    fmt, io,
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct DeviceId(Uuid);

impl fmt::Display for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl std::str::FromStr for DeviceId {
    type Err = uuid::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        value.parse().map(Self)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum IdentityError {
    #[error(
        "Device {name:?} reported ID {actual}, but its saved ID is {expected}. Check where its SSH alias points. Use a new device name to connect to a different daemon."
    )]
    Mismatch {
        name: String,
        expected: DeviceId,
        actual: DeviceId,
    },
    #[error(
        "Device {name:?} did not report its saved ID {expected}. Check where its SSH alias points and update that daemon before reconnecting."
    )]
    Missing { name: String, expected: DeviceId },
    #[error(
        "A device connection came through a bridge that no connected device owns. Reconnect the device."
    )]
    Unowned,
    #[error("Could not verify the saved identity of device {name:?}: {source}")]
    Configuration { name: String, source: io::Error },
}

pub(super) struct Binding {
    configuration: PathBuf,
    id: OnceLock<DeviceId>,
    mirrored: AtomicBool,
}

/// A device's ID as this process knows it; see [`Binding::known`].
#[derive(Clone, Copy)]
pub(super) struct KnownId {
    id: DeviceId,
    /// The bindings file held it too, where a version from before device IDs
    /// leaves it.
    mirrored: bool,
}

impl KnownId {
    /// Whether the profile, now saved with `saved`, is still of this device.
    /// An ID gone from the profile alone was dropped by such a version; one
    /// gone from both went with the device it was for.
    pub(super) fn still_saved_as(self, saved: Option<DeviceId>) -> bool {
        saved.map_or(!self.mirrored, |saved| saved == self.id)
    }
}

impl Binding {
    #[cfg(test)]
    pub(super) fn new(configuration: PathBuf, id: Option<DeviceId>) -> Self {
        Self::with_mirror_state(configuration, id, false)
    }

    pub(super) fn with_mirror_state(
        configuration: PathBuf,
        id: Option<DeviceId>,
        mirrored: bool,
    ) -> Self {
        Self {
            configuration,
            id: id.map_or_else(OnceLock::new, OnceLock::from),
            mirrored: AtomicBool::new(mirrored),
        }
    }

    pub(super) fn expected(&self) -> Option<DeviceId> {
        self.id.get().copied()
    }

    pub(super) fn configuration(&self) -> &Path {
        &self.configuration
    }

    pub(super) fn known(&self) -> Option<KnownId> {
        self.expected().map(|id| KnownId {
            id,
            mirrored: self.mirrored.load(Ordering::Acquire),
        })
    }

    /// The saved device ID, consulting configuration if this process has not
    /// yet observed a binding for `profile`.
    pub(super) fn refresh_expected(&self, profile: &Device) -> Result<Option<DeviceId>, io::Error> {
        if let Some(expected) = self.expected() {
            return Ok(Some(expected));
        }
        let config = read_configuration(&self.configuration)?;
        let saved = config
            .document
            .devices
            .into_iter()
            .find(|saved| saved.connects_with(profile))
            .ok_or_else(|| {
                io::Error::other(
                    "the profile changed while connecting. Reopen the device from its current profile.",
                )
            })?;
        saved.refuse_conflict()?;
        if let Some(expected) = saved.device_id {
            let mirrored = config.bindings.bindings.get(&profile.name).copied() == Some(expected);
            let actual = *self.id.get_or_init(|| expected);
            if actual == expected && mirrored {
                self.mirrored.store(true, Ordering::Release);
            }
            return Ok(Some(actual));
        }
        Ok(None)
    }

    pub(super) fn check(
        &self,
        profile: &Device,
        reported: Option<DeviceId>,
    ) -> Result<(), IdentityError> {
        if let Some(expected) = self.expected() {
            if !self.mirrored.load(Ordering::Acquire) {
                self.mirror_binding(profile, expected);
            }
            return check_report(profile, expected, reported);
        }
        self.bind(profile, reported)
    }

    fn mirror_binding(&self, profile: &Device, expected: DeviceId) {
        let result = (|| -> io::Result<()> {
            let target = super::configuration_target(&self.configuration)?;
            let _lock = super::lock_configuration(&target)?;
            let mut config = read_configuration(&target)?;
            let Some(saved) = config
                .document
                .devices
                .iter_mut()
                .find(|saved| saved.connects_with(profile))
            else {
                return Ok(());
            };
            saved.refuse_conflict()?;
            // Preserve the trusted binding even if a pre-identity build
            // stripped `device_id` from `devices.json` before this handshake.
            if saved.device_id.is_none() {
                saved.device_id = Some(expected);
            }
            if saved.device_id == Some(expected) {
                sync_bindings_file(&target, &config)?;
            }
            Ok(())
        })();
        match result {
            Ok(()) => self.mirrored.store(true, Ordering::Release),
            Err(error) => {
                tracing::warn!(
                    device = %profile.name,
                    %error,
                    "could not mirror saved device binding to device-bindings.json"
                );
            }
        }
    }

    fn bind(&self, profile: &Device, reported: Option<DeviceId>) -> Result<(), IdentityError> {
        let configuration_error = |source| IdentityError::Configuration {
            name: profile.name.clone(),
            source,
        };
        let target =
            super::configuration_target(&self.configuration).map_err(configuration_error)?;
        // A legacy reply needs no write or lock. A modern reply binds the profile
        // under the same lock as profile saves and other windows' first connects.
        let _lock = reported
            .map(|_| super::lock_configuration(&target))
            .transpose()
            .map_err(configuration_error)?;
        let mut config = read_configuration(&target).map_err(configuration_error)?;
        let saved = config
            .document
            .devices
            .iter_mut()
            .find(|saved| saved.connects_with(profile))
            .ok_or_else(|| configuration_error(io::Error::other(
                "the profile changed while connecting. Reopen the device from its current profile.",
            )))?;
        saved.refuse_conflict().map_err(configuration_error)?;
        if let Some(expected) = saved.device_id {
            let mirrored = config.bindings.bindings.get(&profile.name).copied() == Some(expected);
            if mirrored {
                self.mirrored.store(true, Ordering::Release);
            } else if reported.is_some() {
                if let Err(error) = sync_bindings_file(&target, &config) {
                    tracing::warn!(
                        device = %profile.name,
                        %error,
                        "could not mirror saved device binding to device-bindings.json"
                    );
                } else {
                    self.mirrored.store(true, Ordering::Release);
                }
            }
            let _ = self.id.set(expected);
            return check_report(profile, expected, reported);
        }
        if let Some(id) = reported {
            saved.device_id = Some(id);
            persist_binding(&target, &config).map_err(configuration_error)?;
            self.mirrored.store(true, Ordering::Release);
            let _ = self.id.set(id);
        }
        Ok(())
    }
}

fn check_report(
    profile: &Device,
    expected: DeviceId,
    reported: Option<DeviceId>,
) -> Result<(), IdentityError> {
    let name = || profile.name.clone();
    match reported {
        Some(actual) if actual == expected => Ok(()),
        Some(actual) => Err(IdentityError::Mismatch {
            name: name(),
            expected,
            actual,
        }),
        None => Err(IdentityError::Missing {
            name: name(),
            expected,
        }),
    }
}

/// Whether local handshakes ask this computer's daemon for its ID. Off, they
/// write exactly the frames they always have.
static LOCAL_OFFERED: AtomicBool = AtomicBool::new(false);
/// What this computer's daemon last reported, while [`LOCAL_OFFERED`].
static LOCAL_ID: Mutex<Option<DeviceId>> = Mutex::new(None);

/// Have this process learn the ID of this computer's daemon, which a window
/// showing several devices needs to name this one. From now on every local
/// control and native chat handshake asks for it, and
/// [`super::DeviceEndpoint::device_id`] of [`super::DeviceEndpoint::LOCAL`]
/// returns what the daemon last reported. Nothing turns it off again.
pub fn offer_local_identity() {
    LOCAL_OFFERED.store(true, Ordering::Release);
}

/// This computer's daemon's ID, as the most recent local control or native
/// chat handshake reported it: only as fresh as that handshake. `None` until
/// one has, and after a daemon that reports none answered.
pub(super) fn local_id() -> Option<DeviceId> {
    *LOCAL_ID.lock().unwrap_or_else(|p| p.into_inner())
}

/// This computer's daemon's ID, asking that daemon in one control handshake
/// whenever the ID is unknown, including after an older daemon answered
/// without one. A known ID is returned without connecting. It never starts
/// the daemon and
/// blocks for at most a handshake, so call it off the UI thread. Asking opts
/// this process in, as [`offer_local_identity`] does, so the answer is kept
/// current afterwards. `Ok(None)` is a daemon that reports no ID.
pub fn resolve_local_device_id() -> Result<Option<DeviceId>, crate::control::ControlError> {
    offer_local_identity();
    if let Some(id) = local_id() {
        return Ok(Some(id));
    }
    let socket = crate::terminal::ipc::local_daemon_socket_path()
        .map_err(crate::control::ControlError::Connect)?;
    // The handshake records the ID it reports.
    Ok(crate::control::ControlClient::connect(&socket)?.device_id())
}

/// A handshake with this computer's daemon, in a process that asks for its ID.
pub(crate) struct LocalHandshake(());

/// Keep `id` as this computer's daemon's, as a local handshake does, for a
/// fixture that runs in a process of its own.
#[cfg(all(feature = "test-support", feature = "ui"))]
pub(super) fn record_local_id_for_fixture(id: Option<DeviceId>) {
    LocalHandshake(()).record(id);
}

impl LocalHandshake {
    /// Keep what the daemon reported to a handshake that offered
    /// [`Capability::DeviceIdentity`](crate::terminal_ipc::capabilities::Capability::DeviceIdentity).
    ///
    /// The latest report wins. A daemon of this computer may legitimately
    /// change its ID: one installed afresh, or started with other data, answers
    /// on the same socket with a new one. Unlike a remote device's, the local
    /// socket is this user's own, so a change is not refused; it replaces the
    /// old ID, and a daemon that reports none, such as an older one, makes the
    /// ID unknown rather than leaving its predecessor's standing. A reply the
    /// replaced daemon sent just before it went may still land last; the
    /// next handshake corrects it.
    pub(crate) fn record(self, reported: Option<DeviceId>) {
        let previous = std::mem::replace(
            &mut *LOCAL_ID.lock().unwrap_or_else(|p| p.into_inner()),
            reported,
        );
        if previous != reported {
            tracing::info!(
                previous = ?previous.map(|id| id.to_string()),
                current = ?reported.map(|id| id.to_string()),
                "this computer's daemon reported a different device ID"
            );
        }
    }
}

/// The local identity policy of `stream`: `Some` only once this process
/// offers the local identity and the stream reaches this computer's daemon
/// socket, as [`super::DeviceEndpoint::LOCAL`] resolves it. A bridge, a
/// socket pair or another daemon's socket is never this computer's daemon.
pub(crate) fn local_handshake(stream: &UnixStream) -> Option<LocalHandshake> {
    if !LOCAL_OFFERED.load(Ordering::Acquire) {
        return None;
    }
    let peer = stream.peer_addr().ok()?;
    let local = crate::terminal::ipc::local_daemon_socket_path().ok()?;
    (peer.as_pathname()? == local).then_some(LocalHandshake(()))
}

#[cfg(any(feature = "host", feature = "ui"))]
const SAVED_ID: &str = "device-id";

/// The ID the daemon that keeps its state in `data` reports.
#[cfg(any(feature = "host", feature = "ui"))]
pub(crate) fn read_saved(data: &std::path::Path) -> io::Result<DeviceId> {
    use std::io::Read;
    let file = crate::secure_file::open_existing_private_file_readonly(&data.join(SAVED_ID))?;
    let mut text = String::new();
    file.take(38).read_to_string(&mut text)?;
    if text.len() > 37 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "device-id is too long",
        ));
    }
    text.trim()
        .parse()
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

/// This computer's saved ID, or a new one where none was saved. A file whose
/// bytes are no ID (cut short by a power loss, for example) cannot give the
/// old one back: it is kept beside the new ID as `device-id.damaged`, and
/// computers that saved the old ID refuse this one until they are set up again.
///
/// # Errors
///
/// Returns an error if the file is unsafe or cannot be read or written.
#[cfg(feature = "host")]
#[doc(hidden)]
pub fn load_or_create(data: &std::path::Path) -> io::Result<DeviceId> {
    use std::{fs, io::Write};
    match read_saved(data) {
        Ok(id) => return Ok(id),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) if error.kind() == io::ErrorKind::InvalidData => {
            tracing::error!(
                %error,
                "this computer's saved device ID is damaged; it gets a new one, and computers that connect to it must be set up again"
            );
            fs::rename(data.join(SAVED_ID), data.join("device-id.damaged"))?;
        }
        Err(error) => return Err(error),
    }
    crate::secure_file::prepare_private_directory(data)?;
    let id = DeviceId(Uuid::new_v4());
    let mut file = tempfile::NamedTempFile::new_in(data)?;
    writeln!(file, "{id}")?;
    file.as_file().sync_all()?;
    match file.persist_noclobber(data.join(SAVED_ID)) {
        Ok(_) => {
            fs::File::open(data)?.sync_all()?;
            Ok(id)
        }
        Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => read_saved(data),
        Err(error) => Err(error.error),
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::read_devices;
    use super::*;
    use crate::{
        control::{ControlClient, ControlError},
        model::{BootId, HostIncarnation, HostSessionId, HostSessionProof},
        terminal_ipc::{
            ClientEnvelope, PROTOCOL_VERSION, ServerEnvelope, ServerMessage, ServerResponse,
            capabilities::{Capabilities, Capability, read_hello},
            write_frame,
        },
    };
    use std::{
        fs,
        os::unix::net::{UnixListener, UnixStream},
        process::Command,
        thread,
        time::Duration,
    };

    /// Keep `id` as this computer's daemon's, as a local handshake does.
    /// Process-wide, so only for a test that runs [`in_child`].
    pub(in crate::device) fn record_local_id(id: Option<DeviceId>) {
        LocalHandshake(()).record(id);
    }

    /// Run `test` in a child process with its own device registry and an
    /// empty device configuration.
    pub(in crate::device) fn in_child(name: &str, test: impl FnOnce(PathBuf)) {
        const CHILD: &str = "CAGENTS_TEST_DEVICE_IDENTITY_CONFIG";
        let Some(configuration) = std::env::var_os(CHILD).map(PathBuf::from) else {
            let config = tempfile::tempdir().unwrap();
            let result = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name, "--nocapture"])
                .env(CHILD, config.path().join("devices.json"))
                // This computer's daemon socket is a fixture's too.
                .env("XDG_RUNTIME_DIR", config.path().join("runtime"))
                .output()
                .unwrap();
            assert!(
                result.status.success()
                    && String::from_utf8_lossy(&result.stdout).contains("1 passed"),
                "{}{}",
                String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr)
            );
            return;
        };
        test(configuration);
    }

    fn profile(name: &str) -> Device {
        Device {
            name: name.into(),
            host: name.into(),
            executable: "cagents".into(),
        }
    }

    #[test]
    fn a_remote_hello_binds_the_label_and_refuses_a_different_daemon() {
        in_child(
            "device::identity::tests::a_remote_hello_binds_the_label_and_refuses_a_different_daemon",
            |configuration| {
                use super::super::{ConnectionContext, REGISTRY};
                let profile = profile("fixture");
                super::super::save_to_path(&configuration, profile.clone()).unwrap();
                REGISTRY
                    .select_primary(ConnectionContext::with_binding(
                        profile,
                        Some(Binding::new(configuration.clone(), None)),
                    ))
                    .unwrap_or_else(|_| panic!("the fixture must own the device selection"));
                let bridge = || Bridge::owned_by("fixture");

                let id = DeviceId(Uuid::new_v4());
                let other = DeviceId(Uuid::new_v4());

                // The old daemon replies with the original Connected frame.
                assert_eq!(bridge().connect(None).unwrap().device_id(), None);
                assert_eq!(read_devices(&configuration).unwrap()[0].device_id, None);

                assert_eq!(bridge().connect(Some(id)).unwrap().device_id(), Some(id));
                assert_eq!(read_devices(&configuration).unwrap()[0].device_id, Some(id));
                assert_eq!(bridge().connect(Some(id)).unwrap().device_id(), Some(id));

                assert!(matches!(
                    bridge().connect(Some(other)),
                    Err(ControlError::DeviceIdentity(IdentityError::Mismatch { expected, actual, .. }))
                        if expected == id && actual == other
                ));
                assert!(matches!(
                    bridge().connect(None),
                    Err(ControlError::DeviceIdentity(IdentityError::Missing { expected, .. }))
                        if expected == id
                ));
                assert_eq!(read_devices(&configuration).unwrap()[0].device_id, Some(id));
            },
        );
    }

    #[test]
    fn first_bind_preserves_unrelated_registry_and_profile_fields() {
        in_child(
            "device::identity::tests::first_bind_preserves_unrelated_registry_and_profile_fields",
            |configuration| {
                use super::super::REGISTRY;
                let other_id = DeviceId(Uuid::new_v4());
                let build_id = DeviceId(Uuid::new_v4());
                let wrong_id = DeviceId(Uuid::new_v4());
                fs::write(
                    &configuration,
                    serde_json::to_vec_pretty(&serde_json::json!({
                        "future_registry_field": ["keep", 2],
                        "devices": [
                            {
                                "name": "build",
                                "host": "build",
                                "executable": "cagents",
                                "carrier": {"kind": "ssh", "host": "future-host", "future_carrier_field": true},
                                "future_device_field": {"nested": 1},
                                "nullable_meta": null
                            },
                            {
                                "name": "other",
                                "host": "other",
                                "executable": "cagents",
                                "device_id": other_id,
                                "other_meta": true
                            }
                        ]
                    }))
                    .unwrap(),
                )
                .unwrap();

                REGISTRY
                    .connect_saved_from(configuration.clone(), "build")
                    .unwrap();
                assert_eq!(
                    Bridge::owned_by("build")
                        .connect(Some(build_id))
                        .unwrap()
                        .device_id(),
                    Some(build_id)
                );

                let written: serde_json::Value =
                    serde_json::from_slice(&fs::read(&configuration).unwrap()).unwrap();
                assert_eq!(
                    written["future_registry_field"],
                    serde_json::json!(["keep", 2])
                );
                assert_eq!(
                    written["devices"][0]["device_id"],
                    serde_json::json!(build_id.to_string())
                );
                assert_eq!(
                    written["devices"][0]["carrier"],
                    serde_json::json!({"kind": "ssh", "host": "future-host", "future_carrier_field": true})
                );
                assert_eq!(
                    written["devices"][0]["future_device_field"],
                    serde_json::json!({"nested": 1})
                );
                assert_eq!(
                    written["devices"][0]["nullable_meta"],
                    serde_json::Value::Null
                );
                assert_eq!(
                    written["devices"][1]["device_id"],
                    serde_json::json!(other_id.to_string())
                );
                assert_eq!(written["devices"][1]["other_meta"], serde_json::json!(true));

                assert!(matches!(
                    Bridge::owned_by("build").connect(Some(wrong_id)),
                    Err(ControlError::DeviceIdentity(IdentityError::Mismatch { expected, actual, .. }))
                        if expected == build_id && actual == wrong_id
                ));
            },
        );
    }

    #[test]
    fn older_client_rewrite_cannot_allow_rebinding_a_saved_name() {
        in_child(
            "device::identity::tests::older_client_rewrite_cannot_allow_rebinding_a_saved_name",
            |configuration| {
                use super::super::REGISTRY;
                let bound_id = DeviceId(Uuid::new_v4());
                let migrated_id = DeviceId(Uuid::new_v4());
                let imposter_id = DeviceId(Uuid::new_v4());
                let added_id = DeviceId(Uuid::new_v4());

                // "build" starts unbound and binds on first connect; "migrated"
                // starts with a #7672-style device_id in devices.json only.
                fs::write(
                    &configuration,
                    serde_json::to_vec_pretty(&serde_json::json!({
                        "devices": [
                            {"name": "build", "host": "build", "executable": "cagents"},
                            {
                                "name": "migrated",
                                "host": "migrated",
                                "executable": "cagents",
                                "device_id": migrated_id
                            }
                        ]
                    }))
                    .unwrap(),
                )
                .unwrap();

                REGISTRY
                    .connect_saved_from(configuration.clone(), "build")
                    .unwrap();
                REGISTRY
                    .connect_saved_from(configuration.clone(), "migrated")
                    .unwrap();
                assert_eq!(
                    Bridge::owned_by("build")
                        .connect(Some(bound_id))
                        .unwrap()
                        .device_id(),
                    Some(bound_id)
                );
                assert_eq!(
                    Bridge::owned_by("migrated")
                        .connect(Some(migrated_id))
                        .unwrap()
                        .device_id(),
                    Some(migrated_id)
                );

                // Simulate an older pre-identity build adding "added" and
                // dropping device_id from every entry when rewriting devices.json.
                fs::write(
                    &configuration,
                    serde_json::to_vec_pretty(&serde_json::json!({
                        "devices": [
                            {"name": "added", "host": "added", "executable": "cagents"},
                            {"name": "build", "host": "build", "executable": "cagents"},
                            {"name": "migrated", "host": "migrated", "executable": "cagents"}
                        ]
                    }))
                    .unwrap(),
                )
                .unwrap();

                // Fresh bindings loaded from disk (as in a new process) still
                // enforce the saved IDs for "build" and "migrated".
                let reloaded = read_devices(&configuration).unwrap();
                let build_saved = reloaded
                    .iter()
                    .find(|saved| saved.device.name == "build")
                    .unwrap();
                assert_eq!(build_saved.device_id, Some(bound_id));
                let build_binding =
                    Binding::with_mirror_state(configuration.clone(), build_saved.device_id, true);
                assert!(matches!(
                    build_binding.check(&build_saved.device, Some(imposter_id)),
                    Err(IdentityError::Mismatch { expected, actual, .. })
                        if expected == bound_id && actual == imposter_id
                ));
                assert!(matches!(
                    build_binding.check(&build_saved.device, None),
                    Err(IdentityError::Missing { expected, .. }) if expected == bound_id
                ));
                assert!(
                    build_binding
                        .check(&build_saved.device, Some(bound_id))
                        .is_ok()
                );

                let migrated_saved = reloaded
                    .iter()
                    .find(|saved| saved.device.name == "migrated")
                    .unwrap();
                assert_eq!(migrated_saved.device_id, Some(migrated_id));
                let migrated_binding = Binding::with_mirror_state(
                    configuration.clone(),
                    migrated_saved.device_id,
                    true,
                );
                assert!(matches!(
                    migrated_binding.check(&migrated_saved.device, Some(imposter_id)),
                    Err(IdentityError::Mismatch { expected, actual, .. })
                        if expected == migrated_id && actual == imposter_id
                ));
                assert!(
                    migrated_binding
                        .check(&migrated_saved.device, Some(migrated_id))
                        .is_ok()
                );

                // The profile newly added by the older build can still bind.
                REGISTRY
                    .connect_saved_from(configuration.clone(), "added")
                    .unwrap();
                assert_eq!(
                    Bridge::owned_by("added")
                        .connect(Some(added_id))
                        .unwrap()
                        .device_id(),
                    Some(added_id)
                );
                assert_eq!(
                    read_devices(&configuration)
                        .unwrap()
                        .into_iter()
                        .find(|saved| saved.device.name == "added")
                        .unwrap()
                        .device_id,
                    Some(added_id)
                );

                // Even if a pre-identity build strips device_id after startup
                // loaded a #7672-only binding and the first handshake mismatches,
                // mirroring still preserves the trusted ID in device-bindings.json.
                let mismatch_dir = tempfile::tempdir().unwrap();
                let mismatch_config = mismatch_dir.path().join("devices.json");
                let trusted_id = DeviceId(Uuid::new_v4());
                let stripped = serde_json::json!({
                    "devices": [{"name": "box", "host": "box", "executable": "cagents"}]
                });
                fs::write(&mismatch_config, serde_json::to_vec(&stripped).unwrap()).unwrap();
                let binding =
                    Binding::with_mirror_state(mismatch_config.clone(), Some(trusted_id), false);
                assert!(matches!(
                    binding.check(&profile("box"), Some(imposter_id)),
                    Err(IdentityError::Mismatch { expected, actual, .. })
                        if expected == trusted_id && actual == imposter_id
                ));
                assert_eq!(
                    read_devices(&mismatch_config).unwrap()[0].device_id,
                    Some(trusted_id)
                );
            },
        );
    }

    #[test]
    fn first_bind_succeeds_for_a_legacy_registry_at_the_size_limit() {
        in_child(
            "device::identity::tests::first_bind_succeeds_for_a_legacy_registry_at_the_size_limit",
            |configuration| {
                use super::super::{MAX_CONFIGURATION_BYTES, REGISTRY};
                let id = DeviceId(Uuid::new_v4());
                let other = DeviceId(Uuid::new_v4());

                // Build a compact legacy devices.json occupying all 64 KiB
                // with zero excess whitespace so adding device_id in place
                // would exceed the 64 KiB reader limit.
                let prefix = br#"{"devices":[{"name":"tight","host":"tight","executable":"cagents","meta":""#;
                let suffix = br#""}]}"#;
                let pad_len = MAX_CONFIGURATION_BYTES - prefix.len() - suffix.len();
                let mut exact = Vec::with_capacity(MAX_CONFIGURATION_BYTES);
                exact.extend_from_slice(prefix);
                exact.resize(prefix.len() + pad_len, b'a');
                exact.extend_from_slice(suffix);
                assert_eq!(exact.len(), MAX_CONFIGURATION_BYTES);
                fs::write(&configuration, &exact).unwrap();

                REGISTRY
                    .connect_saved_from(configuration.clone(), "tight")
                    .unwrap();
                assert_eq!(
                    Bridge::owned_by("tight")
                        .connect(Some(id))
                        .unwrap()
                        .device_id(),
                    Some(id)
                );

                // devices.json stays untouched at 64 KiB, while the binding
                // is persisted and enforced across fresh loads.
                assert_eq!(fs::read(&configuration).unwrap(), exact);
                let reloaded = read_devices(&configuration).unwrap();
                assert_eq!(reloaded[0].device_id, Some(id));
                let fresh_binding =
                    Binding::with_mirror_state(configuration.clone(), reloaded[0].device_id, true);
                assert!(matches!(
                    fresh_binding.check(&reloaded[0].device, Some(other)),
                    Err(IdentityError::Mismatch { expected, actual, .. })
                        if expected == id && actual == other
                ));
                assert!(matches!(
                    fresh_binding.check(&reloaded[0].device, None),
                    Err(IdentityError::Missing { expected, .. }) if expected == id
                ));
                assert!(fresh_binding.check(&reloaded[0].device, Some(id)).is_ok());

                // A whitespace-padded 64 KiB legacy file also binds cleanly
                // and preserves its unrelated metadata.
                let padded_dir = tempfile::tempdir().unwrap();
                let padded_path = padded_dir.path().join("devices.json");
                let mut padded =
                    br#"{"keep":1,"devices":[{"name":"padded","host":"padded","meta":"ok"}]}"#
                        .to_vec();
                padded.resize(MAX_CONFIGURATION_BYTES, b' ');
                assert_eq!(padded.len(), MAX_CONFIGURATION_BYTES);
                fs::write(&padded_path, &padded).unwrap();

                let padded_id = DeviceId(Uuid::new_v4());
                let padded_profile = profile("padded");
                let padded_binding = Binding::new(padded_path.clone(), None);
                assert!(
                    padded_binding
                        .check(&padded_profile, Some(padded_id))
                        .is_ok()
                );
                let written: serde_json::Value =
                    serde_json::from_slice(&fs::read(&padded_path).unwrap()).unwrap();
                assert_eq!(written["keep"], serde_json::json!(1));
                assert_eq!(written["devices"][0]["meta"], serde_json::json!("ok"));
                assert_eq!(
                    written["devices"][0]["device_id"],
                    serde_json::json!(padded_id.to_string())
                );
            },
        );
    }

    /// Two saved devices connected in one process each verify replies against
    /// their own binding, whichever is the primary.
    #[test]
    fn each_bridge_verifies_the_identity_of_the_device_that_owns_it() {
        in_child(
            "device::identity::tests::each_bridge_verifies_the_identity_of_the_device_that_owns_it",
            |configuration| {
                use super::super::REGISTRY;
                let laptop = DeviceId(Uuid::new_v4());
                let fw16 = DeviceId(Uuid::new_v4());
                for (name, id) in [("laptop", laptop), ("fw16", fw16)] {
                    super::super::save_to_path(&configuration, profile(name)).unwrap();
                    let mut devices = read_devices(&configuration).unwrap();
                    devices
                        .iter_mut()
                        .find(|saved| saved.device.name == name)
                        .unwrap()
                        .device_id = Some(id);
                    super::super::write_devices(&configuration, devices).unwrap();
                }
                let connect = |name| REGISTRY.connect_saved_from(configuration.clone(), name);

                let first = connect("laptop").unwrap();
                let second = connect("fw16").unwrap();
                assert_ne!(first, second);
                assert_eq!(connect("fw16").unwrap(), second);
                assert!(connect("absent").is_err());
                assert_eq!(REGISTRY.remote_by_id(laptop), Some(first));
                assert_eq!(REGISTRY.remote_by_id(fw16), Some(second));
                assert!(!REGISTRY.primary().is_remote());

                // Matching replies on both bridges at once succeed.
                let matching = [("laptop", laptop), ("fw16", fw16)].map(|(name, id)| {
                    let bridge = Bridge::owned_by(name);
                    thread::spawn(move || bridge.connect(Some(id)).map(|client| client.device_id()))
                });
                for (handle, id) in matching.into_iter().zip([laptop, fw16]) {
                    assert_eq!(handle.join().unwrap().unwrap(), Some(id));
                }

                // Swapped replies are refused on both.
                let swapped = [("laptop", fw16), ("fw16", laptop)].map(|(name, id)| {
                    let bridge = Bridge::owned_by(name);
                    thread::spawn(move || bridge.connect(Some(id)).map(|client| client.device_id()))
                });
                for (handle, (expected, actual)) in
                    swapped.into_iter().zip([(laptop, fw16), (fw16, laptop)])
                {
                    assert!(matches!(
                        handle.join().unwrap(),
                        Err(ControlError::DeviceIdentity(IdentityError::Mismatch {
                            expected: e,
                            actual: a,
                            ..
                        })) if e == expected && a == actual
                    ));
                }

                // A bridge-shaped socket that no entry created is refused
                // before its hello is written, whatever its daemon would say.
                assert!(matches!(
                    Bridge::unowned().connect(Some(laptop)),
                    Err(ControlError::DeviceIdentity(IdentityError::Unowned))
                ));
            },
        );
    }

    /// A bridge-shaped socket served by a fixture daemon.
    struct Bridge {
        _root: tempfile::TempDir,
        socket: PathBuf,
    }

    impl Bridge {
        fn unowned() -> Self {
            let root = tempfile::tempdir().unwrap();
            let token = &Uuid::new_v4().simple().to_string()[..12];
            let directory = root.path().join(format!("device-{token}"));
            fs::create_dir(&directory).unwrap();
            Self {
                socket: directory.join("daemon.sock"),
                _root: root,
            }
        }

        /// A bridge directory recorded as created by the entry `name`.
        fn owned_by(name: &str) -> Self {
            let bridge = Self::unowned();
            let context = super::super::REGISTRY
                .remote_by_name(name)
                .and_then(|endpoint| endpoint.0)
                .expect("the device is connected");
            context
                .directories
                .lock()
                .unwrap()
                .push(bridge.socket.parent().unwrap().to_owned());
            bridge
        }

        fn connect(self, id: Option<DeviceId>) -> Result<ControlClient, ControlError> {
            let (result, heard) = serve_one(&self.socket, id);
            let refused = matches!(
                result,
                Err(ControlError::DeviceIdentity(IdentityError::Unowned))
            );
            assert_eq!(
                heard.is_some(),
                !refused,
                "only an owned bridge hears a hello"
            );
            result
        }
    }

    /// What a fixture daemon heard in a hello: the capabilities offered and
    /// the device ID the offer named.
    type Heard = (Capabilities, Option<DeviceId>);

    /// Connect a control client to a [`daemon`] at `socket`. Returns what it
    /// heard, if a hello arrived.
    fn serve_one(
        socket: &std::path::Path,
        id: Option<DeviceId>,
    ) -> (Result<ControlClient, ControlError>, Option<Heard>) {
        let server = daemon(socket, id);
        let result = ControlClient::from_stream(UnixStream::connect(socket).unwrap());
        let heard = server.join().unwrap();
        fs::remove_file(socket).unwrap();
        (result, heard)
    }

    /// A fixture daemon at `socket` that answers one hello with `id` when
    /// offered the identity, as the daemon does, and returns what it heard.
    fn daemon(socket: &std::path::Path, id: Option<DeviceId>) -> thread::JoinHandle<Option<Heard>> {
        let listener = UnixListener::bind(socket).unwrap();
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            // A refused bridge closes without writing a hello.
            let Ok(Some(hello)) =
                read_hello::<ClientEnvelope>(&mut stream, crate::terminal_ipc::MAX_FRAME_BYTES)
            else {
                return None;
            };
            let offer = hello.capabilities.unwrap().unwrap_or_default();
            let heard = (offer, hello.device_id);
            let proof = HostSessionProof {
                host_session_id: HostSessionId::new("fixture-session"),
                boot_id: BootId::new("fixture-boot"),
                host_incarnation: HostIncarnation::new("fixture-incarnation"),
            };
            let reply = ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(hello.envelope.request_id),
                proof: proof.clone(),
                message: ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof,
                        resumed: Vec::new(),
                    },
                },
            };
            if let Some(id) = id {
                let capability = Capability::DeviceIdentity;
                assert!(offer.contains(capability));
                write_frame(
                    &mut stream,
                    &Capabilities::only(capability).with_device_id(reply, Some(id)),
                )
                .unwrap();
            } else {
                write_frame(&mut stream, &reply).unwrap();
            }
            Some(heard)
        })
    }

    /// Local control handshakes write today's hello whether or not the
    /// process asks for this computer's ID, and keep the ID only once it
    /// does: the latest report wins, and a daemon that reports none makes
    /// it unknown. Another socket on this computer is not its daemon.
    #[test]
    fn local_handshakes_learn_this_computers_id_only_once_offered() {
        in_child(
            "device::identity::tests::local_handshakes_learn_this_computers_id_only_once_offered",
            |_| {
                use super::super::{DeviceEndpoint, registry};
                let socket = crate::terminal::ipc::local_daemon_socket_path().unwrap();
                fs::create_dir_all(socket.parent().unwrap()).unwrap();
                let today = (Capabilities::for_control_client(), None);
                let local = |id| {
                    let (result, heard) = serve_one(&socket, id);
                    assert_eq!(heard, Some(today), "the hello is unchanged");
                    result.unwrap().device_id()
                };
                let id = DeviceId(Uuid::new_v4());
                let reinstalled = DeviceId(Uuid::new_v4());

                // Off, a daemon's report is the connection's alone.
                assert_eq!(local(Some(id)), Some(id));
                assert_eq!(DeviceEndpoint::LOCAL.device_id(), None);

                offer_local_identity();
                assert_eq!(local(Some(id)), Some(id));
                assert_eq!(DeviceEndpoint::LOCAL.device_id(), Some(id));
                assert_eq!(registry().primary().device_id(), Some(id));
                assert_eq!(resolve_local_device_id().unwrap(), Some(id));

                // Another daemon's socket records nothing.
                let elsewhere = tempfile::tempdir().unwrap();
                let (other, _) =
                    serve_one(&elsewhere.path().join("daemon.sock"), Some(reinstalled));
                assert_eq!(other.unwrap().device_id(), Some(reinstalled));
                assert_eq!(DeviceEndpoint::LOCAL.device_id(), Some(id));

                assert_eq!(local(Some(reinstalled)), Some(reinstalled));
                assert_eq!(DeviceEndpoint::LOCAL.device_id(), Some(reinstalled));

                // An older daemon answers without an ID.
                assert_eq!(local(None), None);
                assert_eq!(DeviceEndpoint::LOCAL.device_id(), None);
            },
        );
    }

    /// Asking for an unknown local ID makes one handshake with this
    /// computer's daemon, and only then.
    #[test]
    fn resolving_the_local_id_asks_the_daemon_once() {
        in_child(
            "device::identity::tests::resolving_the_local_id_asks_the_daemon_once",
            |_| {
                let socket = crate::terminal::ipc::local_daemon_socket_path().unwrap();
                fs::create_dir_all(socket.parent().unwrap()).unwrap();
                // No daemon is running, and none is started.
                assert!(matches!(
                    resolve_local_device_id(),
                    Err(ControlError::Connect(_))
                ));
                assert!(!socket.exists());

                let id = DeviceId(Uuid::new_v4());
                let server = daemon(&socket, Some(id));
                assert_eq!(resolve_local_device_id().unwrap(), Some(id));
                assert_eq!(
                    server.join().unwrap(),
                    Some((Capabilities::for_control_client(), None))
                );
                fs::remove_file(&socket).unwrap();
                // Known now, it is answered without a daemon.
                assert_eq!(resolve_local_device_id().unwrap(), Some(id));
            },
        );
    }

    #[test]
    fn refresh_expected_observes_bindings_written_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let configuration = dir.path().join("devices.json");
        let saved = profile("fw16");
        super::super::save_to_path(&configuration, saved.clone()).unwrap();

        let binding = Binding::new(configuration.clone(), None);
        assert_eq!(binding.refresh_expected(&saved).unwrap(), None);
        assert_eq!(binding.expected(), None);

        let bound_id = DeviceId(Uuid::new_v4());
        let mut devices = read_devices(&configuration).unwrap();
        devices[0].device_id = Some(bound_id);
        super::super::write_devices(&configuration, devices).unwrap();

        assert_eq!(binding.refresh_expected(&saved).unwrap(), Some(bound_id));
        assert_eq!(binding.expected(), Some(bound_id));

        // Once cached in memory, refresh returns the bound ID without needing disk.
        fs::remove_file(&configuration).unwrap();
        assert_eq!(binding.refresh_expected(&saved).unwrap(), Some(bound_id));

        // An unbound profile whose configuration is unreadable or changed fails refresh.
        let missing = Binding::new(configuration, None);
        assert!(missing.refresh_expected(&saved).is_err());

        // A binding mirrored only in device-bindings.json (when devices.json
        // omits device_id) is also observed on refresh.
        let sidecar_dir = tempfile::tempdir().unwrap();
        let sidecar_config = sidecar_dir.path().join("devices.json");
        let sidecar_profile = profile("sidecar");
        super::super::save_to_path(&sidecar_config, sidecar_profile.clone()).unwrap();
        let sidecar_id = DeviceId(Uuid::new_v4());
        fs::write(
            sidecar_dir.path().join("device-bindings.json"),
            serde_json::to_vec(&serde_json::json!({
                "bindings": { "sidecar": sidecar_id }
            }))
            .unwrap(),
        )
        .unwrap();
        let sidecar_binding = Binding::new(sidecar_config, None);
        assert_eq!(
            sidecar_binding.refresh_expected(&sidecar_profile).unwrap(),
            Some(sidecar_id)
        );
        assert_eq!(sidecar_binding.expected(), Some(sidecar_id));
    }

    /// A profile can change carrier while SSH still connects to its old
    /// `host`, which may be another computer than the carrier leads to.
    #[test]
    fn a_profile_that_changed_carrier_takes_no_identity_from_ssh() {
        let dir = tempfile::tempdir().unwrap();
        let configuration = dir.path().join("devices.json");
        let saved = profile("fw16");
        super::super::save_to_path(&configuration, saved.clone()).unwrap();
        let unbound = Binding::new(configuration.clone(), None);
        let id = DeviceId(Uuid::new_v4());
        let bound = Binding::new(configuration.clone(), Some(id));

        let mut devices = read_devices(&configuration).unwrap();
        devices[0].carrier =
            Some(serde_json::value::RawValue::from_string(r#"{"kind":"link"}"#.into()).unwrap());
        super::super::write_devices(&configuration, devices).unwrap();
        let before = fs::read(&configuration).unwrap();

        assert!(unbound.refresh_expected(&saved).is_err());
        assert!(unbound.check(&saved, Some(id)).is_err());
        assert_eq!(unbound.expected(), None);
        bound.check(&saved, Some(id)).unwrap();
        assert_eq!(fs::read(&configuration).unwrap(), before);
        assert!(!dir.path().join("device-bindings.json").exists());
    }

    /// The IDs can come to differ after a window chose the device.
    #[test]
    fn a_device_whose_saved_ids_differ_takes_neither() {
        let dir = tempfile::tempdir().unwrap();
        let configuration = dir.path().join("devices.json");
        let bindings = dir.path().join("device-bindings.json");
        let saved = profile("fw16");
        let unbound = Binding::new(configuration.clone(), None);
        let (in_registry, in_bindings) = (DeviceId(Uuid::new_v4()), DeviceId(Uuid::new_v4()));
        let unmirrored = Binding::new(configuration.clone(), Some(in_registry));
        let devices = serde_json::json!([{
            "name": "fw16", "host": "fw16", "executable": "cagents", "device_id": in_registry,
        }]);
        let registry_bytes = serde_json::json!({ "devices": devices }).to_string();
        let bindings_bytes = serde_json::json!({ "bindings": { "fw16": in_bindings } }).to_string();
        fs::write(&configuration, &registry_bytes).unwrap();
        fs::write(&bindings, &bindings_bytes).unwrap();

        let differ = "saved IDs of fw16 differ";
        let error = unbound.refresh_expected(&saved).unwrap_err().to_string();
        assert!(error.contains(differ), "{error}");
        for reported in [Some(in_registry), Some(in_bindings), None] {
            let error = unbound.check(&saved, reported).unwrap_err().to_string();
            assert!(error.contains(differ), "{error}");
        }
        assert_eq!(unbound.expected(), None);

        // One that knew the device's ID still goes by it, and leaves both
        // files to the person.
        unmirrored.check(&saved, Some(in_registry)).unwrap();
        assert!(matches!(
            unmirrored.check(&saved, Some(in_bindings)),
            Err(IdentityError::Mismatch { .. })
        ));
        assert!(!unmirrored.known().unwrap().mirrored);
        assert_eq!(fs::read_to_string(&configuration).unwrap(), registry_bytes);
        assert_eq!(fs::read_to_string(&bindings).unwrap(), bindings_bytes);
    }

    #[cfg(feature = "host")]
    #[test]
    fn daemon_id_survives_restarts_and_is_distinct_per_data_directory() {
        let data = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let id = load_or_create(data.path()).unwrap();
        assert_eq!(load_or_create(data.path()).unwrap(), id);
        assert_ne!(load_or_create(other.path()).unwrap(), id);
    }

    #[cfg(feature = "host")]
    #[test]
    fn a_damaged_daemon_id_is_kept_aside_and_replaced_once() {
        let whole = Uuid::new_v4().to_string();
        for damaged in [
            &b""[..],
            &b"corrupt"[..],
            &[0; 37][..],
            &whole.as_bytes()[..20],
        ] {
            let data = tempfile::tempdir().unwrap();
            let old = load_or_create(data.path()).unwrap();
            fs::write(data.path().join("device-id"), damaged).unwrap();
            let new = load_or_create(data.path()).unwrap();
            assert_ne!(new, old);
            assert_eq!(load_or_create(data.path()).unwrap(), new);
            assert_eq!(
                fs::read(data.path().join("device-id.damaged")).unwrap(),
                damaged
            );
        }
    }

    #[cfg(feature = "host")]
    #[test]
    fn an_unsafe_daemon_id_file_is_refused_and_left_alone() {
        let data = tempfile::tempdir().unwrap();
        let elsewhere = data.path().join("elsewhere");
        fs::write(&elsewhere, "corrupt").unwrap();
        std::os::unix::fs::symlink(&elsewhere, data.path().join("device-id")).unwrap();
        assert!(load_or_create(data.path()).is_err());
        assert_eq!(fs::read_to_string(&elsewhere).unwrap(), "corrupt");
        assert!(!data.path().join("device-id.damaged").exists());
    }
}
