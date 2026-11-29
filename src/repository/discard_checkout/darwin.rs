use super::*;
use std::{
    ffi::CString,
    io::{BufWriter, Write},
    os::unix::fs::{FileTypeExt, OpenOptionsExt},
};

impl DiscardCheckout {
    pub(in crate::repository) fn git<E: ProcessExecutor>(
        &self,
        service: &RepositoryService<E>,
        index: &Path,
        tracked: bool,
        cancellation: &CancellationToken,
    ) -> Result<CommandSpec, RepositoryError> {
        let scratch = index.parent().expect("the private index has a parent");
        let git = self
            .git_with_index(service, index)?
            .env("GIT_NO_LAZY_FETCH", "1")
            .args(["-c", "core.hooksPath=/dev/null"]);
        let source = self.named_git(git.clone());
        self.check_locations()?;
        let config_read = source.env_remove("GIT_CONFIG").args([
            "config",
            "--null",
            "--show-scope",
            "--list",
            "--includes",
        ]);
        let config = service.run_checked(&config_read, cancellation)?.stdout;
        self.check_locations()?;

        // Darwin cannot give Git a path that traverses a retained directory.
        // Let Git read the restore inputs and refresh the copied index in a
        // private repository. Keep the real worktree as cwd for attributes,
        // checkout filters and literal pathspecs.
        let common = scratch.join("common");
        let admin = if self.commondir.is_some() {
            let admin = scratch.join("admin");
            fs::create_dir(&admin).map_err(discard_io)?;
            fs::write(admin.join("commondir"), b"../common\n").map_err(discard_io)?;
            admin
        } else {
            common.clone()
        };
        fs::create_dir(&common).map_err(discard_io)?;
        let snapshot = Snapshot { cancellation };
        snapshot.head(&self.admin, &admin)?;
        snapshot.file(&self.admin, "info/sparse-checkout".as_ref(), &admin)?;
        fs::create_dir(common.join("refs")).map_err(discard_io)?;
        fs::create_dir(common.join("objects")).map_err(discard_io)?;
        let mut object_reads = tracked || snapshot.sparse_index(index)?;
        let names = fs_safety::first_entries_within(&self.admin, usize::MAX)
            .map_err(discard_io)?
            .0;
        for name in names {
            if name.as_bytes().starts_with(b"sharedindex.") {
                snapshot.file(&self.admin, Path::new(&name), &admin)?;
                object_reads |= snapshot.sparse_index(&admin.join(name))?;
            }
        }
        let lfs = tracked
            && config
                .split(|byte| *byte == 0)
                .skip(1)
                .step_by(2)
                .any(|entry| entry.starts_with(b"filter.lfs."));
        if object_reads {
            self.retain_discard_objects(service, index, lfs, cancellation)?;
        }
        if tracked {
            if let Some(file) = open_attribute_file(&self.common, Path::new("info/attributes"))? {
                snapshot.copy_file(file, &common.join("info/attributes"))?;
            }
            snapshot.file(&self.common, "packed-refs".as_ref(), &common)?;
            snapshot.directory(&self.common, "refs", &common, SymlinkPolicy::GitRef)?;
            snapshot.directory(&self.common, "reftable", &common, SymlinkPolicy::Refuse)?;
            if lfs {
                self.retain_lfs_objects(&config, &common, &snapshot)?;
            }
        }

        let system_config = scratch.join("system-config");
        let global_config = scratch.join("global-config");
        let command_config = scratch.join("command-config");
        write_config(
            &config,
            [
                fs::File::create_new(&system_config).map_err(discard_io)?,
                fs::File::create_new(&global_config).map_err(discard_io)?,
                fs::File::create_new(common.join("config")).map_err(discard_io)?,
                fs::File::create_new(admin.join("config.worktree")).map_err(discard_io)?,
                fs::File::create_new(&command_config).map_err(discard_io)?,
            ]
            .map(BufWriter::new),
        )?;
        let mut command_include = OsString::from("include.path=");
        command_include.push(command_config);
        let git = git
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env_remove("GIT_CONFIG_COUNT")
            .arg("-c")
            .arg(command_include)
            .env("GIT_DIR", admin)
            .env("GIT_COMMON_DIR", &common)
            .env("GIT_OBJECT_DIRECTORY", common.join("objects"))
            .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
            .env_remove("GIT_QUARANTINE_PATH")
            .env("GIT_CONFIG_SYSTEM", system_config)
            .env("GIT_CONFIG_GLOBAL", global_config);
        if !tracked {
            return Ok(git);
        }

        let attributes = self.retain_user_attributes(service, git.clone(), scratch, &snapshot)?;
        self.check_locations()?;
        let mut attributes_override = OsString::from("core.attributesFile=");
        attributes_override.push(attributes);
        let git = git.arg("-c").arg(attributes_override);
        if lfs {
            let mut storage_override = OsString::from("lfs.storage=");
            storage_override.push(common.join("lfs"));
            return Ok(git.arg("-c").arg(storage_override));
        }
        Ok(git)
    }

