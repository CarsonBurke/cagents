//! Stable daemon identity and the first connection that binds a saved label.

use super::{Device, read_devices, write_devices};
use std::{
    fmt, io,
    os::unix::net::UnixStream,
    path::PathBuf,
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
}

impl Binding {
    pub(super) fn new(configuration: PathBuf, id: Option<DeviceId>) -> Self {
        Self {
            configuration,
            id: id.map_or_else(OnceLock::new, OnceLock::from),
        }
    }

    pub(super) fn expected(&self) -> Option<DeviceId> {
        self.id.get().copied()
    }

    pub(super) fn check(
        &self,
        profile: &Device,
        reported: Option<DeviceId>,
    ) -> Result<(), IdentityError> {
        if let Some(expected) = self.expected() {
            return check_report(profile, expected, reported);
        }
        self.bind(profile, reported)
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
        let mut devices = read_devices(&target).map_err(configuration_error)?;
        let saved = devices
            .iter_mut()
            .find(|saved| saved.device == *profile)
            .ok_or_else(|| configuration_error(io::Error::other(
                "the profile changed while connecting. Reopen the device from its current profile.",
            )))?;
        if let Some(expected) = saved.device_id {
            let _ = self.id.set(expected);
            return check_report(profile, expected, reported);
        }
        if let Some(id) = reported {
            saved.device_id = Some(id);
            write_devices(&target, devices).map_err(configuration_error)?;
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
#[cfg(all(feature = "test-support", feature = "ui", target_os = "linux"))]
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

#[cfg(feature = "host")]
#[doc(hidden)]
pub fn load_or_create(data: &std::path::Path) -> io::Result<DeviceId> {
    use std::{
        fs,
        io::{Read, Write},
    };
    let path = data.join("device-id");
    let read = || {
        let file = crate::secure_file::open_existing_private_file_readonly(&path)?;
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
    };
    match read() {
        Ok(id) => return Ok(id),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    crate::secure_file::prepare_private_directory(data)?;
    let id = DeviceId(Uuid::new_v4());
    let mut file = tempfile::NamedTempFile::new_in(data)?;
    writeln!(file, "{id}")?;
    file.as_file().sync_all()?;
    match file.persist_noclobber(&path) {
        Ok(_) => {
            fs::File::open(data)?.sync_all()?;
            Ok(id)
        }
        Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => read(),
        Err(error) => Err(error.error),
    }
}

#[cfg(test)]
pub(super) mod tests {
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

    #[cfg(feature = "host")]
    #[test]
    fn daemon_id_survives_restarts_and_is_distinct_per_data_directory() {
        let data = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let id = load_or_create(data.path()).unwrap();
        assert_eq!(load_or_create(data.path()).unwrap(), id);
        assert_ne!(load_or_create(other.path()).unwrap(), id);
        fs::write(data.path().join("device-id"), "corrupt").unwrap();
        assert!(load_or_create(data.path()).is_err());
        assert_eq!(
            fs::read_to_string(data.path().join("device-id")).unwrap(),
            "corrupt"
        );
    }
}
