//! Replaces the running version at once, instead of through the long update
//! that asks, waits and may refuse.
//!
//! Since 0.2.19, everything the background service hosts outlives it: a new
//! service finds the chats and terminals again, as after a crash. So this
//! version's starts beside it, the old one is killed, and the new one goes on.
//!
//! Not every provider outlives it. What such a chat was doing is noted before
//! the kill: the new service has the agents among them go on, and the windows
//! offer to resume the others. The permission mode of every chat that ends is
//! noted too, also of one at rest, and the chat goes on in it.
//!
//! 0.2.19 couldn't open its registry again once this version has. A copy made
//! between the two brings it back when this version doesn't start here.
//!
//! Any step can be the last one. A second run for the same job looks at what
//! is there and goes on from it.

use super::installed::{DAEMON_BINARY, UI_BINARY};
use super::*;
#[cfg(target_os = "linux")]
use crate::instance::{WindowDisplay, WindowDisplays};
use crate::{
    agent::Provider,
    chat::{
        launch_permission::{PermissionPreview, recipe_permission_mode},
        permission_mode::same_mode,
    },
    daemon::{RuntimePaths, lease_handoff::LeaseHandoff, standby::Parked},
    install_guard::CurrentExchange,
    instance::UiUpdateGuard,
    model::TerminalId,
    pinned_process::PinnedProcess,
};
#[cfg(target_os = "linux")]
use std::collections::BTreeSet;

#[cfg(target_os = "linux")]
mod package;

#[cfg(target_os = "linux")]
pub use package::{
    PACKAGE_UPGRADE_LIMIT, finish_package_upgrade, package_upgrade_waits, run_package_upgrade,
};

/// The oldest release whose service can be killed under what it hosts.
const OLDEST_REPLACEABLE: Version = Version::new(0, 2, 19);
/// How long whoever opened a window or began an update may take to let go of
/// the launch fence.
const FENCE_WAIT: Duration = Duration::from_secs(60);
/// How long a killed service may take to be gone.
const STOP_WAIT: Duration = Duration::from_secs(30);
/// How long windows that saved themselves may take to close.
const CLOSE_WAIT: Duration = Duration::from_secs(45);
/// How long the service to be killed may take to say what it hosts.
const NOTE_WAIT: Duration = Duration::from_secs(10);
/// How much longer a service may take to start for each session it finds again.
const SESSION_WAIT: Duration = Duration::from_secs(3);
/// The least it may take longer, whether or not their number is known.
const SESSIONS_WAIT: Duration = Duration::from_secs(300);
/// What the registry and its log may grow by between their copy's space being
/// taken and its being made.
const STORE_GROWTH: u64 = 8 << 20;

/// Finishes the update `job_id` in place of the installed version's worker,
/// which waits for the installer that runs this. False leaves the update to
/// that worker.
#[cfg(target_os = "linux")]
pub fn take_over(job_id: &str) -> Result<bool, UpdateError> {
    let candidate = locate(&crate::process::current_executable()?)?;
    let state = state_dir(&candidate.prefix)?;
    let Some(mut job) = read_job(&state)?.filter(|job| job.id == job_id) else {
        return Ok(false);
    };
    let Some(worker) = waiting_worker(job_id)? else {
        return Ok(false);
    };
    if !job.phase.is_terminal() {
        let Some(result) = replace(&state, &mut job, &candidate, Fence::Inherited).transpose()
        else {
            return Ok(false);
        };
        let replaced = result.is_ok();
        if !replaced && let Ok(kept) = Kept::of(job_id) {
            // Release reserved scratch space before recording the failure so
            // a full disk does not prevent writing `status.json`.
            let _ = kept.forget_partial();
        }
        let result = finish_worker(&state, &mut job, result, &mut floor::Survivors::default());
        let recorded = read_job(&state)
            .is_ok_and(|saved| saved.is_some_and(|it| it.id == job.id && it.phase == job.phase));
        if !recorded && !replaced {
            return result.map(|()| true);
        }
    }
    // That worker would go on with its own update.
    worker.signal(libc::SIGKILL)?;
    worker.wait_for_exit(STOP_WAIT)?;
    forget(job_id);
    Ok(true)
}

/// Removes what [`replace`] kept, once the update's result is recorded. While
/// no service runs, it may be all there is of the previous version's.
pub(super) fn forget(job: &str) {
    let forgotten = RuntimePaths::discover()
        .and_then(|paths| crate::daemon::running_process_at(&paths))
        .map_err(io::Error::other)
        .and_then(|serving| match serving {
            Some(_) => Kept::of(job)?.remove(),
            None => Ok(()),
        });
    if let Err(error) = forgotten {
        eprintln!("Could not remove what the update kept: {error}");
    }
}

/// What a killed service hosted.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Hosted {
    /// How many sessions it had, if it could say.
    sessions: Option<u32>,
    /// The conversations at work that ended with it.
    pub ended: Vec<EndedChat>,
    /// The permission mode of each conversation that ended with it, also of
    /// one at rest.
    pub modes: Vec<EndedMode>,
    /// The conversations that ended with it by the names their providers gave
    /// them, which it may have kept to itself.
    pub names: Vec<EndedName>,
    /// The Codex conversations whose provider went on without it, unless they
    /// were being stopped.
    pub stayed: Vec<StayedChat>,
    /// When it was about to be killed, in Unix milliseconds.
    pub ended_ms: u64,
    /// Whether the update's record has the windows offer to resume them.
    pub offered: bool,
}

#[derive(Serialize, Deserialize)]
pub struct EndedChat {
    outcome: in_flight::Outcome,
    pub provider: crate::agent::Provider,
    /// The provider's name for it, if it had one.
    pub conversation: Option<String>,
    permission_mode: Option<String>,
}

/// The permission mode a conversation had last. It says nothing of whether that
/// was at work.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct EndedMode {
    pub chat: TerminalId,
    pub provider: Provider,
    /// The provider's name for the conversation, if it had one.
    pub conversation: Option<String>,
    pub mode: String,
    /// Whether it was launched in this mode, which its next process then has
    /// anyway.
    pub as_launched: bool,
    /// Until when the service knew of every change, in Unix milliseconds, if it
    /// could say. A conversation whose provider had ended can have gone on
    /// elsewhere since.
    pub known_until: Option<u64>,
}

/// A conversation whose provider goes on without the service that asked it.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct StayedChat {
    pub chat: TerminalId,
    /// The permission mode it has.
    pub permission_mode: Option<String>,
}

/// What a provider calls the conversation of a chat. It is opened again by that.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct EndedName {
    pub chat: TerminalId,
    pub provider: Provider,
    pub conversation: String,
}

impl EndedChat {
    pub fn id(&self) -> TerminalId {
        self.outcome.work.id
    }

    /// The permission mode it had last, which its agent keeps.
    pub fn permission_mode(&self) -> Option<&str> {
        self.permission_mode.as_deref()
    }
}

impl Hosted {
    /// Reads the note a service is started with; see
    /// [`crate::daemon::standby::Activated::ended`].
    pub fn read(note: &Path) -> io::Result<Self> {
        Ok(match optional(fs::read(note))? {
            Some(note) => serde_json::from_slice(&note)?,
            None => Self::default(),
        })
    }

    /// Asks the running service, whose answers stay in `self` as far as it
    /// gave any. A chat whose helper keeps its provider isn't touched by the
    /// kill, but the service saved nothing that tells whether a Codex agent was
    /// being stopped. The windows saved the messages their providers hadn't
    /// taken yet, and give them back.
    fn observe(&mut self, paths: &RuntimePaths) -> Result<(), UpdateError> {
        let mut asked = Asked::of(paths)?;
        let service = &mut asked.service;
        let impact = service.upgrade_impact(impact::Policy::Interrupt);
        if let Ok(impact) = &impact {
            self.sessions = Some(impact.sessions.len().try_into().unwrap_or(u32::MAX));
        }
        let listed = service.list_chats()?;
        // The ones whose conversations have the mode they show, or one that no
        // other chat can tell.
        let mut keep = Vec::new();
        // Their modes count also where the impact can't be had.
        for chat in &listed {
            let session = impact
                .iter()
                .flat_map(|impact| &impact.sessions)
                .find(|session| {
                    session.kind == impact::SessionKind::NativeChat && session.id == chat.id
                });
            if session.is_some_and(|session| session.disposition == impact::Disposition::Continues)
            {
                if chat.launch.provider == Provider::Codex {
                    let shown = asked.about(chat);
                    self.stayed
                        .extend(shown.and_then(|shown| StayedChat::observe(chat, &shown)));
                }
                keep.push(chat.clone());
                continue;
            }
            match asked.about(chat) {
                Some(snapshot) => {
                    let title = session.map(|session| session.title.clone());
                    if self.note(title, chat, &snapshot) {
                        keep.push(named(chat, &snapshot));
                    }
                }
                None => {
                    self.names.extend(EndedName::observe(chat, None));
                    // An earlier chat of its conversation can't speak for it.
                    keep.push(chat.clone());
                    eprintln!("The service didn't say what one of its chats is doing");
                }
            }
        }
        // It leaves out the ones whose provider it stopped while they were
        // idle, but still knows their modes.
        let saved = asked.service.saved_chats().unwrap_or_else(|error| {
            eprintln!("Could not see which chats are at rest: {error}");
            Vec::new()
        });
        let until = Instant::now() + NOTE_WAIT;
        for chat in saved {
            // An earlier chat of a conversation can have had another mode.
            if listed.iter().any(|it| it.id == chat.id)
                || keep.iter().any(|it| is_same_conversation(it, &chat))
            {
                continue;
            }
            if Instant::now() >= until {
                eprintln!("Not every chat at rest said its permission mode in time");
                break;
            }
            if let Some(snapshot) = asked.about(&chat) {
                self.note_at_rest(&chat, &snapshot, &mut keep);
            }
        }
        impact.map(drop)
    }

