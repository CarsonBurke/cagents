use super::*;
use crate::chat::UnreadPrompts;

impl Drop for Remote {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.wake.notify();
        if let Some(worker) = self
            .worker
            .get_mut()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            // is_finished can precede OS thread/TLS destruction. This worker
            // only observes retained metadata; detach never proves cleanup.
            drop(worker);
        }
        // A committed proxy disappearing is a detach, including daemon death.
        // Startup EOF, held until commit, owns uninstalled launch rollback.
    }
}

pub(super) fn close_only_terminal_projection(
    previous: &chat::Session,
    next: &chat::Session,
    proof: &HostSessionProof,
    no_pair_or_console: bool,
) -> bool {
    match (&previous.terminal, &next.terminal) {
        (None, None) => true,
        // A conversion startup may still carry its issued historical terminal
        // before the HOST's unpair ACK. The helper has never owned a pair or
        // console in this state; cleanup may discard only that stale view.
        (Some(_), None) => no_pair_or_console,
        (Some(old), Some(new)) => {
            if new.continuity.live_proof().as_ref() != Some(proof) {
                return false;
            }
            let mut normalized = new.clone();
            normalized.continuity = old.continuity.clone();
            &normalized == old
        }
        _ => false,
    }
}
/// `reply`, passed on no sooner than `lateness` from now, as a helper held up
/// on a loaded computer acknowledges an input it already ran. See
/// [`super::super::fixture_refusal`].
#[cfg(debug_assertions)]
pub(super) fn acknowledge_late(
    reply: crossbeam_channel::Receiver<Result<(), Rejection>>,
    lateness: Duration,
) -> crossbeam_channel::Receiver<Result<(), Rejection>> {
    let due = Instant::now() + lateness;
    let (late, receiver) = crossbeam_channel::bounded(1);
    thread::spawn(move || {
        let outcome = reply.recv();
        thread::sleep(due.saturating_duration_since(Instant::now()));
        if let Ok(outcome) = outcome {
            let _ = late.send(outcome);
        }
    });
    receiver
}
pub(super) fn validate_attachment(
    request: &Invocation,
    epoch: uuid::Uuid,
    proof: &HostSessionProof,
    close_only: bool,
) -> Result<(), String> {
    if request.epoch != Some(epoch) || &request.proof != proof {
        return Err(
            "Retained actor attachment was superseded; stale input and ACKs are refused".into(),
        );
    }
    if close_only && !close_only_method(&request.method) {
        return Err(close_only_refusal());
    }
    Ok(())
}

pub(super) fn presentation_metadata(
    response: &crate::terminal_ipc::ServerResponse,
) -> Option<&Snapshot> {
    match response {
        crate::terminal_ipc::ServerResponse::ChatSnapshot { snapshot, .. } => snapshot.as_ref(),
        crate::terminal_ipc::ServerResponse::ChatUpdate { update, .. } => Some(&update.metadata),
        _ => None,
    }
}

pub(super) fn validate_presentation_codec(version: u16) -> Result<(), String> {
    if version != crate::terminal_ipc::PROTOCOL_VERSION {
        return Err("Retained binary presentation requires a matching wire version".into());
    }
    Ok(())
}

/// Hands an input whose send unwound to the pump to settle.
pub(super) struct UnwindingSend<'a> {
    pub(super) actor: &'a RemoteActor,
    pub(super) identity: Option<InputIdentity>,
}

impl Drop for UnwindingSend<'_> {
    fn drop(&mut self) {
        if let Some(identity) = self.identity.take() {
            tracing::warn!(
                sequence = identity.sequence,
                "a retained input's send unwound; its delivery is unknown"
            );
            self.actor.await_retransmission(&identity, None);
        }
    }
}

