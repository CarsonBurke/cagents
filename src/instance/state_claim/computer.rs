//! Which computer a saved-data claim was recorded on.

use crate::digest::sha256_hex;
use serde::{Deserialize, Serialize};

/// A fingerprint made only for claims, so it matches no other program's or
/// feature's. It never leaves the claim file, and `Debug` hides it. Copies of
/// a system can share it, so it proves nothing without the boot it was
/// recorded with.
#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(transparent)]
pub(super) struct Computer(String);

impl std::fmt::Debug for Computer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Computer(..)")
    }
}

impl Computer {
    /// `None` when the system can't say which computer it is.
    pub(super) fn this() -> Option<Self> {
        system_identity().map(|identity| Self::from_identity(&identity))
    }

    pub(super) fn from_identity(identity: &str) -> Self {
        Self(sha256_hex(
            format!("cagents saved-data claim computer 1\0{identity}").as_bytes(),
        ))
    }
}

/// The host name only narrows the machine ID, which containers and cloned
/// images often share. It is no substitute for one: many computers have the
/// same name.
#[cfg(target_os = "linux")]
fn system_identity() -> Option<String> {
    let id = std::fs::read_to_string("/etc/machine-id").ok()?;
    identity(&id, &crate::mobile::host_name()?)
}

#[cfg(any(target_os = "linux", test))]
fn identity(machine_id: &str, host_name: &str) -> Option<String> {
    let id = machine_id.trim();
    // It reads "uninitialized" until a system's first boot has finished.
    let set = id.len() == 32
        && id.bytes().all(|byte| byte.is_ascii_hexdigit())
        && id.bytes().any(|byte| byte != b'0');
    set.then(|| format!("{id}\0{host_name}"))
}

/// The hardware UUID. A Mac's host name follows its network.
#[cfg(target_os = "macos")]
fn system_identity() -> Option<String> {
    let mut id = [0u8; 16];
    let timeout = libc::timespec {
        tv_sec: 1,
        tv_nsec: 0,
    };
    // SAFETY: the call writes one 16-byte UUID into `id` and only reads
    // `timeout`; both outlive it.
    let result = unsafe { libc::gethostuuid(id.as_mut_ptr(), &raw const timeout) };
    (result == 0 && id != [0; 16]).then(|| uuid::Uuid::from_bytes(id).to_string())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn system_identity() -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_computer_needs_an_initialized_machine_id_and_shows_neither_input() {
        const ID: &str = "0123456789abcdef0123456789abcdef";
        for unset in ["", "\n", "uninitialized\n", "0123", &"0".repeat(32)] {
            assert_eq!(identity(unset, "workstation"), None, "{unset:?}");
        }
        let named = |id: &str, host| Computer::from_identity(&identity(id, host).unwrap());
        let computer = named(&format!("{ID}\n"), "workstation");
        assert_eq!(computer, named(ID, "workstation"));
        // A clone keeps the machine ID, and other computers have this name.
        assert_ne!(computer, named(ID, "clone"));
        assert_ne!(computer, named(&ID.replace('0', "1"), "workstation"));
        assert_ne!(computer.0, sha256_hex(ID.as_bytes()));
        assert!(!computer.0.contains(ID) && !computer.0.contains("workstation"));
        assert_eq!(format!("{computer:?}"), "Computer(..)");
    }
}
