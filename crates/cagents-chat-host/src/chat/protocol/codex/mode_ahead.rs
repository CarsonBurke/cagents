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
//! Network or write access that Codex asked for stays with the turn it was given
//! to until that ends, whatever is chosen after it. A subagent's can outlast the
//! turn that started it. No mode stands for a chat with such a turn, so it names
//! none.
//!
//! Those turns are all that is [left](super::left_to_do) for the next process,
//! which can find them still under way. The person pressed in none of them
//! there, so it asks about each like any other.
use super::{
    Adapter, Codex, Event, HeldStop, Pending, PendingRequest, RequestKind, Step,
    permission_settings, terms,
};
use crate::agent::Provider;
use crate::agent_execution::permission::allows_no_more;
use crate::chat;
use serde_json::{Value, json};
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
}

/// A turn that was given access beyond its mode, which it keeps until it ends.
pub(super) struct Given {
    thread: String,
    turn: String,
    child: ChildTurn,
}

/// Only the display needs to remember a failed lookup. It gives no authority
/// to subscribe to the thread, stop its turn or answer its requests.
#[derive(PartialEq)]
enum ChildTurn {
    /// The child's own parser follows its turn.
    Following,
    /// No complete listing has said whether the child is still there.
    Listing,
    /// The child could still be running even after the listing ends.
    Unconfirmed,
    /// The server reported the end before a parser could follow the turn.
    Ended,
}

impl ChildTurn {
    fn reported(status: &Value) -> Option<Self> {
        match super::agent_status(status) {
            Some(chat::ToolStatus::Running) => Some(Self::Unconfirmed),
            Some(
                chat::ToolStatus::Succeeded | chat::ToolStatus::Stopped | chat::ToolStatus::Failed,
            ) => Some(Self::Ended),
            _ => None,
        }
    }
}

impl Given {
    /// The turn that `asked` is about.
    fn turn_of(asked: &Value) -> Option<Self> {
        Some(Self {
            thread: asked["threadId"].as_str()?.to_owned(),
            turn: asked["turnId"].as_str()?.to_owned(),
            child: ChildTurn::Following,
        })
    }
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

    /// The mode the chat says it has. None while a turn has more than that,
    /// which none has beyond full access.
    pub(super) fn mode_shown(&self) -> Option<&str> {
        self.mode_of_turn().filter(|mode| {
            self.given.is_empty()
                || self.ahead.is_none() && super::mode_switch::gives_full_access(mode)
        })
    }

    /// Tell where the mode falls short even when a reconnect hasn't listed
    /// the subagents yet. A later busy turn need not own an earlier grant.
    pub(super) fn granted_access(&self) -> Option<chat::permission_mode::GrantedAccess> {
        use chat::permission_mode::{GrantHolder, GrantedAccess};

        if self.given.is_empty() {
            return None;
        }
        let thread = self.thread.as_ref()?;
        let parent = |given: &Given| &given.thread == thread;
        let holder = if self.given.iter().all(parent) {
            GrantHolder::Turn
        } else if self.given.iter().any(parent) {
            GrantHolder::Both
        } else {
            GrantHolder::Subagents
        };
        let workspace_edits = self.ahead.as_ref().is_some_and(|ahead| {
            ahead.taken
                && ahead
                    .answers
                    .as_deref()
                    .and_then(permission_settings)
                    .is_some_and(|settings| self.allows_workspace_edits(ahead, settings))
        });
        let turn_mode = self
            .mode_of_turn()
            .filter(|_| self.turn_is_due() && self.unconfirmed.is_none())
            .map(str::to_owned);
        Some(GrantedAccess {
            holder,
            turn_mode,
            workspace_edits,
        })
    }

    /// The turns with more than their mode, for the next process.
    pub(super) fn given_left(&self) -> Option<Value> {
        (!self.given.is_empty()).then(|| {
            self.given
                .iter()
                .map(|given| json!({"threadId":given.thread,"turnId":given.turn}))
                .collect()
        })
    }

    /// Takes over what [`Self::given_left`] gave.
    pub(super) fn take_over_given(&mut self, left: &Value) {
        let turns = left.as_array().into_iter().flatten();
        self.given = turns.filter_map(Given::turn_of).collect();
    }

    /// A child can be found in history and even fail its read before the
    /// listing names it. Only a complete listing can establish its absence.
    pub(super) fn await_given_children(&mut self) {
        for given in &mut self.given {
            if given.child == ChildTurn::Following && self.thread.as_ref() != Some(&given.thread) {
                given.child = ChildTurn::Listing;
            }
        }
    }

    /// A later page cannot fill a gap in an earlier one. Neither can the
    /// listing overrule an active child or a turn we follow already.
    pub(super) fn finish_child_listing(&mut self, complete: bool) {
        for given in &mut self.given {
            if given.child == ChildTurn::Listing {
                given.child = if complete {
                    ChildTurn::Following
                } else {
                    ChildTurn::Unconfirmed
                };
            }
        }
    }

    /// A failed read cannot rule out the turn the child was given access in.
    pub(super) fn child_reported_running(&mut self, id: &str) {
        for given in &mut self.given {
            if given.thread == id && given.child != ChildTurn::Ended {
                given.child = ChildTurn::Unconfirmed;
            }
        }
    }