    fn retain_lfs_objects(
        &self,
        config: &[u8],
        common: &Path,
        snapshot: &Snapshot<'_>,
    ) -> Result<(), ValidationError> {
        let storage = config
            .split(|byte| *byte == 0)
            .skip(1)
            .step_by(2)
            .filter_map(|entry| entry.strip_prefix(b"lfs.storage\n"))
            .last()
            .filter(|value| !value.is_empty())
            .map_or_else(|| PathBuf::from("lfs"), bytes_to_path);
        let objects = self.common.path().join(storage).join("objects");
        let directory = if let Ok(relative) = objects.strip_prefix(self.common.path())
            && relative
                .components()
                .all(|component| matches!(component, std::path::Component::Normal(_)))
        {
            match fs_safety::open_directory_beneath(&self.common, relative) {
                Ok(directory) => directory,
                Err(error) if error.is_not_found() => return Ok(()),
                Err(error) => return Err(discard_io(error)),
            }
        } else {
            match objects.canonicalize() {
                Ok(path) => fs_safety::Root::open(&path).map_err(discard_io)?,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(error) => return Err(discard_io(error)),
            }
        };
        snapshot.copy_tree(
            &directory,
            &common.join("lfs/objects"),
            SymlinkPolicy::Refuse,
        )
    }

    fn named_git(&self, git: CommandSpec) -> CommandSpec {
        read_options(git)
            .env("GIT_DIR", self.admin.path())
            .env("GIT_COMMON_DIR", self.common.path())
    }

    fn retain_user_attributes<E: ProcessExecutor>(
        &self,
        service: &RepositoryService<E>,
        source: CommandSpec,
        scratch: &Path,
        snapshot: &Snapshot<'_>,
    ) -> Result<PathBuf, RepositoryError> {
        let output = service.run(
            &source.env_remove("GIT_CONFIG").args([
                "config",
                "--null",
                "--type=path",
                "--get",
                "core.attributesFile",
            ]),
            snapshot.cancellation,
        )?;
        let path = match output.exit_code {
            Some(0) => Some(bytes_to_path(
                output
                    .stdout
                    .strip_suffix(b"\0")
                    .ok_or_else(|| discard_io("invalid Git attributes path"))?,
            )),
            Some(1) => std::env::var_os("XDG_CONFIG_HOME")
                .filter(|path| !path.is_empty())
                .map(PathBuf::from)
                .or_else(|| {
                    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config"))
                })
                .map(|base| base.join("git/attributes")),
            _ => return Err(discard_io("could not resolve the Git attributes path").into()),
        };
        let destination = scratch.join("user-attributes");
        if let Some(path) = path.filter(|path| !path.as_os_str().is_empty()) {
            let source = self.root.path().join(path);
            let retained = [&self.admin, &self.common].into_iter().find_map(|root| {
                let relative = source.strip_prefix(root.path()).ok()?;
                Some((root, relative))
            });
            let file = if let Some((root, relative)) = retained {
                open_attribute_file(root, relative)?
            } else {
                open_optional_file(&source)?
            };
            if let Some(file) = file {
                let metadata = file.metadata().map_err(discard_io)?;
                if metadata.is_file() {
                    snapshot.copy_file(file, &destination)?;
                } else if !metadata.file_type().is_char_device()
                    || metadata.rdev() != fs::metadata("/dev/null").map_err(discard_io)?.rdev()
                {
                    return Err(discard_io("Git attributes must be a regular file").into());
                }
            }
        }
        Ok(destination)
    }

