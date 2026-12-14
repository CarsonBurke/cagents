//! The approval mode Oh My Pi's settings give a session whose command line
//! names none, read the way that Oh My Pi reads them.

use crate::agent::Provider;
use crate::model::LaunchRecipe;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

/// What an Oh My Pi command line chooses its settings by besides its
/// environment: the last `--profile` and `--cwd` it names and every
/// `--config` file, in order.
#[derive(Default)]
pub struct SettingsScope<'a> {
    pub profile: Option<&'a str>,
    pub config: Vec<&'a str>,
    pub cwd: Option<&'a str>,
}

/// How long a reading stands before the next request reads the settings
/// again. A terminal's ceiling is asked for every request its agent makes,
/// several a second for a browser, so a reading serves them all.
const READING_STANDS: Duration = Duration::from_secs(30);
/// A failed reading stands longer, so that a broken `omp` is run rarely.
const FAILURE_STANDS: Duration = Duration::from_secs(60);
/// How long past its time a reading still answers while it is taken again
/// in the background. An older one waits for the new reading.
const READING_LINGERS: Duration = Duration::from_secs(30);
/// How long `omp config get` may take. It answers in well under a second.
const READING_DEADLINE: Duration = Duration::from_secs(3);
/// More output than a setting's value needs; anything longer is not one.
const MAX_OUTPUT: usize = 64 * 1024;

/// A reading no request has needed for this long is forgotten: its session
/// has most likely ended.
const READING_KEPT: Duration = Duration::from_secs(24 * 60 * 60);

/// What is known of one command line's settings, for one session or for any.
struct Reading {
    key: [u8; 32],
    /// When the settings were last read, if they have been.
    read: Option<Instant>,
    mode: Option<String>,
    /// For a session, the least that any reading has given it, which none
    /// after it exceeds.
    least: Option<Option<usize>>,
    /// Whether they are being read now.
    reading: bool,
    /// When a request last needed this reading.
    used: Instant,
}

impl Reading {
    fn new(key: [u8; 32], session: bool, now: Instant) -> Self {
        Self {
            key,
            read: None,
            mode: None,
            least: session.then_some(None),
            reading: false,
            used: now,
        }
    }

    /// The mode the session is counted in: what the settings name now, but,
    /// for a session, never more than they named it before. An agent whose
    /// mode lets it write the settings unasked could otherwise raise its own
    /// ceiling with them, which Oh My Pi may not even follow until it starts
    /// again.
    fn mode(&self) -> Option<String> {
        let modes = Provider::Omp.permission_modes();
        let now = modes
            .iter()
            .position(|mode| Some(*mode) == self.mode.as_deref())?;
        let least = self.least.flatten().unwrap_or(now);
        Some(modes[now.min(least)].to_owned())
    }

    fn standing(&self, now: Instant) -> Option<Duration> {
        let stands = if self.mode.is_some() {
            READING_STANDS
        } else {
            FAILURE_STANDS
        };
        self.read
            .map(|read| now.duration_since(read).saturating_sub(stands))
    }
}

static READINGS: Mutex<Vec<Reading>> = Mutex::new(Vec::new());
static READ: Condvar = Condvar::new();

/// The approval mode, `tools.approvalMode`, that `launch`'s settings give
/// Oh My Pi when its command line names none: its user, profile and project
/// settings and any configuration files over its own default, `yolo`.
/// `None` when they can't be read or name no mode Oh My Pi knows. For a
/// running `session`, never more than they gave it before.
///
/// For the many requests of a running terminal: a reading stands for a
/// while, and one that has stood its time still answers, for a while, as it
/// is read again in the background, so a terminal in use waits on `omp`
/// only for its first request. Requests that arrive together for the same
/// settings read them once.
pub fn configured_approval_mode(
    launch: &LaunchRecipe,
    scope: &SettingsScope<'_>,
    session: Option<&str>,
) -> Option<String> {
    use sha2::{Digest, Sha256};
    let mut command = Some(settings_command(launch, scope)?);
    // Keyed by everything the reading depends on: the command's program,
    // arguments, directory and environment, which its debug form spells
    // out, and the session. Hashed so that the environment's credentials
    // aren't kept.
    let key: [u8; 32] = Sha256::digest(format!("{:#?}\n{session:?}", command.as_ref()?)).into();
    let mut readings = READINGS.lock().unwrap_or_else(|p| p.into_inner());
    let now = Instant::now();
    readings.retain(|reading| reading.reading || now.duration_since(reading.used) < READING_KEPT);
    loop {
        let now = Instant::now();
        let index = match readings.iter().position(|reading| reading.key == key) {
            Some(index) => index,
            None => {
                readings.push(Reading::new(key, session.is_some(), now));
                readings.len() - 1
            }
        };
        let reading = &mut readings[index];
        reading.used = now;
        match reading.standing(now) {
            Some(over) if over.is_zero() => return reading.mode(),
            Some(over) if over < READING_LINGERS => {
                if !reading.reading
                    && let Some(command) = command.take()
                {
                    reading.reading = true;
                    let spawned = std::thread::Builder::new()
                        .name("omp-settings".into())
                        .spawn(move || Pending(key).read(command));
                    if spawned.is_err() {
                        reading.reading = false;
                    }
                }
                return reading.mode();
            }
            _ if reading.reading => {
                readings = READ.wait(readings).unwrap_or_else(|p| p.into_inner());
            }
            _ => {
                reading.reading = true;
                drop(readings);
                return Pending(key).read(command.take()?);
            }
        }
    }
}