    /// The read predates buffered activity, so defer to the parser once it
    /// has applied both. An active thread without a turn ID may still be
    /// running the one with access.
    pub(super) fn child_access_read(&mut self, id: &str, status: &Value) {
        if ChildTurn::reported(status) == Some(ChildTurn::Ended) {
            for given in &mut self.given {
                if given.thread == id && given.child != ChildTurn::Ended {
                    given.child = ChildTurn::Following;
                }
            }
        }
    }

    /// Live reports can arrive before the child's listing or read. Only a
    /// named turn has its own parser to order them. Leave removal to
    /// `follow_ahead`, which compares modes and publishes the change.
    pub(super) fn observe_given_child(&mut self, id: &str, method: &str, params: &Value) {
        if self.given.is_empty() {
            return;
        }
        if let Some(active_turn) = self.children.get(id).and_then(|child| child.turn()) {
            for given in self
                .given
                .iter_mut()
                .filter(|given| given.thread == id && given.child != ChildTurn::Ended)
            {
                given.child = if active_turn == given.turn {
                    ChildTurn::Following
                } else {
                    ChildTurn::Ended
                };
            }
            return;
        }
        let turn = params["turn"]["id"]
            .as_str()
            .filter(|turn| !turn.is_empty());
        for given in self
            .given
            .iter_mut()
            .filter(|given| given.thread == id && given.child != ChildTurn::Ended)
        {
            let observation = match method {
                "thread/closed" | "thread/deleted" => Some(ChildTurn::Ended),
                "turn/completed" if turn == Some(given.turn.as_str()) => Some(ChildTurn::Ended),
                "turn/started" if turn == Some(given.turn.as_str()) => Some(ChildTurn::Unconfirmed),
                "turn/started" if turn.is_some() => Some(ChildTurn::Ended),
                "thread/started" => ChildTurn::reported(&params["thread"]["status"]),
                "thread/status/changed" => ChildTurn::reported(&params["status"]),
                _ => None,
            };
            if let Some(observation) = observation {
                given.child = observation;
            }
        }
    }

    /// Whether the turn of `given` can still run. One that a new connection has
    /// yet to be told of can.
    fn still_runs(&self, given: &mut Given) -> bool {
        if self.thread.as_ref() == Some(&given.thread) {
            return self.turn_is_due() && self.turn().is_none_or(|turn| turn == given.turn);
        }
        if given.child == ChildTurn::Ended || self.is_deleted_child(&given.thread) {
            return false;
        }
        let unconfirmed = matches!(given.child, ChildTurn::Listing | ChildTurn::Unconfirmed);
        match self.children.get(&given.thread) {
            Some(child) => match child.turn() {
                Some(turn) => {
                    // Its parser now follows that exact turn.
                    given.child = ChildTurn::Following;
                    turn == given.turn
                }
                None => {
                    unconfirmed
                        || child.activity.is_busy()
                        || self.child_resume_pending(&given.thread)
                        || self
                            .child_buffer
                            .get(&given.thread)
                            .is_some_and(|buffer| !buffer.frames.is_empty())
                }
            },
            None => {
                unconfirmed
                    || self
                        .listed_unloaded
                        .get(&given.thread)
                        .is_some_and(|child| child.status == chat::ToolStatus::Running)
            }
        }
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

    /// Answers what the turn asks, and shows the thread's own mode once no turn
    /// has another.
    pub(super) fn follow_ahead(&mut self, step: &mut Step) {
        let shown = self.mode_shown().map(str::to_owned);
        // Until the thread is there, nothing tells what runs.
        if self.attached {
            let mut given = std::mem::take(&mut self.given);
            given.retain_mut(|given| self.still_runs(given));
            self.given = given;
        }
        self.follow_turn(step);
        let now = self.mode_shown();
        if now != shown.as_deref() {
            step.events
                .push(Event::PermissionMode(now.map(str::to_owned)));
        }
    }

    fn follow_turn(&mut self, step: &mut Step) {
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
            let given = self
                .requests
                .get(&id)
                .filter(|request| matches!(request.kind, RequestKind::Permissions))
                .and_then(|request| Given::turn_of(&request.frame["params"]));
            if let Err(error) = self.answer(id.clone(), action, Vec::new(), step) {
                tracing::warn!(%error, "a request the chosen mode allows stays for the person");
                continue;
            }
            if let Some(given) = given
                && !self
                    .given
                    .iter()
                    .any(|known| known.thread == given.thread && known.turn == given.turn)
            {
                self.given.push(given);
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

    /// Whether this selection lets the adapter approve changes in the
    /// chat's folder before the next turn. The path is still checked.
    fn allows_workspace_edits(&self, ahead: &Ahead, settings: (&str, &str)) -> bool {
        matches!(
            settings,
            ("on-request" | "on-failure" | "never", "workspaceWrite")
        ) && self.mode_tells_all()
            && ahead.of_turn.as_deref().is_some_and(|mode| {
                chat::permission_mode::codex_reads_only(mode)
                    && !chat::permission_mode::never_asks(Provider::Codex, mode)
            })
    }

    /// The answer `chosen` gives to `request`, where that is known.
    fn allowed_in(&self, chosen: &str, request: &PendingRequest, ahead: &Ahead) -> Option<String> {
        if request.for_a_person {
            return None;
        }
        let answer = match permission_settings(chosen)? {
            ("never", "dangerFullAccess") => self.full_access_allows(request)?,
            // A turn that can write there itself could swap a folder for a
            // link between the look and the change.
            settings if self.allows_workspace_edits(ahead, settings) => {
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
