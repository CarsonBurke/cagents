//! What a save leaves when the app stops in the middle of it, found again at
//! the next start.
//!
//! Before any text goes into its private folder, a save writes down which
//! folder that is and which two versions of the file are at stake. The record
//! lies with the process's copies of unsaved text, under the same lock, so one
//! whose process is gone is of a save nobody will finish. It goes when the
//! folder does.
//!
//! The next start removes such a folder only when nothing in it can be missed.
//! It must be the recorded folder and hold nothing but the recorded names, and
//! the saved file must hold the new version, whole. Then the old version, or
//! another copy of the new one, goes. While the file still holds the old
//! version, only a copy of that goes: the new text was never saved, and may be
//! nowhere else. Anything else stays as it is, and the person is told where.
use super::*;
use crate::editor::unsaved;

/// Another version, or another shape, is read as damaged and left alone.
const FORMAT: u32 = 1;

/// The name the two steps without an exchange move the original to.
pub(super) const PREVIOUS: &str = "previous";

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    format: u32,
    /// A home shared over the network has other computers' records too.
    machine: String,
    /// The saved file, by a path without links.
    file: OsString,
    /// The save's private folder, by a path without links.
    holding: OsString,
    /// The device and inode of that folder, and of the one it is in.
    holding_identity: (u64, u64),
    above_identity: (u64, u64),
    /// The name the new text was prepared under.
    temporary: OsString,
    old: String,
    new: String,
}

fn identity(metadata: &fs::Metadata) -> (u64, u64) {
    (metadata.dev(), metadata.ino())
}

fn machine() -> Option<String> {
    let id = crate::mobile::machine_id()?;
    Some(blake3::hash(id.as_bytes()).to_hex().to_string())
}

/// Where `directory` is, by a path without links that leads to it now.
fn canonical(directory: &Root) -> io::Result<PathBuf> {
    let path = directory.path().canonicalize()?;
    if identity(&path.symlink_metadata()?) != identity(&directory.metadata()?) {
        return Err(io::Error::other("the folder is no longer at its path"));
    }
    Ok(path)
}

/// Opens the folder at an absolute `path`, following no link anywhere in it.
fn open_folder(path: &Path) -> Result<Root, FileIoError> {
    let top = Root::open_local(Path::new("/")).map_err(io_error)?;
    let below = path.strip_prefix("/").map_err(io_error)?;
    if below.as_os_str().is_empty() {
        return Ok(top);
    }
    fs_safety::open_directory_beneath(&top, below).map_err(resolve_error)
}

/// The version of the regular file `name` is in `directory`.
fn version_of(directory: &Root, name: &Path) -> Result<(File, SaveBaseline), FileIoError> {
    let listed = fs_safety::metadata_beneath(directory, name).map_err(resolve_error)?;
    if !listed.is_file() {
        return Err(io_error(format!("{} is not a file", name.display())));
    }
    let file = fs_safety::open_beneath(directory, name).map_err(resolve_error)?;
    let version = SaveBaseline::capture(&file, None)?;
    version.ensure_initial(&listed)?;
    Ok((file, version))
}

/// Refuses unless `name` in `directory` is still exactly `version`.
fn ensure_unchanged(
    directory: &Root,
    name: &Path,
    version: &SaveBaseline,
) -> Result<(), FileIoError> {
    version.ensure_initial(&fs_safety::metadata_beneath(directory, name).map_err(resolve_error)?)
}

impl Record {
    fn encode(&self) -> io::Result<Vec<u8>> {
        let body = serde_json::to_vec(self)?;
        let mut bytes = format!("{}\n", blake3::hash(&body).to_hex()).into_bytes();
        bytes.extend(body);
        Ok(bytes)
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
        let end = bytes.iter().position(|byte| *byte == b'\n')?;
        let body = &bytes[end + 1..];
        if blake3::hash(body).to_hex().as_bytes() != &bytes[..end] {
            return None;
        }
        serde_json::from_slice::<Self>(body)
            .ok()
            .filter(|record| record.format == FORMAT)
    }

