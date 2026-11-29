//! Filesystem custody for this instance's managed provider installations.

use std::{
    ffi::OsStr,
    fs::{self, File},
    io::{self, Read},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

#[cfg(feature = "host")]
use std::{
    io::Write,
    os::unix::fs::{PermissionsExt, symlink},
};

use semver::Version;

#[cfg(feature = "host")]
use super::{ProviderInstallMethod, ProviderStatus, ProviderUpdateResult};
use super::{ProviderStorage, PublishedProviderVersion};
use crate::{agent::Provider, instance::OwnedLock, secure_file};

#[cfg(feature = "host")]
const CLAUDE_ENTRY: &[u8] = b"#!/bin/sh\n\
    target=$(/usr/bin/readlink -- \"${0%/*}/.claude-executable\") || exit 1\n\
    DISABLE_UPDATES=1 exec \"$target\" \"$@\"\n";

#[cfg(feature = "host")]
const OMP_ENTRY: &[u8] = b"#!/bin/sh\n\
    target=$(/usr/bin/readlink -- \"${0%/*}/.omp-executable\") || exit 1\n\
    root=\"${target%/versions/*}\"\n\
    version=\"${target##*/}\"\n\
    PI_NATIVES_DIR=\"$root/native-cache/$version\" exec \"$target\" \"$@\"\n";

const OMP_MANAGER: &[u8] = br#"{"manager":"cagents","name":"Cagents"}"#;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Claude,
    Omp,
}

impl Method {
    pub const ALL: [Self; 2] = [Self::Claude, Self::Omp];

    pub fn for_provider(provider: Provider) -> Option<Self> {
        match provider {
            Provider::Claude => Some(Self::Claude),
            Provider::Omp => Some(Self::Omp),
            _ => None,
        }
    }

    pub fn provider(self) -> Provider {
        match self {
            Self::Claude => Provider::Claude,
            Self::Omp => Provider::Omp,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code",
            Self::Omp => "Oh My Pi",
        }
    }

    pub fn parse_version(self, value: &str) -> Result<Version, String> {
        let invalid = || format!("Expected a numbered, stable {} release", self.name());
        let version = Version::parse(value).map_err(|_| invalid())?;
        if value.len() > 64 || !version.pre.is_empty() || !version.build.is_empty() {
            return Err(invalid());
        }
        Ok(version)
    }

    #[cfg(feature = "host")]
    fn entry(self) -> &'static [u8] {
        match self {
            Self::Claude => CLAUDE_ENTRY,
            Self::Omp => OMP_ENTRY,
        }
    }
}

pub struct Install {
    pub root: PathBuf,
    pub method: Method,
}

/// A verified candidate whose stable name has not been created by this check.
#[cfg(feature = "host")]
pub struct Candidate {
    pub path: PathBuf,
    staged: Option<PathBuf>,
    version_directory: bool,
}

#[cfg(feature = "host")]
impl Candidate {
    fn publish(&self) -> io::Result<()> {
        let release = self.path.parent().unwrap();
        if self.version_directory && self.staged.is_some() {
            secure_file::prepare_private_directory(release)?;
        }
        File::open(release.parent().unwrap())?.sync_all()?;
        let directory = File::open(release)?;
        if let Some(staged) = &self.staged {
            // A direct launch or pin can acquire this name as soon as the
            // link exists, even if the selector never comes to point at it.
            fs::hard_link(staged, &self.path)?;
        }
        directory.sync_all()
    }
}

impl Install {
    pub fn discover(method: Method) -> Option<Self> {
        crate::instance::project_dirs().map(|dirs| Self {
            root: dirs
                .data_dir()
                .join("provider-clis")
                .join(method.provider().executable()),
            method,
        })
    }

    fn selection(&self) -> PathBuf {
        self.root.join("bin").join(match self.method {
            Method::Claude => ".claude-executable",
            Method::Omp => ".omp-executable",
        })
    }

    fn versions(&self) -> PathBuf {
        self.root.join("versions")
    }

    pub fn active(&self) -> io::Result<Option<PathBuf>> {
        secure_file::reject_symlink_components(&self.root)?;
        for dir in [self.root.join("bin"), self.versions()] {
            match secure_file::validate_owned_directory(&dir) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(error),
            }
        }
        let target = match fs::read_link(self.selection()) {
            Ok(target) => target,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        self.selected_version(&target).map_err(io::Error::other)?;
        if self.method == Method::Claude {
            secure_file::validate_owned_directory(target.parent().unwrap())?;
        }
        self.validate_manager()?;
        owned_executable(&target)?;
        Ok(Some(target))
    }

