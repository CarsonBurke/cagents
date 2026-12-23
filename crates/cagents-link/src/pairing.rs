//! Pairing two computers, so that one may reach the other.
//!
//! The computer to be reached shows an invitation, which its owner carries to
//! the other by hand. It holds the ID to dial and a secret that works once.
//! The two then exchange names and keys, and both show a six-digit code drawn
//! from everything they exchanged. Nothing is saved until the person has said
//! at both that the codes match.
//!
//! The code is what stands against an invitation that someone else read or
//! altered. The dialling side commits to its nonce before it sees the other's,
//! so whoever sits between them gets one guess at a code of a million, not as
//! many as their computer can try.
use crate::PeerId;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{fmt, io, net::SocketAddr, time::Duration};

/// How long an invitation can be used.
pub const INVITATION_LASTS: Duration = Duration::from_secs(5 * 60);
/// The longest message of either protocol here, with its newline.
pub const MESSAGE_LIMIT: usize = 16 * 1024;
const PREFIX: &str = "cagents-link-1.";

/// 16 random bytes that nobody else can know.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Nonce([u8; 16]);

impl Nonce {
    pub fn random() -> io::Result<Self> {
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes).map_err(|error| io::Error::other(error.to_string()))?;
        Ok(Self(bytes))
    }

    /// Compares without stopping at the first difference, which would tell
    /// whoever is guessing how much of it was right.
    pub fn matches(&self, other: &Self) -> bool {
        let difference = self
            .0
            .iter()
            .zip(other.0)
            .fold(0, |all, (a, b)| all | a ^ b);
        std::hint::black_box(difference) == 0
    }

    /// Binds its sender to this nonce without saying what it is.
    pub fn commitment(&self) -> String {
        cagents_os::digest::sha256_hex(self.0)
    }
}

/// Never the bytes: this ends up in no log.
impl fmt::Debug for Nonce {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Nonce(..)")
    }
}

impl TryFrom<String> for Nonce {
    type Error = &'static str;
    fn try_from(text: String) -> Result<Self, Self::Error> {
        crate::unhex(&text)
            .map(Self)
            .ok_or("not 32 hexadecimal digits")
    }
}

impl From<Nonce> for String {
    fn from(nonce: Nonce) -> Self {
        cagents_os::digest::hex(&nonce.0)
    }
}

/// What the computer to be reached shows, for the other to dial it once.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Invitation {
    pub endpoint: PeerId,
    /// What that computer calls itself.
    pub name: String,
    pub secret: Nonce,
    #[serde(default)]
    pub relays: Vec<String>,
    #[serde(default)]
    pub addresses: Vec<SocketAddr>,
}

impl Invitation {
    /// One word, so that it can be pasted as an argument.
    pub fn encode(&self) -> serde_json::Result<String> {
        Ok(format!(
            "{PREFIX}{}",
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(self)?)
        ))
    }

    pub fn decode(text: &str) -> Option<Self> {
        // A terminal wraps a long word, and copying one brings the breaks.
        let text: String = text.split_whitespace().collect();
        let body = text.strip_prefix(PREFIX)?;
        if body.len() > MESSAGE_LIMIT {
            return None;
        }
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(body).ok()?).ok()
    }
}

/// What the dialling side says between the two computers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "say", rename_all = "snake_case")]
pub enum FromDialler {
    Hello {
        secret: Nonce,
        name: String,
        /// The SSH key to let in, as `TYPE BASE64`.
        ssh_key: String,
        /// [`Nonce::commitment`] of the nonce `Reveal` later names.
        commitment: String,
    },
    Reveal {
        nonce: Nonce,
    },
    /// The person said here that the codes match.
    Confirm,
    /// Everything it needs is saved.
    Saved,
}

/// What the computer to be reached says.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "say", rename_all = "snake_case")]
pub enum FromHost {
    /// The secret was right.
    Welcome { nonce: Nonce },
    /// Everyone confirmed. This computer lets the other in once that has
    /// saved this.
    Accepted(Grant),
}

/// What the dialling side needs to sign in over SSH, and to find the computer
/// again. The invitation said the last two as well, but someone on its way may
/// have changed it; this comes from the computer whose code was compared.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Grant {
    pub user: String,
    /// The SSH server's host keys, each `TYPE BASE64`.
    pub host_keys: Vec<String>,
    pub relays: Vec<String>,
    pub addresses: Vec<SocketAddr>,
}

/// The six digits both computers show, drawn from everything they exchanged.
pub fn code(
    host: PeerId,
    dialler: PeerId,
    ssh_key: &str,
    host_nonce: Nonce,
    dialler_nonce: Nonce,
) -> String {
    let mut hash = Sha256::new();
    // Each part's length first, so that no two exchanges hash the same text.
    for part in [
        b"cagents-pair/1".as_slice(),
        host.as_bytes(),
        dialler.as_bytes(),
        ssh_key.as_bytes(),
        &host_nonce.0,
        &dialler_nonce.0,
    ] {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part);
    }
    let digest = hash.finalize();
    let mut head = [0; 8];
    head.copy_from_slice(&digest[..8]);
    let code = u64::from_be_bytes(head) % 1_000_000;
    format!("{:03} {:03}", code / 1000, code % 1000)
}

