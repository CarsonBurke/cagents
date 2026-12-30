//! A mode that allows more than the turn under way does, chosen during it.
//!
//! Codex takes the mode for the turns that follow and changes nothing in the
//! one that runs: that goes on in its sandbox, and goes on asking. So the chat
//! goes on saying which mode the turn has, and names the other as the next.
//!
//! What the turn asks meanwhile was answered by the person's own press, so
//! cagents gives that answer for them. It does so only
//! - for the turn they pressed in, by its ID, and for the subagents known to run
//!   in the mode of that turn;
//! - once Codex has the mode, which it can refuse, and until another is chosen,
//!   the turn is stopped or it ends, whichever comes first;
//! - for what the chosen mode is known to allow without asking, and one request
//!   at a time: no answer that Codex would remember beyond the turn.
//!
//! In [full access](Codex::full_access_allows) Codex still refuses what a
//! person's own rules ask about, and commands it takes for dangerous. Those are
//! shown, as are questions, forms and whatever this version doesn't know.
//! [Workspace write](Codex::workspace_allows) lets files in the chat's folder be
//! changed. Whether a command stays in there can't be told from its text.
//!
//! Network or write access that Codex asked for is the turn's until it ends,
//! whatever is chosen after it. No mode stands for a turn that has some, so the
//! chat names none.
//!
//! None of this is saved. A turn that a new connection finds under way is one
//! nobody pressed in, and it is asked about like any other.
use super::{
    Adapter, Codex, Event, HeldStop, Pending, PendingRequest, RequestKind, Step,
    permission_settings, terms,
};
use crate::agent::Provider;
use crate::agent_execution::permission::allows_no_more;
use crate::chat;
use std::path::{Component, Path};

/// The turn under way, and the mode the person chose that allows more.
pub(super) struct Ahead {
    /// The mode the turn has, where one stands for that.
    of_turn: Option<String>,
    /// The turn, once Codex has named it.
    turn: Option<String>,
    /// The mode in which the person's press answers the turn's requests, for as
    /// long as it does.
    answers: Option<String>,
    /// Codex has reported that mode.
    taken: bool,
    /// The turn was given access beyond its mode, which it keeps.
    given: bool,
}

/// What Codex keeps from being changed in a folder that it may write in.
const KEPT: [&str; 3] = [".git", ".codex", ".agents"];

impl Codex {
    /// The mode of the turn under way, which the thread's can be ahead of.
    pub(super) fn mode_of_turn(&self) -> Option<&str> {
        match &self.ahead {
            Some(ahead) => ahead.of_turn.as_deref(),
            None => self.permission_mode.as_deref(),
        }
    }

    /// The mode the chat says the turn under way has. None where it was given
    /// more than that since.
    pub(super) fn mode_shown(&self) -> Option<&str> {
        self.mode_of_turn()
            .filter(|_| !self.ahead.as_ref().is_some_and(|ahead| ahead.given))
    }

    /// The modes a chat shows and offers beside the named ones.
    pub(super) fn modes_in_use(&self) -> impl Iterator<Item = &String> {
        self.permission_mode
            .iter()
            .chain(self.ahead.iter().filter_map(|ahead| ahead.of_turn.as_ref()))
    }

    /// The person chose `mode`. Follows the turn under way where that has less.
    pub(super) fn go_ahead_in(&mut self, mode: &str) {
        // The mode shown says nothing of the turn until it is confirmed.
        if !self.turn_is_due() || self.unconfirmed.is_some() {
            return;
        }
        let of_turn = self.mode_of_turn();
        let more = match of_turn {
            Some(of_turn) => of_turn != mode && allows_no_more(Provider::Codex, mode, of_turn),
            None => super::mode_switch::gives_full_access(mode),
        };
        if !more {
            return;
        }
        let of_turn = of_turn.map(str::to_owned);
        let ahead = self.ahead.get_or_insert(Ahead {
            of_turn,
            turn: None,
            answers: None,
            taken: false,
            given: false,
        });
        ahead.answers = Some(mode.to_owned());
        ahead.taken = false;
    }

    /// Whatever the turn still asks is the person's to answer.
    pub(super) fn answer_no_more(&mut self) {
        if let Some(ahead) = &mut self.ahead {
            ahead.answers = None;
        }
    }

    /// Codex refused `mode`.
    pub(super) fn ahead_refused(&mut self, mode: &str) {
        if let Some(ahead) = &mut self.ahead {
            ahead.answers.take_if(|answers| answers == mode);
        }
    }

