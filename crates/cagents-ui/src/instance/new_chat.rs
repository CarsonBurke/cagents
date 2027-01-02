//! An unsent chat handed from one window to another on this computer.
//!
//! Each device has windows of its own, so choosing another device for a new
//! chat means its draft goes to that device's window. The source leaves the
//! draft beside the window's activation socket, addressed to its slot, and
//! activates the window, which takes it. The draft's text stays out of
//! process arguments and off the device until it is sent there.
//!
//! The file's name says how far the handoff is, and only a rename moves it on,
//! so a source that gives up and a window that takes the draft can't both have
//! it. The source removes the file once it has the answer. One that goes
//! missing before that answers nothing, so the source keeps its draft.

use super::{ACTIVATION_SOCKET_FILE, validate_window_slot};
use crate::agent::Provider;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{self, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

/// How long an offer may wait. Its source has given up well before this, so
/// what is left was offered by a window that has since gone.
const LIFETIME: Duration = Duration::from_secs(60);

const OFFERED: &str = "offered";
const CLAIMED: &str = "claimed";
const TAKEN: &str = "taken";
const REFUSED: &str = "refused";

/// How often a source looks for its answer.
const LOOK: Duration = Duration::from_millis(50);
/// How much longer a source waits for a window that has claimed its chat.
/// That window is saving it, and only then answers.
const CLAIMED_GRACE: Duration = Duration::from_secs(10);

/// What a new chat brings to another device's window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewChat {
    /// The project it was for, by name: each device lists its own projects.
    pub project: Option<String>,
    /// The name of that project's folder. The person names a project for one
    /// device's windows alone, and its folder is often called the same on
    /// every device.
    #[serde(default)]
    pub folder: Option<String>,
    pub provider: Provider,
    /// The model and effort chosen for it, when they were.
    pub model: Option<(Option<String>, Option<String>)>,
    /// The permission mode chosen for it, when it was.
    pub permission_mode: Option<String>,
    pub text: String,
}

/// How far a handoff has come, as its source sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Progress {
    Waiting,
    /// The window has it, and hasn't yet saved a chat with it.
    Claimed,
    Taken,
    Refused(String),
}

/// How a handoff ended. Only [`Self::Taken`] lets the source drop its chat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    /// The window opened a chat with it, and saved it.
    Taken,
    /// The window opened nothing, for the reason given.
    Refused(String),
    /// The window never looked at it.
    Unanswered,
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

fn prefix(slot: &str) -> String {
    format!("{ACTIVATION_SOCKET_FILE}-new-chat.{slot}.")
}

/// Leaves `chat` for window `slot`, whose activation socket is in `directory`.
pub fn offer(directory: &Path, slot: &str, chat: &NewChat) -> io::Result<Offered> {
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

/// How long the new chat waiting for window `slot` has waited, if one is.
pub fn waits_for(directory: &Path, slot: &str) -> io::Result<Option<Duration>> {
    Ok(offers_in(directory, slot)?
        .iter()
        .filter_map(|path| fs::metadata(path).and_then(|it| it.modified()).ok())
        .map(|written| written.elapsed().unwrap_or_default())
        .max())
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

/// Takes the new chat waiting for window `slot`, if one is.
pub fn claim(directory: &Path, slot: &str) -> io::Result<Option<Claimed>> {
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
                let _ = answer(&path, REFUSED, "It couldn't be read there.");
                Err(error)
            }
        };
    }
    Ok(None)
}

impl Offered {
    /// Waits up to `wait` for the window to answer, or until `cancelled`. An
    /// error means the window may have opened the chat.
    pub fn answer(&self, wait: Duration, cancelled: &AtomicBool) -> io::Result<Answer> {
        let started = Instant::now();
        loop {
            let waited = started.elapsed();
            let given_up = waited >= wait || cancelled.load(Ordering::Relaxed);
            match self.progress()? {
                Progress::Taken => return Ok(Answer::Taken),
                Progress::Refused(reason) => return Ok(Answer::Refused(reason)),
                Progress::Waiting if given_up => {
                    if self.withdraw()? {
                        return Ok(Answer::Unanswered);
                    }
                    // Claimed as it was withdrawn.
                }
                Progress::Claimed if waited >= wait + CLAIMED_GRACE => {
                    return Err(io::Error::other("the window stopped answering"));
                }
                Progress::Waiting | Progress::Claimed => std::thread::sleep(LOOK),
            }
        }
    }