    fn retain_discard_objects<E: ProcessExecutor>(
        &self,
        service: &RepositoryService<E>,
        index: &Path,
        lfs: bool,
        cancellation: &CancellationToken,
    ) -> Result<(), RepositoryError> {
        self.check_locations()?;
        let scratch = index.parent().expect("the private index has a parent");
        let objects = scratch.join("common/objects");
        let snapshot = Snapshot { cancellation };
        let source = self.named_git(
            self.git_with_index(service, index)?
                .env("GIT_NO_LAZY_FETCH", "1"),
        );
        let location = service.run_checked(
            &source.clone().args([
                "rev-parse",
                "--path-format=absolute",
                "--git-path",
                "objects",
            ]),
            cancellation,
        )?;
        let location = bytes_to_path(
            location
                .stdout
                .strip_suffix(b"\n")
                .ok_or_else(|| discard_io("invalid Git object directory"))?,
        );
        let primary = if location == self.common.path().join("objects") {
            let name = Path::new("objects");
            let metadata = fs_safety::metadata_beneath(&self.common, name).map_err(discard_io)?;
            if metadata.file_type().is_symlink() {
                let target =
                    fs_safety::read_link_beneath(&self.common, name).map_err(discard_io)?;
                let directory = open_admin_directory(&self.common, &target)?;
                let locator = AdminLocator {
                    version: GitFileLock::version(&metadata),
                    target,
                    linked_file: None,
                };
                if !locator.matches(&self.common, name, &directory)? {
                    return Err(
                        discard_io("the Git object directory link changed during discard").into(),
                    );
                }
                directory
            } else {
                fs_safety::open_directory_beneath(&self.common, name).map_err(discard_io)?
            }
        } else {
            fs_safety::Root::open(&location.canonicalize().map_err(discard_io)?)
                .map_err(discard_io)?
        };
        snapshot.object_store(&primary, &objects)?;
        if std::env::var_os("GIT_ALTERNATE_OBJECT_DIRECTORIES").is_some()
            || fs_safety::metadata_beneath(&primary, Path::new("info/alternates")).is_ok()
        {
            let stores = service.run_checked(
                &source.args(["-c", "core.quotePath=false", "count-objects", "--verbose"]),
                cancellation,
            )?;
            let mut paths = Vec::new();
            for record in stores.stdout.split(|byte| *byte == b'\n') {
                let Some(path) = record.strip_prefix(b"alternate: ") else {
                    continue;
                };
                let path = unquote_git_path(path)?;
                let alternate = fs_safety::Root::open(&path).map_err(discard_io)?;
                let private = scratch.join(format!("alternate-{}", paths.len()));
                let private_objects = private.join("objects");
                snapshot.object_store(&alternate, &private_objects)?;
                if lfs {
                    let parent =
                        fs_safety::retained_parent_directory(&alternate).map_err(discard_io)?;
                    snapshot.directory(&parent, "lfs/objects", &private, SymlinkPolicy::Refuse)?;
                }
                paths.push(private_objects);
            }
            if !paths.is_empty() {
                fs::create_dir_all(objects.join("info")).map_err(discard_io)?;
                let mut file = BufWriter::new(
                    fs::File::create_new(objects.join("info/alternates")).map_err(discard_io)?,
                );
                // Git and Git LFS use different bases for relative alternates.
                // An absolute private path works for both readers.
                for path in paths {
                    file.write_all(b"\"").map_err(discard_io)?;
                    for byte in path.as_os_str().as_bytes() {
                        match byte {
                            b'\\' | b'"' => file.write_all(&[b'\\', *byte]),
                            b' '..=b'~' => file.write_all(&[*byte]),
                            byte => write!(file, "\\{byte:03o}"),
                        }
                        .map_err(discard_io)?;
                    }
                    file.write_all(b"\"\n").map_err(discard_io)?;
                }
                file.flush().map_err(discard_io)?;
            }
        }
        self.check_locations()?;
        Ok(())
    }
}

// Git follows a symlink at an explicitly configured attributes file. Read the
// locator beneath the retained directory and capture the target before Git
// receives the selection.
fn open_attribute_file(
    root: &fs_safety::Root,
    name: &Path,
) -> Result<Option<fs::File>, ValidationError> {
    let metadata = match fs_safety::metadata_beneath(root, name) {
        Ok(metadata) => metadata,
        Err(error) if error.is_not_found() => return Ok(None),
        Err(error) => return Err(discard_io(error)),
    };
    if !metadata.file_type().is_symlink() {
        return fs_safety::open_beneath(root, name)
            .map(Some)
            .map_err(discard_io);
    }
    let target = fs_safety::read_link_beneath(root, name).map_err(discard_io)?;
    let parent = name
        .parent()
        .expect("a Git attributes location has a relative parent");
    let file = open_optional_file(&admin_target(root, &parent.join(target))?)?;
    if locator_version(root, name)? != Some(GitFileLock::version(&metadata)) {
        return Err(discard_io("the Git attributes link changed during discard"));
    }
    Ok(file)
}

