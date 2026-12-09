//! Evidence about direct provider processes that cagents started.
//!
//! The caller supplies the home from the launch it built. Receipt filenames
//! include a digest of the account cache key. Their contents record kernel
//! process identity and times. Recently reaped processes stay available
//! because a probe can exit before its answer is published.

use serde::{Deserialize, Serialize};

#[cfg(all(test, any(feature = "ui", feature = "host")))]
pub(super) const FIXTURE_ENV: &str = "CAGENTS_LOGIN_HISTORY_FIXTURE";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessKind {
    Chat,
    Terminal,
    UsageProbe,
    LoginStatus,
    SignOut,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessActivity {
    pub kind: ProcessKind,
    pub pid: i32,
    /// Unix milliseconds, captured immediately before launch.
    pub launched_at: u64,
    /// When cagents reaped the process, an upper bound on when it exited.
    pub reaped_at: Option<u64>,
}

#[cfg(any(feature = "ui", feature = "host"))]
pub(super) use receipts::at;
#[cfg(any(feature = "ui", feature = "host"))]
pub use receipts::{Activity, Launch};

#[cfg(any(feature = "ui", feature = "host"))]
mod receipts {
    use std::{
        ffi::{OsStr, OsString},
        fs,
        io::{self, Read, Write},
        os::unix::fs::PermissionsExt,
        path::{Path, PathBuf},
        sync::atomic::{AtomicU64, Ordering},
        time::{Duration, SystemTime},
    };

    use crate::{
        account::home_variable,
        agent::Provider,
        chat::now_ms,
        daemon::holder_registry::Process,
        instance::{owned_lock, project_dirs},
        model::{BootId, current_boot_id},
        secure_file::{
            open_existing_private_file_readonly, open_private_append_file,
            prepare_private_directory, reject_symlink_components,
        },
    };

    use super::{ProcessActivity, ProcessKind};
    use serde::{Deserialize, Serialize};

    const DIRECTORY: &str = "account-login-activity";
    const SWEEP_LOCK: &str = "sweep.lock";
    const SWEEP_STAMP: &str = "sweep.stamp";
    const RUNNING: &str = "running";
    const REAPED: &str = "reaped";
    const MAX_REAPED: usize = 1024;
    const MAX_BYTES: u64 = 2048;
    const RETENTION: Duration = Duration::from_secs(10 * 60);
    const SWEEP_INTERVAL: Duration = Duration::from_secs(5 * 60);
    static NEXT_SWEEP_MS: AtomicU64 = AtomicU64::new(0);

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    struct Receipt {
        boot: BootId,
        process: Process,
        activity: ProcessActivity,
    }

    /// A direct Claude or Codex launch with a known home. Holding this alone
    /// is not evidence that the launch succeeded.
    pub struct Launch {
        home: String,
        boot: BootId,
        kind: ProcessKind,
        launched_at: u64,
    }

    impl Launch {
        /// Recognizes the launch program and any known interpreter entrypoint,
        /// then looks up only the provider's home binding and HOME.
        pub fn for_program(
            program: &OsStr,
            first_argument: Option<&OsStr>,
            cwd: Option<&Path>,
            environment: impl Fn(&str) -> Option<OsString>,
            kind: ProcessKind,
        ) -> Option<Self> {
            let home = bound_home(program, first_argument, cwd, environment)?;
            Some(Self {
                home,
                boot: current_boot_id().ok()?,
                kind,
                launched_at: now_ms()?,
            })
        }

        /// A command that inherits this process's environment, with explicit
        /// overrides or removals. Launches that clear it use `for_program`.
        pub(crate) fn for_inheriting_command(
            command: &std::process::Command,
            kind: ProcessKind,
        ) -> Option<Self> {
            Self::for_program(
                command.get_program(),
                command.get_args().next(),
                command.get_current_dir(),
                |name| {
                    command
                        .get_envs()
                        .find_map(|(key, value)| {
                            (key == name).then_some(value.map(OsStr::to_owned))
                        })
                        .unwrap_or_else(|| std::env::var_os(name))
                },
                kind,
            )
        }

        /// Records the newly spawned, unreaped child, so its PID cannot have
        /// been recycled before reading its identity. Diagnostics are best-effort.
        pub fn started(self, pid: u32) -> Option<Activity> {
            let store = installation()?;
            let activity = self
                .record(&store, Process::read(i32::try_from(pid).ok()?).ok()?)
                .inspect_err(
                    |error| tracing::debug!(%error, "account process launch could not be recorded"),
                )
                .ok()?;
            store.schedule_sweep(
                activity.receipt.activity.launched_at,
                &activity.receipt.boot,
            );
            Some(activity)
        }

        fn record(self, store: &Store, process: Process) -> io::Result<Activity> {
            let receipt = Receipt {
                boot: self.boot,
                activity: ProcessActivity {
                    kind: self.kind,
                    pid: process.pid,
                    launched_at: self.launched_at,
                    reaped_at: None,
                },
                process,
            };
            let path = store.0.join(format!(
                "{}-{}.{}",
                self.home,
                uuid::Uuid::new_v4().simple(),
                RUNNING
            ));
            write(&path, &receipt)?;
            Ok(Activity { path, receipt })
        }
    }

    /// Receipt for an observed child. The sole reaper closes it on a
    /// successful wait. If its owner disappears, the kernel identity check
    /// keeps a reused PID from looking like the original process.
    pub struct Activity {
        path: PathBuf,
        receipt: Receipt,
    }

    impl Activity {
        pub fn reaped(self) {
            if let Some(now) = now_ms() {
                self.reaped_at(now);
            }
        }

        pub(crate) fn reaped_at(self, now: u64) {
            if let Err(error) = self.finish(now) {
                tracing::debug!(%error, "account process exit could not be recorded");
            }
        }

        fn finish(mut self, now: u64) -> io::Result<()> {
            self.receipt.activity.reaped_at = Some(now.max(self.receipt.activity.launched_at));
            // Separate paths let a sweep remove stale running receipts even
            // if their owner is concurrently publishing a reap.
            write(&self.path.with_extension(REAPED), &self.receipt)?;
            let _ = fs::remove_file(self.path);
            Ok(())
        }
    }

    impl Receipt {
        fn overlaps(&self, observed_at: u64) -> bool {
            self.activity.launched_at <= observed_at
                && match self.activity.reaped_at {
                    Some(reaped_at) => observed_at <= reaped_at,
                    None => !self.process.exited(),
                }
        }
    }

    fn bound_home(
        program: &OsStr,
        first_argument: Option<&OsStr>,
        cwd: Option<&Path>,
        environment: impl Fn(&str) -> Option<OsString>,
    ) -> Option<String> {
        let program = program.to_str()?;
        let provider = if Provider::is_interpreter(program) {
            Provider::from_script(Path::new(first_argument?))?
        } else {
            Provider::from_program(program)?
        };
        let variable = home_variable(provider)?;
        let home = match environment(variable).filter(|value| !value.is_empty()) {
            Some(home) => PathBuf::from(home),
            None => PathBuf::from(environment("HOME").filter(|value| !value.is_empty())?).join(
                match provider {
                    Provider::Claude => ".claude",
                    Provider::Codex => ".codex",
                    _ => return None,
                },
            ),
        };
        let home = if home.is_absolute() {
            home
        } else {
            let cwd = cwd.unwrap_or(Path::new("."));
            fs::canonicalize(cwd).ok()?.join(home)
        };
        let physical = fs::canonicalize(&home).unwrap_or(home);
        Some(home_digest(&format!(
            "{}:{}",
            provider.executable(),
            physical.display()
        )))
    }

    fn home_digest(key: &str) -> String {
        blake3::hash(key.as_bytes()).to_hex().to_string()
    }

    #[derive(Clone)]
    struct Store(PathBuf);

    impl Store {
        fn at(&self, key: &str, boot: &BootId, observed_at: u64) -> Vec<ProcessActivity> {
            let Ok(entries) = self.entries() else {
                return Vec::new();
            };
            let prefix = format!("{}-", home_digest(key));
            let mut found = entries
                .filter(|entry| {
                    entry
                        .file_name()
                        .as_encoded_bytes()
                        .starts_with(prefix.as_bytes())
                })
                .filter(|entry| receipt_extension(&entry.path()).is_some())
                .filter_map(|entry| read(&entry.path()))
                .filter(|receipt| &receipt.boot == boot && receipt.overlaps(observed_at))
                .map(|receipt| (receipt.process.start, receipt.activity))
                .collect::<Vec<_>>();
            // The reap is written before removing the running receipt. If
            // both were observed during that change, prefer the richer one.
            found.sort_by_key(|(start, activity)| {
                (
                    activity.launched_at,
                    activity.pid,
                    *start,
                    activity.reaped_at.is_none(),
                )
            });
            found.dedup_by_key(|(start, activity)| (activity.launched_at, activity.pid, *start));
            found.into_iter().map(|(_, activity)| activity).collect()
        }

        fn entries(&self) -> io::Result<impl Iterator<Item = fs::DirEntry>> {
            reject_symlink_components(&self.0)?;
            Ok(fs::read_dir(&self.0)?
                .filter_map(Result::ok)
                .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file())))
        }

        fn schedule_sweep(&self, now: u64, boot: &BootId) {
            if NEXT_SWEEP_MS
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
                    (now >= next).then(|| now.saturating_add(SWEEP_INTERVAL.as_millis() as u64))
                })
                .is_err()
                || !self.sweep_due()
            {
                return;
            }
            let store = self.clone();
            let boot = boot.clone();
            let _ = std::thread::Builder::new()
                .name("account-activity-sweep".into())
                .spawn(move || {
                    // Launches and reaps never acquire this lock. Its only job
                    // is to keep background scans from competing with each other.
                    let Ok(_lock) =
                        owned_lock(&store.0.join(SWEEP_LOCK), libc::LOCK_EX | libc::LOCK_NB)
                    else {
                        return;
                    };
                    if store.sweep_due() {
                        let _ = store.mark_sweep();
                        store.sweep(&boot, SystemTime::now());
                    }
                });
        }

        fn sweep_due(&self) -> bool {
            fs::symlink_metadata(self.0.join(SWEEP_STAMP))
                .and_then(|metadata| metadata.modified())
                .ok()
                .and_then(|stamp| stamp.elapsed().ok())
                .is_none_or(|elapsed| elapsed >= SWEEP_INTERVAL)
        }

        fn mark_sweep(&self) -> io::Result<()> {
            open_private_append_file(&self.0.join(SWEEP_STAMP))?.set_modified(SystemTime::now())
        }

        fn sweep(&self, boot: &BootId, now: SystemTime) {
            let Ok(entries) = self.entries() else { return };
            let mut reaped = Vec::new();
            for entry in entries {
                let Ok(modified) = entry.metadata().and_then(|metadata| metadata.modified()) else {
                    continue;
                };
                let path = entry.path();
                let old = now
                    .duration_since(modified)
                    .is_ok_and(|elapsed| elapsed >= RETENTION);
                match receipt_extension(&path) {
                    Some(REAPED) if old => {
                        let _ = fs::remove_file(path);
                    }
                    Some(REAPED) => reaped.push((modified, path)),
                    Some(RUNNING)
                        if old
                            && read(&path).is_none_or(|receipt| {
                                &receipt.boot != boot || receipt.process.exited()
                            }) =>
                    {
                        let _ = fs::remove_file(path);
                    }
                    None if old && entry.file_name().as_encoded_bytes().starts_with(b".new-") => {
                        let _ = fs::remove_file(path);
                    }
                    _ => {}
                }
            }
            if reaped.len() > MAX_REAPED {
                let outdated = reaped.len() - MAX_REAPED;
                reaped.select_nth_unstable(outdated);
                for (_, path) in reaped.into_iter().take(outdated) {
                    let _ = fs::remove_file(path);
                }
            }
        }
    }

    fn receipt_extension(path: &Path) -> Option<&str> {
        // Home digest, hyphen, and compact UUID.
        if path.file_stem()?.as_encoded_bytes().len() != 64 + 1 + 32 {
            return None;
        }
        let extension = path.extension()?.to_str()?;
        matches!(extension, RUNNING | REAPED).then_some(extension)
    }

    fn read(path: &Path) -> Option<Receipt> {
        let mut bytes = Vec::new();
        open_existing_private_file_readonly(path)
            .ok()?
            .take(MAX_BYTES + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        if bytes.len() as u64 > MAX_BYTES {
            return None;
        }
        serde_json::from_slice(&bytes).ok()
    }

    fn write(path: &Path, receipt: &Receipt) -> io::Result<()> {
        let directory = path
            .parent()
            .expect("process receipts are in the activity store");
        prepare_private_directory(directory)?;
        let mut temporary = tempfile::Builder::new()
            .prefix(".new-")
            .permissions(fs::Permissions::from_mode(0o600))
            .tempfile_in(directory)?;
        let bytes = serde_json::to_vec(receipt).map_err(io::Error::other)?;
        temporary.write_all(&bytes)?;
        temporary.persist(path).map_err(|error| error.error)?;
        Ok(())
    }

    fn installation() -> Option<Store> {
        // Unit tests also launch providers outside an isolated instance.
        // Only the end-to-end receipt fixture supplies its own storage.
        #[cfg(test)]
        std::env::var_os(super::FIXTURE_ENV)?;
        project_dirs().map(|dirs| Store(dirs.cache_dir().join(DIRECTORY)))
    }

    pub(in crate::account) fn at(key: &str, observed_at: u64) -> Vec<ProcessActivity> {
        let (Some(store), Ok(boot)) = (installation(), current_boot_id()) else {
            return Vec::new();
        };
        store.at(key, &boot, observed_at)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn fixture_launch(key: &str, boot: &BootId, kind: ProcessKind, at: u64) -> Launch {
            Launch {
                home: home_digest(key),
                boot: boot.clone(),
                kind,
                launched_at: at,
            }
        }

        #[test]
        fn a_reaped_probe_is_available_to_a_delayed_observation_of_its_answer() {
            let dir = tempfile::tempdir().unwrap();
            let store = Store(dir.path().into());
            let boot = current_boot_id().unwrap();
            let process = Process::read(std::process::id() as i32).unwrap();
            let key = "codex:/private/example";
            let probe = fixture_launch(key, &boot, ProcessKind::UsageProbe, 100)
                .record(&store, process.clone())
                .unwrap();
            probe.finish(200).unwrap();
            let _chat = fixture_launch(key, &boot, ProcessKind::Chat, 150)
                .record(&store, process.clone())
                .unwrap();
            let _other = fixture_launch("codex:/elsewhere", &boot, ProcessKind::Terminal, 140)
                .record(&store, process.clone())
                .unwrap();

            assert!(store.at(key, &boot, 99).is_empty());
            assert_eq!(store.at(key, &boot, 149).len(), 1);
            assert_eq!(
                store.at(key, &boot, 175),
                [
                    ProcessActivity {
                        pid: process.pid,
                        kind: ProcessKind::UsageProbe,
                        launched_at: 100,
                        reaped_at: Some(200),
                    },
                    ProcessActivity {
                        pid: process.pid,
                        kind: ProcessKind::Chat,
                        launched_at: 150,
                        reaped_at: None,
                    },
                ]
            );
            assert_eq!(store.at(key, &boot, 201).len(), 1);
            assert!(store.at(key, &BootId::new("earlier-boot"), 175).is_empty());
            for entry in store.entries().unwrap() {
                let contents = fs::read_to_string(entry.path()).unwrap();
                assert!(!contents.contains("/private/example"));
            }
        }

        #[test]
        fn stale_and_recycled_processes_do_not_contribute_to_observations() {
            let dir = tempfile::tempdir().unwrap();
            let store = Store(dir.path().into());
            let boot = current_boot_id().unwrap();
            let process = Process::read(std::process::id() as i32).unwrap();
            let key = "claude:/private/example";
            let recycled = Process {
                start: process.start + 1,
                ..process.clone()
            };
            let terminal = fixture_launch(key, &boot, ProcessKind::Terminal, 100)
                .record(&store, recycled)
                .unwrap();
            assert!(store.at(key, &boot, 100).is_empty());

            let probe = fixture_launch(key, &boot, ProcessKind::LoginStatus, 200)
                .record(&store, process.clone())
                .unwrap();
            let finished_path = probe.path.with_extension(REAPED);
            probe.finish(201).unwrap();
            let chat = fixture_launch(key, &boot, ProcessKind::Chat, 202)
                .record(&store, process)
                .unwrap();
            // Even old live children remain attributable. A stale launch and
            // an expired reaped receipt can be forgotten independently.
            for path in [&terminal.path, &finished_path, &chat.path] {
                fs::File::open(path)
                    .unwrap()
                    .set_modified(SystemTime::UNIX_EPOCH)
                    .unwrap();
            }
            store.sweep(&boot, SystemTime::now());
            assert_eq!(store.entries().unwrap().count(), 1);
            assert!(chat.path.exists());
        }

        #[test]
        fn concurrent_launches_on_one_home_preserve_both_process_receipts() {
            let dir = tempfile::tempdir().unwrap();
            let store = Store(dir.path().into());
            let boot = current_boot_id().unwrap();
            let process = Process::read(std::process::id() as i32).unwrap();
            let key = "claude:/private/example";
            std::thread::scope(|scope| {
                let chat = scope.spawn(|| {
                    fixture_launch(key, &boot, ProcessKind::Chat, 100)
                        .record(&store, process.clone())
                        .unwrap()
                        .finish(120)
                        .unwrap();
                });
                let probe = scope.spawn(|| {
                    fixture_launch(key, &boot, ProcessKind::UsageProbe, 110)
                        .record(&store, process.clone())
                        .unwrap()
                        .finish(130)
                        .unwrap();
                });
                chat.join().unwrap();
                probe.join().unwrap();
            });
            assert_eq!(store.at(key, &boot, 115).len(), 2);
            assert_eq!(
                store
                    .entries()
                    .unwrap()
                    .filter(|entry| receipt_extension(&entry.path()) == Some(REAPED))
                    .count(),
                2
            );
        }

        #[test]
        fn only_direct_provider_launches_use_a_home_the_command_selected() {
            let dir = tempfile::tempdir().unwrap();
            let home = dir.path().join("selected");
            fs::create_dir(&home).unwrap();
            std::os::unix::fs::symlink("selected", dir.path().join("alias")).unwrap();
            let command_home = |key: &str| (key == "CLAUDE_CONFIG_DIR").then(|| "alias".into());
            let expected = home_digest(&format!(
                "claude:{}",
                home.canonicalize().unwrap().display()
            ));
            assert_eq!(
                bound_home("/bin/claude".as_ref(), None, Some(dir.path()), command_home),
                Some(expected.clone())
            );
            assert_eq!(
                bound_home(
                    "node".as_ref(),
                    Some("/opt/@anthropic-ai/claude-code/cli.js".as_ref()),
                    Some(dir.path()),
                    command_home,
                ),
                Some(expected),
            );
            assert_eq!(
                bound_home("/bin/bash".as_ref(), None, Some(dir.path()), command_home),
                None
            );
            assert_eq!(
                bound_home("codex".as_ref(), None, None, |key| {
                    (key == "HOME").then(|| dir.path().as_os_str().into())
                }),
                Some(home_digest(&format!(
                    "codex:{}/.codex",
                    dir.path().display()
                )))
            );
        }
    }
}