/// A reading under way for its key, which ends as a failed one if it
/// doesn't finish, so that no request waits on it forever.
struct Pending([u8; 32]);

impl Pending {
    fn read(self, command: Command) -> Option<String> {
        let mode = run(command);
        let key = self.0;
        std::mem::forget(self);
        remember(key, mode)
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        remember(self.0, None);
    }
}

/// Keeps `mode`, just read for `key`, and returns the mode it counts as.
fn remember(key: [u8; 32], mode: Option<String>) -> Option<String> {
    let mut readings = READINGS.lock().unwrap_or_else(|p| p.into_inner());
    let now = Instant::now();
    let index = match readings.iter().position(|reading| reading.key == key) {
        Some(index) => index,
        None => {
            readings.push(Reading::new(key, false, now));
            readings.len() - 1
        }
    };
    let reading = &mut readings[index];
    let rank = mode.as_deref().and_then(|mode| {
        Provider::Omp
            .permission_modes()
            .iter()
            .position(|known| *known == mode)
    });
    if let Some(least) = &mut reading.least {
        *least = match (*least, rank) {
            (Some(least), Some(rank)) => Some(least.min(rank)),
            (least, rank) => least.or(rank),
        };
    }
    reading.read = Some(now);
    reading.mode = mode;
    reading.reading = false;
    let counted = reading.mode();
    READ.notify_all();
    counted
}

/// [`configured_approval_mode`] read now, for a session about to start.
pub fn read_approval_mode(launch: &LaunchRecipe, scope: &SettingsScope<'_>) -> Option<String> {
    run(settings_command(launch, scope)?)
}

