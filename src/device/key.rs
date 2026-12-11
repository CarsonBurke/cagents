//! Which device a project, and so its channels and panes, lives on.
//!
//! A window that shows several devices keeps each project on the device whose
//! daemon holds it. Every action on the project, its channels or its panes
//! resolves the project's [`DeviceKey`] to that daemon's endpoint, and a
//! device that is not connected resolves to nothing rather than to another
//! device, so no action reaches another device's files, terminals or chats.

use super::{DeviceEndpoint, DeviceId, DeviceRegistry};

/// A device as a window's state names it. Unlike a [`DeviceEndpoint`], which
/// names a connection of this process, a key outlives connections, so state
/// can name a device that is not connected yet or any more.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum DeviceKey {
    /// The device this window was opened for: this computer, or the saved
    /// device chosen at startup. Everything a window holds today is on it.
    #[default]
    Primary,
    /// Another device, by the ID its daemon reports.
    Device(DeviceId),
}

/// Why a [`DeviceKey`] has no endpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("That computer isn't connected to this window.")]
pub struct DeviceUnavailable(pub DeviceKey);

impl DeviceRegistry {
    /// The endpoint `key` names, or [`DeviceUnavailable`] while that device
    /// is not connected. Never another device's endpoint. This computer is
    /// reached directly under its own ID once its daemon has reported it,
    /// whether or not it is the primary.
    pub fn resolve(&self, key: DeviceKey) -> Result<DeviceEndpoint, DeviceUnavailable> {
        match key {
            DeviceKey::Primary => Ok(self.primary()),
            DeviceKey::Device(id) if DeviceEndpoint::LOCAL.device_id() == Some(id) => {
                Ok(DeviceEndpoint::LOCAL)
            }
            DeviceKey::Device(id) => self.remote_by_id(id).ok_or(DeviceUnavailable(key)),
        }
    }

    /// The key that names `endpoint` from now on, or `None` for a device
    /// whose ID is not known yet, which therefore cannot hold state.
    /// [`Self::resolve`] answers `endpoint` for it.
    pub fn key_of(&self, endpoint: DeviceEndpoint) -> Option<DeviceKey> {
        if endpoint == self.primary() {
            return Some(DeviceKey::Primary);
        }
        endpoint.device_id().map(DeviceKey::Device)
    }

    /// `key` as [`Self::key_of`] names its device while it is connected:
    /// [`DeviceKey::Primary`] for the primary under its own ID. A device that
    /// isn't connected keeps the key it has.
    pub fn canonical(&self, key: DeviceKey) -> DeviceKey {
        self.resolve(key)
            .ok()
            .and_then(|endpoint| self.key_of(endpoint))
            .unwrap_or(key)
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::super::{ConnectionContext, Device, identity};
    use super::*;

    fn context(name: &str, id: Option<DeviceId>) -> ConnectionContext {
        ConnectionContext::with_binding(
            Device {
                name: name.into(),
                host: name.into(),
                executable: "cagents".into(),
            },
            Some(identity::Binding::new(PathBuf::new(), id)),
        )
    }

    #[test]
    fn a_key_resolves_only_to_its_own_device() {
        let laptop = "b6fee368-3b3e-415a-b33b-5c271ed98ba6".parse().unwrap();
        let fw16 = "6affbec6-604a-4dab-a8fe-ec78ba8ab341".parse().unwrap();
        let elsewhere = "0d3c6d55-2c35-4f1b-9d43-7f7b0f0d9a11".parse().unwrap();

        let registry = DeviceRegistry::new();
        assert_eq!(
            registry.resolve(DeviceKey::Primary),
            Ok(DeviceEndpoint::LOCAL)
        );
        let second = registry.insert(context("fw16", Some(fw16)));
        let unbound = registry.insert(context("unbound", None));
        assert_eq!(registry.resolve(DeviceKey::Device(fw16)), Ok(second));
        // A device that isn't connected resolves to nothing, never the primary.
        assert_eq!(
            registry.resolve(DeviceKey::Device(elsewhere)),
            Err(DeviceUnavailable(DeviceKey::Device(elsewhere)))
        );

        assert_eq!(
            registry.key_of(DeviceEndpoint::LOCAL),
            Some(DeviceKey::Primary)
        );
        assert_eq!(registry.key_of(second), Some(DeviceKey::Device(fw16)));
        assert_eq!(registry.key_of(unbound), None, "no ID, so no state");

        // A connected device's key leads back to it, and the primary's ID
        // names the primary.
        for endpoint in [registry.primary(), second] {
            let key = registry.key_of(endpoint).unwrap();
            assert_eq!(registry.resolve(key), Ok(endpoint));
        }
        assert_eq!(
            registry.canonical(DeviceKey::Device(fw16)),
            DeviceKey::Device(fw16)
        );
        assert_eq!(
            registry.canonical(DeviceKey::Device(elsewhere)),
            DeviceKey::Device(elsewhere)
        );

        // With a saved device as the primary, the local daemon is not it.
        let registry = DeviceRegistry::new();
        registry
            .select_primary(context("laptop", Some(laptop)))
            .unwrap();
        let primary = registry.primary();
        assert_eq!(registry.resolve(DeviceKey::Primary), Ok(primary));
        assert_eq!(registry.key_of(primary), Some(DeviceKey::Primary));
        assert_eq!(
            registry.canonical(DeviceKey::Device(laptop)),
            DeviceKey::Primary
        );
    }

    /// This computer, once its daemon has reported its ID, is keyed by that
    /// ID under a remote primary and as the primary otherwise, and each key
    /// leads back to it.
    #[test]
    fn this_computer_is_reached_under_its_own_id() {
        identity::tests::in_child(
            "device::key::tests::this_computer_is_reached_under_its_own_id",
            |_| {
                let laptop = "b6fee368-3b3e-415a-b33b-5c271ed98ba6".parse().unwrap();
                let local = "5f0c7c1e-9a51-4f4e-8a3c-1b2d3e4f5a6b".parse().unwrap();
                let registry = DeviceRegistry::new();
                registry
                    .select_primary(context("laptop", Some(laptop)))
                    .unwrap();
                assert_eq!(registry.key_of(DeviceEndpoint::LOCAL), None, "not reported");
                assert_eq!(
                    registry.resolve(DeviceKey::Device(local)),
                    Err(DeviceUnavailable(DeviceKey::Device(local)))
                );

                identity::tests::record_local_id(Some(local));
                let key = registry.key_of(DeviceEndpoint::LOCAL);
                assert_eq!(key, Some(DeviceKey::Device(local)));
                assert_eq!(registry.resolve(key.unwrap()), Ok(DeviceEndpoint::LOCAL));

                // Where this computer is the primary, its ID names the primary.
                let registry = DeviceRegistry::new();
                assert_eq!(
                    registry.resolve(DeviceKey::Device(local)),
                    Ok(DeviceEndpoint::LOCAL)
                );
                assert_eq!(
                    registry.canonical(DeviceKey::Device(local)),
                    DeviceKey::Primary
                );
            },
        );
    }
}
