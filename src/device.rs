//! Window-wide backend selection. The SSH carrier uses the user's existing
//! SSH trust configuration.
use crate::descriptor::OutputHangup;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::{
    collections::BTreeMap,
    fs, io,
    os::fd::{AsFd, AsRawFd, BorrowedFd},
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex, OnceLock, TryLockError},
    thread,
    time::{Duration, Instant},
};

mod carrier;
use carrier::{Carrier, Greeting, Link, LinkEnd, LinkLifecycle, StartFailure};
mod identity;
mod key;
#[cfg(feature = "host")]
#[doc(hidden)]
pub use identity::load_or_create as load_or_create_id;
pub(crate) use identity::local_handshake;
#[cfg(feature = "ui")]
pub(crate) use identity::read_saved as read_saved_id;
pub use identity::{DeviceId, IdentityError, offer_local_identity, resolve_local_device_id};
pub use key::{DeviceKey, DeviceUnavailable};
mod multiplex;
mod network;
pub use network::serve_network;
#[cfg(feature = "host")]
pub use network::{Call, Ended, Heard};
#[cfg(test)]
mod no_start_tests;
pub mod placement;
pub mod provision;
mod reachability;
mod shared_ssh;
pub use shared_ssh::lead_shared_ssh_masters;
mod ssh_carrier;
use ssh_carrier::SshCarrier;
mod ssh_diagnostics;
pub use reachability::{
    ConnectionDiagnostics, ConnectionPath, Reachability, Recovery, StartupFailure, Unreachable,
    UnreachableReason, Unresponsive, reachability_kind, startup_failure, unreachable, unresponsive,
};
#[cfg(feature = "ui")]
pub use reachability::{may_be_asleep, may_be_waking};
use ssh_diagnostics::ssh_exit_diagnostics;
#[doc(hidden)]
pub use ssh_diagnostics::{network_failure, ssh_reason, ssh_remedy, telling_lines};
#[cfg(all(feature = "test-support", feature = "ui"))]
#[doc(hidden)]
pub mod test_support;
pub mod window_retirement;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Device {
    pub name: String,
    /// An SSH config Host alias, optionally user@host. Options are forbidden.
    pub host: String,
    /// Absolute path, `~/` path in the device user's home, or shell command
    /// name of the remote CLI.
    #[serde(default = "default_executable")]
    pub executable: String,
}
const DEFAULT_EXECUTABLE: &str = "cagents";

fn default_executable() -> String {
    DEFAULT_EXECUTABLE.into()
}

const DEVICE_BINDINGS_FILE_NAME: &str = "device-bindings.json";

#[derive(Debug, Default)]
struct Devices {
    devices: Vec<SavedDevice>,
    extra: BTreeMap<String, Box<RawValue>>,
}

#[derive(Debug)]
struct SavedDevice {
    device: Device,
    /// How to reach the device, kept as written so that saving another
    /// profile loses nothing a newer version added. SSH when absent.
    carrier: Option<Box<RawValue>>,
    /// The ID to expect of the device, from either file: `devices.json`'s
    /// where the other disagrees.
    device_id: Option<DeviceId>,
    /// What to tell a person about a device that nothing may connect to or
    /// bind until its entries are corrected by hand. Which of two IDs is
    /// right, or what an unusable value was meant to be, can't be told from
    /// here, so both files keep what they say about it.
    problem: Option<String>,
    /// The entry exactly as typed, where this version can't use it. `device`
    /// then holds what could be read of it. For SSH that leaves out a host or
    /// program that can't be used, so nothing that only lists the device can
    /// run one; what another carrier's entry says there isn't checked.
    as_typed: Option<Box<RawValue>>,
    extra: BTreeMap<String, Box<RawValue>>,
}

impl SavedDevice {
    /// What the profile says it connects over, unless that is SSH. Anything
    /// that doesn't plainly say SSH counts as something else.
    fn other_carrier(&self) -> Option<String> {
        #[derive(Deserialize)]
        struct Carrier {
            kind: String,
        }
        let carrier = self.carrier.as_ref()?;
        match serde_json::from_str::<Carrier>(carrier.get()) {
            Ok(Carrier { kind }) if kind == "ssh" => None,
            Ok(Carrier { kind }) => Some(format!("{kind:?}")),
            Err(_) => Some("an unreadable carrier".into()),
        }
    }

    /// Whether this is still the profile `device` was connected with. One
    /// that changed to another carrier isn't, even if it kept its `host`.
    fn connects_with(&self, device: &Device) -> bool {
        self.device == *device && self.other_carrier().is_none()
    }

    /// Whether this is the entry to ask about `device`: the profile itself, or
    /// one under its name that can't be read well enough to tell.
    fn answers_for(&self, device: &Device) -> bool {
        self.connects_with(device) || self.as_typed.is_some() && self.device.name == device.name
    }

    /// Fails for a device whose entries have to be corrected first.
    fn refuse_problem(&self) -> io::Result<()> {
        self.problem.as_ref().map_or(Ok(()), |problem| {
            Err(io::Error::new(io::ErrorKind::InvalidData, problem.clone()))
        })
    }

    /// The profile to connect with. A profile for a carrier this version
    /// doesn't know is refused, never dialled at its `host`: a newer version
    /// can leave one there for older readers, and SSH may find another
    /// computer at it. So is one with a `problem`.
    fn into_connectable(self) -> io::Result<Device> {
        self.refuse_problem()?;
        match self.other_carrier() {
            None => Ok(self.device),
            Some(kind) => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!(
                    "{} connects over {kind}, which this version of cagents doesn't support. Update cagents on this computer, then connect again.",
                    self.device.name
                ),
            )),
        }
    }

    /// Reads the `position`th entry of `configuration`. It fails only for one
    /// without a name to list it and refuse it by. Any other fault is that
    /// device's `problem`, and costs no other device.
    fn from_entry(typed: &RawValue, position: usize, configuration: &Path) -> io::Result<Self> {
        let nameless = |fault: &str| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "Entry {position} of the devices in {} {fault}. Correct or remove it: until then, none of your saved devices can be used.",
                    configuration.display()
                ),
            )
        };
        let entry: TypedEntry =
            serde_json::from_str(typed.get()).map_err(|_| nameless("isn't a device"))?;
        if entry.repeated.contains(&"name") {
            return Err(nameless("has more than one `name`"));
        }
        let name = entry.name.ok_or_else(|| nameless("has no `name`"))?;
        let name: String = serde_json::from_str(name.get())
            .map_err(|_| nameless("has a `name` that isn't text"))?;
        validate_name(&name)
            .map_err(|error| nameless(&format!("has a `name` that can't be used ({error})")))?;

        let mut faults: Vec<String> = entry
            .repeated
            .iter()
            .map(|field| format!("it has more than one `{field}`"))
            .collect();
        if entry.overlong {
            faults.push("its list has more values than a device has".into());
        }
        // Which of several was meant can't be told, so none of them is.
        let once = |field: &str| !entry.repeated.contains(&field);
        let mut text = |field: &str, value: Option<&RawValue>| {
            let value = serde_json::from_str::<String>(value.filter(|_| once(field))?.get());
            value
                .map_err(|_| faults.push(format!("its `{field}` isn't text")))
                .ok()
        };
        let host = text("host", entry.host);
        let executable = text("executable", entry.executable);
        let device_id = entry.device_id.filter(|_| once("device_id"));
        let device_id = device_id.and_then(|id| {
            serde_json::from_str::<Option<DeviceId>>(id.get()).unwrap_or_else(|_| {
                faults.push("its `device_id` isn't a device ID".into());
                None
            })
        });

        let host_was_read = host.is_some();
        let mut saved = Self {
            device: Device {
                name,
                host: host.unwrap_or_default(),
                executable: executable.unwrap_or_else(default_executable),
            },
            carrier: entry
                .carrier
                .filter(|carrier| carrier.get() != "null")
                .map(ToOwned::to_owned),
            device_id,
            problem: None,
            as_typed: None,
            extra: entry.extra,
        };
        // Another carrier's profile is only listed and kept, so it can leave
        // out the host, and what it says there doesn't have to suit SSH.
        if saved.other_carrier().is_none() {
            if entry.host.is_none() {
                faults.push("it has no `host`".into());
            } else if host_was_read && !valid_host(&saved.device.host) {
                faults.push(
                    "its `host` is empty, starts with a hyphen or has a space or control character in it"
                        .into(),
                );
                saved.device.host.clear();
            }
            if !valid_executable(&saved.device.executable) {
                faults.push("its `executable` is empty or has a control character in it".into());
                saved.device.executable = default_executable();
            }
        }
        if !faults.is_empty() {
            let name = &saved.device.name;
            saved.problem = Some(format!(
                "The entry for {name} in {} can't be used: {}. Correct it there, then connect again.",
                configuration.display(),
                faults.join(", and ")
            ));
            saved.as_typed = Some(typed.to_owned());
        }
        Ok(saved)
    }
}

/// `devices.json` as typed: its entries are read one by one afterwards, so
/// that a fault in one is not a fault of the file.
struct TypedDevices<'a> {
    devices: Vec<&'a RawValue>,
    extra: BTreeMap<String, Box<RawValue>>,
}

/// One entry as typed: its fields are read one by one afterwards, so that a
/// value that can't be used still leaves the device's name.
#[derive(Default)]
struct TypedEntry<'a> {
    name: Option<&'a RawValue>,
    host: Option<&'a RawValue>,
    executable: Option<&'a RawValue>,
    carrier: Option<&'a RawValue>,
    device_id: Option<&'a RawValue>,
    /// The fields above that an object gives more than once.
    repeated: Vec<&'static str>,
    /// Whether a positional array goes on after the fields above.
    overlong: bool,
    extra: BTreeMap<String, Box<RawValue>>,
}

#[derive(Debug, Default)]
struct DeviceBindings {
    bindings: BTreeMap<String, DeviceId>,
    /// What stands where a device's one ID should, for devices refused over
    /// it: something that isn't an ID, or several values.
    unusable: BTreeMap<String, Vec<Box<RawValue>>>,
    extra: BTreeMap<String, Box<RawValue>>,
}

impl Serialize for Devices {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(1 + self.extra.len()))?;
        map.serialize_entry("devices", &self.devices)?;
        for (key, value) in &self.extra {
            map.serialize_entry(key, value)?;
        }
        map.end()
    }
}

impl Serialize for SavedDevice {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        if let Some(typed) = &self.as_typed {
            return typed.serialize(serializer);
        }
        // Only a carrier other than SSH may leave its profile without a host.
        let host = (!self.device.host.is_empty()).then_some(&self.device.host);
        let len = 2
            + usize::from(host.is_some())
            + usize::from(self.carrier.is_some())
            + usize::from(self.device_id.is_some())
            + self.extra.len();
        let mut map = serializer.serialize_map(Some(len))?;
        map.serialize_entry("name", &self.device.name)?;
        if let Some(host) = host {
            map.serialize_entry("host", host)?;
        }
        map.serialize_entry("executable", &self.device.executable)?;
        if let Some(carrier) = &self.carrier {
            map.serialize_entry("carrier", carrier)?;
        }
        if let Some(device_id) = &self.device_id {
            map.serialize_entry("device_id", device_id)?;
        }
        for (key, value) in &self.extra {
            map.serialize_entry(key, value)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for TypedDevices<'de> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct DevicesVisitor;

        impl<'de> serde::de::Visitor<'de> for DevicesVisitor {
            type Value = TypedDevices<'de>;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a device registry object")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                let mut devices = None;
                let mut extra = BTreeMap::new();
                while let Some(key) = map.next_key::<String>()? {
                    if key == "devices" {
                        if devices.is_some() {
                            return Err(serde::de::Error::duplicate_field("devices"));
                        }
                        devices = Some(map.next_value()?);
                    } else {
                        extra.insert(key, map.next_value()?);
                    }
                }
                Ok(TypedDevices {
                    devices: devices.unwrap_or_default(),
                    extra,
                })
            }
        }

        deserializer.deserialize_map(DevicesVisitor)
    }
}

// Accept the same field order for legacy positional entries as well as
// preserving extra keys in object entries.
impl<'de> Deserialize<'de> for TypedEntry<'de> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct EntryVisitor;

        impl<'de> serde::de::Visitor<'de> for EntryVisitor {
            type Value = TypedEntry<'de>;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a saved device object or legacy positional array")
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                let mut entry = TypedEntry {
                    name: seq.next_element()?,
                    host: seq.next_element()?,
                    executable: seq.next_element()?,
                    carrier: seq.next_element()?,
                    device_id: seq.next_element()?,
                    ..TypedEntry::default()
                };
                while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {
                    entry.overlong = true;
                }
                Ok(entry)
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                let mut entry = TypedEntry::default();
                while let Some(key) = map.next_key::<String>()? {
                    let (field, value) = match key.as_str() {
                        "name" => ("name", &mut entry.name),
                        "host" => ("host", &mut entry.host),
                        "executable" => ("executable", &mut entry.executable),
                        "carrier" => ("carrier", &mut entry.carrier),
                        "device_id" => ("device_id", &mut entry.device_id),
                        _ => {
                            entry.extra.insert(key, map.next_value()?);
                            continue;
                        }
                    };
                    if value.replace(map.next_value()?).is_some()
                        && !entry.repeated.contains(&field)
                    {
                        entry.repeated.push(field);
                    }
                }
                Ok(entry)
            }
        }

        deserializer.deserialize_any(EntryVisitor)
    }
}

impl Serialize for DeviceBindings {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        #[derive(Serialize)]
        #[serde(untagged)]
        enum Bound<'a> {
            Id(&'a DeviceId),
            Unusable(&'a RawValue),
        }
        /// Every value under its name, so one typed twice is written twice.
        struct Bindings<'a>(Vec<(&'a String, Bound<'a>)>);
        impl Serialize for Bindings<'_> {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                let mut map = serializer.serialize_map(Some(self.0.len()))?;
                for (name, bound) in &self.0 {
                    map.serialize_entry(name, bound)?;
                }
                map.end()
            }
        }
        let ids = self.bindings.iter().map(|(name, id)| (name, Bound::Id(id)));
        let unusable = self.unusable.iter().flat_map(|(name, typed)| {
            typed
                .iter()
                .map(move |typed| (name, Bound::Unusable(typed.as_ref())))
        });
        let mut bindings: Vec<_> = ids.chain(unusable).collect();
        bindings.sort_by_key(|(name, _)| *name);
        let mut map = serializer.serialize_map(Some(1 + self.extra.len()))?;
        map.serialize_entry("bindings", &Bindings(bindings))?;
        for (key, value) in &self.extra {
            map.serialize_entry(key, value)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for DeviceBindings {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Default)]
        struct UniqueBindings {
            ids: BTreeMap<String, DeviceId>,
            unusable: BTreeMap<String, Vec<Box<RawValue>>>,
        }

        impl<'de> Deserialize<'de> for UniqueBindings {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                struct BindingsMapVisitor;

                impl<'de> serde::de::Visitor<'de> for BindingsMapVisitor {
                    type Value = UniqueBindings;

                    fn expecting(
                        &self,
                        formatter: &mut std::fmt::Formatter<'_>,
                    ) -> std::fmt::Result {
                        formatter.write_str("a map of device names to device IDs")
                    }

                    fn visit_map<A: serde::de::MapAccess<'de>>(
                        self,
                        mut map: A,
                    ) -> Result<Self::Value, A::Error> {
                        let mut typed = BTreeMap::<String, Vec<Box<RawValue>>>::new();
                        while let Some((name, value)) = map.next_entry::<String, &RawValue>()? {
                            typed.entry(name).or_default().push(value.to_owned());
                        }
                        let mut bindings = UniqueBindings::default();
                        for (name, values) in typed {
                            let id = match values.as_slice() {
                                [value] => serde_json::from_str(value.get()).ok(),
                                _ => None,
                            };
                            if let Some(id) = id {
                                bindings.ids.insert(name, id);
                            } else {
                                bindings.unusable.insert(name, values);
                            }
                        }
                        Ok(bindings)
                    }
                }

                deserializer.deserialize_map(BindingsMapVisitor)
            }
        }

        struct DeviceBindingsVisitor;

        impl<'de> serde::de::Visitor<'de> for DeviceBindingsVisitor {
            type Value = DeviceBindings;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a device bindings object")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                let mut bindings = None;
                let mut extra = BTreeMap::new();
                while let Some(key) = map.next_key::<String>()? {
                    if key == "bindings" {
                        if bindings.is_some() {
                            return Err(serde::de::Error::duplicate_field("bindings"));
                        }
                        bindings = Some(map.next_value::<UniqueBindings>()?);
                    } else {
                        extra.insert(key, map.next_value()?);
                    }
                }
                let UniqueBindings { ids, unusable } = bindings.unwrap_or_default();
                Ok(DeviceBindings {
                    bindings: ids,
                    unusable,
                    extra,
                })
            }
        }

        deserializer.deserialize_map(DeviceBindingsVisitor)
    }
}

