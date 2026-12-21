//! Claude Code's workspace trust for projects the reader registered.
//!
//! Claude Code runs a project's MCP `headersHelper`, and honors other
//! project-scoped settings, only once the workspace is trusted: its global
//! configuration (`.claude.json` in the configuration home) records
//! `projects[<root>].hasTrustDialogAccepted: true`. Claude records that when
//! a person accepts its trust dialog, which no conversation cagents starts
//! ever shows. Registering the project in cagents is the reader's trust
//! decision, so a launch into a registered project records it in the
//! configuration that launch reads.
//!
//! The key is the root Claude Code itself looks up: the checkout's primary
//! working tree, so one record covers every linked worktree of the
//! repository, or a plain folder's own directory. Only a directory inside a
//! registered project is ever recorded.
//!
//! Claude Code rewrites the file often. A change is made as Claude makes its
//! own: under its lock directory (`<file>.lock`, created with `mkdir`), from
//! the file re-read under that lock, and by an atomic rename that keeps the
//! file's permissions. A running Claude can still rewrite the file without
//! that lock, so the file is read once more just before the rename, and the
//! change is redone from that if it moved. Everything else in the file is
//! preserved byte for byte, member order included.

use std::{
    ffi::OsString,
    fs, io,
    io::Write,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    time::Duration,
};

use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{MapAccess, Visitor},
    ser::SerializeMap,
};
use serde_json::value::RawValue;

use crate::{model::ProjectKind, workspace_model::ModelProject};

const TRUST_ACCEPTED: &str = "hasTrustDialogAccepted";

/// Claude Code retries its own configuration lock for about this long. A
/// launch waits no longer for it: the next launch records what this one
/// could not.
const LOCK_WAITS: [Duration; 6] = [
    Duration::from_millis(5),
    Duration::from_millis(10),
    Duration::from_millis(20),
    Duration::from_millis(40),
    Duration::from_millis(80),
    Duration::from_millis(160),
];

/// How many times a change is redone when the file moves under it.
const ATTEMPTS: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recorded {
    /// The configuration already trusted the directory.
    Already,
    /// The trust was added to the configuration.
    Written,
    /// There is no configuration to add it to. Claude creates its own on its
    /// first run, and a later launch records the trust in it.
    NoConfiguration,
}

/// The global configuration Claude Code reads when started in `cwd` with
/// `environment`, chosen as Claude Code chooses it: `.claude.json` in
/// `CLAUDE_CONFIG_DIR`, or else in `HOME` (with its `-custom-oauth` suffix
/// when `CLAUDE_CODE_CUSTOM_OAUTH_URL` is set), unless the legacy `.config.json`
/// in its configuration home is still the one in use.
pub fn configuration(
    cwd: &Path,
    environment: impl Fn(&str) -> Option<OsString>,
) -> Option<PathBuf> {
    let variable = |name: &str| environment(name).filter(|value| !value.is_empty());
    let configured = variable("CLAUDE_CONFIG_DIR").map(|directory| cwd.join(directory));
    let home = variable("HOME").map(|home| cwd.join(home));
    let suffix = if variable("CLAUDE_CODE_CUSTOM_OAUTH_URL").is_some() {
        "-custom-oauth"
    } else {
        ""
    };
    let current = configured
        .as_ref()
        .or(home.as_ref())?
        .join(format!(".claude{suffix}.json"));
    let legacy = match configured {
        Some(directory) => directory,
        None => home?.join(".claude"),
    }
    .join(".config.json");
    let path = if legacy_in_use(&legacy, &current) {
        legacy
    } else {
        current
    };
    path.is_absolute().then_some(path)
}

/// Whether Claude Code still reads its legacy configuration in place of
/// `current`, by the rules it decides that with.
fn legacy_in_use(legacy: &Path, current: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    const WRITABLE: u32 = 0o222;
    let Ok(old) = fs::metadata(legacy) else {
        return false;
    };
    if !old.is_file() || (old.len() == 0 && old.mode() & WRITABLE == 0) {
        return false;
    }
    let new = match fs::metadata(current) {
        Ok(new) => Some(new),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return true,
        Err(_) if old.len() == 0 => return true,
        Err(_) => None,
    };
    if old.len() > 0 {
        return true;
    }
    new.is_some_and(|new| {
        new.is_file() && new.len() == 0 && new.mode() & WRITABLE == 0 && new.nlink() == 1
    })
}

