//! What answering prompts reads from the sessions here, and does to them:
//! which prompts wait, what an automation is told about one, and giving its
//! answer. It doesn't matter here which automation decides, or how it came to
//! its answer.

use super::{ANSWER_DELIVERY_MS, By, failed, keep_settled, ledger::Key, superseded, withdrawn};
use crate::{
    automations::prompts::{self as shared, Decision, Outcome},
    chat,
    host::{agent_execution, state::SharedHost},
    model::TerminalId,
    project_location::{in_linked_worktree, main_checkout},
};
use shared::RunsIn;
use std::{
    path::PathBuf,
    sync::{Mutex, PoisonError, mpsc},
    time::Duration,
};

/// Why a prompt an automation granted is left for the person.
pub(super) const WROTE: &str = "You wrote in the session while this waited";

/// Whether a session can be waiting on prompts someone may answer.
pub(super) fn answerable(handle: &chat::runtime::Handle) -> bool {
    !handle.is_completed() && !handle.is_read_only_history() && !handle.is_close_only()
}

/// Live answerable sessions that currently show waiting prompts, read outside
/// both host and registry locks.
pub(in crate::host::automations) fn waiting_prompts(
    host: &SharedHost,
) -> Vec<(TerminalId, std::path::PathBuf, Vec<chat::Request>)> {
    // Read the actors outside the host lock: an actor publishing an update
    // takes it.
    let candidates: Vec<(TerminalId, std::path::PathBuf, chat::runtime::Handle)> = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        state
            .chats
            .iter()
            .filter(|(_, record)| answerable(&record.handle()))
            .map(|(session, record)| {
                (
                    *session,
                    record.session().launch.recipe.working_directory.clone(),
                    record.handle(),
                )
            })
            .collect()
    };
    candidates
        .into_iter()
        .filter_map(|(session, directory, handle)| {
            let requests = handle.requests();
            (!requests.is_empty()).then_some((session, directory, requests))
        })
        .collect()
}

/// How long reading whose a prompt's folders are may take. One can be on a
/// mount that doesn't answer.
const FOLDERS_LIMIT: Duration = Duration::from_secs(1);
/// The most reads of a kind left behind on such mounts. Past it none is
/// started.
const MOST_STUCK: usize = 4;
/// The reads of sessions' own folders. Apart from those of the folders an
/// agent names, which it can choose so that they never end.
static OWN: Reads = Reads::new();
static NAMED: Reads = Reads::new();

/// Whose the folders are that a prompt's command can act in.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Folders {
    worktree: Option<bool>,
    runs_in_worktree: Option<bool>,
    also_in_worktree: Option<bool>,
    main_checkout: Option<PathBuf>,
    unread: bool,
    named_unread: bool,
}

impl Folders {
    /// Of those not read in time.
    pub(super) fn unread() -> Self {
        Self {
            unread: true,
            named_unread: true,
            ..Default::default()
        }
    }

    /// Reads them for `request`, which `session` waits on, for
    /// [`FOLDERS_LIMIT`] at most for its own and again for those named. Not for a caller that holds a lock or the
    /// control admission.
    pub(super) fn read(host: &SharedHost, session: TerminalId, request: &chat::Request) -> Self {
        let (provider, directory) = {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            let Some(record) = state.chats.get(&session) else {
                return Self::unread();
            };
            let launch = &record.session().launch;
            (launch.provider, launch.recipe.working_directory.clone())
        };
        let runs_in = match shared::runs_in(request, provider, &directory) {
            Some(RunsIn::Folder(folder)) if folder != directory => Some(folder),
            _ => None,
        };
        let also_in = shared::also_in(request);
        let own = OWN.within(FOLDERS_LIMIT, vec![directory], |folders| {
            let [directory] = folders else { unreachable!() };
            (in_linked_worktree(directory), main_checkout(directory))
        });
        let unread = own.is_none();
        let (worktree, main_checkout) = own.unwrap_or_default();
        let which = (runs_in.is_some(), also_in.is_some());
        let named: Vec<PathBuf> = runs_in.into_iter().chain(also_in).collect();
        let marks = if named.is_empty() {
            Some(Vec::new())
        } else {
            NAMED.within(FOLDERS_LIMIT, named, |folders| {
                folders
                    .iter()
                    .map(|path| in_linked_worktree(path))
                    .collect()
            })
        };
        let named_unread = marks.is_none();
        let mut marks = marks.unwrap_or_default().into_iter();
        let mut next = |named: bool| named.then(|| marks.next().flatten()).flatten();
        Self {
            worktree,
            main_checkout,
            unread,
            runs_in_worktree: next(which.0),
            also_in_worktree: next(which.1),
            named_unread,
        }
    }
}