    pub fn selected_version(&self, target: &Path) -> Result<Version, String> {
        let version = match self.method {
            Method::Claude if target.file_name() == Some(OsStr::new("claude")) => target.parent(),
            Method::Claude => None,
            // OMP recognizes manager.json two levels above its resolved executable.
            Method::Omp => Some(target),
        };
        let name = version
            .filter(|path| path.parent() == Some(self.versions().as_path()))
            .and_then(Path::file_name)
            .and_then(OsStr::to_str)
            .ok_or_else(|| format!("Invalid managed {} selection", self.method.name()))?;
        let version = self.method.parse_version(name)?;
        if self.version_path(&version) != target {
            return Err(format!("Invalid managed {} selection", self.method.name()));
        }
        Ok(version)
    }

    fn version_path(&self, version: &Version) -> PathBuf {
        let path = self.versions().join(version.to_string());
        match self.method {
            Method::Claude => path.join("claude"),
            Method::Omp => path,
        }
    }

    fn validate_manager(&self) -> io::Result<()> {
        if self.method == Method::Omp {
            let file =
                secure_file::open_existing_private_file_readonly(&self.root.join("manager.json"))?;
            let mut contents = Vec::with_capacity(OMP_MANAGER.len() + 1);
            file.take(OMP_MANAGER.len() as u64 + 1)
                .read_to_end(&mut contents)?;
            if contents != OMP_MANAGER {
                return Err(io::Error::other(
                    "The Oh My Pi installation's manager marker was replaced",
                ));
            }
        }
        Ok(())
    }

    /// Inspect storage without starting the daemon. Cleanup is serialized
    /// with the same lock used by the daemon's updater.
    pub fn inspect(&self, clean: bool) -> io::Result<ProviderStorage> {
        let limit_bytes = storage_limit_bytes()?;
        secure_file::reject_symlink_components(&self.root)?;
        let mut storage = ProviderStorage {
            root: self.root.clone(),
            published: Vec::new(),
            limit_bytes,
            staging_directories: 0,
            removed_staging_directories: 0,
        };
        match secure_file::validate_owned_directory(&self.root) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(storage),
            Err(error) => return Err(error),
        }

        let lock_path = self.root.join("update.lock");
        let lock = if clean {
            Some(self.lock()?)
        } else {
            match secure_file::open_owned_regular_file_readonly(&lock_path) {
                Ok((file, _)) => Some(crate::instance::owned_file_lock(
                    file,
                    libc::LOCK_SH | libc::LOCK_NB,
                )?),
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(error) => return Err(error),
            }
        };
        storage.published = self.published()?;
        if clean {
            storage.removed_staging_directories = self.clean_staging()?;
        }
        storage.staging_directories = self.staging_directories()?.len() as u64;
        if lock.is_none() {
            // A writer that raced the unlocked read needed to create
            // this file before it could change the installation.
            match fs::symlink_metadata(&lock_path) {
                Ok(_) => return Err(io::ErrorKind::WouldBlock.into()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        Ok(storage)
    }

    pub fn lock(&self) -> io::Result<OwnedLock> {
        secure_file::prepare_private_directory(&self.root)?;
        let file = secure_file::open_private_append_file(&self.root.join("update.lock"))?;
        crate::instance::owned_file_lock(file, libc::LOCK_EX | libc::LOCK_NB)
    }

    fn staging_directories(&self) -> io::Result<Vec<PathBuf>> {
        let Some(entries) = read_owned_directory(&self.root)? else {
            return Ok(Vec::new());
        };
        let mut directories = Vec::new();
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            let Some(suffix) = name.as_encoded_bytes().strip_prefix(b".stage-") else {
                continue;
            };
            if suffix.len() != 6 || !suffix.iter().all(u8::is_ascii_alphanumeric) {
                continue;
            }
            let metadata = fs::symlink_metadata(entry.path())?;
            // Legacy stages inherited the umask. The installation root
            // controls who can access them.
            if metadata.is_dir() && metadata.uid() == effective_uid() {
                directories.push(entry.path());
            }
        }
        Ok(directories)
    }

    /// The caller holds the update lock. These names are private to an update
    /// attempt. Removing them does not unlink any stable executable name.
    pub fn clean_staging(&self) -> io::Result<u64> {
        let directories = self.staging_directories()?;
        for directory in &directories {
            fs::remove_dir_all(directory)?;
        }
        if !directories.is_empty() {
            File::open(&self.root)?.sync_all()?;
        }
        Ok(directories.len() as u64)
    }

    pub fn retained(&self, version: &Version) -> io::Result<Option<(PathBuf, u64)>> {
        let versions = self.versions();
        match secure_file::validate_owned_directory(&versions) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        }
        let binary = self.version_path(version);
        if self.method == Method::Claude {
            match secure_file::validate_owned_directory(binary.parent().unwrap()) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(error),
            }
        }
        match owned_executable(&binary) {
            Ok(metadata) => Ok(Some((binary, metadata.len()))),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub fn published(&self) -> io::Result<Vec<PublishedProviderVersion>> {
        let Some(entries) = read_owned_directory(&self.versions())? else {
            return Ok(Vec::new());
        };
        let selected = self.active()?;
        let mut versions = Vec::new();
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            let Some(version) = name
                .to_str()
                .and_then(|name| self.method.parse_version(name).ok())
            else {
                continue;
            };
            // Old daemons could leave an empty version directory if stopped
            // between creating the directory and linking the executable.
            let Some((binary, bytes)) = self.retained(&version)? else {
                continue;
            };
            let entry = PublishedProviderVersion {
                version: version.to_string(),
                bytes,
                selected: selected.as_ref() == Some(&binary),
            };
            versions.push((version, entry));
        }
        versions.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
        Ok(versions.into_iter().map(|(_, version)| version).collect())
    }
}

