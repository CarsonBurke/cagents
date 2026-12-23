//! Which computers may reach this one's SSH server.
use crate::{PeerId, files};
use serde::{Deserialize, Serialize};
use std::{io, net::SocketAddr, path::Path};

/// This computer's end of every tunnel to it: 32 secret bytes.
pub const ENDPOINT_KEY: &str = "endpoint.key";
const ACCESS: &str = "access.json";
const LOCK: &str = "access.lock";

// A field this version does not know may narrow who gets in, so the file is
// refused, and everyone with it, rather than read without it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Access {
    /// Whether anyone may, whatever `computers` says.
    pub enabled: bool,
    /// The SSH server's port on this computer. Tunnels go there and nowhere
    /// else: the other side has no say in it.
    pub ssh_port: u16,
    /// The UDP port the endpoint listens on. It stays the same so that the
    /// addresses a paired computer saved keep working.
    pub udp_port: u16,
    /// Relays to wait at, for computers with no direct way here. None unless
    /// the person names one.
    #[serde(default)]
    pub relays: Vec<String>,
    /// Addresses to give out beside this computer's own, such as a forwarded
    /// port's.
    #[serde(default)]
    pub addresses: Vec<SocketAddr>,
    #[serde(default)]
    pub computers: Vec<Computer>,
}

/// A computer that may.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Computer {
    pub id: PeerId,
    /// What it called itself.
    pub name: String,
    /// The SSH key added for it to `authorized_keys`, as `TYPE BASE64`.
    pub ssh_key: String,
    /// When it was paired, in seconds since 1970.
    pub paired: u64,
}

impl Access {
    pub fn read(directory: &Path) -> io::Result<Self> {
        files::read_json(&directory.join(ACCESS))
    }

    /// Whether `id` may reach the SSH server now.
    pub fn admits(&self, id: PeerId) -> bool {
        self.enabled && self.computers.iter().any(|computer| computer.id == id)
    }

    /// Changes what is saved, or first saves `initial`, holding off any other
    /// change meanwhile.
    pub fn update<T>(
        directory: &Path,
        initial: impl FnOnce() -> io::Result<Self>,
        change: impl FnOnce(&mut Self) -> T,
    ) -> io::Result<T> {
        let _lock = cagents_os::user_runtime::owned_lock(&directory.join(LOCK), libc::LOCK_EX)?;
        let mut access = match Self::read(directory) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => initial()?,
            read => read?,
        };
        let result = change(&mut access);
        files::write_json(&directory.join(ACCESS), &access)?;
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn access() -> Access {
        Access {
            enabled: true,
            ssh_port: 22,
            udp_port: 4000,
            relays: Vec::new(),
            addresses: Vec::new(),
            computers: Vec::new(),
        }
    }

    #[test]
    fn only_a_listed_computer_is_admitted_and_only_while_enabled() {
        let id = PeerId::new([1; 32]);
        let mut access = access();
        assert!(!access.admits(id));
        access.computers.push(Computer {
            id,
            name: "laptop".into(),
            ssh_key: String::new(),
            paired: 0,
        });
        assert!(access.admits(id));
        assert!(!access.admits(PeerId::new([2; 32])));
        access.enabled = false;
        assert!(!access.admits(id));
    }

    #[test]
    fn a_list_that_is_missing_strange_or_not_private_is_an_error() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(ACCESS);
        assert!(Access::read(directory.path()).is_err());
        Access::update(directory.path(), || Ok(access()), |_| ()).unwrap();
        assert_eq!(Access::read(directory.path()).unwrap(), access());

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(Access::read(directory.path()).is_err());

        let newer =
            r#"{"enabled":true,"ssh_port":22,"udp_port":1,"computers":[],"only_on_weekdays":true}"#;
        files::write(&path, newer.as_bytes()).unwrap();
        assert!(Access::read(directory.path()).is_err());
    }
}
