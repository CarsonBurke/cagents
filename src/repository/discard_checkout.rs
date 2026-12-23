use super::*;
use std::os::unix::{
    ffi::OsStrExt,
    fs::{MetadataExt, OpenOptionsExt},
};

#[cfg(target_os = "macos")]
mod darwin;

pub fn check_checkout_location(root: &fs_safety::Root) -> Result<(), ValidationError> {
    let held = root.metadata().map_err(discard_io)?;
    if fs::symlink_metadata(root.path())
        .is_ok_and(|named| (named.dev(), named.ino()) == (held.dev(), held.ino()))
    {
        return Ok(());
    }
    Err(ValidationError::Io(format!(
        "{} moved or was replaced; select the checkout again",
        root.path().display()
    )))
}

fn discard_io(error: impl fmt::Display) -> ValidationError {
    ValidationError::Io(error.to_string())
}

type LocatorVersion = (u64, u64, u64, i64, i64, i64, i64);

#[derive(Clone)]
struct AdminLocator {
    version: LocatorVersion,
    target: PathBuf,
    linked_file: Option<(Arc<fs::File>, LocatorVersion)>,
}

impl AdminLocator {
    fn matches(
        &self,
        root: &fs_safety::Root,
        name: &Path,
        expected: &fs_safety::Root,
    ) -> Result<bool, ValidationError> {
        if locator_version(root, name)? != Some(self.version) {
            return Ok(false);
        }
        if let Some((file, version)) = &self.linked_file
            && (GitFileLock::version(&file.metadata().map_err(discard_io)?) != *version
                || GitFileLock::version(
                    &fs::metadata(admin_target(root, name)?).map_err(discard_io)?,
                ) != *version)
        {
            return Ok(false);
        }
        // A locator can keep the same bytes while a link in its target
        // changes. Check where the spelling actually leads.
        let reached = fs::metadata(admin_target(root, &self.target)?).map_err(discard_io)?;
        let held = expected.metadata().map_err(discard_io)?;
        Ok((reached.dev(), reached.ino()) == (held.dev(), held.ino()))
    }
}

/// Git places index.lock beside the target of an index symlink. Retain that
/// directory and the exact name, since hard links can share an inode but take
/// different locks.
struct IndexLink {
    version: LocatorVersion,
    parent: fs_safety::Root,
    name: OsString,
}

impl IndexLink {
    fn open(admin: &fs_safety::Root) -> Result<Option<Arc<Self>>, ValidationError> {
        let index = Path::new("index");
        let metadata = match fs_safety::metadata_beneath(admin, index) {
            Ok(metadata) if metadata.file_type().is_symlink() => metadata,
            Ok(_) => return Ok(None),
            Err(error) if error.is_not_found() => return Ok(None),
            Err(error) => return Err(discard_io(error)),
        };
        let target = index_link_target(admin)?;
        let parent = fs_safety::Root::open(target.parent().expect("a resolved index has a parent"))
            .map_err(discard_io)?;
        let name = target
            .file_name()
            .expect("a resolved index has a name")
            .to_owned();
        Ok(Some(Arc::new(Self {
            version: GitFileLock::version(&metadata),
            parent,
            name,
        })))
    }

    fn check(&self, admin: &fs_safety::Root) -> Result<(), ValidationError> {
        check_checkout_location(&self.parent)?;
        if locator_version(admin, Path::new("index"))? != Some(self.version)
            || index_link_target(admin)? != self.parent.path().join(&self.name)
        {
            return Err(discard_io(
                "the checkout's index link changed during discard",
            ));
        }
        Ok(())
    }
}