#[cfg(feature = "host")]
impl Install {
    pub fn launcher(&self) -> PathBuf {
        self.root
            .join("bin")
            .join(self.method.provider().executable())
    }

    pub fn selected(&self, executable: Option<&Path>) -> bool {
        // Compare the entry rather than its resolved target. An alias to a
        // particular version is a pin (even if it happens to be current).
        executable == Some(self.launcher().as_path())
    }

    pub fn stage(&self) -> io::Result<tempfile::TempDir> {
        tempfile::Builder::new()
            .prefix(".stage-")
            .rand_bytes(6)
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(&self.root)
    }

    pub fn prepare_candidate(
        &self,
        version: &Version,
        staged: Option<PathBuf>,
    ) -> io::Result<Candidate> {
        secure_file::prepare_private_directory(&self.versions())?;
        let path = self.version_path(version);
        if let Some(verified) = &staged {
            File::open(verified)?.sync_all()?;
        }
        Ok(Candidate {
            path,
            staged,
            version_directory: self.method == Method::Claude,
        })
    }

    pub fn validate_launcher(&self) -> io::Result<()> {
        let launcher = self.launcher();
        owned_executable(&launcher)?;
        let entry = self.method.entry();
        let mut contents = Vec::with_capacity(entry.len() + 1);
        File::open(launcher)?
            .take(entry.len() as u64 + 1)
            .read_to_end(&mut contents)?;
        if contents != entry {
            return Err(io::Error::other(format!(
                "The managed {} launcher was replaced",
                self.method.name()
            )));
        }
        self.validate_manager()
    }