    /// Answers what the turn asks, and shows the thread's own mode once that
    /// turn is over.
    pub(super) fn follow_ahead(&mut self, step: &mut Step) {
        if self.ahead.is_none() {
            return;
        }
        let runs = self
            .turn()
            .or(self.named_turn.as_ref().map(|(turn, _)| turn.as_str()))
            .map(str::to_owned);
        let due = self.turn_is_due();
        let Some(ahead) = &mut self.ahead else {
            return;
        };
        if ahead.turn.is_none() {
            ahead.turn.clone_from(&runs);
        }
        if !due || runs.is_some() && runs != ahead.turn {
            let offered = self.capabilities();
            self.ahead = None;
            step.events
                .push(Event::PermissionMode(self.permission_mode.clone()));
            let offers = self.capabilities();
            if offers != offered {
                step.events.push(Event::Capabilities(offers));
            }
            return;
        }
        self.answer_ahead(step);
    }

    fn answer_ahead(&mut self, step: &mut Step) {
        let Some(ahead) = &self.ahead else {
            return;
        };
        let Some(chosen) = ahead.answers.clone() else {
            return;
        };
        let stops = self.closing
            || self.held_stop == HeldStop::Waiting
            || self.turn().is_some() && !self.unstopped_turn_runs();
        let has_it = self.permission_mode.as_ref() == Some(&chosen) && !self.mode_pending();
        if stops || ahead.taken && !has_it {
            self.answer_no_more();
            return;
        }
        if !has_it {
            return;
        }
        let allowed: Vec<(String, String)> = self
            .requests
            .iter()
            .filter(|(_, request)| self.asked_in_turn(request, ahead))
            .filter_map(|(id, request)| {
                Some((id.clone(), self.allowed_in(&chosen, request, ahead)?))
            })
            .collect();
        if let Some(ahead) = &mut self.ahead {
            ahead.taken = true;
        }
        for (id, action) in allowed {
            let gives = self
                .requests
                .get(&id)
                .is_some_and(|request| matches!(request.kind, RequestKind::Permissions));
            if let Err(error) = self.answer(id.clone(), action, Vec::new(), step) {
                tracing::warn!(%error, "a request the chosen mode allows stays for the person");
                continue;
            }
            if gives
                && let Some(ahead) = &mut self.ahead
                && !std::mem::replace(&mut ahead.given, true)
            {
                step.events.push(Event::PermissionMode(None));
            }
            // Nobody was asked, so nothing is to appear and go again.
            let asked = step
                .events
                .iter()
                .position(|event| matches!(event, Event::Request(request) if request.id == id));
            if asked.is_some() {
                step.events.retain(|event| match event {
                    Event::Request(request) => request.id != id,
                    Event::RequestResolved { id: resolved } => *resolved != id,
                    _ => true,
                });
            }
        }
    }

    /// Whether the turn the person pressed in asks this, or a subagent that is
    /// known to run in the same mode and isn't being stopped.
    fn asked_in_turn(&self, request: &PendingRequest, ahead: &Ahead) -> bool {
        let params = &request.frame["params"];
        let (Some(thread), Some(turn)) = (params["threadId"].as_str(), params["turnId"].as_str())
        else {
            return false;
        };
        if Some(thread) == self.thread.as_deref() {
            return ahead.turn.as_deref() == Some(turn);
        }
        self.children.get(thread).is_some_and(|child| {
            child.permission_mode.is_some()
                && child.permission_mode == ahead.of_turn
                && child.turn() == Some(turn)
                && !self
                    .pending
                    .values()
                    .any(|pending| matches!(pending, Pending::StopChild(id) if id == thread))
        })
    }

    /// The answer `chosen` gives to `request`, where that is known.
    fn allowed_in(&self, chosen: &str, request: &PendingRequest, ahead: &Ahead) -> Option<String> {
        if request.for_a_person {
            return None;
        }
        let answer = match permission_settings(chosen)? {
            ("never", "dangerFullAccess") => self.full_access_allows(request)?,
            ("on-request" | "on-failure" | "never", "workspaceWrite")
                // A turn that can write there itself could swap a folder for a
                // link between the look and the change.
                if ahead
                    .of_turn
                    .as_deref()
                    .is_some_and(chat::permission_mode::codex_reads_only) =>
            {
                self.workspace_allows(request)?
            }
            _ => return None,
        };
        // Only as it is offered: nothing for the chat, and no rule.
        request
            .actions
            .iter()
            .find(|(_, offered)| **offered == answer)
            .map(|(id, _)| id.clone())
    }

