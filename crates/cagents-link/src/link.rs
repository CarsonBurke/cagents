//! What this computer keeps about one it reaches: a directory of its own,
//! named by the other's ID.
//!
//! Every link has its own endpoint key and its own SSH key. Removing a link
//! therefore removes exactly the keys that open it, and a computer that is
//! lost or taken over holds nothing that opens another's links.
use crate::{PeerId, files};
use serde::{Deserialize, Serialize};
use std::{io, net::SocketAddr, path::Path};

/// This computer's end of the tunnel: 32 secret bytes.
pub const ENDPOINT_KEY: &str = "endpoint.key";
/// The SSH key the other computer lets in, and beside it `.pub`.
pub const SSH_KEY: &str = "id_ed25519";
/// The other computer's SSH host keys, learned while pairing.
pub const KNOWN_HOSTS: &str = "known_hosts";
const LINK: &str = "link.json";

// A field this version does not know may be one that narrows what the link
// may do, so the file is refused rather than read without it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Link {
    pub peer: PeerId,
    /// The account there that this computer signs in to.
    pub user: String,
    /// The relays the other computer waits at.
    #[serde(default)]
    pub relays: Vec<String>,
    /// Addresses it had when they paired.
    #[serde(default)]
    pub addresses: Vec<SocketAddr>,
}

impl Link {
    pub fn read(directory: &Path) -> io::Result<Self> {
        files::read_json(&directory.join(LINK))
    }

    pub fn write(&self, directory: &Path) -> io::Result<()> {
        files::write_json(&directory.join(LINK), self)
    }
}

/// Makes a new key for an endpoint in `directory`, replacing the one there.
pub fn new_endpoint_key(directory: &Path) -> io::Result<()> {
    let mut key = [0; 32];
    getrandom::fill(&mut key).map_err(|error| io::Error::other(error.to_string()))?;
    files::write(&directory.join(ENDPOINT_KEY), &key)
}

/// Replaces a file in a link's directory, readable by its owner alone.
pub fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    files::write(path, bytes)
}
