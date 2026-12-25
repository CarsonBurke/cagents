//! Keeps the next version of cagents ready to run: looks for one every hour,
//! after the computer woke up and on every new network, without a window. It
//! also keeps what starts cagents from outside of its versions as new as the
//! version that runs.
//!
//! Looking, fetching and trying out happen in a process of their own, which
//! lets everything else on the computer go first and can be ended at any
//! moment. What it achieved is on disk, see [`crate::install`].

use std::{
    io::{self, Read as _},
    os::{fd::AsFd as _, unix::process::CommandExt as _},
    path::Path,
    process::{Command, ExitCode, Stdio},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use cagents_stage::{Event, Feed, Looked, Schedule, Stager};

use super::{
    service::{self, Next as Turn},
    wake::Wake,
};
use crate::{
    descriptor::wait_for_activity,
    install::{self, Install},
    process::clock::{SleepWatch, since_boot},
    settings::AppSettings,
    terminal_ipc::any_version::{Next, Preparing},
};

/// The argument that makes `cagentsd` look once and end.
pub const PREPARE: &str = "--prepare-update";

/// The argument that makes `cagentsd` say why this version was taken back, if
/// it was, and end.
pub const TAKEN_BACK: &str = "--taken-back";

/// How often it notices that the computer slept or changed networks.
const TICK: Duration = Duration::from_secs(30);
/// How long somebody waits for this to become the version that starts, which
/// takes it a minute after an update.
const UNSELECTED: Duration = Duration::from_secs(if cfg!(test) { 0 } else { 10 * 60 });
/// A nap shorter than this leaves the network as it was.
const NAP: Duration = Duration::from_secs(60);
/// A line is one event, and what a broken program prints is none.
const LINE_LIMIT: usize = 1 << 20;
/// How long one attempt to find, fetch and try out a version may run before it
/// is ended so later looks can resume from what already arrived.
const LOOK_LIMIT: Duration = Duration::from_secs(30 * 60);
/// Why a version was taken back is one sentence.
const ANSWER_LIMIT: usize = 16 << 10;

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
/// was offered, or offers an older one again. It asks the network once, which
/// can take half a minute.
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

/// [`taken_back`], for a service that is about to take over and must not have
/// a second thread yet: a process of its own asks. An answer that is not there
/// within `patience` is as good as none, and so is a computer without a
/// network.
pub(crate) fn taken_back_meanwhile(patience: Duration) -> Option<String> {
    if !updates_itself() {
        return None;
    }
    let mut asking = Command::new(crate::process::current_executable().ok()?);
    asking.arg(TAKEN_BACK);
    first_line(asking, patience)
}

/// What `command` prints first, if it does so within `patience`. It has ended
/// when this returns.
fn first_line(mut command: Command, patience: Duration) -> Option<String> {
    let deadline = Instant::now() + patience;
    crate::install_guard::sanitize_child_environment(&mut command);
    let mut asked = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut said = Vec::new();
    if let Some(mut output) = asked.stdout.take() {
        let mut piece = [0; 512];
        while said.len() < ANSWER_LIMIT
            && !said.contains(&b'\n')
            && wait_for_activity(output.as_fd(), libc::POLLIN, Some(deadline)).unwrap_or(false)
            && let Ok(count @ 1..) = output.read(&mut piece)
        {
            said.extend_from_slice(&piece[..count]);
        }
    }
    // It has nothing in hand that a kill could spoil.
    let _ = asked.kill();
    let _ = asked.wait();
    let (line, _) = str::from_utf8(&said).ok()?.split_once('\n')?;
    let line = line.trim();
    (!line.is_empty()).then(|| line.to_owned())
}

#[derive(Default)]
struct Shared {
    wake: Wake,
    asked: AtomicBool,
    /// The version somebody wants to have ready here, until that was tried.
    first: Mutex<Option<String>>,
    preparing: Mutex<Option<Preparing>>,
    /// Tells whoever watches that the answers of [`Handle`] may be others.
    changed: Wake,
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

    fn end_and_forget_process(&self) {
        let mut process = self.process();
        if let Some(pid) = process.take() {
            // SAFETY: it leads a group of its own and nobody has waited for
            // it, so the number is still its.
            unsafe { libc::kill(-pid, libc::SIGKILL) };
        }
    }

    fn preparing(&self) -> MutexGuard<'_, Option<Preparing>> {
        self.preparing
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn first(&self) -> MutexGuard<'_, Option<String>> {
        self.first.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn say(&self, event: &Event) {
        let mut preparing = self.preparing();
        if self.wake.generation().is_none() {
            return;
        }
        let now = after(event, preparing.take());
        // What ended is not what somebody has asked for meanwhile.
        *preparing = if now.as_ref().is_none_or(|now| now.why.is_some())
            && self.asked.load(Ordering::Acquire)
        {
            Some(looking(self.first().clone()))
        } else {
            now
        };
        drop(preparing);
        self.changed.notify();
    }

    /// Nobody looks for now, and nobody has asked for it.
    fn say_idle(&self) {
        let mut preparing = self.preparing();
        let looking = |it: &mut Preparing| it.state == Preparing::LOOKING;
        if !self.asked.load(Ordering::Acquire) && preparing.take_if(looking).is_some() {
            drop(preparing);
            self.changed.notify();
        }
    }

    /// Says why it goes on only at the next attempt.
    fn say_failed(&self, reason: &str) {
        self.say(&Event::Failed {
            reason: reason.into(),
            detail: String::new(),
        });
    }
}

/// Asks for the next version, and tells how far it is.
#[derive(Clone)]
pub(in crate::host) struct Handle(Arc<Shared>);

#[cfg(test)]
impl Handle {
    /// One that nobody looks for.
    pub(in crate::host) fn idle() -> Self {
        Self(Arc::default())
    }

    pub(in crate::host) fn preparing_for_test(preparing: Preparing) -> Self {
        let shared = Arc::new(Shared::default());
        *shared.preparing() = Some(preparing);
        Self(shared)
    }
}

impl Handle {
    /// Looks now, whatever the settings say; for `version` before others, if
    /// that one is to be ready here. It only gets ready, unless
    /// [`install::State::wanted`] says that somebody wants to run it. The error
    /// is a sentence for whoever asked.
    pub(in crate::host) fn ask(&self, version: Option<&str>) -> Result<(), String> {
        if let Some(version) = version
            && !cagents_stage::is_version(version)
        {
            return Err(format!("{version:?} is not a version of cagents"));
        }
        // Until this is written, no look can say that it is done with it.
        let mut preparing = self.0.preparing();
        if self.0.wake.generation().is_none() {
            return Err("This cagents is just stopping".into());
        }
        if let Some(version) = version {
            *self.0.first() = Some(version.to_owned());
        }
        self.0.asked.store(true, Ordering::Release);
        *preparing = Some(looking(version.map(str::to_owned)));
        drop(preparing);
        self.0.changed.notify();
        self.0.wake.notify();
        Ok(())
    }

    /// The version that can take over from this one at once.
    pub(in crate::host) fn next(&self) -> Option<Next> {
        let (install, running) = Install::of_running().ok()?;
        let next = install.next().ok()??;
        (next.name() != running.name()).then(|| Next {
            version: next.version().to_owned(),
            tree: Some(next.root().to_owned()),
        })
    }

    /// Wakes whenever [`Handle::next`] or [`Handle::preparing`] may answer
    /// something else, and stops with the service.
    pub(in crate::host) fn changed(&self) -> &Wake {
        &self.0.changed
    }

    /// How far it is with getting one ready.
    pub(in crate::host) fn preparing(&self) -> Option<Preparing> {
        self.0.preparing().clone()
    }
}

fn looking(version: Option<String>) -> Preparing {
    Preparing {
        state: Preparing::LOOKING.into(),
        version,
        ..Preparing::default()
    }
}

/// How far it is after `event`, which may not name the version it is about.
fn after(event: &Event, before: Option<Preparing>) -> Option<Preparing> {
    match event {
        Event::Unknown => return before,
        // Whoever waits goes on waiting: it goes on by itself once the other
        // one is done.
        Event::Busy => {
            return before.map(|before| match before.state.as_str() {
                Preparing::FAILED | Preparing::OFFLINE => before,
                _ => looking(before.version),
            });
        }
        _ => {}
    }
    let version = before.and_then(|before| before.version);
    let on = |state: &str, version: &str| Preparing {
        state: state.to_owned(),
        version: Some(version.to_owned()),
        ..Preparing::default()
    };
    Some(match event {
        Event::Found { version, size } => Preparing {
            size: *size,
            ..on(Preparing::FETCHING, version)
        },
        Event::Fetching {
            version,
            received,
            size,
        } => Preparing {
            received: *received,
            size: *size,
            ..on(Preparing::FETCHING, version)
        },
        Event::Verifying { version } => on(Preparing::VERIFYING, version),
        Event::Trying { version } => on(Preparing::TRYING, version),
        Event::Offline { .. } => Preparing {
            state: Preparing::OFFLINE.into(),
            version,
            ..Preparing::default()
        },
        Event::Failed { reason, .. } => Preparing {
            state: Preparing::FAILED.into(),
            version,
            why: Some(reason.clone()),
            ..Preparing::default()
        },
        Event::Ready { .. } | Event::Current | Event::Busy | Event::Unknown => return None,
    })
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
        *self.0.0.preparing() = None;
        self.0.0.changed.stop();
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
    let may_look = |asked| is_selected() && (asked || by_itself());
    keep(move || Command::new(&program), may_look).map(Some)
}

/// Whether cagents gets its new versions itself here.
pub(in crate::host) fn updates_itself() -> bool {
    !matches!(Install::of_running(), Err(install::Error::NotInstalled))
}

/// Whether this version is the one that starts. As long as another one is,
/// also because this one has yet to prove itself, nothing can be tried out
/// that is to follow this one.
fn is_selected() -> bool {
    Install::of_running().is_ok_and(|(install, running)| {
        install
            .current()
            .is_ok_and(|current| current.name() == running.name())
    })
}

/// Whether it looks without being asked. Somebody who wants a version waits
/// for it also if it doesn't.
fn by_itself() -> bool {
    let wanted = || {
        let (install, _) = Install::of_running().ok()?;
        install.state().wanted
    };
    // Somebody may have turned it off in settings that cannot be read now.
    setting(|settings| settings.check_for_updates).unwrap_or(false) || wanted().is_some()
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

/// Looks with `cagentsd`, whenever `may_look` allows it, which is told whether
/// somebody asked.
fn keep(
    cagentsd: impl Fn() -> Command + Send + 'static,
    may_look: fn(asked: bool) -> bool,
) -> io::Result<Keeper> {
    let shared = Arc::new(Shared::default());
    let keeper = Keeper(Handle(Arc::clone(&shared)));
    let mut schedule = Schedule::new(since_boot()?);
    let mut sleeps = SleepWatch::new(NAP);
    let mut network = cagents_stage::network();
    let mut settled = false;
    let mut settle_warned = SettleWarned::default();
    // Since when somebody waits for a look that has an answer.
    let mut waits_since = None;
    service::spawn("cagents-next-version", TICK, move || {
        let Some(observed) = shared.wake.generation() else {
            return Turn::Stop;
        };
        if !settled {
            settled = settle(&mut settle_warned);
            // What was asked for before could not be had until now.
            if settled && waits_since.is_some() {
                schedule.ask();
            }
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
            waits_since = Some(now);
        }
        let left = schedule.wait(now);
        if !left.is_zero() {
            return wait(&shared, observed, left.min(TICK));
        }
        let waited_for = waits_since.is_some();
        let looked = if (waited_for || network != 0) && may_look(waited_for) {
            look(&shared, cagentsd())
        } else {
            match waits_since {
                Some(since) if now.saturating_sub(since) >= UNSELECTED => {
                    shared.say_failed("another version of cagents is selected here");
                    waits_since = None;
                }
                Some(_) => {}
                None => shared.say_idle(),
            }
            // As if somebody else were at it: it may be different soon.
            Looked::Busy
        };
        if looked == Looked::Done {
            waits_since = None;
        }
        let spread = getrandom::u32().map_or(0.5, |random| f64::from(random) / f64::from(u32::MAX));
        schedule.looked(since_boot().unwrap_or(now), looked, spread);
        Turn::Continue
    })?;
    Ok(keeper)
}

#[derive(Default)]
struct SettleWarned {
    retire: bool,
    forget: bool,
    renew: bool,
}

/// Whether a failed `settle` is transient and worth retrying on a later tick.
fn retry_settle(error: &install::Error) -> bool {
    match error {
        install::Error::Busy => true,
        install::Error::Io { source, .. } => matches!(
            source.kind(),
            io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
        ),
        install::Error::NotInstalled | install::Error::Invalid(_) => false,
    }
}

/// Renews what starts cagents from outside of its versions, once this is the
/// version that starts. False means that it is worth another try.
fn settle(warned: &mut SettleWarned) -> bool {
    let mut renew = || -> install::Result<bool> {
        let (install, running) = Install::of_running()?;
        if install.current()?.name() != running.name() {
            return Ok(false);
        }
        if let Err(error) = crate::install_guard::retire_staged_owner(running.root())
            && !std::mem::replace(&mut warned.retire, true)
        {
            tracing::warn!(%error, "could not remove the staged owner marker");
        }
        if let Err(error) = cagents_stage::forget_copies(&install)
            && !std::mem::replace(&mut warned.forget, true)
        {
            tracing::warn!(%error, "could not delete copies of what is stored");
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
    let outcome = renew();
    settle_outcome(outcome, warned)
}

fn settle_outcome(outcome: install::Result<bool>, warned: &mut SettleWarned) -> bool {
    match outcome {
        Ok(settled) => {
            if settled {
                *warned = SettleWarned::default();
            }
            settled
        }
        Err(install::Error::NotInstalled) => true,
        Err(error) if retry_settle(&error) => {
            if !matches!(error, install::Error::Busy) && !std::mem::replace(&mut warned.renew, true)
            {
                tracing::warn!(%error, "could not renew what starts cagents; will retry");
            }
            false
        }
        Err(error) => {
            tracing::warn!(%error, "could not renew what starts cagents");
            true
        }
    }
}

fn wait(shared: &Shared, observed: u64, limit: Duration) -> Turn {
    if shared.wake.wait(observed, Some(limit)) {
        Turn::Continue
    } else {
        Turn::Stop
    }
}

/// Lets a process of its own look once, and passes on what it says.
fn look(shared: &Shared, cagentsd: Command) -> Looked {
    look_within(shared, cagentsd, LOOK_LIMIT)
}

fn look_within(shared: &Shared, mut cagentsd: Command, limit: Duration) -> Looked {
    let first = shared.first().clone();
    let mut child = match cagentsd
        .arg(PREPARE)
        .args(first.iter().flat_map(|first| ["--first", first]))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .process_group(0)
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            tracing::warn!(%error, "could not look for a new version");
            shared.say_failed("could not look for a new version");
            return Looked::Offline;
        }
    };
    *shared.process() = libc::pid_t::try_from(child.id()).ok();
    if shared.wake.generation().is_none() {
        shared.end_process();
    }
    let deadline = Instant::now() + limit;
    let mut timed_out = false;
    let mut last = None;
    let mut handle_line = |bytes: &[u8]| {
        if let Ok(event) = serde_json::from_slice::<Event>(bytes) {
            let event = match (event, &first) {
                // Whoever asked for one learns what became of it.
                (Event::Current, Some(first))
                    if cagents_stage::newer(first, crate::version()).unwrap_or(true) =>
                {
                    Event::Failed {
                        reason: format!("cagents {first} is not available for this computer"),
                        detail: String::new(),
                    }
                }
                (event, _) => event,
            };
            shared.say(&event);
            last = Some(event);
        }
    };
    if let Some(mut output) = child.stdout.take() {
        let mut chunk = [0_u8; 4096];
        let mut line = Vec::new();
        let mut oversized = false;
        loop {
            match wait_for_activity(output.as_fd(), libc::POLLIN, Some(deadline)) {
                Ok(false) => {
                    timed_out = true;
                    break;
                }
                Ok(true) => match output.read(&mut chunk) {
                    Ok(0) => {
                        if !oversized && !line.is_empty() {
                            handle_line(&line);
                        }
                        break;
                    }
                    Ok(count) => {
                        let mut rest = &chunk[..count];
                        while let Some(newline) = rest.iter().position(|&byte| byte == b'\n') {
                            let part = &rest[..newline];
                            if !oversized && line.len() + part.len() <= LINE_LIMIT {
                                line.extend_from_slice(part);
                                handle_line(&line);
                            }
                            line.clear();
                            oversized = false;
                            rest = &rest[newline + 1..];
                        }
                        if !oversized {
                            if line.len() + rest.len() <= LINE_LIMIT {
                                line.extend_from_slice(rest);
                            } else {
                                line.clear();
                                oversized = true;
                            }
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                },
                Err(_) => break,
            }
        }
    }
    let mut ended = None;
    if !timed_out {
        loop {
            {
                let mut slot = shared.process();
                match child.try_wait() {
                    Ok(Some(status)) => {
                        *slot = None;
                        ended = Some(Ok(status));
                        break;
                    }
                    Ok(None) => {}
                    Err(error) => {
                        *slot = None;
                        ended = Some(Err(error));
                        break;
                    }
                }
            }
            if Instant::now() >= deadline {
                timed_out = true;
                break;
            }
            if shared.wake.generation().is_none() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    let ended = match ended {
        Some(ended) => ended,
        None => {
            shared.end_and_forget_process();
            child.wait()
        }
    };
    if timed_out && shared.wake.generation().is_some() {
        tracing::warn!(?ended, "looking for a new version took too long");
        shared.say(&Event::Offline {
            reason: "looking for a new version took too long".into(),
            detail: String::new(),
            pause: None,
        });
        return Looked::Offline;
    }
    if matches!(
        last,
        Some(Event::Ready { .. } | Event::Current | Event::Failed { .. })
    ) {
        // Unless somebody has asked for this or another one meanwhile.
        let _preparing = shared.preparing();
        if !shared.asked.load(Ordering::Acquire) {
            *shared.first() = None;
        }
    }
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
        // It was ended together with the service.
        _ if shared.wake.generation().is_none() => Looked::Busy,
        _ => {
            tracing::warn!(?ended, "looking for a new version was cut short");
            shared.say_failed("getting the new version ready was cut short");
            Looked::Offline
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const PROMPT: Duration = Duration::from_secs(20);

    fn until(what: &str, mut holds: impl FnMut() -> bool) {
        let started = Instant::now();
        while !holds() {
            assert!(started.elapsed() < PROMPT, "{what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Runs `script` instead of `cagentsd`, only when asked. The shell reads it,
    /// as a program that was just written may not start while another test
    /// starts one.
    fn keeper(folder: &Path, script: &str) -> Keeper {
        let path = folder.join("cagentsd");
        fs::write(&path, script).unwrap();
        let cagentsd = move || {
            let mut shell = Command::new("/bin/sh");
            shell.arg(&path);
            shell
        };
        keep(cagentsd, |asked| asked).unwrap()
    }

    #[test]
    fn it_looks_when_asked_even_if_it_should_not_by_itself() {
        let folder = tempfile::tempdir().unwrap();
        let keeper = keeper(
            folder.path(),
            r#"echo "$*" >> "${0%/*}/looks"
echo '{"event":"found","version":"0.2.21","size":5}'
echo 'not an event'
echo '{"event":"of another version"}'
echo '{"event":"ready","version":"0.2.21","tree":"/x/versions/0.2.21-1"}'"#,
        );
        assert_eq!(keeper.handle().preparing(), None);
        let looks = || fs::read_to_string(folder.path().join("looks")).unwrap_or_default();
        let changed = keeper.0.0.changed.generation().unwrap();
        for (version, expected) in [
            (Some("0.2.21"), "--prepare-update --first 0.2.21\n"),
            (None, "--prepare-update --first 0.2.21\n--prepare-update\n"),
        ] {
            keeper.handle().ask(version).unwrap();
            until("it never looked", || {
                looks() == expected && keeper.handle().preparing().is_none()
            });
            // It forgets the version only after it has said so.
            until("it still wants it", || keeper.0.0.first().is_none());
        }
        assert!(keeper.handle().changed().wait(changed, None));
        assert!(keeper.handle().ask(Some("../0.2.21")).is_err());
        assert_eq!(looks().lines().count(), 2);
    }

    #[test]
    fn whoever_waits_is_told_how_far_it_is() {
        let mut now = Some(looking(None));
        let mut told_after = |event: &str| {
            now = after(&serde_json::from_str(event).unwrap(), now.take());
            serde_json::to_string(&now).unwrap()
        };
        for (event, told) in [
            (
                r#"{"event":"fetching","version":"0.2.21","received":2,"size":5}"#,
                r#"{"state":"fetching","version":"0.2.21","received":2,"size":5}"#,
            ),
            (
                r#"{"event":"trying","version":"0.2.21"}"#,
                r#"{"state":"trying","version":"0.2.21"}"#,
            ),
            (
                r#"{"event":"failed","reason":"no room","detail":"for us"}"#,
                r#"{"state":"failed","version":"0.2.21","why":"no room"}"#,
            ),
            (
                r#"{"event":"offline","reason":"no network"}"#,
                r#"{"state":"offline","version":"0.2.21"}"#,
            ),
            (
                r#"{"event":"busy"}"#,
                r#"{"state":"offline","version":"0.2.21"}"#,
            ),
            (
                r#"{"event":"verifying","version":"0.2.21"}"#,
                r#"{"state":"verifying","version":"0.2.21"}"#,
            ),
            (
                r#"{"event":"busy"}"#,
                r#"{"state":"looking","version":"0.2.21"}"#,
            ),
            (
                r#"{"event":"of another version"}"#,
                r#"{"state":"looking","version":"0.2.21"}"#,
            ),
            (r#"{"event":"current"}"#, "null"),
            // Nobody waits for this one.
            (r#"{"event":"busy"}"#, "null"),
        ] {
            assert_eq!(told_after(event), told);
        }
    }

    #[test]
    fn a_look_that_was_cut_short_is_said_to_have_failed() {
        let folder = tempfile::tempdir().unwrap();
        let keeper = keeper(
            folder.path(),
            r#"echo '{"event":"trying","version":"0.2.21"}'; exit 1"#,
        );
        keeper.handle().ask(None).unwrap();
        until("it is still said to be at it", || {
            let preparing = keeper.handle().preparing();
            preparing.is_some_and(|it| {
                it.state == Preparing::FAILED && it.version.as_deref() == Some("0.2.21")
            })
        });
    }

    #[test]
    fn whoever_asked_for_a_version_learns_that_it_cannot_be_had() {
        let folder = tempfile::tempdir().unwrap();
        let keeper = keeper(folder.path(), r#"echo '{"event":"current"}'"#);
        for (version, why) in [
            (
                "99.0.0",
                Some("cagents 99.0.0 is not available for this computer"),
            ),
            (crate::version(), None),
            ("0.0.1", None),
        ] {
            keeper.handle().ask(Some(version)).unwrap();
            until("nobody says so", || {
                let preparing = keeper.handle().preparing();
                preparing.is_none_or(|it| it.state != Preparing::LOOKING)
            });
            let preparing = keeper.handle().preparing();
            assert_eq!(preparing.and_then(|it| it.why).as_deref(), why);
        }
    }

    #[test]
    fn nobody_waits_forever_for_a_version_that_is_not_selected() {
        let cagentsd = || -> Command { panic!("it must not look") };
        let keeper = keep(cagentsd, |_| false).unwrap();
        keeper.handle().ask(None).unwrap();
        until("nobody says so", || {
            let preparing = keeper.handle().preparing();
            preparing.is_some_and(|it| it.state == Preparing::FAILED && it.why.is_some())
        });
    }

    #[test]
    fn what_is_asked_for_during_a_look_is_not_said_to_be_done() {
        let handle = Handle(Arc::default());
        let ready = Event::Ready {
            version: "0.2.21".into(),
            tree: "/x/versions/0.2.21-1".into(),
        };
        handle.ask(Some("0.2.22")).unwrap();
        for over in [
            &ready,
            &Event::Current,
            &Event::Failed {
                reason: "no room".into(),
                detail: String::new(),
            },
        ] {
            handle.0.say(over);
            assert_eq!(handle.preparing(), Some(looking(Some("0.2.22".into()))));
        }
        handle.0.asked.store(false, Ordering::Release);
        handle.0.say(&ready);
        assert_eq!(handle.preparing(), None);
    }

    #[test]
    fn an_answer_that_comes_too_late_is_none() {
        let say = |script: &str, patience| {
            let mut command = Command::new("/bin/sh");
            command.args(["-c", script]);
            first_line(command, patience)
        };
        let soon = Duration::from_secs(10);
        let why = "cagents 0.2.21 was taken back: it loses chats";
        assert_eq!(say(&format!("echo '{why}'"), soon).as_deref(), Some(why));
        // It is heard without waiting for the end.
        let asked = Instant::now();
        let heard = say(&format!("echo '{why}'; exec sleep 60"), soon);
        assert_eq!(heard.as_deref(), Some(why));
        assert!(asked.elapsed() < soon);
        for silent in ["exit 1", "echo", "printf 'half a senten'"] {
            assert_eq!(say(silent, soon), None, "{silent}");
        }
        assert_eq!(say("exec sleep 60", Duration::from_millis(50)), None);
    }

    #[test]
    fn whoever_ends_the_service_ends_the_look() {
        let folder = tempfile::tempdir().unwrap();
        let keeper = keeper(
            folder.path(),
            r#"echo $$ > "${0%/*}/number.new"
mv "${0%/*}/number.new" "${0%/*}/number"
sleep 60"#,
        );
        keeper.handle().ask(None).unwrap();
        let number = folder.path().join("number");
        until("it never started", || number.exists());
        let process: libc::pid_t = fs::read_to_string(number).unwrap().trim().parse().unwrap();
        let handle = keeper.handle();
        assert!(handle.preparing().is_some());
        drop(keeper);
        assert_eq!(handle.preparing(), None);
        assert!(handle.ask(None).is_err());
        until("it goes on", || {
            // SAFETY: signal 0 only asks whether the process is there.
            unsafe { libc::kill(process, 0) != 0 }
        });
    }
    #[test]
    fn settle_retries_when_disk_is_full_and_gives_up_on_permanent_errors() {
        let io_err = |kind| install::Error::Io {
            path: "/prefix/start".into(),
            source: io::Error::from(kind),
        };
        let mut warned = SettleWarned {
            retire: true,
            forget: true,
            renew: false,
        };
        assert!(!settle_outcome(
            Err(io_err(io::ErrorKind::StorageFull)),
            &mut warned
        ));
        assert!(warned.renew);
        assert!(!settle_outcome(
            Err(io_err(io::ErrorKind::QuotaExceeded)),
            &mut warned
        ));
        assert!(!settle_outcome(Err(install::Error::Busy), &mut warned));
        assert!(settle_outcome(Ok(true), &mut warned));
        assert!(!warned.retire && !warned.forget && !warned.renew);

        assert!(settle_outcome(
            Err(io_err(io::ErrorKind::PermissionDenied)),
            &mut warned
        ));
        assert!(settle_outcome(
            Err(install::Error::NotInstalled),
            &mut warned
        ));
    }

    #[test]
    fn a_stalled_look_is_ended_so_later_looks_can_go_on() {
        let folder = tempfile::tempdir().unwrap();
        let script = folder.path().join("cagentsd");
        fs::write(
            &script,
            r#"echo $$ > "${0%/*}/number.new"
mv "${0%/*}/number.new" "${0%/*}/number"
echo '{"event":"fetching","version":"0.2.21","received":1,"size":100}'
echo '{"event":"fetching","version":"0.2.21","received":2,"size":100}'
exec sleep 60"#,
        )
        .unwrap();
        let shared = Arc::new(Shared::default());
        let mut command = Command::new("/bin/sh");
        command.arg(&script);
        let started = Instant::now();
        let outcome = look_within(&shared, command, Duration::from_millis(500));
        assert_eq!(outcome, Looked::Offline);
        assert!(started.elapsed() < Duration::from_secs(5));
        let preparing = shared.preparing().clone().unwrap();
        assert_eq!(preparing.state, Preparing::OFFLINE);
        assert_eq!(preparing.version.as_deref(), Some("0.2.21"));
        let process: libc::pid_t = fs::read_to_string(folder.path().join("number"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        until("the stalled process goes on", || {
            // SAFETY: signal 0 only asks whether the process is there.
            unsafe { libc::kill(process, 0) != 0 }
        });
    }
}
