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
    project_location::{in_linked_worktree, main_checkout_around},
};
use shared::RunsIn;
use std::path::{Path, PathBuf};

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

/// What the automation is told about `request`, which `session` waits on.
/// `None` once the session closed.
pub(super) fn context(
    host: &SharedHost,
    session: TerminalId,
    request: &chat::Request,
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
    let directory = launch.recipe.working_directory;
    let runs_in = match shared::runs_in(request, launch.provider, &directory) {
        Some(RunsIn::Folder(folder)) => Some(folder),
        Some(RunsIn::Unknown(_)) | None => None,
    };
    let command = request.subject.as_ref().map(|asked| asked.literal.as_str());
    Some(shared::PromptContext {
        device: None,
        request: shared::without_secrets(request),
        provider: launch.provider,
        worktree: in_linked_worktree(&directory),
        runs_in_worktree: runs_in
            .as_deref()
            .filter(|folder| **folder != directory)
            .and_then(in_linked_worktree),
        names_main: command.map_or_else(Vec::new, |command| {
            names_main(
                command,
                runs_in.as_deref(),
                crate::device::home().map(PathBuf::as_path),
            )
        }),
        directory,
        permission_mode,
        title,
    })
}

/// The most words of a command looked at for the paths it names.
const MOST_PATHS: usize = 64;

/// The main checkouts `command` names a path in, as `git -C` or `cd` does,
/// besides the one of the folder it `runs_in`. It is read as words, not as a
/// shell would, so a path put together from variables or with a space in it is
/// missed: what this finds is said, and what it doesn't is not vouched for.
fn names_main(command: &str, runs_in: Option<&Path>, home: Option<&Path>) -> Vec<PathBuf> {
    let own = runs_in.and_then(main_checkout_around);
    let mut found: Vec<PathBuf> = Vec::new();
    let paths = command
        .split(|character: char| character.is_whitespace() || "'\"`=;|&<>(){},".contains(character))
        .filter_map(|word| match word.strip_prefix('-') {
            // As in `-C/repository`.
            Some(option) => option.find('/').map(|at| &option[at..]),
            None => Some(word),
        })
        .filter(|word| word.contains('/') || matches!(*word, "~" | ".."))
        .take(MOST_PATHS);
    for path in paths {
        let from_home = ["~", "$HOME"].iter().find_map(|name| {
            let rest = path.strip_prefix(name)?;
            (rest.is_empty() || rest.starts_with('/')).then(|| rest.trim_start_matches('/'))
        });
        let path = match (from_home, home, runs_in) {
            (Some(rest), Some(home), _) => home.join(rest),
            (Some(_), None, _) => continue,
            (None, _, Some(folder)) => folder.join(path),
            (None, _, None) if path.starts_with('/') => path.into(),
            (None, _, None) => continue,
        };
        // It may name what isn't there yet, or a pattern.
        let there = path.ancestors().find(|path| path.exists());
        if let Some(checkout) = there.and_then(main_checkout_around)
            && Some(&checkout) != own.as_ref()
            && !found.contains(&checkout)
        {
            found.push(checkout);
        }
    }
    found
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
    use std::fs;

    #[test]
    fn a_command_that_names_a_main_checkout_is_told_apart() {
        const NONE: [PathBuf; 0] = [];
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().canonicalize().unwrap();
        let main = home.join("shop");
        let tree = main.join(".worktrees/cart");
        let private = main.join(".git/worktrees/cart");
        for folder in [
            &private,
            &tree.join("src"),
            &main.join("src"),
            &home.join("plain"),
        ] {
            fs::create_dir_all(folder).unwrap();
        }
        fs::write(main.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(private.join("commondir"), "../..\n").unwrap();
        fs::write(
            tree.join(".git"),
            format!("gitdir: {}\n", private.display()),
        )
        .unwrap();
        let names = |command: &str, runs_in: Option<&Path>| {
            let command = command.replace("MAIN", main.to_str().unwrap());
            names_main(&command, runs_in, Some(&home))
        };
        for reaches in [
            "git -C MAIN reset --hard",
            "git -CMAIN reset --hard",
            "cd MAIN/src && git clean -fd",
            "cd 'MAIN'; git reset --hard",
            "git --git-dir=MAIN/.git --work-tree=MAIN reset --hard",
            "git -C ../.. reset --hard",
            "git -C ~/shop reset --hard",
            "git -C \"$HOME/shop\" reset --hard && git -C MAIN clean -fd",
            "rm -rf MAIN/gone/*.log",
        ] {
            assert_eq!(names(reaches, Some(&tree)), [main.clone()], "{reaches}");
        }
        for stays in [
            "git reset --hard origin/main",
            "rm -rf src/gone ./src",
            "git -C MAIN/.worktrees/cart reset --hard",
            "ls ~/plain /usr/bin",
        ] {
            assert_eq!(names(stays, Some(&tree)), NONE, "{stays}");
        }
        // Where it runs is said already.
        assert_eq!(names("cat MAIN/src/a", Some(&main)), NONE);
        // From a folder that isn't known, only a full path says which.
        assert_eq!(names("cd ../.. && cat src/a", None), NONE);
        assert_eq!(names("git -C MAIN reset --hard", None), [main.clone()]);
    }
}
