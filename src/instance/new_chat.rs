//! An unsent chat handed from one window to another on this computer.
//!
//! Each device has windows of its own, so choosing another device for a new
//! chat means its draft goes to that device's window. The source leaves the
//! draft beside the window's activation socket, addressed to its slot, and
//! activates the window, which takes it. The draft's text stays out of
//! process arguments and off the device until it is sent there.
//!
//! The file's name says how far the handoff is, and only a rename or a
//! removal moves it on, so a source that gives up and a window that takes the
//! draft can't both have it.

use super::{ACTIVATION_SOCKET_FILE, runtime_directory, validate_window_slot};
use crate::agent::Provider;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{self, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    time::Duration,
};

/// How long an offer may wait. Its source has given up well before this, so
/// what is left was offered by a window that has since gone.
const LIFETIME: Duration = Duration::from_secs(60);

const OFFERED: &str = "offered";
const CLAIMED: &str = "claimed";

/// What a new chat brings to another device's window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewChat {
    /// The project it was for, by name: each device lists its own projects.
    pub project: Option<String>,
    pub provider: Provider,
    /// The model and effort chosen for it, when they were.
    pub model: Option<(Option<String>, Option<String>)>,
    /// The permission mode chosen for it, when it was.
    pub permission_mode: Option<String>,
    pub text: String,
}

/// How far a handoff has come, as its source sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Progress {
    Waiting,
    /// The window has it, and hasn't yet opened a chat with it.
    Claimed,
    /// The window opened a chat with it.
    Taken,
}

/// A new chat waiting for its window.
#[derive(Debug)]
pub struct Offered {
    path: PathBuf,
}

/// A new chat this window has taken over.
#[derive(Debug)]
pub struct Claimed {
    pub chat: NewChat,
    path: PathBuf,
}

/// Leaves `chat` for window `slot`.
pub fn offer(slot: &str, chat: &NewChat) -> io::Result<Offered> {
    offer_in(&runtime_directory()?, slot, chat)
}

/// Whether a new chat waits for window `slot`.
pub fn waits_for(slot: &str) -> io::Result<bool> {
    Ok(!offers_in(&runtime_directory()?, slot)?.is_empty())
}

/// Takes the new chat waiting for window `slot`, if one is.
pub fn claim(slot: &str) -> io::Result<Option<Claimed>> {
    claim_in(&runtime_directory()?, slot)
}

fn prefix(slot: &str) -> String {
    format!("{ACTIVATION_SOCKET_FILE}-new-chat.{slot}.")
}

fn offer_in(directory: &Path, slot: &str, chat: &NewChat) -> io::Result<Offered> {
    validate_window_slot(slot)?;
    let bytes = serde_json::to_vec(chat).map_err(io::Error::other)?;
    let written = directory.join(format!("{}{}", prefix(slot), uuid::Uuid::new_v4().simple()));
    let path = written.with_added_extension(OFFERED);
    // Written whole before it has the name a window looks for.
    let result = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&written)
        .and_then(|mut file| file.write_all(&bytes))
        .and_then(|()| fs::rename(&written, &path));
    if let Err(error) = result {
        let _ = fs::remove_file(&written);
        return Err(error);
    }
    Ok(Offered { path })
}

/// The offers for `slot`, dropping those whose source has gone.
fn offers_in(directory: &Path, slot: &str) -> io::Result<Vec<PathBuf>> {
    validate_window_slot(slot)?;
    let prefix = prefix(slot);
    let mut offers = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        if !name.to_str().is_some_and(|name| name.starts_with(&prefix)) {
            continue;
        }
        let stale = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .is_ok_and(|written| written.elapsed().is_ok_and(|age| age > LIFETIME));
        if stale {
            let _ = fs::remove_file(entry.path());
        } else if entry.path().extension().is_some_and(|it| it == OFFERED) {
            offers.push(entry.path());
        }
    }
    Ok(offers)
}