    fn prepare_manager(&self, stage: &Path) -> io::Result<()> {
        if self.method == Method::Omp {
            match self.validate_manager() {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    let mut marker = tempfile::NamedTempFile::new_in(stage)?;
                    marker.write_all(OMP_MANAGER)?;
                    marker.as_file().sync_all()?;
                    marker.persist_noclobber(self.root.join("manager.json"))?;
                    File::open(&self.root)?.sync_all()?;
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    /// Begin exposing the first installation only after the new link is valid.
    /// Later updates only rename the selector. A new invocation reads a whole
    /// version path and the binaries behind prior invocations stay on disk.
    pub fn activate(&self, stage: &Path, binary: &Candidate) -> io::Result<()> {
        let bin = self.root.join("bin");
        secure_file::prepare_private_directory(&bin)?;
        let launcher = self.launcher();
        let create_launcher = match fs::symlink_metadata(&launcher) {
            Ok(_) => {
                self.validate_launcher()?;
                false
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => true,
            Err(error) => return Err(error),
        };
        self.prepare_manager(stage)?;
        let pending_launcher = stage.join("launcher");
        if create_launcher {
            fs::write(&pending_launcher, self.method.entry())?;
            fs::set_permissions(&pending_launcher, fs::Permissions::from_mode(0o500))?;
            File::open(&pending_launcher)?.sync_all()?;
        }
        let selection = self.selection();
        let pending_link = stage.join("selection");
        let rollback_link = stage.join("previous-selection");
        let previous = match fs::read_link(&selection) {
            Ok(previous) => {
                symlink(previous, &rollback_link)?;
                true
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => return Err(error),
        };
        symlink(&binary.path, &pending_link)?;
        let bin = File::open(bin)?;
        File::open(&self.root)?.sync_all()?;
        File::open(stage)?.sync_all()?;
        binary.publish()?;
        fs::rename(pending_link, &selection)?;

        let mut published_launcher = false;
        let synced = (|| {
            if create_launcher {
                fs::hard_link(pending_launcher, &launcher)?;
                published_launcher = true;
            }
            bin.sync_all()
        })();
        if let Err(error) = synced {
            let rollback = (|| {
                if published_launcher {
                    fs::remove_file(launcher)?;
                }
                if previous {
                    fs::rename(rollback_link, selection)?;
                } else {
                    fs::remove_file(selection)?;
                }
                bin.sync_all()
            })();
            return Err(match rollback {
                Ok(()) => error,
                Err(rollback) => io::Error::other(format!(
                    "Could not activate {} ({error}) or restore the prior selection ({rollback})",
                    self.method.name()
                )),
            });
        }
        Ok(())
    }

    pub fn status(&self, binary: PathBuf) -> ProviderStatus {
        ProviderStatus {
            provider: self.method.provider(),
            executable: Some(self.launcher()),
            resolved_executable: Some(binary),
            version: None,
            install_method: ProviderInstallMethod::CagentsManaged,
            last_checked_at: None,
            last_result: None,
            error: None,
        }
    }

    pub fn history(&self, status: &mut ProviderStatus) -> io::Result<()> {
        let file = match secure_file::open_existing_private_file_readonly(
            &self.root.join("last-check.json"),
        ) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        let history: Check = serde_json::from_reader(file.take(16 * 1024))?;
        status.last_checked_at = history.checked_at;
        status.last_result = history.result;
        if status.error.is_none() {
            status.error = history.detail;
        }
        Ok(())
    }

    pub fn save(&self, status: &ProviderStatus) -> io::Result<()> {
        let check = Check {
            checked_at: status.last_checked_at,
            result: status.last_result,
            detail: status.error.clone(),
        };
        let mut file = tempfile::NamedTempFile::new_in(&self.root)?;
        serde_json::to_writer(&mut file, &check)?;
        file.flush()?;
        file.as_file().sync_all()?;
        file.persist(self.root.join("last-check.json"))?;
        File::open(&self.root)?.sync_all()
    }
}

#[cfg(feature = "host")]
#[derive(serde::Serialize, serde::Deserialize)]
struct Check {
    checked_at: Option<u64>,
    result: Option<ProviderUpdateResult>,
    detail: Option<String>,
}

pub fn storage_limit_bytes() -> io::Result<u64> {
    let path = crate::instance::settings_path()
        .ok_or_else(|| io::Error::other("The settings path is unavailable"))?;
    let limit_mib =
        crate::settings::provider_cli_storage_limit_mib(&path).map_err(io::Error::other)?;
    Ok(u64::from(limit_mib) * 1024 * 1024)
}

fn read_owned_directory(path: &Path) -> io::Result<Option<fs::ReadDir>> {
    secure_file::reject_symlink_components(path)?;
    match secure_file::validate_owned_directory(path) {
        Ok(()) => fs::read_dir(path).map(Some),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn effective_uid() -> u32 {
    // SAFETY: geteuid takes no arguments and has no preconditions.
    unsafe { libc::geteuid() }
}

fn owned_executable(path: &Path) -> io::Result<fs::Metadata> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_file()
        || metadata.uid() != effective_uid()
        || metadata.mode() & 0o777 != 0o500
        || metadata.len() == 0
    {
        return Err(io::Error::other(
            "Expected an owned, read-only managed provider executable",
        ));
    }
    Ok(metadata)
}

#[cfg(all(test, feature = "host"))]
mod tests {
    use super::*;
    use std::process::Command;

    fn staged(stage: &Path, script: &str) -> PathBuf {
        let binary = stage.join("claude");
        fs::write(&binary, script).unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o500)).unwrap();
        binary
    }

    fn prepare(install: &Install, stage: &Path, version: &Version, script: &str) -> Candidate {
        install
            .prepare_candidate(version, Some(staged(stage, script)))
            .unwrap()
    }

    #[test]
    fn interrupted_staging_preserves_launches_and_never_overwrites_a_version() {
        const FIRST: &str = "#!/bin/sh\necho first\n";
        const SECOND: &str = "#!/bin/sh\necho second\n";
        let root = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
        let install = Install {
            root: root.path().join("managed space"),
            method: Method::Claude,
        };
        let lock = install.lock().unwrap();
        assert_eq!(
            install.lock().err().unwrap().kind(),
            io::ErrorKind::WouldBlock
        );
        let stage = install.stage().unwrap();
        let v1 = Version::new(1, 0, 0);
        let v2 = Version::new(2, 0, 0);
        let first = prepare(&install, stage.path(), &v1, FIRST);
        install.activate(stage.path(), &first).unwrap();
        let first = first.path.clone();
        drop(stage);

        let launch = || {
            let output = Command::new(install.launcher()).output().unwrap();
            assert!(output.status.success(), "{output:?}");
            output.stdout
        };
        assert_eq!(launch(), b"first\n");
        let stage = install.stage().unwrap();
        staged(stage.path(), SECOND);
        let abandoned = stage.keep();
        drop(lock);

        let _retry = install.lock().unwrap();
        assert_eq!(install.clean_staging().unwrap(), 1);
        let stage = install.stage().unwrap();
        assert!(!abandoned.exists());
        assert_eq!(install.active().unwrap(), Some(first.clone()));
        assert_eq!(launch(), b"first\n");

        let second = prepare(&install, stage.path(), &v2, SECOND);
        install.activate(stage.path(), &second).unwrap();
        // Publication hard-links the verified file, so a new install attempt
        // needs its own stage and must leave the published inode alone.
        drop(stage);
        let stage = install.stage().unwrap();
        let conflicting = prepare(&install, stage.path(), &v1, SECOND);
        assert_eq!(
            conflicting.publish().unwrap_err().kind(),
            io::ErrorKind::AlreadyExists,
        );
        assert_eq!(launch(), b"second\n");
        assert_eq!(Command::new(first).output().unwrap().stdout, b"first\n");
    }

    #[test]
    fn a_retained_candidate_cannot_come_from_a_linked_version_directory() {
        let root = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
        let install = Install {
            root: root.path().join("managed"),
            method: Method::Claude,
        };
        let _lock = install.lock().unwrap();
        let external = root.path().join("external/1.0.0");
        fs::create_dir_all(&external).unwrap();
        staged(&external, "#!/bin/sh\necho 1.0.0\n");
        symlink(external.parent().unwrap(), install.versions()).unwrap();

        assert!(install.retained(&Version::new(1, 0, 0)).is_err());
        assert!(external.join("claude").exists());
    }

    #[test]
    fn interruption_never_reclaims_a_version_with_a_stable_name() {
        let root = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
        let install = Install {
            root: root.path().join("managed"),
            method: Method::Claude,
        };
        let lock = install.lock().unwrap();
        let stage = install.stage().unwrap();
        let contents = "#!/bin/sh\necho first\n";
        let first = prepare(&install, stage.path(), &Version::new(1, 0, 0), contents);
        install.activate(stage.path(), &first).unwrap();
        drop(stage);

        let stage = install.stage().unwrap();
        fs::write(stage.path().join("selection"), b"blocked").unwrap();
        let version = Version::new(2, 0, 0);
        let candidate = prepare(&install, stage.path(), &version, contents);
        assert!(install.activate(stage.path(), &candidate).is_err());
        assert!(!candidate.path.exists());

        // Stop between making the version addressable and changing selection.
        candidate.publish().unwrap();
        let pin = root.path().join("pinned-claude");
        symlink(&candidate.path, &pin).unwrap();
        let abandoned = stage.keep();
        drop(lock);

        let _retry = install.lock().unwrap();
        assert_eq!(install.clean_staging().unwrap(), 1);
        let stage = install.stage().unwrap();
        assert!(!abandoned.exists());
        assert_eq!(install.active().unwrap(), Some(first.path));
        assert_eq!(Command::new(pin).output().unwrap().stdout, b"first\n");
        assert_eq!(
            install.retained(&version).unwrap().unwrap().0,
            candidate.path
        );
        let retry = install.prepare_candidate(&version, None).unwrap();
        install.activate(stage.path(), &retry).unwrap();
        assert_eq!(install.active().unwrap(), Some(candidate.path));
    }
}