    /// What Codex does in full access where it never asks.
    fn full_access_allows(&self, request: &PendingRequest) -> Option<serde_json::Value> {
        let params = &request.frame["params"];
        let once = serde_json::json!("accept");
        match (&request.kind, request.frame["method"].as_str()?) {
            (RequestKind::Decision, "item/commandExecution/requestApproval") => {
                let plain = params["kind"].is_null() || params["kind"] == "command";
                let command = params["command"].as_str();
                (plain
                    // Only a connection is asked about without a command.
                    && (command.is_some() || !params["networkApprovalContext"].is_null())
                    && !asks_by_rule(params["reason"].as_str().unwrap_or_default())
                    && !command.is_some_and(removes_by_force))
                .then_some(once)
            }
            // The folder it asks for stays open until the chat closes.
            (RequestKind::Decision, "item/fileChange/requestApproval") => {
                (params["grantRoot"].is_null() && self.known_changes(params).is_some())
                    .then_some(once)
            }
            (RequestKind::Permissions, _) => Some(serde_json::json!({
                "permissions": params["permissions"],
                "scope": "turn",
            })),
            // One tool's call, with nothing to fill in.
            (RequestKind::Elicitation, _) => (params["mode"] == "form"
                && terms::asks_for_tool(&params["_meta"])
                && !asks_to_fill_in(&params["requestedSchema"]))
            .then_some(once),
            _ => None,
        }
    }

    /// What Codex does in a folder it may write in, where nothing but the
    /// mode's sandbox limits it.
    fn workspace_allows(&self, request: &PendingRequest) -> Option<serde_json::Value> {
        let params = &request.frame["params"];
        if request.frame["method"] != "item/fileChange/requestApproval"
            || !params["grantRoot"].is_null()
            || !self.mode_tells_all()
        {
            return None;
        }
        let changes = self.known_changes(params)?;
        changes
            .iter()
            .all(|change| {
                let from = match &change.kind {
                    chat::ChangeKind::Renamed { from } => Some(from),
                    _ => None,
                };
                std::iter::once(&change.path)
                    .chain(from)
                    .all(|path| is_within(&self.cwd, Path::new(path)))
            })
            .then(|| serde_json::json!("accept"))
    }

    /// The changes a request asks about, where this version knows all of them.
    fn known_changes(&self, params: &serde_json::Value) -> Option<Vec<chat::FileChange>> {
        self.asked_changes(params)
            .filter(|(_, unknown)| unknown.is_empty())
            .map(|(changes, _)| changes)
    }
}

fn asks_to_fill_in(schema: &serde_json::Value) -> bool {
    schema["properties"]
        .as_object()
        .is_some_and(|properties| !properties.is_empty())
}

/// Whether Codex asks because of a rule of the person's or their
/// organization's, which full access refuses rather than asks about. Codex
/// gives that as the reason in place of the model's own.
fn asks_by_rule(reason: &str) -> bool {
    ["approval by policy", "approval: ", "human approval"]
        .iter()
        .any(|says| reason.contains(says))
}

/// Whether `command` could be one that Codex takes for dangerous, which it
/// refuses in full access: `rm` made to ask nothing, wherever it stands. The
/// request doesn't say so, so this errs on the side of asking.
fn removes_by_force(command: &str) -> bool {
    // As a shell reads it, which joins what is only quoted apart.
    let plain: String = command
        .chars()
        .filter(|c| !matches!(c, '\'' | '"' | '\\'))
        .collect();
    let mut words = plain
        .split(|c: char| c.is_whitespace() || "();|&`${}<>=,[]".contains(c))
        .skip_while(|word| word.rsplit('/').next() != Some("rm"));
    words.next().is_some()
        && words.any(|word| match word.strip_prefix("--") {
            Some(long) => long.starts_with('f'),
            None => word.starts_with('-') && word.contains('f'),
        })
}

/// Whether a change to `path` stays in `folder` as Codex would keep it there:
/// by no link, which can lead out, and not in what Codex protects.
fn is_within(folder: &Path, path: &Path) -> bool {
    let Ok(real) = folder.canonicalize() else {
        return false;
    };
    let Ok(inside) = path
        .strip_prefix(folder)
        .or_else(|_| path.strip_prefix(&real))
    else {
        return false;
    };
    let mut at = real;
    let mut parts = inside.components().peekable();
    if parts.peek().is_none() {
        return false;
    }
    let mut there = true;
    while let Some(part) = parts.next() {
        let Component::Normal(name) = part else {
            return false;
        };
        if KEPT.iter().any(|kept| name.eq_ignore_ascii_case(kept)) {
            return false;
        }
        if !there {
            continue;
        }
        at.push(name);
        let last = parts.peek().is_none();
        match at.symlink_metadata() {
            Ok(found) if last && found.is_file() || !last && found.is_dir() => {}
            Ok(_) => return false,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => there = false,
            Err(_) => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests;