    /// Notes what `snapshot` shows of `chat`, whose mode counts unless one of
    /// `keep` speaks for its conversation. The service may not have listed the
    /// name that tells so.
    fn note_at_rest(
        &mut self,
        chat: &crate::chat::Session,
        snapshot: &crate::chat::Snapshot,
        keep: &mut Vec<crate::chat::Session>,
    ) {
        let named = named(chat, snapshot);
        if keep.iter().any(|it| is_same_conversation(it, &named)) {
            self.names.extend(EndedName::observe(chat, Some(snapshot)));
        } else if self.note(None, chat, snapshot) {
            keep.push(named);
        }
    }

    /// Notes what `snapshot` shows of `chat`, which ends with the service. The
    /// service names its `title` where it has something to lose. False if that
    /// doesn't show its mode.
    pub fn note(
        &mut self,
        title: Option<String>,
        chat: &crate::chat::Session,
        snapshot: &crate::chat::Snapshot,
    ) -> bool {
        self.ended
            .extend(title.and_then(|title| EndedChat::observe(title, chat, snapshot)));
        self.names.extend(EndedName::observe(chat, Some(snapshot)));
        let mode = EndedMode::observe(chat, snapshot);
        let is_shown = mode.is_some();
        self.modes.extend(mode);
        is_shown
    }
}

/// The running service, asked about one chat after the other.
struct Asked<'a> {
    paths: &'a RuntimePaths,
    service: source::Client,
    /// How long answers that don't come may still hold up the update.
    patience: Duration,
}

impl<'a> Asked<'a> {
    fn of(paths: &'a RuntimePaths) -> Result<Self, UpdateError> {
        Ok(Self {
            paths,
            service: Self::connect(paths)?,
            patience: NOTE_WAIT,
        })
    }

    fn connect(paths: &RuntimePaths) -> Result<source::Client, UpdateError> {
        Ok(source::Client::connect(&paths.socket)
            .map_err(|error| invalid(error.to_string()))?
            .with_busy_patience(source::BusyPatience::shared_for(NOTE_WAIT)))
    }

    /// What it shows of `chat`, if it has anything of it.
    fn about(&mut self, chat: &crate::chat::Session) -> Option<crate::chat::Snapshot> {
        if self.patience.is_zero() {
            return None;
        }
        let asked = Instant::now();
        let error = match self.service.shown_chat(chat.clone()) {
            Ok(shown) => return shown,
            Err(error) => error,
        };
        eprintln!("Could not see what a chat is doing: {error}");
        self.patience = match Self::connect(self.paths) {
            Ok(service) => {
                self.service = service;
                self.patience.saturating_sub(asked.elapsed())
            }
            Err(_) => Duration::ZERO,
        };
        None
    }
}

/// Whether both are the same conversation, which can be open more than once.
fn is_same_conversation(one: &crate::chat::Session, other: &crate::chat::Session) -> bool {
    let (it, that) = (&one.launch, &other.launch);
    let has_name = it.session_id.is_some();
    one.id == other.id
        || (has_name && it.provider == that.provider && it.session_id == that.session_id)
}

/// The permission mode a chat is to go on in, once its provider has said which
/// it has. Before that, a chat shows its launch's or the provider's own, as a
/// reader of its saved history does. A wider mode waiting on a turn or restart
/// is never treated as committed before the provider enters it.
fn mode_had(snapshot: &crate::chat::Snapshot, provider: crate::agent::Provider) -> Option<&str> {
    let had_provider = snapshot.turn_generation > 0 || snapshot.provider_parked;
    let is_known = snapshot.read_only_reason.is_none()
        && (snapshot.ready || (snapshot.exited && had_provider));
    snapshot
        .committed_permission_mode(provider)
        .filter(|_| is_known)
}

impl EndedMode {
    fn observe(chat: &crate::chat::Session, snapshot: &crate::chat::Snapshot) -> Option<Self> {
        let provider = chat.launch.provider;
        let mode = mode_had(snapshot, provider)?;
        let as_launched = match recipe_permission_mode(&chat.launch.recipe, provider) {
            PermissionPreview::Known(Some(launched)) => same_mode(provider, &launched, mode),
            _ => false,
        };
        Some(Self {
            chat: chat.id,
            provider,
            conversation: name_of(chat, Some(snapshot)).cloned(),
            mode: mode.to_owned(),
            as_launched,
            known_until: if snapshot.exited {
                snapshot.finished_at
            } else {
                crate::chat::now_ms()
            },
        })
    }
}

impl EndedName {
    fn observe(
        chat: &crate::chat::Session,
        snapshot: Option<&crate::chat::Snapshot>,
    ) -> Option<Self> {
        // A helper saves the name itself.
        if chat.native_continuity.retains_provider() {
            return None;
        }
        Some(Self {
            chat: chat.id,
            provider: chat.launch.provider,
            conversation: name_of(chat, snapshot)?.clone(),
        })
    }
}

/// `chat` with the name that its `snapshot` may have for its conversation.
fn named(chat: &crate::chat::Session, snapshot: &crate::chat::Snapshot) -> crate::chat::Session {
    let mut named = chat.clone();
    named.launch.session_id = name_of(chat, Some(snapshot)).cloned();
    named
}

/// The provider's name for the conversation of `chat`, if the service or its
/// `snapshot` has one.
fn name_of<'a>(
    chat: &'a crate::chat::Session,
    snapshot: Option<&'a crate::chat::Snapshot>,
) -> Option<&'a String> {
    let shown = snapshot.and_then(|snapshot| snapshot.session_id.as_ref());
    chat.launch.session_id.as_ref().or(shown)
}

impl StayedChat {
    fn observe(chat: &crate::chat::Session, snapshot: &crate::chat::Snapshot) -> Option<Self> {
        // Whoever stops a turn doesn't want it to go on.
        (!snapshot.stopping()).then(|| Self {
            chat: chat.id,
            permission_mode: mode_had(snapshot, chat.launch.provider).map(str::to_owned),
        })
    }
}

impl EndedChat {
    fn observe(
        label: String,
        chat: &crate::chat::Session,
        snapshot: &crate::chat::Snapshot,
    ) -> Option<Self> {
        let work = in_flight::InFlight::observe(chat.id, chat.launch.provider, snapshot);
        // Whoever stops a turn doesn't want it to go on.
        if work.is_empty() || snapshot.stopping() {
            return None;
        }
        let resume_point = floor::update_resume_point(&chat.launch, snapshot);
        Some(Self {
            outcome: in_flight::Outcome {
                work,
                resume: in_flight::ResumeData::default(),
                resume_unverified: resume_point.is_none(),
                resume_point,
                label,
                fate: in_flight::Fate::Interrupted,
            },
            provider: chat.launch.provider,
            conversation: chat.launch.session_id.clone(),
            permission_mode: mode_had(snapshot, chat.launch.provider).map(str::to_owned),
        })
    }
}

/// The update worker above this process.
#[cfg(target_os = "linux")]
fn waiting_worker(job_id: &str) -> io::Result<Option<PinnedProcess>> {
    let mut pid = std::os::unix::process::parent_id();
    for _ in 0..8 {
        if pid <= 1 {
            break;
        }
        let process = Path::new("/proc").join(pid.to_string());
        let command = fs::read(process.join("cmdline"))?;
        let mut arguments = command.split(|&byte| byte == 0).skip(1);
        if arguments.next() == Some(&b"update-worker"[..])
            && arguments.next() == Some(job_id.as_bytes())
        {
            return PinnedProcess::open(pid).map(Some);
        }
        pid = crate::process::stat::parent_of(&process)?;
    }
    Ok(None)
}