/// The directory Claude Code looks its trust up under for a session started
/// in `cwd`, when `cwd` is inside one of the registered `projects`.
///
/// A checkout belongs to the registered Git project whose common directory
/// it shares, or to a registered folder that is that repository's primary
/// working tree; Claude keys every checkout of a repository by its primary
/// working tree. A primary working tree counts only when its `.git` is the
/// repository's own directory, not a file or link that borrows a registered
/// repository's. Outside any checkout, only a registered folder itself is
/// trusted. A repository nested in a registered project is a project of its
/// own, and is not trusted with it.
pub fn trusted_directory(cwd: &Path, projects: &[ModelProject]) -> Option<PathBuf> {
    let directory = fs::canonicalize(cwd).ok()?;
    let registered = |kind: ProjectKind, path: &Path| {
        projects
            .iter()
            .any(|project| project.kind == kind && project.repository == path)
    };
    let checkout = directory.ancestors().find_map(|ancestor| {
        crate::project_location::git_directories(ancestor).map(|git| (ancestor, git))
    });
    match checkout {
        Some((checkout, git)) => {
            let primary = if git.private == git.common {
                let marker = checkout.join(".git");
                let own = fs::symlink_metadata(&marker).is_ok_and(|metadata| metadata.is_dir());
                if !own || marker != git.common {
                    return None;
                }
                checkout.to_path_buf()
            } else {
                match git.common.parent() {
                    Some(primary) if git.common.file_name().is_some_and(|name| name == ".git") => {
                        primary.to_path_buf()
                    }
                    _ => git.common.clone(),
                }
            };
            (registered(ProjectKind::Git, &git.common) || registered(ProjectKind::Folder, &primary))
                .then_some(primary)
        }
        None => registered(ProjectKind::Folder, &directory).then_some(directory),
    }
}

/// Records in `configuration` that Claude Code may trust `directory`.
pub fn record(configuration: &Path, directory: &Path) -> io::Result<Recorded> {
    record_with(configuration, directory, &LOCK_WAITS)
}

fn record_with(
    configuration: &Path,
    directory: &Path,
    lock_waits: &[Duration],
) -> io::Result<Recorded> {
    let key = directory.to_str().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "Claude Code cannot record trust for a directory whose path is not UTF-8",
        )
    })?;
    let Some((current, _)) = read(configuration)? else {
        return Ok(Recorded::NoConfiguration);
    };
    if trusting(&current, key)?.is_none() {
        return Ok(Recorded::Already);
    }
    let configuration = &fs::canonicalize(configuration)?;
    let _lock = ConfigurationLock::acquire(configuration, lock_waits)?;
    for _ in 0..ATTEMPTS {
        let Some((current, mode)) = read(configuration)? else {
            return Ok(Recorded::NoConfiguration);
        };
        let Some(trusted) = trusting(&current, key)? else {
            return Ok(Recorded::Already);
        };
        if replace(configuration, &current, &trusted, mode)? {
            return Ok(Recorded::Written);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::WouldBlock,
        "Claude Code kept rewriting its configuration",
    ))
}

fn read(configuration: &Path) -> io::Result<Option<(Vec<u8>, u32)>> {
    match fs::symlink_metadata(configuration) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Claude Code's configuration is a link, which cagents does not replace",
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    }
    let Some(file) = super::open_configuration(configuration)? else {
        return Ok(None);
    };
    let mode = file.metadata()?.permissions().mode() & 0o7777;
    Ok(Some((super::read_open_configuration(file)?, mode)))
}

/// `document` with `key` trusted, or `None` when it already is.
fn trusting(document: &[u8], key: &str) -> io::Result<Option<Vec<u8>>> {
    let invalid = |_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "Claude Code's configuration is not a JSON object of projects",
        )
    };
    let mut root: Members = serde_json::from_slice(document).map_err(invalid)?;
    let project = root
        .object("projects")
        .map_err(invalid)?
        .object(key)
        .map_err(invalid)?;
    if project.raw(TRUST_ACCEPTED) == Some("true") {
        return Ok(None);
    }
    let accepted = RawValue::from_string("true".to_owned()).map_err(invalid)?;
    project.set(TRUST_ACCEPTED, Member::Raw(accepted));
    let mut trusted = serde_json::to_vec_pretty(&root).map_err(invalid)?;
    if document.ends_with(b"\n") {
        trusted.push(b'\n');
    }
    Ok(Some(trusted))
}