    /// Removes the folder if nothing in it can be missed, or says why it
    /// stays. A stop at any point leaves what the next start can go on from:
    /// each file goes on its own, then the empty folder, then the record.
    fn clear(&self) -> Result<(), FileIoError> {
        let path = Path::new(&self.holding);
        let (Some(above), Some(name)) = (path.parent(), path.file_name()) else {
            return Err(io_error("its path names no folder"));
        };
        let above = open_folder(above)?;
        if identity(&above.metadata().map_err(io_error)?) != self.above_identity {
            return Err(io_error("another folder is where it was"));
        }
        let holding = match fs_safety::open_directory_beneath(&above, Path::new(name)) {
            // The save, the person or an earlier start removed it.
            Err(error) if error.is_not_found() => return Ok(()),
            opened => opened.map_err(resolve_error)?,
        };
        let metadata = holding.metadata().map_err(io_error)?;
        if identity(&metadata) != self.holding_identity {
            return Err(io_error("it is another folder"));
        }
        fs_safety::verify_recovery_directory_private(&holding, &metadata).map_err(io_error)?;
        let recorded = [self.temporary.as_os_str(), OsStr::new(PREVIOUS)];
        let (names, more) =
            fs_safety::first_entries_within(&holding, recorded.len()).map_err(resolve_error)?;
        if more
            || names
                .iter()
                .any(|name| !recorded.contains(&name.as_os_str()))
        {
            return Err(io_error("it holds something the save did not put there"));
        }
        if !names.is_empty() {
            self.remove_versions(&holding, &names)?;
        }
        // Refused if anything arrived in it since.
        fs_safety::remove_directory_within(&above, name).map_err(resolve_error)?;
        if let Err(error) = fs_safety::sync_directory(&above) {
            tracing::warn!(%error, "could not confirm the removal of an interrupted save's folder");
        }
        Ok(())
    }

    /// Removes `names` from the folder if the saved file makes up for each.
    fn remove_versions(&self, holding: &Root, names: &[OsString]) -> Result<(), FileIoError> {
        let path = Path::new(&self.file);
        let (Some(folder), Some(file)) = (path.parent(), path.file_name()) else {
            return Err(io_error("the saved file has no name"));
        };
        let (folder, file) = (open_folder(folder)?, Path::new(file));
        let (saved, saved_version) = version_of(&folder, file)?;
        let held = saved_version.hash.to_hex();
        let saved_new = held.as_str() == self.new;
        if !saved_new && held.as_str() != self.old {
            return Err(io_error("the saved file holds another version"));
        }
        let mut versions = Vec::new();
        for name in names {
            let name = Path::new(name);
            let (_, version) = version_of(holding, name)?;
            let hash = version.hash.to_hex();
            if hash.as_str() != self.old && !(saved_new && hash.as_str() == self.new) {
                return Err(io_error("it holds a version the saved file does not"));
            }
            versions.push((name, version));
        }
        // Before the others go, so that a power cut can't leave none.
        saved.sync_all().map_err(io_error)?;
        fs_safety::sync_directory(&folder).map_err(io_error)?;
        ensure_unchanged(&folder, file, &saved_version)?;
        for (name, version) in &versions {
            ensure_unchanged(holding, name, version)?;
            fs_safety::unlink_within(holding, name.as_os_str()).map_err(resolve_error)?;
        }
        Ok(())
    }
}

/// The record of a save under way.
pub(super) struct SaveRecord(PathBuf);