#[cfg(test)]
thread_local! {
    /// Has this thread's next send of a retained input panic.
    pub(super) static PANIC_SEND: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// An input given its place in the helper's order, yet to be sent.
pub(super) struct ReservedInput {
    pub(super) identity: InputIdentity,
    pub(super) payload: serde_json::Value,
    pub(super) response: crossbeam_channel::Receiver<Result<(), Rejection>>,
}

/// What the answer to `newest` holds beside the snapshot, for a daemon that
/// asks: [`Snapshot::unread_prompts`], null where some may be lost and left
/// out where nothing says.
const UNREAD_PROMPTS: &str = "unread_prompts";

pub(super) fn newest_answer(mut snapshot: Snapshot) -> Result<Value, String> {
    let unread = std::mem::take(&mut snapshot.unread_prompts);
    let mut answer = serde_json::to_value(snapshot).map_err(|error| error.to_string())?;
    match unread {
        UnreadPrompts::Unsaid => {}
        UnreadPrompts::Lost => answer[UNREAD_PROMPTS] = Value::Null,
        UnreadPrompts::Known(unread) => {
            answer[UNREAD_PROMPTS] =
                serde_json::to_value(unread).map_err(|error| error.to_string())?;
        }
    }
    Ok(answer)
}

/// Reads what [`newest_answer`] wrote. A helper that predates the messages
/// says nothing of them; one that words them otherwise may know of some.
pub(super) fn read_newest(mut answer: Value) -> Result<Snapshot, String> {
    let unread = answer
        .as_object_mut()
        .and_then(|answer| answer.remove(UNREAD_PROMPTS))
        .map_or(UnreadPrompts::Unsaid, |unread| {
            serde_json::from_value(unread).map_or(UnreadPrompts::Lost, UnreadPrompts::Known)
        });
    let mut snapshot: Snapshot = reading::read(answer)?;
    snapshot.unread_prompts = unread;
    Ok(snapshot)
}

pub(super) fn close_only_refusal() -> String {
    "This retained actor attachment is close-only; provider input and ownership preservation are refused".into()
}
pub(super) fn close_only_method(method: &str) -> bool {
    matches!(
        method,
        "state"
            | "watch"
            | "execution_environment"
            | "exit_recovery_queue"
            | "recognize_sources"
            | "snapshot"
            | "newest"
            | "unread"
            | "presentation"
            | "presentation_codec"
            | "presentation_binary"
            | "visible"
            | "observe"
            | "readiness"
            | "mode_wait"
            | "outbox"
            | "outbox_unacked"
            | "ack_loss"
            | "ack_outbox"
            | "input_receipt"
            | "input_receipts"
            | "acknowledged_inputs"
            | "terminal_inputs"
            | "retire_acknowledged_inputs"
            | "ack_inputs"
            | "update_source"
            | "close_if_idle"
            | "close_if_idle_for_resume"
            | "try_close_if_idle"
            | "close"
            | "retire"
    )
}

pub(super) fn published_source(
    source: &chat::Session,
    confirmed: Option<&str>,
    continuity: &chat::NativeContinuity,
) -> chat::Session {
    let mut projected = source.clone();
    if let Some(confirmed) = confirmed {
        projected.launch.session_id = Some(confirmed.to_owned());
    }
    projected.native_continuity = continuity.clone();
    projected
}
pub(super) fn validate_source_lineage(lineage: &[chat::Session]) -> Result<(), String> {
    let retained = serde_json::to_vec(lineage)
        .map_err(|error| error.to_string())?
        .len();
    if lineage.len() > 1024 || retained > 4 * 1024 * 1024 {
        return Err("Retained source lineage capacity reached".into());
    }
    Ok(())
}

pub(super) fn validate_pair(
    source: &chat::Session,
    console: Option<&crate::model::LaunchRecipe>,
    pair: Option<&crate::terminal::holder::Record>,
    previous: Option<&crate::terminal::holder::Record>,
) -> Result<(), String> {
    if source.terminal.is_some() != pair.is_some()
        || pair.is_some_and(|record| {
            record.terminal != source.id
                || record.kind != Kind::Terminal
                || !registry::record_application_matches(record)
                || source
                    .proof
                    .as_ref()
                    .is_none_or(|proof| proof.boot_id != record.boot)
                || previous.is_some_and(|old| !old.same_holder(record))
        })
    {
        return Err("Paired view does not retain the exact original terminal holder".into());
    }
    if (console.is_some() && source.terminal.is_none())
        || source.terminal.as_ref().is_some_and(|terminal| {
            terminal.id != source.id
                || terminal.continuity.live_proof().as_ref() != source.proof.as_ref()
                || match console {
                    Some(recipe) => {
                        &terminal.launch != recipe || terminal.owned_codex_listener.is_some()
                    }
                    None => terminal.owned_codex_listener != source.owned_codex_listener,
                }
        })
    {
        return Err("Paired view changed issued console or native conversation ownership".into());
    }
    Ok(())
}

pub(super) fn validate_record(record: &Record) -> Result<(), String> {
    if record.kind != Kind::Native
        || !registry::record_application_matches(record)
        || !record.holder.is_current()
        || record.boot != crate::daemon::read_boot_id().map_err(|error| error.to_string())?
        || !record.build.as_ref().is_some_and(|build| {
            build
                .capabilities
                .iter()
                .any(|capability| capability == CAPABILITY)
        })
    {
        return Err("Native holder is incompatible with retained Claude actor protocol; no input was replayed".into());
    }
    Ok(())
}
/// Whether both name one conversation of one provider process, on one account.
///
/// A helper and a daemon of another version may each know something of a chat
/// that the other doesn't, and leaves out when it repeats a descriptor. So a
/// field added to one of these types later is not compared here, unless the
/// chat would be another without it; then an absent one must match.
pub(super) fn names_same_chat(a: &chat::Session, b: &chat::Session) -> bool {
    let (one, other) = (&a.launch.recipe, &b.launch.recipe);
    a.id == b.id
        && a.proof == b.proof
        && a.launch.provider == b.launch.provider
        && a.launch.session_id == b.launch.session_id
        && one.program == other.program
        && one.arguments == other.arguments
        && one.working_directory == other.working_directory
        && one.environment == other.environment
        && one.unset_environment == other.unset_environment
        && a.owned_codex_listener == b.owned_codex_listener
        && a.native_continuity == b.native_continuity
}
/// One request to the exact helper behind `socket`, within one absolute
/// deadline. A transport failure names the request it interrupted; the
/// helper's own result is returned unchanged in the decoded frame, so callers
/// can still match the helper's refusals.
pub(super) fn exchange<T: DeserializeOwned>(
    socket: &std::path::Path,
    record: &Record,
    invocation: &Invocation,
    deadline: Instant,
) -> Result<T, String> {
    (|| {
        let control =
            registry::connect_until(socket, deadline).map_err(|error| error.to_string())?;
        verify_peer(&control, record)?;
        deadline_io::send_until(&control, invocation, deadline)?;
        deadline_io::receive_until(&control, deadline)
    })()
    .map_err(|error| interrupted_request(&invocation.method, error))
}
/// Name the request a transport failure interrupted.
pub(super) fn interrupted_request(method: &str, error: String) -> String {
    format!("{error} during the `{method}` request")
}
pub(super) fn verify_peer(control: &UnixStream, record: &Record) -> Result<(), String> {
    let credentials = peer(control)?;
    if credentials.uid != crate::daemon::current_uid()
        || u32::try_from(record.holder.pid).ok() != Some(credentials.pid)
        || !record.holder.is_current()
    {
        return Err("Retained actor socket peer identity changed".into());
    }
    Ok(())
}
/// [`verify_peer`] again once the helper has replied. A connected stream's
/// peer cannot change, so the pid proved before the request still names it;
/// what can change is whether that holder is still current. The pid is not
/// read again: Darwin stops reporting it once the peer closes, which the
/// helper may already have done after replying. The uid still answers.
pub(super) fn verify_replied_peer(control: &UnixStream, record: &Record) -> Result<(), String> {
    if crate::pinned_process::peer_uid(control).map_err(|error| error.to_string())?
        != crate::daemon::current_uid()
        || !record.holder.is_current()
    {
        return Err("Retained actor socket peer identity changed".into());
    }
    Ok(())
}
pub(super) fn authorize_reader(proof: &HostSessionProof) -> Result<(), String> {
    let paths = crate::daemon::RuntimePaths::discover().map_err(|error| error.to_string())?;
    let owner = lease_result(crate::daemon::lease_owner(&paths.lock, proof))?;
    if owner != std::process::id() {
        return Err("Retained evidence reader does not own the current daemon lease".into());
    }
    Ok(())
}
pub(super) fn validate_evidence_record(
    record: &Record,
    proof: &HostSessionProof,
) -> Result<(), String> {
    if !RemoteActor::is_record(record)
        || !registry::record_application_matches(record)
        || record.boot != proof.boot_id
        || !proof.is_complete()
        || record.boot != crate::daemon::read_boot_id().map_err(|error| error.to_string())?
    {
        return Err("Retained evidence belongs to another helper protocol, role, or boot".into());
    }
    Ok(())
}
pub(super) fn authorize(control: &UnixStream, proof: &HostSessionProof) -> Result<(), String> {
    let credentials = peer(control)?;
    let paths = crate::daemon::RuntimePaths::discover().map_err(|error| error.to_string())?;
    let owner = lease_result(crate::daemon::lease_owner(&paths.lock, proof))?;
    if credentials.uid != crate::daemon::current_uid() || credentials.pid != owner {
        return Err("CAGENTS_ACTOR_AUTHORITY_UNCONFIRMED: Retained actor caller does not own the current daemon lease".into());
    }
    Ok(())
}
/// The peer's credentials. On Darwin the pid is only a candidate, which every
/// caller compares to a process it has already proven.
pub(super) fn peer(control: &UnixStream) -> Result<crate::pinned_process::PeerCredentials, String> {
    crate::pinned_process::peer_credentials(control).map_err(|error| error.to_string())
}
pub(super) fn send(
    control: &UnixStream,
    value: &impl Serialize,
    timeout: Duration,
) -> Result<(), String> {
    deadline_io::send_until(control, value, Instant::now() + timeout)
}
pub(super) fn receive<T: DeserializeOwned>(
    control: &UnixStream,
    timeout: Duration,
) -> Result<T, String> {
    deadline_io::receive_until(control, Instant::now() + timeout)
}
pub(super) fn disconnected(control: &UnixStream) -> Result<bool, String> {
    let mut event = libc::pollfd {
        fd: control.as_raw_fd(),
        events: libc::POLLHUP | libc::POLLERR,
        revents: 0,
    };
    if unsafe { libc::poll(&mut event, 1, 0) } < 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    Ok(event.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0)
}
/// This actor is a subreaper, so every orphaned tool descendant of its
/// provider becomes its child. Reap the exited ones while it serves; the
/// provider and scope requests spawn through `adopted_orphans`, which reserves
/// their statuses for their owners. Nothing here signals a live child.
///
/// A sweep runs when a child exits, read from [`ChildEvents`], so an idle
/// actor does not wake. Without that descriptor, as when another thread
/// receives SIGCHLD on Linux or the signal is suppressed on Darwin, it runs
/// every [`Self::INTERVAL`] instead.
///
/// The helper has no log sink, so a failed sweep is retried after
/// [`Self::INTERVAL`] rather than reported here. Its durable symptom is the
/// per-holder zombie count that `cagents diagnostics` observes from outside
/// the process.
pub(super) struct OrphanSweep {
    children: Option<ChildEvents>,
    /// When the next sweep is due without a child exit.
    due: Option<Instant>,
}
impl OrphanSweep {
    const INTERVAL: Duration = Duration::from_millis(250);
    /// Bounds one pass so a large backlog cannot stall the serve loop.
    const LIMIT: usize = 4096;

    pub(super) fn new(children: Option<ChildEvents>) -> Self {
        Self {
            children,
            // Children may have exited before the descriptor existed.
            due: Some(Instant::now()),
        }
    }

    /// Readable when a child has exited.
    pub(super) fn wakeup(&self) -> Option<RawFd> {
        self.children.as_ref().map(ChildEvents::fd)
    }

    /// How long the serve loop may wait before the next sweep, if it is
    /// waiting on [`Self::wakeup`] instead.
    pub(super) fn until_due(&self) -> Option<Duration> {
        self.due
            .map(|due| due.saturating_duration_since(Instant::now()))
    }

    pub(super) fn run_if_due(&mut self, woken: bool) {
        if woken
            && let Some(children) = &self.children
            && children.drain().is_err()
        {
            // An unreadable descriptor cannot be trusted to wake us again.
            self.children = None;
        }
        if woken || self.due.is_some_and(|due| Instant::now() >= due) {
            self.run();
        }
    }

    pub(super) fn run(&mut self) {
        self.due = self
            .children
            .is_none()
            .then(|| Instant::now() + Self::INTERVAL);
        match crate::daemon::adopted_orphans::reap_exited(Self::LIMIT) {
            // Continue the backlog on the next serve iteration: its exits
            // were already read from the descriptor.
            Ok(sweep) if sweep.truncated => self.due = Some(Instant::now()),
            Ok(_) => {}
            // No further exit may come to retry it.
            Err(_) => self.due = Some(Instant::now() + Self::INTERVAL),
        }
    }
}
/// Only after the actor's ChildGuard has joined: no competing provider reaper
/// remains. A child PID cannot be recycled until this sole reaper consumes it.
/// Ends what the provider left under this helper as `detached` decides:
/// - `Stop` stops every child but the daemon and the sessions it hosts, which
///   a provider's command may have started, and returns once no other remains;
/// - `Spare` reaps the children that have exited and signals none, as a
///   terminal leaves what an exited CLI left running. The provider itself is
///   gone: the actor's ChildGuard has stopped and reaped it.
pub(super) fn reap_orphans(detached: DetachedWork, cleanup_proved: bool) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    let _ = cleanup_proved;
    if detached == DetachedWork::Spare {
        return crate::daemon::adopted_orphans::reap_exited(usize::MAX)
            .map(drop)
            .map_err(|error| error.to_string());
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        // This helper is now the sole reaper of its children.
        let left = crate::daemon::hosted_work::kill_other_children();
        let mut ended = loop {
            match unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) } {
                pid if pid > 0 => continue,
                0 => break false,
                _ if std::io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD) => {
                    break true;
                }
                _ if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) => {
                    continue;
                }
                _ => return Err(std::io::Error::last_os_error().to_string()),
            }
        };
        if !ended && let Ok(left) = &left {
            ended = crate::daemon::hosted_work::only_children_left(left)
                .map_err(|error| error.to_string())?;
        }
        if ended {
            #[cfg(target_os = "macos")]
            if !cleanup_proved {
                return Err("The provider stopped, but macOS could not confirm cleanup of detached processes".into());
            }
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(match left {
                Ok(_) => {
                    "Retained actor descendants have not finished cleanup; ownership is retained"
                        .into()
                }
                Err(error) => error.to_string(),
            });
        }
        thread::sleep(Duration::from_millis(10));
    }
}
/// The daemon dispatches this after Rust runtime initialization. Ordinary
/// invocations do not inspect descriptors or alter process lifecycle state.
pub(crate) fn run_helper_if_requested() -> Option<Result<std::process::ExitCode, String>> {
    let arguments: Vec<_> = std::env::args_os().skip(1).collect();
    if arguments
        .first()
        .is_none_or(|argument| argument != ARGUMENT)
    {
        return None;
    }
    Some((|| {
        if arguments.len() != 2 {
            return Err("Retained actor helper requires exactly one control descriptor".into());
        }
        let fd = arguments[1]
            .to_str()
            .and_then(|text| {
                let fd = text.parse::<RawFd>().ok()?;
                (fd > 2 && fd.to_string() == text).then_some(fd)
            })
            .ok_or("Retained actor helper control descriptor is invalid")?;
        crate::descriptor::validate_connected_unix_stream(fd)
            .map_err(|error| format!("Invalid retained helper control: {error}"))?;
        // SAFETY: the exact helper-only descriptor has been checked as a
        // connected Unix stream socket and is now owned by this dispatch.
        let control = unsafe { UnixStream::from_raw_fd(fd) };
        let startup: Startup = match receive(&control, Duration::from_secs(30)) {
            // The socket closed before any startup frame was admitted, so
            // this helper has no provider or descendants to reap.
            Err(_) if disconnected(&control).unwrap_or(false) => {
                return Ok(std::process::ExitCode::from(
                    HelperExit::PrivateStartup as u8,
                ));
            }
            result => result?,
        };
        authorize(
            &control,
            startup
                .source
                .proof
                .as_ref()
                .ok_or("Retained startup lacks proof")?,
        )?;
        // No provider, signal policy, subreaper or enrollment work occurs
        // until the connected peer proves current daemon lease ownership.
        unsafe {
            libc::signal(libc::SIGPIPE, libc::SIG_IGN);
            libc::signal(libc::SIGCHLD, libc::SIG_DFL);
        }
        crate::process::set_name(c"cagents-native");
        crate::daemon::owned_children::initialize_provider_owner()
            .map_err(|error| error.to_string())?;
        // Every child spawned from here on must register with the sweep.
        crate::daemon::adopted_orphans::become_sweeper();
        // Before any other thread starts: on Linux all of them must inherit
        // the blocked SIGCHLD that wakes the sweep, while Darwin's kqueue
        // records it whichever thread it reaches. Without it the sweep polls
        // instead.
        let children = ChildEvents::new().ok();
        let mut detached = DetachedWork::Stop;
        let mut launch_attempted = false;
        let mut cleanup_proved = false;
        let mut exit = HelperExit::PrivateStartup;
        let result = (|| {
            crate::daemon::seal_inherited_descriptors().map_err(|error| error.to_string())?;
            let mut server = Server::start(
                startup,
                &control,
                crate::daemon::process_scope::enroll_hosted_holder,
                || launch_attempted = true,
            )?;
            let served = control
                .try_clone()
                .map_err(|error| error.to_string())
                .and_then(|startup| server.serve(startup, children));
            #[cfg(target_os = "macos")]
            if served.is_err() && server.detached == DetachedWork::Stop {
                server.actor.decide_detached_work(DetachedWork::Stop);
                let _ = server.actor.close();
                let _ = server.actor.stop_observed_detached();
            }
            detached = server.detached;
            cleanup_proved = server.actor.detached_cleanup_proved();
            if server.installed || server.retirement_published {
                exit = HelperExit::SemanticClosure;
            }
            served
        })();
        if let Err(error) = result {
            let _ = send(&control, &Err::<Attached, _>(error), TIMEOUT);
        }
        // Only a helper that never installed can clear its private startup
        // intent on actual reaping. An installed actor also needs a separate
        // semantic retirement receipt.
        // What the provider left running when a close let it quit as its CLI
        // does is the user's, not the provider's.
        #[cfg(target_os = "macos")]
        if !launch_attempted {
            return Ok(std::process::ExitCode::from(exit as u8));
        }
        #[cfg(target_os = "linux")]
        let _ = launch_attempted;
        #[cfg(target_os = "macos")]
        if !cleanup_proved {
            // An unfinished actor may still own the registered child.
            // Never use a raw wait when that custody remains uncertain.
            return Err("Retained actor has no complete descendant cleanup receipt".into());
        }
        reap_orphans(detached, cleanup_proved)?;
        Ok(std::process::ExitCode::from(exit as u8))
    })())
}
/// The executable a retained helper runs: this daemon itself, except in tests.
/// A test binary is no daemon, so it needs the same-head `cagentsd` the gate
/// builds and names. A daemon built with `test-support` takes that name too
/// when it is given, and is itself otherwise, as when an integration test runs
/// it with a cleared environment.
/// Answers to side questions for the daemon's polls, each with when a poll
/// first reported it.
pub(super) type SideAnswers = Vec<(Option<Instant>, chat::SideAnswer)>;