fn claim_in(directory: &Path, slot: &str) -> io::Result<Option<Claimed>> {
    for offered in offers_in(directory, slot)? {
        let path = offered.with_extension(CLAIMED);
        match fs::rename(&offered, &path) {
            Ok(()) => {}
            // Its source withdrew it.
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        }
        let read = fs::read(&path)
            .and_then(|bytes| serde_json::from_slice(&bytes).map_err(io::Error::other));
        return match read {
            Ok(chat) => Ok(Some(Claimed { chat, path })),
            Err(error) => {
                // Offered again, so its source withdraws it and keeps it.
                let _ = fs::rename(&path, &offered);
                Err(error)
            }
        };
    }
    Ok(None)
}

impl Offered {
    pub fn progress(&self) -> io::Result<Progress> {
        if self.path.try_exists()? {
            return Ok(Progress::Waiting);
        }
        Ok(if self.path.with_extension(CLAIMED).try_exists()? {
            Progress::Claimed
        } else {
            Progress::Taken
        })
    }

    /// Takes the offer back. False when the window already has it.
    pub fn withdraw(&self) -> io::Result<bool> {
        match fs::remove_file(&self.path) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }
}

impl Claimed {
    /// Tells the source that a chat holds this now, so it lets its own go.
    pub fn taken(self) -> io::Result<()> {
        fs::remove_file(self.path)
    }

    /// Leaves it for its source to take back.
    pub fn decline(self) -> io::Result<()> {
        fs::rename(&self.path, self.path.with_extension(OFFERED))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chat() -> NewChat {
        NewChat {
            project: Some("acme-api".into()),
            provider: Provider::Claude,
            model: Some((Some("haiku".into()), None)),
            permission_mode: Some("plan".into()),
            text: "Fix the flaky test\nthen push".into(),
        }
    }

    #[test]
    fn an_offered_chat_reaches_only_its_window_and_only_once() {
        use std::os::unix::fs::PermissionsExt;
        let runtime = tempfile::tempdir().unwrap();
        let offered = offer_in(runtime.path(), "device-a", &chat()).unwrap();
        let mode = fs::metadata(&offered.path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(claim_in(runtime.path(), "device").unwrap().is_none());
        assert!(claim_in(runtime.path(), "device-ab").unwrap().is_none());
        assert_eq!(offered.progress().unwrap(), Progress::Waiting);

        let claimed = claim_in(runtime.path(), "device-a").unwrap().unwrap();
        assert_eq!(claimed.chat, chat());
        assert_eq!(offered.progress().unwrap(), Progress::Claimed);
        assert!(!offered.withdraw().unwrap(), "the window has it");
        assert!(claim_in(runtime.path(), "device-a").unwrap().is_none());

        claimed.taken().unwrap();
        assert_eq!(offered.progress().unwrap(), Progress::Taken);
        assert_eq!(fs::read_dir(runtime.path()).unwrap().count(), 0);
    }

    #[test]
    fn a_withdrawn_or_declined_chat_goes_back_to_its_source() {
        let runtime = tempfile::tempdir().unwrap();
        let offered = offer_in(runtime.path(), "main", &chat()).unwrap();
        claim_in(runtime.path(), "main")
            .unwrap()
            .unwrap()
            .decline()
            .unwrap();
        assert_eq!(offered.progress().unwrap(), Progress::Waiting);
        assert!(offered.withdraw().unwrap());
        assert!(claim_in(runtime.path(), "main").unwrap().is_none());
    }

    #[test]
    fn a_chat_whose_source_has_gone_is_not_opened_later() {
        let runtime = tempfile::tempdir().unwrap();
        let offered = offer_in(runtime.path(), "main", &chat()).unwrap();
        fs::File::options()
            .write(true)
            .open(&offered.path)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - 2 * LIFETIME)
            .unwrap();
        assert!(claim_in(runtime.path(), "main").unwrap().is_none());
        assert!(!offered.path.exists());
    }
}
