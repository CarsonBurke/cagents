//! Files discarded in a worktree. Their copies are kept for a week, in a folder
//! above it or in Git's directory for it, but Undo puts them back only into this
//! worktree, and no snapshot holds them.
use std::{collections::BTreeSet, os::unix::ffi::OsStrExt, path::Path};

use cagents_source_control::DiscardedFile;

use super::{DISCARDING, analysis};
use crate::{
    hidden_text::reveal_line, repository::RepositoryService, worktree_deletion::Judgement,
};

/// How many files a sentence names.
const NAMED: usize = 3;
/// How many copies a refusal says the place of.
const LOCATED: usize = 10;

pub(super) struct Discards(Vec<DiscardedFile>);

impl Discards {
    #[cfg(test)]
    pub(super) fn of(files: Vec<DiscardedFile>) -> Self {
        Self(files)
    }

    /// Those of the worktree at `path`, or why it stays: they can't be read.
    pub(super) fn in_worktree(path: &Path) -> Result<Self, String> {
        let repository = RepositoryService::system("git");
        cagents_source_control::Index::new(&repository)
            .discarded_files(path)
            .map(Self)
            .map_err(|error| format!("whether it keeps discarded files can't be read: {error}"))
    }

    /// What it means for the worktree to go, said of "it".
    pub(super) fn lost(&self) -> Option<String> {
        let names = self
            .0
            .iter()
            .map(|file| &file.path)
            .collect::<BTreeSet<_>>();
        let files = match names.len() {
            0 => return None,
            1 => "1 discarded file".to_owned(),
            files => format!("{files} discarded files"),
        };
        let more = names.len().saturating_sub(NAMED);
        let mut named = names
            .into_iter()
            .take(NAMED)
            .map(|path| shown(path.as_path()))
            .collect::<Vec<_>>();
        if more > 0 {
            named.push(format!("{more} more"));
        }
        let last = named.pop().unwrap_or_default();
        let named = if named.is_empty() {
            last
        } else {
            format!("{} and {last}", named.join(", "))
        };
        Some(format!(
            "keeps {files}, {named}, which can't be put back afterwards"
        ))
    }

    /// Where the copies are, each with the file it is of: they have numbers for
    /// names.
    fn copies(&self) -> String {
        let mut copies = self
            .0
            .iter()
            .take(LOCATED)
            .map(|file| format!("{} from {}", shown(file.path.as_path()), shown(&file.copy)))
            .collect::<Vec<_>>();
        let more = self.0.len().saturating_sub(LOCATED);
        if more > 0 {
            copies.push(format!("and {more} more"));
        }
        copies.join(", ")
    }

    /// Makes the `token` of the worktree's content stand for these too.
    pub(super) fn bind(&self, token: &str) -> String {
        if self.0.is_empty() {
            return token.to_owned();
        }
        let mut parts = self
            .0
            .iter()
            .map(|file| file.copy.as_os_str().as_bytes())
            .collect::<Vec<_>>();
        parts.sort_unstable();
        parts.push(token.as_bytes());
        analysis::token(&parts)
    }
}

/// `path` in one line of text, with what wouldn't show in it written out.
fn shown(path: &Path) -> String {
    let path = path.to_string_lossy();
    reveal_line(&path).unwrap_or_else(|| path.into_owned())
}

/// Refuses the worktree at `path` while it keeps discarded files, or while that
/// can't be told.
pub(in crate::host::work) fn ensure_none(path: &Path) -> Result<(), String> {
    match Discards::in_worktree(path)?.lost() {
        Some(lost) => Err(format!("it {lost}")),
        None => Ok(()),
    }
}

/// Says in `judgement`, which is of a plan, what [`ensure_none`] would refuse.
pub(super) fn judge(path: &Path, judgement: &mut Judgement) {
    match Discards::in_worktree(path) {
        Ok(discards) => {
            let lost = discards.lost();
            judgement.copies = lost.is_some().then(|| discards.copies());
            judgement.discarded = lost.map(|lost| format!("it {lost}"));
        }
        Err(error) => judgement.discarded = Some(error),
    }
}

/// [`ensure_none`] for a person at a terminal, with the ways out.
pub(super) fn ensure_none_or_discard(path: &Path) -> Result<(), String> {
    let discards = Discards::in_worktree(path)
        .map_err(|error| format!("Removal is refused: {error}. `--discard` {DISCARDING}"))?;
    let Some(lost) = discards.lost() else {
        return Ok(());
    };
    Err(format!(
        "Removal is refused: it {lost}. To keep any, choose Undo in the window you discarded them \
         in, if it is still open, or copy them: {}. Deleting the worktree in the app asks first \
         and saves its unsaved work, though not these files. `--discard` {DISCARDING}",
        discards.copies()
    ))
}

/// The same for a window from before it could ask about them, which shows this
/// on another computer.
pub(in crate::host) fn ensure_none_for_older_window(path: &Path) -> Result<(), String> {
    const COMMAND: &str = "run `cagents work rm` with `--discard` in a terminal on the device";
    let discards = Discards::in_worktree(path)
        .map_err(|error| format!("{error}. To delete it all the same, {COMMAND}."))?;
    match discards.lost() {
        Some(lost) => Err(format!(
            "it {lost}. To delete it without them, update cagents on the computer you are using, \
             or {COMMAND}."
        )),
        None => Ok(()),
    }
}

/// Leaves one discarded file in Git's directory `admin` for `worktree`, as a
/// discard named `id` does, and returns the store.
#[cfg(test)]
pub(in crate::host) fn leave(admin: &Path, worktree: &Path, id: &str) -> std::path::PathBuf {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    // SAFETY: geteuid has no arguments or memory preconditions.
    let user = unsafe { libc::geteuid() };
    let store = admin.join(format!(".cagents-discard-{user}"));
    let batch = store.join(format!("discard-{id}"));
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&batch)
        .unwrap();
    let checkout = worktree.metadata().unwrap();
    let paths = format!(
        "cagents-discard-v1 {} {}\0{}\0draft\0",
        checkout.dev(),
        checkout.ino(),
        worktree.display()
    );
    std::fs::write(batch.join("original-paths"), paths).unwrap();
    std::fs::write(batch.join("pending"), "").unwrap();
    std::fs::write(batch.join("0"), "unsaved").unwrap();
    store
}
