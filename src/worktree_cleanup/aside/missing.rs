//! Removing Git's record of a worktree whose folder is gone, and nothing else.
//! `git worktree remove` would delete a clean folder that is back by then, with
//! its ignored files.
//!
//! The record is first taken out of Git's sight in one step, where nothing adds
//! to it any more, and looked at once more. A note beside it says where it
//! belongs, and is locked while that goes on. One that nobody holds is from a
//! daemon that stopped, and [`super::recover`] then puts the record back, or
//! deletes the rest of one that was to go.
use super::*;

/// Ends the name of a note, after the id its record is stored under.
pub(super) const NOTE: &str = ".missing";
const BACK: &str = "its folder is back";

/// Git's record of a worktree whose folder is gone. Found before anyone looks
/// at what it holds, it can't be taken for a later one of the same name.
#[derive(Debug)]
pub struct MissingRecord {
    common: PathBuf,
    path: PathBuf,
    admin: PathBuf,
    made: Made,
}

impl MissingRecord {
    /// The record of the worktree at `path`, if it can be found and read.
    /// `common` is the repository's Git directory.
    pub fn find(common: &Path, path: &Path) -> Option<Self> {
        let admin = crate::workspace_model::registered_linked_worktree(common, path)?;
        let made = Made::of(&fs::symlink_metadata(&admin).ok()?);
        Some(Self {
            common: common.to_owned(),
            path: path.to_owned(),
            admin,
            made,
        })
    }

    pub fn common(&self) -> &Path {
        &self.common
    }

    pub fn admin(&self) -> &Path {
        &self.admin
    }

    /// Whether this very record is where Git has it.
    pub fn is_there(&self) -> bool {
        matches!(look(&self.admin), Ok(Some(found)) if Made::of(&found) == self.made)
    }

    /// Removes the record. The caller has checked what it holds.
    ///
    /// # Errors
    ///
    /// Returns why it isn't removed, and where it is if not in its place.
    pub fn forget(&self) -> Result<(), String> {
        let place = self.path.display();
        let kept = |error: &dyn std::fmt::Display| {
            format!("Git's record of the worktree at {place} was kept: {error}")
        };
        if !is_free(&self.path) {
            return Err(kept(&BACK));
        }
        match look(&self.admin) {
            Ok(None) => return Err(self.gone()),
            Err(error) => return Err(kept(&error)),
            // The name could have gone to another worktree in between.
            Ok(Some(_))
                if !self.is_there()
                    || !crate::workspace_model::names_checkout(&self.admin, &self.path) =>
            {
                return Err(kept(&"it changed"));
            }
            Ok(Some(_)) => {}
        }
        let mut taken = Taken::begin(self).map_err(|error| kept(&error))?;
        let stored = taken.stored();
        if let Err((error, whereabouts)) = carry(&self.admin, &stored) {
            if whereabouts == Whereabouts::Kept {
                return Err(kept(&error));
            }
            if !is_unanswered(&error) && is_free(&self.admin) && is_free(&stored) {
                return Err(self.gone());
            }
            taken.leave();
            return Err(format!(
                "It isn't certain whether Git's record of the worktree at {place} was taken away: {error}. If it isn't {}, it is {}. cagents looks again in a few minutes and puts it back.",
                self.admin.display(),
                stored.display()
            ));
        }
        // From here on, only the note leads to it.
        taken.keep = true;
        // A folder that comes back finds either its whole record or none.
        let refused = match look(&stored) {
            Ok(Some(found)) if Made::of(&found) != self.made => Some("it changed".to_owned()),
            Ok(Some(_)) if !is_free(&stored.join("locked")) => {
                Some("it has been locked".to_owned())
            }
            Ok(Some(_)) if !is_free(&self.path) => Some(BACK.to_owned()),
            Ok(Some(_)) => taken.decide().err().map(|error| error.to_string()),
            Ok(None) => Some("it can't be found again".to_owned()),
            Err(error) => Some(error.to_string()),
        };
        if let Some(reason) = refused {
            return Err(match taken.put_back(&reason) {
                Ok(()) => kept(&reason),
                Err(told) => told,
            });
        }
        match remove_tree(&stored) {
            Ok(()) => taken.keep = false,
            Err(error) => {
                leave(taken.id);
                tracing::warn!(path = %stored.display(), %error, "the rest of Git's record of a missing worktree is left; the daemon tries again later");
            }
        }
        Ok(())
    }

