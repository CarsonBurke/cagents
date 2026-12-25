use super::{ABANDONED, STAGED_PREFIX, identity, still_named};
use crate::{
    account::{Account, home::Homes, registry::Store},
    agent::Provider,
    daemon::holder_registry::{Process, exited_as_absent},
    fs_safety,
};
use std::{collections::BTreeMap, ffi::OsStr, fs, io, os::unix::fs::MetadataExt, path::Path};
use uuid::Uuid;

pub(super) fn stage_name() -> io::Result<String> {
    let owner = Process::read(std::process::id() as i32)?;
    let namespace = namespace()?;
    Ok(format!(
        "{STAGED_PREFIX}{namespace:x}-{:x}-{:x}-{}",
        owner.pid,
        owner.start,
        Uuid::new_v4()
    ))
}

#[cfg(target_os = "linux")]
fn namespace() -> io::Result<u64> {
    Ok(fs::metadata("/proc/self/ns/pid")?.ino())
}

#[cfg(target_os = "macos")]
#[allow(clippy::unnecessary_wraps)]
fn namespace() -> io::Result<u64> {
    Ok(0)
}

fn v4_uuid(suffix: &str) -> bool {
    suffix.len() == 36 && Uuid::parse_str(suffix).is_ok_and(|id| id.get_version_num() == 4)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Abandoned {
    /// Staged by a process in this PID namespace that is provably gone.
    DeadOwner,
    /// Staged by an older daemon without owner identity; protected by age.
    Legacy,
}

fn abandoned_stage(name: &OsStr, namespace: u64) -> Option<Abandoned> {
    let suffix = name
        .to_str()
        .and_then(|name| name.strip_prefix(STAGED_PREFIX))?;
    // Older daemons named copies with a bare UUID. Only the age check below
    // can protect an outstanding copy from an old daemon.
    if v4_uuid(suffix) {
        return Some(Abandoned::Legacy);
    }
    let mut fields = suffix.splitn(4, '-');
    let (Some(owner_ns), Some(pid), Some(start), Some(uuid)) =
        (fields.next(), fields.next(), fields.next(), fields.next())
    else {
        return None;
    };
    if u64::from_str_radix(owner_ns, 16) != Ok(namespace) || !v4_uuid(uuid) {
        return None;
    }
    let (Ok(pid), Ok(start)) = (i32::from_str_radix(pid, 16), u64::from_str_radix(start, 16))
    else {
        return None;
    };
    if pid <= 0 {
        return None;
    }
    let dead = match Process::read(pid).map_err(exited_as_absent) {
        Ok(current) => current.start != start,
        Err(error) => error.kind() == io::ErrorKind::NotFound,
    };
    dead.then_some(Abandoned::DeadOwner)
}

fn owned(metadata: &fs::Metadata) -> bool {
    // SAFETY: geteuid has no preconditions.
    metadata.uid() == unsafe { libc::geteuid() }
}

/// Leaves this user the only one who can write to a history directory of
/// theirs. Claude makes some with the process's umask, which often lets the
/// user's group write.
pub(super) fn exclude_other_writers(directory: &fs_safety::Root) -> io::Result<()> {
    let metadata = directory.metadata()?;
    if owned(&metadata) && metadata.mode() & 0o022 != 0 {
        fs_safety::set_directory_permissions(directory, metadata.mode() & 0o7755)?;
    }
    Ok(())
}

pub(super) fn require_owned(directory: &fs_safety::Root) -> io::Result<()> {
    let metadata = directory.metadata()?;
    if !owned(&metadata) || metadata.mode() & 0o022 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "Transcript directory must be owned and writable only by the current user: {}",
                directory.path().display()
            ),
        ));
    }
    Ok(())
}

/// Where a provider keeps its history beneath a home, and how many levels of
/// directories are swept there.
const HISTORY: [(Provider, &str, usize); 3] = [
    // The rollout readers' dated, legacy flat and archived layouts.
    (Provider::Codex, "sessions", 3),
    (Provider::Codex, "archived_sessions", 0),
    // Projects, conversations, and more than Claude nests beside a transcript.
    (Provider::Claude, "projects", 8),
];

/// Sweep each registered home, including the system and archived accounts, of
/// the copies interrupted switches left. The account registry lease is
/// released before scanning history.
pub fn sweep_interrupted() -> io::Result<()> {
    let registry = Store::installation()
        .map(|store| store.try_load())
        .transpose();
    let accounts = match &registry {
        Ok(Some(registry)) => registry.all_accounts(Homes::installation().as_ref()),
        _ => Account::system_accounts().into(),
    };
    let homes: BTreeMap<_, _> = accounts
        .into_iter()
        .filter_map(|account| Some((account.resolved_home()?, account.provider)))
        .filter(|(home, _)| home.is_absolute())
        .collect();
    let mut result = registry.map(|_| ());
    for (home, provider) in homes {
        result = result.and(home_history(provider, &home));
    }
    result
}