/// An authenticated daemon connection opened during [`prepare_with`], held
/// in memory only until the command takes it for its own request or the
/// context closes.
struct PreparedClient {
    socket: PathBuf,
    authority: crate::agent_execution::Authority,
    client: crate::control::ControlClient,
}

/// A selection captures a validated profile rather than consulting mutable
/// configuration while sessions are live. Each registry entry owns one context
/// for the life of the process.
struct ConnectionContext {
    device: Device,
    binding: Option<identity::Binding>,
    carrier: Arc<dyn Carrier>,
    no_start: bool,
    environment: OnceLock<
        std::collections::BTreeMap<
            crate::agent::Provider,
            std::collections::BTreeMap<String, String>,
        >,
    >,
    home: OnceLock<PathBuf>,
    shell: OnceLock<String>,
    /// Process-local, take-once stash of the authenticated connection opened by
    /// [`prepare_with`]. Never written to disk.
    prepared_client: Mutex<Option<PreparedClient>>,
    // Existing-only readers and explicit starts keep separate transports.
    bridges: Mutex<[Option<Bridge>; 2]>,
    /// Every bridge directory this context has created, including retired
    /// ones whose socket may still hold a buffered reply. A handshake on one
    /// of them uses this context's identity. A bridge is replaced only after
    /// its worker stops, so this grows by one entry per lost transport.
    directories: Mutex<Vec<PathBuf>>,
    closed: std::sync::atomic::AtomicBool,
}
impl ConnectionContext {
    #[cfg(any(test, all(feature = "test-support", feature = "ui")))]
    fn new(device: Device) -> Self {
        Self::with_binding(device, None)
    }

    fn with_binding(device: Device, binding: Option<identity::Binding>) -> Self {
        Self {
            device,
            binding,
            carrier: Arc::new(SshCarrier),
            // Retain inherited policy before deferred bridge work. Window
            // restoration is transient and remains an operation-level policy.
            no_start: crate::control::daemon_autostart_disabled(),
            environment: OnceLock::new(),
            home: OnceLock::new(),
            shell: OnceLock::new(),
            prepared_client: Mutex::new(None),
            bridges: Mutex::new([None, None]),
            directories: Mutex::new(Vec::new()),
            closed: std::sync::atomic::AtomicBool::new(false),
        }
    }

    fn stash_prepared_client(
        &self,
        socket: PathBuf,
        authority: crate::agent_execution::Authority,
        client: crate::control::ControlClient,
    ) {
        let mut slot = self
            .prepared_client
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if self.closed.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
        *slot = Some(PreparedClient {
            socket,
            authority,
            client,
        });
    }

    fn take_prepared_client(
        &self,
        socket: &Path,
        authority: &crate::agent_execution::Authority,
    ) -> Option<crate::control::ControlClient> {
        let mut slot = self
            .prepared_client
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let matches = slot
            .as_ref()
            .is_some_and(|prepared| prepared.socket == socket && prepared.authority == *authority);
        if matches {
            slot.take().map(|prepared| prepared.client)
        } else {
            None
        }
    }

    /// The device's ID, once this process knows it.
    fn known_id(&self) -> Option<identity::KnownId> {
        self.binding.as_ref().and_then(identity::Binding::known)
    }

    /// Whether `saved` is still what this connects to, whose ID was `id`
    /// before `saved` was read: one learned since is no change.
    fn still_saved_as(&self, saved: &SavedDevice, id: Option<identity::KnownId>) -> bool {
        saved.connects_with(&self.device) && id.is_none_or(|id| id.still_saved_as(saved.device_id))
    }

    /// Fails where the device's name was saved for another computer, or
    /// taken away, since this was made, or where that can't be read. Asked
    /// once connected: a device that gave no ID by then is not the one an ID
    /// has been saved for since.
    fn verify_saved(&self) -> io::Result<()> {
        let Some(binding) = &self.binding else {
            return Ok(());
        };
        let id = binding.known();
        let name = &self.device.name;
        let saved = read_configuration(binding.configuration())?
            .document
            .devices;
        if let Some(saved) = saved.iter().find(|saved| saved.device.name == *name) {
            saved.refuse_problem()?;
            if (id.is_some() || saved.device_id.is_none()) && self.still_saved_as(saved, id) {
                return Ok(());
            }
        }
        Err(io::Error::other(format!(
            "{name} was changed among this computer's saved devices after this command connected to it. Run the command again"
        )))
    }

    fn close(&self) {
        // Serialize closure with bridge initialization and prepared-client
        // stashing. Existing consumers may retain their streams, but no caller
        // can reopen a closed context or leave a stashed client behind.
        let mut bridges = self.bridges.lock().unwrap_or_else(|p| p.into_inner());
        self.closed
            .store(true, std::sync::atomic::Ordering::Release);
        let prepared = self
            .prepared_client
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        drop(prepared);
        for bridge in bridges.iter_mut() {
            drop(bridge.take());
        }
    }

    fn owns_directory(&self, directory: &Path) -> bool {
        // Newest first: requests mostly reach the bridge in use.
        self.directories
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .rev()
            .any(|owned| owned == directory)
    }
}
impl Drop for ConnectionContext {
    fn drop(&mut self) {
        self.close();
    }
}
/// The endpoints available to this process. The local daemon is the primary
/// unless startup selected a saved profile. Further saved devices can join
/// for the rest of the process; their contexts are never freed, so an
/// endpoint stays valid in any worker that captured it.
pub struct DeviceRegistry {
    remotes: std::sync::RwLock<BTreeMap<String, &'static ConnectionContext>>,
    primary: OnceLock<&'static ConnectionContext>,
}

impl DeviceRegistry {
    const fn new() -> Self {
        Self {
            remotes: std::sync::RwLock::new(BTreeMap::new()),
            primary: OnceLock::new(),
        }
    }

    fn remotes(
        &self,
    ) -> std::sync::RwLockReadGuard<'_, BTreeMap<String, &'static ConnectionContext>> {
        self.remotes.read().unwrap_or_else(|p| p.into_inner())
    }

    /// Make `context` the primary. A process selects its primary once.
    fn select_primary(&self, context: ConnectionContext) -> io::Result<()> {
        let mut remotes = self.remotes.write().unwrap_or_else(|p| p.into_inner());
        if self.primary.get().is_some() || remotes.contains_key(&context.device.name) {
            return Err(io::Error::other("device is already selected"));
        }
        let context: &'static ConnectionContext = Box::leak(Box::new(context));
        remotes.insert(context.device.name.clone(), context);
        self.primary
            .set(context)
            .map_err(|_| io::Error::other("device is already selected"))
    }

    /// Add `context` beside the primary, or return the entry already
    /// registered under its name.
    fn insert(&self, context: ConnectionContext) -> DeviceEndpoint {
        let mut remotes = self.remotes.write().unwrap_or_else(|p| p.into_inner());
        let entry = remotes
            .entry(context.device.name.clone())
            .or_insert_with(|| Box::leak(Box::new(context)));
        DeviceEndpoint(Some(*entry))
    }

    /// Closes `stale`, whose profile was changed since, and only then puts
    /// `context` in its place, so the two are never open at once. Whoever
    /// still holds the old endpoint finds it closed.
    fn replace(
        &self,
        stale: &'static ConnectionContext,
        context: ConnectionContext,
    ) -> DeviceEndpoint {
        // Closing waits for the bridge's transport, so not under the lock.
        stale.close();
        let mut remotes = self.remotes.write().unwrap_or_else(|p| p.into_inner());
        if let Some(current) = remotes.get(&context.device.name)
            && !std::ptr::eq(*current, stale)
        {
            // Another caller was first.
            return DeviceEndpoint(Some(*current));
        }
        let context: &'static ConnectionContext = Box::leak(Box::new(context));
        remotes.insert(context.device.name.clone(), context);
        DeviceEndpoint(Some(context))
    }

    pub fn primary(&self) -> DeviceEndpoint {
        DeviceEndpoint(self.primary.get().copied())
    }

    /// The endpoint of the saved device `name`, connecting it to this process
    /// if it is not already. Its first handshake binds or verifies the
    /// profile's device ID, as the primary's does. Starting no bridge, this
    /// reads only the profile. One connected before its profile or its ID was
    /// changed is connected anew, except the primary, which the process stays
    /// with. None is given that isn't saved, or while that can't be read.
    pub fn connect_saved(&self, name: &str) -> io::Result<DeviceEndpoint> {
        self.connect_saved_from(configuration_path()?, name)
    }

    fn connect_saved_from(&self, configuration: PathBuf, name: &str) -> io::Result<DeviceEndpoint> {
        validate_name(name)?;
        loop {
            // Read before the file, so an ID the context learns meanwhile is
            // not taken for a change.
            let connected = self
                .remotes()
                .get(name)
                .map(|context| (*context, context.known_id()));
            if let Some((context, _)) = connected
                && self
                    .primary
                    .get()
                    .is_some_and(|primary| std::ptr::eq(*primary, context))
            {
                return Ok(DeviceEndpoint(Some(context)));
            }
            let loaded = read_configuration(&configuration)?;
            let saved = loaded
                .document
                .devices
                .into_iter()
                .find(|saved| saved.device.name == name)
                .ok_or_else(|| io::Error::other(not_saved(name)))?;
            // One connected before its IDs came to differ is refused too.
            saved.refuse_problem()?;
            if let Some((context, id)) = connected
                && context.still_saved_as(&saved, id)
            {
                return Ok(DeviceEndpoint(Some(context)));
            }
            let mirrored = saved.device_id.is_some()
                && loaded.bindings.bindings.get(&saved.device.name).copied() == saved.device_id;
            let binding = identity::Binding::with_mirror_state(
                configuration.clone(),
                saved.device_id,
                mirrored,
            );
            let device = saved.into_connectable()?;
            let context = ConnectionContext::with_binding(device, Some(binding));
            match connected {
                Some((stale, _)) => self.replace(stale, context),
                None => self.insert(context),
            };
            crate::descriptor_limit::raise();
            // Another caller may have been first, with a profile it read
            // before a change, so what is connected now is checked again.
        }
    }

    /// The remote endpoint registered under `name`, if any.
    pub fn remote_by_name(&self, name: &str) -> Option<DeviceEndpoint> {
        self.remotes()
            .get(name)
            .map(|context| DeviceEndpoint(Some(*context)))
    }

    /// A remote daemon becomes addressable by ID once its profile is bound.
    pub fn remote_by_id(&self, id: DeviceId) -> Option<DeviceEndpoint> {
        self.remotes()
            .values()
            .find(|context| {
                context
                    .binding
                    .as_ref()
                    .and_then(identity::Binding::expected)
                    == Some(id)
            })
            .map(|context| DeviceEndpoint(Some(*context)))
    }

    /// The entry whose bridge created `directory`.
    fn owner_of(&self, directory: &Path) -> Option<&'static ConnectionContext> {
        self.remotes()
            .values()
            .copied()
            .find(|context| context.owns_directory(directory))
    }

    /// The endpoint whose daemon `socket` reaches: a connected device's
    /// bridge, or this computer's daemon. Another device's bridge is known
    /// by the directory its entry created, never guessed from a path.
    pub fn endpoint_of_socket(&self, socket: &Path) -> Option<DeviceEndpoint> {
        self.endpoint_of_socket_beside(socket, || {
            crate::terminal::ipc::local_daemon_socket_path().ok()
        })
    }

    /// [`Self::endpoint_of_socket`], with this computer's daemon socket
    /// given by `local`, asked only for a socket that is no bridge.
    #[doc(hidden)]
    pub fn endpoint_of_socket_beside(
        &self,
        socket: &Path,
        local: impl FnOnce() -> Option<PathBuf>,
    ) -> Option<DeviceEndpoint> {
        if let Some(directory) = bridge_directory(socket) {
            return self
                .owner_of(directory)
                .map(|context| DeviceEndpoint(Some(context)));
        }
        local()
            .is_some_and(|local| local == socket)
            .then_some(DeviceEndpoint::LOCAL)
    }

    fn close_all(&self) {
        // Closing waits for each bridge's transport, so it happens outside
        // the registry lock.
        let contexts: Vec<_> = self.remotes().values().copied().collect();
        for context in contexts {
            context.close();
        }
    }
}

/// An explicit local or remote daemon endpoint. Remote endpoints retain the
/// connection context of their registry entry. Two endpoints are equal when
/// they name the same entry.
#[derive(Clone, Copy)]
pub struct DeviceEndpoint(Option<&'static ConnectionContext>);

impl DeviceEndpoint {
    /// This computer's daemon.
    pub const LOCAL: Self = Self(None);

    pub fn profile(self) -> Option<&'static Device> {
        self.0.map(|context| &context.device)
    }

    pub fn is_remote(self) -> bool {
        self.0.is_some()
    }

    /// The daemon's ID. A remote profile binds it on its first handshake
    /// with a daemon that reports one. This computer's is known only once
    /// the process calls [`offer_local_identity`], and is what its daemon
    /// reported to the latest local handshake.
    pub fn device_id(self) -> Option<DeviceId> {
        match self.0 {
            Some(context) => context
                .binding
                .as_ref()
                .and_then(identity::Binding::expected),
            None => identity::local_id(),
        }
    }

    /// Whether work nobody asked for may start this endpoint's daemon or
    /// device bridge, as [`unattended_start_allowed`] says of the primary's.
    pub fn unattended_start_allowed(self) -> bool {
        !self.0.map_or_else(process_no_start, context_no_start)
    }

    /// The endpoint's socket under the ordinary start policy, as
    /// [`crate::terminal::ipc::daemon_socket_path`] resolves the primary's.
    pub fn socket_path(self) -> io::Result<PathBuf> {
        match self.0 {
            Some(context) => context.socket_path_with_policy(context_no_start(context)),
            None => crate::terminal::ipc::local_daemon_socket_path(),
        }
    }

    /// The socket for an action a person asked for, which may start a remote
    /// daemon even while background readers may not.
    pub fn socket_path_for_explicit_action(self) -> io::Result<PathBuf> {
        match self.0 {
            Some(context) => {
                context.socket_path_with_policy(crate::control::daemon_autostart_disabled())
            }
            None => crate::terminal::ipc::local_daemon_socket_path(),
        }
    }

    /// Resolve the endpoint without starting its daemon.
    pub fn existing_socket_path(self) -> io::Result<PathBuf> {
        match self.0 {
            Some(context) => context.socket_path_with_policy(true),
            None => crate::terminal::ipc::local_daemon_socket_path(),
        }
    }
}

impl PartialEq for DeviceEndpoint {
    fn eq(&self, other: &Self) -> bool {
        self.0.map(std::ptr::from_ref) == other.0.map(std::ptr::from_ref)
    }
}
impl Eq for DeviceEndpoint {}

impl std::hash::Hash for DeviceEndpoint {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::hash::Hash::hash(&self.0.map(std::ptr::from_ref), state);
    }
}

impl std::fmt::Debug for DeviceEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.profile() {
            Some(device) => write!(f, "DeviceEndpoint({:?})", device.name),
            None => f.write_str("DeviceEndpoint(local)"),
        }
    }
}

static REGISTRY: DeviceRegistry = DeviceRegistry::new();

pub fn registry() -> &'static DeviceRegistry {
    &REGISTRY
}