/// How long an answer stays in what the helper reports once a poll has
/// carried it. The daemon hands each on once, so an answer is repeated only
/// until it ages out rather than in every later poll, and one no poll has
/// carried yet stays until one does.
pub(super) const SIDE_ANSWER_KEPT_FOR: Duration = Duration::from_secs(30);

/// Keep the latest few answers for the daemon's next poll. A window that is
/// still waiting needs only its own.
pub(super) fn remember_side_answer(answers: &Mutex<SideAnswers>, answer: chat::SideAnswer) {
    const KEPT: usize = 8;
    let mut answers = answers.lock().unwrap_or_else(|p| p.into_inner());
    answers.retain(|(_, previous)| previous.id != answer.id);
    if answers.len() >= KEPT {
        answers.remove(0);
    }
    answers.push((None, answer));
}

/// The answers a poll reports, after forgetting those it has had long enough.
pub(super) fn pending_side_answers(answers: &Mutex<SideAnswers>) -> Vec<chat::SideAnswer> {
    let mut answers = answers.lock().unwrap_or_else(|p| p.into_inner());
    answers.retain(|(reported, _)| reported.is_none_or(|at| at.elapsed() < SIDE_ANSWER_KEPT_FOR));
    let now = Instant::now();
    answers
        .iter_mut()
        .map(|(reported, answer)| {
            reported.get_or_insert(now);
            answer.clone()
        })
        .collect()
}