/// Where the launch fence comes from.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Fence {
    /// The worker that waits for this process holds it too.
    #[cfg(target_os = "linux")]
    Inherited,
    Acquired,
}

/// Replaces the running service by `candidate`'s. `None` means that nothing
/// changed and the ordinary update goes on.
pub(super) fn replace(
    state: &Path,
    job: &mut UpdateJob,
    candidate: &InstallLayout,
    fence: Fence,
) -> Result<Option<Completion>, UpdateError> {
    let kept = Kept::of(&job.id)?;
    let began = kept.previous()?;
    let resumed = began.is_some();
    let Some(previous) = began.or_else(|| previous_root(candidate)) else {
        return Ok(None);
    };
    let guard = match fence {
        #[cfg(target_os = "linux")]
        Fence::Inherited => UiUpdateGuard::from_inherited(UPDATE_GUARD_WAIT),
        Fence::Acquired => UiUpdateGuard::acquire_waiting(UPDATE_GUARD_WAIT),
    };
    let mut guard = match guard {
        Err(error) if !resumed => {
            declined(&error);
            return Ok(None);
        }
        guard => guard?,
    };
    guard.set_fallback_executable(previous.join("bin").join(UI_BINARY));
    let service = match Service::new(kept) {
        Ok(service) => service,
        Err(error) => {
            #[cfg(target_os = "linux")]
            if fence == Fence::Inherited {
                guard.leave_launch_fence_with_successor();
            }
            return Err(error);
        }
    };
    let mut takeover = Takeover {
        state,
        job,
        candidate,
        previous,
        service,
        #[cfg(target_os = "linux")]
        opens_on: BTreeSet::new(),
        #[cfg(not(target_os = "linux"))]
        probed_window: false,
    };
    if !resumed && let Err(error) = takeover.try_window(&mut guard) {
        #[cfg(target_os = "linux")]
        if fence == Fence::Inherited {
            guard.leave_launch_fence_with_successor();
        }
        return Err(error);
    }
    let result = if let Some(reason) = takeover.service.kept.reason() {
        Err(invalid(reason))
    } else if resumed && takeover.serves_candidate() {
        takeover.confirm(None)
    } else {
        match takeover.prepare(&guard) {
            Err(error) if !resumed => {
                declined(&error);
                forget(&takeover.job.id);
                #[cfg(target_os = "linux")]
                if fence == Fence::Inherited {
                    guard.leave_launch_fence_with_successor();
                }
                return Ok(None);
            }
            prepared => prepared.and_then(|prepared| {
                takeover.close_windows(&mut guard)?;
                takeover.switch(prepared)
            }),
        }
    };
    match result {
        Ok(()) => Ok(Some(takeover.finish(guard))),
        Err(error) => Err(takeover.go_back(guard, error)),
    }
}

fn declined(error: &dyn std::fmt::Display) {
    eprintln!("The running version can't be replaced at once, so its own update goes on: {error}");
}

/// The version to go back to, if the running service can be replaced at once.
fn previous_root(candidate: &InstallLayout) -> Option<PathBuf> {
    let owner = installed_daemon_owner(candidate).ok()??;
    let served = served_version_root(candidate).ok()?;
    let selected = locate(&served.join("bin/cagents")).ok()?;
    if owner.version_root == candidate.version_root
        || !replaces(
            &installed_version(&candidate.version).ok()?,
            &installed_version(&owner.version).ok()?,
            &installed_version(&selected.version).ok()?,
        )
    {
        return None;
    }
    Some(if served == candidate.version_root {
        owner.version_root
    } else {
        served
    })
}

/// Whether `new` may replace the version that runs. While it was fetched,
/// somebody may have installed a later one.
fn replaces(new: &Version, running: &Version, selected: &Version) -> bool {
    *running >= OLDEST_REPLACEABLE && running.max(selected) <= new
}

/// The background service of this runtime while one version's gives way to
/// another's.
struct Service {
    paths: RuntimePaths,
    kept: Kept,
}

impl Service {
    fn new(kept: Kept) -> Result<Self, UpdateError> {
        let paths = RuntimePaths::discover().map_err(|error| invalid(error.to_string()))?;
        Ok(Self { paths, kept })
    }

    /// The service that has the runtime. Its lock names nobody for a moment
    /// while one ends or starts.
    fn running(&self) -> Result<Option<PinnedProcess>, UpdateError> {
        let deadline = Instant::now() + STOP_WAIT;
        loop {
            match crate::daemon::running_process_at(&self.paths) {
                Ok(running) => return Ok(running),
                Err(error) if Instant::now() >= deadline => return Err(invalid(error.to_string())),
                Err(_) => thread::sleep(Duration::from_millis(25)),
            }
        }
    }

    /// Ends a service without a last word, so that what it hosts goes on, and
    /// whoever would start it again.
    fn stop(&self, service: &PinnedProcess) -> Result<(), UpdateError> {
        if crate::daemon::for_good::kill_for_good(&self.paths, service, STOP_WAIT)? {
            Ok(())
        } else {
            Err(invalid("The background service didn't end"))
        }
    }

    /// What the service this update killed, or is about to, hosted.
    fn hosted(&self) -> Hosted {
        Hosted::read(&self.kept.hosted()).unwrap_or_else(|error| {
            eprintln!("Could not read what the previous version hosted: {error}");
            Hosted::default()
        })
    }

    /// A service finds its sessions again before it serves. One that can't
    /// start ends, so this is for one that hangs. Some took minutes with few
    /// sessions, so their number only adds to that.
    fn start_timeout(&self) -> Result<Duration, UpdateError> {
        let sessions = SESSION_WAIT.saturating_mul(self.hosted().sessions.unwrap_or_default());
        Ok(crate::install_guard::daemon_start_timeout()? + sessions.max(SESSIONS_WAIT))
    }

    /// Kills the running service, after noting what it hosts. `offered` says
    /// whether an update's record has the windows offer to resume what ends.
    fn end(&self, running: &PinnedProcess, offered: bool) -> Result<(), UpdateError> {
        let mut hosted = Hosted {
            offered,
            ..Hosted::default()
        };
        if let Err(error) = hosted.observe(&self.paths) {
            eprintln!("Could not see all the previous version hosts: {error}");
        }
        hosted.ended_ms = crate::chat::now_ms().unwrap_or_default();
        self.kept.note_hosted(&hosted)?;
        self.stop(running)
    }

    /// The runtime of a service that ended. Nobody can start another one
    /// while this process holds the launch fence.
    fn lease(&self) -> Result<LeaseHandoff, UpdateError> {
        if !self.paths.lock.try_exists()? {
            // A reboot cleared the runtime directory, and only a service has
            // its lock there.
            crate::daemon::HostLease::acquire_for_maintenance(&self.paths)
                .map(drop)
                .map_err(|error| invalid(error.to_string()))?;
        }
        let deadline = Instant::now() + STOP_WAIT;
        loop {
            let lease = LeaseHandoff::try_acquire(&self.paths)
                .map_err(|error| invalid(error.to_string()))?;
            if let Some(lease) = lease {
                return Ok(lease);
            }
            let patience = deadline.saturating_duration_since(Instant::now());
            if patience.is_zero() {
                return Err(invalid("Another background service is running"));
            }
            // The one that ended may have started another supervisor right
            // before, which would keep the lease for it.
            crate::daemon::for_good::end_supervisors(&self.paths, patience)?;
            thread::sleep(Duration::from_millis(25));
        }
    }

    /// Has `parked` serve in place of the service that was killed. It has
    /// ended if this fails.
    fn activate(&self, parked: &mut Parked, lease: &LeaseHandoff) -> Result<(), UpdateError> {
        let process = PinnedProcess::open(parked.pid())?;
        let timeout = self.start_timeout()?;
        let mut overdue = false;
        let activated = parked
            .activate_after_kill(lease, &self.kept.hosted(), timeout, || {
                // The previous version can serve again once this one is gone.
                overdue = true;
                let _ = process.signal(libc::SIGKILL);
            })
            .map_err(|error| match error.kind() {
                _ if overdue => invalid("Its background service didn't answer in time."),
                io::ErrorKind::UnexpectedEof => {
                    invalid("Its background service ended while it was starting.")
                }
                _ => error.into(),
            });
        if activated.is_err() {
            self.stop(&process)?;
        }
        activated
    }
}