impl SaveRecord {
    /// Writes down that `name` in `folder` is being saved through `holding`.
    /// A save goes on without a record where none can be kept: a stop then
    /// leaves a folder nobody looks for, which is no reason not to save.
    pub(super) fn keep(
        holding: &Holding,
        folder: &Root,
        name: &Path,
        temporary: &OsStr,
        old: blake3::Hash,
        new: blake3::Hash,
    ) -> Option<Self> {
        let kept = unsaved::keep_record(|| {
            let above = holding.context.placement().directory();
            let private = holding
                .root()
                .path()
                .file_name()
                .ok_or_else(|| io::Error::other("the private folder has no name"))?;
            let named =
                fs_safety::metadata_beneath(above, Path::new(private)).map_err(io::Error::other)?;
            let holding_identity = identity(&holding.root().metadata()?);
            if identity(&named) != holding_identity {
                return Err(io::Error::other("the private folder is not at its name"));
            }
            Record {
                format: FORMAT,
                machine: machine()
                    .ok_or_else(|| io::Error::other("this computer has no identity"))?,
                file: canonical(folder)?.join(name).into_os_string(),
                holding: canonical(above)?.join(private).into_os_string(),
                holding_identity,
                above_identity: identity(&above.metadata()?),
                temporary: temporary.to_owned(),
                old: old.to_hex().to_string(),
                new: new.to_hex().to_string(),
            }
            .encode()
        });
        kept.unwrap_or_else(|error| {
            tracing::warn!(%error, "could not keep a record of a save");
            None
        })
        .map(Self)
    }

    /// Forgets the save, whose folder is gone.
    pub(super) fn forget(self) {
        forget(&self.0);
    }
}

fn forget(record: &Path) {
    if let Err(error) = fs::remove_file(record)
        && error.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!(%error, "could not remove the record of a save");
    }
}

/// Clears up after the saves in `records`, whose processes are gone, and
/// answers what to tell the person about those it can't.
pub(in crate::editor) fn settle(records: &[PathBuf]) -> Vec<String> {
    records
        .iter()
        .filter_map(|record| settle_one(record))
        .collect()
}

fn settle_one(path: &Path) -> Option<String> {
    let mut file = File::options().read(true).write(true).open(path).ok()?;
    // Another window may be starting too.
    file.try_lock().ok()?;
    let told = settle_held(path, &mut file);
    // A program started meanwhile holds the file open until it runs, so
    // closing it alone could leave it locked.
    let _ = file.unlock();
    told
}

fn settle_held(path: &Path, file: &mut File) -> Option<String> {
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    let Some(record) = Record::decode(&bytes) else {
        tracing::warn!("the record of an interrupted save can't be read");
        return None;
    };
    if machine().as_ref() != Some(&record.machine) {
        return None;
    }
    let Err(reason) = record.clear() else {
        forget(path);
        return None;
    };
    tracing::warn!(%reason, "kept what an interrupted save left");
    let holding = Path::new(&record.holding);
    // It may be on a disk that isn't there now.
    holding.symlink_metadata().ok()?;
    Some(format!(
        "{} was being saved when the app stopped. An older version of it, or text that wasn't saved, may be in {}. Take what you need from there, then delete that folder.",
        crate::ui_controls::display_path(Path::new(&record.file)),
        crate::ui_controls::display_path(holding),
    ))
}

/// Leaves a save of `file` that stopped, whose folder holds a version nothing
/// recorded, for a start with its copies under `directory` to find. Answers
/// that folder.
#[cfg(any(test, feature = "test-support"))]
pub fn leave_for_test(directory: &Path, file: &Path) -> PathBuf {
    use std::os::unix::fs::DirBuilderExt;
    let above = file.parent().unwrap().canonicalize().unwrap();
    let holding = above.join(".cagents-save-test");
    fs::DirBuilder::new().mode(0o700).create(&holding).unwrap();
    fs::write(holding.join(PREVIOUS), "another version").unwrap();
    let identity = |path: &Path| identity(&path.symlink_metadata().unwrap());
    let record = Record {
        format: FORMAT,
        machine: machine().unwrap(),
        file: above.join(file.file_name().unwrap()).into_os_string(),
        holding: holding.clone().into_os_string(),
        holding_identity: identity(&holding),
        above_identity: identity(&above),
        temporary: "temporary".into(),
        old: blake3::hash(b"old").to_hex().to_string(),
        new: blake3::hash(b"new").to_hex().to_string(),
    };
    unsaved::leave_record_for_test(directory, &record.encode().unwrap());
    holding
}

#[cfg(all(test, target_os = "linux"))]
mod tests;
