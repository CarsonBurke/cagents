//! Reaching another computer's SSH server through an encrypted tunnel, from
//! any network, without opening a port or configuring SSH there.
//!
//! The computer being reached runs `cagents-link serve`. The other runs
//! `cagents-link connect` as OpenSSH's `ProxyCommand`, which hands SSH a
//! socket into the one tunnel this computer keeps to that one. SSH inside the
//! tunnel still authenticates both ends; the tunnel decides only who may speak
//! to the SSH server at all. docs/computer-links.md has the threat model.
//!
//! Without the `engine` feature this is only what the rest of cagents shares
//! with that executable: what is saved, the messages it speaks and the words
//! for its failures.

pub mod access;
#[cfg(feature = "engine")]
pub mod engine;
pub mod failure;
mod files;
pub mod link;
pub mod pairing;

use serde::{Deserialize, Serialize};
use std::{fmt, str::FromStr};

/// The setting without which neither direction works. It is off by default.
pub const SETTING: &str = "computer_links";

/// The public key that names one end of a link, as 64 hexadecimal digits.
/// Knowing it lets someone find the computer, never enter it.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct PeerId([u8; 32]);

impl PeerId {
    pub fn new(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl fmt::Display for PeerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&cagents_os::digest::hex(&self.0))
    }
}

impl fmt::Debug for PeerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidPeerId;

impl fmt::Display for InvalidPeerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("not a computer's ID: it has 64 lowercase hexadecimal digits")
    }
}

impl std::error::Error for InvalidPeerId {}

impl FromStr for PeerId {
    type Err = InvalidPeerId;

    /// Only the one spelling is accepted, since IDs name directories and SSH
    /// hosts, which are compared as text.
    fn from_str(text: &str) -> Result<Self, InvalidPeerId> {
        unhex(text).map(Self).ok_or(InvalidPeerId)
    }
}

impl TryFrom<String> for PeerId {
    type Error = InvalidPeerId;
    fn try_from(text: String) -> Result<Self, InvalidPeerId> {
        text.parse()
    }
}

impl From<PeerId> for String {
    fn from(id: PeerId) -> Self {
        id.to_string()
    }
}

/// Exactly `N` bytes from their lowercase hexadecimal digits.
fn unhex<const N: usize>(text: &str) -> Option<[u8; N]> {
    let digit = |byte: u8| match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    };
    let text = text.as_bytes();
    if text.len() != 2 * N {
        return None;
    }
    let mut bytes = [0; N];
    for (byte, pair) in bytes.iter_mut().zip(text.chunks_exact(2)) {
        *byte = digit(pair[0])? << 4 | digit(pair[1])?;
    }
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_id_has_one_spelling() {
        let id = PeerId::new([0xab; 32]);
        let text = "ab".repeat(32);
        assert_eq!(id.to_string(), text);
        assert_eq!(text.parse(), Ok(id));
        for wrong in [
            text.to_uppercase(),
            text[1..].to_owned(),
            format!("{text}ab"),
            format!("../{}", &text[3..]),
            "é".repeat(32),
        ] {
            assert_eq!(wrong.parse::<PeerId>(), Err(InvalidPeerId), "{wrong}");
        }
    }
}
