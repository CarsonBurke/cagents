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

    #[test]
    fn a_remote_hello_binds_the_label_and_refuses_a_different_daemon() {
        const CHILD: &str = "CAGENTS_TEST_DEVICE_IDENTITY_CONFIG";
        const TEST: &str = "device::identity::tests::a_remote_hello_binds_the_label_and_refuses_a_different_daemon";
        let Some(configuration) = std::env::var_os(CHILD).map(PathBuf::from) else {
            let config = tempfile::tempdir().unwrap();
            let result = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture"])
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

        use super::super::{ConnectionContext, DeviceRegistry, REGISTRY};
        let profile = Device {
            name: "fixture".into(),
            host: "fixture".into(),
            executable: "cagents".into(),
        };
        super::super::save_to_path(&configuration, profile.clone()).unwrap();
        REGISTRY
            .set(DeviceRegistry::with_primary(
                ConnectionContext::with_binding(
                    profile,
                    Some(Binding::new(configuration.clone(), None)),
                ),
            ))
            .unwrap_or_else(|_| panic!("the fixture must own the device selection"));

        let id = DeviceId(Uuid::new_v4());
        let other = DeviceId(Uuid::new_v4());

        // The old daemon replies with the original Connected frame.
        assert_eq!(connect(None).unwrap().device_id(), None);
        assert_eq!(read_devices(&configuration).unwrap()[0].device_id, None);

        assert_eq!(connect(Some(id)).unwrap().device_id(), Some(id));
        assert_eq!(read_devices(&configuration).unwrap()[0].device_id, Some(id));
        assert_eq!(connect(Some(id)).unwrap().device_id(), Some(id));

        assert!(matches!(
            connect(Some(other)),
            Err(ControlError::DeviceIdentity(IdentityError::Mismatch { expected, actual, .. }))
                if expected == id && actual == other
        ));
        assert!(matches!(
            connect(None),
            Err(ControlError::DeviceIdentity(IdentityError::Missing { expected, .. }))
                if expected == id
        ));
        assert_eq!(read_devices(&configuration).unwrap()[0].device_id, Some(id));
    }

    fn connect(id: Option<DeviceId>) -> Result<ControlClient, ControlError> {
        let root = tempfile::tempdir().unwrap();
        let bridge = root.path().join("device-123456789abc");
        fs::create_dir(&bridge).unwrap();
        let socket = bridge.join("daemon.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let hello =
                read_hello::<ClientEnvelope>(&mut stream, crate::terminal_ipc::MAX_FRAME_BYTES)
                    .unwrap()
                    .unwrap();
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
        });
        let result = ControlClient::from_stream(UnixStream::connect(&socket).unwrap());
        server.join().unwrap();
        result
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