/// The new version, started but not yet serving.
struct Prepared {
    standby: Parked,
    selection: Option<CurrentExchange>,
}

struct Takeover<'a> {
    state: &'a Path,
    job: &'a mut UpdateJob,
    candidate: &'a InstallLayout,
    previous: PathBuf,
    service: Service,
    /// Where the new version has opened a window.
    #[cfg(target_os = "linux")]
    opens_on: BTreeSet<WindowDisplay>,
    /// Whether the new version has opened a window.
    #[cfg(not(target_os = "linux"))]
    probed_window: bool,
}

impl Takeover<'_> {
    fn daemon(&self) -> PathBuf {
        self.candidate.version_root.join("bin").join(DAEMON_BINARY)
    }

    fn is_candidate(&self, process: &PinnedProcess) -> bool {
        process
            .executable()
            .is_ok_and(|executable| executable == self.daemon())
    }

    fn serves_candidate(&self) -> bool {
        matches!(self.service.running(), Ok(Some(process)) if self.is_candidate(&process))
    }

    /// Has the new version open a window wherever the running one has some.
    /// That changes nothing yet, so messages go on meanwhile: the running
    /// version takes none while the launch fence is held.
    fn try_window(&mut self, guard: &mut UiUpdateGuard) -> Result<(), UpdateError> {
        #[cfg(target_os = "linux")]
        {
            guard.capture_window_displays()?;
            if guard.window_displays().is_some() {
                let guard = &*guard;
                guard.while_free(FENCE_WAIT, || self.open_window(guard))?;
            }
        }
        #[cfg(not(target_os = "linux"))]
        if guard.has_running_windows()? {
            guard.while_free(FENCE_WAIT, || self.open_window())?;
        }
        Ok(())
    }

    fn open_window(
        &mut self,
        #[cfg(target_os = "linux")] guard: &UiUpdateGuard,
    ) -> Result<(), UpdateError> {
        let root = &self.candidate.version_root;
        #[cfg(target_os = "linux")]
        let displays = guard.window_displays();
        let cancellation = CancellationToken::for_job(self.state, &self.job.id)?;
        windows::verify_candidate(
            self.state,
            self.job,
            #[cfg(target_os = "linux")]
            displays.is_some(),
            #[cfg(not(target_os = "linux"))]
            true,
            &cancellation,
            || installed::stamp(root)?.open_ui(root),
            #[cfg(target_os = "linux")]
            displays,
        )?;
        #[cfg(target_os = "linux")]
        self.opens_on.extend(
            displays
                .into_iter()
                .flat_map(|it| it.slots.values().cloned()),
        );
        #[cfg(not(target_os = "linux"))]
        {
            self.probed_window = true;
        }
        Ok(())
    }

    /// Everything that can fail while the running service still serves.
    fn prepare(&self, guard: &UiUpdateGuard) -> Result<Prepared, UpdateError> {
        if self.service.kept.previous()?.is_none()
            && previous_root(self.candidate).as_ref() != Some(&self.previous)
        {
            return Err(invalid("cagents was updated in the meantime"));
        }
        let root = &self.candidate.version_root;
        let prefix = &self.candidate.prefix;
        let stamp = installed::stamp(root)?;
        let standby = Parked::launch(&self.daemon(), stamp.daemon_inode(), guard, None)?;
        #[cfg(target_os = "macos")]
        super::ready_plan::require_no_activation()?;
        let selection = if served_version_root(self.candidate)? == *root {
            None
        } else {
            let current = fs::read_link(prefix.join("current"))?;
            let link = self.candidate.link()?;
            Some(CurrentExchange::prepare(prefix, link, &current)?)
        };
        self.service.kept.begin(&self.previous)?;
        self.service.kept.reserve()?;
        Ok(Prepared { standby, selection })
    }

    /// Has every window save itself and close. One that can't, as while
    /// something in it isn't saved, ends the update with its reason.
    fn close_windows(&mut self, guard: &mut UiUpdateGuard) -> Result<(), UpdateError> {
        // An earlier run may have closed some already.
        let closed = windows::slots_to_reopen_in(self.state)?;
        #[cfg(target_os = "linux")]
        if closed.is_empty() {
            guard.capture_window_displays()?;
            let elsewhere =
                |it: &WindowDisplays| it.slots.values().any(|on| !self.opens_on.contains(on));
            if guard.window_displays().is_some_and(elsewhere) {
                self.open_window(guard)?;
            }
        } else {
            windows::restore_displays(guard, self.state, self.job, &closed)?;
        }
        #[cfg(not(target_os = "linux"))]
        if closed.is_empty() && !self.probed_window && guard.has_running_windows()? {
            self.open_window()?;
        }
        if !guard.has_running_windows()? {
            return Ok(());
        }
        set_phase(
            self.state,
            self.job,
            UpdatePhase::ClosingWindows,
            "Saving your windows",
        )?;
        let prepared = prepare_windows(
            self.state,
            self.job,
            |waits| guard.prepare_windows_waiting(WINDOW_WAIT, waits),
            |_, _| Ok(()),
        )?;
        if closed.is_empty() {
            #[cfg(target_os = "linux")]
            let displays = guard.window_displays().cloned();
            windows::remember_slots(
                self.state,
                self.job,
                prepared,
                None,
                #[cfg(target_os = "linux")]
                displays,
            )?;
        }
        confirmation::check_cancelled(self.state, self.job)?;
        guard.close_remaining_prepared_windows(CLOSE_WAIT)?;
        Ok(())
    }

    /// The moment nobody serves.
    fn switch(&mut self, mut prepared: Prepared) -> Result<(), UpdateError> {
        let message = format!("Starting cagents {}", self.job.version);
        set_phase(self.state, self.job, UpdatePhase::Installing, &message)?;
        prepared.standby.check_running()?;
        let standby = PinnedProcess::open(prepared.standby.pid())?;
        if let Some(running) = self.service.running()? {
            self.service.end(&running, true)?;
        }
        let lease = self.service.lease()?;
        self.service.kept.copy_stores().map_err(in_plain_words)?;
        if let Some(selection) = prepared.selection.take() {
            selection.commit()?;
        }
        self.service.activate(&mut prepared.standby, &lease)?;
        let started = self.confirm(Some(&standby));
        if started.is_err() {
            self.service.stop(&standby)?;
        }
        started
    }

    /// Waits until the new service has found again what the old one hosted.
    /// It serves by now, so what it couldn't find is no reason to go back.
    fn confirm(&self, standby: Option<&PinnedProcess>) -> Result<(), UpdateError> {
        let deadline = Instant::now() + self.service.start_timeout()?;
        let pid = standby.map(PinnedProcess::pid);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let error = match installed::confirm_daemon_ready(&self.daemon(), pid, left) {
                Ok(()) => return Ok(()),
                Err(error) => error,
            };
            if !self.serves_candidate() {
                return Err(error);
            }
            if source::Client::connect(&self.service.paths.socket).is_ok() {
                eprintln!("{error}");
                return Ok(());
            }
            // One that this process didn't start may not listen yet.
            if left.is_zero() {
                return Err(error);
            }
            thread::sleep(Duration::from_millis(100));
        }
    }

    fn finish(self, guard: UiUpdateGuard) -> Completion {
        #[cfg(target_os = "linux")]
        {
            let published =
                installed::publish_selection(None, self.candidate).and_then(
                    |staged| match staged {
                        true => Ok(()),
                        false => installed::publish_local_editor_launchers(self.candidate),
                    },
                );
            if let Err(error) = published {
                eprintln!("Could not publish the editor's launchers: {error}");
            }
            installed::refresh_selected_editor_mime_database(self.candidate);
        }
        #[cfg(not(target_os = "linux"))]
        if let Err(error) = installed::publish_selection(None, self.candidate) {
            eprintln!("Could not finish publishing the selected version: {error}");
        }
        let pane_notes = self.reopen(guard, &self.candidate.version_root);
        self.job.in_flight = self.interrupted();
        Completion {
            handoff: Handoff::Replaced,
            pane_notes,
        }
    }

    /// Opens the windows this update closed with the program in `root`.
    /// Returns what there is to say about them.
    fn reopen(&self, mut guard: UiUpdateGuard, root: &Path) -> Option<String> {
        let ui = root.join("bin").join(UI_BINARY);
        guard.set_fallback_executable(ui.clone());
        let reopened = windows::slots_to_reopen_in(self.state).and_then(|slots| {
            #[cfg(target_os = "linux")]
            windows::restore_displays(&mut guard, self.state, self.job, &slots)?;
            Ok(guard.relaunch_missing_windows_with_notes(&slots, &ui)?)
        });
        match reopened {
            Ok(notes) => {
                windows::forget_slots(self.state, self.job);
                notes
            }
            Err(error) => Some(format!(
                "Not every window opened again. What was in them is saved. {error}"
            )),
        }
    }

    /// The work in progress that ended with the killed service.
    fn interrupted(&self) -> Vec<in_flight::Outcome> {
        let hosted = self.service.hosted();
        hosted.ended.into_iter().map(|chat| chat.outcome).collect()
    }

    /// Leaves the previous version serving and its windows open, and returns
    /// what to say about it.
    fn go_back(self, mut guard: UiUpdateGuard, error: UpdateError) -> UpdateError {
        let running = self.service.running().ok().flatten();
        if self.service.kept.reason().is_none()
            && running.is_some_and(|process| !self.is_candidate(&process))
        {
            // It was never stopped.
            guard.cancel_prepared_windows();
            return match self.reopen(guard, &self.previous) {
                Some(note) => invalid(format!("{}\n\n{note}", error.record_message())),
                None => error,
            };
        }
        let reason = error.record_message();
        eprintln!("{reason}");
        let new = self.job.version.clone();
        let old = version_named(&self.candidate.prefix, &self.previous)
            .unwrap_or("the version before it");
        let went_wrong = if self.service.kept.has_stores() {
            format!("cagents {new} didn't work here")
        } else {
            format!("The update to cagents {new} couldn't be finished")
        };
        let _ = set_phase(
            self.state,
            self.job,
            UpdatePhase::Installing,
            &format!("Starting cagents {old} again"),
        );
        let _ = self.service.kept.forget_partial();
        let back = self.start_previous(&guard, &reason);
        let reason = first_line(&reason);
        let windows = self
            .reopen(guard, &self.previous)
            .map(|note| format!("\n\n{note}"))
            .unwrap_or_default();
        self.job.in_flight = self.interrupted();
        match back {
            Ok(()) => invalid(format!("{went_wrong}, so {old} is back. {reason}{windows}")),
            Err(error) => {
                eprintln!("{error}");
                let kept = match self.service.kept.set_aside() {
                    Ok(Some(stores)) => {
                        format!(" Your saved work is in {}.", stores.display())
                    }
                    Ok(None) => String::new(),
                    Err(error) => {
                        eprintln!("{error}");
                        String::new()
                    }
                };
                invalid(format!(
                    "{went_wrong}, and {old} didn't start again either. {}{kept}{windows}",
                    first_line(&error.to_string())
                ))
            }
        }
    }

    fn start_previous(&self, guard: &UiUpdateGuard, reason: &str) -> Result<(), UpdateError> {
        if let Some(running) = self.service.running()? {
            if !self.is_candidate(&running) {
                return Ok(());
            }
            self.service.stop(&running)?;
        }
        {
            let _lease = self.service.lease()?;
            self.service.kept.note_reason(reason);
            self.service.kept.put_back_stores()?;
            if served_version_root(self.candidate)? == self.candidate.version_root {
                installed::restore_current(
                    &self.candidate.prefix,
                    &self.candidate.version_root,
                    &self.previous,
                )?;
            }
        }
        let mut command = Command::new(self.previous.join("bin/cagents"));
        command.args(["--json", "daemon", "start"]);
        crate::install_guard::sanitize_child_environment(&mut command);
        // SAFETY: the hook marks unrelated descriptors close-on-exec.
        unsafe { command.pre_exec(crate::daemon::seal_inherited_descriptors) };
        // A full disk may be why the update failed. It must not keep the
        // previous version from starting.
        let output = installed::StartupOutput::create(self.state).ok();
        match &output {
            Some(output) => output.attach(&mut command)?,
            None => {
                command.stdout(Stdio::null()).stderr(Stdio::null());
            }
        }
        guard.inherit_for_install(&mut command)?;
        let started =
            crate::install_guard::wait_daemon_start(&mut command, self.service.start_timeout()?);
        let reason = output.and_then(|output| output.record(&mut io::stderr().lock()));
        started
            .map_err(|failure| installed::startup_failure(&failure.error, reason.as_deref(), false))
    }
}

