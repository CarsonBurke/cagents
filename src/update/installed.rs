//! A locally installed matched set uses the same review and checkpoint flow.
use super::*;

#[cfg(any(test, feature = "update-worker"))]
mod worker;
#[cfg(all(test, not(any(feature = "host", feature = "ui"))))]
use worker::wait_for_daemon_start;
#[cfg(any(test, feature = "update-worker"))]
pub(super) use worker::{Origin, perform, restore_current};

const DAEMON_BINARY: &str = "cagentsd";
const UI_BINARY: &str = "cagents-ui";
const DICTATION_BINARY: &str = "cagents-dictate";
// Earlier handoff readers stamp the first three programs in this order.
pub(super) const PROGRAMS: &[&str] = &["cagents", UI_BINARY, DAEMON_BINARY, DICTATION_BINARY];
pub(super) const CORE_PROGRAMS: &[&str] = PROGRAMS.split_at(3).0;
const DICTATION_NOTICES: &str = "share/doc/cagents/THIRD-PARTY-NOTICES";

fn installed_programs(root: &Path) -> io::Result<&'static [&'static str]> {
    // v0.2.0 was the first published release with dictation. Earlier local
    // builds that shipped it paired the helper with these notices (#3759).
    let shipped_in_release = root
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| Version::parse(name).ok())
        .is_some_and(|version| (version.major, version.minor, version.patch) >= (0, 2, 0));
    if shipped_in_release
        || entry_exists(&root.join(DICTATION_NOTICES))?
        || entry_exists(&root.join("bin").join(DICTATION_BINARY))?
    {
        Ok(PROGRAMS)
    } else {
        Ok(CORE_PROGRAMS)
    }
}

/// Verify the extra companion before selecting a candidate. Core installation
/// identity is checked separately so a damaged helper cannot strand its owner.
pub(super) fn validated_programs(root: &Path) -> Result<&'static [&'static str], UpdateError> {
    let programs = installed_programs(root)?;
    if programs.contains(&DICTATION_BINARY) {
        program_metadata(&root.join("bin"), DICTATION_BINARY)?;
    }
    Ok(programs)
}

#[cfg(test)]
pub(super) fn write_dictation_fixture(bin: &Path) {
    use std::os::unix::fs::PermissionsExt;

    let helper = bin.join(DICTATION_BINARY);
    fs::write(&helper, b"dictation fixture").unwrap();
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o755)).unwrap();
}

fn entry_exists(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}
pub(super) const LOCAL_STAGE_MARKER: &str = ".cagents-local-candidate-v1";
const LOCAL_SOURCE_MARKER: &str = ".cagents-local-source-v1";

#[derive(Clone, PartialEq, Eq)]
#[cfg_attr(target_os = "macos", derive(Serialize, Deserialize))]
pub(super) struct Selection {
    current: PathBuf,
    previous_link: Option<PathBuf>,
}

impl Selection {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn previous_link(&self) -> Option<&Path> {
        self.previous_link.as_deref()
    }
    /// Test only the selected source. The staged candidate may no longer
    /// exist, which must not prevent checking whether the source is intact.
    #[cfg(target_os = "macos")]
    pub(super) fn source_is_unchanged(&self, layout: &InstallLayout) -> Result<bool, UpdateError> {
        Ok(
            self.previous_link.as_ref() == Some(&fs::read_link(layout.prefix.join("current"))?)
                && served_version_root(layout)? == self.current,
        )
    }

    pub(super) fn capture(candidate: &InstallLayout) -> Result<Self, UpdateError> {
        let current = served_version_root(candidate)?;
        if current == candidate.version_root {
            return Ok(Self {
                current,
                previous_link: None,
            });
        }
        let prior = read_private(&candidate.version_root.join(LOCAL_STAGE_MARKER), 256)?;
        let previous_link = fs::read_link(candidate.prefix.join("current"))?;
        if !current
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| prior.strip_suffix(b"\n") == Some(name.as_bytes()))
            || served_version_root(candidate)? != current
        {
            return Err(invalid(
                "The public installation changed since this build was staged",
            ));
        }
        Ok(Self {
            current,
            previous_link: Some(previous_link),
        })
    }

    pub(super) fn prepare(
        &self,
        candidate: &InstallLayout,
    ) -> Result<Option<crate::install_guard::CurrentExchange>, UpdateError> {
        if *self != Self::capture(candidate)? {
            return Err(invalid(
                "The installed application changed; review the new build before updating",
            ));
        }
        self.previous_link
            .as_deref()
            .map(|expected| {
                let link = Path::new("versions").join(&candidate.version);
                crate::install_guard::CurrentExchange::prepare(&candidate.prefix, &link, expected)
                    .map_err(UpdateError::from)
            })
            .transpose()
    }
}