/// Reads of folders that may never end, each on a thread of its own.
struct Reads(Mutex<Vec<Stuck>>);

/// A read left to end by itself.
struct Stuck {
    of: std::thread::ThreadId,
    folders: Vec<PathBuf>,
}

impl Reads {
    const fn new() -> Self {
        Self(Mutex::new(Vec::new()))
    }

    fn stuck(&self) -> std::sync::MutexGuard<'_, Vec<Stuck>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What `read` finds of `folders`, unless it takes longer than `limit`.
    /// It is then left behind, and until it ends no other of the same folder
    /// is started, so that one mount takes one place of [`MOST_STUCK`].
    fn within<T: Send + 'static>(
        &'static self,
        limit: Duration,
        folders: Vec<PathBuf>,
        read: impl FnOnce(&[PathBuf]) -> T + Send + 'static,
    ) -> Option<T> {
        /// Gives the read's place back, also when it panics.
        struct Ends(&'static Reads);
        impl Drop for Ends {
            fn drop(&mut self) {
                let of = std::thread::current().id();
                self.0.stuck().retain(|stuck| stuck.of != of);
            }
        }
        {
            let stuck = self.stuck();
            let is_stuck = |folder| stuck.iter().any(|stuck| stuck.folders.contains(folder));
            if stuck.len() >= MOST_STUCK || folders.iter().any(is_stuck) {
                return None;
            }
        }
        let (found, wait) = mpsc::sync_channel(1);
        let reads = folders.clone();
        let thread = std::thread::Builder::new()
            .name("prompt-folders".into())
            .spawn(move || {
                // Its place goes once `found` has, which tells whether it ended.
                let _ends = Ends(self);
                let found = found;
                let _ = found.send(read(&reads));
            })
            .inspect_err(|error| tracing::warn!(%error, "cannot read the folders of a prompt"))
            .ok()?;
        if let Ok(found) = wait.recv_timeout(limit) {
            return Some(found);
        }
        let mut stuck = self.stuck();
        // It may have ended just now, and then its place isn't given back again.
        match wait.try_recv() {
            Ok(found) => return Some(found),
            Err(mpsc::TryRecvError::Disconnected) => return None,
            Err(mpsc::TryRecvError::Empty) => {}
        }
        tracing::warn!(
            ?folders,
            stuck = stuck.len() + 1,
            most = MOST_STUCK,
            "the folders of a prompt couldn't be read in time, so its automation isn't told whose they are"
        );
        stuck.push(Stuck {
            of: thread.thread().id(),
            folders,
        });
        None
    }
}

/// What the automation is told about `request`, which `session` waits on, with
/// the `folders` read for it. `None` once the session closed.
pub(super) fn context(
    host: &SharedHost,
    session: TerminalId,
    request: &chat::Request,
    folders: Folders,
) -> Option<shared::PromptContext> {
    let (launch, handle) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let record = state.chats.get(&session)?;
        (record.session().launch.clone(), record.handle())
    };
    let snapshot = handle.snapshot(None);
    let (permission_mode, title) = snapshot.map_or((None, None), |snapshot| {
        // The opening message's short form is a title and no more.
        let opening = || Some(snapshot.opening_title.as_ref()?.text().to_owned());
        let title = snapshot.title.clone().or_else(opening);
        (snapshot.permission_mode, title)
    });
    Some(shared::PromptContext {
        device: None,
        request: shared::without_secrets(request),
        provider: launch.provider,
        directory: launch.recipe.working_directory,
        worktree: folders.worktree,
        runs_in_worktree: folders.runs_in_worktree,
        also_in_worktree: folders.also_in_worktree,
        main_checkout: folders.main_checkout,
        unread: folders.unread,
        named_unread: folders.named_unread,
        permission_mode,
        title,
    })
}

/// Whether `outcome` lets the agent go on with what it asked.
pub(super) fn grants(outcome: Outcome) -> bool {
    matches!(outcome, Outcome::Approved | Outcome::Answered)
}