fn primary_context() -> Option<&'static ConnectionContext> {
    registry().primary().0
}
/// Fails once the name of the device this process selected is saved for
/// another computer, or is no longer saved: a link made since is not for the
/// one this process is connected to.
pub(crate) fn verify_selected() -> io::Result<()> {
    primary_context().map_or(Ok(()), ConnectionContext::verify_saved)
}
/// Whether the primary daemon runs on another device.
pub fn is_remote() -> bool {
    registry().primary().is_remote()
}
/// `--device local` names this computer outright, so a window is not sent on
/// to the device it last showed.
static LOCAL_CHOSEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// sshd admits `MaxSessions` (10 by default) streams per connection; a refused
/// one reconnects in full, so each master carries fewer and the next takes over.
const STREAMS_PER_MASTER: usize = 8;
/// Bridges the gaps between one process's connections, and bounds how long an
/// authenticated transport outlives a process that died without `Cleanup`.
const MASTER_PERSIST_SECONDS: u32 = 60;
/// How long SSH tries to reach a device before giving up.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// How often SSH asks a server it hears nothing from whether it is there, and
/// how many times before it gives the connection up.
const SSH_ALIVE_INTERVAL: Duration = Duration::from_secs(15);
const SSH_ALIVE_COUNT: u32 = 3;
/// How long SSH keeps a connection that has fallen silent: the last question
/// has an interval to be answered in too.
const SSH_GIVES_UP: Duration = SSH_ALIVE_INTERVAL.saturating_mul(SSH_ALIVE_COUNT + 1);
/// Exceeds `ConnectTimeout`. A stream still connected then without a master
/// either cannot multiplex here or is authenticating unusually slowly, so later
/// streams stop waiting on one for `MULTIPLEX_RETRY`.
const MASTER_START_TIMEOUT: Duration = Duration::from_secs(20);
const MULTIPLEX_RETRY: Duration = Duration::from_secs(300);
/// `ssh -O exit` answers a healthy master in milliseconds. One that does not
/// answer would hold process exit for `ConnectTimeout` and then log in afresh.
const MASTER_EXIT_TIMEOUT: Duration = Duration::from_secs(2);

pub const BRIDGE_ABSENT_EXIT: u8 = 69;
const BRIDGE_ABSENT_MARKER: &str = "cagents daemon bridge: daemon_not_running";
pub const BRIDGE_TRANSITION_EXIT: u8 = 75;
const BRIDGE_TRANSITION_MARKER: &str = "cagents daemon bridge: daemon_transitioning";
const BRIDGE_RESERVATION_MARKER: &str = "cagents daemon bridge: reservation_only";
/// The multiplexed SSH command ran, before it looked up or started cagents.
const BRIDGE_LOGIN_MARKER: &str = "cagents daemon bridge: logged_in";
/// What a device bridge writes to stderr as it starts, before it looks for
/// its daemon: SSH logged in and ran cagents there, so a device that then
/// says nothing is slow rather than unreachable. An older bridge never says
/// it, and its silence reads as before.
const BRIDGE_STARTED_MARKER: &str = "cagents daemon bridge: started";
#[derive(Debug)]
struct DaemonNotRunning;
impl std::fmt::Display for DaemonNotRunning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("The selected device daemon is not running; omit --no-start to start it")
    }
}
impl std::error::Error for DaemonNotRunning {}
/// The command this bridge was started as leads to another version by now.
#[derive(Debug)]
struct BridgeReplaced;
impl std::fmt::Display for BridgeReplaced {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("cagents was replaced on this device; connect again")
    }
}
impl std::error::Error for BridgeReplaced {}
pub fn daemon_absent(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|error| error.is::<DaemonNotRunning>())
}
#[derive(Debug)]
struct DaemonTransitioning {
    reservation_only: bool,
}

impl std::fmt::Display for DaemonTransitioning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("The inventory lease is held but the daemon is not accepting connections")
    }
}

impl std::error::Error for DaemonTransitioning {}

pub fn daemon_transitioning(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|error| error.is::<DaemonTransitioning>())
}
/// The selected device's daemon speaks another protocol than this computer's
/// executables, so no window or command here can use it. Which side is older
/// decides which installation needs updating.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Incompatible {
    pub device: String,
    /// The protocol the device's daemon speaks.
    pub actual: u16,
}
impl Incompatible {
    /// Whether the device runs an older build.
    pub fn device_is_older(&self) -> bool {
        self.actual < crate::terminal_ipc::PROTOCOL_VERSION
    }
}
/// Whether this version requires the older daemon to be stopped before updating.
pub fn requires_offline_update(protocol: u16) -> bool {
    protocol < crate::terminal_ipc::PROTOCOL_VERSION
        && !crate::update::source::is_qualified_source(protocol)
}

/// The next step for a device whose running daemon cannot transfer its sessions.
pub fn offline_update_instructions(device: &str) -> String {
    format!(
        "Save your work and quit every Cagents window on {device}. Then stop its cagents daemon and update cagents there before reconnecting."
    )
}

impl std::fmt::Display for Incompatible {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { device, actual } = self;
        let ours = crate::terminal_ipc::PROTOCOL_VERSION;
        if self.device_is_older() {
            write!(
                f,
                "{device} runs an older cagents (protocol {actual}) than this computer (protocol {ours}). "
            )?;
            if requires_offline_update(*actual) {
                f.write_str(&offline_update_instructions(device))
            } else {
                write!(
                    f,
                    "Run `cagents device update {device}` to review and install this computer's version there."
                )
            }
        } else {
            write!(
                f,
                "{device} runs a newer cagents (protocol {actual}) than this computer (protocol {ours}). Update cagents on this computer, then connect again."
            )
        }
    }
}
impl std::error::Error for Incompatible {}
/// The protocol mismatch `error` reports, if it is one.
pub fn incompatible(error: &io::Error) -> Option<&Incompatible> {
    error.get_ref().and_then(|error| error.downcast_ref())
}
/// Whether the selected device's no-start bridge found no daemon running.
pub fn existing_daemon_missing() -> bool {
    registry().primary().existing_daemon_missing()
}
/// What the selected device's newest stream reported when it failed.
pub fn newest_stream_diagnostic() -> Option<String> {
    let stream = selected_transport(bridge_no_start())?.newest_stream()?;
    stream.failure().diagnostic(stream.carrier())
}

/// Path information, when measured or reported by the selected carrier.
pub fn connection_diagnostics() -> Option<ConnectionDiagnostics> {
    selected_transport(bridge_no_start())?
        .newest_stream()?
        .carrier()
        .connection()
}

/// What a failed read-only bridge established about the device.
pub enum RemoteStatusRefusal {
    LeaseHeld { daemon_present: bool },
    OldCli,
}

pub fn remote_status_refusal() -> Option<RemoteStatusRefusal> {
    let failure = selected_transport(true)?.newest_stream()?.failure();
    if let Some(daemon_present) = failure.held_lease_daemon_present {
        Some(RemoteStatusRefusal::LeaseHeld { daemon_present })
    } else if failure.old_cli {
        Some(RemoteStatusRefusal::OldCli)
    } else {
        None
    }
}

// Best effort: `eprintln!` would panic, ending the bridge before it serves
// anything, if SSH has already closed stderr.
pub fn report_absent_bridge() {
    use io::Write as _;
    let _ = writeln!(io::stderr().lock(), "{BRIDGE_ABSENT_MARKER}");
}
pub fn report_transitioning_bridge(error: &io::Error) {
    use io::Write as _;
    let mut stderr = io::stderr().lock();
    let _ = writeln!(stderr, "{BRIDGE_TRANSITION_MARKER}");
    // Older clients and other bridge consumers still see the held lease.
    if error
        .get_ref()
        .and_then(|cause| cause.downcast_ref::<DaemonTransitioning>())
        .is_some_and(|transition| transition.reservation_only)
    {
        let _ = writeln!(stderr, "{BRIDGE_RESERVATION_MARKER}");
    }
}

pub fn report_bridge_started() {
    use io::Write as _;
    let _ = writeln!(io::stderr().lock(), "{BRIDGE_STARTED_MARKER}");
}
/// How long a command or window waits for a device's first answer.
fn answer_wait() -> String {
    let seconds = crate::control::REMOTE_HANDSHAKE_TIMEOUT.as_secs();
    format!("{seconds} seconds")
}
/// How far a stream got on the device before any daemon reply.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum Reached {
    /// The carrier established contact with the peer.
    PeerReached = 1,
    /// cagents started there and said so.
    BridgeStarted = 2,
}
/// One stream's progress, which only that stream writes. A device's
/// state is the newest stream's, so another stream starting or ending does
/// not answer for the one a caller waited on.
#[derive(Default)]
struct StreamStatus {
    /// The device has sent something back on this stream.
    answered: std::sync::atomic::AtomicBool,
    /// The stream is waiting for its first reply, or was when the caller left.
    /// Retained on caller departure so a timed-out handshake can classify it.
    awaiting: std::sync::atomic::AtomicBool,
    /// A [`Reached`] as `u8`, or 0 for nothing known.
    reached: std::sync::atomic::AtomicU8,
    /// The private master socket used by this stream, when multiplexing.
    control: Option<String>,
    /// The session this stream is carried on, whose progress is its own.
    session: Mutex<Option<Arc<StreamStatus>>>,
    planned_carrier: CarrierDiagnostics,
    dial_failure_carrier: OnceLock<CarrierDiagnostics>,
    failure: Mutex<StreamFailure>,
}
/// The diagnostic context supplied by a carrier when it opens a session or fails to dial.
#[derive(Clone, Copy, Debug, Default)]
pub enum CarrierDiagnostics {
    #[default]
    Ssh,
    Peer(Option<ConnectionDiagnostics>),
}

impl CarrierDiagnostics {
    fn peer_label(self, device: &Device) -> &str {
        match self {
            Self::Ssh => &device.host,
            Self::Peer(_) => &device.name,
        }
    }

    fn connection(self) -> Option<ConnectionDiagnostics> {
        match self {
            Self::Ssh => None,
            Self::Peer(connection) => connection,
        }
    }

    fn recovery(self, device: &Device) -> Recovery {
        match self {
            Self::Ssh => Recovery::ssh(device),
            Self::Peer(_) => Recovery::Retry,
        }
    }
}

#[derive(Clone, Default)]
struct StreamFailure {
    unreachable: Option<UnreachableReason>,
    /// When a shared `.down` record that held this stream back without
    /// dialling expires, if that is why it failed.
    down_until: Option<std::time::SystemTime>,
    /// The remote bridge explicitly reported that its daemon was absent.
    daemon_missing: bool,
    /// Daemon presence reported by a bridge that found a held lease.
    /// Older bridges reported only the lease, which counts as presence.
    held_lease_daemon_present: Option<bool>,
    old_cli: bool,
    /// The diagnostic for any other failure of this stream.
    diagnostic: Option<String>,
}
impl StreamFailure {
    fn diagnostic(self, carrier: CarrierDiagnostics) -> Option<String> {
        let detail = self
            .unreachable
            .map(|reason| reason.to_string())
            .or(self.diagnostic);
        match (detail, carrier.connection()) {
            (Some(detail), Some(connection)) => Some(format!("{detail} ({connection})")),
            (None, Some(connection)) => Some(connection.to_string()),
            (detail, None) => detail,
        }
    }
}

impl StreamStatus {
    fn new(control: Option<&str>, peer_reached: bool, planned_carrier: CarrierDiagnostics) -> Self {
        Self {
            awaiting: true.into(),
            reached: (if peer_reached {
                Reached::PeerReached as u8
            } else {
                0
            })
            .into(),
            control: control.map(str::to_owned),
            planned_carrier,
            ..Self::default()
        }
    }

    fn failure(&self) -> StreamFailure {
        self.failure
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    fn carrier(&self) -> CarrierDiagnostics {
        self.progress().1
    }

    fn observe_login(&self) {
        if self.reached().is_none() && self.control.as_deref().is_some_and(master_listening) {
            self.reach(Reached::PeerReached);
        }
    }

    fn reach(&self, reached: Reached) {
        self.reached
            .fetch_max(reached as u8, std::sync::atomic::Ordering::AcqRel);
    }
    fn reached(&self) -> Option<Reached> {
        self.progress().0
    }

    /// Reads both values from the same session, even if a retry moves the stream.
    fn progress(&self) -> (Option<Reached>, CarrierDiagnostics) {
        use std::sync::atomic::Ordering;

        let own = self.reached.load(Ordering::Acquire);
        let session = self.session.lock().unwrap_or_else(|p| p.into_inner());
        let (peer, carrier) = session
            .as_ref()
            .map_or((0, self.planned_carrier), |session| {
                (
                    session.reached.load(Ordering::Acquire),
                    session.planned_carrier,
                )
            });
        let carrier = self.dial_failure_carrier.get().copied().unwrap_or(carrier);
        let reached = match own.max(peer) {
            1 => Some(Reached::PeerReached),
            2 => Some(Reached::BridgeStarted),
            _ => None,
        };
        (reached, carrier)
    }

    fn assess(&self, failure: &StreamFailure) -> (Option<Silence>, CarrierDiagnostics) {
        if let Some(reason) = &failure.unreachable {
            return (Some(Silence::Unreachable(reason.clone())), self.carrier());
        }
        if !self.awaiting.load(std::sync::atomic::Ordering::Acquire) {
            return (None, self.carrier());
        }
        // The master can publish after the shorter coordination wait expires.
        self.observe_login();
        let (reached, carrier) = self.progress();
        let silence = match reached {
            Some(reached) => Silence::Slow(reached),
            None => Silence::Unreachable(UnreachableReason::TimedOut),
        };
        (Some(silence), carrier)
    }
}
/// Why the newest stream to a device gave nothing back.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Silence {
    /// The carrier could not reach the device.
    Unreachable(UnreachableReason),
    /// The carrier reached it, but nothing came back before the caller gave up.
    Slow(Reached),
}
fn selected_transport(no_start: bool) -> Option<Arc<Transport>> {
    primary_context().and_then(|context| context_transport(context, no_start))
}

fn context_transport(context: &ConnectionContext, no_start: bool) -> Option<Arc<Transport>> {
    context.bridges.lock().unwrap_or_else(|p| p.into_inner())[usize::from(no_start)]
        .as_ref()
        .map(|bridge| bridge.transport.clone())
}

impl DeviceEndpoint {
    /// Whether the newest stream to this device's existing daemon found no
    /// daemon running there. Never for this computer, which has no bridge.
    pub fn existing_daemon_missing(self) -> bool {
        self.0
            .and_then(|context| context_transport(context, true))
            .and_then(|transport| transport.newest_stream())
            .is_some_and(|stream| stream.failure().daemon_missing)
    }

    /// If the newest stream to this device's existing daemon was held back by
    /// a shared `.down` record without dialling, when that record expires.
    pub fn existing_down_until(self) -> Option<std::time::SystemTime> {
        self.0
            .and_then(|context| context_transport(context, true))
            .and_then(|transport| transport.newest_stream())
            .and_then(|stream| stream.failure().down_until)
    }
}

#[cfg(test)]
fn silence(status: &StreamStatus, failure: &StreamFailure) -> Option<Silence> {
    status.assess(failure).0
}

pub fn selected() -> Option<&'static Device> {
    registry().primary().profile()
}

/// The computer whose projects, chats and Git this process works on, as a
/// sentence names it.
pub fn computer() -> &'static str {
    selected().map_or("this computer", |device| device.name.as_str())
}

/// Where the person runs a command this process tells them to, as in "in a
/// terminal on amd".
pub fn a_terminal() -> std::borrow::Cow<'static, str> {
    selected().map_or("a terminal".into(), |device| {
        format!("a terminal on {}", device.name).into()
    })
}
/// Identity policy for a daemon connection routed through one of this
/// process's device bridges.
#[doc(hidden)]
pub struct RemoteHandshake(Owner);

enum Owner {
    Entry {
        context: &'static ConnectionContext,
        binding: &'static identity::Binding,
    },
    /// A bridge-shaped socket no registry entry created. Refuse it rather
    /// than guess which device should answer there.
    Unowned,
}

impl RemoteHandshake {
    pub fn expected_id(&self) -> Option<DeviceId> {
        match &self.0 {
            Owner::Entry { binding, .. } => binding.expected(),
            Owner::Unowned => None,
        }
    }

    /// The saved device ID, consulting the saved configuration if this process
    /// started before another process bound the profile.
    pub fn refresh_expected_id(&self) -> Result<Option<DeviceId>, IdentityError> {
        match &self.0 {
            Owner::Entry { context, binding } => {
                binding.refresh_expected(&context.device).map_err(|source| {
                    IdentityError::Configuration {
                        name: context.device.name.clone(),
                        source,
                    }
                })
            }
            Owner::Unowned => Err(IdentityError::Unowned),
        }
    }

    /// Refuse a bridge no registry entry owns before anything is written to
    /// it, so the hello's proof and resume cursors never reach it.
    pub fn admit(&self) -> Result<(), IdentityError> {
        match &self.0 {
            Owner::Entry { .. } => Ok(()),
            Owner::Unowned => Err(IdentityError::Unowned),
        }
    }