fn open_optional_file(path: &Path) -> Result<Option<fs::File>, ValidationError> {
    match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => Ok(Some(file)),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(discard_io(error)),
    }
}

struct Snapshot<'a> {
    cancellation: &'a CancellationToken,
}

#[derive(Clone, Copy)]
enum SymlinkPolicy {
    GitRef,
    Refuse,
}

impl Snapshot<'_> {
    fn check_cancelled(&self) -> Result<(), ValidationError> {
        if self.cancellation.is_cancelled() {
            return Err(discard_io("discard cancelled while retaining Git metadata"));
        }
        Ok(())
    }

    // A sparse directory needs its tree before ls-files can establish that a
    // path is untracked. The index can retain this extension after its
    // sparse-checkout patterns disappear. Search conservatively for Git's
    // mandatory zero-length extension header in the private index bytes.
    fn sparse_index(&self, index: &Path) -> Result<bool, ValidationError> {
        const HEADER: &[u8] = b"sdir\0\0\0\0";
        let mut file = match fs::File::open(index) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(discard_io(error)),
        };
        let mut buffer = [0_u8; 64 * 1024];
        let mut overlap = 0;
        loop {
            self.check_cancelled()?;
            let read = file.read(&mut buffer[overlap..]).map_err(discard_io)?;
            if read == 0 {
                return Ok(false);
            }
            let end = overlap + read;
            if buffer[..end]
                .windows(HEADER.len())
                .any(|bytes| bytes == HEADER)
            {
                return Ok(true);
            }
            overlap = end.min(HEADER.len() - 1);
            buffer.copy_within(end - overlap..end, 0);
        }
    }

    fn head(&self, source: &fs_safety::Root, dest: &Path) -> Result<(), ValidationError> {
        let name = Path::new("HEAD");
        match fs_safety::metadata_beneath(source, name) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                self.symbolic_ref(source, name, dest)
            }
            Ok(_) => self.file(source, name, dest),
            Err(error) if error.is_not_found() => Ok(()),
            Err(error) => Err(discard_io(error)),
        }
    }

    // Git recognizes a symlink to a qualified ref as a symbolic ref. Capture
    // the target name as text, using the private ref store to resolve it.
    fn symbolic_ref(
        &self,
        source: &fs_safety::Root,
        name: &Path,
        dest: &Path,
    ) -> Result<(), ValidationError> {
        self.check_cancelled()?;
        let target = fs_safety::read_link_beneath(source, name).map_err(discard_io)?;
        let target = target.as_os_str().as_bytes();
        if !valid_symbolic_ref_target(target) {
            return Err(discard_io("invalid Git symbolic ref target"));
        }
        let mut file = fs::File::create_new(dest.join(name)).map_err(discard_io)?;
        file.write_all(b"ref: ").map_err(discard_io)?;
        file.write_all(target).map_err(discard_io)?;
        file.write_all(b"\n").map_err(discard_io)
    }

    fn file(
        &self,
        source: &fs_safety::Root,
        name: &Path,
        dest: &Path,
    ) -> Result<(), ValidationError> {
        self.check_cancelled()?;
        let file = match fs_safety::open_beneath(source, name) {
            Ok(file) => file,
            Err(error) if error.is_not_found() => return Ok(()),
            Err(error) => return Err(discard_io(error)),
        };
        self.copy_file(file, &dest.join(name))
    }

    fn copy_file(&self, mut file: fs::File, path: &Path) -> Result<(), ValidationError> {
        self.check_cancelled()?;
        if !file.metadata().map_err(discard_io)?.is_file() {
            return Err(discard_io(format!(
                "Git metadata {path:?} must be a regular file"
            )));
        }
        let parent = path
            .parent()
            .expect("metadata is inside a private directory");
        fs::create_dir_all(parent).map_err(discard_io)?;
        let directory = fs::File::open(parent).map_err(discard_io)?;
        let filename = CString::new(path.file_name().expect("metadata has a name").as_bytes())
            .map_err(discard_io)?;
        // SAFETY: both descriptors and the NUL-terminated name are live, and
        // the destination is a new entry in our private scratch directory.
        let cloned = unsafe {
            libc::fclonefileat(
                file.as_raw_fd(),
                directory.as_raw_fd(),
                filename.as_ptr(),
                0,
            )
        };
        if cloned == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if !matches!(
            error.raw_os_error(),
            Some(libc::EXDEV | libc::ENOTSUP | libc::EOPNOTSUPP)
        ) {
            return Err(discard_io(error));
        }
        let mut output = fs::File::create_new(path).map_err(discard_io)?;
        const CHUNK: u64 = 1024 * 1024;
        while io::copy(&mut (&mut file).take(CHUNK), &mut output).map_err(discard_io)? == CHUNK {
            self.check_cancelled()?;
        }
        Ok(())
    }

    fn directory(
        &self,
        source: &fs_safety::Root,
        name: &str,
        dest: &Path,
        symlinks: SymlinkPolicy,
    ) -> Result<(), ValidationError> {
        let directory = match fs_safety::open_directory_beneath(source, Path::new(name)) {
            Ok(directory) => directory,
            Err(error) if error.is_not_found() => return Ok(()),
            Err(error) => return Err(discard_io(error)),
        };
        self.copy_tree(&directory, &dest.join(name), symlinks)
    }

    fn copy_tree(
        &self,
        source: &fs_safety::Root,
        dest: &Path,
        symlinks: SymlinkPolicy,
    ) -> Result<(), ValidationError> {
        self.check_cancelled()?;
        fs::create_dir_all(dest).map_err(discard_io)?;
        let names = fs_safety::first_entries_within(source, usize::MAX)
            .map_err(discard_io)?
            .0;
        for name in names {
            let path = Path::new(&name);
            let metadata = match fs_safety::metadata_beneath(source, path) {
                Ok(metadata) => metadata,
                Err(error) if error.is_not_found() => continue,
                Err(error) => return Err(discard_io(error)),
            };
            if metadata.is_dir() {
                let child = match fs_safety::open_directory_beneath(source, path) {
                    Ok(child) => child,
                    Err(error) if error.is_not_found() => continue,
                    Err(error) => return Err(discard_io(error)),
                };
                self.copy_tree(&child, &dest.join(path), symlinks)?;
            } else if matches!(symlinks, SymlinkPolicy::GitRef) && metadata.file_type().is_symlink()
            {
                self.symbolic_ref(source, path, dest)?;
            } else {
                self.file(source, path, dest)?;
            }
        }
        Ok(())
    }

    fn object_store(&self, source: &fs_safety::Root, dest: &Path) -> Result<(), ValidationError> {
        fs::create_dir_all(dest).map_err(discard_io)?;
        let names = fs_safety::first_entries_within(source, usize::MAX)
            .map_err(discard_io)?
            .0;
        for name in names {
            let bytes = name.as_bytes();
            let pack = bytes == b"pack";
            if !(pack || bytes.len() == 2 && bytes.iter().all(u8::is_ascii_hexdigit)) {
                continue;
            }
            let directory = match fs_safety::open_directory_beneath(source, Path::new(&name)) {
                Ok(directory) => directory,
                Err(error) if error.is_not_found() => continue,
                Err(error) => return Err(discard_io(error)),
            };
            let destination = dest.join(&name);
            let entries = fs_safety::first_entries_within(&directory, usize::MAX)
                .map_err(discard_io)?
                .0;
            for entry in entries {
                let entry = Path::new(&entry);
                let bytes = entry.as_os_str().as_bytes();
                let git_object = if pack {
                    [b".idx".as_slice(), b".pack", b".promisor"]
                        .iter()
                        .any(|suffix| bytes.ends_with(suffix))
                } else {
                    matches!(bytes.len(), 38 | 62) && bytes.iter().all(u8::is_ascii_hexdigit)
                };
                if git_object {
                    self.file(&directory, entry, &destination)?;
                }
            }
        }
        Ok(())
    }
}

