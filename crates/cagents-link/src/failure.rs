//! Why a link did not connect, in words for the person using it.
use serde::{Deserialize, Serialize};
use std::fmt;

/// What starts the line `connect` ends with when it fails. SSH passes that
/// line on among its own.
pub const MARK: &str = "cagents-link: ";

/// Each is said after a computer's name and "could not be reached: ", and says
/// what to do about it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Failure {
    /// The setting is off here.
    Off,
    /// This computer has no such link.
    NotPaired,
    /// What this computer saved about the link cannot be read.
    Unreadable,
    /// This computer has no network.
    Offline,
    /// Nothing answered.
    NoAnswer,
    /// It answered, and does not list this computer.
    Refused,
    /// It answered, but no SSH server did there.
    NoSshServer,
    /// The tunnel could not be started here.
    Broken,
}

impl Failure {
    const ALL: [Self; 8] = [
        Self::Off,
        Self::NotPaired,
        Self::Unreadable,
        Self::Offline,
        Self::NoAnswer,
        Self::Refused,
        Self::NoSshServer,
        Self::Broken,
    ];
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Off => {
                "links to other computers are turned off on this one. Run `cagents device pairing on` to allow them."
            }
            Self::NotPaired => {
                "this computer is no longer paired with it. Run `cagents remote-access invite` there and `cagents device pair` here."
            }
            Self::Unreadable => {
                "what this computer saved about it can't be read. Run `cagents device unpair`, then pair the two again."
            }
            Self::Offline => "this computer isn't connected to a network.",
            Self::NoAnswer => {
                "it didn't answer. It may be off, asleep or offline, or have remote access turned off. Wake it or run `cagents remote-access status` there, then try again."
            }
            Self::Refused => {
                "it no longer accepts this computer. To pair them again, run `cagents remote-access invite` there and `cagents device pair` here."
            }
            Self::NoSshServer => {
                "it answered, but its SSH server isn't running. Start the SSH server there, then try again."
            }
            Self::Broken => {
                "the link couldn't be started on this computer. Restart cagents, and reinstall it if this keeps happening."
            }
        })
    }
}

impl std::error::Error for Failure {}

/// The failure `connect` reported in what SSH wrote to stderr, if it did. The
/// other computer can have SSH write lines there too, so only the exact words
/// of one are taken for it.
pub fn reported(stderr: &str) -> Option<Failure> {
    stderr.lines().rev().find_map(|line| {
        let said = line.trim().strip_prefix(MARK)?;
        Failure::ALL
            .into_iter()
            .find(|failure| failure.to_string() == said)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_line_connect_writes_is_found_among_sshs() {
        let line = format!("{MARK}{}", Failure::Refused);
        let stderr = format!(
            "Warning: something\r\n{line}\r\nproxy dialer did not pass back a connection\r\n"
        );
        assert_eq!(reported(&stderr), Some(Failure::Refused));
        // An SSH server's banner is no failure of ours, whatever it says.
        let banner = format!("{line}\n{MARK}run this command\n");
        assert_eq!(reported(&banner), Some(Failure::Refused));
        assert_eq!(reported(&format!("{MARK}run this command\n")), None);
        assert_eq!(
            reported("ssh: connect to host studio port 22: refused"),
            None
        );
    }
}