/// The registry's files. The other stores are the same for both versions.
const STORES: &[&str] = &["workspace-model.sqlite3", "workspace-model.sqlite3-wal"];
const STORE_INDEX: &str = "workspace-model.sqlite3-shm";
const KEPT_PREFIX: &str = ".takeover-";

/// What brings the previous version back, beside the stores it belongs to, so
/// that putting them back takes no space. It is there from the last moment
/// nothing had changed until the update's result is recorded.
struct Kept {
    data: PathBuf,
    directory: PathBuf,
}

impl Kept {
    fn of(job: &str) -> io::Result<Self> {
        let data = crate::instance::project_dirs()
            .ok_or_else(|| io::Error::other("The data directory is unavailable"))?
            .data_dir()
            .to_path_buf();
        Ok(Self::beside(data, job))
    }

    fn beside(data: PathBuf, job: &str) -> Self {
        let directory = data.join(format!("{KEPT_PREFIX}{job}"));
        Self { data, directory }
    }

    /// The installation to go back to, if a run began.
    fn previous(&self) -> io::Result<Option<PathBuf>> {
        optional(fs::read_link(self.directory.join("previous")))
    }

    fn begin(&self, previous: &Path) -> io::Result<()> {
        // Nothing uses what an update that never ended kept.
        for entry in fs::read_dir(&self.data)? {
            let entry = entry?;
            let name = entry.file_name();
            if name.as_encoded_bytes().starts_with(KEPT_PREFIX.as_bytes())
                && entry.path() != self.directory
            {
                let earlier = Self {
                    data: self.data.clone(),
                    directory: entry.path(),
                };
                earlier.remove()?;
            }
        }
        create_directory(&self.directory)?;
        existing(std::os::unix::fs::symlink(
            previous,
            self.directory.join("previous"),
        ))
    }

    /// Where [`Self::note_hosted`] leaves its note.
    fn hosted(&self) -> PathBuf {
        self.directory.join("hosted.json")
    }

    fn note_hosted(&self, hosted: &Hosted) -> Result<(), UpdateError> {
        self.note("hosted", hosted)
    }

    /// On the disk before anything it is about ends.
    fn note(&self, name: &str, content: &impl Serialize) -> Result<(), UpdateError> {
        let partial = self.directory.join(format!("{name}.partial"));
        let mut file = File::create(&partial)?;
        file.write_all(&serde_json::to_vec(content)?)?;
        file.sync_all()?;
        Ok(fs::rename(
            partial,
            self.directory.join(format!("{name}.json")),
        )?)
    }

    /// Where [`Self::copy_stores`] leaves its copies.
    fn stores(&self) -> PathBuf {
        self.directory.join("stores")
    }

    #[cfg(target_os = "linux")]
    fn forget_stores(&self) -> io::Result<()> {
        optional(fs::remove_dir_all(self.stores())).map(drop)
    }

    fn forget_partial(&self) -> io::Result<()> {
        optional(fs::remove_dir_all(self.directory.join("partial"))).map(drop)
    }

    /// Takes the space the copies need while the previous version still
    /// serves: a full disk is no reason to end it.
    fn reserve(&self) -> io::Result<()> {
        if self.stores().try_exists()? {
            return Ok(());
        }
        let partial = self.directory.join("partial");
        create_directory(&partial)?;
        for name in STORES {
            let size = optional(fs::metadata(self.data.join(name)))?.map_or(0, |file| file.len());
            let copy = Self::open_copy(&partial.join(name))?;
            reserve_file(&copy, size.saturating_add(STORE_GROWTH))?;
        }
        Ok(())
    }

    fn open_copy(path: &Path) -> io::Result<File> {
        // Where a filesystem can't reserve space, it is taken by reading and
        // writing it.
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(path)
    }

    /// Copies the stores nobody has open. Copies an earlier run finished stay:
    /// the new version may have changed the stores since.
    ///
    /// Nobody serves meanwhile, so this doesn't wait for the disk.
    /// [`Self::put_back_stores`] does before it uses them.
    fn copy_stores(&self) -> io::Result<()> {
        let stores = self.stores();
        if stores.try_exists()? {
            return Ok(());
        }
        let partial = self.directory.join("partial");
        create_directory(&partial)?;
        for name in STORES {
            let copied = partial.join(name);
            let Some(mut store) = optional(File::open(self.data.join(name)))? else {
                optional(fs::remove_file(copied))?;
                continue;
            };
            // Into the space `reserve` took.
            let mut copy = Self::open_copy(&copied)?;
            let length = io::copy(&mut store, &mut copy)?;
            copy.set_len(length)?;
        }
        fs::rename(partial, stores)
    }