fn valid_symbolic_ref_target(target: &[u8]) -> bool {
    // Git accepts ref names as bytes. Match the files backend's qualified
    // ref name rules without normalizing separators or trimming the target.
    target.starts_with(b"refs/")
        && !target.ends_with(b".")
        && !target.windows(2).any(|pair| matches!(pair, b".." | b"@{"))
        && !target.iter().any(|byte| {
            byte.is_ascii_control()
                || matches!(byte, b' ' | b'~' | b'^' | b':' | b'?' | b'*' | b'[' | b'\\')
        })
        && target
            .split(|byte| *byte == b'/')
            .all(|part| !part.is_empty() && !part.starts_with(b".") && !part.ends_with(b".lock"))
}

fn unquote_git_path(path: &[u8]) -> Result<PathBuf, ValidationError> {
    let Some(path) = path
        .strip_prefix(b"\"")
        .and_then(|path| path.strip_suffix(b"\""))
    else {
        return Ok(bytes_to_path(path));
    };
    let invalid = || discard_io("invalid quoted Git object directory");
    let mut bytes = Vec::with_capacity(path.len());
    let mut path = path.iter().copied();
    while let Some(byte) = path.next() {
        if byte != b'\\' {
            bytes.push(byte);
            continue;
        }
        let escaped = match path.next().ok_or_else(invalid)? {
            value @ (b'\\' | b'"') => value,
            b'a' => 7,
            b'b' => 8,
            b't' => b'\t',
            b'n' => b'\n',
            b'v' => 11,
            b'f' => 12,
            b'r' => b'\r',
            first @ b'0'..=b'3' => {
                let mut value = first - b'0';
                for _ in 0..2 {
                    let next = path
                        .next()
                        .filter(|byte| matches!(byte, b'0'..=b'7'))
                        .ok_or_else(invalid)?;
                    value = value * 8 + (next - b'0');
                }
                value
            }
            _ => return Err(invalid()),
        };
        bytes.push(escaped);
    }
    Ok(bytes_to_path(&bytes))
}

