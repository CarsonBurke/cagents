//! Stable daemon identity and the first connection that binds a saved label.

use super::{Device, read_devices, write_devices};
use std::{fmt, io, path::PathBuf, sync::OnceLock};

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
mod tests {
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

    /// Run `test` in a child process with its own device registry and an
    /// empty device configuration.
    fn in_child(name: &str, test: impl FnOnce(PathBuf)) {
        const CHILD: &str = "CAGENTS_TEST_DEVICE_IDENTITY_CONFIG";
        let Some(configuration) = std::env::var_os(CHILD).map(PathBuf::from) else {
            let config = tempfile::tempdir().unwrap();
            let result = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name, "--nocapture"])
                .env(CHILD, config.path().join("devices.json"))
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
            let listener = UnixListener::bind(&self.socket).unwrap();
            let server = thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                // A refused bridge closes without writing a hello.
                let Ok(Some(hello)) =
                    read_hello::<ClientEnvelope>(&mut stream, crate::terminal_ipc::MAX_FRAME_BYTES)
                else {
                    return false;
                };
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
                    assert!(hello.capabilities.unwrap().unwrap().contains(capability));
                    write_frame(
                        &mut stream,
                        &Capabilities::only(capability).with_device_id(reply, Some(id)),
                    )
                    .unwrap();
                } else {
                    write_frame(&mut stream, &reply).unwrap();
                }
                true
            });
            let result = ControlClient::from_stream(UnixStream::connect(&self.socket).unwrap());
            let heard = server.join().unwrap();
            let refused = matches!(
                result,
                Err(ControlError::DeviceIdentity(IdentityError::Unowned))
            );
            assert_eq!(heard, !refused, "only an owned bridge hears a hello");
            result
        }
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