/// Replaces `configuration`, last read as `read`, with `contents`; `false`
/// when it changed since, and is left as it now is.
fn replace(configuration: &Path, read: &[u8], contents: &[u8], mode: u32) -> io::Result<bool> {
    let parent = configuration
        .parent()
        .ok_or_else(|| io::Error::other("Claude Code's configuration has no directory"))?;
    let mut temporary = tempfile::Builder::new()
        .prefix(".claude.json.cagents-")
        .tempfile_in(parent)?;
    temporary
        .as_file()
        .set_permissions(fs::Permissions::from_mode(mode))?;
    temporary.write_all(contents)?;
    temporary.as_file().sync_all()?;
    if self::read(configuration)?.is_none_or(|(now, _)| now != read) {
        return Ok(false);
    }
    temporary
        .persist(configuration)
        .map_err(|error| error.error)?;
    if let Err(error) = fs::File::open(parent).and_then(|directory| directory.sync_all()) {
        tracing::warn!(
            kind = ?error.kind(),
            "Cannot flush the directory of Claude Code's configuration"
        );
    }
    Ok(true)
}

/// Claude Code's own configuration lock: a directory beside the file, held
/// for as long as it exists. Claude takes over a lock it finds stale, so the
/// lock is removed only while it is still the directory this one created.
struct ConfigurationLock {
    path: PathBuf,
    identity: (u64, u64),
}

impl ConfigurationLock {
    fn acquire(configuration: &Path, waits: &[Duration]) -> io::Result<Self> {
        let mut path = configuration.as_os_str().to_owned();
        path.push(".lock");
        let path = PathBuf::from(path);
        let mut waits = waits.iter();
        loop {
            match fs::create_dir(&path) {
                Ok(()) => {
                    return match identity(&path) {
                        Ok(identity) => Ok(Self { path, identity }),
                        Err(error) => {
                            let _ = fs::remove_dir(&path);
                            Err(error)
                        }
                    };
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    let Some(wait) = waits.next() else {
                        return Err(io::Error::new(
                            io::ErrorKind::WouldBlock,
                            "Claude Code kept its configuration locked",
                        ));
                    };
                    std::thread::sleep(*wait);
                }
                Err(error) => return Err(error),
            }
        }
    }
}

impl Drop for ConfigurationLock {
    fn drop(&mut self) {
        if identity(&self.path).is_ok_and(|identity| identity == self.identity) {
            let _ = fs::remove_dir(&self.path);
        }
    }
}

fn identity(path: &Path) -> io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let metadata = fs::symlink_metadata(path)?;
    Ok((metadata.dev(), metadata.ino()))
}

/// A JSON object's members in their written order, each kept as written
/// unless it was opened for a change.
#[derive(Default)]
struct Members(Vec<(String, Member)>);

enum Member {
    Raw(Box<RawValue>),
    Object(Members),
}

impl Members {
    /// The object under `key`, created empty if absent. A repeated key
    /// resolves to its last occurrence, as `JSON.parse` reads it.
    fn object(&mut self, key: &str) -> serde_json::Result<&mut Members> {
        let index = match self.0.iter().rposition(|(name, _)| name == key) {
            Some(index) => index,
            None => {
                self.0
                    .push((key.to_owned(), Member::Object(Members::default())));
                self.0.len() - 1
            }
        };
        let member = &mut self.0[index].1;
        if let Member::Raw(raw) = member {
            *member = Member::Object(serde_json::from_str(raw.get())?);
        }
        match member {
            Member::Object(members) => Ok(members),
            Member::Raw(_) => unreachable!("opened above"),
        }
    }

    fn raw(&self, key: &str) -> Option<&str> {
        match self.0.iter().rev().find(|(name, _)| name == key)?.1 {
            Member::Raw(ref raw) => Some(raw.get()),
            Member::Object(_) => None,
        }
    }

    fn set(&mut self, key: &str, value: Member) {
        match self.0.iter().rposition(|(name, _)| name == key) {
            Some(index) => self.0[index].1 = value,
            None => self.0.push((key.to_owned(), value)),
        }
    }
}