    pub fn verify(&self, reported: Option<DeviceId>) -> Result<(), IdentityError> {
        match &self.0 {
            Owner::Entry { context, binding } => binding.check(&context.device, reported),
            Owner::Unowned => Err(IdentityError::Unowned),
        }
    }
}

/// The identity policy of the registry entry whose bridge `stream` connects
/// through, including a retired bridge whose socket may still have a reply
/// buffered. Explicit local sockets have a different path.
#[doc(hidden)]
pub fn remote_handshake(stream: &UnixStream) -> Option<RemoteHandshake> {
    let address = stream.peer_addr().ok()?;
    let directory = bridge_directory(address.as_pathname()?)?;
    let Some(context) = registry().owner_of(directory) else {
        return Some(RemoteHandshake(Owner::Unowned));
    };
    let binding = context.binding.as_ref()?;
    Some(RemoteHandshake(Owner::Entry { context, binding }))
}

#[cfg(feature = "test-support")]
#[doc(hidden)]
pub fn register_test_bridge(
    configuration: PathBuf,
    name: &str,
    directory: PathBuf,
) -> io::Result<DeviceEndpoint> {
    let endpoint = REGISTRY.connect_saved_from(configuration, name)?;
    if let Some(context) = endpoint.0 {
        context
            .directories
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(directory);
    }
    Ok(endpoint)
}

/// Whether `stream` connects through a device bridge, whichever device owns
/// it, rather than to a daemon on this computer.
#[doc(hidden)]
pub fn is_bridge_stream(stream: &UnixStream) -> bool {
    stream
        .peer_addr()
        .ok()
        .and_then(|address| address.as_pathname().map(is_bridge_socket))
        .unwrap_or(false)
}

/// Whether `socket` is shaped like a device bridge's socket.
#[doc(hidden)]
pub fn is_bridge_socket(socket: &Path) -> bool {
    bridge_directory(socket).is_some()
}

/// The bridge directory of a socket path shaped like a device bridge's.
fn bridge_directory(path: &Path) -> Option<&Path> {
    let directory = path.parent()?;
    let token = directory.file_name()?.to_str()?.strip_prefix("device-")?;
    (path.file_name()?.to_str()? == "daemon.sock"
        && token.len() == 12
        && token.bytes().all(|byte| byte.is_ascii_hexdigit()))
    .then_some(directory)
}

/// Whether this process was asked for this computer by name.
pub fn local_chosen() -> bool {
    LOCAL_CHOSEN.load(std::sync::atomic::Ordering::Relaxed)
}
pub fn configuration_path() -> io::Result<PathBuf> {
    crate::instance::project_dirs()
        .map(|dirs| dirs.config_dir().join("devices.json"))
        .ok_or_else(|| io::Error::other("configuration directory unavailable"))
}
/// Every saved device, whether or not this version can connect to it. A host or
/// program that can't be used is left out of its device; connect by name, which
/// says why it is refused.
pub fn list() -> io::Result<Vec<Device>> {
    list_from_path(&configuration_path()?)
}
/// Every saved device, as [`list`] gives them, each with what to tell a person
/// when it can't be used until its entries are corrected.
pub fn list_with_problems() -> io::Result<Vec<(Device, Option<String>)>> {
    list_with_problems_from_path(&configuration_path()?)
}
/// The saved device `name` to connect with, if there is one.
pub fn saved(name: &str) -> io::Result<Option<Device>> {
    saved_from_path(&configuration_path()?, name)
}

/// Every saved device that has connected before, so that its ID is known, and
/// that this version can connect to. A device saved under two names goes by
/// the first.
pub fn known() -> io::Result<Vec<(DeviceId, Device)>> {
    known_from_path(&configuration_path()?)
}

fn known_from_path(path: &Path) -> io::Result<Vec<(DeviceId, Device)>> {
    let mut known: Vec<(DeviceId, Device)> = Vec::new();
    for saved in read_devices(path)? {
        if let Some(id) = saved.device_id
            && !known.iter().any(|(other, _)| *other == id)
            && let Ok(device) = saved.into_connectable()
        {
            known.push((id, device));
        }
    }
    Ok(known)
}

/// A saved device as this computer's updates see it.
#[cfg(feature = "host")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Linked {
    pub device: Device,
    /// The same device under the other names it is saved under. It may answer
    /// under one of them where it doesn't under the first, as away from home.
    pub also: Vec<Device>,
    /// Whether it is updated together with this computer. It is unless
    /// `devices.json` says `"update_together": false` for it.
    pub together: bool,
}

/// Every saved device that this version can connect to, each once however many
/// names it is saved under.
#[cfg(feature = "host")]
pub fn linked() -> io::Result<Vec<Linked>> {
    linked_from_path(&configuration_path()?)
}

#[cfg(feature = "host")]
fn linked_from_path(path: &Path) -> io::Result<Vec<Linked>> {
    use std::collections::{BTreeMap, BTreeSet};

    let saved = read_devices(path)?;
    let is_apart = |saved: &SavedDevice| {
        let together = saved.extra.get("update_together");
        together.is_some_and(|together| together.get() == "false")
    };
    // A device can be kept apart under any of its names, also under one that
    // can't be connected to.
    let apart: BTreeSet<DeviceId> = saved
        .iter()
        .filter(|saved| is_apart(saved))
        .filter_map(|saved| saved.device_id)
        .collect();
    let mut known = BTreeMap::<DeviceId, usize>::new();
    let mut linked = Vec::<Linked>::new();
    for saved in saved {
        let id = saved.device_id;
        let together = !is_apart(&saved) && id.is_none_or(|id| !apart.contains(&id));
        let Ok(device) = saved.into_connectable() else {
            continue;
        };
        if let Some(at) = id.and_then(|id| known.get(&id)) {
            linked[*at].also.push(device);
            continue;
        }
        known.extend(id.map(|id| (id, linked.len())));
        linked.push(Linked {
            device,
            also: Vec::new(),
            together,
        });
    }
    Ok(linked)
}

/// When a window or command of this user last reached `device`, as far as is
/// known since this computer started. It asks nobody.
#[cfg(feature = "host")]
pub fn last_reached(device: &Device) -> Option<std::time::SystemTime> {
    shared_ssh::reached(&device.host)
}

/// The names saved devices had when this process last read or wrote
/// `devices.json`, by ID. A device that has since been removed keeps the
/// name it was last saved under, which still names it best.
static SAVED_NAMES: std::sync::RwLock<BTreeMap<DeviceId, String>> =
    std::sync::RwLock::new(BTreeMap::new());

fn remember_names(devices: &[SavedDevice]) {
    let mut names = SAVED_NAMES.write().unwrap_or_else(|p| p.into_inner());
    for saved in devices {
        if let Some(id) = saved.device_id
            && saved.problem.is_none()
        {
            names.insert(id, saved.device.name.clone());
        }
    }
}

/// The name of the saved device `id`, whether or not it is connected: what
/// a message about a device that isn't answering calls it. It reads no
/// file, so a view may ask: it answers from the last time this process read
/// or wrote the saved devices, as starting up and opening the device menu do.
pub fn saved_name(id: DeviceId) -> Option<String> {
    SAVED_NAMES
        .read()
        .unwrap_or_else(|p| p.into_inner())
        .get(&id)
        .cloned()
}

/// The reader refuses a larger registry, so the writer must never produce one.
const MAX_DEVICES: usize = 64;
const MAX_CONFIGURATION_BYTES: usize = 64 * 1024;

struct LoadedConfiguration {
    document: Devices,
    bindings: DeviceBindings,
    registry_device_ids: BTreeMap<String, DeviceId>,
}

fn list_from_path(path: &Path) -> io::Result<Vec<Device>> {
    Ok(read_devices(path)?
        .into_iter()
        .map(|saved| saved.device)
        .collect())
}

fn list_with_problems_from_path(path: &Path) -> io::Result<Vec<(Device, Option<String>)>> {
    Ok(read_devices(path)?
        .into_iter()
        .map(|saved| (saved.device, saved.problem))
        .collect())
}

fn saved_from_path(path: &Path, name: &str) -> io::Result<Option<Device>> {
    read_devices(path)?
        .into_iter()
        .find(|saved| saved.device.name == name)
        .map(SavedDevice::into_connectable)
        .transpose()
}

fn read_devices(path: &Path) -> io::Result<Vec<SavedDevice>> {
    Ok(read_configuration(path)?.document.devices)
}

fn bindings_path(configuration_target: &Path) -> io::Result<PathBuf> {
    Ok(configuration_directory(configuration_target)?.join(DEVICE_BINDINGS_FILE_NAME))
}

/// Names the file a fault is in: serde's own message gives only the line and
/// column.
fn unreadable(path: &Path, error: serde_json::Error) -> io::Error {
    io::Error::other(format!("{} can't be read: {error}", path.display()))
}

fn read_bindings(path: &Path) -> io::Result<DeviceBindings> {
    use std::{io::Read, os::unix::fs::OpenOptionsExt};
    let bytes = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC | libc::O_NOFOLLOW)
        .open(path)
        .and_then(|file| {
            if !file.metadata()?.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "device-bindings.json must be a regular file",
                ));
            }
            let mut bytes = Vec::new();
            file.take(MAX_CONFIGURATION_BYTES as u64 + 1)
                .read_to_end(&mut bytes)?;
            Ok(bytes)
        });
    match bytes {
        Ok(bytes) => {
            if bytes.len() > MAX_CONFIGURATION_BYTES {
                return Err(io::Error::other("device-bindings.json exceeds 64 KiB"));
            }
            let bindings: DeviceBindings =
                serde_json::from_slice(&bytes).map_err(|error| unreadable(path, error))?;
            if bindings.bindings.len() + bindings.unusable.len() > MAX_DEVICES {
                return Err(io::Error::other(
                    "device-bindings.json binds at most 64 devices",
                ));
            }
            for name in bindings.bindings.keys().chain(bindings.unusable.keys()) {
                validate_name(name).map_err(|error| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "{} has a device name that can't be used, {name:?}: {error}. Correct or remove it: until then, none of your saved devices can be used.",
                            path.display()
                        ),
                    )
                })?;
            }
            Ok(bindings)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(DeviceBindings::default()),
        Err(error) => Err(error),
    }
}

fn read_configuration(path: &Path) -> io::Result<LoadedConfiguration> {
    use std::{io::Read, os::unix::fs::OpenOptionsExt};
    // Resolve symlinks once so `devices.json` and `device-bindings.json` are
    // read from the same target directory. `canonicalize` inspects metadata
    // without opening FIFOs, preserving nonblocking FIFO rejection below.
    let target = configuration_target(path)?;
    // A configuration source must be a regular file. Open nonblocking before
    // checking the descriptor so a FIFO cannot wait for a writer; ordinary
    // symlinks to regular configurations retain their existing behavior.
    let bytes = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(&target)
        .and_then(|file| {
            if !file.metadata()?.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "devices.json must be a regular file",
                ));
            }
            let mut bytes = Vec::new();
            file.take(MAX_CONFIGURATION_BYTES as u64 + 1)
                .read_to_end(&mut bytes)?;
            Ok(bytes)
        });
    let mut document = match bytes {
        Ok(bytes) => {
            if bytes.len() > MAX_CONFIGURATION_BYTES {
                return Err(io::Error::other("devices.json exceeds 64 KiB"));
            }
            let typed: TypedDevices =
                serde_json::from_slice(&bytes).map_err(|error| unreadable(&target, error))?;
            if typed.devices.len() > MAX_DEVICES {
                return Err(io::Error::other("configure at most 64 devices"));
            }
            let devices = typed
                .devices
                .iter()
                .enumerate()
                .map(|(index, entry)| SavedDevice::from_entry(entry, index + 1, &target))
                .collect::<io::Result<Vec<_>>>()?;
            let mut names = std::collections::HashSet::new();
            if let Some(repeated) = devices
                .iter()
                .map(|saved| &saved.device.name)
                .find(|name| !names.insert(*name))
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "More than one device in {} is named {repeated}. Rename or remove all but one: until then, none of your saved devices can be used.",
                        target.display()
                    ),
                ));
            }
            Devices {
                devices,
                extra: typed.extra,
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Devices::default(),
        Err(error) => return Err(error),
    };
    let bindings_path = bindings_path(&target)?;
    let bindings = read_bindings(&bindings_path)?;
    let mut registry_device_ids = BTreeMap::new();
    for saved in &mut document.devices {
        let name = &saved.device.name;
        if let Some(id) = saved.device_id {
            registry_device_ids.insert(name.clone(), id);
        }
        // The other devices are not in doubt, so a device with a problem is
        // refused alone, wherever it would be used.
        if saved.problem.is_some() {
            continue;
        }
        if let Some(typed) = bindings.unusable.get(name) {
            let remedy = match saved.device_id {
                Some(id) => {
                    format!("remove {name} from that file to go by its ID in devices.json, {id}")
                }
                None => format!("remove {name} from that file to connect to it as a new device"),
            };
            let file = bindings_path.display();
            saved.problem = Some(if typed.len() > 1 {
                format!(
                    "{name} is in {file} more than once. Keep only the one with the right ID, or {remedy}."
                )
            } else {
                format!(
                    "The ID of {name} in {file} isn't a device ID. Correct it there, or {remedy}."
                )
            });
            continue;
        }
        match (saved.device_id, bindings.bindings.get(name).copied()) {
            (Some(in_registry), Some(in_bindings)) if in_registry != in_bindings => {
                saved.problem = Some(format!(
                    "The saved IDs of {name} differ: {in_registry} in devices.json, {in_bindings} in {DEVICE_BINDINGS_FILE_NAME}. Both files are in {}. Give {name} the same ID in both, or remove {name} from both, then connect again.",
                    configuration_directory(&target)?.display(),
                ));
            }
            (None, Some(in_bindings)) => {
                saved.device_id = Some(in_bindings);
            }
            _ => {}
        }
    }
    remember_names(&document.devices);
    Ok(LoadedConfiguration {
        document,
        bindings,
        registry_device_ids,
    })
}
/// Whether `name` can name a saved device.
pub fn validate_name(name: &str) -> io::Result<()> {
    if name == "local"
        || name.is_empty()
        || name.len() > 16
        || !name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
    {
        return Err(io::Error::other(
            "device names must be 1–16 ASCII letters, digits, hyphens or underscores; local is reserved",
        ));
    }
    Ok(())
}
/// Whether `host` can be given to SSH as the computer to connect to.
fn valid_host(host: &str) -> bool {
    !host.is_empty()
        && !host.starts_with('-')
        && !host
            .bytes()
            .any(|c| c.is_ascii_whitespace() || c.is_ascii_control())
}
fn valid_executable(executable: &str) -> bool {
    !executable.is_empty() && !executable.bytes().any(|c| c.is_ascii_control())
}
fn validate(device: &Device) -> io::Result<()> {
    validate_name(&device.name)?;
    if !valid_host(&device.host) || !valid_executable(&device.executable) {
        return Err(io::Error::other("invalid SSH host or remote executable"));
    }
    Ok(())
}
/// Refuses `name`, which no saved device has, with those that are saved and
/// how to add one.
pub fn not_saved(name: &str) -> String {
    let saved = list().unwrap_or_default();
    let configuration = configuration_path().map_or_else(
        |_| "devices.json".to_owned(),
        |path| path.display().to_string(),
    );
    not_saved_among(name, &saved, &configuration)
}

fn not_saved_among(name: &str, saved: &[Device], configuration: &str) -> String {
    /// The most names it gives.
    const NAMED: usize = 10;
    let mut names: Vec<&str> = saved.iter().map(|device| device.name.as_str()).collect();
    names.sort_unstable();
    let more = names.len().saturating_sub(NAMED);
    names.truncate(NAMED);
    let mut listed = names.join(", ");
    if more > 0 {
        listed.push_str(&format!(" and {more} more"));
    }
    let saved = if listed.is_empty() {
        String::new()
    } else {
        format!(" Saved: {listed}.")
    };
    format!(
        "No saved device is named {name:?}.{saved} Add one with “Connect to a device” in the app, or to {configuration}."
    )
}

