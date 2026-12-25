//! Debug-only, fixture-fenced, one-shot `SIGKILL` fault injection at named
//! daemon crash-recovery boundaries.
//!
//! Release builds compile every entry point to an `#[inline(always)]` no-op.
//! In debug builds the hook activates only when initialized at single-threaded
//! daemon startup inside a positively marked fixture root (`.cagents-fixture-root`
//! owned by the current user) with `XDG_RUNTIME_DIR`, the arm file, and the
//! receipt file all confined beneath that fixture root.

pub(crate) const AGENT_RUN_AFTER_COMMIT_BEFORE_START: &str = "agent_run_after_commit_before_start";
pub(crate) const AGENT_DISPATCH_AFTER_SPAWN_BEFORE_BIND: &str =
    "agent_dispatch_after_spawn_before_bind";
pub(crate) const AGENT_DISPATCH_AFTER_ARM_BEFORE_INPUT: &str =
    "agent_dispatch_after_arm_before_input";
pub(crate) const CHAT_DELIVER_AFTER_RESERVE_BEFORE_ENQUEUE: &str =
    "chat_deliver_after_reserve_before_enqueue";
pub(crate) const CHAT_DELIVER_AFTER_SETTLE_BEFORE_REPLY: &str =
    "chat_deliver_after_settle_before_reply";
pub(crate) const APPROVAL_AFTER_PROVIDER_BEFORE_SYNC: &str = "approval_after_provider_before_sync";
pub(crate) const MAILBOX_AFTER_COMMIT_BEFORE_DELIVER: &str = "mailbox_after_commit_before_deliver";
pub(crate) const MAILBOX_AFTER_CLAIM_BEFORE_PROVIDER: &str = "mailbox_after_claim_before_provider";
pub(crate) const TERMINAL_SPAWN_AFTER_HOLDER_BEFORE_PUBLISH: &str =
    "terminal_spawn_after_holder_before_publish";
pub(crate) const SCHEDULE_AFTER_FIRE_BEFORE_SAVE: &str = "schedule_after_fire_before_save";
pub(crate) const AUTOMATION_AFTER_CLAIM_BEFORE_LAUNCH: &str =
    "automation_after_claim_before_launch";
pub(crate) const WORKSPACE_EDIT_BEFORE_COMMIT: &str = "workspace_edit_before_commit";
pub(crate) const WORKSPACE_EDIT_AFTER_COMMIT_BEFORE_REPLY: &str =
    "workspace_edit_after_commit_before_reply";
pub(crate) const STARTUP_AFTER_BIND_BEFORE_RESTORE: &str = "startup_after_bind_before_restore";

/// Reads and strips torture-fault configuration from the process environment
/// and arms the debug-only fault hook when confined to a marked fixture root.
/// Returns a static diagnostic reason when partial, unknown, or unconfined
/// fault configuration was ignored so the caller can log it once tracing is
/// initialized.
///
/// # Safety
/// Must be called from the single-threaded daemon entry point before any
/// threads or child processes start, because debug builds strip the hook
/// environment variables via `std::env::remove_var`.
#[cfg(debug_assertions)]
pub unsafe fn init_from_env() -> Option<&'static str> {
    // SAFETY: caller upholds the single-threaded entry-point contract.
    unsafe { imp::init_from_env() }
}

/// No-op in release builds.
///
/// # Safety
/// Must be called from the single-threaded daemon entry point before any
/// threads or child processes start.
#[cfg(not(debug_assertions))]
#[inline(always)]
pub unsafe fn init_from_env() -> Option<&'static str> {
    None
}

#[cfg(debug_assertions)]
pub(crate) fn hit(instant: &str) {
    imp::hit(instant);
}

#[cfg(not(debug_assertions))]
#[inline(always)]
pub(crate) fn hit(_instant: &str) {}

#[cfg(debug_assertions)]
pub(crate) fn hit_if(cond: bool, instant: &str) {
    if cond {
        imp::hit(instant);
    }
}