fn index_link_target(admin: &fs_safety::Root) -> Result<PathBuf, ValidationError> {
    let mut path = admin_target(admin, Path::new("index"))?.into_owned();
    // Git's lock resolver follows at most five final-component links. A
    // longer chain can make Git's read and lock resolve to different names.
    for _ in 0..5 {
        match fs::read_link(&path) {
            Ok(link) => path.set_file_name(link),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::InvalidInput | io::ErrorKind::NotFound
                ) =>
            {
                break;
            }
            Err(error) => return Err(discard_io(error)),
        }
    }
    // Git appends ".lock" to the literal spelling, before any path
    // normalization. A dangling directory spelling has no index basename.
    let name = path
        .as_os_str()
        .as_bytes()
        .rsplit(|byte| *byte == b'/')
        .next()
        .unwrap_or_default();
    if matches!(name, b"" | b"." | b"..") {
        return Err(discard_io("the Git index link ends at a directory path"));
    }
    match fs::symlink_metadata(&path) {
        Ok(metadata) if !metadata.is_file() => {
            return Err(discard_io(
                "the Git index link does not resolve to a regular file within Git's lock depth",
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(discard_io(error)),
    }
    let parent = path
        .parent()
        .ok_or_else(|| discard_io("Git index link has no parent"))?;
    Ok(parent
        .canonicalize()
        .map_err(discard_io)?
        .join(OsStr::from_bytes(name)))
}

/// Keep Git's worktree, its per-worktree administrative directory, and the
/// common repository separate. A linked checkout shares only the last one.
pub struct DiscardCheckout {
    pub(super) root: fs_safety::Root,
    admin: fs_safety::Root,
    common: fs_safety::Root,
    gitfile: Option<AdminLocator>,
    commondir: Option<AdminLocator>,
    index_link: Option<Arc<IndexLink>>,
}

impl DiscardCheckout {
    pub fn root(&self) -> &fs_safety::Root {
        &self.root
    }

    /// The checkout's own Git directory: `.git`, or a linked worktree's
    /// folder in the main repository.
    pub fn admin(&self) -> &fs_safety::Root {
        &self.admin
    }

    /// Protects the retained checkout until the caller has finished the
    /// discard. The named and retained checkout must still agree.
    pub fn protect(&self) -> Result<Option<crate::worktree_cleanup::Protection>, ValidationError> {
        let protection = crate::worktree_cleanup::protect(self.root.path())
            .map_err(|error| ValidationError::Io(error.to_string()))?;
        if let Some(protection) = &protection
            && !protection
                .protects_root(&self.root)
                .map_err(|error| ValidationError::Io(error.to_string()))?
        {
            return Err(ValidationError::Io(
                "the checkout changed during discard".into(),
            ));
        }
        Ok(protection)
    }

    pub fn open(path: &Path, selected: Option<&fs_safety::Root>) -> Result<Self, ValidationError> {
        let root = match selected {
            Some(root) => root.try_clone(),
            None => path
                .canonicalize()
                .and_then(|path| fs_safety::Root::open(&path)),
        }
        .map_err(|error| discard_io(format!("{}: {error}", path.display())))?;
        check_checkout_location(&root)?;
        let locator = Path::new(".git");
        let metadata = fs_safety::metadata_beneath(&root, locator).map_err(discard_io)?;
        let (admin, gitfile) = if metadata.is_dir() {
            let directory =
                fs_safety::open_directory_beneath(&root, locator).map_err(discard_io)?;
            let held = directory.metadata().map_err(discard_io)?;
            if (held.dev(), held.ino()) != (metadata.dev(), metadata.ino()) {
                return Err(discard_io("the checkout's .git directory was replaced"));
            }
            (directory, None)
        } else {
            let locator = if metadata.file_type().is_symlink()
                && fs::metadata(admin_target(&root, locator)?)
                    .map_err(discard_io)?
                    .is_dir()
            {
                AdminLocator {
                    version: GitFileLock::version(&metadata),
                    target: fs_safety::read_link_beneath(&root, locator).map_err(discard_io)?,
                    linked_file: None,
                }
            } else {
                read_admin_locator(&root, locator, &metadata, b"gitdir: ")?
            };
            let directory = open_admin_directory(&root, &locator.target)?;
            (directory, Some(locator))
        };
        let locator = Path::new("commondir");
        let (common, commondir) = match fs_safety::metadata_beneath(&admin, locator) {
            Ok(metadata) => {
                let locator = read_admin_locator(&admin, locator, &metadata, b"")?;
                let directory = open_admin_directory(&admin, &locator.target)?;
                (directory, Some(locator))
            }
            Err(error) if error.is_not_found() => (admin.try_clone().map_err(discard_io)?, None),
            Err(error) => return Err(discard_io(error)),
        };
        let index_link = IndexLink::open(&admin)?;
        let checkout = Self {
            root,
            admin,
            common,
            gitfile,
            commondir,
            index_link,
        };
        checkout.check_locations()?;
        Ok(checkout)
    }

    fn in_worktree<E: ProcessExecutor>(
        service: &RepositoryService<E>,
        root: &fs_safety::Root,
    ) -> Result<CommandSpec, ValidationError> {
        let executable =
            complete_inventory::resolved_git_executable(&service.git).map_err(discard_io)?;
        let mut command = service.git_options(None, true);
        command.program = executable;
        command
            .cwd_held(Arc::new(root.retained_directory().map_err(discard_io)?))
            .map_err(discard_io)
    }

    /// Implicit discovery enforces Git's ownership check and safe.directory
    /// exceptions. Explicit GIT_DIR commands skip that check. Validate after
    /// opening the directories, then recheck the locators before using them.
    pub fn validate_repository<E: ProcessExecutor>(
        &self,
        service: &RepositoryService<E>,
        cancellation: &CancellationToken,
    ) -> Result<(), RepositoryError> {
        let command = read_options(Self::in_worktree(service, &self.root)?).args([
            "rev-parse",
            "--is-inside-work-tree",
            "--show-prefix",
        ]);
        let output = service.run_checked(&command, cancellation)?;
        if output.stdout != b"true\n\n" {
            return Err(
                ValidationError::InvalidWorktree(self.root.path().display().to_string()).into(),
            );
        }
        self.check_locations()?;
        Ok(())
    }

    pub fn check_locations(&self) -> Result<(), ValidationError> {
        check_checkout_location(&self.root)?;
        self.check_admin_locations()?;
        self.check_locators()
    }

    pub fn check_locators(&self) -> Result<(), ValidationError> {
        let git = Path::new(".git");
        let gitfile_matches = if let Some(locator) = &self.gitfile {
            locator.matches(&self.root, git, &self.admin)?
        } else {
            let named = fs_safety::metadata_beneath(&self.root, git).map_err(discard_io)?;
            let held = self.admin.metadata().map_err(discard_io)?;
            (named.dev(), named.ino()) == (held.dev(), held.ino())
        };
        let common = Path::new("commondir");
        let common_matches = if let Some(locator) = &self.commondir {
            locator.matches(&self.admin, common, &self.common)?
        } else {
            locator_version(&self.admin, common)?.is_none()
        };
        if !gitfile_matches || !common_matches {
            return Err(discard_io(
                "the checkout's Git locator changed; select the checkout again",
            ));
        }
        if let Some(link) = &self.index_link {
            link.check(&self.admin)?;
        } else {
            match fs_safety::metadata_beneath(&self.admin, Path::new("index")) {
                Ok(metadata) if metadata.file_type().is_symlink() => {
                    return Err(discard_io(
                        "the checkout's index became a symlink during discard",
                    ));
                }
                Ok(_) => {}
                Err(error) if error.is_not_found() => {}
                Err(error) => return Err(discard_io(error)),
            }
        }
        Ok(())
    }

    pub(super) fn check_admin_locations(&self) -> Result<(), ValidationError> {
        check_checkout_location(&self.admin)?;
        check_checkout_location(&self.common)
    }

    fn git_with_index<E: ProcessExecutor>(
        &self,
        service: &RepositoryService<E>,
        index: &Path,
    ) -> Result<CommandSpec, ValidationError> {
        Ok(Self::in_worktree(service, &self.root)?
            .args(["-c", "checkout.workers=1", "-c", "core.splitIndex=false"])
            .env("GIT_WORK_TREE", ".")
            .env("GIT_INDEX_FILE", index))
    }

    #[cfg(target_os = "linux")]
    pub fn git<E: ProcessExecutor>(
        &self,
        service: &RepositoryService<E>,
        index: &Path,
        _tracked: &[PathSelection],
        _cancellation: &CancellationToken,
    ) -> Result<CommandSpec, RepositoryError> {
        let command = self.git_with_index(service, index)?;
        let command = Self::with_directory(command, "GIT_DIR", &self.admin)?;
        let command = Self::with_directory(command, "GIT_COMMON_DIR", &self.common)?;
        Ok(command)
    }

    #[cfg(target_os = "linux")]
    fn with_directory(
        command: CommandSpec,
        variable: &str,
        root: &fs_safety::Root,
    ) -> Result<CommandSpec, ValidationError> {
        let directory = Arc::new(root.retained_directory().map_err(discard_io)?);
        command
            .env(variable, format!("/proc/self/fd/{}", directory.as_raw_fd()))
            .inherit_file(directory)
            .map_err(discard_io)
    }

    /// Git opens its NUL-delimited pathspec after it has entered the worktree.
    /// The process runner waits for that open and checks the child's actual cwd
    /// before writing the selection. A canonical path that was replaced
    /// between Git's own realpath and chdir therefore receives no selection.
    pub fn restore(
        &self,
        command: CommandSpec,
        scratch: &Path,
        paths: &[RepoPath],
    ) -> Result<CommandSpec, ValidationError> {
        let fifo = scratch.join("pathspec");
        let name = std::ffi::CString::new(fifo.as_os_str().as_bytes()).map_err(discard_io)?;
        // SAFETY: the path is a NUL-terminated name in a private temp directory.
        if unsafe { libc::mkfifo(name.as_ptr(), 0o600) } == -1 {
            return Err(discard_io(io::Error::last_os_error()));
        }

        let selected = Self {
            root: self.root.try_clone().map_err(discard_io)?,
            admin: self.admin.try_clone().map_err(discard_io)?,
            common: self.common.try_clone().map_err(discard_io)?,
            gitfile: self.gitfile.clone(),
            commondir: self.commondir.clone(),
            index_link: self.index_link.clone(),
        };
        let input = crate::process::CheckoutInput::new(fifo.clone(), &self.root, move || {
            selected.check_locators().map_err(io::Error::other)?;
            Ok(())
        })
        .map_err(discard_io)?;
        let mut pathspec = OsString::from("--pathspec-from-file=");
        pathspec.push(fifo);
        Ok(command
            .args([
                "restore",
                "--worktree",
                "--no-recurse-submodules",
                "--pathspec-file-nul",
            ])
            .arg(pathspec)
            .checkout_input(input, pathspec_input(paths)))
    }

    pub fn lock_index(&self) -> Result<GitFileLock, String> {
        self.check_locations().map_err(|error| error.to_string())?;
        if let Some(link) = &self.index_link {
            return GitFileLock::acquire_beneath(&link.parent, &link.name);
        }
        GitFileLock::acquire_beneath(&self.admin, OsStr::new("index"))
    }

    /// Git restore takes its own lock and refreshes stat data even for a
    /// worktree-only restore. Hold the real index.lock throughout the discard
    /// and let Git refresh a private copy, including on Darwin where it cannot
    /// name a retained directory. A checkout without staged entries can have
    /// no index yet.
    pub fn copy_index(&self, destination: &Path) -> Result<(), ValidationError> {
        let (directory, name) = self
            .index_link
            .as_ref()
            .map_or((&self.admin, Path::new("index")), |link| {
                (&link.parent, Path::new(&link.name))
            });
        let mut source = match fs_safety::open_beneath(directory, name) {
            Ok(file) => file,
            Err(error) if error.is_not_found() => return Ok(()),
            Err(error) => return Err(discard_io(error)),
        };
        let metadata = source.metadata().map_err(discard_io)?;
        if !metadata.is_file() {
            return Err(discard_io("the checkout index is not a regular file"));
        }
        let modified = metadata.modified().map_err(discard_io)?;
        let mut destination = fs::File::create_new(destination).map_err(discard_io)?;
        io::copy(&mut source, &mut destination).map_err(discard_io)?;
        // Git compares cached worktree stat data with the index mtime.
        // Advancing it could make a same-size edit look unchanged.
        destination
            .set_times(fs::FileTimes::new().set_modified(modified))
            .map_err(discard_io)?;
        Ok(())
    }
}

fn open_admin_directory(
    root: &fs_safety::Root,
    target: &Path,
) -> Result<fs_safety::Root, ValidationError> {
    let path = admin_target(root, target)?
        .canonicalize()
        .map_err(discard_io)?;
    fs_safety::Root::open(&path).map_err(discard_io)
}

fn admin_target<'a>(
    root: &fs_safety::Root,
    target: &'a Path,
) -> Result<Cow<'a, Path>, ValidationError> {
    if target.is_absolute() {
        return Ok(Cow::Borrowed(target));
    }
    #[cfg(target_os = "linux")]
    let directory = root.process_path();
    #[cfg(target_os = "macos")]
    let directory = fs_safety::descriptor_path(root.descriptor()).map_err(discard_io)?;
    Ok(Cow::Owned(directory.join(target)))
}