fn home_history(provider: Provider, home: &Path) -> io::Result<()> {
    let mut result = Ok(());
    for (_, relative, depth) in HISTORY.iter().filter(|(kept, ..)| *kept == provider) {
        let path = home.join(relative);
        let root = crate::secure_file::reject_symlink_components(&path)
            .and_then(|()| fs_safety::Root::open_local(&path));
        let scanned = match root {
            Ok(root) => copies_in(&root, *depth),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        };
        result = result.and(scanned);
    }
    result
}

pub(super) fn copies_in(directory: &fs_safety::Root, depth: usize) -> io::Result<()> {
    require_owned(directory)?;
    collect(directory, depth, namespace()?)
}

fn collect(directory: &fs_safety::Root, depth: usize, namespace: u64) -> io::Result<()> {
    // Enumeration supplies names only. Opening children and removing entries
    // always go through the retained descriptor.
    for entry in fs::read_dir(directory.path())?.flatten() {
        let name = entry.file_name();
        let relative = Path::new(&name);
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if depth > 0
            && kind.is_dir()
            && let Ok(child) = fs_safety::open_directory_beneath(directory, relative)
            && require_owned(&child).is_ok()
        {
            let _ = collect(&child, depth - 1, namespace);
        } else if kind.is_file()
            && name
                .as_encoded_bytes()
                .starts_with(STAGED_PREFIX.as_bytes())
            && let Ok(metadata) = fs_safety::metadata_beneath(directory, relative)
            && metadata.is_file()
            && owned(&metadata)
            && metadata.nlink() == 1
            && metadata.mode() & 0o077 == 0
            && let Some(abandoned) = abandoned_stage(&name, namespace)
            && match abandoned {
                Abandoned::DeadOwner => true,
                Abandoned::Legacy => metadata
                    .modified()
                    .ok()
                    .and_then(|modified| modified.elapsed().ok())
                    .is_some_and(|age| age >= ABANDONED),
            }
            && still_named(directory, &name, identity(&metadata))
        {
            let _ = fs_safety::unlink_within(directory, &name);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        os::unix::fs::{OpenOptionsExt, symlink},
        time::SystemTime,
    };

    #[test]
    fn sweeps_old_stages_across_dates_without_touching_active_or_unrelated_entries() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path();
        let day = home.join("sessions/2026/11/01");
        let other_day = home.join("sessions/2026/11/28");
        let archive = home.join("archived_sessions");
        let outside = home.join("outside");
        for directory in [&day, &other_day, &archive, &outside] {
            fs::create_dir_all(directory).unwrap();
        }
        symlink(&outside, home.join("sessions/2025")).unwrap();

        let write = |path: &Path, age| {
            fs::File::options()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)
                .unwrap()
                .set_modified(SystemTime::now() - age)
                .unwrap();
        };
        let legacy = || format!("{STAGED_PREFIX}{}", Uuid::new_v4());
        let old = [
            day.join(legacy()),
            other_day.join(legacy()),
            archive.join(legacy()),
        ];
        for path in &old {
            write(path, ABANDONED);
        }
        let live = day.join(stage_name().unwrap());
        let owner = Process::read(std::process::id() as i32).unwrap();
        let dead = day.join(format!(
            "{STAGED_PREFIX}{:x}-{:x}-{:x}-{}",
            namespace().unwrap(),
            owner.pid,
            owner.start + 1,
            Uuid::new_v4()
        ));
        write(&dead, ABANDONED);
        let retained = [
            (live, ABANDONED),
            (other_day.join(legacy()), Default::default()),
            (day.join(format!("{STAGED_PREFIX}personal")), ABANDONED),
            (day.join("rollout-2026-11-01.jsonl"), ABANDONED),
            (outside.join(legacy()), ABANDONED),
        ];
        for (path, age) in &retained {
            write(path, *age);
        }
        let alias = day.join(legacy());
        symlink(&retained[4].0, &alias).unwrap();
        let hard_link = day.join(legacy());
        fs::hard_link(&retained[3].0, &hard_link).unwrap();

        home_history(Provider::Codex, home).unwrap();

        for path in old.into_iter().chain([dead]) {
            assert!(!path.exists(), "old stage survived at {}", path.display());
        }
        for path in retained
            .into_iter()
            .map(|(path, _)| path)
            .chain([alias, hard_link])
        {
            assert!(path.exists(), "unexpectedly removed {}", path.display());
        }

        let subagents = home.join("projects/-work/11111111-1111-4111-8111-111111111111/subagents");
        let beside = subagents.join("workflows/run");
        fs::create_dir_all(&beside).unwrap();
        let copies = [subagents.join(legacy()), beside.join(legacy())];
        let kept = subagents.join("agent-a1.jsonl");
        for path in copies.iter().chain([&kept]) {
            write(path, ABANDONED);
        }
        home_history(Provider::Claude, home).unwrap();
        assert!(kept.exists());
        for path in copies {
            assert!(!path.exists(), "old copy survived at {}", path.display());
        }
    }

    #[test]
    fn sweeps_dead_owner_stages_immediately_while_keeping_fresh_legacy_and_other_namespaces() {
        use std::{
            process::{Command, Stdio},
            time::Duration,
        };

        let root = tempfile::tempdir().unwrap();
        let home = root.path();
        let day = home.join("sessions/2026/11/01");
        fs::create_dir_all(&day).unwrap();
        let write = |path: &Path, age| {
            fs::File::options()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)
                .unwrap()
                .set_modified(SystemTime::now() - age)
                .unwrap();
        };

        let ns = namespace().unwrap();
        let owner = Process::read(std::process::id() as i32).unwrap();
        let mut child = Command::new("/bin/sh")
            .args(["-c", "read _ || true"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let exited = Process::read(child.id() as i32).unwrap();
        drop(child.stdin.take());
        assert!(child.wait().unwrap().success());

        let recycled_name = format!(
            "{STAGED_PREFIX}{ns:x}-{:x}-{:x}-{}",
            owner.pid,
            owner.start.wrapping_add(1),
            Uuid::new_v4()
        );
        let exited_name = format!(
            "{STAGED_PREFIX}{ns:x}-{:x}-{:x}-{}",
            exited.pid,
            exited.start,
            Uuid::new_v4()
        );
        let fresh_legacy_name = format!("{STAGED_PREFIX}{}", Uuid::new_v4());
        let old_legacy_name = format!("{STAGED_PREFIX}{}", Uuid::new_v4());
        let live_name = stage_name().unwrap();
        let other_ns_name = format!(
            "{STAGED_PREFIX}{:x}-{:x}-{:x}-{}",
            ns.wrapping_add(1),
            owner.pid,
            owner.start.wrapping_add(1),
            Uuid::new_v4()
        );
        let unparseable_name = format!("{STAGED_PREFIX}not-a-stage");

        assert_eq!(
            abandoned_stage(OsStr::new(&recycled_name), ns),
            Some(Abandoned::DeadOwner)
        );
        assert_eq!(
            abandoned_stage(OsStr::new(&exited_name), ns),
            Some(Abandoned::DeadOwner)
        );
        assert_eq!(
            abandoned_stage(OsStr::new(&fresh_legacy_name), ns),
            Some(Abandoned::Legacy)
        );
        assert_eq!(abandoned_stage(OsStr::new(&live_name), ns), None);
        assert_eq!(abandoned_stage(OsStr::new(&other_ns_name), ns), None);
        assert_eq!(abandoned_stage(OsStr::new(&unparseable_name), ns), None);

        let recycled = day.join(&recycled_name);
        let dead_child = day.join(&exited_name);
        let old_legacy = day.join(&old_legacy_name);
        let fresh_legacy = day.join(&fresh_legacy_name);
        let live = day.join(&live_name);
        let other_ns_fresh = day.join(&other_ns_name);
        let other_ns_old = day.join(format!(
            "{STAGED_PREFIX}{:x}-{:x}-{:x}-{}",
            ns.wrapping_add(1),
            exited.pid,
            exited.start,
            Uuid::new_v4()
        ));
        let unparseable = day.join(&unparseable_name);

        write(&recycled, Duration::ZERO);
        write(&dead_child, Duration::ZERO);
        write(&old_legacy, ABANDONED);
        write(&fresh_legacy, Duration::ZERO);
        write(&live, Duration::ZERO);
        write(&other_ns_fresh, Duration::ZERO);
        write(&other_ns_old, ABANDONED);
        write(&unparseable, ABANDONED);

        home_history(Provider::Codex, home).unwrap();

        for swept in [&recycled, &dead_child, &old_legacy] {
            assert!(!swept.exists(), "stage survived at {}", swept.display());
        }
        for path in [
            &fresh_legacy,
            &live,
            &other_ns_fresh,
            &other_ns_old,
            &unparseable,
        ] {
            assert!(path.exists(), "unexpectedly removed {}", path.display());
        }
    }
}
