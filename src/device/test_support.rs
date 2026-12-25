//! Private device endpoints for in-process IPC fixtures.

use super::{
    Bridge, Cancellation, Cleanup, ConnectionContext, Device, REGISTRY, SshCarrier, Transport,
};
use std::{
    fs, io,
    os::unix::net::UnixListener,
    path::Path,
    sync::{Arc, Mutex},
};

pub struct ExistingOnlyDevice {
    _cleanup: Cleanup,
    _directory: tempfile::TempDir,
}

impl ExistingOnlyDevice {
    /// Select a device with a private listener in the existing-only slot. The
    /// ordinary slot has no listener. Neither route starts SSH or reads a
    /// device profile. Use this in a separate test process.
    pub fn select(fixture_root: &Path) -> io::Result<(Self, UnixListener)> {
        let directory = tempfile::Builder::new()
            .prefix("restore-device-")
            .tempdir_in(fixture_root)?;
        let device = Device {
            name: "fixture-device".into(),
            host: "fixture.invalid".into(),
            executable: "cagents".into(),
        };
        let mut context = ConnectionContext::new(device.clone());
        for (index, bridge) in context.bridges.get_mut().unwrap().iter_mut().enumerate() {
            let path = directory
                .path()
                .join(if index == 0 { "ordinary" } else { "existing" });
            fs::create_dir(&path)?;
            *bridge = Some(Bridge {
                transport: Arc::new(Transport {
                    device: device.clone(),
                    carrier: Arc::new(SshCarrier),
                    no_start: index == 1,
                    directory: path,
                    pool: Arc::new(Mutex::new(Vec::new())),
                    paused: Mutex::new(None),
                    accept_error: Mutex::new(None),
                    stream: Mutex::new(None),
                    #[cfg(feature = "ui")]
                    kept: Arc::default(),
                    cancelled: Cancellation::new()?,
                }),
                worker: None,
            });
        }
        let listener = crate::descriptor::bind(directory.path().join("existing/daemon.sock"))?;
        crate::device_selection::select_remote();
        REGISTRY
            .select_primary(context)
            .map_err(|_| io::Error::other("the fixture needs an unused device selection"))?;
        Ok((
            Self {
                _cleanup: Cleanup,
                _directory: directory,
            },
            listener,
        ))
    }
}

/// Have this process know `id` as this computer's daemon's, as a handshake
/// with that daemon would teach it. Process-wide and permanent, so use it
/// in a separate test process.
pub fn record_local_device_id(id: super::DeviceId) {
    super::identity::record_local_id_for_fixture(Some(id));
}

/// Have this process know saved device `id` by `name`, as reading the saved
/// devices would teach it. Process-wide, so give it an ID no other test
/// names differently.
pub fn remember_saved_name(id: super::DeviceId, name: &str) {
    super::SAVED_NAMES
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(id, name.to_owned());
}