/// Why pairing ended without a pair, in words for the person.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PairingFailure {
    /// The dialling side could not reach the other.
    Link(crate::failure::Failure),
    /// The other computer has no such invitation open.
    InvitationClosed,
    /// Someone at the other computer said no, or ended it.
    Declined,
    /// It took too long.
    TimedOut,
    /// The connection was lost, or the other side broke the protocol.
    Interrupted,
}

impl fmt::Display for PairingFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Link(failure) => fmt::Display::fmt(failure, f),
            Self::InvitationClosed => f.write_str(
                "that invitation was already used or has expired. If another computer is asking to connect there, decline it. Then run `cagents remote-access invite` again.",
            ),
            Self::Declined => f.write_str("the other computer declined."),
            Self::TimedOut => f.write_str(
                "it took too long. Run `cagents remote-access invite` there again.",
            ),
            Self::Interrupted => f.write_str(
                "the other computer stopped responding. Run `cagents remote-access invite` there again.",
            ),
        }
    }
}

/// What `cagents` asks the running `cagents-link serve`, a line each.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "ask", rename_all = "snake_case")]
pub enum ToServe {
    Status,
    /// Apply what is saved now rather than within seconds, ending the
    /// connections of computers it no longer lists.
    Reload,
    /// Open an invitation for as long as this connection stays open.
    Invite {
        name: String,
    },
    /// Whether the person said the codes match.
    Answer {
        accept: bool,
    },
    /// What to send the other computer.
    Grant(Grant),
    /// The computer is listed and its key let in.
    Listed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "say", rename_all = "snake_case")]
pub enum FromServe {
    Status(Status),
    Reloaded,
    Invitation {
        text: String,
    },
    /// A computer presented the invitation's secret.
    Request {
        id: PeerId,
        name: String,
        ssh_key: String,
        code: String,
    },
    /// The person said at both computers that the codes match: send the
    /// grant.
    Confirmed,
    /// The other computer has saved it. Only now list the computer and let its
    /// key in, so that a pairing abandoned while waiting for it left nothing.
    Saved,
    /// The other computer has been told that the two are paired.
    Paired,
    /// Nothing is paired: whatever was let in for it is to be taken back.
    Failed {
        reason: PairingFailure,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    pub id: PeerId,
    pub addresses: Vec<SocketAddr>,
    pub relays: Vec<Relay>,
    /// The computers connected now.
    pub connected: Vec<PeerId>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Relay {
    pub url: String,
    pub connected: bool,
    pub error: Option<String>,
}

/// What `cagents` tells `cagents-link pair` on standard input, a line each.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "tell", rename_all = "snake_case")]
pub enum ToPair {
    Start {
        invitation: Invitation,
        /// What to call this computer there.
        name: String,
        ssh_key: String,
    },
    /// The person said the codes match.
    Confirm,
    Saved,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "say", rename_all = "snake_case")]
pub enum FromPair {
    Code {
        code: String,
    },
    Accepted(Grant),
    /// The other computer knows this one saved it.
    Paired,
    Failed {
        reason: PairingFailure,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn invitation() -> Invitation {
        Invitation {
            endpoint: PeerId::new([7; 32]),
            name: "Studio".into(),
            secret: Nonce([3; 16]),
            relays: vec!["https://relay.example/".into()],
            addresses: vec!["192.0.2.1:4000".parse().unwrap()],
        }
    }

    #[test]
    fn an_invitation_survives_being_wrapped_by_a_terminal() {
        let mut text = invitation().encode().unwrap();
        assert!(!text.contains(char::is_whitespace));
        text.insert_str(40, "\r\n");
        text.push('\n');
        assert_eq!(Invitation::decode(&text), Some(invitation()));
        assert_eq!(Invitation::decode("cagents-link-1.e30"), None);
        assert_eq!(Invitation::decode("cagents-pair-1.e30"), None);
    }

    #[test]
    fn the_code_changes_with_every_part_of_the_exchange() {
        let (a, b) = (PeerId::new([1; 32]), PeerId::new([2; 32]));
        let (m, n) = (Nonce([1; 16]), Nonce([2; 16]));
        let codes = [
            code(a, b, "ssh-ed25519 AAAA", m, n),
            code(b, a, "ssh-ed25519 AAAA", m, n),
            code(a, a, "ssh-ed25519 AAAA", m, n),
            code(a, b, "ssh-ed25519 AAAB", m, n),
            code(a, b, "ssh-ed25519 AAAA", n, m),
            code(a, b, "ssh-ed25519 AAAA", m, m),
        ];
        for (index, code) in codes.iter().enumerate() {
            assert_eq!(code.len(), 7, "{code}");
            assert!(!codes[..index].contains(code), "{codes:?}");
        }
    }

    #[test]
    fn a_nonce_is_never_printed() {
        assert!(!format!("{:?}", invitation()).contains("0303"));
        assert!(Nonce([1; 16]).matches(&Nonce([1; 16])));
        assert!(!Nonce([1; 16]).matches(&Nonce([2; 16])));
    }
}