/// `omp config get tools.approvalMode` as `launch` would run it: the same
/// executable, directory and environment, with the command line's profile
/// and configuration files passed as the variables Oh My Pi reads them from.
fn settings_command(launch: &LaunchRecipe, scope: &SettingsScope<'_>) -> Option<Command> {
    let mut command = Command::new(&launch.program);
    if Provider::is_interpreter(&launch.program) {
        command.arg(launch.arguments.first()?);
    }
    let directory = launch.working_directory.join(scope.cwd.unwrap_or(""));
    command.current_dir(&directory).envs(&launch.environment);
    for name in &launch.unset_environment {
        command.env_remove(name);
    }
    // `--profile` is the same as `OMP_PROFILE`.
    if let Some(profile) = scope.profile {
        command.env("OMP_PROFILE", profile);
    }
    // Oh My Pi reads `PI_CONFIG_FILES` before `--config`, each relative to
    // its working directory.
    if !scope.config.is_empty() {
        let inherited = (!launch.unset_environment.contains("PI_CONFIG_FILES"))
            .then(|| {
                launch
                    .environment
                    .get("PI_CONFIG_FILES")
                    .cloned()
                    .or_else(|| std::env::var("PI_CONFIG_FILES").ok())
            })
            .flatten()
            .unwrap_or_default();
        let files = std::env::split_paths(&inherited)
            .filter(|file| !file.as_os_str().is_empty())
            .chain(scope.config.iter().map(PathBuf::from));
        command.env("PI_CONFIG_FILES", std::env::join_paths(files).ok()?);
    }
    crate::install_guard::sanitize_child_environment(&mut command);
    // Its own process group, so that the kill below reaches anything it
    // starts.
    command
        .process_group(0)
        .args(["config", "get", "tools.approvalMode", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // SAFETY: the hook performs only the close_range syscall before exec.
    unsafe {
        command.pre_exec(crate::daemon::seal_inherited_descriptors);
    }
    Some(command)
}

fn run(mut command: Command) -> Option<String> {
    let mut child = command.spawn().ok()?;
    let output = child
        .stdout
        .take()
        .and_then(|mut stdout| read_output(&mut stdout, Instant::now() + READING_DEADLINE));
    // It and anything it left running go, answered or not.
    // SAFETY: `killpg` only sends a signal. The group is the one this spawn
    // created, and its leader is not reaped until the wait below, so its id
    // cannot belong to anyone else yet.
    unsafe {
        libc::killpg(child.id() as libc::pid_t, libc::SIGKILL);
    }
    let _ = child.wait();
    let reading: serde_json::Value = serde_json::from_slice(&output?).ok()?;
    if reading.get("key")?.as_str()? != "tools.approvalMode" {
        return None;
    }
    let mode = reading.get("value")?.as_str()?;
    // Oh My Pi's own modes; it treats any other value inconsistently.
    Provider::Omp
        .permission_modes()
        .contains(&mode)
        .then(|| mode.to_owned())
}

/// Everything `stdout` carries until it closes, if that is before
/// `deadline`: something the command left running may hold it open.
fn read_output(stdout: &mut std::process::ChildStdout, deadline: Instant) -> Option<Vec<u8>> {
    let mut output = Vec::new();
    let mut chunk = [0; 4096];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return None;
        }
        let mut poll = libc::pollfd {
            fd: stdout.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let milliseconds = remaining.as_millis().clamp(1, i32::MAX as u128) as i32;
        // SAFETY: `poll` reads one valid pollfd for the descriptor `stdout` owns.
        match unsafe { libc::poll(&mut poll, 1, milliseconds) } {
            0 => return None,
            ready if ready < 0 => {
                if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return None;
            }
            _ => {}
        }
        match stdout.read(&mut chunk) {
            Ok(0) => return Some(output),
            Ok(read) => output.extend_from_slice(&chunk[..read]),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
        if output.len() > MAX_OUTPUT {
            return None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A session is never counted in more than its settings gave it before:
    /// an agent that raises them itself gains nothing, while a lowered mode
    /// counts at once.
    #[test]
    fn a_reading_never_exceeds_an_earlier_one() {
        let key = [7; 32];
        READINGS
            .lock()
            .unwrap()
            .push(Reading::new(key, true, Instant::now()));
        let counted = |mode: Option<&str>| remember(key, mode.map(str::to_owned));
        assert_eq!(counted(Some("write")).as_deref(), Some("write"));
        assert_eq!(counted(Some("yolo")).as_deref(), Some("write"));
        assert_eq!(counted(Some("always-ask")).as_deref(), Some("always-ask"));
        assert_eq!(counted(Some("write")).as_deref(), Some("always-ask"));
        // Unreadable settings count as none, and leave the least as it was.
        assert_eq!(counted(None), None);
        assert_eq!(counted(Some("yolo")).as_deref(), Some("always-ask"));
        // Any session's reading, or another session's, is the settings' own.
        let any = [8; 32];
        assert_eq!(
            remember(any, Some("always-ask".into())).as_deref(),
            Some("always-ask")
        );
        assert_eq!(remember(any, Some("yolo".into())).as_deref(), Some("yolo"));
    }

    /// An `omp` that leaves something holding its output open is ended,
    /// with all it started, at the deadline.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_reading_that_never_finishes_is_ended() {
        let directory = tempfile::tempdir().unwrap();
        let omp = directory.path().join("omp");
        // A parallel test's fork can hold this process's writer open while
        // the script runs, which fails with ETXTBSY; a short-lived shell owns
        // the only one.
        let installed = Command::new("/bin/sh")
            .args([
                "-c",
                r#"umask 022; printf '%s' "$2" > "$1" && chmod 755 "$1""#,
                "install",
            ])
            .arg(&omp)
            .arg("#!/bin/sh\nsleep 600 &\necho $! >\"$0.pid\"\nexit 0\n")
            .status()
            .unwrap();
        assert!(installed.success());
        let launch = LaunchRecipe {
            program: omp.to_string_lossy().into_owned(),
            arguments: Vec::new(),
            working_directory: directory.path().into(),
            environment: Default::default(),
            unset_environment: Default::default(),
        };
        let started = Instant::now();
        assert_eq!(read_approval_mode(&launch, &SettingsScope::default()), None);
        assert!(started.elapsed() < READING_DEADLINE + Duration::from_secs(5));
        // What it left running was ended with it.
        let pid = std::fs::read_to_string(directory.path().join("omp.pid")).unwrap();
        let stat = std::path::Path::new("/proc").join(pid.trim()).join("stat");
        let ended = || {
            std::fs::read_to_string(&stat).map_or(true, |stat| {
                stat.rsplit_once(')')
                    .is_some_and(|(_, rest)| rest.trim_start().starts_with('Z'))
            })
        };
        let waited = Instant::now();
        while !ended() && waited.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(ended(), "the reading's background process still runs");
    }
}