    /// Whether the new version may have had the stores.
    fn has_stores(&self) -> bool {
        self.stores().exists()
    }

    /// Goes on where an earlier run ended: a file no longer kept is back.
    fn put_back_stores(&self) -> io::Result<()> {
        let stores = self.stores();
        let [registry, log] = STORES else {
            unreachable!()
        };
        let kept = stores.join(registry);
        if kept.try_exists()? {
            for name in STORES {
                if let Some(file) = optional(File::open(stores.join(name)))? {
                    file.sync_all()?;
                }
            }
            // What the new version logged must not be read into the old file.
            optional(fs::remove_file(self.data.join(log)))?;
            optional(fs::remove_file(self.data.join(STORE_INDEX)))?;
            fs::rename(kept, self.data.join(registry))?;
        }
        optional(fs::rename(stores.join(log), self.data.join(log)))?;
        Ok(())
    }

    /// From here on the previous version comes back, whoever goes on.
    fn note_reason(&self, reason: &str) {
        if let Err(error) = fs::write(self.directory.join("reason"), reason) {
            eprintln!("Could not note why the update went back: {error}");
        }
    }

    fn reason(&self) -> Option<String> {
        fs::read_to_string(self.directory.join("reason")).ok()
    }

    /// Keeps the copied stores for the person. Returns where they are.
    fn set_aside(&self) -> io::Result<Option<PathBuf>> {
        let stores = self.stores();
        if !STORES.iter().any(|name| stores.join(name).exists()) {
            return Ok(None);
        }
        let aside = self
            .data
            .join(format!("before-update-{}", uuid::Uuid::new_v4()));
        fs::rename(stores, &aside)?;
        Ok(Some(aside))
    }

    /// What should have gone back and didn't stays with the person.
    fn remove(&self) -> io::Result<()> {
        if self.reason().is_some() {
            self.set_aside()?;
        }
        optional(fs::remove_dir_all(&self.directory)).map(drop)
    }
}

#[cfg(target_os = "linux")]
fn reserve_file(file: &File, size: u64) -> io::Result<()> {
    let size = libc::off_t::try_from(size).map_err(io::Error::other)?;
    // SAFETY: the descriptor stays open during the call.
    match unsafe { libc::posix_fallocate(file.as_raw_fd(), 0, size) } {
        0 => Ok(()),
        error => Err(io::Error::from_raw_os_error(error)),
    }
}

#[cfg(target_os = "macos")]
fn reserve_file(file: &File, size: u64) -> io::Result<()> {
    let current = file.metadata()?.len();
    let needed = size.saturating_sub(current);
    if needed == 0 {
        return Ok(());
    }
    let length = libc::off_t::try_from(needed).map_err(io::Error::other)?;
    let mut store = libc::fstore_t {
        fst_flags: libc::F_ALLOCATECONTIG | libc::F_ALLOCATEALL,
        fst_posmode: libc::F_PEOFPOSMODE,
        fst_offset: 0,
        fst_length: length,
        fst_bytesalloc: 0,
    };
    // SAFETY: the descriptor is live, and the kernel reads and writes one
    // `fstore_t` through the pointer.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_PREALLOCATE, &mut store) } == -1 {
        store.fst_flags = libc::F_ALLOCATEALL;
        store.fst_bytesalloc = 0;
        // SAFETY: same live descriptor and initialized `fstore_t`.
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_PREALLOCATE, &mut store) } == -1 {
            return Err(io::Error::last_os_error());
        }
    }
    file.set_len(size)
}

fn in_plain_words(error: io::Error) -> UpdateError {
    match error.kind() {
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => {
            invalid("There is no space left on the disk.")
        }
        _ => error.into(),
    }
}

/// What a person is told of a reason, which can go on with what a database
/// was asked. The log has all of it.
fn first_line(reason: &str) -> &str {
    let line = reason.trim().lines().next().unwrap_or_default();
    line.trim_end_matches([' ', '(', ':'])
}

fn create_directory(path: &Path) -> io::Result<()> {
    existing(fs::DirBuilder::new().mode(0o700).create(path))
}

fn existing(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        result => result,
    }
}

fn optional<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(all(test, not(any(feature = "host", feature = "ui"))))]
mod tests {
    use super::*;

    const JOB: &str = "7d0a4f0e-2f5b-4f3e-9d55-0d8f8b8f2a11";

    fn read(directory: &Path) -> Vec<Option<String>> {
        [STORES[0], STORES[1], STORE_INDEX]
            .iter()
            .map(|name| fs::read_to_string(directory.join(name)).ok())
            .collect()
    }

    fn write(directory: &Path, contents: [&str; 3]) {
        for (name, content) in [STORES[0], STORES[1], STORE_INDEX].iter().zip(contents) {
            fs::write(directory.join(name), content).unwrap();
        }
    }

    fn some(contents: [&str; 2]) -> Vec<Option<String>> {
        let [registry, log] = contents.map(|content| Some(content.to_owned()));
        vec![registry, log, None]
    }

    #[test]
    fn the_previous_version_gets_its_registry_back() {
        let data = tempfile::tempdir().unwrap();
        let kept = Kept::beside(data.path().to_owned(), JOB);
        write(data.path(), ["old", "old log", "old index"]);
        assert_eq!(kept.previous().unwrap(), None);
        kept.begin(Path::new("/prefix/versions/0.2.19")).unwrap();
        kept.copy_stores().unwrap();

        write(data.path(), ["new", "new log", "new index"]);
        // A second run must not take what the new version wrote for the old.
        kept.begin(Path::new("/prefix/versions/0.2.19")).unwrap();
        kept.copy_stores().unwrap();
        kept.put_back_stores().unwrap();

        assert_eq!(read(data.path()), some(["old", "old log"]));
        assert_eq!(
            kept.previous().unwrap().as_deref(),
            Some(Path::new("/prefix/versions/0.2.19"))
        );
        // The old version may have written since a run that ended here.
        write(data.path(), ["old", "old log and more", ""]);
        kept.put_back_stores().unwrap();
        assert_eq!(read(data.path())[1].as_deref(), Some("old log and more"));
        kept.remove().unwrap();
        kept.remove().unwrap();
        assert_eq!(fs::read_dir(data.path()).unwrap().count(), 3);
    }

    #[test]
    fn a_return_goes_on_between_the_registry_and_its_log() {
        let data = tempfile::tempdir().unwrap();
        let kept = Kept::beside(data.path().to_owned(), JOB);
        write(data.path(), ["old", "old log", ""]);
        kept.begin(Path::new("/prefix/versions/0.2.19")).unwrap();
        kept.copy_stores().unwrap();
        let stores = kept.directory.join("stores");
        fs::rename(stores.join(STORES[0]), data.path().join(STORES[0])).unwrap();
        fs::remove_file(data.path().join(STORES[1])).unwrap();
        fs::remove_file(data.path().join(STORE_INDEX)).unwrap();

        kept.put_back_stores().unwrap();

        assert_eq!(read(data.path()), some(["old", "old log"]));
    }

    #[test]
    fn a_copy_that_was_cut_short_is_made_again() {
        let data = tempfile::tempdir().unwrap();
        let kept = Kept::beside(data.path().to_owned(), JOB);
        write(data.path(), ["old", "old log", ""]);
        kept.begin(Path::new("/prefix/versions/0.2.19")).unwrap();
        create_directory(&kept.directory.join("partial")).unwrap();
        fs::write(kept.directory.join("partial").join(STORES[0]), "o").unwrap();
        assert!(!kept.has_stores());

        // Nothing was changed yet, so there is nothing to put back.
        kept.put_back_stores().unwrap();
        assert_eq!(read(data.path())[0].as_deref(), Some("old"));

        kept.copy_stores().unwrap();
        assert_eq!(
            read(&kept.directory.join("stores")),
            some(["old", "old log"])
        );
    }

    #[test]
    fn the_copies_take_their_space_before_the_service_ends() {
        let data = tempfile::tempdir().unwrap();
        let kept = Kept::beside(data.path().to_owned(), JOB);
        fs::write(data.path().join(STORES[0]), "old").unwrap();
        kept.begin(Path::new("/prefix/versions/0.2.19")).unwrap();
        kept.reserve().unwrap();
        let reserved = kept.directory.join("partial").join(STORES[0]);
        assert_eq!(fs::metadata(reserved).unwrap().len(), STORE_GROWTH + 3);

        // It wrote more before it ended, and never had a log.
        fs::write(data.path().join(STORES[0]), "old and more").unwrap();
        kept.copy_stores().unwrap();
        let stores = kept.directory.join("stores");
        assert_eq!(
            read(&stores),
            vec![Some("old and more".to_owned()), None, None]
        );

        fs::write(data.path().join(STORES[0]), "new").unwrap();
        kept.reserve().unwrap();
        kept.copy_stores().unwrap();
        assert_eq!(read(&stores)[0].as_deref(), Some("old and more"));
    }