fn write_config(bytes: &[u8], mut files: [BufWriter<fs::File>; 5]) -> Result<(), ValidationError> {
    // Git evaluates includes against the selected repository and reports the
    // resulting entries in order. Serialize those values without the include
    // directives, which would reevaluate against the scratch Git directory.
    let records = bytes.strip_suffix(b"\0").unwrap_or(bytes);
    if records.is_empty() {
        return Ok(());
    }
    let mut records = records.split(|byte| *byte == 0);
    while let Some(scope) = records.next() {
        let entry = records
            .next()
            .ok_or_else(|| discard_io("invalid scoped Git configuration"))?;
        let file = match scope {
            b"system" => &mut files[0],
            b"global" => &mut files[1],
            b"local" => &mut files[2],
            b"worktree" => &mut files[3],
            b"command" => &mut files[4],
            _ => return Err(discard_io("unknown Git configuration scope")),
        };
        let mut pair = entry.splitn(2, |byte| *byte == b'\n');
        let key = pair.next().unwrap_or_default();
        let value = pair.next();
        if key == b"include.path" || key.starts_with(b"includeif.") {
            continue;
        }
        write_config_entry(file, key, value).map_err(discard_io)?;
    }
    for mut file in files {
        file.flush().map_err(discard_io)?;
    }
    Ok(())
}

fn write_config_entry(file: &mut impl Write, key: &[u8], value: Option<&[u8]>) -> io::Result<()> {
    let bad_key = || io::Error::new(io::ErrorKind::InvalidData, "invalid Git configuration key");
    let separator = key
        .iter()
        .position(|byte| *byte == b'.')
        .ok_or_else(bad_key)?;
    let (section, rest) = (&key[..separator], &key[separator + 1..]);
    file.write_all(b"[")?;
    file.write_all(section)?;
    let name = if let Some(separator) = rest.iter().rposition(|byte| *byte == b'.') {
        file.write_all(b" ")?;
        write_config_string(file, &rest[..separator])?;
        &rest[separator + 1..]
    } else {
        rest
    };
    file.write_all(b"]\n\t")?;
    file.write_all(name)?;
    if let Some(value) = value {
        file.write_all(b" = ")?;
        write_config_string(file, value)?;
    }
    file.write_all(b"\n")
}

fn write_config_string(file: &mut impl Write, value: &[u8]) -> io::Result<()> {
    file.write_all(b"\"")?;
    for byte in value {
        file.write_all(match byte {
            b'\\' => b"\\\\",
            b'"' => b"\\\"",
            b'\n' => b"\\n",
            b'\t' => b"\\t",
            8 => b"\\b",
            _ => std::slice::from_ref(byte),
        })?;
    }
    file.write_all(b"\"")
}