pub(super) fn complete_selection(
    switch: Option<crate::install_guard::CurrentExchange>,
    candidate: &InstallLayout,
) -> Result<(), UpdateError> {
    let selected = publish_selection(switch, candidate)?;
    #[cfg(target_os = "linux")]
    if selected {
        refresh_selected_editor_mime_database(candidate);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = selected;
    Ok(())
}

/// Returns whether this publication selected the staged Linux installation.
pub(super) fn publish_selection(
    switch: Option<crate::install_guard::CurrentExchange>,
    candidate: &InstallLayout,
) -> Result<bool, UpdateError> {
    let switched = switch.is_some();
    if let Some(switch) = switch {
        switch.commit()?;
    }
    #[cfg(target_os = "linux")]
    let (switched, selected) = {
        // After an interrupted commit the selector may already be in place.
        // A local marker allows the verified retry to settle its launchers.
        let staged = !switched
            && read_private(&candidate.version_root.join(LOCAL_STAGE_MARKER), 256).is_ok();
        let activated = !switched
            && !staged
            && read_private(&candidate.version_root.join(LOCAL_SOURCE_MARKER), 256).is_ok();
        let selected = switched
            || ((staged || activated)
                && selected_candidate(&candidate.prefix, &candidate.version_root).is_ok());
        if selected && let Err(error) = publish_local_editor_launchers(candidate) {
            // Selection already committed. An optional launcher I/O failure
            // must not report the verified serving daemon as a failed startup.
            tracing::warn!(%error, "Could not publish the selected Ceditor launchers");
        }
        (switched || (selected && staged), selected)
    };
    #[cfg(not(target_os = "linux"))]
    let selected = false;
    if switched {
        match fs::rename(
            candidate.version_root.join(LOCAL_STAGE_MARKER),
            candidate.version_root.join(LOCAL_SOURCE_MARKER),
        ) {
            Ok(()) => (),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => eprintln!("Could not retire the local staging marker: {error}"),
        }
    }
    Ok(selected)
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Stamp(Vec<BinaryStamp>);

type BinaryStamp = (u64, u64, u64, i64, i64, i64, i64);

impl Stamp {
    #[cfg(any(test, feature = "update-worker"))]
    fn open_ui(&self, root: &Path) -> Result<File, UpdateError> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open(root.join("bin").join(UI_BINARY))?;
        let index = PROGRAMS
            .iter()
            .position(|&binary| binary == UI_BINARY)
            .unwrap();
        let metadata = file.metadata()?;
        validate_program(UI_BINARY, &metadata)?;
        if binary_stamp(&metadata) != self.0[index] {
            return Err(invalid("The staged UI changed since it was verified"));
        }
        Ok(file)
    }

    #[cfg(target_os = "macos")]
    pub(super) fn core(&self) -> Self {
        Self(self.0[..CORE_PROGRAMS.len()].to_vec())
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn daemon_inode(&self) -> (u64, u64) {
        let index = PROGRAMS
            .iter()
            .position(|&binary| binary == DAEMON_BINARY)
            .unwrap();
        let (device, inode, ..) = self.0[index];
        (device, inode)
    }
}

pub(super) fn stamp(root: &Path) -> Result<Stamp, UpdateError> {
    stamp_with_limit(root, ARCHIVE_LIMIT)
}

pub(super) fn stamp_with_limit(root: &Path, max_size: u64) -> Result<Stamp, UpdateError> {
    stamp_programs(root, installed_programs(root)?, max_size)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn core_stamp(root: &Path) -> Result<Stamp, UpdateError> {
    stamp_programs(root, CORE_PROGRAMS, ARCHIVE_LIMIT)
}

fn stamp_programs(root: &Path, programs: &[&str], max_size: u64) -> Result<Stamp, UpdateError> {
    let bin = root.join("bin");
    let mut entries = Vec::with_capacity(programs.len());
    for &binary in programs {
        let metadata = program_metadata(&bin, binary)?;
        if metadata.len() > max_size {
            return Err(invalid(format!(
                "Installed bin/{binary} exceeds the update size limit"
            )));
        }
        entries.push(binary_stamp(&metadata));
    }
    Ok(Stamp(entries))
}

fn binary_stamp(metadata: &fs::Metadata) -> BinaryStamp {
    (
        metadata.dev(),
        metadata.ino(),
        metadata.len(),
        metadata.mtime(),
        metadata.mtime_nsec(),
        metadata.ctime(),
        metadata.ctime_nsec(),
    )
}

fn program_metadata(bin: &Path, binary: &str) -> Result<fs::Metadata, UpdateError> {
    let metadata = fs::symlink_metadata(bin.join(binary))
        .map_err(|error| invalid(format!("Cannot inspect installed bin/{binary}: {error}")))?;
    validate_program(binary, &metadata)?;
    Ok(metadata)
}

fn validate_program(binary: &str, metadata: &fs::Metadata) -> Result<(), UpdateError> {
    if !metadata.is_file()
        || metadata.uid() != crate::daemon::current_uid()
        || metadata.mode() & 0o022 != 0
    {
        return Err(invalid(format!(
            "Installed bin/{binary} must be an owned regular file without shared write permission"
        )));
    }
    if binary == DICTATION_BINARY && metadata.mode() & 0o100 == 0 {
        return Err(invalid(format!(
            "Installed bin/{binary} must be executable"
        )));
    }
    Ok(())
}

#[cfg(any(test, target_os = "macos", feature = "update-worker"))]
pub(super) fn digest(root: &Path, binaries: &[&str]) -> Result<String, UpdateError> {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    use sha2_image::{Digest, Sha256};
    let mut hash = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    for &binary in binaries {
        let mut file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open(root.join("bin").join(binary))
            .map_err(|error| invalid(format!("Cannot open installed bin/{binary}: {error}")))?;
        let metadata = file.metadata()?;
        validate_program(binary, &metadata)?;
        let size = metadata.len();
        if size > ARCHIVE_LIMIT {
            return Err(invalid("installed binary exceeds update size limit"));
        }
        hash.update(binary.as_bytes());
        hash.update(size.to_le_bytes());
        let mut consumed = 0u64;
        let mut limited = Read::by_ref(&mut file).take(size + 1);
        loop {
            let count = limited.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            consumed += count as u64;
            hash.update(&buffer[..count]);
        }
        if consumed != size {
            return Err(invalid("installed binary changed during verification"));
        }
    }
    Ok(hash
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

#[cfg(any(test, target_os = "macos", feature = "update-worker"))]
pub(super) enum Candidate<'a> {
    Local(&'a Path),
    #[cfg(all(target_os = "macos", any(test, feature = "update-worker")))]
    Release(&'a super::release_stage::VerifiedCandidate),
}

#[cfg(any(test, target_os = "macos", feature = "update-worker"))]
impl Candidate<'_> {
    #[cfg(any(test, feature = "update-worker"))]
    fn root(&self) -> &Path {
        match self {
            Self::Local(root) => root,
            #[cfg(target_os = "macos")]
            Self::Release(release) => &release.root,
        }
    }

    pub(super) fn digest(&self) -> Result<String, UpdateError> {
        match self {
            Self::Local(root) => digest(root, installed_programs(root)?),
            #[cfg(all(target_os = "macos", any(test, feature = "update-worker")))]
            Self::Release(release) => release.digest(),
        }
    }
}

pub(super) fn selected_candidate(prefix: &Path, candidate: &Path) -> Result<(), UpdateError> {
    let current = prefix.join("current");
    if current.canonicalize()? != candidate
        || !fs::symlink_metadata(&current)?.file_type().is_symlink()
    {
        return Err(invalid("The selected installation changed during recovery"));
    }
    Ok(())
}

const EDITOR_DESKTOP: &str = "applications/io.github.cagents.ceditor.desktop";
const EDITOR_ASSETS: &[&str] = &[
    EDITOR_DESKTOP,
    "icons/hicolor/scalable/apps/io.github.cagents.ceditor.svg",
];
const STANDALONE_EDITOR_LINK: &str = "../lib/ceditor/current/bin/ceditor";
const EDITOR_LAUNCHER_MARKER: &str = "# cagents managed ceditor launcher v1";

fn owned_link_to(link: &Path, target: &Path) -> bool {
    fs::symlink_metadata(link)
        .is_ok_and(|meta| meta.is_symlink() && meta.uid() == unsafe { libc::geteuid() })
        && fs::read_link(link).ok().as_deref() == Some(target)
}

fn replace_owned_editor_link(link: &Path, previous: &Path, target: &Path) -> io::Result<()> {
    let temporary = link.with_file_name(format!(".ceditor-link-{}", uuid::Uuid::new_v4()));
    std::os::unix::fs::symlink(target, &temporary)?;
    let replaced = if owned_link_to(link, previous) {
        fs::rename(&temporary, link)
    } else {
        Ok(())
    };
    let _ = fs::remove_file(&temporary);
    replaced
}

#[cfg(target_os = "linux")]
fn publish_local_editor_launchers(candidate: &InstallLayout) -> Result<(), UpdateError> {
    let binary = candidate.version_root.join("bin/ceditor");
    if !entry_exists(&binary)? {
        return Ok(());
    }
    if program_metadata(&candidate.version_root.join("bin"), "ceditor")?.mode() & 0o100 == 0 {
        return Err(invalid("Installed bin/ceditor must be executable"));
    }
    for member in EDITOR_ASSETS {
        let path = candidate.version_root.join("share").join(member);
        let metadata = fs::symlink_metadata(&path)?;
        if !metadata.is_file()
            || metadata.uid() != crate::daemon::current_uid()
            || metadata.mode() & 0o022 != 0
        {
            return Err(invalid(format!(
                "Unsafe staged Ceditor asset {}",
                path.display()
            )));
        }
    }
    let dirs = directories::BaseDirs::new()
        .ok_or_else(|| invalid("Cannot locate the Ceditor launcher directories"))?;
    let launcher = candidate.prefix.join(".ceditor-launcher");
    prepare_editor_router(&launcher)?;
    let home = dirs.home_dir();
    let public = home.join(".local/bin/ceditor");
    let standalone = Path::new(STANDALONE_EDITOR_LINK);
    if owned_link_to(&public, standalone)
        && !home
            .join(".local/lib/ceditor/current/.prefer-source")
            .is_file()
    {
        replace_owned_editor_link(&public, standalone, &launcher)?;
    } else {
        publish_editor_link(&public, &launcher)?;
    }
    for member in EDITOR_ASSETS {
        let path = dirs.data_dir().join(member);
        let target = candidate.prefix.join("current/share").join(member);
        if *member == EDITOR_DESKTOP && owned_link_to(&path, &target) {
            replace_owned_editor_link(&path, &target, &target)?;
        } else {
            publish_editor_link(&path, &target)?;
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub(super) fn refresh_selected_editor_mime_database(candidate: &InstallLayout) {
    let Some(dirs) = directories::BaseDirs::new() else {
        return;
    };
    let data = dirs.data_dir();
    let still_selected = || {
        selected_candidate(&candidate.prefix, &candidate.version_root).is_ok()
            && candidate.version_root.join("bin/ceditor").is_file()
            && owns_editor_desktop(&candidate.prefix, data)
    };
    if !still_selected() {
        return;
    }
    refresh_editor_mime_database(data);
    if !still_selected() {
        // A superseding selection may have refreshed its cache before this
        // scan wrote out the previous entries. Refresh the actual entries once.
        refresh_editor_mime_database(data);
    }
}

#[cfg(target_os = "linux")]
fn owns_editor_desktop(prefix: &Path, data: &Path) -> bool {
    let desktop = data.join(EDITOR_DESKTOP);
    let target = prefix.join("current/share").join(EDITOR_DESKTOP);
    // An earlier installer can have used an alias for this prefix.
    owned_link_to(&desktop, &target)
        || (fs::symlink_metadata(&desktop)
            .is_ok_and(|meta| meta.is_symlink() && meta.uid() == crate::daemon::current_uid())
            && desktop.canonicalize().ok().is_some_and(|resolved| {
                target.canonicalize().as_ref().is_ok_and(|p| p == &resolved)
            }))
}

fn refresh_editor_mime_database(
    #[cfg_attr(not(target_os = "linux"), allow(unused_variables))] data: &Path,
) {
    #[cfg(target_os = "linux")]
    {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let Some(executable) = std::env::split_paths(&path)
            .filter(|directory| directory.is_absolute())
            .map(|directory| directory.join("update-desktop-database"))
            .find(|candidate| {
                fs::metadata(candidate)
                    .is_ok_and(|metadata| metadata.is_file() && metadata.mode() & 0o111 != 0)
            })
        else {
            return;
        };
        let mut command = Command::new(executable);
        crate::install_guard::sanitize_child_environment(&mut command);
        command.arg(data.join("applications"));
        if let Err(error) = bounded_command(
            &mut command,
            "refreshing Ceditor file associations",
            64 * 1024,
            Duration::from_secs(5),
            &CancellationToken::new(),
        ) {
            tracing::warn!(%error, "Could not refresh Ceditor file associations");
        }
    }
}

#[cfg(target_os = "linux")]
fn publish_editor_link(link: &Path, target: &Path) -> io::Result<()> {
    fs::create_dir_all(link.parent().unwrap())?;
    match std::os::unix::fs::symlink(target, link) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        result => result,
    }
}

#[cfg(target_os = "linux")]
fn prepare_editor_router(launcher: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    fn revision(content: &str) -> Option<u32> {
        let mut lines = content.lines();
        (lines.nth(1)? == EDITOR_LAUNCHER_MARKER).then(|| {
            lines
                .next()
                .and_then(|line| line.strip_prefix("# cagents ceditor launcher revision "))
                .and_then(|version| version.parse().ok())
                .unwrap_or(1)
        })
    }

    // The standalone installer and the local updater use the same router.
    // The surrounding installer is embedded as data and is never executed here.
    let script = include_str!("../../install.sh")
        .split_once("<<'CAGENTS_CEDITOR_LAUNCHER'\n")
        .and_then(|(_, rest)| rest.split_once("\nCAGENTS_CEDITOR_LAUNCHER\n"))
        .map(|(script, _)| script)
        .ok_or_else(|| io::Error::other("the Ceditor launcher template is missing"))?;
    let version = revision(script)
        .ok_or_else(|| io::Error::other("the Ceditor launcher template has no revision"))?;
    let existing = match fs::symlink_metadata(launcher) {
        Ok(metadata) => {
            let current = editor_marker(launcher)
                .and_then(|content| revision(&content))
                .filter(|_| metadata.mode() & 0o100 != 0)
                .ok_or_else(|| {
                    io::Error::other("an unrelated file occupies the Ceditor launcher")
                })?;
            if current >= version {
                return Ok(());
            }
            Some(binary_stamp(&metadata))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    let mut pending = tempfile::NamedTempFile::new_in(launcher.parent().unwrap())?;
    pending.write_all(script.as_bytes())?;
    pending.write_all(b"\n")?;
    pending
        .as_file()
        .set_permissions(fs::Permissions::from_mode(0o755))?;
    pending.as_file().sync_all()?;
    if let Some(existing) = existing {
        if binary_stamp(&fs::symlink_metadata(launcher)?) != existing {
            return Err(io::Error::other(
                "the Ceditor launcher changed during publication",
            ));
        }
        pending.persist(launcher).map_err(|error| error.error)?;
    } else {
        pending
            .persist_noclobber(launcher)
            .map_err(|error| error.error)?;
    }
    Ok(())
}

/// Returning to a release without Ceditor retires its managed links and
/// restores a valid standalone command.
fn restore_editor_launchers(prefix: &Path, home: &Path, data: &Path) {
    fn remove_link(link: &Path, target: &Path) -> bool {
        if !owned_link_to(link, target) {
            return false;
        }
        match fs::remove_file(link) {
            Ok(()) => true,
            Err(error) => {
                eprintln!(
                    "Could not remove the obsolete Ceditor link at {}: {error}",
                    link.display()
                );
                false
            }
        }
    }

    fn restore_source_link(link: &Path, launcher: &Path, source: &Path) -> io::Result<()> {
        let relative = Path::new(STANDALONE_EDITOR_LINK);
        let parent = link
            .parent()
            .ok_or_else(|| io::Error::other("the editor command has no parent directory"))?;
        if parent.join(relative).canonicalize()? != source.canonicalize()? {
            return Err(io::Error::other(
                "the source link points to a different installation",
            ));
        }
        replace_owned_editor_link(link, launcher, relative)
    }

    for member in EDITOR_ASSETS {
        let path = data.join(member);
        if remove_link(&path, &prefix.join("current/share").join(member))
            && *member == EDITOR_DESKTOP
        {
            refresh_editor_mime_database(data);
        }
    }

    let launcher = prefix.join(".ceditor-launcher");
    let public = home.join(".local/bin/ceditor");
    let source = home.join(".local/lib/ceditor/current/bin/ceditor");
    if !editor_marker(&launcher)
        .is_some_and(|content| content.lines().nth(1) == Some(EDITOR_LAUNCHER_MARKER))
    {
        return;
    }
    if owned_link_to(&public, &launcher)
        && fs::metadata(&source).is_ok_and(|meta| {
            meta.is_file()
                && meta.mode() & 0o111 != 0
                && meta.mode() & 0o022 == 0
                && crate::install_guard::trusted_executable_owner(meta.uid())
        })
        && editor_marker(&source.with_file_name(".ceditor-companions"))
            .is_some_and(|content| content == "ceditor companions v1\n")
    {
        if let Err(error) = restore_source_link(&public, &launcher, &source) {
            eprintln!(
                "Could not restore the original Ceditor link at {}: {error}",
                public.display()
            );
            return;
        }
    } else {
        remove_link(&public, &launcher);
    }
    if fs::read_link(&public).ok().as_deref() != Some(launcher.as_path())
        && let Err(error) = fs::remove_file(&launcher)
    {
        eprintln!(
            "Could not remove the obsolete Ceditor launcher at {}: {error}",
            launcher.display()
        );
    }
}

fn editor_marker(path: &Path) -> Option<String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file()
        || !crate::install_guard::trusted_executable_owner(metadata.uid())
        || metadata.mode() & 0o022 != 0
    {
        return None;
    }
    let mut content = String::new();
    file.take(256).read_to_string(&mut content).ok()?;
    Some(content)
}

/// Older workers may restore the old version after this installer returns.
/// Have a detached command wait once for that worker's lease to be released.
/// The waiting process carries no launch fence, installer assets or daemon lease.
pub fn settle_editor_install(
    previous: &Path,
    completed_job: Option<&str>,
) -> Result<(), UpdateError> {
    let executable = crate::process::current_executable()?;
    let candidate = locate(&executable)?;
    let previous = locate(&previous.join("bin/cagents"))?;
    if previous.prefix != candidate.prefix
        || previous.version_root == candidate.version_root
        || previous.version_root.join("bin/ceditor").is_file()
        || !candidate.version_root.join("bin/ceditor").is_file()
    {
        return Err(invalid(
            "The editor installation changed while settling the update",
        ));
    }
    let state = state_dir(&candidate.prefix)?;
    let lock = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(state.join("lock"))?;
    validate_lock(&lock)?;
    if let Some(job) = completed_job {
        let _worker = crate::instance::owned_file_lock(lock, libc::LOCK_SH | libc::LOCK_NB)?;
        return settle_editor_rollback(&state, &candidate, &previous, job);
    }

    crate::instance::validate_install_guard()?;
    selected_candidate(&candidate.prefix, &candidate.version_root)?;
    let job = editor_update_job(&state)?;
    if job.phase != UpdatePhase::Installing
        || job.version != candidate.version
        || uuid::Uuid::parse_str(&job.id)
            .ok()
            .is_none_or(|id| id.to_string() != job.id)
        || std::env::var_os(recovery::CENSUS_ENV).as_deref()
            != Some(recovery::census_path(&state, &job.id).as_os_str())
    {
        return Err(invalid(
            "The editor installation does not match the running update job",
        ));
    }
    let log = OpenOptions::new()
        .append(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(state.join(format!("{}.log", job.id)))?;
    let metadata = log.metadata()?;
    if !metadata.is_file()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o077 != 0
        || metadata.nlink() != 1
    {
        return Err(invalid("unsafe updater log"));
    }
    let mut child = after_update_lock(&lock)
        .arg(executable)
        .arg("settle-editor-install")
        .arg(previous.version_root)
        .args(["--job", &job.id])
        .stderr(Stdio::from(log))
        .spawn()?;
    thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

fn after_update_lock(lock: &File) -> Command {
    let fd = lock.as_raw_fd();
    let mut command = Command::new("flock");
    command
        .args(["--shared", "--no-fork"])
        .arg(format!("/proc/self/fd/{fd}"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    crate::install_guard::sanitize_child_environment(&mut command);
    // SAFETY: both operations are scalar syscalls in the child before exec,
    // and only the exact updater lock file is unsealed below.
    unsafe {
        command.pre_exec(|| {
            crate::daemon::seal_inherited_descriptors()?;
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    candidate::inherit(&mut command, fd);
    command
}

fn editor_update_job(state: &Path) -> Result<UpdateJob, UpdateError> {
    Ok(serde_json::from_slice(&read_private(
        &state.join("status.json"),
        JOB_STATE_LIMIT,
    )?)?)
}

fn settle_editor_rollback(
    state: &Path,
    candidate: &InstallLayout,
    previous: &InstallLayout,
    job_id: &str,
) -> Result<(), UpdateError> {
    let job = editor_update_job(state)?;
    if job.id != job_id
        || job.version != candidate.version
        || !matches!(job.phase, UpdatePhase::Installing | UpdatePhase::Failed)
    {
        return Ok(());
    }
    // A window or daemon starting after rollback can briefly hold this fence.
    // Wait for it, then recheck current while excluding installation changes.
    let (launch_fence, _) = crate::instance::update_recovery_fences()?;
    let _guard = crate::instance::owned_lock(&launch_fence, libc::LOCK_EX)?;
    if selected_candidate(&candidate.prefix, &previous.version_root).is_ok()
        && let Some(dirs) = directories::BaseDirs::new()
    {
        restore_editor_launchers(&candidate.prefix, dirs.home_dir(), dirs.data_dir());
    }
    Ok(())
}

/// Listening is not proof that startup restored the reviewed panes. Recovery
/// deliberately serves inspection while ordinary conversation requests fail.
pub(super) fn confirm_daemon_ready(
    expected: &Path,
    pid: Option<u32>,
    timeout: Duration,
) -> Result<(), UpdateError> {
    confirm_daemon_ready_matching(expected, pid, None, timeout).map(|_| ())
}

pub(super) fn confirm_window_retry_daemon_ready(
    candidate: &Path,
    retained: Option<&crate::model::HostSessionProof>,
    timeout: Duration,
) -> Result<crate::model::HostSessionProof, UpdateError> {
    confirm_daemon_ready_matching(candidate, None, retained, timeout)
}

fn confirm_daemon_ready_matching(
    expected: &Path,
    pid: Option<u32>,
    retained: Option<&crate::model::HostSessionProof>,
    timeout: Duration,
) -> Result<crate::model::HostSessionProof, UpdateError> {
    let socket = crate::daemon::RuntimePaths::discover()
        .map_err(|error| invalid(error.to_string()))?
        .socket;
    confirm_daemon_ready_at(&socket, expected, pid, retained, Instant::now() + timeout)
}

fn confirm_daemon_ready_at(
    socket: &Path,
    expected: &Path,
    pid: Option<u32>,
    retained: Option<&crate::model::HostSessionProof>,
    deadline: Instant,
) -> Result<crate::model::HostSessionProof, UpdateError> {
    let (proof, state) = confirm_daemon_startup_at(socket, expected, pid, retained, deadline)?;
    if let crate::terminal_ipc::StartupState::Retained { detail } = state {
        return Err(retained_startup_error(&detail));
    }
    Ok(proof)
}

pub(super) fn retained_startup_error(detail: &str) -> UpdateError {
    invalid(format!(
        "The update could not restore all panes: {detail}. {STARTUP_GUIDANCE}"
    ))
}

const STARTUP_GUIDANCE: &str =
    "Existing work and recovery records were kept. Check cagents daemon status before retrying";

fn confirm_daemon_startup_at(
    socket: &Path,
    expected: &Path,
    pid: Option<u32>,
    retained: Option<&crate::model::HostSessionProof>,
    deadline: Instant,
) -> Result<
    (
        crate::model::HostSessionProof,
        crate::terminal_ipc::StartupState,
    ),
    UpdateError,
> {
    use crate::{control::ControlClient, terminal_ipc::StartupState};
    let guidance = STARTUP_GUIDANCE;
    let communication = |error: &dyn std::fmt::Display| {
        invalid(format!(
            "Could not confirm restored panes: {error}. {guidance}"
        ))
    };
    // Every request shares the one deadline, so it can expire inside any of
    // them. That is still a timeout, not a communication failure.
    let timed_out = |restoring: bool| {
        invalid(if restoring {
            format!(
                "Timed out confirming restored panes: the terminal service is still restoring saved panes. {guidance}"
            )
        } else {
            format!("Timed out confirming restored panes. {guidance}")
        })
    };
    let failed = |error: &crate::control::ControlError, restoring: bool| {
        if crate::control::is_timeout_error(error) {
            timed_out(restoring)
        } else {
            communication(error)
        }
    };
    let stream = crate::control::connect_control_socket(
        socket,
        deadline.saturating_duration_since(Instant::now()),
    )
    .map_err(|error| {
        if error.kind() == std::io::ErrorKind::TimedOut {
            timed_out(false)
        } else {
            communication(&error)
        }
    })?;
    let peer = source::Peer::observe(&stream, socket).map_err(|error| communication(&error))?;
    let mut client = ControlClient::from_stream_with_deadline(stream, deadline)
        .map_err(|error| failed(&error, false))?;
    let ownership = |proof: &crate::model::HostSessionProof| {
        let unavailable = || invalid("the confirmed terminal service changed or is unavailable");
        peer.verify(proof).map_err(|_| unavailable())?;
        if pid.is_some_and(|pid| pid != peer.pid())
            || (retained != Some(proof)
                && peer.executable().map_err(|_| unavailable())? != expected)
        {
            return Err(invalid("the confirmed terminal service changed"));
        }
        Ok(())
    };
    let mut restoring = false;
    loop {
        if Instant::now() >= deadline {
            return Err(timed_out(restoring));
        }
        ownership(client.proof()).map_err(|error: UpdateError| communication(&error))?;
        let state = client
            .startup_state_with_deadline(deadline)
            .map_err(|error| failed(&error, restoring))?;
        ownership(client.proof()).map_err(|error: UpdateError| communication(&error))?;
        match state {
            StartupState::Ready | StartupState::Retained { .. } => {
                return Ok((client.proof().clone(), state));
            }
            StartupState::Restoring { .. } => {
                restoring = true;
                let remaining = deadline.saturating_duration_since(Instant::now());
                thread::sleep(remaining.min(Duration::from_millis(100)));
            }
        }
    }
}

#[cfg(target_os = "linux")]
pub(super) fn confirm_successor_startup(
    expected: &Path,
    pid: u32,
    timeout: Duration,
) -> Result<
    (
        crate::model::HostSessionProof,
        crate::terminal_ipc::StartupState,
    ),
    UpdateError,
> {
    let socket = crate::terminal_ipc::daemon_socket_path()?;
    confirm_daemon_startup_at(&socket, expected, Some(pid), None, Instant::now() + timeout)
}

// Keep the production observer private while its owning parent tests exercise
// actual installed executable routing and transport failure behavior.
#[cfg(test)]
pub(super) fn observe_installed_source_for_test(
    layout: &InstallLayout,
    root: &Path,
    staged: &candidate::Staged,
    policy: impact::Policy,
) -> Result<impact::Preview, UpdateError> {
    worker::observe_installed_source(layout, root, staged, policy)
}

#[cfg(any(test, feature = "update-worker"))]
const WAITING_FOR_STARTUP: &str = "Restoring sessions is taking longer. Saved windows will reopen after terminal startup settles.";

#[cfg(any(test, feature = "update-worker"))]
pub(super) fn report_overdue_startup(state: &Path, job: &mut UpdateJob) -> io::Result<()> {
    let persisted = set_phase(state, job, UpdatePhase::Installing, WAITING_FOR_STARTUP)
        .map_err(|error| io::Error::other(error.to_string()));
    // The captured stderr remains useful even if the status file cannot update.
    let logged = writeln!(io::stderr().lock(), "{WAITING_FOR_STARTUP}");
    persisted.and(logged)
}

/// Bound on each captured stream: a `daemon start` envelope is well under a
/// kilobyte, and a listing of unattached conversations stays far below this.
#[cfg(any(test, feature = "update-worker"))]
const STARTUP_OUTPUT_LIMIT: u64 = 16 * 1024;
/// Bound on the reason quoted in the job's one-line status message.
#[cfg(any(test, feature = "update-worker"))]
const STARTUP_REASON_LIMIT: usize = 400;

/// The startup command's JSON envelope and diagnostics. Unlinked files rather
/// than pipes: a descendant that inherited a pipe could hold it open after the
/// command exits, and this coordinator must return through its fences once the
/// command itself has been waited.
#[cfg(any(test, feature = "update-worker"))]
struct StartupOutput {
    stdout: File,
    stderr: File,
}

#[cfg(any(test, feature = "update-worker"))]
impl StartupOutput {
    fn create(state: &Path) -> io::Result<Self> {
        Ok(Self {
            stdout: tempfile::tempfile_in(state)?,
            stderr: tempfile::tempfile_in(state)?,
        })
    }

    fn attach(&self, command: &mut Command) -> io::Result<()> {
        command
            .stdout(self.stdout.try_clone()?)
            .stderr(self.stderr.try_clone()?);
        Ok(())
    }

    /// Copies both streams, bounded, into `log` and returns the command's own
    /// account of a failure: its JSON error message, else its last stderr line.
    fn record(self, log: &mut impl Write) -> Option<String> {
        let stdout = bounded_text(self.stdout);
        let stderr = bounded_text(self.stderr);
        for (name, text) in [("stdout", &stdout), ("stderr", &stderr)] {
            if !text.trim().is_empty() {
                // The log is diagnostic; failing to write it must not mask the result.
                let _ = writeln!(log, "Startup command {name}:\n{}", text.trim_end());
            }
        }
        failure_reason(&stderr)
    }
}

#[cfg(any(test, feature = "update-worker"))]
fn bounded_text(mut file: File) -> String {
    let mut bytes = Vec::new();
    let read = file.seek(SeekFrom::Start(0)).and_then(|_| {
        (&mut file)
            .take(STARTUP_OUTPUT_LIMIT + 1)
            .read_to_end(&mut bytes)
    });
    if let Err(error) = read {
        return format!("[could not read captured output: {error}]");
    }
    let truncated = bytes.len() as u64 > STARTUP_OUTPUT_LIMIT;
    bytes.truncate(STARTUP_OUTPUT_LIMIT as usize);
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    if truncated {
        text.push_str(&format!("\n[truncated after {STARTUP_OUTPUT_LIMIT} bytes]"));
    }
    text
}

#[cfg(any(test, feature = "update-worker"))]
fn failure_reason(stderr: &str) -> Option<String> {
    let envelope = stderr.lines().rev().find_map(|line| {
        let value: serde_json::Value = serde_json::from_str(line).ok()?;
        (value["ok"] == false)
            .then(|| value["error"]["message"].as_str().map(str::to_owned))
            .flatten()
    });
    let reason = envelope.or_else(|| {
        stderr
            .lines()
            .rev()
            .map(str::trim)
            .find(|line| !line.is_empty() && !line.starts_with("[truncated after"))
            .map(|line| line.strip_prefix("cagents: ").unwrap_or(line).to_owned())
    })?;
    let mut reason: String = reason
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect();
    if let Some((index, _)) = reason.char_indices().nth(STARTUP_REASON_LIMIT) {
        reason.truncate(index);
        reason.push('…');
    }
    Some(reason)
}

/// Readiness never turns a failed startup command into success, but when the
/// installed daemon owns the runtime anyway the user must not be told that the
/// update did not take effect.
#[cfg(any(test, feature = "update-worker"))]
fn startup_failure(error: &io::Error, reason: Option<&str>, successor_runs: bool) -> UpdateError {
    fn sentence(text: &str) -> String {
        let text = text.trim_end();
        if text.ends_with(['.', '!', '?', '…']) {
            text.to_owned()
        } else {
            format!("{text}.")
        }
    }
    let mut parts = Vec::new();
    if successor_runs {
        parts.push(
            "The installed version's terminal service is running, but its startup command did not confirm it."
                .to_owned(),
        );
    }
    parts.push(sentence(&error.to_string()));
    if let Some(reason) = reason {
        parts.push(sentence(&format!("It reported: {reason}")));
    }
    if !parts
        .iter()
        .any(|part| part.contains("cagents daemon status"))
    {
        parts.push("Check cagents daemon status before retrying the update.".to_owned());
    }
    invalid(parts.join(" "))
}

#[cfg(all(test, not(any(feature = "host", feature = "ui"))))]
mod tests {
    use super::*;

    #[test]
    fn a_substituted_ui_is_refused_before_the_native_probe() {
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("bin");
        fs::create_dir(&bin).unwrap();
        for &binary in CORE_PROGRAMS {
            fs::write(bin.join(binary), b"verified").unwrap();
        }
        let verified = stamp(root.path()).unwrap();
        assert!(verified.open_ui(root.path()).is_ok());
        fs::rename(bin.join(UI_BINARY), bin.join("original")).unwrap();
        fs::write(bin.join(UI_BINARY), b"replacement").unwrap();
        assert!(verified.open_ui(root.path()).is_err());
    }

    #[test]
    fn local_staged_selection_is_bound_to_the_public_source_until_it_commits() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        let prefix = root.path().canonicalize().unwrap();
        fs::write(
            prefix.join(".cagents-install-root"),
            "cagents install root\n",
        )
        .unwrap();
        for version in ["source", "candidate", "other"] {
            let bin = prefix.join("versions").join(version).join("bin");
            fs::create_dir_all(&bin).unwrap();
            for &binary in CORE_PROGRAMS {
                fs::write(bin.join(binary), "").unwrap();
            }
        }
        let current = prefix.join("current");
        symlink("versions/source", &current).unwrap();
        let candidate = locate(&prefix.join("versions/candidate/bin/cagents")).unwrap();
        assert!(Selection::capture(&candidate).is_err());

        let marker = candidate.version_root.join(LOCAL_STAGE_MARKER);
        private_create(&marker)
            .unwrap()
            .write_all(b"source\n")
            .unwrap();
        let selection = Selection::capture(&candidate).unwrap();
        drop(selection.prepare(&candidate).unwrap());
        assert_eq!(
            fs::read_link(&current).unwrap(),
            Path::new("versions/source")
        );
        assert!(marker.is_file());

        let switch = selection.prepare(&candidate).unwrap();
        fs::remove_file(&current).unwrap();
        symlink("versions/other", &current).unwrap();
        assert!(complete_selection(switch, &candidate).is_err());
        assert!(Selection::capture(&candidate).is_err());
        assert_eq!(
            fs::read_link(&current).unwrap(),
            Path::new("versions/other")
        );
        assert!(marker.is_file());

        fs::remove_file(&current).unwrap();
        symlink("versions/source", &current).unwrap();
        complete_selection(selection.prepare(&candidate).unwrap(), &candidate).unwrap();
        assert_eq!(
            fs::read_link(&current).unwrap(),
            Path::new("versions/candidate")
        );
        assert!(!marker.exists());
        assert!(
            Selection::capture(&candidate)
                .unwrap()
                .previous_link
                .is_none()
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn verified_local_selection_publishes_and_rolls_back_ceditor() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        const FIXTURE: &str = "CAGENTS_LOCAL_EDITOR_SELECTION_FIXTURE";
        let Some(scenario) = std::env::var_os(FIXTURE) else {
            for scenario in [
                "absent",
                "standalone",
                "preferred",
                "interrupted",
                "retained",
                "foreign",
            ] {
                let root = tempfile::tempdir().unwrap();
                let tools = root.path().join("tools");
                fs::create_dir(&tools).unwrap();
                // Keep the executable's writer out of this test process so
                // another test's fork cannot inherit a writable descriptor.
                let output = Command::new("/bin/sh")
                    .args([
                        "-c",
                        r#"umask 077; printf '%s' "$2" > "$1" && /bin/chmod 700 "$1""#,
                        "write-refresh-fixture",
                    ])
                    .arg(tools.join("update-desktop-database"))
                    .arg(
                        r#"#!/bin/sh
[ "$#" -eq 1 ] && [ "$1" = "$XDG_DATA_HOME/applications" ] || exit 64
desktop=$1/io.github.cagents.ceditor.desktop
cache=$(
    printf '%s\n' '[MIME Cache]'
    if [ -f "$desktop" ]; then
        while IFS= read -r line; do
            case "$line" in
                MimeType=*)
                    type=${line#MimeType=}
                    printf '%s=io.github.cagents.ceditor.desktop;\n' "${type%;}"
                    ;;
            esac
        done < "$desktop"
    fi
)
# Simulate a replacement winning after this refresh read its input.
if [ -f "$XDG_DATA_HOME/supersede-during-refresh" ]; then
    install=$XDG_DATA_HOME/../install
    rm "$XDG_DATA_HOME/supersede-during-refresh" &&
        ln -s versions/source "$install/.fixture-current" &&
        mv -Tf "$install/.fixture-current" "$install/current" &&
        "$0" "$1" || exit 65
fi
printf '%s\n' "$cache" > "$1/mimeinfo.cache"
"#,
                    )
                    .output()
                    .unwrap();
                assert!(output.status.success(), "{output:?}");
                let path = std::env::var_os("PATH").unwrap_or_default();
                let selector = thread::current().name().unwrap().to_owned();
                let output = Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", &selector, "--nocapture"])
                    .env(FIXTURE, scenario)
                    .env("HOME", root.path().join("home"))
                    .env("XDG_DATA_HOME", root.path().join("data"))
                    .env(
                        "PATH",
                        std::env::join_paths(
                            std::iter::once(tools).chain(std::env::split_paths(&path)),
                        )
                        .unwrap(),
                    )
                    .output()
                    .unwrap();
                assert!(output.status.success(), "{scenario}: {output:?}");
            }
            return;
        };
        let dirs = directories::BaseDirs::new().unwrap();
        let home = dirs.home_dir();
        let data = dirs.data_dir();
        let prefix = home.parent().unwrap().join("install");
        let previous = prefix.join("versions/source");
        let target = prefix.join("versions/candidate");
        for version in [&previous, &target] {
            let bin = version.join("bin");
            fs::create_dir_all(&bin).unwrap();
            for binary in CORE_PROGRAMS {
                fs::write(bin.join(binary), "").unwrap();
            }
        }
        fs::write(
            prefix.join(".cagents-install-root"),
            "cagents install root\n",
        )
        .unwrap();
        symlink("versions/source", prefix.join("current")).unwrap();
        let candidate = InstallLayout {
            prefix: prefix.clone(),
            version_root: target.clone(),
            version: "candidate".into(),
        };
        let editor = target.join("bin/ceditor");
        fs::write(&editor, "#!/bin/sh\nprintf '%s\\n' bundled \"$1\"\n").unwrap();
        fs::set_permissions(&editor, fs::Permissions::from_mode(0o755)).unwrap();
        for member in EDITOR_ASSETS {
            let asset = target.join("share").join(member);
            fs::create_dir_all(asset.parent().unwrap()).unwrap();
            if *member == EDITOR_DESKTOP {
                fs::write(asset, "[Desktop Entry]\nMimeType=text/plain;\n").unwrap();
            } else {
                fs::write(asset, "bundled icon").unwrap();
            }
        }
        private_create(&target.join(LOCAL_STAGE_MARKER))
            .unwrap()
            .write_all(b"source\n")
            .unwrap();
        let public = home.join(".local/bin/ceditor");
        let standalone = scenario == "standalone" || scenario == "preferred";
        let retained = scenario == "retained";
        let desktop = data.join(EDITOR_DESKTOP);
        fs::create_dir_all(desktop.parent().unwrap()).unwrap();
        let cache = desktop.with_file_name("mimeinfo.cache");
        let cache_for = |mime| format!("[MIME Cache]\n{mime}=io.github.cagents.ceditor.desktop;\n");
        let mut independent_assets = Vec::new();
        if retained {
            fs::copy(&editor, previous.join("bin/ceditor")).unwrap();
            let member = previous.join("share").join(EDITOR_DESKTOP);
            fs::create_dir_all(member.parent().unwrap()).unwrap();
            fs::write(member, "[Desktop Entry]\nMimeType=text/markdown;\n").unwrap();
            symlink(prefix.join("current/share").join(EDITOR_DESKTOP), &desktop).unwrap();
        }
        if scenario == "foreign" {
            let member = home
                .parent()
                .unwrap()
                .join("other-install/current/share")
                .join(EDITOR_DESKTOP);
            fs::create_dir_all(member.parent().unwrap()).unwrap();
            fs::write(&member, "[Desktop Entry]\nMimeType=text/markdown;\n").unwrap();
            symlink(member, &desktop).unwrap();
            independent_assets.push(desktop.clone());
        }
        let baseline = if retained {
            cache_for("text/markdown")
        } else if standalone || scenario == "foreign" {
            "[MIME Cache]\ntext/markdown=independent.desktop;\n".into()
        } else {
            "[MIME Cache]\n".into()
        };
        fs::write(&cache, &baseline).unwrap();
        if standalone {
            let source = home.join(".local/lib/ceditor/current/bin/ceditor");
            fs::create_dir_all(source.parent().unwrap()).unwrap();
            fs::write(&source, "#!/bin/sh\nprintf '%s\\n' standalone \"$1\"\n").unwrap();
            fs::set_permissions(&source, fs::Permissions::from_mode(0o755)).unwrap();
            fs::write(
                source.with_file_name(".ceditor-companions"),
                "ceditor companions v1\n",
            )
            .unwrap();
            if scenario == "preferred" {
                fs::write(
                    source
                        .parent()
                        .unwrap()
                        .parent()
                        .unwrap()
                        .join(".prefer-source"),
                    "",
                )
                .unwrap();
            }
            fs::create_dir_all(public.parent().unwrap()).unwrap();
            symlink(STANDALONE_EDITOR_LINK, &public).unwrap();
            fs::write(&desktop, "standalone desktop").unwrap();
            independent_assets.push(desktop.clone());
        }
        let launch = |edition| {
            let output = Command::new(&public).arg("one file.rs").output().unwrap();
            assert!(output.status.success(), "{output:?}");
            assert_eq!(
                String::from_utf8_lossy(&output.stdout),
                format!("{edition}\none file.rs\n")
            );
        };
        let switch = Selection::capture(&candidate)
            .unwrap()
            .prepare(&candidate)
            .unwrap();
        if standalone {
            launch("standalone");
        } else {
            assert!(!entry_exists(&public).unwrap());
        }
        assert!(!prefix.join(".ceditor-launcher").exists());
        assert_eq!(fs::read_to_string(&cache).unwrap(), baseline);
        if scenario == "interrupted" {
            switch.unwrap().commit().unwrap();
            complete_selection(None, &candidate).unwrap();
        } else if retained {
            assert!(publish_selection(switch, &candidate).unwrap());
            assert_eq!(fs::read_to_string(&cache).unwrap(), baseline);
            refresh_selected_editor_mime_database(&candidate);
        } else {
            complete_selection(switch, &candidate).unwrap();
        }
        launch(if scenario == "preferred" {
            "standalone"
        } else {
            "bundled"
        });
        assert!(target.join(LOCAL_SOURCE_MARKER).is_file());
        let selected_cache = if independent_assets.contains(&desktop) {
            baseline.clone()
        } else {
            cache_for("text/plain")
        };
        assert_eq!(fs::read_to_string(&cache).unwrap(), selected_cache);
        for member in EDITOR_ASSETS {
            let asset = data.join(member);
            if independent_assets.contains(&asset) {
                let content = if standalone {
                    "standalone desktop"
                } else {
                    "[Desktop Entry]\nMimeType=text/markdown;\n"
                };
                assert_eq!(fs::read_to_string(asset).unwrap(), content);
            } else {
                assert_eq!(
                    fs::read_link(asset).unwrap(),
                    prefix.join("current/share").join(member)
                );
            }
        }
        restore_current(&prefix, &target, &previous).unwrap();
        assert_eq!(fs::read_to_string(&cache).unwrap(), baseline);
        if retained {
            launch("bundled");
            assert_eq!(
                fs::read_link(&desktop).unwrap(),
                prefix.join("current/share").join(EDITOR_DESKTOP)
            );
            fs::write(&cache, "new selection's cache").unwrap();
            refresh_selected_editor_mime_database(&candidate);
            assert_eq!(fs::read_to_string(&cache).unwrap(), "new selection's cache");

            let switch = crate::install_guard::CurrentExchange::prepare(
                &prefix,
                Path::new("versions/candidate"),
                Path::new("versions/source"),
            )
            .unwrap();
            assert!(publish_selection(Some(switch), &candidate).unwrap());
            fs::write(data.join("supersede-during-refresh"), "").unwrap();
            refresh_selected_editor_mime_database(&candidate);
            assert_eq!(
                fs::read_link(prefix.join("current")).unwrap(),
                Path::new("versions/source")
            );
            assert_eq!(fs::read_to_string(&cache).unwrap(), baseline);
            return;
        }
        if standalone {
            assert_eq!(
                fs::read_link(&public).unwrap(),
                Path::new(STANDALONE_EDITOR_LINK)
            );
            launch("standalone");
        } else {
            assert!(!entry_exists(&public).unwrap());
        }
        for member in EDITOR_ASSETS {
            let asset = data.join(member);
            assert_eq!(
                entry_exists(&asset).unwrap(),
                independent_assets.contains(&asset)
            );
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn older_worker_launcher_cleanup_follows_its_locked_job() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        const FIXTURE: &str = "CAGENTS_EDITOR_ROLLBACK_FIXTURE";
        const JOB: &str = "fb882c28-3ef7-41d3-b00a-11f74c35fbf6";
        if let Some(root) = std::env::var_os(FIXTURE) {
            let prefix = PathBuf::from(root);
            let state = state_dir(&prefix).unwrap();
            assert!(matches!(acquire_lock(&state), Err(UpdateError::Busy)));
            let layout = |version: &str| InstallLayout {
                prefix: prefix.clone(),
                version_root: prefix.join("versions").join(version),
                version: version.into(),
            };
            let candidate = layout("new");
            let previous = layout("old");
            settle_editor_rollback(&state, &candidate, &previous, JOB).unwrap();
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let prefix = root.path();
        let home = prefix.join("home");
        let data = prefix.join("data");
        let runtime = prefix.join("runtime");
        fs::DirBuilder::new().mode(0o700).create(&runtime).unwrap();
        let public = home.join(".local/bin/ceditor");
        fs::create_dir_all(public.parent().unwrap()).unwrap();
        let launcher = prefix.join(".ceditor-launcher");
        let managed_launcher = "#!/bin/sh\n# cagents managed ceditor launcher v1\n# cagents ceditor launcher revision 2\n";
        fs::write(&launcher, managed_launcher).unwrap();
        symlink(&launcher, &public).unwrap();
        for version in ["old", "new"] {
            fs::create_dir_all(prefix.join("versions").join(version)).unwrap();
        }
        let state = state_dir(prefix).unwrap();
        let updater = acquire_lock(&state).unwrap();
        let mut job = UpdateJob {
            id: JOB.into(),
            version: "new".into(),
            phase: UpdatePhase::Installing,
            message: String::new(),
            log_path: state.join("update.log"),
            recorded_by: None,
            confirmation: None,
            refusal: None,
            in_flight: Vec::new(),
        };
        write_job(&state, &job).unwrap();
        symlink("versions/new", prefix.join("current")).unwrap();
        let lock = File::open(state.join("lock")).unwrap();
        let selector = thread::current().name().unwrap().to_owned();
        let run = || {
            after_update_lock(&lock)
                .arg(std::env::current_exe().unwrap())
                .args(["--exact", &selector, "--nocapture"])
                .env(FIXTURE, prefix)
                .env("HOME", &home)
                .env("XDG_DATA_HOME", &data)
                .env("XDG_RUNTIME_DIR", &runtime)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap()
        };
        let child = run();
        assert!(public.is_symlink());
        job.phase = UpdatePhase::Complete;
        write_job(&state, &job).unwrap();
        drop(updater);
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(public.is_symlink());

        let updater = acquire_lock(&state).unwrap();
        let child = run();
        symlink("versions/old", prefix.join(".rollback")).unwrap();
        fs::rename(prefix.join(".rollback"), prefix.join("current")).unwrap();
        job.phase = UpdatePhase::Failed;
        write_job(&state, &job).unwrap();
        drop(updater);
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(!public.is_symlink());
        assert!(!launcher.exists());

        let source = home.join(".local/lib/ceditor/current/bin/ceditor");
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        fs::write(&source, "source editor").unwrap();
        fs::set_permissions(&source, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(
            source.with_file_name(".ceditor-companions"),
            "ceditor companions v1\n",
        )
        .unwrap();
        fs::write(&launcher, managed_launcher).unwrap();
        symlink(&launcher, &public).unwrap();
        restore_editor_launchers(prefix, &home, &data);
        assert_eq!(
            fs::read_link(public).unwrap(),
            Path::new("../lib/ceditor/current/bin/ceditor")
        );
        assert!(!launcher.exists());
    }

    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "self-update is Linux-only: it relies on memfd seals and /proc"
    )]
    fn stopped_installed_candidate_rolls_back_only_without_a_live_writer() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        const ROOT: &str = "CAGENTS_INSTALLED_ROLLBACK_FIXTURE_ROOT";
        let Some(root) = std::env::var_os(ROOT) else {
            let root = tempfile::tempdir().unwrap();
            for member in ["runtime", "home"] {
                fs::create_dir(root.path().join(member)).unwrap();
                fs::set_permissions(root.path().join(member), fs::Permissions::from_mode(0o700))
                    .unwrap();
            }
            let selector = thread::current().name().unwrap().to_owned();
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &selector, "--nocapture", "--test-threads=1"])
                .env(ROOT, root.path())
                .env("XDG_RUNTIME_DIR", root.path().join("runtime"))
                .env("XDG_DATA_HOME", root.path().join("data"))
                .env("HOME", root.path().join("home"))
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            return;
        };
        let root = PathBuf::from(root);
        let old = root.join("versions/old");
        let candidate = root.join("versions/candidate");
        let layout = InstallLayout {
            prefix: root.clone(),
            version_root: candidate.clone(),
            version: "candidate".into(),
        };
        let published = Selection {
            current: candidate.clone(),
            previous_link: None,
        };
        for version in [&old, &candidate] {
            fs::create_dir_all(version.join("bin")).unwrap();
        }
        symlink("versions/candidate", root.join("current")).unwrap();
        fs::write(candidate.join("bin/ceditor"), "bundled editor").unwrap();
        let launcher = root.join(".ceditor-launcher");
        fs::write(
            &launcher,
            "#!/bin/sh\n# cagents managed ceditor launcher v1\n# cagents ceditor launcher revision 2\n",
        )
        .unwrap();
        let public = root.join("home/.local/bin/ceditor");
        fs::create_dir_all(public.parent().unwrap()).unwrap();
        symlink(&launcher, &public).unwrap();
        let desktop = root.join("data/applications/io.github.cagents.ceditor.desktop");
        fs::create_dir_all(desktop.parent().unwrap()).unwrap();
        symlink(
            root.join("current/share/applications/io.github.cagents.ceditor.desktop"),
            &desktop,
        )
        .unwrap();
        let icon = root.join("data/icons/hicolor/scalable/apps/io.github.cagents.ceditor.svg");
        fs::create_dir_all(icon.parent().unwrap()).unwrap();
        fs::write(&icon, "independent editor icon").unwrap();
        let cli = candidate.join("bin/cagents");
        fs::write(
            &cli,
            r#"#!/usr/bin/python3
import fcntl, os, pathlib, sys
assert os.environ['CAGENTS_DAEMON_LEASE_FD'] == '199'
assert 'FLOCK' in pathlib.Path('/proc/self/fdinfo/199').read_text()
fcntl.flock(199, fcntl.LOCK_EX | fcntl.LOCK_NB)
root=pathlib.Path(__file__).resolve().parents[3]
if sys.argv[1:] == ['daemon', 'store-schema']:
 print(23)
elif sys.argv[1:] == ['daemon', 'downgrade-store', '23']:
 if (root/'fail-conversion').exists(): sys.exit(1)
 (root/'converted').write_text('23')
else: raise AssertionError(sys.argv)
"#,
        )
        .unwrap();
        fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
        let paths = crate::daemon::RuntimePaths::discover().unwrap();
        fs::create_dir_all(&paths.directory).unwrap();
        fs::set_permissions(&paths.directory, fs::Permissions::from_mode(0o700)).unwrap();
        let mut stopped = Command::new("true").spawn().unwrap();
        let stopped_pid = stopped.id();
        stopped.wait().unwrap();
        let proof = crate::model::HostSessionProof {
            host_session_id: crate::model::HostSessionId::new("installed-rollback"),
            boot_id: crate::daemon::read_boot_id().unwrap(),
            host_incarnation: crate::model::HostIncarnation::new("installed-rollback"),
        };
        let metadata =
            |pid| serde_json::to_vec(&serde_json::json!({"pid":pid,"proof":proof})).unwrap();
        let mut lock = OpenOptions::new()
            .write(true)
            .read(true)
            .create_new(true)
            .mode(0o600)
            .open(&paths.lock)
            .unwrap();
        lock.write_all(&metadata(stopped_pid)).unwrap();
        let mut lease = crate::daemon::lease_handoff::LeaseHandoff::try_acquire(&paths).unwrap();
        let guard = crate::instance::UiUpdateGuard::acquire().unwrap();
        let schema = stopped_store_schema(&candidate, &guard, lease.as_ref().unwrap()).unwrap();
        assert_eq!(schema, 23);
        // Conversion failure must leave the only readable installation selected.
        fs::write(root.join("fail-conversion"), "fail").unwrap();
        assert!(
            rollback_stopped_candidate(
                &layout,
                &published,
                &old,
                Some(schema),
                true,
                &guard,
                &mut lease
            )
            .is_err()
        );
        assert_eq!(root.join("current").canonicalize().unwrap(), candidate);
        assert_eq!(public.read_link().unwrap(), launcher);
        assert!(desktop.is_symlink());
        // A command that never spawned cannot have converted the store; old
        // recovery must not depend on invoking that unavailable candidate.
        assert!(
            rollback_stopped_candidate(&layout, &published, &old, None, false, &guard, &mut lease,)
                .unwrap()
        );
        assert_eq!(root.join("current").canonicalize().unwrap(), old);
        assert!(!public.is_symlink());
        assert!(!desktop.is_symlink());
        assert!(!launcher.exists());
        assert_eq!(fs::read_to_string(icon).unwrap(), "independent editor icon");
        assert!(!root.join("converted").exists());
        fs::remove_file(root.join("current")).unwrap();
        symlink("versions/candidate", root.join("current")).unwrap();
        fs::remove_file(root.join("fail-conversion")).unwrap();
        // A live metadata owner keeps its matched installation and store.
        lock.seek(SeekFrom::Start(0)).unwrap();
        lock.set_len(0).unwrap();
        lock.write_all(&metadata(std::process::id())).unwrap();
        assert!(
            !rollback_stopped_candidate(
                &layout,
                &published,
                &old,
                Some(schema),
                true,
                &guard,
                &mut lease
            )
            .unwrap()
        );
        assert!(!root.join("converted").exists());
        // Once the new daemon is dead, retain the reservation through conversion
        // and atomically restore the authenticated old source's matched set.
        lock.seek(SeekFrom::Start(0)).unwrap();
        lock.set_len(0).unwrap();
        lock.write_all(&metadata(stopped_pid)).unwrap();
        assert!(
            rollback_stopped_candidate(
                &layout,
                &published,
                &old,
                Some(schema),
                true,
                &guard,
                &mut lease
            )
            .unwrap()
        );
        assert_eq!(root.join("current").canonicalize().unwrap(), old);
        assert_eq!(fs::read_to_string(root.join("converted")).unwrap(), "23");
        fs::remove_file(root.join("converted")).unwrap();
        // An independently changed current is rejected before store conversion.
        assert!(
            rollback_stopped_candidate(
                &layout,
                &published,
                &old,
                Some(schema),
                true,
                &guard,
                &mut lease
            )
            .is_err()
        );
        assert!(!root.join("converted").exists());
        let private = Selection {
            current: old.clone(),
            previous_link: Some(PathBuf::from("versions/old")),
        };
        assert!(
            rollback_stopped_candidate(
                &layout,
                &private,
                &old,
                Some(schema),
                true,
                &guard,
                &mut lease
            )
            .unwrap()
        );
        assert_eq!(root.join("current").canonicalize().unwrap(), old);
        assert_eq!(fs::read_to_string(root.join("converted")).unwrap(), "23");

        // Standby can publish the staged candidate before failing to bind
        // its serving socket. Restore only that exact selected candidate.
        fs::remove_file(root.join("current")).unwrap();
        symlink("versions/candidate", root.join("current")).unwrap();
        assert!(
            rollback_stopped_candidate(
                &layout,
                &private,
                &old,
                Some(schema),
                true,
                &guard,
                &mut lease,
            )
            .unwrap()
        );
        assert_eq!(root.join("current").canonicalize().unwrap(), old);
    }

    #[derive(Clone, Copy)]
    enum StartupPeer {
        Matched,
        OtherExecutable,
        OtherProof,
        ChangedLease,
        /// Reads each startup request and never answers it.
        Unanswered,
    }

    fn startup_fixture(
        states: Vec<crate::terminal_ipc::StartupState>,
        peer: StartupPeer,
        timeout: Duration,
    ) -> (Result<(), UpdateError>, usize) {
        startup_fixture_with_retained(states, peer, timeout, |_| None)
    }

    fn startup_fixture_with_retained(
        states: Vec<crate::terminal_ipc::StartupState>,
        peer: StartupPeer,
        timeout: Duration,
        retained: impl FnOnce(&crate::model::HostSessionProof) -> Option<crate::model::HostSessionProof>,
    ) -> (Result<(), UpdateError>, usize) {
        use crate::{
            model::{HostIncarnation, HostSessionId, HostSessionProof},
            terminal_ipc::{
                ClientEnvelope, ClientRequest, ServerEnvelope, ServerMessage, ServerResponse,
                StartupState, read_frame, write_frame,
            },
        };
        use std::{collections::VecDeque, os::unix::net::UnixStream};
        let root = tempfile::tempdir().unwrap();
        let socket = root.path().join("cagentsd.sock");
        let listener = crate::descriptor::bind(&socket).unwrap();
        let mut proof = HostSessionProof {
            host_session_id: HostSessionId::new("startup-probe"),
            boot_id: crate::daemon::read_boot_id().unwrap(),
            host_incarnation: HostIncarnation::new("startup-probe"),
        };
        let retained = retained(&proof);
        let mut lease = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(root.path().join("cagentsd.lock"))
            .unwrap();
        assert_eq!(unsafe { libc::flock(lease.as_raw_fd(), libc::LOCK_EX) }, 0);
        serde_json::to_writer(
            &mut lease,
            &serde_json::json!({"pid":std::process::id(),"proof":proof}),
        )
        .unwrap();
        if matches!(peer, StartupPeer::OtherProof) {
            proof.host_incarnation = HostIncarnation::new("another-startup");
        }
        let expected_proof = proof.clone();
        let lease_path = root.path().join("cagentsd.lock");
        let server = thread::spawn(move || {
            let (mut stream, _) = crate::descriptor::accept(&listener).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let reply = |stream: &mut UnixStream, id, response| match write_frame(
                stream,
                &ServerEnvelope {
                    version: crate::terminal_ipc::PROTOCOL_VERSION,
                    request_id: Some(id),
                    proof: proof.clone(),
                    message: ServerMessage::Response { response },
                },
            ) {
                Ok(()) => true,
                Err(crate::terminal_ipc::FrameError::Io(error))
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset
                    ) =>
                {
                    false
                }
                Err(error) => panic!("writing startup fixture reply: {error}"),
            };
            // A client whose deadline passed before it connected sends nothing.
            let Ok(Some(connect)) = read_frame::<ClientEnvelope>(&mut stream) else {
                return 0;
            };
            assert!(matches!(connect.request, ClientRequest::Connect { .. }));
            if !reply(
                &mut stream,
                connect.request_id,
                ServerResponse::Connected {
                    proof: proof.clone(),
                    resumed: Vec::new(),
                },
            ) {
                return 0;
            }
            let mut states = VecDeque::from(states);
            let mut requests = 0;
            loop {
                let request = match read_frame::<ClientEnvelope>(&mut stream) {
                    Ok(Some(request)) => request,
                    Ok(None) => break,
                    // The timeout intentionally closes the client, possibly
                    // with an unread status reply. Unix sockets may report a
                    // reset instead of EOF in that case.
                    Err(crate::terminal_ipc::FrameError::Io(error))
                        if error.kind() == std::io::ErrorKind::ConnectionReset =>
                    {
                        break;
                    }
                    Err(error) => panic!("reading startup fixture request: {error}"),
                };
                assert_eq!(request.request, ClientRequest::StartupState);
                if matches!(peer, StartupPeer::Unanswered) {
                    requests += 1;
                    continue;
                }
                let state = states
                    .pop_front()
                    .unwrap_or(StartupState::Restoring { awaiting: 1 });
                let finished = !matches!(state, StartupState::Restoring { .. });
                if matches!(peer, StartupPeer::ChangedLease) {
                    let mut changed = proof.clone();
                    changed.host_incarnation = HostIncarnation::new("replacement-owner");
                    fs::write(
                        &lease_path,
                        serde_json::to_vec(&serde_json::json!({
                            "pid": std::process::id(), "proof": changed
                        }))
                        .unwrap(),
                    )
                    .unwrap();
                }
                requests += 1;
                if !reply(
                    &mut stream,
                    request.request_id,
                    ServerResponse::StartupState(state),
                ) || finished
                {
                    break;
                }
            }
            requests
        });
        let executable = if matches!(peer, StartupPeer::OtherExecutable) {
            PathBuf::from("/another-installation/bin/cagentsd")
        } else {
            std::env::current_exe().unwrap()
        };
        let result = confirm_daemon_ready_at(
            &socket,
            &executable,
            None,
            retained.as_ref(),
            Instant::now() + timeout,
        )
        .map(|verified| assert_eq!(verified, expected_proof));
        // A client whose deadline passed before it connected left the
        // fixture waiting to accept; this connection ends that wait.
        drop(UnixStream::connect(&socket));
        (result, server.join().unwrap())
    }

    #[test]
    fn matched_service_must_finish_restoring_before_update_success() {
        use crate::terminal_ipc::StartupState;
        let (result, requests) = startup_fixture(
            vec![StartupState::Restoring { awaiting: 1 }, StartupState::Ready],
            StartupPeer::Matched,
            Duration::from_secs(3),
        );
        result.unwrap();
        assert_eq!(requests, 2);
    }

    #[test]
    fn listening_service_with_retained_ownership_is_an_update_failure() {
        use crate::terminal_ipc::StartupState;
        let (result, requests) = startup_fixture(
            vec![StartupState::Retained {
                detail: "The console could not reconnect".into(),
            }],
            StartupPeer::Matched,
            Duration::from_secs(3),
        );
        let error = result.unwrap_err().to_string();
        assert!(error.contains("could not restore all panes"), "{error}");
        assert!(error.contains("The console could not reconnect"), "{error}");
        assert!(
            error.contains("Existing work and recovery records were kept"),
            "{error}"
        );
        assert_eq!(requests, 1);
    }

    #[test]
    fn another_executable_or_daemon_proof_cannot_satisfy_restoration() {
        for peer in [
            StartupPeer::OtherExecutable,
            StartupPeer::OtherProof,
            StartupPeer::ChangedLease,
        ] {
            let (result, requests) = startup_fixture(
                vec![crate::terminal_ipc::StartupState::Ready],
                peer,
                Duration::from_secs(3),
            );
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("terminal service changed")
            );
            assert_eq!(
                requests,
                usize::from(matches!(peer, StartupPeer::ChangedLease))
            );
        }
    }

    #[test]
    fn window_retry_accepts_only_the_recorded_retained_daemon() {
        use crate::terminal_ipc::StartupState;

        let (result, requests) = startup_fixture_with_retained(
            vec![StartupState::Ready],
            StartupPeer::OtherExecutable,
            Duration::from_secs(3),
            |proof| Some(proof.clone()),
        );
        result.unwrap();
        assert_eq!(requests, 1);

        let (result, requests) = startup_fixture_with_retained(
            vec![StartupState::Ready],
            StartupPeer::OtherExecutable,
            Duration::from_secs(3),
            |proof| {
                let mut other = proof.clone();
                other.host_incarnation = "changed".into();
                Some(other)
            },
        );
        assert!(result.is_err());
        assert_eq!(requests, 0);
    }

    #[test]
    fn a_service_that_remains_restoring_has_a_bounded_failure() {
        // Long enough that a loaded host still answers a request before it;
        // the failure is the same wherever the deadline lands.
        let (result, requests) =
            startup_fixture(vec![], StartupPeer::Matched, Duration::from_secs(2));
        let error = result.unwrap_err().to_string();
        assert!(
            error.contains(
                "Timed out confirming restored panes: the terminal service is still restoring saved panes"
            ),
            "{error}"
        );
        assert!(requests > 0);
    }

    #[test]
    fn a_deadline_that_expires_during_a_request_is_a_timeout() {
        let (result, requests) =
            startup_fixture(vec![], StartupPeer::Unanswered, Duration::from_millis(200));
        let error = result.unwrap_err().to_string();
        assert!(
            error.starts_with("Timed out confirming restored panes. "),
            "{error}"
        );
        assert!(requests <= 1);
    }

    fn run_captured(
        script: &str,
    ) -> (
        Result<(), crate::install_guard::DaemonStartError>,
        String,
        Option<String>,
    ) {
        let state = tempfile::tempdir().unwrap();
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]);
        let output = StartupOutput::create(state.path()).unwrap();
        output.attach(&mut command).unwrap();
        let started =
            crate::install_guard::wait_daemon_start(&mut command, Duration::from_secs(10));
        let mut log = Vec::new();
        let reason = output.record(&mut log);
        // Captures are unlinked: nothing is left in the job's state directory.
        assert_eq!(fs::read_dir(state.path()).unwrap().count(), 0);
        (started, String::from_utf8(log).unwrap(), reason)
    }

    #[test]
    fn failed_startup_logs_its_envelope_and_names_the_reason() {
        let (started, log, reason) = run_captured(
            r#"echo 'partial stdout'
echo 'cagents: 1 retained native conversation could not be reattached' >&2
echo '{"ok":false,"error":{"kind":"daemon_start","message":"could not verify the running cagents daemon: daemon response deadline expired","details":null}}' >&2
exit 1"#,
        );
        let failure = started.unwrap_err();
        assert!(failure.spawned);
        assert!(
            log.contains("Startup command stdout:\npartial stdout"),
            "{log}"
        );
        assert!(
            log.contains("Startup command stderr:\ncagents: 1 retained"),
            "{log}"
        );
        assert!(log.contains(r#""kind":"daemon_start""#), "{log}");
        let reason = reason.unwrap();
        assert_eq!(
            reason,
            "could not verify the running cagents daemon: daemon response deadline expired"
        );
        assert_eq!(
            startup_failure(&failure.error, Some(&reason), false).to_string(),
            "The matched daemon startup command failed (exit status: 1). It reported: could not \
             verify the running cagents daemon: daemon response deadline expired. Check cagents \
             daemon status before retrying the update."
        );
        assert_eq!(
            startup_failure(&failure.error, Some(&reason), true).to_string(),
            "The installed version's terminal service is running, but its startup command did \
             not confirm it. The matched daemon startup command failed (exit status: 1). It \
             reported: could not verify the running cagents daemon: daemon response deadline \
             expired. Check cagents daemon status before retrying the update."
        );
    }

    #[test]
    fn startup_success_keeps_its_envelope_in_the_log() {
        let (started, log, reason) =
            run_captured(r#"echo '{"ok":true,"command":"daemon.start","data":{"running":true}}'"#);
        started.unwrap();
        assert!(
            log.contains(
                r#"Startup command stdout:
{"ok":true,"command":"daemon.start""#
            ),
            "{log}"
        );
        assert!(!log.contains("stderr"), "{log}");
        assert_eq!(reason, None);
    }

    #[test]
    fn startup_capture_is_bounded_and_falls_back_to_the_last_stderr_line() {
        let (started, log, reason) = run_captured(
            "head -c 100000 /dev/zero | tr '\\0' x; printf 'first\\ncagents: last \\033[31mline\\n' >&2; exit 2",
        );
        assert!(started.is_err());
        assert!(log.contains(&format!("[truncated after {STARTUP_OUTPUT_LIMIT} bytes]")));
        assert!(
            log.len() < 2 * STARTUP_OUTPUT_LIMIT as usize,
            "{}",
            log.len()
        );
        assert_eq!(reason.as_deref(), Some("last  [31mline"));
        let long = "y".repeat(2 * STARTUP_REASON_LIMIT);
        let bounded = failure_reason(&long).unwrap();
        assert_eq!(bounded.chars().count(), STARTUP_REASON_LIMIT + 1);
        assert!(bounded.ends_with('…'));
    }

    #[test]
    fn budget_failure_keeps_its_own_guidance() {
        let error = io::Error::new(
            io::ErrorKind::TimedOut,
            "The matched terminal service exceeded its startup budget; its original command was retained until its actual wait completed. Check cagents daemon status before retrying",
        );
        assert_eq!(
            startup_failure(&error, None, true).to_string(),
            "The installed version's terminal service is running, but its startup command did \
             not confirm it. The matched terminal service exceeded its startup budget; its \
             original command was retained until its actual wait completed. Check cagents \
             daemon status before retrying."
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn overdue_startup_reports_once_without_releasing_original_child_or_fences() {
        use std::os::unix::fs::PermissionsExt;
        const ROOT: &str = "CAGENTS_STARTUP_PROGRESS_FIXTURE_ROOT";
        const MODE: &str = "CAGENTS_STARTUP_PROGRESS_FIXTURE_MODE";
        fn dummy(root: &Path, label: &str) -> Command {
            let mut command = Command::new("/usr/bin/python3");
            command.args(["-u", "-c", "import os,pathlib,sys,time\nroot=pathlib.Path(sys.argv[1]); label=sys.argv[2]\nready=root/(label+'-ready.tmp'); ready.write_text(str(os.getpid())); ready.replace(root/(label+'-ready'))\ndeadline=time.monotonic()+10\nwhile not (root/(label+'-release')).exists():\n if time.monotonic()>=deadline: sys.exit(7)\n time.sleep(.005)\n(root/(label+'-finished')).write_text('natural exit')"]);
            command.arg(root).arg(label).current_dir(root);
            command
        }
        if let Some(root) = std::env::var_os(ROOT) {
            let root = PathBuf::from(root);
            let mode = std::env::var(MODE).unwrap();
            let state = root.join("state");
            let _job_lock = acquire_lock(&state).unwrap();
            let guard = crate::instance::UiUpdateGuard::acquire().unwrap();
            let runtime = crate::instance::runtime_directory().unwrap();
            let fences: Vec<_> = fs::read_dir(&runtime)
                .unwrap()
                .map(|row| row.unwrap().path())
                .filter(|path| {
                    path.file_name()
                        .unwrap()
                        .to_string_lossy()
                        .ends_with(".update")
                })
                .collect();
            assert_eq!(fences.len(), 1);
            fs::write(root.join("fence-path"), fences[0].to_str().unwrap()).unwrap();
            let mut job = UpdateJob {
                id: uuid::Uuid::new_v4().to_string(),
                version: "0.1.3+local.fixture".into(),
                phase: UpdatePhase::Installing,
                message: "Starting the installed application".into(),
                log_path: root.join("update.log"),
                confirmation: None,
                refusal: None,
                in_flight: Vec::new(),
                recorded_by: None,
            };
            write_job(&state, &job).unwrap();
            if mode == "write-error" {
                fs::remove_file(state.join("status.json")).unwrap();
                fs::create_dir(state.join("status.json")).unwrap();
            }
            let mut command = dummy(&root, "startup");
            guard.inherit_for_install(&mut command).unwrap();
            let result = if mode == "panic" {
                struct PanicOnDrop;
                impl Drop for PanicOnDrop {
                    fn drop(&mut self) {
                        panic!("panic payload must not be dropped");
                    }
                }
                crate::install_guard::wait_daemon_start_with_progress(
                    &mut command,
                    Duration::from_millis(10),
                    || {
                        fs::write(root.join("reporter-entered"), b"once").unwrap();
                        std::panic::panic_any(PanicOnDrop);
                    },
                )
            } else {
                wait_for_daemon_start(&mut command, Duration::from_millis(10), &state, &mut job)
            };
            let error = result.unwrap_err();
            assert!(error.spawned);
            assert_eq!(error.error.kind(), io::ErrorKind::TimedOut);
            let pid: i32 = fs::read_to_string(root.join("startup-ready"))
                .unwrap()
                .parse()
                .unwrap();
            assert!(
                !Path::new(&format!("/proc/{pid}")).exists(),
                "returned before original reap"
            );
            if mode == "write-error" {
                assert!(
                    error
                        .error
                        .to_string()
                        .contains("Could not record the waiting status")
                );
            }
            if mode == "panic" {
                assert!(
                    error
                        .error
                        .to_string()
                        .contains("startup progress reporter panicked")
                );
            }
            fs::write(root.join("after-wait"), error.error.to_string()).unwrap();
            drop(guard);
            return;
        }
        struct Original {
            child: std::process::Child,
            release: PathBuf,
        }
        impl Drop for Original {
            fn drop(&mut self) {
                let _ = fs::write(&self.release, b"release");
                let _ = self.child.wait();
            }
        }
        let selector = thread::current().name().unwrap().to_owned();
        for mode in ["durable", "write-error", "panic"] {
            let root = tempfile::tempdir().unwrap();
            for name in ["state", "runtime"] {
                let path = root.path().join(name);
                fs::create_dir(&path).unwrap();
                fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
            }
            let mut neighbor = Original {
                child: dummy(root.path(), "neighbor").spawn().unwrap(),
                release: root.path().join("neighbor-release"),
            };
            let stdout = root.path().join("caller.stdout");
            let stderr = root.path().join("caller.stderr");
            let mut caller = Original {
                child: Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", &selector, "--nocapture", "--test-threads=1"])
                    .env(ROOT, root.path())
                    .env(MODE, mode)
                    .env("XDG_RUNTIME_DIR", root.path().join("runtime"))
                    .stdin(Stdio::null())
                    .stdout(File::create(&stdout).unwrap())
                    .stderr(File::create(&stderr).unwrap())
                    .spawn()
                    .unwrap(),
                release: root.path().join("startup-release"),
            };
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let report_ready = match mode {
                    "durable" => fs::read(root.path().join("state/status.json"))
                        .ok()
                        .and_then(|bytes| serde_json::from_slice::<UpdateJob>(&bytes).ok())
                        .is_some_and(|job| {
                            job.phase == UpdatePhase::Installing
                                && job.message == WAITING_FOR_STARTUP
                        }),
                    "write-error" => fs::read_to_string(&stderr)
                        .unwrap()
                        .contains(WAITING_FOR_STARTUP),
                    "panic" => root.path().join("reporter-entered").exists(),
                    _ => unreachable!(),
                };
                if report_ready
                    && root.path().join("startup-ready").exists()
                    && root.path().join("neighbor-ready").exists()
                {
                    break;
                }
                assert!(
                    caller.child.try_wait().unwrap().is_none(),
                    "reporter abandoned original custody in {mode}"
                );
                assert!(
                    Instant::now() < deadline,
                    "no before-release progress in {mode}"
                );
                thread::sleep(Duration::from_millis(5));
            }
            let pid: i32 = fs::read_to_string(root.path().join("startup-ready"))
                .unwrap()
                .parse()
                .unwrap();
            let process = crate::daemon::holder_registry::Process::read(pid).unwrap();
            let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) } as i32;
            assert!(fd >= 0);
            let pin = unsafe { File::from_raw_fd(fd) };
            let mut ready = libc::pollfd {
                fd: pin.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            assert_eq!(unsafe { libc::poll(&mut ready, 1, 0) }, 0);
            assert!(process.is_current() && caller.child.try_wait().unwrap().is_none());
            assert!(neighbor.child.try_wait().unwrap().is_none());
            assert!(!root.path().join("after-wait").exists());
            let fence = PathBuf::from(fs::read_to_string(root.path().join("fence-path")).unwrap());
            let inherited = fs::metadata(format!("/proc/{pid}/fd/197")).unwrap();
            let original = fs::metadata(&fence).unwrap();
            assert_eq!(
                (inherited.dev(), inherited.ino()),
                (original.dev(), original.ino())
            );
            for path in [&fence, &root.path().join("state/lock")] {
                let file = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(path)
                    .unwrap();
                assert_eq!(
                    unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
                    -1,
                    "fence released before original wait in {mode}"
                );
                assert_eq!(io::Error::last_os_error().kind(), io::ErrorKind::WouldBlock);
            }
            fs::write(&caller.release, b"natural exit").unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            let status = loop {
                if let Some(status) = caller.child.try_wait().unwrap() {
                    break status;
                }
                assert!(
                    Instant::now() < deadline,
                    "original caller did not settle in {mode}"
                );
                thread::sleep(Duration::from_millis(5));
            };
            let bytes = fs::read(&stdout).unwrap();
            let errors = fs::read(&stderr).unwrap();
            assert!(bytes.len() + errors.len() < 256 * 1024);
            assert!(
                status.success(),
                "{mode}: {}\n{}",
                String::from_utf8_lossy(&bytes),
                String::from_utf8_lossy(&errors)
            );
            assert!(String::from_utf8_lossy(&bytes).contains("1 passed; 0 failed"));
            if mode != "panic" {
                assert_eq!(
                    String::from_utf8_lossy(&errors)
                        .matches(WAITING_FOR_STARTUP)
                        .count(),
                    1
                );
            }
            assert!(root.path().join("after-wait").exists());
            assert_eq!(
                fs::read_to_string(root.path().join("startup-finished")).unwrap(),
                "natural exit"
            );
            assert!(!process.is_current());
            assert_eq!(unsafe { libc::poll(&mut ready, 1, 0) }, 1);
            assert!(
                neighbor.child.try_wait().unwrap().is_none(),
                "unrelated original was reaped or stopped"
            );
            for path in [&fence, &root.path().join("state/lock")] {
                let file = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(path)
                    .unwrap();
                assert_eq!(
                    unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
                    0
                );
            }
            fs::write(&neighbor.release, b"natural exit").unwrap();
            assert!(neighbor.child.wait().unwrap().success());
            assert_eq!(
                fs::read_to_string(root.path().join("neighbor-finished")).unwrap(),
                "natural exit"
            );
        }
    }

    #[test]
    fn local_identity_includes_the_dictation_helper_when_shipped() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        for version in [
            "0.1.3+local.before",
            "0.1.3+local.with-helper",
            "0.2.0",
            "0.2.0+local.build",
        ] {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path().join(version);
            let bin = root.join("bin");
            fs::create_dir_all(&bin).unwrap();
            for &binary in CORE_PROGRAMS {
                fs::write(bin.join(binary), b"first build").unwrap();
            }

            if version == "0.1.3+local.with-helper" {
                let notices = root.join(DICTATION_NOTICES);
                fs::create_dir_all(notices.parent().unwrap()).unwrap();
                fs::write(notices, b"dictation notices").unwrap();
            }
            let candidate = Candidate::Local(&root);
            if version == "0.1.3+local.before" {
                assert!(stamp(&root).is_ok());
                assert!(candidate.digest().is_ok());
            } else {
                assert!(stamp(&root).is_err());
                assert!(candidate.digest().is_err());
            }

            write_dictation_fixture(&bin);
            let helper = bin.join(DICTATION_BINARY);
            let before = stamp(&root).unwrap();
            let identity = candidate.digest().unwrap();
            let daemon = fs::metadata(bin.join(DAEMON_BINARY)).unwrap();
            assert_eq!(before.daemon_inode(), (daemon.dev(), daemon.ino()));

            let replacement = bin.join("replacement");
            fs::write(&replacement, b"another dictation").unwrap();
            fs::set_permissions(&replacement, fs::Permissions::from_mode(0o755)).unwrap();
            fs::rename(replacement, &helper).unwrap();
            assert!(stamp(&root).unwrap() != before);
            assert_ne!(candidate.digest().unwrap(), identity);

            fs::set_permissions(&helper, fs::Permissions::from_mode(0o644)).unwrap();
            assert!(stamp(&root).is_err());
            assert!(candidate.digest().is_err());
            fs::remove_file(&helper).unwrap();
            symlink("cagents", &helper).unwrap();
            assert!(stamp(&root).is_err());
            assert!(candidate.digest().is_err());
        }
    }

    #[test]
    fn replacing_one_binary_invalidates_the_confirmed_matched_set() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("0.1.3+local.same-name");
        fs::create_dir_all(root.join("bin")).unwrap();
        for &binary in CORE_PROGRAMS {
            fs::write(root.join("bin").join(binary), b"first build").unwrap();
        }
        let original_stamp = stamp(&root).unwrap();
        let original_identity = Candidate::Local(&root).digest().unwrap();
        let replacement = root.join("bin/replacement");
        fs::write(&replacement, b"other build").unwrap();
        fs::rename(replacement, root.join("bin/cagentsd")).unwrap();
        assert!(stamp(&root).unwrap() != original_stamp);
        assert_ne!(Candidate::Local(&root).digest().unwrap(), original_identity);
        // A different target behind an unchanged version name cannot borrow
        // the previous confirmation through a symlink either.
        fs::remove_file(root.join("bin/cagentsd")).unwrap();
        std::os::unix::fs::symlink("cagents", root.join("bin/cagentsd")).unwrap();
        assert!(stamp(&root).is_err());
    }
}