/// Sends the automation's answer to `session`'s actor, which applies it only
/// while the prompt it decided still waits.
fn answer_session(
    host: &SharedHost,
    session: TerminalId,
    review: chat::ReviewedAnswer,
) -> Result<(), chat::runtime::Rejection> {
    use chat::runtime::Rejection;

    // Reserve the exact attachment while the daemon still admits work. The
    // retained reservation does not cross the socket. Local actors take a
    // bounded queue entry here. Neither path waits for its acknowledgment.
    let gate = crate::host::client::control_gate(host);
    let unavailable =
        || Rejection::Refused("The daemon stopped accepting work before it could answer".into());
    let admission = gate.try_shared().ok_or_else(unavailable)?;
    if crate::host::client::ensure_control_open(host).is_err()
        || agent_execution::mailbox::refuses_for_update(host)
    {
        return Err(unavailable());
    }
    let handle = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .chats
        .get(&session)
        .map(|record| record.handle())
        .ok_or_else(|| Rejection::Refused(chat::REVIEW_SUPERSEDED.into()))?;
    // A deferral only adds a note, so it doesn't count as resumed work.
    let gives_work = review.answer.is_some();
    let work = gives_work.then(|| agent_execution::begin_work(host, session, &handle));
    let delivery = handle.prepare_reviewed(review);
    drop(admission);
    let result = delivery.and_then(|send| send());
    if let Some(work) = work {
        work.finish(!matches!(result, Err(Rejection::Refused(_))));
    }
    result
}

/// Says in the session of `decision` that `expected`, which nothing could
/// decide, is left for the person, and why, while it still waits. A session
/// that can't take the note loses only the note.
pub(super) fn say(host: &SharedHost, expected: chat::Request, decision: &Decision, name: &str) {
    let Some(sent) = chat::now_ms() else {
        return;
    };
    let said = answer_session(
        host,
        decision.session,
        chat::ReviewedAnswer {
            expected,
            answer: None,
            declines: false,
            note: shared::note(decision, name),
            expires_at_ms: sent.saturating_add(ANSWER_DELIVERY_MS),
        },
    );
    if let Err(error) = said {
        let error = String::from(error);
        tracing::debug!(%error, session = %decision.session, "a session wasn't told that its prompt couldn't be decided");
    }
}

/// What a run's reply came to when it wasn't carried out, to be said under it:
/// read by itself, it would tell the person of an answer nobody gave.
pub(super) struct Unused {
    decision: Decision,
    /// Whether it may have been carried out after all.
    pub(super) unsure: bool,
}

impl Unused {
    pub(super) fn of(decision: Decision) -> Self {
        Self {
            decision,
            unsure: false,
        }
    }

    /// Adds the row to the chat of the run, if that is still open. It starts
    /// nothing there, and a chat whose helper predates it goes without.
    pub(super) fn say(&self, host: &SharedHost, registry: &agent_execution::SharedRegistry) {
        let Some(agent) = self.decision.reviewer else {
            return;
        };
        let agent = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .agent(agent);
        let Some(session) = agent.ok().and_then(|agent| agent.session) else {
            return;
        };
        let handle = host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .chats
            .get(&session.id())
            .map(|record| record.handle());
        let Some(handle) = handle else {
            return;
        };
        if let Err(error) = handle.note(shared::unused_note(&self.decision, self.unsure)) {
            let error = String::from(error);
            tracing::debug!(%error, session = %session.id(), "a chat wasn't told that its answer wasn't used");
        }
    }
}

/// A prompt the store keeps as settled, so that no automation takes it up
/// again, also after a restart. Only recording that makes one.
pub(super) struct Kept {
    key: Key,
    expected: chat::Request,
}

impl Kept {
    pub(super) fn record(
        registry: &agent_execution::SharedRegistry,
        key: &Key,
        expected: &chat::Request,
        now: u64,
    ) -> Result<Self, String> {
        let prompt = (key.clone(), expected.clone());
        keep_settled(registry, std::slice::from_ref(&prompt), now)?;
        let (key, expected) = prompt;
        Ok(Self { key, expected })
    }

    pub(super) fn key(&self) -> &Key {
        &self.key
    }

    pub(super) fn expected(&self) -> &chat::Request {
        &self.expected
    }
}