pub fn select(name: Option<&str>) -> io::Result<()> {
    if name == Some("local") {
        LOCAL_CHOSEN.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    let Some(name) = name.filter(|name| *name != "local") else {
        return Ok(());
    };
    let configuration = configuration_path()?;
    let loaded = read_configuration(&configuration)?;
    let saved = loaded
        .document
        .devices
        .into_iter()
        .find(|saved| saved.device.name == name)
        .ok_or_else(|| io::Error::other(not_saved(name)))?;
    let mirrored = saved.device_id.is_some()
        && loaded.bindings.bindings.get(&saved.device.name).copied() == saved.device_id;
    let binding = identity::Binding::with_mirror_state(configuration, saved.device_id, mirrored);
    let device = saved.into_connectable()?;
    // Before the selection itself, so nothing that sees it still finds this
    // process acting for the local computer.
    crate::device_selection::select_remote();
    REGISTRY.select_primary(ConnectionContext::with_binding(device, Some(binding)))?;
    // Every daemon connection is now an SSH stream costing about ten
    // descriptors. At the customary soft limit, a window holding its cards
    // and chats ran out at about ninety, and the bridge then dropped each new
    // connection with its request unread, which its client read as a reset.
    // SSH, which polls, keeps the raised limit: restoring it takes a
    // pre-exec hook, which would make each stream's spawn of this large
    // process a full fork rather than a `posix_spawn`. cagents' own
    // executables, which start rarely, get back the limit this process was
    // given (`descriptor_limit::companion`), so a daemon one of them starts
    // still gives its terminals that limit.
    crate::descriptor_limit::raise();
    Ok(())
}
/// A namespace independent of both the local primary window and other devices.
pub fn window_slot(slot: Option<&str>) -> io::Result<Option<String>> {
    if let Some(slot) = slot {
        crate::instance::validate_window_slot(slot)?;
    }
    match selected() {
        None => {
            if slot.is_some_and(|slot| slot.starts_with("device-")) {
                return Err(io::Error::other(
                    "window names beginning device- are reserved for device windows",
                ));
            }
            Ok(slot.map(str::to_owned))
        }
        Some(device) => Ok(Some(scoped_window_slot(
            &device.name,
            slot.unwrap_or(crate::instance::PRIMARY_WINDOW),
        ))),
    }
}
pub fn scoped_window_slot(device: &str, slot: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(format!("{device}\0{slot}"));
    format!("device-{}", crate::digest::hex(&digest[..8]))
}
// Keep the same width as a named device slot so older launchers can reopen
// the exact name within the same Unix-socket path budget. Named hashes are hex.
const FRESH_WINDOW_PREFIX: &str = "device-w";

pub fn fresh_window_slot() -> String {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    let id = uuid::Uuid::new_v4();
    format!(
        "{FRESH_WINDOW_PREFIX}{}",
        URL_SAFE_NO_PAD.encode(&id.as_bytes()[..11])
    )
}

fn is_fresh_window_slot(slot: &str) -> bool {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    slot.strip_prefix(FRESH_WINDOW_PREFIX)
        .is_some_and(|suffix| suffix.len() == 15 && URL_SAFE_NO_PAD.decode(suffix).is_ok())
}

pub struct Cleanup;
impl Drop for Cleanup {
    fn drop(&mut self) {
        registry().close_all();
    }
}

/// A shutdown wakes every descriptor waiter without an idle polling timer.
struct Cancellation {
    flag: std::sync::atomic::AtomicBool,
    reader: UnixStream,
    writer: UnixStream,
}
impl Cancellation {
    fn new() -> io::Result<Self> {
        let (reader, writer) = UnixStream::pair()?;
        Ok(Self {
            flag: std::sync::atomic::AtomicBool::new(false),
            reader,
            writer,
        })
    }
    fn is_cancelled(&self) -> bool {
        self.flag.load(std::sync::atomic::Ordering::Acquire)
    }
    fn cancel(&self) {
        self.flag.store(true, std::sync::atomic::Ordering::Release);
        let _ = self.writer.shutdown(std::net::Shutdown::Both);
    }
}
/// Workers retain their transport resources, never the context/Bridge owner.
/// This prevents a cycle from making cancellation depend on process exit.
struct Transport {
    device: Device,
    carrier: Arc<dyn Carrier>,
    no_start: bool,
    directory: PathBuf,
    pool: Arc<Mutex<Vec<Master>>>,
    paused: Mutex<Option<Instant>>,
    accept_error: Mutex<Option<String>>,
    /// The newest stream's progress: the one a caller that just connected
    /// waits on.
    stream: Mutex<Option<Arc<StreamStatus>>>,
    cancelled: Cancellation,
}
impl Transport {
    fn newest_stream(&self) -> Option<Arc<StreamStatus>> {
        self.stream
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    fn begin_stream(
        &self,
        control: Option<&str>,
        peer_reached: bool,
        carrier: CarrierDiagnostics,
    ) -> Arc<StreamStatus> {
        let status = Arc::new(StreamStatus::new(control, peer_reached, carrier));
        *self.stream.lock().unwrap_or_else(|p| p.into_inner()) = Some(status.clone());
        status
    }
}

impl Drop for Transport {
    fn drop(&mut self) {
        self.carrier.close_bridge(self);
        let _ = fs::remove_file(self.directory.join("daemon.sock"));
        let _ = fs::remove_dir(&self.directory);
    }
}
struct Bridge {
    transport: Arc<Transport>,
    worker: Option<thread::JoinHandle<()>>,
}
impl Drop for Bridge {
    fn drop(&mut self) {
        self.transport.cancelled.cancel();
        if let Some(worker) = self.worker.take() {
            join_bounded(worker, MASTER_EXIT_TIMEOUT);
        }
    }
}
fn join_bounded<T>(worker: thread::JoinHandle<T>, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while !worker.is_finished() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    if worker.is_finished() {
        let _ = worker.join();
    }
    // An OS operation that remains stuck cannot block the UI indefinitely.
    // Its worker still owns cancelled resources until it completes; another
    // context never reuses that private directory or master pool.
}

fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}
/// The device's executable as its shell should read it: `~/` names the
/// device user's home, which this computer cannot know, so the device's own
/// shell supplies it. A POSIX shell, fish and csh all read this form.
fn remote_executable(executable: &str) -> String {
    match executable.strip_prefix("~/") {
        Some(rest) => format!("\"$HOME\"/{}", quote(rest)),
        None => quote(executable),
    }
}
// Shared by the bridge and the install probe so they agree on whether the
// selected executable can be reached over SSH.
const FIND_REMOTE_CLI: &str = "find_cagents() { \
    if executable=$(command -v \"$1\" 2>/dev/null); then \
        printf '%s\\n' \"$executable\"; \
    elif [ \"$1\" = cagents ] && [ -n \"$HOME\" ] && \
        [ -f \"$HOME/.local/bin/cagents\" ] && [ -x \"$HOME/.local/bin/cagents\" ]; then \
        printf '%s\\n' \"$HOME/.local/bin/cagents\"; \
    else \
        return 1; \
    fi; \
}";

#[doc(hidden)]
pub fn remote_cli_command(executable: &str, arguments: &str) -> String {
    if executable == DEFAULT_EXECUTABLE {
        // The remote user's shell may be fish or csh. Run the lookup in a
        // non-interactive POSIX shell and keep the remote PATH precedence.
        let script = format!(
            "{FIND_REMOTE_CLI}; executable=$(find_cagents cagents) || executable=cagents; exec \"$executable\" \"$@\""
        );
        format!("/bin/sh -c {} cagents {arguments}", quote(&script))
    } else {
        format!("{} {arguments}", remote_executable(executable))
    }
}

/// `ssh HOST EXECUTABLE ARGUMENTS` as a person would type it on this
/// computer. The device's shell, not this one, must read `~/`, and this
/// shell must not split or expand anything else, so those are quoted.
fn ssh_command_hint(host: &str, executable: &str, arguments: &str) -> String {
    let plain = |path: &str| {
        !path.is_empty()
            && path
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"/._-+".contains(&byte))
    };
    if plain(executable) {
        format!("ssh {host} {executable} {arguments}")
    } else if executable.strip_prefix("~/").is_some_and(plain) {
        format!("ssh {host} '{executable} {arguments}'")
    } else {
        format!(
            "ssh {host} {}",
            quote(&format!("{} {arguments}", remote_executable(executable)))
        )
    }
}
/// A per-connection stream's SSH: streams share an authenticated transport
/// through OpenSSH multiplexing. These options deliberately override the
/// user's own ControlMaster settings: a master cagents starts carries its
/// keepalives, is counted against `STREAMS_PER_MASTER`, and is one `Cleanup`
/// may stop. These masters, for devices whose cagents predates multiplexed
/// sessions, are private to this process rather than shared between cagents
/// processes, so closing the window or finishing a command leaves no usable
/// transport behind. A multiplexed session's master is shared instead; see
/// [`session_ssh`].
fn ssh(control: Option<&str>) -> Command {
    let mut command = plain_ssh();
    share_master(&mut command, control);
    command
}
fn share_master(command: &mut Command, control: Option<&str>) {
    if let Some(control) = control {
        command.args([
            "-o",
            "ControlMaster=auto",
            "-o",
            &format!("ControlPath={control}"),
            "-o",
            &format!("ControlPersist={MASTER_PERSIST_SECONDS}"),
        ]);
    } else {
        never_master(command);
    }
}
/// Keeps SSH from becoming the user's own master, where their configuration
/// has the first connection be one: cagents ends its connections with what
/// they are for, which would end every session of the user's riding on it. A
/// master of theirs that listens still carries it.
fn never_master(command: &mut Command) {
    command.args(["-o", "ControlMaster=no"]);
}
/// A multiplexed session's SSH, by its `route`: through the master every
/// cagents process of this user and instance shares for its destination
/// (`shared_ssh`), or on its own. A session that leads becomes that master
/// when none listens, and keeps only a client of it: OpenSSH detaches the
/// master, which ends `SHARED_MASTER_PERSIST_SECONDS` after its last session
/// and is never told to exit by cagents. A session that joins only rides a
/// master that listens. One on its own rides a master of the user's that
/// listens, by their configuration, and never becomes one ([`never_master`]).
fn session_ssh(route: &shared_ssh::Route, connect_timeout: Option<Duration>) -> Command {
    use shared_ssh::Route;
    let mut command = match route {
        Route::Lead(_) => shared_ssh::scope::ssh(),
        Route::Join(_) | Route::Alone => Command::new("ssh"),
    };
    ssh_options(&mut command, connect_timeout);
    compress_stream(&mut command);
    match route {
        Route::Lead(master) => command.args([
            "-o",
            "ControlMaster=auto",
            "-o",
            &format!("ControlPath={}", master.control),
            "-o",
            &format!(
                "ControlPersist={}",
                shared_ssh::SHARED_MASTER_PERSIST_SECONDS
            ),
        ]),
        Route::Join(master) => command.args([
            "-o",
            "ControlMaster=no",
            "-o",
            &format!("ControlPath={}", master.control),
        ]),
        Route::Alone => {
            never_master(&mut command);
            &mut command
        }
    };
    command
}
/// Whether saved device `name` answers on the network again, found by running
/// nothing there. A login it refuses is an answer too, which connecting then
/// explains. Dropping this ends its SSH.
#[cfg(feature = "ui")]
pub async fn answers(name: &str) -> bool {
    /// Longer than `ConnectTimeout`, for a login that hangs.
    const LOOK: Duration = Duration::from_secs(25);
    let Ok(Some(device)) = saved(name) else {
        // No longer saved, which connecting says.
        return true;
    };
    let mut command = tokio::process::Command::from(lone_ssh());
    command
        .args(["--", &device.host, "true"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    match tokio::time::timeout(LOOK, command.output()).await {
        Ok(Ok(output)) => {
            output.status.code().is_some_and(|code| code != 255)
                || !ssh_diagnostics::never_answered(&String::from_utf8_lossy(&output.stderr))
        }
        _ => false,
    }
}
fn plain_ssh() -> Command {
    let mut command = Command::new("ssh");
    ssh_options(&mut command, None);
    command
}
/// [`session_ssh`] joining any shared master for `host`, for UI port forwarding.
#[cfg(feature = "ui")]
#[doc(hidden)]
pub fn joining_session_ssh(host: &str) -> Command {
    let route = shared_ssh::joining(host);
    session_ssh(&route, None)
}

/// [`plain_ssh`] for one command.
#[doc(hidden)]
pub fn lone_ssh() -> Command {
    let mut command = plain_ssh();
    never_master(&mut command);
    command
}
/// How long [`run_cli`] waits for a device, connecting included.
const CLI_TIMEOUT: Duration = Duration::from_secs(40);
const CLI_OUTPUT_LIMIT: usize = 64 * 1024;

/// Runs `cagents ARGUMENTS` on `device` for one short answer. What varies goes
/// in `input`, never in the command line the device's shell reads. An error
/// means it couldn't be run or didn't finish in time.
pub fn run_cli(
    device: &Device,
    arguments: &'static str,
    input: Vec<u8>,
) -> io::Result<crate::process::ProcessOutput> {
    validate(device)?;
    // A master this left behind would hold the output open, too.
    let ssh = lone_ssh();
    let mut spec = crate::process::CommandSpec::new(ssh.get_program())
        .args(ssh.get_args())
        .args(["--", device.host.as_str()])
        .arg(remote_cli_command(&device.executable, arguments))
        .stdin(input)
        .timeout(CLI_TIMEOUT)
        .output_limits(CLI_OUTPUT_LIMIT, CLI_OUTPUT_LIMIT);
    for (name, value) in ssh.get_envs() {
        spec = match value {
            Some(value) => spec.env(name, value),
            None => spec.env_remove(name),
        };
    }
    crate::process::SystemProcessExecutor
        .execute_here(&spec)
        .map_err(io::Error::other)
}

fn ssh_options(command: &mut Command, connect_timeout: Option<Duration>) {
    let timeout = connect_timeout.map_or(CONNECT_TIMEOUT.as_secs(), |timeout| {
        timeout.as_secs().max(1)
    });
    // A session's capability is this computer's alone; on the device it
    // proves itself through a link instead. A `SendEnv` must not carry it.
    command.env_remove(crate::agent_execution::AUTHORITY_ENV);
    command.args(["-T", "-o", "BatchMode=yes", "-o"]);
    command.arg(format!("ConnectTimeout={timeout}"));
    command.arg("-o");
    command.arg(format!(
        "ServerAliveInterval={}",
        SSH_ALIVE_INTERVAL.as_secs()
    ));
    command.arg("-o");
    command.arg(format!("ServerAliveCountMax={SSH_ALIVE_COUNT}"));
}
/// Conversations and terminals are text, which shrinks several times over,
/// and a chat opens only once its window has crossed. Only the connections
/// that carry them ask for this: an update is compressed already. So is what a
/// device says over [`multiplex`] since 0.2.25, but not what an older one does.
fn compress_stream(command: &mut Command) {
    command.args(["-o", "Compression=yes"]);
}
fn bridge_command(transport: &Transport, control: Option<&str>) -> Command {
    let mut command = plain_ssh();
    compress_stream(&mut command);
    share_master(&mut command, control);
    command.args(["--", &transport.device.host]);
    let arguments = if transport.no_start {
        "--no-start daemon bridge"
    } else {
        "daemon bridge"
    };
    command.arg(remote_cli_command(&transport.device.executable, arguments));
    command
}
/// The control socket of one master, or `None` where SSH could not use it:
/// OpenSSH binds a 17-byte temporary suffix within the socket address limit and
/// reads the option as a configuration line with its own quoting and `%` tokens.
fn control_path(directory: &Path, master: usize) -> Option<String> {
    usable_control_path(&directory.join(format!("ssh-{master}")))
}
/// `path` as a `ControlPath`, under the rules [`control_path`] gives.
fn usable_control_path(path: &Path) -> Option<String> {
    let path = path.to_str()?.to_owned();
    // SAFETY: sockaddr_un is plain data for which all-zero bytes are valid.
    let limit = unsafe { std::mem::zeroed::<libc::sockaddr_un>() }
        .sun_path
        .len();
    (path.len() + 17 < limit
        && path
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"/._-".contains(&c)))
    .then_some(path)
}
#[derive(Default)]
struct Master {
    streams: usize,
    /// Held while the first stream authenticates, so a burst shares its handshake.
    starting: Arc<Mutex<()>>,
}
/// One stream's place on the least-numbered master with room for it.
struct Slot {
    index: usize,
    pool: Arc<Mutex<Vec<Master>>>,
}
impl Slot {
    fn acquire(pool: &Arc<Mutex<Vec<Master>>>) -> (Self, Arc<Mutex<()>>) {
        let mut masters = pool.lock().unwrap_or_else(|poison| poison.into_inner());
        let index = masters
            .iter()
            .position(|master| master.streams < STREAMS_PER_MASTER)
            .unwrap_or_else(|| {
                masters.push(Master::default());
                masters.len() - 1
            });
        masters[index].streams += 1;
        (
            Self {
                index,
                pool: pool.clone(),
            },
            masters[index].starting.clone(),
        )
    }
}
impl Drop for Slot {
    fn drop(&mut self) {
        self.pool.lock().unwrap_or_else(|p| p.into_inner())[self.index].streams -= 1;
    }
}
/// Each process owns its private local proxy. No exported socket is trusted by
/// UID alone across hosts: the control sockets stay on this host in private
/// directories of the instance's runtime directory, the proxy's beside it and
/// the masters shared between this user's processes in `ssh/`, and grant only
/// the SSH access their owner already has.
pub fn socket_path() -> io::Result<Option<PathBuf>> {
    socket_path_with_policy(bridge_no_start())
}

fn bridge_no_start() -> bool {
    primary_context().is_some_and(|context| context.no_start) || process_no_start()
}

/// Whether ordinary work through `context` may not start its daemon.
fn context_no_start(context: &ConnectionContext) -> bool {
    context.no_start || process_no_start()
}

fn process_no_start() -> bool {
    crate::control::daemon_autostart_disabled()
        || crate::instance::window_restore_policy()
            == crate::instance::WindowRestorePolicy::ExistingOnly
}

/// Whether work nobody asked for, such as restoring this window's panes, may
/// start its daemon or device bridge.
pub fn unattended_start_allowed() -> bool {
    registry().primary().unattended_start_allowed()
}

/// An issued initial pane keeps its read-only transport even after the
/// window's startup gate has finished and new operations use autostart.
pub(crate) fn existing_socket_path() -> io::Result<Option<PathBuf>> {
    socket_path_with_policy(true)
}

fn socket_path_with_policy(no_start: bool) -> io::Result<Option<PathBuf>> {
    primary_context()
        .map(|context| context.socket_path_with_policy(no_start))
        .transpose()
}
impl ConnectionContext {
    #[cfg(test)]
    fn socket_path(&self) -> io::Result<PathBuf> {
        self.socket_path_with_policy(bridge_no_start())
    }

    fn socket_path_with_policy(&self, no_start: bool) -> io::Result<PathBuf> {
        self.socket_path_in(no_start, || {
            Ok(crate::instance::runtime_directory()?.join(crate::instance::runtime_subdirectory()))
        })
    }

    fn socket_path_in(
        &self,
        no_start: bool,
        runtime: impl FnOnce() -> io::Result<PathBuf>,
    ) -> io::Result<PathBuf> {
        let no_start = self.no_start || no_start;
        let mut bridges = self.bridges.lock().unwrap_or_else(|p| p.into_inner());
        let bridge = &mut bridges[usize::from(no_start)];
        if self.closed.load(std::sync::atomic::Ordering::Acquire) {
            return Err(io::Error::other("device connection is closed"));
        }
        evict_stopped(bridge);
        if let Some(bridge) = bridge.as_ref() {
            return Ok(bridge.transport.directory.join("daemon.sock"));
        }
        let runtime = runtime()?;
        crate::secure_file::prepare_private_directory(&runtime)?;
        let token = uuid::Uuid::new_v4().simple().to_string();
        let directory = runtime.join(format!("device-{}", &token[..12]));
        let cancelled = Cancellation::new()?;
        fs::create_dir(&directory)?;
        self.directories
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(directory.clone());
        let transport = Arc::new(Transport {
            device: self.device.clone(),
            carrier: self.carrier.clone(),
            no_start,
            directory,
            pool: Arc::new(Mutex::new(Vec::new())),
            paused: Mutex::new(None),
            accept_error: Mutex::new(None),
            stream: Mutex::new(None),
            cancelled,
        });
        fs::set_permissions(&transport.directory, fs::Permissions::from_mode(0o700))?;
        let path = transport.directory.join("daemon.sock");
        let listener =
            crate::descriptor::with_socket_address(&path, |path| crate::descriptor::bind(path))?;
        listener.set_nonblocking(true)?;
        let owned = transport.clone();
        let worker = thread::Builder::new()
            .name("cagents-device-bridge".into())
            .spawn(move || run_bridge(listener, owned))?;
        *bridge = Some(Bridge {
            transport,
            worker: Some(worker),
        });
        Ok(path)
    }
}
/// Forgets a bridge whose worker has stopped, so the next connection builds
/// another rather than being sent to a socket nothing accepts on.
fn evict_stopped(bridge: &mut Option<Bridge>) {
    if bridge.as_ref().is_some_and(|bridge| {
        bridge.transport.cancelled.is_cancelled()
            || bridge
                .worker
                .as_ref()
                .is_some_and(thread::JoinHandle::is_finished)
    }) {
        drop(bridge.take());
    }
}
/// The longest a bridge waits before accepting again after a transient error.
const ACCEPT_BACKOFF_LIMIT: Duration = Duration::from_secs(1);
fn record_bridge_error(transport: &Transport, error: &io::Error) {
    *transport
        .accept_error
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = Some(format!(
        "the local bridge could not accept a connection: {error}"
    ));
}
fn run_bridge(listener: UnixListener, transport: Arc<Transport>) {
    run_bridge_with(listener, transport, crate::descriptor::accept);
}
fn run_bridge_with(
    listener: UnixListener,
    transport: Arc<Transport>,
    accept: impl FnMut(&UnixListener) -> io::Result<(UnixStream, std::os::unix::net::SocketAddr)>,
) {
    multiplex::run(listener, transport, accept);
}
/// Spawn one stream. When its master is not listening this stream becomes it
/// (`ControlMaster=auto`, which also reconnects alone past a stale, unresponsive
/// or full master); later streams wait for that socket instead of racing it.
/// Killing a stream never stops the master, which OpenSSH detaches. Connecting
/// to the control socket and hanging up is how liveness is read without a
/// process per stream; the master discards such a client.
fn master_listening(path: &str) -> bool {
    crate::control::connect_control_socket(Path::new(path), Duration::from_millis(5)).is_ok()
}

fn spawn_stream(
    transport: &Arc<Transport>,
    control: Option<&str>,
    starting: &Mutex<()>,
    stream: UnixStream,
) -> io::Result<Forwarding> {
    let device = &transport.device;
    let (_starting, waited) = if control.is_some() {
        match starting.try_lock() {
            Ok(guard) => (Some(guard), false),
            Err(TryLockError::Poisoned(poison)) => (Some(poison.into_inner()), false),
            Err(TryLockError::WouldBlock) => {
                (Some(lock_starting(starting, &transport.cancelled)?), true)
            }
        }
    } else {
        (None, false)
    };
    if transport.cancelled.is_cancelled() {
        return Err(io::Error::other("device connection is closed"));
    }
    let listening = || control.is_some_and(master_listening);
    let logged_in = listening();
    let cold = control.is_some() && !logged_in;
    let status = transport.begin_stream(control, logged_in, CarrierDiagnostics::Ssh);
    // Forward immediately, even while the first stream coordinates startup.
    // SSH can successfully run the bridge without publishing a master socket;
    // waiting here before forwarding would expire the daemon's handshake.
    let mut forwarding = bridge_command(transport, control)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .and_then(|child| Forwarding::start(child, stream, Some(transport.clone()), status.clone()))
        .inspect_err(|error| {
            status
                .failure
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .diagnostic = Some(format!("Could not start SSH to {}: {error}", device.host));
            status
                .awaiting
                .store(false, std::sync::atomic::Ordering::Release);
        })?;
    // A stream that waited through a failed start must not make the rest queue
    // behind its own attempt; they fail or connect in parallel as before.
    let deadline = Instant::now() + MASTER_START_TIMEOUT;
    while !transport.cancelled.is_cancelled()
        && cold
        && !waited
        && !listening()
        && !forwarding
            .status
            .answered
            .load(std::sync::atomic::Ordering::Acquire)
        && !forwarding
            .downstream
            .as_ref()
            .is_some_and(thread::JoinHandle::is_finished)
        && matches!(forwarding.child.try_wait(), Ok(None))
    {
        if Instant::now() >= deadline {
            tracing::warn!(
                device = device.name,
                "SSH did not share a connection in time; connecting separately for now"
            );
            *transport
                .paused
                .lock()
                .unwrap_or_else(|poison| poison.into_inner()) =
                Some(Instant::now() + MULTIPLEX_RETRY);
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    // A master this stream started listens once SSH has logged in, so the
    // device was reached even if a slow login keeps cagents from starting.
    if cold && listening() {
        forwarding.status.reach(Reached::PeerReached);
    }
    if cold
        && !listening()
        && forwarding
            .status
            .answered
            .load(std::sync::atomic::Ordering::Acquire)
    {
        // Successful remote output proves authentication and remote startup
        // finished. A master would already have published its socket, so this
        // is a functional separate connection rather than a slow master.
        *transport
            .paused
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = Some(Instant::now() + MULTIPLEX_RETRY);
    }
    Ok(forwarding)
}

/// Owns the transport and every pipe worker, including during partial setup.
/// Shutdown wakes local readers, reaps the child, and cancels diagnostics that
/// a detached SSH master might otherwise keep open after its stream ends.
struct Forwarding {
    child: std::process::Child,
    stream: UnixStream,
    upstream: Option<thread::JoinHandle<io::Result<u64>>>,
    downstream: Option<thread::JoinHandle<io::Result<u64>>>,
    diagnostics: Option<thread::JoinHandle<ForwardingDiagnostics>>,
    stop_diagnostics: Arc<Cancellation>,
    status: Arc<StreamStatus>,
    settled: bool,
    caller_abandoned: bool,
    transport: Option<Arc<Transport>>,
}
impl Forwarding {
    fn start(
        mut child: std::process::Child,
        stream: UnixStream,
        transport: Option<Arc<Transport>>,
        status: Arc<StreamStatus>,
    ) -> io::Result<Self> {
        let stop = match Cancellation::new() {
            Ok(stop) => Arc::new(stop),
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error);
            }
        };
        let mut forwarding = Self {
            child,
            stream,
            upstream: None,
            downstream: None,
            diagnostics: None,
            stop_diagnostics: stop,
            status,
            settled: false,
            caller_abandoned: false,
            transport,
        };
        let mut input = forwarding
            .child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("SSH stdin unavailable"))?;
        let mut output = forwarding
            .child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("SSH stdout unavailable"))?;
        let stderr = forwarding
            .child
            .stderr
            .take()
            .ok_or_else(|| io::Error::other("SSH stderr unavailable"))?;
        // Pipe and socket copies must observe cancellation even when a peer
        // stops reading or a detached master retains a pipe descriptor.
        nonblocking(&input)?;
        nonblocking(&output)?;
        nonblocking(&stderr)?;
        forwarding.stream.set_nonblocking(true)?;
        let mut reader = forwarding.stream.try_clone()?;
        let mut writer = forwarding.stream.try_clone()?;
        let stop = forwarding.stop_diagnostics.clone();
        let transport = forwarding.transport.clone();
        forwarding.upstream = Some(
            thread::Builder::new()
                .name("cagents-device-input".into())
                .spawn(move || {
                    copy_transport(&mut reader, &mut input, &stop, transport.as_deref(), None)
                })?,
        );
        let status = forwarding.status.clone();
        let stop = forwarding.stop_diagnostics.clone();
        let transport = forwarding.transport.clone();
        forwarding.downstream = Some(
            thread::Builder::new()
                .name("cagents-device-output".into())
                .spawn(move || {
                    copy_transport(
                        &mut output,
                        &mut writer,
                        &stop,
                        transport.as_deref(),
                        Some(&status),
                    )
                })?,
        );
        let stop = forwarding.stop_diagnostics.clone();
        let status = forwarding.status.clone();
        forwarding.diagnostics = Some(
            thread::Builder::new()
                .name("cagents-device-stderr".into())
                .spawn(move || capture_diagnostics(stderr, &stop, &status))?,
        );
        Ok(forwarding)
    }

    fn finish(mut self, device: &Device) -> io::Result<()> {
        let result = self
            .downstream
            .take()
            .expect("forwarding output started")
            .join()
            .unwrap_or_else(|_| Err(io::Error::other("SSH output worker panicked")));
        if result.as_ref().is_err_and(output_peer_closed) {
            self.caller_abandoned = true;
            // Dropping the forwarding guard ends this SSH session even if the
            // remote command is waiting for a daemon reply. A mux master can
            // keep serving the other sessions.
            return Ok(());
        }
        // EOF and copy failure must wake the input worker before waiting for
        // the child, whose remote command may itself be waiting for stdin EOF.
        // Wake the input copier (and remote stdin) while retaining our output
        // half until the child's typed failure is recorded. A caller seeing EOF
        // can then classify absence without racing the SSH teardown worker.
        let _ = self.stream.shutdown(std::net::Shutdown::Read);
        if result.is_err() {
            let _ = self.child.kill();
        }
        let deadline = Instant::now() + MASTER_EXIT_TIMEOUT;
        let status = loop {
            if let Some(status) = self.child.try_wait()? {
                break status;
            }
            if Instant::now() >= deadline
                || self
                    .transport
                    .as_ref()
                    .is_some_and(|transport| transport.cancelled.is_cancelled())
            {
                let _ = self.child.kill();
                break self.child.wait()?;
            }
            thread::sleep(Duration::from_millis(5));
        };
        self.settled = true;
        self.stop_diagnostics.cancel();
        let detail = self
            .diagnostics
            .take()
            .expect("forwarding diagnostics started")
            .join()
            .unwrap_or_default();
        if !status.success()
            && let Some(transport) = &self.transport
            && !transport.cancelled.is_cancelled()
        {
            self.status.observe_login();
            let before_reach = !detail.daemon_absent
                && self.status.reached().is_none()
                && !self
                    .status
                    .answered
                    .load(std::sync::atomic::Ordering::Acquire);
            let (unreachable, diagnostic) =
                ssh_exit_diagnostics(&device.host, status, &detail, before_reach);
            *self
                .status
                .failure
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = StreamFailure {
                unreachable,
                down_until: None,
                daemon_missing: status.code() == Some(i32::from(BRIDGE_ABSENT_EXIT))
                    && detail.daemon_absent,
                held_lease_daemon_present: (status.code()
                    == Some(i32::from(BRIDGE_TRANSITION_EXIT))
                    && detail.daemon_transitioning)
                    .then_some(!detail.reservation_only),
                old_cli: transport.no_start
                    && status.code() == Some(2)
                    && self.status.reached() != Some(Reached::BridgeStarted)
                    && detail.text.lines().chain(detail.tail.lines()).any(|line| {
                        line.trim_start()
                            .starts_with("error: unexpected argument '--no-start'")
                    }),
                diagnostic: Some(diagnostic),
            };
        }
        self.status
            .awaiting
            .store(false, std::sync::atomic::Ordering::Release);
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
        result.map(|_| ())
    }
}
impl Drop for Forwarding {
    fn drop(&mut self) {
        if !self.caller_abandoned {
            self.status
                .awaiting
                .store(false, std::sync::atomic::Ordering::Release);
        }
        self.stop_diagnostics.cancel();
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
        if !self.settled {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        self.stop_diagnostics.cancel();
        if let Some(worker) = self.upstream.take() {
            let _ = worker.join();
        }
        if let Some(worker) = self.downstream.take() {
            let _ = worker.join();
        }
        if let Some(worker) = self.diagnostics.take() {
            let _ = worker.join();
        }
    }
}

fn nonblocking(fd: &impl std::os::fd::AsRawFd) -> io::Result<()> {
    // SAFETY: the caller owns a live descriptor; preserve its existing flags.
    let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
    if flags < 0
        || unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0
    {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
fn wait_transport_io(
    fd: BorrowedFd<'_>,
    events: libc::c_short,
    stop: Option<&Cancellation>,
    transport: Option<&Transport>,
    output: Option<&OutputHangup>,
) -> io::Result<()> {
    let descriptor = |fd, events| libc::pollfd {
        fd,
        events,
        revents: 0,
    };
    let cancellation_fd = |stop: Option<&Cancellation>| {
        descriptor(
            stop.map_or(-1, |stop| stop.reader.as_raw_fd()),
            libc::POLLIN,
        )
    };
    let mut descriptors = [
        descriptor(fd.as_raw_fd(), events),
        cancellation_fd(stop),
        cancellation_fd(transport.map(|transport| &transport.cancelled)),
        output.map_or_else(|| descriptor(-1, 0), OutputHangup::descriptor),
    ];
    loop {
        if stop.is_some_and(Cancellation::is_cancelled)
            || transport.is_some_and(|transport| transport.cancelled.is_cancelled())
        {
            return Ok(());
        }
        // SAFETY: every descriptor stays owned for this poll. A negative
        // descriptor disables its slot.
        if unsafe {
            libc::poll(
                descriptors.as_mut_ptr(),
                descriptors.len() as libc::nfds_t,
                -1,
            )
        } < 0
        {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
            continue;
        }
        if let Some(output) = output
            && output.closed(descriptors[3].revents)?
        {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        if descriptors[..3].iter().any(|fd| fd.revents != 0) {
            return Ok(());
        }
        // A Darwin output watch can also report ordinary write readiness.
    }
}

fn output_peer_closed(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
    )
}

fn copy_transport(
    reader: &mut (impl io::Read + AsFd),
    writer: &mut (impl io::Write + AsFd),
    stop: &Cancellation,
    transport: Option<&Transport>,
    answered: Option<&StreamStatus>,
) -> io::Result<u64> {
    use std::sync::atomic::Ordering;
    let cancelled = || {
        stop.is_cancelled() || transport.is_some_and(|transport| transport.cancelled.is_cancelled())
    };
    // Only the reply copier watches its output peer. The input copier
    // forwards the caller's write-half close by closing SSH stdin.
    let output = answered
        .map(|_| OutputHangup::new(writer.as_fd()))
        .transpose()?;
    let mut buffer = [0u8; 64 * 1024];
    let mut total = 0;
    while !cancelled() {
        let count = match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                wait_transport_io(
                    reader.as_fd(),
                    libc::POLLIN,
                    Some(stop),
                    transport,
                    output.as_ref(),
                )?;
                continue;
            }
            Err(error) => return Err(error),
        };
        // Before passing it on, so whoever reads it already sees the device
        // as having answered.
        if let Some(status) = answered {
            status.answered.store(true, Ordering::Release);
            status.awaiting.store(false, Ordering::Release);
        }
        let mut offset = 0;
        while offset < count && !cancelled() {
            match writer.write(&buffer[offset..count]) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(written) => offset += written,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    wait_transport_io(writer.as_fd(), libc::POLLOUT, Some(stop), transport, None)?;
                }
                Err(error) => return Err(error),
            }
        }
        total += offset as u64;
        if offset < count {
            break;
        }
        writer.flush()?;
    }
    Ok(total)
}