#[cfg(not(debug_assertions))]
#[inline(always)]
pub(crate) fn hit_if(_cond: bool, _instant: &str) {}

#[cfg(debug_assertions)]
mod imp {
    use std::{
        borrow::Cow,
        ffi::OsStr,
        fs::{self, File, OpenOptions},
        io::{self, Write},
        os::unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
        },
        path::{Component, Path, PathBuf},
        sync::{
            OnceLock,
            atomic::{AtomicBool, Ordering},
        },
        time::{SystemTime, UNIX_EPOCH},
    };

    const KILL_AT_ENV: &str = "CAGENTS_TORTURE_KILL_AT";
    const ARM_FILE_ENV: &str = "CAGENTS_TORTURE_ARM_FILE";
    const RECEIPT_FILE_ENV: &str = "CAGENTS_TORTURE_RECEIPT_FILE";
    const FIXTURE_ROOT_MARKER: &str = ".cagents-fixture-root";

    const KNOWN_INSTANTS: [&str; 15] = [
        super::AGENT_RUN_AFTER_COMMIT_BEFORE_START,
        super::AGENT_DISPATCH_AFTER_SPAWN_BEFORE_BIND,
        super::AGENT_DISPATCH_AFTER_ARM_BEFORE_INPUT,
        super::CHAT_DELIVER_AFTER_RESERVE_BEFORE_ENQUEUE,
        super::CHAT_DELIVER_AFTER_SETTLE_BEFORE_REPLY,
        super::APPROVAL_AFTER_PROVIDER_BEFORE_SYNC,
        super::MAILBOX_AFTER_COMMIT_BEFORE_DELIVER,
        super::MAILBOX_AFTER_CLAIM_BEFORE_PROVIDER,
        super::TERMINAL_SPAWN_AFTER_HOLDER_BEFORE_PUBLISH,
        super::SCHEDULE_AFTER_FIRE_BEFORE_SAVE,
        super::AUTOMATION_AFTER_CLAIM_BEFORE_LAUNCH,
        super::WORKSPACE_EDIT_BEFORE_COMMIT,
        super::WORKSPACE_EDIT_AFTER_COMMIT_BEFORE_REPLY,
        super::STARTUP_AFTER_BIND_BEFORE_RESTORE,
        crate::terminal::ADOPT_TERMINAL_BEFORE_COMMIT,
    ];

    static FAULT: OnceLock<FaultConfig> = OnceLock::new();

    struct FaultConfig {
        instant: &'static str,
        arm_path: PathBuf,
        receipt_path: PathBuf,
        fired: AtomicBool,
    }

    impl FaultConfig {
        fn from_inputs(
            kill_at: Option<&OsStr>,
            arm_file: Option<&OsStr>,
            receipt_file: Option<&OsStr>,
            home: Option<&Path>,
            runtime_dir: Option<&Path>,
        ) -> Result<Option<Self>, &'static str> {
            let (kill_at, arm_file) = match (kill_at, arm_file) {
                (None, None) => {
                    if receipt_file.is_some() {
                        return Err(
                            "ignoring torture fault receipt path without instant and arm file",
                        );
                    }
                    return Ok(None);
                }
                (Some(kill_at), Some(arm_file)) => (kill_at, arm_file),
                _ => {
                    return Err(
                        "ignoring incomplete torture fault configuration; both instant and arm file are required",
                    );
                }
            };
            let Some(instant) = kill_at
                .to_str()
                .and_then(|name| KNOWN_INSTANTS.iter().copied().find(|&known| known == name))
            else {
                return Err("ignoring unknown torture fault instant");
            };
            let uid = crate::daemon::current_uid();
            let Some(fixture_root) = home.and_then(|home| find_fixture_root(home, uid)) else {
                return Err("ignoring torture fault outside a marked fixture root");
            };
            if !runtime_dir.is_some_and(|runtime| check_runtime_dir(runtime, &fixture_root, uid)) {
                return Err(
                    "ignoring torture fault with XDG_RUNTIME_DIR outside the marked fixture root",
                );
            }
            let Some(arm_path) = clean_confined_path(arm_file, &fixture_root, uid) else {
                return Err("ignoring torture fault with arm file outside the marked fixture root");
            };
            let receipt_raw = match receipt_file {
                Some(path) => Cow::Borrowed(path),
                None => {
                    let mut path = arm_file.to_os_string();
                    path.push(".fired");
                    Cow::Owned(path)
                }
            };
            let Some(receipt_path) = clean_confined_path(&receipt_raw, &fixture_root, uid) else {
                return Err(
                    "ignoring torture fault with receipt file outside the marked fixture root",
                );
            };
            Ok(Some(Self {
                instant,
                arm_path,
                receipt_path,
                fired: AtomicBool::new(false),
            }))
        }

        fn try_hit_with(&self, instant: &str, kill: impl FnOnce()) -> bool {
            if self.instant != instant {
                return false;
            }
            if self.fired.load(Ordering::Acquire) {
                return false;
            }
            let uid = crate::daemon::current_uid();
            if !owned_regular_file(&self.arm_path, uid) {
                return false;
            }
            if fs::remove_file(&self.arm_path).is_err() {
                return false;
            }
            if self.fired.swap(true, Ordering::AcqRel) {
                return false;
            }
            let _ = write_receipt(&self.receipt_path, self.instant);
            kill();
            true
        }
    }

    pub(super) unsafe fn init_from_env() -> Option<&'static str> {
        let kill_at = std::env::var_os(KILL_AT_ENV);
        let arm_file = std::env::var_os(ARM_FILE_ENV);
        let receipt_file = std::env::var_os(RECEIPT_FILE_ENV);
        // Strip unconditionally before validating so no child process can ever
        // inherit fault configuration.
        // SAFETY: caller upholds single-threaded entry before any threads start.
        unsafe {
            std::env::remove_var(KILL_AT_ENV);
            std::env::remove_var(ARM_FILE_ENV);
            std::env::remove_var(RECEIPT_FILE_ENV);
        }
        let home = std::env::var_os("HOME");
        let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR");
        match FaultConfig::from_inputs(
            kill_at.as_deref(),
            arm_file.as_deref(),
            receipt_file.as_deref(),
            home.as_deref().map(Path::new),
            runtime_dir.as_deref().map(Path::new),
        ) {
            Ok(Some(config)) => {
                if FAULT.set(config).is_ok() {
                    crate::terminal::set_torture_fault_hook(super::hit);
                }
                None
            }
            Ok(None) => None,
            Err(reason) => Some(reason),
        }
    }

    pub(super) fn hit(instant: &str) {
        if let Some(config) = FAULT.get() {
            let _ = config.try_hit_with(instant, kill_self);
        }
    }

    fn owned_dir(path: &Path, uid: u32) -> bool {
        fs::symlink_metadata(path).is_ok_and(|meta| {
            meta.file_type().is_dir() && meta.uid() == uid && (meta.mode() & 0o002) == 0
        })
    }

    fn owned_regular_file(path: &Path, uid: u32) -> bool {
        fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_file() && meta.uid() == uid)
    }

    fn find_fixture_root(home: &Path, uid: u32) -> Option<PathBuf> {
        if !home.is_absolute() {
            return None;
        }
        let canonical_home = fs::canonicalize(home).ok()?;
        canonical_home
            .ancestors()
            .find(|ancestor| {
                ancestor.parent().is_some()
                    && owned_dir(ancestor, uid)
                    && owned_regular_file(&ancestor.join(FIXTURE_ROOT_MARKER), uid)
            })
            .map(Path::to_path_buf)
    }

    fn check_runtime_dir(runtime_dir: &Path, fixture_root: &Path, uid: u32) -> bool {
        if !runtime_dir.is_absolute() {
            return false;
        }
        let Ok(canonical_runtime) = fs::canonicalize(runtime_dir) else {
            return false;
        };
        canonical_runtime.starts_with(fixture_root) && owned_dir(&canonical_runtime, uid)
    }

    fn clean_confined_path(raw: &OsStr, fixture_root: &Path, uid: u32) -> Option<PathBuf> {
        let bytes = raw.as_bytes();
        if bytes.is_empty()
            || bytes[0] != b'/'
            || bytes.ends_with(b"/")
            || bytes.contains(&0)
            || bytes
                .split(|&byte| byte == b'/')
                .any(|segment| segment == b".." || segment == b".")
        {
            return None;
        }
        let path = Path::new(raw);
        for component in path.components() {
            match component {
                Component::RootDir | Component::Normal(_) => {}
                Component::ParentDir | Component::CurDir | Component::Prefix(_) => return None,
            }
        }
        let file_name = path.file_name()?;
        if file_name == OsStr::new(FIXTURE_ROOT_MARKER) {
            return None;
        }
        let parent = path.parent()?;
        let canonical_parent = fs::canonicalize(parent).ok()?;
        if !canonical_parent.starts_with(fixture_root) || !owned_dir(&canonical_parent, uid) {
            return None;
        }
        Some(canonical_parent.join(file_name))
    }

    #[derive(serde::Serialize)]
    struct Receipt<'a> {
        instant: &'a str,
        pid: u32,
        ts_ms: u64,
    }

    fn write_receipt(receipt_path: &Path, instant: &str) -> io::Result<()> {
        let parent = receipt_path
            .parent()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing receipt parent"))?;
        let pid = std::process::id();
        let ts_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| {
                u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
            });
        let receipt = Receipt {
            instant,
            pid,
            ts_ms,
        };
        let payload = serde_json::to_vec(&receipt).map_err(io::Error::other)?;
        let temporary = parent.join(format!(
            ".torture-receipt-{pid}-{}.tmp",
            uuid::Uuid::new_v4().simple()
        ));
        let result = (|| {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(&temporary)?;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
            file.write_all(&payload)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temporary, receipt_path)?;
            File::open(parent)?.sync_all()
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        result
    }

    fn kill_self() {
        // SAFETY: SIGKILL terminates the process immediately without running
        // Drop, panic hooks, or atexit handlers, and without generating a core
        // dump; `_exit(137)` is an async-signal-safe fallback.
        unsafe {
            libc::raise(libc::SIGKILL);
            libc::_exit(137);
        }
    }

    #[cfg(test)]
    mod tests {
        use std::{
            collections::BTreeSet,
            ffi::OsString,
            os::unix::fs::symlink,
            sync::{Arc, Barrier, atomic::AtomicUsize},
        };

        use super::*;

        struct FixtureDirs {
            root: tempfile::TempDir,
            home: PathBuf,
            runtime: PathBuf,
            state: PathBuf,
        }

        impl FixtureDirs {
            fn new(marked: bool) -> Self {
                let root = tempfile::tempdir().unwrap();
                let home = root.path().join("home");
                let runtime = root.path().join("rt");
                let state = root.path().join("state");
                for dir in [&home, &runtime, &state] {
                    fs::create_dir_all(dir).unwrap();
                    fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
                }
                if marked {
                    fs::write(root.path().join(FIXTURE_ROOT_MARKER), b"").unwrap();
                }
                Self {
                    root,
                    home,
                    runtime,
                    state,
                }
            }
        }

        #[test]
        fn unconfigured_inputs_return_none() {
            let dirs = FixtureDirs::new(true);
            assert!(matches!(
                FaultConfig::from_inputs(None, None, None, Some(&dirs.home), Some(&dirs.runtime)),
                Ok(None)
            ));
            let receipt = dirs.state.join("receipt.json");
            assert!(
                FaultConfig::from_inputs(
                    None,
                    None,
                    Some(receipt.as_os_str()),
                    Some(&dirs.home),
                    Some(&dirs.runtime),
                )
                .is_err()
            );
        }

        #[test]
        fn unknown_instant_or_missing_pair_returns_none() {
            let dirs = FixtureDirs::new(true);
            let arm = dirs.state.join("arm");
            assert!(
                FaultConfig::from_inputs(
                    Some(OsStr::new("nonexistent_instant")),
                    Some(arm.as_os_str()),
                    None,
                    Some(&dirs.home),
                    Some(&dirs.runtime),
                )
                .is_err()
            );
            assert!(
                FaultConfig::from_inputs(
                    Some(OsStr::new(super::super::WORKSPACE_EDIT_BEFORE_COMMIT)),
                    None,
                    None,
                    Some(&dirs.home),
                    Some(&dirs.runtime),
                )
                .is_err()
            );
            assert!(
                FaultConfig::from_inputs(
                    None,
                    Some(arm.as_os_str()),
                    None,
                    Some(&dirs.home),
                    Some(&dirs.runtime),
                )
                .is_err()
            );
            assert!(
                FaultConfig::from_inputs(
                    Some(OsStr::new(super::super::WORKSPACE_EDIT_BEFORE_COMMIT)),
                    Some(arm.as_os_str()),
                    None,
                    None,
                    Some(&dirs.runtime),
                )
                .is_err()
            );
            assert!(
                FaultConfig::from_inputs(
                    Some(OsStr::new(super::super::WORKSPACE_EDIT_BEFORE_COMMIT)),
                    Some(arm.as_os_str()),
                    None,
                    Some(&dirs.home),
                    None,
                )
                .is_err()
            );
        }

        #[test]
        fn unmarked_home_outside_paths_and_symlink_escapes_are_rejected() {
            let unmarked = FixtureDirs::new(false);
            let outside = tempfile::tempdir().unwrap();
            let instant = OsStr::new(super::super::STARTUP_AFTER_BIND_BEFORE_RESTORE);
            let arm = unmarked.state.join("arm");

            // Unmarked HOME is refused.
            assert!(
                FaultConfig::from_inputs(
                    Some(instant),
                    Some(arm.as_os_str()),
                    None,
                    Some(&unmarked.home),
                    Some(&unmarked.runtime),
                )
                .is_err()
            );

            // Symlink .cagents-fixture-root is refused.
            let outside_marker = outside.path().join("marker");
            fs::write(&outside_marker, b"").unwrap();
            let marker_path = unmarked.root.path().join(FIXTURE_ROOT_MARKER);
            symlink(&outside_marker, &marker_path).unwrap();
            assert!(
                FaultConfig::from_inputs(
                    Some(instant),
                    Some(arm.as_os_str()),
                    None,
                    Some(&unmarked.home),
                    Some(&unmarked.runtime),
                )
                .is_err()
            );
            fs::remove_file(&marker_path).unwrap();

            // Regular owned .cagents-fixture-root enables valid config and default receipt.
            fs::write(&marker_path, b"").unwrap();
            let valid = FaultConfig::from_inputs(
                Some(instant),
                Some(arm.as_os_str()),
                None,
                Some(&unmarked.home),
                Some(&unmarked.runtime),
            )
            .unwrap()
            .expect("valid marked fixture configuration");
            let canonical_state = fs::canonicalize(&unmarked.state).unwrap();
            assert_eq!(valid.arm_path, canonical_state.join("arm"));
            assert_eq!(valid.receipt_path, canonical_state.join("arm.fired"));

            // XDG_RUNTIME_DIR outside fixture_root (directly or via symlink) is refused.
            assert!(
                FaultConfig::from_inputs(
                    Some(instant),
                    Some(arm.as_os_str()),
                    None,
                    Some(&unmarked.home),
                    Some(outside.path()),
                )
                .is_err()
            );
            let rt_escape = unmarked.root.path().join("rt-escape");
            symlink(outside.path(), &rt_escape).unwrap();
            assert!(
                FaultConfig::from_inputs(
                    Some(instant),
                    Some(arm.as_os_str()),
                    None,
                    Some(&unmarked.home),
                    Some(&rt_escape),
                )
                .is_err()
            );

            // Arm or receipt outside fixture_root is refused.
            let outside_arm = outside.path().join("arm");
            let outside_receipt = outside.path().join("receipt.json");
            assert!(
                FaultConfig::from_inputs(
                    Some(instant),
                    Some(outside_arm.as_os_str()),
                    None,
                    Some(&unmarked.home),
                    Some(&unmarked.runtime),
                )
                .is_err()
            );
            assert!(
                FaultConfig::from_inputs(
                    Some(instant),
                    Some(arm.as_os_str()),
                    Some(outside_receipt.as_os_str()),
                    Some(&unmarked.home),
                    Some(&unmarked.runtime),
                )
                .is_err()
            );

            // Relative, `..`, `.`, and trailing `/` paths are refused.
            let sub = unmarked.state.join("sub");
            fs::create_dir(&sub).unwrap();
            let mut trailing_slash = arm.as_os_str().to_os_string();
            trailing_slash.push("/");
            let dotdot = sub.join("../arm");
            let curdir = unmarked.state.join("./arm");
            for bad in [
                OsString::from("relative/arm"),
                trailing_slash,
                dotdot.into_os_string(),
                curdir.into_os_string(),
            ] {
                assert!(
                    FaultConfig::from_inputs(
                        Some(instant),
                        Some(bad.as_os_str()),
                        None,
                        Some(&unmarked.home),
                        Some(&unmarked.runtime),
                    )
                    .is_err(),
                    "bad arm path {bad:?} must be rejected"
                );
                assert!(
                    FaultConfig::from_inputs(
                        Some(instant),
                        Some(arm.as_os_str()),
                        Some(bad.as_os_str()),
                        Some(&unmarked.home),
                        Some(&unmarked.runtime),
                    )
                    .is_err(),
                    "bad receipt path {bad:?} must be rejected"
                );
            }

            // Symlinked parent directory escaping fixture_root is refused.
            let parent_escape = unmarked.root.path().join("escape-dir");
            symlink(outside.path(), &parent_escape).unwrap();
            let escaped_arm = parent_escape.join("arm");
            let escaped_receipt = parent_escape.join("receipt.json");
            assert!(
                FaultConfig::from_inputs(
                    Some(instant),
                    Some(escaped_arm.as_os_str()),
                    None,
                    Some(&unmarked.home),
                    Some(&unmarked.runtime),
                )
                .is_err()
            );
            assert!(
                FaultConfig::from_inputs(
                    Some(instant),
                    Some(arm.as_os_str()),
                    Some(escaped_receipt.as_os_str()),
                    Some(&unmarked.home),
                    Some(&unmarked.runtime),
                )
                .is_err()
            );
        }

        #[test]
        fn world_writable_dirs_and_marker_targets_are_rejected() {
            let dirs = FixtureDirs::new(true);
            let instant = OsStr::new(super::super::WORKSPACE_EDIT_BEFORE_COMMIT);
            let arm = dirs.state.join("arm");

            // Group-writable (0o775) subdir is accepted; world-writable (0o777) is rejected.
            let subdir = dirs.state.join("sub");
            fs::create_dir(&subdir).unwrap();
            fs::set_permissions(&subdir, fs::Permissions::from_mode(0o775)).unwrap();
            let sub_arm = subdir.join("arm");
            assert!(
                FaultConfig::from_inputs(
                    Some(instant),
                    Some(sub_arm.as_os_str()),
                    None,
                    Some(&dirs.home),
                    Some(&dirs.runtime),
                )
                .unwrap()
                .is_some()
            );
            fs::set_permissions(&subdir, fs::Permissions::from_mode(0o777)).unwrap();
            assert!(
                FaultConfig::from_inputs(
                    Some(instant),
                    Some(sub_arm.as_os_str()),
                    None,
                    Some(&dirs.home),
                    Some(&dirs.runtime),
                )
                .is_err()
            );
            let sub_receipt = subdir.join("receipt.json");
            assert!(
                FaultConfig::from_inputs(
                    Some(instant),
                    Some(arm.as_os_str()),
                    Some(sub_receipt.as_os_str()),
                    Some(&dirs.home),
                    Some(&dirs.runtime),
                )
                .is_err()
            );
            fs::set_permissions(&subdir, fs::Permissions::from_mode(0o700)).unwrap();

            // World-writable XDG_RUNTIME_DIR is rejected.
            fs::set_permissions(&dirs.runtime, fs::Permissions::from_mode(0o777)).unwrap();
            assert!(
                FaultConfig::from_inputs(
                    Some(instant),
                    Some(arm.as_os_str()),
                    None,
                    Some(&dirs.home),
                    Some(&dirs.runtime),
                )
                .is_err()
            );
            fs::set_permissions(&dirs.runtime, fs::Permissions::from_mode(0o700)).unwrap();

            // World-writable fixture_root is rejected.
            fs::set_permissions(dirs.root.path(), fs::Permissions::from_mode(0o777)).unwrap();
            assert!(
                FaultConfig::from_inputs(
                    Some(instant),
                    Some(arm.as_os_str()),
                    None,
                    Some(&dirs.home),
                    Some(&dirs.runtime),
                )
                .is_err()
            );
            fs::set_permissions(dirs.root.path(), fs::Permissions::from_mode(0o700)).unwrap();

            // Targeting `.cagents-fixture-root` as arm or receipt is rejected.
            for marker_target in [
                dirs.root.path().join(FIXTURE_ROOT_MARKER),
                dirs.state.join(FIXTURE_ROOT_MARKER),
            ] {
                assert!(
                    FaultConfig::from_inputs(
                        Some(instant),
                        Some(marker_target.as_os_str()),
                        None,
                        Some(&dirs.home),
                        Some(&dirs.runtime),
                    )
                    .is_err()
                );
                assert!(
                    FaultConfig::from_inputs(
                        Some(instant),
                        Some(arm.as_os_str()),
                        Some(marker_target.as_os_str()),
                        Some(&dirs.home),
                        Some(&dirs.runtime),
                    )
                    .is_err()
                );
            }
        }

        #[test]
        fn unmatched_instant_leaves_arm_file_intact() {
            let dirs = FixtureDirs::new(true);
            let arm = dirs.state.join("arm");
            fs::write(&arm, b"").unwrap();
            let config = FaultConfig::from_inputs(
                Some(OsStr::new(
                    super::super::AGENT_RUN_AFTER_COMMIT_BEFORE_START,
                )),
                Some(arm.as_os_str()),
                None,
                Some(&dirs.home),
                Some(&dirs.runtime),
            )
            .unwrap()
            .unwrap();

            let mut killed = false;
            let other = super::super::WORKSPACE_EDIT_BEFORE_COMMIT;
            assert!(!config.try_hit_with(other, || killed = true));
            assert!(!killed);
            assert!(config.arm_path.is_file());
            assert!(!config.receipt_path.exists());
        }

        #[test]
        fn missing_arm_file_does_not_latch_and_fires_once_armed() {
            let dirs = FixtureDirs::new(true);
            let arm = dirs.state.join("arm");
            let instant = super::super::WORKSPACE_EDIT_AFTER_COMMIT_BEFORE_REPLY;
            let config = FaultConfig::from_inputs(
                Some(OsStr::new(instant)),
                Some(arm.as_os_str()),
                None,
                Some(&dirs.home),
                Some(&dirs.runtime),
            )
            .unwrap()
            .unwrap();

            let mut kills = 0usize;
            assert!(!config.try_hit_with(instant, || kills += 1));
            assert_eq!(kills, 0);
            assert!(!config.receipt_path.exists());

            // Arming afterwards fires once, consumes the arm file, and writes a 0o600 JSON receipt.
            fs::write(&config.arm_path, b"").unwrap();
            assert!(config.try_hit_with(instant, || kills += 1));
            assert_eq!(kills, 1);
            assert!(!config.arm_path.exists());

            let receipt_meta = fs::symlink_metadata(&config.receipt_path).unwrap();
            assert!(receipt_meta.file_type().is_file());
            assert_eq!(receipt_meta.mode() & 0o777, 0o600);
            let receipt: serde_json::Value =
                serde_json::from_slice(&fs::read(&config.receipt_path).unwrap()).unwrap();
            assert_eq!(receipt["instant"], instant);
            assert_eq!(receipt["pid"], u64::from(std::process::id()));
            assert!(receipt["ts_ms"].as_u64().is_some());

            // Once latched, recreating the arm file never fires a second time.
            fs::write(&config.arm_path, b"").unwrap();
            assert!(!config.try_hit_with(instant, || kills += 1));
            assert_eq!(kills, 1);
            assert!(config.arm_path.is_file());
        }

        #[test]
        fn symlink_arm_file_is_refused() {
            let dirs = FixtureDirs::new(true);
            let target = dirs.state.join("real-target");
            let arm = dirs.state.join("arm-link");
            fs::write(&target, b"").unwrap();
            symlink(&target, &arm).unwrap();
            let instant = super::super::MAILBOX_AFTER_COMMIT_BEFORE_DELIVER;
            let config = FaultConfig::from_inputs(
                Some(OsStr::new(instant)),
                Some(arm.as_os_str()),
                None,
                Some(&dirs.home),
                Some(&dirs.runtime),
            )
            .unwrap()
            .unwrap();

            let mut killed = false;
            assert!(!config.try_hit_with(instant, || killed = true));
            assert!(!killed);
            assert!(
                fs::symlink_metadata(&config.arm_path)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert!(target.is_file());
            assert!(!config.receipt_path.exists());
        }

        #[test]
        fn concurrent_hits_fire_at_most_once() {
            let dirs = FixtureDirs::new(true);
            let arm = dirs.state.join("arm");
            fs::write(&arm, b"").unwrap();
            let instant = super::super::TERMINAL_SPAWN_AFTER_HOLDER_BEFORE_PUBLISH;
            let config = FaultConfig::from_inputs(
                Some(OsStr::new(instant)),
                Some(arm.as_os_str()),
                None,
                Some(&dirs.home),
                Some(&dirs.runtime),
            )
            .unwrap()
            .unwrap();

            let barrier = Arc::new(Barrier::new(8));
            let kills = AtomicUsize::new(0);
            let returns = AtomicUsize::new(0);
            std::thread::scope(|scope| {
                for _ in 0..8 {
                    let barrier = Arc::clone(&barrier);
                    let config = &config;
                    let kills = &kills;
                    let returns = &returns;
                    scope.spawn(move || {
                        barrier.wait();
                        if config.try_hit_with(instant, || {
                            kills.fetch_add(1, Ordering::AcqRel);
                        }) {
                            returns.fetch_add(1, Ordering::AcqRel);
                        }
                    });
                }
            });

            assert_eq!(kills.load(Ordering::Acquire), 1);
            assert_eq!(returns.load(Ordering::Acquire), 1);
            assert!(!config.arm_path.exists());
            let receipt: serde_json::Value =
                serde_json::from_slice(&fs::read(&config.receipt_path).unwrap()).unwrap();
            assert_eq!(receipt["instant"], instant);
        }

        #[test]
        fn known_instants_has_fifteen_unique_entries() {
            assert_eq!(KNOWN_INSTANTS.len(), 15);
            let unique: BTreeSet<&str> = KNOWN_INSTANTS.into_iter().collect();
            assert_eq!(unique.len(), 15);
            assert!(unique.contains(crate::terminal::ADOPT_TERMINAL_BEFORE_COMMIT));
            assert!(unique.contains(super::super::AGENT_DISPATCH_AFTER_ARM_BEFORE_INPUT));
        }
    }
}