    #[test]
    fn an_update_removes_what_an_earlier_one_kept() {
        let data = tempfile::tempdir().unwrap();
        write(data.path(), ["old", "old log", ""]);
        let earlier = Kept::beside(data.path().to_owned(), "earlier");
        earlier.begin(Path::new("/prefix/versions/0.2.18")).unwrap();
        earlier.copy_stores().unwrap();

        let kept = Kept::beside(data.path().to_owned(), JOB);
        kept.begin(Path::new("/prefix/versions/0.2.19")).unwrap();

        assert!(!earlier.directory.exists());
        assert_eq!(read(data.path())[0].as_deref(), Some("old"));
        assert_eq!(kept.reason(), None);
        kept.note_reason("The disk is full");
        assert_eq!(kept.reason().as_deref(), Some("The disk is full"));
    }

    #[test]
    fn a_person_reads_one_line_of_a_reason() {
        assert_eq!(
            first_line("no such table: chats in CREATE INDEX chats_by_day (\n  day INTEGER\n)"),
            "no such table: chats in CREATE INDEX chats_by_day"
        );
        assert_eq!(first_line("The disk is full."), "The disk is full.");
        assert_eq!(first_line(""), "");
    }

    #[test]
    fn only_an_older_version_is_replaced() {
        let version = |text| Version::parse(text).unwrap();
        let replaces = |new, running, selected| {
            super::replaces(&version(new), &version(running), &version(selected))
        };
        assert!(replaces("0.2.20", "0.2.19", "0.2.19"));
        assert!(replaces("0.2.20", "0.2.19", "0.2.20"));
        assert!(replaces("0.2.20", "0.2.20", "0.2.20"));
        assert!(!replaces("0.2.20", "0.2.18", "0.2.18"));
        assert!(!replaces("0.2.20", "0.2.21", "0.2.21"));
        assert!(!replaces("0.2.20", "0.2.19", "0.2.21"));
    }

    #[test]
    fn a_registry_that_did_not_go_back_is_not_removed() {
        let data = tempfile::tempdir().unwrap();
        write(data.path(), ["old", "old log", ""]);
        let kept = Kept::beside(data.path().to_owned(), JOB);
        kept.begin(Path::new("/prefix/versions/0.2.19")).unwrap();
        kept.copy_stores().unwrap();
        write(data.path(), ["new", "new log", ""]);
        kept.note_reason("It didn't start");
        kept.remove().unwrap();

        let aside = fs::read_dir(data.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.is_dir())
            .unwrap();
        assert_eq!(read(&aside), some(["old", "old log"]));
        assert!(!kept.directory.exists());
    }

    #[test]
    fn a_chat_at_work_is_noted_with_its_permission_mode() {
        let chat: crate::chat::Session = serde_json::from_value(serde_json::json!({
            "id": TerminalId::new(),
            "launch": {
                "provider": "Codex",
                "recipe": {
                    "program": "codex",
                    "arguments": [],
                    "working_directory": "/repo",
                    "environment": {},
                },
                "session_id": "thread",
            },
        }))
        .unwrap();
        let at_work = crate::chat::Snapshot {
            session_id: Some("thread".into()),
            ready: true,
            busy: true,
            permission_mode: Some("plan".into()),
            ..Default::default()
        };
        let observe = |snapshot: &crate::chat::Snapshot| {
            EndedChat::observe("Fix the build".into(), &chat, snapshot)
        };
        let stopping = crate::chat::Snapshot {
            detail: crate::chat::TURN_STOPPING.into(),
            ..at_work.clone()
        };
        assert!(observe(&stopping).is_none());
        assert!(observe(&Default::default()).is_none());

        let data = tempfile::tempdir().unwrap();
        let kept = Kept::beside(data.path().to_owned(), JOB);
        let nothing = Hosted::read(&kept.hosted()).unwrap();
        assert!(nothing.ended.is_empty() && nothing.modes.is_empty());
        kept.begin(Path::new("/prefix/versions/0.2.19")).unwrap();
        let mut hosted = Hosted {
            sessions: Some(3),
            offered: true,
            ..Hosted::default()
        };
        hosted.note(Some("Fix the build".into()), &chat, &at_work);
        kept.note_hosted(&hosted).unwrap();
        let hosted = Hosted::read(&kept.hosted()).unwrap();
        assert!(hosted.offered);
        assert_eq!(hosted.sessions, Some(3));
        assert_eq!(undated(hosted.modes), [mode_of(&chat, "plan", false)]);
        let [ended] = &hosted.ended[..] else {
            panic!("one chat was at work");
        };
        assert_eq!(ended.id(), chat.id);
        assert_eq!(ended.permission_mode(), Some("plan"));
        assert!(ended.outcome.work.turn);
        assert!(ended.outcome.lost());
        assert_eq!(ended.outcome.label, "Fix the build");

        // One that goes on without the service is asked about there later.
        assert_eq!(StayedChat::observe(&chat, &stopping), None);
        let stayed = StayedChat {
            chat: chat.id,
            permission_mode: Some("plan".into()),
        };
        assert_eq!(StayedChat::observe(&chat, &at_work), Some(stayed));
    }

    fn mode_of(chat: &crate::chat::Session, mode: &str, as_launched: bool) -> EndedMode {
        EndedMode {
            chat: chat.id,
            provider: chat.launch.provider,
            conversation: chat.launch.session_id.clone(),
            mode: mode.into(),
            as_launched,
            known_until: None,
        }
    }

    /// `modes` without until when each was known.
    fn undated(mut modes: Vec<EndedMode>) -> Vec<EndedMode> {
        for mode in &mut modes {
            mode.known_until = None;
        }
        modes
    }

    /// Two accounts can each have a chat of one conversation. The note names
    /// one mode for both, so it has to be the one of the chat that runs.
    #[test]
    fn chats_of_one_conversation_are_told_by_its_name() {
        let chat = |provider: Provider, conversation: Option<&str>| -> crate::chat::Session {
            serde_json::from_value(serde_json::json!({
                "id": TerminalId::new(),
                "launch": {
                    "provider": provider,
                    "recipe": {
                        "program": "agent",
                        "arguments": [],
                        "working_directory": "/repo",
                        "environment": {},
                    },
                    "session_id": conversation,
                },
            }))
            .unwrap()
        };
        let runs = chat(Provider::Claude, Some("one"));
        assert!(is_same_conversation(
            &runs,
            &chat(Provider::Claude, Some("one"))
        ));
        assert!(!is_same_conversation(
            &runs,
            &chat(Provider::Claude, Some("two"))
        ));
        assert!(!is_same_conversation(
            &runs,
            &chat(Provider::Codex, Some("one"))
        ));
        let unnamed = chat(Provider::Claude, None);
        assert!(is_same_conversation(&unnamed, &unnamed.clone()));
        assert!(!is_same_conversation(
            &unnamed,
            &chat(Provider::Claude, None)
        ));
    }