impl<'de> Deserialize<'de> for Members {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct MembersVisitor;

        impl<'de> Visitor<'de> for MembersVisitor {
            type Value = Members;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("a JSON object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Members, A::Error> {
                let mut members = Vec::with_capacity(map.size_hint().unwrap_or(0));
                while let Some((name, value)) = map.next_entry::<String, Box<RawValue>>()? {
                    members.push((name, Member::Raw(value)));
                }
                Ok(Members(members))
            }
        }

        deserializer.deserialize_map(MembersVisitor)
    }
}

impl Serialize for Members {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (name, member) in &self.0 {
            match member {
                Member::Raw(raw) => map.serialize_entry(name, raw)?,
                Member::Object(members) => map.serialize_entry(name, members)?,
            }
        }
        map.end()
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    /// As Claude Code writes it: `JSON.stringify(config, null, 2)`.
    const CONFIGURATION: &str = r#"{
  "numStartups": 12,
  "tipsHistory": {
    "new-user-warmup": 1,
    "théme": "\u00e9"
  },
  "projects": {
    "/elsewhere": {
      "allowedTools": [],
      "hasTrustDialogAccepted": false,
      "lastCost": 0.12345678901234567
    }
  },
  "cachedLimit": 18446744073709551616
}"#;

    fn project(kind: ProjectKind, repository: &Path) -> ModelProject {
        ModelProject {
            repository: repository.to_path_buf(),
            name: "fixture".into(),
            kind,
            ordinal: 0,
        }
    }

    fn git(arguments: &[&str], directory: &Path) {
        let status = std::process::Command::new("git")
            .args(arguments)
            .current_dir(directory)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_COMMON_DIR")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "git {arguments:?}");
    }

    fn private_configuration(directory: &Path, contents: &str) -> PathBuf {
        let path = directory.join(".claude.json");
        fs::write(&path, contents).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        path
    }

    #[test]
    fn records_trust_and_keeps_every_other_byte() {
        let directory = tempfile::tempdir().unwrap();
        let path = private_configuration(directory.path(), &format!("{CONFIGURATION}\n"));

        assert_eq!(
            record(&path, Path::new("/project")).unwrap(),
            Recorded::Written
        );

        let expected = CONFIGURATION.replace(
            "\n    }\n  },\n  \"cachedLimit\"",
            "\n    },\n    \"/project\": {\n      \"hasTrustDialogAccepted\": true\n    }\n  },\n  \"cachedLimit\"",
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), format!("{expected}\n"));
        let metadata = fs::symlink_metadata(&path).unwrap();
        assert!(metadata.is_file());
        assert_eq!(metadata.permissions().mode() & 0o7777, 0o600);
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn accepts_an_untrusted_record_in_place_and_then_leaves_the_file_alone() {
        let directory = tempfile::tempdir().unwrap();
        let path = private_configuration(directory.path(), CONFIGURATION);

        assert_eq!(
            record(&path, Path::new("/elsewhere")).unwrap(),
            Recorded::Written
        );
        let trusted = fs::read_to_string(&path).unwrap();
        assert_eq!(
            trusted,
            CONFIGURATION.replace(
                "\"hasTrustDialogAccepted\": false",
                "\"hasTrustDialogAccepted\": true"
            )
        );

        let written = fs::metadata(&path).unwrap().modified().unwrap();
        assert_eq!(
            record(&path, Path::new("/elsewhere")).unwrap(),
            Recorded::Already
        );
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), written);
        assert_eq!(fs::read_to_string(&path).unwrap(), trusted);
    }

    #[test]
    fn adds_the_projects_map_a_new_configuration_lacks() {
        let directory = tempfile::tempdir().unwrap();
        let path = private_configuration(directory.path(), "{\"numStartups\":1}");

        record(&path, Path::new("/project")).unwrap();

        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "{\n  \"numStartups\": 1,\n  \"projects\": {\n    \"/project\": {\n      \"hasTrustDialogAccepted\": true\n    }\n  }\n}"
        );
    }

    #[test]
    fn never_creates_a_configuration_claude_has_not_written() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(".claude.json");

        assert_eq!(
            record(&path, Path::new("/project")).unwrap(),
            Recorded::NoConfiguration
        );
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0);
    }

    #[test]
    fn leaves_a_configuration_it_cannot_read_as_it_is() {
        let directory = tempfile::tempdir().unwrap();
        for contents in ["{\"projects\": [", "[]", "{\"projects\": []}"] {
            let path = private_configuration(directory.path(), contents);
            assert_eq!(
                record(&path, Path::new("/project")).unwrap_err().kind(),
                io::ErrorKind::InvalidData,
                "{contents}"
            );
            assert_eq!(fs::read_to_string(&path).unwrap(), contents);
        }
    }

    #[test]
    fn never_replaces_a_linked_configuration() {
        let directory = tempfile::tempdir().unwrap();
        let target = private_configuration(directory.path(), CONFIGURATION);
        let link = directory.path().join("linked.json");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        assert_eq!(
            record(&link, Path::new("/project")).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(fs::read_to_string(&target).unwrap(), CONFIGURATION);
    }

    #[test]
    fn gives_up_while_claude_code_holds_its_lock_and_takes_it_once_released() {
        let directory = tempfile::tempdir().unwrap();
        let path = private_configuration(directory.path(), CONFIGURATION);
        let lock = directory.path().join(".claude.json.lock");
        fs::create_dir(&lock).unwrap();

        assert_eq!(
            record_with(&path, Path::new("/project"), &[])
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), CONFIGURATION);
        assert!(lock.is_dir(), "another holder's lock is never removed");

        fs::remove_dir(&lock).unwrap();
        assert_eq!(
            record_with(&path, Path::new("/project"), &[]).unwrap(),
            Recorded::Written
        );
        assert!(!lock.exists(), "the lock is released after the write");
    }

    #[test]
    fn leaves_a_lock_claude_code_took_over_from_it() {
        let directory = tempfile::tempdir().unwrap();
        let path = private_configuration(directory.path(), CONFIGURATION);
        let lock = directory.path().join(".claude.json.lock");
        let held = ConfigurationLock::acquire(&path, &[]).unwrap();
        let taken_over = directory.path().join("claude-lock");
        fs::create_dir(&taken_over).unwrap();
        fs::remove_dir(&lock).unwrap();
        fs::rename(&taken_over, &lock).unwrap();

        drop(held);

        assert!(lock.is_dir());
    }

    #[test]
    fn leaves_a_configuration_that_changed_since_it_was_read_as_it_now_is() {
        let directory = tempfile::tempdir().unwrap();
        let path = private_configuration(directory.path(), CONFIGURATION);

        assert!(!replace(&path, b"{}", b"{\"replaced\": true}", 0o600).unwrap());

        assert_eq!(fs::read_to_string(&path).unwrap(), CONFIGURATION);
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn reads_the_configuration_claude_code_reads() {
        let cwd = Path::new("/work");
        let environment = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| OsString::from(value))
            }
        };
        assert_eq!(
            configuration(
                cwd,
                environment(&[("CLAUDE_CONFIG_DIR", "/accounts/a"), ("HOME", "/home/r")])
            ),
            Some(PathBuf::from("/accounts/a/.claude.json"))
        );
        assert_eq!(
            configuration(
                cwd,
                environment(&[("CLAUDE_CONFIG_DIR", ""), ("HOME", "/home/r")])
            ),
            Some(PathBuf::from("/home/r/.claude.json"))
        );
        assert_eq!(
            configuration(cwd, environment(&[("CLAUDE_CONFIG_DIR", "accounts/a")])),
            Some(PathBuf::from("/work/accounts/a/.claude.json"))
        );
        assert_eq!(
            configuration(
                cwd,
                environment(&[
                    ("CLAUDE_CONFIG_DIR", "/accounts/a"),
                    (
                        "CLAUDE_CODE_CUSTOM_OAUTH_URL",
                        "https://login.example.invalid"
                    ),
                ])
            ),
            Some(PathBuf::from(format!(
                "/accounts/a/.claude{}.json",
                "-custom-oauth"
            )))
        );
        assert_eq!(configuration(cwd, environment(&[])), None);
    }

    #[test]
    fn reads_the_legacy_configuration_while_claude_code_still_uses_it() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().canonicalize().unwrap();
        fs::create_dir(home.join(".claude")).unwrap();
        let legacy = home.join(".claude/.config.json");
        let environment = |name: &str| (name == "HOME").then(|| home.clone().into_os_string());

        fs::write(home.join(".claude.json"), CONFIGURATION).unwrap();
        assert_eq!(
            configuration(&home, environment),
            Some(home.join(".claude.json"))
        );

        fs::write(&legacy, CONFIGURATION).unwrap();
        assert_eq!(configuration(&home, environment), Some(legacy.clone()));

        fs::write(&legacy, "").unwrap();
        assert_eq!(
            configuration(&home, environment),
            Some(home.join(".claude.json"))
        );
    }

    #[test]
    fn every_checkout_of_a_registered_repository_trusts_its_primary_working_tree() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let primary = root.join("repository");
        fs::create_dir_all(primary.join("src")).unwrap();
        git(&["init", "--quiet", "--initial-branch=main"], &primary);
        git(
            &[
                "-c",
                "user.name=fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "--quiet",
                "--allow-empty",
                "--message=fixture",
            ],
            &primary,
        );
        for linked in [
            ".worktrees/feature",
            ".claude/worktrees/agent",
            "../outside",
        ] {
            git(
                &["worktree", "add", "--quiet", "--detach", linked],
                &primary,
            );
        }
        let registered = [project(ProjectKind::Git, &primary.join(".git"))];

        for cwd in [
            primary.clone(),
            primary.join("src"),
            primary.join(".worktrees/feature"),
            primary.join(".claude/worktrees/agent"),
            root.join("outside"),
        ] {
            assert_eq!(
                trusted_directory(&cwd, &registered),
                Some(primary.clone()),
                "{}",
                cwd.display()
            );
        }
        assert_eq!(trusted_directory(&primary, &[]), None);
    }

    #[test]
    fn a_directory_borrowing_a_registered_repository_is_not_trusted_with_it() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let primary = root.join("repository");
        fs::create_dir_all(&primary).unwrap();
        git(&["init", "--quiet"], &primary);
        let registered = [project(ProjectKind::Git, &primary.join(".git"))];
        let linked = root.join("linked");
        let marked = root.join("marked");
        fs::create_dir_all(&linked).unwrap();
        fs::create_dir_all(&marked).unwrap();
        std::os::unix::fs::symlink(primary.join(".git"), linked.join(".git")).unwrap();
        fs::write(
            marked.join(".git"),
            format!("gitdir: {}\n", primary.join(".git").display()),
        )
        .unwrap();

        assert_eq!(trusted_directory(&linked, &registered), None);
        assert_eq!(trusted_directory(&marked, &registered), None);
    }

    #[test]
    fn a_repository_inside_a_registered_project_is_not_trusted_with_it() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let outer = root.join("outer");
        let nested = outer.join("vendor/nested");
        fs::create_dir_all(&nested).unwrap();
        git(&["init", "--quiet"], &outer);
        git(&["init", "--quiet"], &nested);

        assert_eq!(
            trusted_directory(&nested, &[project(ProjectKind::Git, &outer.join(".git"))]),
            None
        );
        assert_eq!(
            trusted_directory(&nested, &[project(ProjectKind::Folder, &root)]),
            None
        );
    }

    #[test]
    fn a_registered_folder_trusts_only_itself() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let folder = root.join("notes");
        fs::create_dir_all(folder.join("drafts")).unwrap();
        let registered = [project(ProjectKind::Folder, &folder)];

        assert_eq!(
            trusted_directory(&folder, &registered),
            Some(folder.clone())
        );
        assert_eq!(trusted_directory(&folder.join("drafts"), &registered), None);
        assert_eq!(trusted_directory(&root, &registered), None);
        assert_eq!(
            trusted_directory(&folder, &[project(ProjectKind::Git, &folder)]),
            None
        );
    }

    #[test]
    fn a_registered_folder_that_became_a_repository_stays_trusted() {
        let directory = tempfile::tempdir().unwrap();
        let folder = directory.path().canonicalize().unwrap().join("notes");
        fs::create_dir_all(folder.join("drafts")).unwrap();
        git(&["init", "--quiet"], &folder);

        assert_eq!(
            trusted_directory(
                &folder.join("drafts"),
                &[project(ProjectKind::Folder, &folder)]
            ),
            Some(folder)
        );
    }
}