    fn progress(&self) -> io::Result<Progress> {
        // In the order a window moves it on, so that a step taken between
        // two of these looks isn't mistaken for the file going missing.
        if self.path.try_exists()? {
            return Ok(Progress::Waiting);
        }
        if self.path.with_extension(CLAIMED).try_exists()? {
            return Ok(Progress::Claimed);
        }
        if self.answered(TAKEN)?.is_some() {
            return Ok(Progress::Taken);
        }
        self.answered(REFUSED)?
            .map(Progress::Refused)
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "the offer went without an answer")
            })
    }

    /// What came with `answer`, if that is the window's, which this settles.
    fn answered(&self, answer: &str) -> io::Result<Option<String>> {
        let path = self.path.with_extension(answer);
        match fs::read_to_string(&path) {
            Ok(reason) => {
                let _ = fs::remove_file(path);
                Ok(Some(reason))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Takes the offer back. False when the window already has it.
    fn withdraw(&self) -> io::Result<bool> {
        match fs::remove_file(&self.path) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }
}

impl Claimed {
    /// Tells the source that a chat here holds this now, and is saved, so it
    /// lets its own go.
    pub fn taken(self) -> io::Result<()> {
        answer(&self.path, TAKEN, "")
    }

    /// Leaves it with its source, telling it why in a sentence.
    pub fn refuse(self, reason: &str) -> io::Result<()> {
        answer(&self.path, REFUSED, reason)
    }
}

/// Answers the claimed chat at `path`, with `reason` in place of the chat: one
/// window or the other has that, so it needn't stay here.
fn answer(path: &Path, answer: &str, reason: &str) -> io::Result<()> {
    fs::write(path, reason)?;
    fs::rename(path, path.with_extension(answer))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chat() -> NewChat {
        NewChat {
            project: Some("acme-api".into()),
            folder: Some("acme-api".into()),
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
        let offered = offer(runtime.path(), "device-a", &chat()).unwrap();
        let mode = fs::metadata(&offered.path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(claim(runtime.path(), "device").unwrap().is_none());
        assert!(claim(runtime.path(), "device-ab").unwrap().is_none());
        assert!(waits_for(runtime.path(), "device").unwrap().is_none());
        assert!(waits_for(runtime.path(), "device-a").unwrap().is_some());
        assert_eq!(offered.progress().unwrap(), Progress::Waiting);

        let claimed = claim(runtime.path(), "device-a").unwrap().unwrap();
        assert_eq!(claimed.chat, chat());
        assert_eq!(offered.progress().unwrap(), Progress::Claimed);
        assert!(!offered.withdraw().unwrap(), "the window has it");
        assert!(claim(runtime.path(), "device-a").unwrap().is_none());

        claimed.taken().unwrap();
        assert_eq!(settled(&offered, false).unwrap(), Answer::Taken);
        assert_eq!(fs::read_dir(runtime.path()).unwrap().count(), 0);
    }

    /// The answer to an offer that waits for nothing more.
    fn settled(offered: &Offered, cancelled: bool) -> io::Result<Answer> {
        let wait = if cancelled { LIFETIME } else { Duration::ZERO };
        offered.answer(wait, &AtomicBool::new(cancelled))
    }

    #[test]
    fn a_refused_chat_stays_with_its_source_which_learns_why() {
        let runtime = tempfile::tempdir().unwrap();
        let offered = offer(runtime.path(), "main", &chat()).unwrap();
        claim(runtime.path(), "main")
            .unwrap()
            .unwrap()
            .refuse("No project is open there.")
            .unwrap();
        assert!(claim(runtime.path(), "main").unwrap().is_none());
        assert_eq!(
            settled(&offered, false).unwrap(),
            Answer::Refused("No project is open there.".into())
        );
        assert_eq!(fs::read_dir(runtime.path()).unwrap().count(), 0);
    }

    #[test]
    fn a_chat_nobody_takes_is_withdrawn_when_time_is_up_or_it_is_cancelled() {
        let runtime = tempfile::tempdir().unwrap();
        for cancelled in [false, true] {
            let offered = offer(runtime.path(), "main", &chat()).unwrap();
            assert_eq!(settled(&offered, cancelled).unwrap(), Answer::Unanswered);
            assert!(claim(runtime.path(), "main").unwrap().is_none());
        }
    }

    #[test]
    fn a_chat_the_window_is_saving_is_waited_for_even_once_cancelled() {
        let runtime = tempfile::tempdir().unwrap();
        let offered = offer(runtime.path(), "main", &chat()).unwrap();
        let claimed = claim(runtime.path(), "main").unwrap().unwrap();
        let answered = std::thread::spawn(move || settled(&offered, true));
        claimed.taken().unwrap();
        assert_eq!(answered.join().unwrap().unwrap(), Answer::Taken);
    }

    #[test]
    fn a_chat_whose_source_has_gone_is_not_opened_later() {
        let runtime = tempfile::tempdir().unwrap();
        let offered = offer(runtime.path(), "main", &chat()).unwrap();
        fs::File::options()
            .write(true)
            .open(&offered.path)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - 2 * LIFETIME)
            .unwrap();
        assert!(claim(runtime.path(), "main").unwrap().is_none());
        assert!(!offered.path.exists());
        // It can outlive the window's patience with its source still there,
        // on a computer that slept meanwhile.
        assert!(
            settled(&offered, false).is_err(),
            "dropping an offer isn't taking it"
        );
    }
}