    /// It must not go on by itself, but keeps its mode.
    #[test]
    fn a_chat_at_rest_is_noted_only_with_its_permission_mode() {
        let mut chat: crate::chat::Session = serde_json::from_value(serde_json::json!({
            "id": TerminalId::new(),
            "launch": {
                "provider": "Codex",
                "recipe": {
                    "program": "codex",
                    "arguments": ["--ask-for-approval", "never", "--sandbox", "danger-full-access"],
                    "working_directory": "/repo",
                    "environment": {},
                },
                "session_id": "thread",
            },
        }))
        .unwrap();
        let noted = |chat: &crate::chat::Session, snapshot: crate::chat::Snapshot| {
            let mut hosted = Hosted::default();
            hosted.note(None, chat, &snapshot);
            assert!(hosted.ended.is_empty());
            undated(hosted.modes)
        };
        let at_rest = |mode: Option<&str>| crate::chat::Snapshot {
            ready: true,
            permission_mode: mode.map(str::to_owned),
            ..Default::default()
        };
        let narrower = noted(&chat, at_rest(Some("workspaceWrite")));
        assert_eq!(narrower, [mode_of(&chat, "workspaceWrite", false)]);
        let launched = noted(&chat, at_rest(Some("yolo")));
        assert_eq!(launched, [mode_of(&chat, "yolo", true)]);
        assert!(noted(&chat, at_rest(None)).is_empty());

        // The one chosen for its next turn is the one it goes on in when it
        // does not widen past the mode in force.
        let next = crate::chat::Snapshot {
            next_permission_mode: Some("readOnly".into()),
            ..at_rest(Some("yolo"))
        };
        assert_eq!(noted(&chat, next), [mode_of(&chat, "readOnly", false)]);

        // A wider next-turn mode waiting on a restart is not committed before
        // the provider enters it.
        let mut claude = chat.clone();
        claude.launch.provider = Provider::Claude;
        claude.launch.recipe.arguments = vec!["--permission-mode".into(), "default".into()];
        let widening = crate::chat::Snapshot {
            next_permission_mode: Some("bypassPermissions".into()),
            ..at_rest(Some("manual"))
        };
        assert_eq!(noted(&claude, widening), [mode_of(&claude, "manual", true)]);

        let mut antigravity = chat.clone();
        antigravity.launch.provider = Provider::Antigravity;
        antigravity.launch.recipe.arguments = vec!["--dangerously-skip-permissions".into()];
        let narrowing = crate::chat::Snapshot {
            next_permission_mode: Some("default".into()),
            ..at_rest(Some("bypassPermissions"))
        };
        assert_eq!(
            noted(&antigravity, narrowing),
            [mode_of(&antigravity, "default", false)]
        );
        let widening_acp = crate::chat::Snapshot {
            next_permission_mode: Some("bypassPermissions".into()),
            ..at_rest(Some("default"))
        };
        assert_eq!(
            noted(&antigravity, widening_acp),
            [mode_of(&antigravity, "default", false)]
        );

        // One that hasn't started doesn't say which it had. One whose provider
        // ended after that does.
        let starting = |mode| crate::chat::Snapshot {
            ready: false,
            ..at_rest(Some(mode))
        };
        assert!(noted(&chat, starting("yolo")).is_empty());
        assert!(noted(&chat, starting("readOnly")).is_empty());
        let refused = crate::chat::Snapshot {
            exited: true,
            ..starting("readOnly")
        };
        assert!(noted(&chat, refused).is_empty());
        let ended = crate::chat::Snapshot {
            exited: true,
            turn_generation: 1,
            ..starting("yolo")
        };
        assert_eq!(noted(&chat, ended), [mode_of(&chat, "yolo", true)]);

        // Nor does one whose idle provider was stopped need a turn. A reader of
        // the saved history had no provider.
        let parked = crate::chat::Snapshot {
            exited: true,
            provider_parked: true,
            ..starting("readOnly")
        };
        let kept = [mode_of(&chat, "readOnly", false)];
        assert_eq!(noted(&chat, parked.clone()), kept);
        let history = crate::chat::Snapshot {
            read_only_reason: Some("Finished".into()),
            ..parked
        };
        assert!(noted(&chat, history).is_empty());

        chat.launch.session_id = None;
        let unnamed = noted(&chat, at_rest(Some("readOnly")));
        assert_eq!(unnamed, [mode_of(&chat, "readOnly", false)]);
    }

    /// Once its provider has ended, the conversation can go on elsewhere in
    /// another mode, which the service doesn't hear of.
    #[test]
    fn a_mode_is_noted_with_until_when_the_service_knew_of_it() {
        let chat: crate::chat::Session = serde_json::from_value(serde_json::json!({
            "id": TerminalId::new(),
            "launch": {
                "provider": "Codex",
                "recipe": {
                    "program": "codex",
                    "arguments": [],
                    "working_directory": "/repo",
                    "environment": {},
                },
                "session_id": "thread",
            },
        }))
        .unwrap();
        let known = |snapshot: crate::chat::Snapshot| {
            let mut hosted = Hosted::default();
            hosted.note(None, &chat, &snapshot);
            hosted.modes[0].known_until
        };
        let runs = crate::chat::Snapshot {
            ready: true,
            permission_mode: Some("workspaceWrite".into()),
            finished_at: Some(7),
            ..Default::default()
        };
        let before = crate::chat::now_ms();
        let now = known(runs.clone());
        assert!(before.is_some() && before <= now && now <= crate::chat::now_ms());

        let parked = crate::chat::Snapshot {
            ready: false,
            exited: true,
            provider_parked: true,
            ..runs
        };
        assert_eq!(known(parked.clone()), Some(7));
        let unasked = crate::chat::Snapshot {
            finished_at: None,
            ..parked
        };
        assert_eq!(known(unasked), None);
    }

    /// Also where only what it shows tells that both are one conversation.
    #[test]
    fn an_earlier_chat_of_a_conversation_does_not_tell_its_mode() {
        let chat = |conversation: Option<&str>| -> crate::chat::Session {
            serde_json::from_value(serde_json::json!({
                "id": TerminalId::new(),
                "launch": {
                    "provider": "Codex",
                    "recipe": {
                        "program": "codex",
                        "arguments": [],
                        "working_directory": "/repo",
                        "environment": {},
                    },
                    "session_id": conversation,
                },
            }))
            .unwrap()
        };
        let shown = |conversation: &str, mode: &str| crate::chat::Snapshot {
            ready: true,
            session_id: Some(conversation.into()),
            permission_mode: Some(mode.into()),
            ..Default::default()
        };
        let (last, earlier, other) = (chat(Some("one")), chat(None), chat(None));
        let mut hosted = Hosted::default();
        let mut keep = vec![last];
        hosted.note_at_rest(&earlier, &shown("one", "yolo"), &mut keep);
        assert!(hosted.modes.is_empty());
        assert_eq!(keep.len(), 1);
        hosted.note_at_rest(&other, &shown("two", "readOnly"), &mut keep);
        let earlier_of_other = chat(Some("two"));
        hosted.note_at_rest(&earlier_of_other, &shown("two", "yolo"), &mut keep);
        let modes: Vec<_> = hosted.modes.iter().map(|it| (it.chat, &*it.mode)).collect();
        assert_eq!(modes, [(other.id, "readOnly")]);
        let names: Vec<_> = hosted.names.iter().map(|it| it.chat).collect();
        assert_eq!(names, [earlier.id, other.id, earlier_of_other.id]);
    }

    /// Oh My Pi has no permission mode to note, and the service may tell the
    /// name in either place.
    #[test]
    fn a_chat_is_noted_with_what_its_provider_calls_the_conversation() {
        let mut chat: crate::chat::Session = serde_json::from_value(serde_json::json!({
            "id": TerminalId::new(),
            "launch": {
                "provider": "Omp",
                "recipe": {
                    "program": "omp",
                    "arguments": [],
                    "working_directory": "/repo",
                    "environment": {},
                },
                "session_id": null,
            },
        }))
        .unwrap();
        let shown = |name: Option<&str>| crate::chat::Snapshot {
            ready: true,
            session_id: name.map(str::to_owned),
            ..Default::default()
        };
        let noted = |chat: &crate::chat::Session, name| {
            let mut hosted = Hosted::default();
            hosted.note(None, chat, &shown(name));
            assert!(hosted.modes.is_empty());
            let note = serde_json::to_vec(&hosted).unwrap();
            serde_json::from_slice::<Hosted>(&note).unwrap().names
        };
        let named = |conversation: &str| EndedName {
            chat: chat.id,
            provider: Provider::Omp,
            conversation: conversation.into(),
        };
        let (shown, listed) = (named("shown"), named("listed"));
        assert!(noted(&chat, None).is_empty());
        assert_eq!(noted(&chat, Some("shown")), [shown]);
        chat.launch.session_id = Some("listed".into());
        assert_eq!(noted(&chat, None), [listed]);
        let unseen = EndedName::observe(&chat, None).unwrap();
        assert_eq!(unseen.conversation, "listed");
        chat.native_continuity = crate::chat::NativeContinuity::Durable {
            provider_version: "1.0.0".into(),
        };
        assert_eq!(EndedName::observe(&chat, None), None);
    }

    #[test]
    fn forget_partial_frees_reserved_scratch_without_touching_committed_stores() {
        let data = tempfile::tempdir().unwrap();
        let kept = Kept::beside(data.path().to_owned(), JOB);
        write(data.path(), ["old", "old log", ""]);
        kept.begin(Path::new("/prefix/versions/0.2.19")).unwrap();
        kept.reserve().unwrap();
        assert!(kept.directory.join("partial").exists());

        kept.forget_partial().unwrap();
        assert!(!kept.directory.join("partial").exists());
        assert_eq!(
            kept.previous().unwrap().as_deref(),
            Some(Path::new("/prefix/versions/0.2.19"))
        );

        kept.copy_stores().unwrap();
        assert!(kept.has_stores());
        kept.forget_partial().unwrap();
        assert_eq!(
            read(&kept.directory.join("stores")),
            some(["old", "old log"])
        );
    }
}
