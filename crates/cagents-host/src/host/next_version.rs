//! Keeps the next version of cagents ready to run: looks for one every hour,
//! after the computer woke up and on every new network, without a window. It
//! also keeps what starts cagents from outside of its versions as new as the
//! version that runs.
//!
//! Looking, fetching and trying out happen in a process of their own, which
//! lets everything else on the computer go first and can be ended at any
//! moment. What it achieved is on disk, see [`crate::install`].

use std::{
    io::{self, BufRead as _, BufReader, Read as _},
    os::unix::process::CommandExt as _,
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use cagents_stage::{Event, Feed, Looked, Schedule, Stager};

use super::{
    service::{self, Next},
    wake::Wake,
};
use crate::{
    install::{self, Install},
    process::clock::{SleepWatch, since_boot},
    settings::AppSettings,
};

/// The argument that makes `cagentsd` look once and end.
pub const PREPARE: &str = "--prepare-update";

/// How often it notices that the computer slept or changed networks.
const TICK: Duration = Duration::from_secs(30);
/// A nap shorter than this leaves the network as it was.
const NAP: Duration = Duration::from_secs(60);
/// A line is one event, and what a broken program prints is none.
const LINE_LIMIT: u64 = 1 << 20;

/// Looks for a newer version once, gets it ready to run and says on standard
/// output how that goes, one line of JSON for each event. `from` is a folder
/// to read instead of the public releases; its contents need the same
/// signature. `first` is a version somebody wants to have ready, see
/// [`Stager::first`].
pub fn prepare(from: Option<&Path>, base_only: bool, first: Option<&str>) -> ExitCode {
    cagents_stage::let_others_go_first();
    match prepare_from(from, base_only, first) {
        Ok(Event::Ready { .. } | Event::Current | Event::Busy) => ExitCode::SUCCESS,
        Ok(_) => ExitCode::FAILURE,
        Err(detail) => {
            cagents_stage::say(
                &mut io::stdout(),
                &Event::Failed {
                    reason: "the new version could not be prepared".into(),
                    detail,
                },
            );
            ExitCode::FAILURE
        }
    }
}

fn prepare_from(
    from: Option<&Path>,
    base_only: bool,
    first: Option<&str>,
) -> Result<Event, String> {
    let (install, running) = Install::of_running().map_err(|error| error.to_string())?;
    // The next one has to work together with the version that is selected,
    // and that is this one once it has proven itself.
    if install.current().map_err(|error| error.to_string())?.name() != running.name() {
        cagents_stage::say(&mut io::stdout(), &Event::Busy);
        return Ok(Event::Busy);
    }
    let feed = feed(from)?;
    let stager = Stager {
        install: &install,
        feed: &feed,
        base_only: base_only || running.base_only(),
        first,
        early: early(),
    };
    Ok(cagents_stage::narrate(&stager, &mut io::stdout()))
}

fn feed(from: Option<&Path>) -> Result<Feed, String> {
    let source = crate::update::source()?;
    let base = match from {
        Some(folder) => {
            let folder = folder
                .canonicalize()
                .map_err(|error| format!("{}: {error}", folder.display()))?;
            format!("file://{}", folder.display())
        }
        None => source.base,
    };
    Ok(Feed::new(
        &base,
        crate::version(),
        source.metadata,
        source.repository,
        source.target,
        source.keys,
    ))
}

/// Why this version must not take over: its publisher took it back since it
/// was offered, or offers an older one again. For a service that warms up. It
/// asks the network once, so it belongs on a thread of its own, and an answer
/// that is not there by the time the service is warm is as good as none.
pub fn taken_back() -> Option<String> {
    let (install, running) = Install::of_running().ok()?;
    let feed = feed(None).ok()?;
    let stager = Stager {
        install: &install,
        feed: &feed,
        base_only: running.base_only(),
        first: None,
        early: early(),
    };
    match stager.taken_back(&running) {
        Ok(taken_back) => taken_back,
        Err(error) => {
            tracing::info!(%error, "could not ask whether this version was taken back");
            None
        }
    }
}

#[derive(Default)]
struct Shared {
    wake: Wake,
    asked: AtomicBool,
    said: Mutex<Option<Event>>,
    /// The process that is at it. Whoever holds this may end it: it is not
    /// waited for before it is taken out.
    process: Mutex<Option<libc::pid_t>>,
}

impl Shared {
    fn process(&self) -> MutexGuard<'_, Option<libc::pid_t>> {
        self.process.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn end_process(&self) {
        if let Some(process) = *self.process() {
            // SAFETY: it leads a group of its own and nobody has waited for
            // it, so the number is still its.
            unsafe { libc::kill(-process, libc::SIGKILL) };
        }
    }

    fn say(&self, event: Event) {
        *self.said.lock().unwrap_or_else(PoisonError::into_inner) = Some(event);
    }
}

/// Asks for the next version, and tells how far it is.
#[derive(Clone)]
pub(in crate::host) struct Handle(Arc<Shared>);

impl Handle {
    /// Looks now, whatever the settings say.
    pub(in crate::host) fn ask(&self) {
        self.0.asked.store(true, Ordering::Release);
        self.0.wake.notify();
    }

    /// The last thing that happened since this service started.
    pub(in crate::host) fn said(&self) -> Option<Event> {
        let said = self.0.said.lock().unwrap_or_else(PoisonError::into_inner);
        said.clone()
    }
}

/// Looks for new versions until it is dropped.
pub(super) struct Keeper(Handle);

impl Keeper {
    pub(super) fn handle(&self) -> Handle {
        self.0.clone()
    }
}

impl Drop for Keeper {
    fn drop(&mut self) {
        self.0.0.wake.stop();
        self.0.0.end_process();
    }
}

/// Starts looking, unless this build was not installed by its own installer.
pub(super) fn start() -> io::Result<Option<Keeper>> {
    let program = match Install::of_running() {
        Ok((_, running)) => running.program("cagentsd"),
        Err(install::Error::NotInstalled) => return Ok(None),
        Err(error) => return Err(io::Error::other(error)),
    };
    keep(program, enabled).map(Some)
}

fn enabled() -> bool {
    setting(|settings| settings.check_for_updates).unwrap_or(true)
}

/// Whether this computer takes versions before everybody is offered them.
fn early() -> bool {
    setting(|settings| settings.early_updates).unwrap_or(false)
}

/// What the settings say, unless they cannot be read.
fn setting(read: impl FnOnce(&AppSettings) -> bool) -> Option<bool> {
    let settings = crate::settings::load(crate::instance::settings_path()?).ok()?;
    Some(read(&settings))
}

fn keep(program: PathBuf, enabled: fn() -> bool) -> io::Result<Keeper> {
    let shared = Arc::new(Shared::default());
    let keeper = Keeper(Handle(Arc::clone(&shared)));
    let mut schedule = Schedule::new(since_boot()?);
    let mut sleeps = SleepWatch::new(NAP);
    let mut network = cagents_stage::network();
    let mut settled = false;
    service::spawn("cagents-next-version", TICK, move || {
        let Some(observed) = shared.wake.generation() else {
            return Next::Stop;
        };
        if !settled {
            settled = settle();
        }
        let Ok(now) = since_boot() else {
            return wait(&shared, observed, TICK);
        };
        let before = std::mem::replace(&mut network, cagents_stage::network());
        // Leaving a network is no reason to look, but coming back to it is.
        if sleeps.slept().is_some() || (network != before && network != 0) {
            schedule.changed(now);
        }
        let asked = shared.asked.swap(false, Ordering::Acquire);
        if asked {
            schedule.ask();
        }
        let left = schedule.wait(now);
        if !left.is_zero() {
            return wait(&shared, observed, left.min(TICK));
        }
        let looked = if asked || (network != 0 && enabled()) {
            look(&shared, &program)
        } else {
            // As if somebody else were at it: it may be different soon.
            Looked::Busy
        };
        let spread = getrandom::u32().map_or(0.5, |random| f64::from(random) / f64::from(u32::MAX));
        schedule.looked(since_boot().unwrap_or(now), looked, spread);
        Next::Continue
    })?;
    Ok(keeper)
}

/// Renews what starts cagents from outside of its versions, once this is the
/// version that starts. False means that it is worth another try.
fn settle() -> bool {
    let renew = || -> install::Result<bool> {
        let (install, running) = Install::of_running()?;
        if let Err(error) = cagents_stage::forget_copies(&install) {
            tracing::warn!(%error, "could not delete copies of what is stored");
        }
        if install.current()?.name() != running.name() {
            return Ok(false);
        }
        let lock = install.lock()?;
        install.write_starter(&lock)?;
        #[cfg(target_os = "linux")]
        if let Some(folders) = directories::BaseDirs::new() {
            let desktop = install::Desktop {
                data: folders.data_dir(),
                config: folders.config_dir(),
            };
            install.write_entries(&lock, &running, desktop)?;
        }
        Ok(true)
    };
    match renew() {
        Ok(settled) => settled,
        Err(install::Error::Busy) => false,
        Err(install::Error::NotInstalled) => true,
        Err(error) => {
            tracing::warn!(%error, "could not renew what starts cagents");
            true
        }
    }
}

fn wait(shared: &Shared, observed: u64, limit: Duration) -> Next {
    if shared.wake.wait(observed, Some(limit)) {
        Next::Continue
    } else {
        Next::Stop
    }
}

/// Lets a process of its own look once, and passes on what it says.
fn look(shared: &Shared, program: &Path) -> Looked {
    let mut child = match Command::new(program)
        .arg(PREPARE)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            tracing::warn!(%error, "could not look for a new version");
            return Looked::Offline;
        }
    };
    *shared.process() = libc::pid_t::try_from(child.id()).ok();
    if shared.wake.generation().is_none() {
        shared.end_process();
    }
    let mut last = None;
    if let Some(output) = child.stdout.take() {
        let mut output = BufReader::new(output);
        let mut line = Vec::new();
        while let Ok(1..) = (&mut output).take(LINE_LIMIT).read_until(b'\n', &mut line) {
            if let Ok(event) = serde_json::from_slice::<Event>(&line) {
                last = Some(event.clone());
                shared.say(event);
            }
            line.clear();
        }
    }
    *shared.process() = None;
    let ended = child.wait();
    match last {
        Some(Event::Ready { version, .. }) => {
            tracing::info!(version, "a new version is ready");
            Looked::Done
        }
        Some(Event::Current) => Looked::Done,
        Some(Event::Failed { reason, detail }) => {
            tracing::warn!(reason, detail, "a new version could not be prepared");
            Looked::Done
        }
        Some(Event::Busy) => Looked::Busy,
        Some(Event::Offline {
            reason,
            detail,
            pause,
        }) => {
            tracing::info!(reason, detail, "could not look for a new version");
            pause.map_or(Looked::Offline, |pause| {
                Looked::Refused(Duration::from_secs(pause))
            })
        }
        _ => {
            tracing::warn!(?ended, "looking for a new version was cut short");
            Looked::Offline
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt as _, time::Instant};

    const PROMPT: Duration = Duration::from_secs(20);

    fn until(what: &str, mut holds: impl FnMut() -> bool) {
        let started = Instant::now();
        while !holds() {
            assert!(started.elapsed() < PROMPT, "{what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn program(folder: &Path, script: &str) -> PathBuf {
        let path = folder.join("cagentsd");
        fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        path
    }

    #[test]
    fn it_looks_when_asked_even_if_it_should_not_by_itself() {
        let folder = tempfile::tempdir().unwrap();
        let program = program(
            folder.path(),
            r#"[ "$*" = --prepare-update ] || exit 1
echo >> "${0%/*}/looks"
echo '{"event":"found","version":"0.2.21","size":5}'
echo 'not an event'
echo '{"event":"of another version"}'
echo '{"event":"ready","version":"0.2.21","tree":"/x/versions/0.2.21-1"}'"#,
        );
        let keeper = keep(program, || false).unwrap();
        assert_eq!(keeper.handle().said(), None);
        keeper.handle().ask();
        let ready = Event::Ready {
            version: "0.2.21".into(),
            tree: "/x/versions/0.2.21-1".into(),
        };
        until("it never looked", || {
            keeper.handle().said().as_ref() == Some(&ready)
        });
        let looks = fs::read_to_string(folder.path().join("looks")).unwrap();
        assert_eq!(looks.lines().count(), 1);
    }

    #[test]
    fn whoever_ends_the_service_ends_the_look() {
        let folder = tempfile::tempdir().unwrap();
        let program = program(
            folder.path(),
            r#"echo $$ > "${0%/*}/number.new"
mv "${0%/*}/number.new" "${0%/*}/number"
sleep 60"#,
        );
        let keeper = keep(program, || false).unwrap();
        keeper.handle().ask();
        let number = folder.path().join("number");
        until("it never started", || number.exists());
        let process: libc::pid_t = fs::read_to_string(number).unwrap().trim().parse().unwrap();
        drop(keeper);
        until("it goes on", || {
            // SAFETY: signal 0 only asks whether the process is there.
            unsafe { libc::kill(process, 0) != 0 }
        });
    }
}