#[derive(Default)]
struct ForwardingDiagnostics {
    text: String,
    /// The end of what SSH wrote, where its own error is, however much a
    /// login banner printed before it.
    tail: String,
    daemon_absent: bool,
    daemon_transitioning: bool,
    reservation_only: bool,
}

/// Matches a complete receipt line independently of captured stderr length.
struct Receipt {
    marker: &'static [u8],
    progress: Option<usize>,
    seen: bool,
}

impl Receipt {
    fn new(marker: &'static str) -> Self {
        Self {
            marker: marker.as_bytes(),
            progress: Some(0),
            seen: false,
        }
    }

    fn push(&mut self, byte: u8) {
        if byte == b'\n' {
            self.seen = self.complete();
            self.progress = Some(0);
        } else {
            self.progress = self.progress.and_then(|position| {
                (self.marker.get(position) == Some(&byte)).then_some(position + 1)
            });
        }
    }

    fn complete(&self) -> bool {
        self.seen || self.progress == Some(self.marker.len())
    }
}

/// How much of the end of SSH's stderr is kept for its own error.
const DIAGNOSTIC_TAIL: usize = 512;
fn capture_diagnostics(
    stderr: impl io::Read + AsFd,
    stop: &Cancellation,
    status: &StreamStatus,
) -> ForwardingDiagnostics {
    capture_observed_diagnostics(stderr, stop, status, &mut |_| {})
}
/// What SSH's stderr has shown so far, as it arrives.
struct Observed<'a> {
    /// The device's login receipt arrived.
    logged_in: bool,
    /// The end of what SSH wrote, as kept for its own error.
    tail: &'a [u8],
}
/// [`capture_diagnostics`], telling `observe` after each read.
fn capture_observed_diagnostics(
    mut stderr: impl io::Read + AsFd,
    stop: &Cancellation,
    status: &StreamStatus,
    observe: &mut dyn FnMut(Observed<'_>),
) -> ForwardingDiagnostics {
    let mut captured = Vec::new();
    let mut tail = std::collections::VecDeque::with_capacity(DIAGNOSTIC_TAIL);
    let mut chunk = [0u8; 1024];
    let mut absent = Receipt::new(BRIDGE_ABSENT_MARKER);
    let mut transitioning = Receipt::new(BRIDGE_TRANSITION_MARKER);
    let mut reservation = Receipt::new(BRIDGE_RESERVATION_MARKER);
    let mut login = Receipt::new(BRIDGE_LOGIN_MARKER);
    let mut started = Receipt::new(BRIDGE_STARTED_MARKER);
    let ssh = matches!(status.carrier(), CarrierDiagnostics::Ssh);
    let mut cancelled_bytes = 0usize;
    loop {
        // A WouldBlock can precede the child's final write and exit. Sample
        // cancellation before reading so that a concurrent shutdown cannot
        // make us treat that earlier WouldBlock as a completed drain.
        let cancelled_before_read = stop.is_cancelled();
        match stderr.read(&mut chunk) {
            Ok(0) => break,
            Ok(count) => {
                let remaining = 4096usize.saturating_sub(captured.len());
                captured.extend_from_slice(&chunk[..count.min(remaining)]);
                let start = count.saturating_sub(DIAGNOSTIC_TAIL);
                let overflow = (tail.len() + count - start).saturating_sub(DIAGNOSTIC_TAIL);
                tail.drain(..overflow);
                tail.extend(&chunk[start..count]);
                // Parse the receipt independently of the bounded diagnostic
                // prefix, including markers split across pipe reads.
                let (had_login, had_start) = (login.seen, started.seen);
                for &byte in &chunk[..count] {
                    absent.push(byte);
                    transitioning.push(byte);
                    reservation.push(byte);
                    login.push(byte);
                    started.push(byte);
                }
                if ssh && !had_login && login.seen {
                    status.reach(Reached::PeerReached);
                }
                if ssh && !had_start && started.seen {
                    status.reach(Reached::BridgeStarted);
                }
                observe(Observed {
                    logged_in: login.seen,
                    tail: tail.make_contiguous(),
                });
                // Drain available bytes after settlement, but a persistent SSH
                // master retaining a busy descriptor cannot prevent teardown.
                if stop.is_cancelled() {
                    cancelled_bytes = cancelled_bytes.saturating_add(count);
                    if cancelled_bytes >= 64 * 1024 {
                        break;
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                if cancelled_before_read {
                    break;
                }
                if wait_transport_io(stderr.as_fd(), libc::POLLIN, Some(stop), None, None).is_err()
                    && !stop.is_cancelled()
                {
                    break;
                }
                // On cancellation try one final nonblocking drain: data and
                // cancellation may become ready in the same scheduling slice.
            }
            Err(_) => break,
        }
    }
    if ssh {
        if started.complete() {
            status.reach(Reached::BridgeStarted);
        } else if login.complete() {
            status.reach(Reached::PeerReached);
        }
    }
    // These receipts are for this computer, not part of what went wrong.
    let without_receipt = |text: std::borrow::Cow<'_, str>| {
        text.lines()
            .filter(|line| {
                !matches!(
                    line.trim(),
                    BRIDGE_LOGIN_MARKER
                        | BRIDGE_STARTED_MARKER
                        | BRIDGE_TRANSITION_MARKER
                        | BRIDGE_RESERVATION_MARKER
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
            .trim()
            .to_owned()
    };
    ForwardingDiagnostics {
        text: without_receipt(String::from_utf8_lossy(&captured)),
        tail: without_receipt(String::from_utf8_lossy(tail.make_contiguous())),
        daemon_absent: absent.complete(),
        daemon_transitioning: transitioning.complete(),
        reservation_only: reservation.complete(),
    }
}

fn lock_starting<'a>(
    starting: &'a Mutex<()>,
    cancelled: &Cancellation,
) -> io::Result<std::sync::MutexGuard<'a, ()>> {
    loop {
        if cancelled.is_cancelled() {
            return Err(io::Error::other("device connection is closed"));
        }
        match starting.try_lock() {
            Ok(guard) => return Ok(guard),
            Err(TryLockError::Poisoned(p)) => return Ok(p.into_inner()),
            Err(TryLockError::WouldBlock) => thread::sleep(Duration::from_millis(5)),
        }
    }
}
fn forward(transport: &Arc<Transport>, stream: UnixStream) -> io::Result<()> {
    let (slot, starting) = Slot::acquire(&transport.pool);
    let paused = transport
        .paused
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .is_some_and(|until| Instant::now() < until);
    let control = control_path(&transport.directory, slot.index)
        .filter(|path| !paused || master_listening(path));
    spawn_stream(transport, control.as_deref(), &starting, stream)?.finish(&transport.device)
}
/// What every daemon bridge does before it serves: refuse an agent's shell
/// and a bridge to another device, give an SSH login the runtime directory
/// it lacks, and find the daemon, starting it unless `--no-start` says not
/// to. Returns the daemon's socket.
#[doc(hidden)]
pub fn bridge_socket() -> io::Result<PathBuf> {
    bridge_preflight()?;
    bridge_daemon_socket()
}

/// What a bridge checks once, before it serves any connection.
fn bridge_preflight() -> io::Result<()> {
    if std::env::var_os(crate::agent_execution::AUTHORITY_ENV).is_some() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "A daemon bridge requires your own terminal",
        ));
    }
    if is_remote() {
        return Err(io::Error::other(
            "a daemon bridge cannot target another device",
        ));
    }
    find_runtime_directory()
}