fn locator_version(
    root: &fs_safety::Root,
    name: &Path,
) -> Result<Option<LocatorVersion>, ValidationError> {
    match fs_safety::metadata_beneath(root, name) {
        Ok(metadata) => Ok(Some(GitFileLock::version(&metadata))),
        Err(error) if error.is_not_found() => Ok(None),
        Err(error) => Err(discard_io(error)),
    }
}

fn read_admin_locator(
    root: &fs_safety::Root,
    name: &Path,
    metadata: &fs::Metadata,
    prefix: &[u8],
) -> Result<AdminLocator, ValidationError> {
    const LIMIT: u64 = 64 * 1024;
    let linked = metadata.file_type().is_symlink();
    let mut file = if linked {
        fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(admin_target(root, name)?)
            .map_err(discard_io)?
    } else {
        fs_safety::open_beneath(root, name).map_err(discard_io)?
    };
    let opened = file.metadata().map_err(discard_io)?;
    let version = GitFileLock::version(metadata);
    let file_version = GitFileLock::version(&opened);
    if !opened.is_file() || (!linked && file_version != version) {
        return Err(discard_io(format!(
            "Git locator {} changed or is not a regular file",
            root.path().join(name).display()
        )));
    }
    let bytes = fs_safety::read_bounded(&mut file, LIMIT).map_err(discard_io)?;
    let path = bytes.strip_prefix(prefix).map(|mut value| {
        while let Some(rest) = value
            .strip_suffix(b"\n")
            .or_else(|| value.strip_suffix(b"\r"))
        {
            value = rest;
        }
        value
    });
    let Some(path) =
        path.filter(|path| bytes.len() as u64 <= LIMIT && !path.is_empty() && !path.contains(&0))
    else {
        return Err(discard_io(format!(
            "invalid Git locator {}",
            root.path().join(name).display()
        )));
    };
    Ok(AdminLocator {
        version,
        target: bytes_to_path(path),
        linked_file: linked.then(|| (Arc::new(file), file_version)),
    })
}