    /// What to say of a record that isn't there any more.
    fn gone(&self) -> String {
        let place = self.path.display();
        if look(&self.common).is_ok_and(|found| found.is_some()) {
            format!(
                "Git's record of the worktree at {place} is already gone: something else removed it."
            )
        } else {
            format!(
                "Git's record of the worktree at {place} can't be looked at, as the repository at {} can't be found.",
                self.common.display()
            )
        }
    }
}

/// What a note says of the record taken away under its name.
#[derive(Debug, Serialize, Deserialize)]
struct Note {
    version: u32,
    /// Where the worktree was, in bytes, as a path need not be text.
    path: Vec<u8>,
    /// Where Git's record of it belongs.
    admin: Vec<u8>,
}

/// A record on its way out. Dropping it deletes the note, unless `keep` says
/// that only the note leads to the record.
pub(super) struct Taken {
    pub(super) id: uuid::Uuid,
    note: Note,
    /// Open and locked for as long as this goes on.
    file: File,
    /// Where the note without its decision ends.
    undecided: u64,
    common: PathBuf,
    pub(super) keep: bool,
}

impl Taken {
    pub(super) fn begin(record: &MissingRecord) -> io::Result<Self> {
        let note = Note {
            version: VERSION,
            path: record.path.as_os_str().as_bytes().to_vec(),
            admin: record.admin.as_os_str().as_bytes().to_vec(),
        };
        let mut line = serde_json::to_vec(&note)?;
        line.push(b'\n');
        let id = uuid::Uuid::new_v4();
        let file = publish(&record.common, id, &format!("{id}{NOTE}"), &line, false)?;
        let taken = Self {
            id,
            note,
            file,
            undecided: line.len() as u64,
            common: record.common.clone(),
            keep: false,
        };
        sync_directory(&Root::open(&records(&record.common))?)?;
        Ok(taken)
    }

    /// Where the record is until it is deleted.
    pub(super) fn stored(&self) -> PathBuf {
        records(&self.common).join(format!("{}{ADMIN}", self.id))
    }

    fn path(&self) -> &Path {
        Path::new(OsStr::from_bytes(&self.note.path))
    }

    fn admin(&self) -> &Path {
        Path::new(OsStr::from_bytes(&self.note.admin))
    }

    /// Lets the daemon end this later.
    fn leave(&mut self) {
        self.keep = true;
        leave(self.id);
    }

    /// Decides that the record goes, once what was saved of it would outlast
    /// a power loss.
    pub(super) fn decide(&mut self) -> io::Result<()> {
        sync_file_system(&self.common)?;
        self.file.seek(io::SeekFrom::Start(self.undecided))?;
        self.file.write_all(DECIDED)?;
        synced(self.file.sync_all())
    }

    /// Puts the record back, after `reason` kept it from being deleted.
    ///
    /// # Errors
    ///
    /// Returns what to say where that failed.
    pub(super) fn put_back(&mut self, reason: &str) -> Result<(), String> {
        // It may be decided in part. Were that left, the record could go.
        let undecided = self
            .file
            .set_len(self.undecided)
            .and_then(|()| synced(self.file.sync_all()));
        let Err(error) = self.return_record() else {
            self.keep = false;
            return Ok(());
        };
        let (stored, admin) = (self.stored(), self.admin().to_owned());
        let (stored, admin) = (stored.display(), admin.display());
        let place = self.path().display();
        let certain = !is_unanswered(&error) && !is_free(&self.stored());
        let told = if certain {
            format!(
                "Git's record of the worktree at {place} couldn't be removed, as {reason}, nor put back: {error}. Move {stored} to {admin}"
            )
        } else {
            format!(
                "Git's record of the worktree at {place} couldn't be removed, as {reason}. It isn't certain whether it was put back: {error}. If it isn't {admin}, it is {stored}"
            )
        };
        if let Err(error) = undecided {
            tracing::warn!(%error, "the note on a missing worktree's record couldn't be changed");
            self.keep = false;
        } else {
            self.leave();
        }
        Err(told)
    }