/// Makes sure that this computer's runtime directory is known, which SSH may
/// not say, by running the same command again with it.
fn find_runtime_directory() -> io::Result<()> {
    // Darwin always resolves its own runtime directory; see
    // `instance::runtime_base`.
    #[cfg(target_os = "linux")]
    if std::env::var_os("XDG_RUNTIME_DIR").is_none() {
        use std::os::unix::process::CommandExt;
        // SSH sessions often lack the login session's runtime variable.
        // Re-exec with a child environment instead of mutating the process
        // environment while other library threads may be running.
        let directory = bridge_runtime_directory(std::path::Path::new("/run/user"), unsafe {
            libc::geteuid()
        })?;
        let mut command = Command::new(std::env::current_exe()?);
        // Started by the same name, so a multiplexed bridge still sees an
        // upgrade that repoints the link it was invoked through.
        if let Some(name) = std::env::args_os().next() {
            command.arg0(name);
        }
        return Err(command
            .args(std::env::args_os().skip(1))
            .env("XDG_RUNTIME_DIR", directory)
            .exec());
    }
    Ok(())
}

/// The device's daemon socket for one bridged connection, starting the
/// daemon unless `--no-start` says not to.
fn bridge_daemon_socket() -> io::Result<PathBuf> {
    if crate::control::daemon_autostart_disabled() {
        return crate::terminal::ipc::daemon_socket_path();
    }
    let refused = match crate::terminal::ensure_daemon_ready() {
        Ok(socket) => return Ok(socket),
        Err(refused) => refused,
    };
    // While an update waits for the windows of the version before it, no other
    // daemon may start, and looking for theirs brings it back. It can't start
    // while a second look is under way, and streams that a daemon's end closed
    // all open again at once.
    static LOOKING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    // Whoever asked for this connection has given up by then. Looking for them
    // all the same would only make those behind them wait longer.
    let until = Instant::now() + crate::control::REMOTE_HANDSHAKE_TIMEOUT;
    let Some(_one) = lock_until(&LOOKING, until) else {
        return Err(io::Error::other(refused));
    };
    let owner = crate::install_guard::staged_owner_bin(
        &crate::process::current_executable()?,
        true,
        #[cfg(target_os = "macos")]
        None,
    )?;
    if owner.is_none() {
        return Err(io::Error::other(refused));
    }
    crate::terminal::ipc::daemon_socket_path()
}

/// Locks `mutex`, unless others hold it until then.
fn lock_until(
    mutex: &std::sync::Mutex<()>,
    until: Instant,
) -> Option<std::sync::MutexGuard<'_, ()>> {
    use std::sync::TryLockError;
    loop {
        match mutex.try_lock() {
            Ok(guard) => return Some(guard),
            Err(TryLockError::Poisoned(poisoned)) => return Some(poisoned.into_inner()),
            Err(TryLockError::WouldBlock) if Instant::now() >= until => return None,
            Err(TryLockError::WouldBlock) => thread::sleep(Duration::from_millis(20)),
        }
    }
}

/// Runs on the selected host through SSH. stdout contains only framed protocol
/// bytes; diagnostics stay on stderr. EOF detaches the UI, leaving jobs alive.
pub fn serve_stdio() -> io::Result<()> {
    bridge_preflight()?;
    // It lasts as long as its one connection, so it was started just now.
    let stream = connect_bridged_daemon(|| false)?;
    // A single reader owns stdin. Use an unbuffered handle so a readiness
    // check cannot block while stdio still has bytes buffered in userspace.
    let stdin = fs::File::from(io::stdin().as_fd().try_clone_to_owned()?);
    relay_stdio(stream, stdin, &mut io::stdout().lock())
}

/// Every daemon connection the computer that started this makes, over this
/// one SSH session: `cagents daemon bridge --multiplex`. `carried` is the
/// descriptor of a session that another version hands on to this one.
pub fn serve_multiplexed(carried: Option<std::os::fd::RawFd>) -> io::Result<()> {
    multiplex::serve_stdio(carried)
}

/// Connects one bridged connection to the device's daemon. A daemon that is
/// absent or between owners is a typed error the bridge reports as such.
///
/// Whoever listens is the daemon, of whatever version, and what it can do for
/// the computer at the other end is between those two. One that only holds the
/// lease is about to serve, or to end. Where there is neither, one is started,
/// and not by a bridge that was `replaced`: where the selected version can't be
/// used by it, it would bring back the one before an update.
fn connect_bridged_daemon(replaced: impl Fn() -> bool) -> io::Result<UnixStream> {
    let connect =
        |path: &Path| crate::control::connect_control_socket(path, Duration::from_secs(5));
    let path = crate::terminal::ipc::daemon_socket_path()?;
    let until = Instant::now() + crate::control::takeover_time();
    let mut pauses = crate::control::Pauses::begin();
    loop {
        match connect(&path) {
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) => {}
            connected => return connected,
        }
        let starts_none = crate::control::daemon_autostart_disabled();
        if !starts_none && !replaced() {
            return connect(&bridge_daemon_socket()?);
        }
        let held = crate::daemon::HostLease::is_held_at(&path).map_err(io::Error::other)?;
        // Only a definitive answer can refine the legacy receipt.
        // A daemon starting up may not have published its PID yet.
        let reservation_only = held
            && crate::daemon::RuntimePaths::discover()
                .and_then(|paths| crate::daemon::daemon_process_alive_at(&paths))
                .is_ok_and(|present| !present);
        if held && !reservation_only && Instant::now() < until {
            pauses.pause(until);
            continue;
        }
        return Err(if !starts_none {
            io::Error::other(BridgeReplaced)
        } else if held {
            io::Error::new(
                io::ErrorKind::WouldBlock,
                DaemonTransitioning { reservation_only },
            )
        } else {
            io::Error::new(io::ErrorKind::NotConnected, DaemonNotRunning)
        });
    }
}