pub(super) fn test_helper_executable() -> Result<Option<PathBuf>, String> {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(path) = std::env::var_os("CAGENTS_TEST_RETAINED_ACTOR_HELPER") {
        use std::os::unix::fs::PermissionsExt;
        let path = PathBuf::from(path);
        if !path.is_absolute() {
            return Err("Retained-helper test executable must be absolute".into());
        }
        let metadata = path.metadata().map_err(|error| error.to_string())?;
        if !metadata.is_file() || metadata.permissions().mode() & 0o111 == 0 {
            return Err("Retained-helper test executable is not an executable file".into());
        }
        return Ok(Some(path));
    }
    if crate::test_binary::is_test_binary() {
        return Err("Actual retained-helper tests require CAGENTS_TEST_RETAINED_ACTOR_HELPER pointing to the same-head cagentsd binary".into());
    }
    Ok(None)
}

#[cfg(test)]
pub(super) fn confirm_installed_snapshot(state: &mut Snapshot) {
    confirm_installed_snapshot_with(
        state,
        chat::NativeContinuity::RetainedClaudeActor { protocol: PROTOCOL },
    );
}

pub(super) fn confirm_installed_snapshot_with(
    state: &mut Snapshot,
    durable: chat::NativeContinuity,
) {
    if state.native_continuity != durable {
        state.native_continuity = durable;
        state.generation = state.generation.saturating_add(1);
    }
}
pub(super) fn authority_result<T, E: std::fmt::Display>(result: Result<T, E>) -> Result<T, String> {
    result.map_err(|error| format!("CAGENTS_ACTOR_AUTHORITY_UNCONFIRMED: {error}"))
}
/// [`authority_result`] for a look at who holds the daemon lease. A shortage
/// of descriptors or memory says nothing about that: the request is refused
/// all the same, but the caller may ask again.
pub(super) fn lease_result<T>(
    result: Result<T, crate::daemon::PlatformError>,
) -> Result<T, String> {
    match result {
        Err(crate::daemon::PlatformError::Io(error)) if crate::descriptor::is_shortage(&error) => {
            Err(format!("Cannot read the daemon lease right now: {error}"))
        }
        result => authority_result(result),
    }
}
pub(super) fn terminal_endpoint_error(error: &str, holder_current: bool) -> bool {
    !holder_current
        || error.contains("attachment was superseded")
        || error.starts_with("CAGENTS_ACTOR_AUTHORITY_UNCONFIRMED:")
}

pub(super) fn has_frame_capability(record: &Record, name: &str) -> bool {
    record.build.as_ref().is_some_and(|build| {
        build
            .capabilities
            .iter()
            .any(|capability| capability == name)
    })
}