    /// Whatever has come to be at its place stays, and so does the record of
    /// a later worktree at the same path. A worktree of the same name that Git
    /// is only beginning to make is an empty directory for a moment.
    fn return_record(&self) -> io::Result<()> {
        let admin = self.admin();
        if !is_free(admin) {
            return Err(io::Error::other(format!(
                "something else is at {}",
                admin.display()
            )));
        }
        if crate::workspace_model::registered_linked_worktree(&self.common, self.path()).is_some() {
            return Err(io::Error::other("Git has a later one for the same path"));
        }
        let worktrees = admin
            .parent()
            .ok_or_else(|| io::Error::other("it belongs nowhere"))?;
        // Git deletes this with the last one in it.
        if let Err(error) = fs::create_dir(worktrees)
            && error.kind() != io::ErrorKind::AlreadyExists
        {
            return Err(error);
        }
        carry_back(&self.stored(), admin).map_err(|(error, _)| error)?;
        sync_directory(&Root::open(worktrees)?)
    }
}

impl Drop for Taken {
    fn drop(&mut self) {
        if self.keep {
            return;
        }
        let path = records(&self.common).join(format!("{}{NOTE}", self.id));
        if let Err(error) = fs::remove_file(&path) {
            tracing::warn!(path = %path.display(), %error, "the note on a missing worktree's record was kept");
        }
    }
}

/// Moves the directory `from`, with an error that comes with where it is then.
pub(super) fn carry(from: &Path, to: &Path) -> Result<(), (io::Error, Whereabouts)> {
    carry_by(from, to, || fs::rename(from, to))
}

/// [`carry`], replacing nothing. A plain rename would replace the empty
/// directory with which Git begins to make a worktree.
pub(super) fn carry_back(from: &Path, to: &Path) -> Result<(), (io::Error, Whereabouts)> {
    carry_by(from, to, || {
        let ((source, name), (target, new_name)) = (place(from)?, place(to)?);
        match fs_safety::rename_new_between(&source, &name, &target, &new_name) {
            // Git takes a name by making a directory of it. While this one is
            // there, it uses another.
            Err(error) if error.lacks_exclusive_rename() => {
                fs::create_dir(to)?;
                fs::rename(from, to).inspect_err(|_| {
                    let _ = fs::remove_dir(to);
                })
            }
            renamed => renamed.map_err(io::Error::other),
        }
    })
}

fn carry_by(
    from: &Path,
    to: &Path,
    rename: impl FnOnce() -> io::Result<()>,
) -> Result<(), (io::Error, Whereabouts)> {
    let made = |place: &Path| look(place).map(|found| found.as_ref().map(Made::of));
    let before = made(from).ok().flatten();
    let Err(error) = rename() else {
        return Ok(());
    };
    // Over a network, the answer alone can get lost.
    let there = |place| {
        let now = made(place).ok()?;
        before.as_ref().map(|before| now.as_ref() == Some(before))
    };
    match whereabouts(there(from), there(to)) {
        Whereabouts::Moved => Ok(()),
        // The looks may show what this computer remembers from before.
        Whereabouts::Kept if is_unanswered(&error) => Err((error, Whereabouts::Unknown)),
        whereabouts => Err((error, whereabouts)),
    }
}

/// Ends the removal of a record that a stopped daemon left. Until it was
/// decided nothing is deleted: the record goes back, whether or not the folder
/// is there, and whoever wants it gone asks again.
pub(super) fn resume(common: &Path, id: uuid::Uuid) -> io::Result<()> {
    let name = records(common).join(format!("{id}{NOTE}"));
    let Some((file, text)) = open_left(&name)? else {
        return Ok(());
    };
    let (line, decision) = split(&text)?;
    let note: Note = serde_json::from_slice(line)?;
    ensure_version(note.version)?;
    let mut taken = Taken {
        id,
        note,
        file,
        undecided: line.len() as u64 + 1,
        common: common.to_owned(),
        keep: true,
    };
    let stored = taken.stored();
    // Nothing was taken yet, or all of it is over.
    if look(&stored)?.is_none() {
        taken.keep = false;
        return Ok(());
    }
    let place = taken.path().display().to_string();
    let left = |reason: &dyn std::fmt::Display| {
        io::Error::other(format!(
            "Git's record of the worktree at {place} is in {}: {reason}",
            stored.display()
        ))
    };
    if decision == DECIDED {
        // Some of it may be gone, so it can't go back.
        if !is_free(taken.path()) {
            return Err(left(&BACK));
        }
        remove_tree(&stored)?;
    } else {
        taken.return_record().map_err(|error| left(&error))?;
        tracing::info!(path = %place, "put back Git's record of a missing worktree, whose removal was interrupted");
    }
    taken.keep = false;
    Ok(())
}