fn relay_stdio(
    mut stream: UnixStream,
    mut stdin: impl io::Read + AsFd + Send + 'static,
    stdout: &mut (impl io::Write + AsFd),
) -> io::Result<()> {
    use std::net::Shutdown;

    // OpenSSH closes the stdout reader when the session is torn down. An
    // intentional stdin EOF only half-closes the daemon connection.
    let output = OutputHangup::new(stdout.as_fd())?;
    let stop = Arc::new(Cancellation::new()?);
    let input_stop = stop.clone();
    let mut upstream = stream.try_clone()?;
    let input = thread::Builder::new()
        .name("cagents-bridge-stdin".into())
        .spawn(move || {
            let result = copy_flushed(&mut stdin, &mut upstream, |stdin| {
                wait_transport_io(stdin.as_fd(), libc::POLLIN, Some(&input_stop), None, None)?;
                if input_stop.is_cancelled() {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                Ok(())
            });
            let _ = upstream.shutdown(if result.is_ok() {
                Shutdown::Write
            } else {
                Shutdown::Both
            });
        })?;
    let result = copy_flushed(&mut stream, stdout, |stream| {
        wait_transport_io(stream.as_fd(), libc::POLLIN, None, None, Some(&output))
    });
    // End the daemon connection before waiting on the input copier. Wake it
    // whether it is waiting on SSH input or on daemon socket backpressure.
    let _ = stream.shutdown(Shutdown::Both);
    stop.cancel();
    let _ = input.join();
    match result {
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        result => result.map(|_| ()),
    }
}

#[cfg(any(target_os = "linux", test))]
fn bridge_runtime_directory(base: &std::path::Path, uid: u32) -> io::Result<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let directory = base.join(uid.to_string());
    let metadata = fs::symlink_metadata(&directory).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!(
                "XDG_RUNTIME_DIR is missing and {} is unavailable: {error}",
                directory.display()
            ),
        )
    })?;
    if !metadata.is_dir() || metadata.uid() != uid || metadata.mode() & 0o777 != 0o700 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "XDG_RUNTIME_DIR is missing and {} must be an owned private directory with mode 0700",
                directory.display()
            ),
        ));
    }
    Ok(directory)
}

fn copy_flushed<R: io::Read>(
    reader: &mut R,
    writer: &mut impl io::Write,
    before_read: impl Fn(&R) -> io::Result<()>,
) -> io::Result<u64> {
    let mut buffer = [0u8; 64 * 1024];
    let mut total = 0;
    loop {
        before_read(reader)?;
        let count = match reader.read(&mut buffer) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if count == 0 {
            return Ok(total);
        }
        writer.write_all(&buffer[..count])?;
        // stdout's LineWriter must deliver binary frames without waiting for
        // a newline or the next request from the peer.
        writer.flush()?;
        total += count as u64;
    }
}

pub fn home() -> Option<&'static PathBuf> {
    primary_context().and_then(|context| context.home.get())
}

/// The home folder `~` names in this window: the device's, as it reported
/// it, in a window working on another device, and otherwise this computer's.
///
/// `None` while it is unknown. A device window never falls back to this
/// computer's home, which names a folder on another machine.
pub fn home_folder() -> Option<&'static Path> {
    if is_remote() {
        home().map(PathBuf::as_path)
    } else {
        crate::chat::step_title::local_home()
    }
}

pub fn shell() -> Option<&'static str> {
    primary_context()
        .and_then(|context| context.shell.get())
        .map(String::as_str)
}
/// Returns the authenticated daemon connection opened by [`prepare_with`]
/// for `socket` and `authority`, if one is still waiting in memory for this
/// process. Handed out at most once and never written to disk.
pub fn take_prepared_client(
    socket: &Path,
    authority: &crate::agent_execution::Authority,
) -> Option<crate::control::ControlClient> {
    primary_context()?.take_prepared_client(socket, authority)
}

pub fn prepare() -> io::Result<()> {
    prepare_inner(crate::agent_execution::Authority::from_environment(), false)
}
/// [`prepare`] for a caller that has settled whose authority it acts with.
/// Retains the authenticated connection in memory for one subsequent request
/// via [`take_prepared_client`].
pub fn prepare_with(authority: crate::agent_execution::Authority) -> io::Result<()> {
    prepare_inner(authority, true)
}

fn prepare_inner(
    authority: crate::agent_execution::Authority,
    stash_client: bool,
) -> io::Result<()> {
    if !is_remote() {
        return Ok(());
    }
    match crate::device_service::request_refusable_client(
        crate::device_service::Operation::Home,
        authority.clone(),
    ) {
        Ok((
            crate::device_service::Reply::Home {
                path,
                shell,
                environment,
            },
            socket,
            client,
        )) => {
            let context = primary_context().unwrap();
            let _ = context.home.set(path);
            let _ = context.environment.set(environment);
            let _ = context.shell.set(shell);
            if stash_client {
                context.stash_prepared_client(socket, authority, client);
            }
            Ok(())
        }
        Ok(_) => Err(io::Error::other(
            "remote daemon returned an unexpected device identity",
        )),
        // The device answered: SSH and the daemon are fine, and the reason
        // is the answer.
        Err(crate::device_service::Failure::Refused(message)) => {
            Err(io::Error::new(io::ErrorKind::PermissionDenied, message))
        }
        Err(crate::device_service::Failure::Incompatible(actual)) => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            Incompatible {
                device: selected().unwrap().name.clone(),
                actual,
            },
        )),
        Err(crate::device_service::Failure::Failed(error)) => {
            let transport = selected_transport(bridge_no_start());
            let stream = transport
                .as_ref()
                .and_then(|transport| transport.newest_stream());
            let failure = stream
                .as_ref()
                .map(|stream| stream.failure())
                .unwrap_or_default();
            if failure.daemon_missing {
                return Err(io::Error::new(
                    io::ErrorKind::NotConnected,
                    DaemonNotRunning,
                ));
            }
            let context = primary_context().expect("selected remote device");
            let (silence, carrier) = stream.as_ref().map_or_else(
                || (None, context.carrier.diagnostics()),
                |stream| stream.assess(&failure),
            );
            let diagnostic = match &stream {
                Some(_) => failure.diagnostic(carrier),
                // A listener that never handed off the first connection
                // can still report its own accept failure.
                None => transport.and_then(|transport| {
                    transport
                        .accept_error
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .clone()
                }),
            };
            Err(failed_request_error(
                &context.device,
                carrier,
                silence,
                &error,
                diagnostic,
            ))
        }
    }
}
/// What the first request established about how far the connection got.
fn failed_request_error(
    device: &Device,
    carrier: CarrierDiagnostics,
    silence: Option<Silence>,
    error: &str,
    diagnostic: Option<String>,
) -> io::Error {
    let recovery = carrier.recovery(device);
    match silence {
        Some(Silence::Unreachable(reason)) => io::Error::new(
            io::ErrorKind::HostUnreachable,
            Unreachable {
                device: device.name.clone(),
                reason,
                recovery,
                connection: carrier.connection(),
            },
        ),
        Some(Silence::Slow(reached)) => io::Error::new(
            io::ErrorKind::TimedOut,
            Unresponsive {
                device: device.name.clone(),
                reached,
                recovery,
                connection: carrier.connection(),
            },
        ),
        None => {
            io::Error::other(recovery.failed_request(&device.name, error, diagnostic.as_deref()))
        }
    }
}

#[cfg(any(feature = "ui", feature = "host"))]
pub fn environment(
    provider: crate::agent::Provider,
    persistable: bool,
) -> std::collections::BTreeMap<String, String> {
    if persistable {
        // An older device service may still report the session its daemon
        // was started inside, or its login's display and desktop; neither is
        // this conversation's to keep.
        primary_context()
            .and_then(|context| context.environment.get())
            .and_then(|environment| environment.get(&provider))
            .map(|environment| {
                environment
                    .iter()
                    .filter(|(name, _)| {
                        !crate::agent::is_session_variable(name)
                            && !crate::instance::GRAPHICAL_SESSION_VARIABLES
                                .contains(&name.as_str())
                    })
                    .map(|(name, value)| (name.clone(), value.clone()))
                    .collect()
            })
            .unwrap_or_default()
    } else {
        Default::default()
    }
}

/// Add one local connection profile. Provider credentials remain exclusively
/// with their daemon host.
/// Saving an identical profile again changes nothing; a name already used by
/// another connection is refused rather than repointed.
pub fn save(device: Device) -> io::Result<()> {
    save_to_path(&configuration_path()?, device)
}

// Profiles can be read through a symlink. Writers must lock the file they
// replace so that a symlink and a direct path share one read/modify/write lock.
fn configuration_target(path: &Path) -> io::Result<PathBuf> {
    match path.canonicalize() {
        Ok(target) => Ok(target),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(path.to_path_buf()),
        Err(error) => Err(error),
    }
}

fn configuration_directory(path: &Path) -> io::Result<&Path> {
    path.parent()
        .ok_or_else(|| io::Error::other("configuration has no parent directory"))
}

fn lock_configuration(path: &Path) -> io::Result<crate::instance::OwnedLock> {
    let directory = configuration_directory(path)?;
    crate::secure_file::prepare_private_directory(directory)?;
    crate::instance::owned_lock(&directory.join("devices.json.lock"), libc::LOCK_EX)
}

fn synced_bindings(config: &LoadedConfiguration) -> DeviceBindings {
    let mut bindings = BTreeMap::new();
    let mut unusable = BTreeMap::new();
    for saved in &config.document.devices {
        let name = &saved.device.name;
        // Saving another device must not settle what is wrong with this one,
        // so whatever is there for it stays.
        let id = if saved.problem.is_some() {
            if let Some(typed) = config.bindings.unusable.get(name) {
                unusable.insert(name.clone(), typed.clone());
            }
            config.bindings.bindings.get(name).copied()
        } else {
            saved.device_id
        };
        if let Some(id) = id {
            bindings.insert(name.clone(), id);
        }
    }
    DeviceBindings {
        bindings,
        unusable,
        extra: config.bindings.extra.clone(),
    }
}

fn encode_devices_within_limit(document: &Devices) -> io::Result<Option<Vec<u8>>> {
    let mut pretty = serde_json::to_vec_pretty(document).map_err(io::Error::other)?;
    pretty.push(b'\n');
    if pretty.len() <= MAX_CONFIGURATION_BYTES {
        return Ok(Some(pretty));
    }
    let mut compact = serde_json::to_vec(document).map_err(io::Error::other)?;
    if compact.len() < MAX_CONFIGURATION_BYTES {
        compact.push(b'\n');
    }
    if compact.len() <= MAX_CONFIGURATION_BYTES {
        return Ok(Some(compact));
    }
    Ok(None)
}

fn encode_bindings_within_limit(bindings: &DeviceBindings) -> io::Result<Vec<u8>> {
    let mut pretty = serde_json::to_vec_pretty(bindings).map_err(io::Error::other)?;
    pretty.push(b'\n');
    if pretty.len() <= MAX_CONFIGURATION_BYTES {
        return Ok(pretty);
    }
    let mut compact = serde_json::to_vec(bindings).map_err(io::Error::other)?;
    if compact.len() < MAX_CONFIGURATION_BYTES {
        compact.push(b'\n');
    }
    if compact.len() <= MAX_CONFIGURATION_BYTES {
        return Ok(compact);
    }
    Err(io::Error::other("device-bindings.json exceeds 64 KiB"))
}

fn pending_bindings_bytes(config: &LoadedConfiguration) -> io::Result<Option<Vec<u8>>> {
    let next_bindings = synced_bindings(config);
    // What can't be used is only ever kept or, with its device, dropped.
    if next_bindings.bindings == config.bindings.bindings
        && next_bindings.unusable.len() == config.bindings.unusable.len()
    {
        return Ok(None);
    }
    encode_bindings_within_limit(&next_bindings).map(Some)
}

fn write_atomic(directory: &Path, path: &Path, prefix: &str, bytes: &[u8]) -> io::Result<()> {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    let temporary = directory.join(format!("{prefix}-{}.json", uuid::Uuid::new_v4().simple()));
    let result = (|| {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&temporary, path)?;
        fs::File::open(directory)?.sync_all()
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}

/// Syncs `device-bindings.json` to match `config.document.devices` while the
/// caller holds the configuration lock. Leaves `devices.json` untouched.
fn sync_bindings_file(target: &Path, config: &LoadedConfiguration) -> io::Result<()> {
    let Some(bytes) = pending_bindings_bytes(config)? else {
        return Ok(());
    };
    let directory = configuration_directory(target)?;
    write_atomic(
        directory,
        &bindings_path(target)?,
        ".device-bindings",
        &bytes,
    )
}

/// Persists a newly bound device ID while the caller holds the configuration
/// lock. Always records the binding in `device-bindings.json` (which older
/// builds never overwrite) and also updates `devices.json` when it still fits
/// within the 64 KiB registry limit.
fn persist_binding(target: &Path, config: &LoadedConfiguration) -> io::Result<()> {
    let directory = configuration_directory(target)?;
    let next_bindings = synced_bindings(config);
    let binding_bytes = encode_bindings_within_limit(&next_bindings)?;
    write_atomic(
        directory,
        &bindings_path(target)?,
        ".device-bindings",
        &binding_bytes,
    )?;
    remember_names(&config.document.devices);
    if let Some(registry_bytes) = encode_devices_within_limit(&config.document)? {
        write_atomic(directory, target, ".devices", &registry_bytes)?;
    } else {
        tracing::info!(
            path = %target.display(),
            "kept devices.json unchanged at the 64 KiB limit; saved binding in {DEVICE_BINDINGS_FILE_NAME}"
        );
    }
    Ok(())
}

fn save_to_path(path: &Path, device: Device) -> io::Result<()> {
    validate(&device)?;
    let target = configuration_target(path)?;
    let path = target.as_path();
    // Other processes can save or bind profiles at the same time.
    let _lock = lock_configuration(path)?;
    let mut config = read_configuration(path)?;
    if let Some(existing) = config
        .document
        .devices
        .iter()
        .find(|saved| saved.device.name == device.name)
    {
        // Whatever is being added, this is what keeps the name from working.
        existing.refuse_problem()?;
        return if existing.connects_with(&device) {
            sync_bindings_file(path, &config)
        } else {
            Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "That device name belongs to another connection. Use a new name.",
            ))
        };
    }
    config.document.devices.push(SavedDevice {
        device,
        carrier: None,
        device_id: None,
        problem: None,
        as_typed: None,
        extra: BTreeMap::new(),
    });
    config
        .document
        .devices
        .sort_by(|a, b| a.device.name.cmp(&b.device.name));
    if config.document.devices.len() > MAX_DEVICES {
        return Err(io::Error::other(
            "cagents keeps at most 64 devices; remove one from devices.json before adding another.",
        ));
    }
    let binding_bytes = pending_bindings_bytes(&config)?;
    let registry_bytes = match encode_devices_within_limit(&config.document)? {
        Some(bytes) => bytes,
        None => {
            // If every binding is already persisted in `device-bindings.json`,
            // avoid letting newly restored `device_id` fields push an already
            // tight `devices.json` over 64 KiB.
            let mut restored_ids = Vec::new();
            for (index, saved) in config.document.devices.iter_mut().enumerate() {
                if let Some(id) = saved.device_id
                    && !config.registry_device_ids.contains_key(&saved.device.name)
                {
                    saved.device_id = None;
                    restored_ids.push((index, id));
                }
            }
            let compact = if !restored_ids.is_empty() {
                encode_devices_within_limit(&config.document)?
            } else {
                None
            };
            for (index, id) in restored_ids {
                config.document.devices[index].device_id = Some(id);
            }
            if let Some(bytes) = compact {
                bytes
            } else {
                return Err(io::Error::other(
                    "Saving this device would make devices.json larger than 64 KiB. Use a shorter SSH host or executable path.",
                ));
            }
        }
    };
    let directory = configuration_directory(path)?;
    if let Some(bytes) = binding_bytes {
        write_atomic(directory, &bindings_path(path)?, ".device-bindings", &bytes)?;
    }
    write_atomic(directory, path, ".devices", &registry_bytes)?;
    // Published: what this process names its devices by follows.
    remember_names(&config.document.devices);
    Ok(())
}

/// Publishes a complete profile update while the caller holds the configuration lock.
#[cfg(test)]
fn write_devices(path: &Path, devices: Vec<SavedDevice>) -> io::Result<()> {
    let target = configuration_target(path)?;
    let path = target.as_path();
    let directory = configuration_directory(path)?;
    let document = Devices {
        devices,
        extra: BTreeMap::new(),
    };
    let Some(bytes) = encode_devices_within_limit(&document)? else {
        return Err(io::Error::other(
            "Saving this device would make devices.json larger than 64 KiB. Use a shorter SSH host or executable path.",
        ));
    };
    let mut bindings = BTreeMap::new();
    for saved in &document.devices {
        if let Some(id) = saved.device_id {
            bindings.insert(saved.device.name.clone(), id);
        }
    }
    if !bindings.is_empty() {
        let binding_bytes = encode_bindings_within_limit(&DeviceBindings {
            bindings,
            ..DeviceBindings::default()
        })?;
        write_atomic(
            directory,
            &bindings_path(path)?,
            ".device-bindings",
            &binding_bytes,
        )?;
    }
    write_atomic(directory, path, ".devices", &bytes)?;
    // Published: what this process names its devices by follows.
    remember_names(&document.devices);
    Ok(())
}

#[cfg(test)]
mod tests;