/// Gives the session of the prompt `kept` the `answer` that `decision` came
/// to, by the automation called `name`, or only its note without one. Returns
/// the decision as it ended, and whether the session refused it so that the
/// prompt is left for the person, which its session is still to say.
///
/// Three things have to hold before an answer is given, whoever decided it:
/// - The prompt is recorded as settled. Otherwise a daemon that restarts just
///   after the answer could have it decided again. [`Kept`] is the proof.
/// - The automation is still on, and answering isn't turned off for the
///   session. `still_on` says so, asked here right before the send. An answer
///   it stops is withdrawn.
/// - For a yes, the person wrote nothing in the session since they had
///   `written` so often, when the prompt was first an automation's to decide.
///   Otherwise the prompt is left for them.
///
/// No lock is held over the send, so a switch acknowledged before that check
/// stops the answer and one that lands during the send can't. That answer
/// lands within [`ANSWER_DELIVERY_MS`] or is refused by the session.
pub(super) fn give(
    host: &SharedHost,
    kept: Kept,
    still_on: impl FnOnce(&Key) -> bool,
    written: u64,
    mut answer: Option<chat::Command>,
    mut decision: Decision,
    name: &str,
) -> (Decision, bool) {
    let Kept { key, expected } = &kept;
    let by = By::decided(&decision);
    if !still_on(key) {
        return (withdrawn(key, expected, by, decision.at_ms), false);
    }
    if grants(decision.outcome) && host.services().written().so_far(key.0) != written {
        answer = None;
        decision.outcome = Outcome::Deferred;
        decision.action = None;
        decision.reason = WROTE.into();
    }
    let Some(sent) = chat::now_ms() else {
        let error = "The system clock is outside the supported range";
        return (failed(key, expected, error, by, decision.at_ms), false);
    };
    let result = answer_session(
        host,
        key.0,
        chat::ReviewedAnswer {
            expected: expected.clone(),
            answer,
            declines: decision.outcome == Outcome::Denied,
            note: shared::note(&decision, name),
            // Well inside the wait for the session's reply, so an answer
            // it gives up on is refused rather than applied later.
            expires_at_ms: sent.saturating_add(ANSWER_DELIVERY_MS),
        },
    );
    let at = decision.at_ms;
    // One that went unconfirmed may still have left its own note.
    let refused = matches!(result, Err(chat::runtime::Rejection::Refused(_)));
    let decision = match result {
        Ok(()) => decision,
        Err(chat::runtime::Rejection::Refused(reason)) if reason == chat::REVIEW_SUPERSEDED => {
            superseded(key, expected, by, at)
        }
        Err(chat::runtime::Rejection::Refused(reason))
            if reason == chat::REVIEW_DECLINES_OTHERWISE =>
        {
            // Its reason argues for the other answer, so neither is
            // given in its name.
            failed(
                key,
                expected,
                "Its answer would do the opposite of what it decided",
                by,
                at,
            )
        }
        Err(chat::runtime::Rejection::Refused(reason)) if reason == chat::REVIEW_LATE => failed(
            key,
            expected,
            "The session didn't take the answer in time",
            by,
            at,
        ),
        Err(chat::runtime::Rejection::Refused(reason)) if reason == chat::REVIEW_LASTING => failed(
            key,
            expected,
            "It chose a lasting permission, which only you can give",
            by,
            at,
        ),
        Err(chat::runtime::Rejection::Refused(reason)) if reason == chat::PERSON_ONLY => {
            failed(key, expected, "Only you can answer this", by, at)
        }
        Err(chat::runtime::Rejection::Unacknowledged(error)) => {
            // Its answer expired before the wait for the reply ended, so
            // the session all but surely refused it: the prompt is the
            // person's. Had it landed, its note says so.
            tracing::warn!(%error, session = %key.0, "an automation's answer to a prompt is unconfirmed");
            failed(
                key,
                expected,
                "The session didn't confirm the answer in time, so the prompt was left for you",
                by,
                at,
            )
        }
        Err(error) => {
            let error = String::from(error);
            tracing::warn!(%error, session = %key.0, "an automation could not answer a prompt");
            failed(key, expected, &error, by, at)
        }
    };
    let left = refused && decision.outcome == Outcome::Failed;
    (decision, left)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A read that never ends holds up nobody for longer than its limit, and
    /// takes a place of its own kind only, once for each folder.
    #[test]
    fn a_folder_that_doesnt_answer_is_given_up() {
        static NAMED: Reads = Reads::new();
        static OWN: Reads = Reads::new();
        const LONG: Duration = Duration::from_secs(30);
        let folder = |name: &str| vec![PathBuf::from(name)];
        let reads = |reads: &'static Reads, name: &str| reads.within(LONG, folder(name), |_| 7);
        assert_eq!(reads(&NAMED, "/a"), Some(7));

        let mut mounts = Vec::new();
        for at in 0..MOST_STUCK {
            assert_eq!(NAMED.stuck().len(), at);
            let (mount, wait) = mpsc::channel::<()>();
            mounts.push(mount);
            let name = format!("/{at}");
            let read = NAMED.within(Duration::from_millis(1), folder(&name), move |_| {
                wait.recv()
            });
            assert!(read.is_none());
            assert_eq!(reads(&NAMED, &name), None, "it isn't tried again");
        }
        assert_eq!(NAMED.stuck().len(), MOST_STUCK);
        assert_eq!(reads(&NAMED, "/a"), None, "none is started");
        assert_eq!(reads(&OWN, "/a"), Some(7), "the other kind goes on");

        drop(mounts);
        while !NAMED.stuck().is_empty() {
            std::thread::yield_now();
        }
        assert_eq!(reads(&NAMED, "/0"), Some(7));
    }
}
