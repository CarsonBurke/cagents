//! The permission settings a saved thread is resumed with: its approval
//! policy, who answers an approval, and its sandbox. Codex is told all of
//! them, so that what the thread goes on with doesn't depend on the account's
//! configuration.
//!
//! Opening a chat only shows it. Something starts in it once the thread has
//! its permission mode, by Codex's answer to the resume or to a change of
//! mode. A mode that is known is set without asking. Where the chat doesn't get
//! it, or it isn't known, the chat says why, and the person chooses a mode.
//! Where loading the thread could already start something, the chat shows what
//! is saved of it instead.
//!
//! What becomes of a chat, by what is known of it. A cell names all that it
//! holds for, and `any` stands for each. One test opens a chat for every
//! combination named here. Another sees that each part leaves out none of the
//! columns it is about: A how the mode is found, B which profile is used, C
//! what Codex answers and D what a running server has. The launch counts only
//! where nothing is saved, and nothing is recorded last that can be read, so B
//! to D mostly go without one. E has
//! what differs in a chat that an agent or an automation started, where nobody
//! may be there to choose a mode.
//!
//! - Saved: the mode kept for the chat, as chosen last.
//! - Recorded: what the thread's rollouts tell. A compressed one, one that was
//!   reverted and an archived one count like any other. Of several, the one
//!   whose settings were recorded last counts. `In two` names the same time in
//!   both, and then the narrowest counts, as it does without a time or where one
//!   can't be read. A reverted chat gets a new rollout, where Codex repeats the
//!   settings it once had and then those it has now. With one of them `alone`
//!   there, and no turn since, that can be the first, so no more than what the
//!   others tell last counts. `Branched in` names what a branch made in Codex
//!   itself begins with: Codex can copy what its chat had, and then records under
//!   the branch's own ID what the branch has. The search fails where a folder is
//!   linked or holds more than is looked through. A subagent then has its chat's
//!   mode. `P` is a permission profile of the person's own that denies a path,
//!   `full after P` a change to full access that ended it.
//! - Launch: the mode that the chat's launch names. In E it can be followed by
//!   the mode the chat was started in, as the host keeps it, which is no more
//!   than its starter had. The narrower of the two is the launch's mode there.
//! - Profile: what the account's configuration selects now, where `P` denies all
//!   that it did, and `unread` is one Codex couldn't read.
//! - Codex: how it answers the resume. In D it is a running server, which had
//!   the thread loaded.
//! - Mode: the narrower of the saved and the recorded one, else the launch's,
//!   else read-only. Where the last that is recorded can't be read, the launch's
//!   takes the place of a saved one, and the last that can be read is the
//!   recorded one.
//!
//! | Row | Saved | Recorded | Launch | Profile | Codex | What becomes of it |
//! |---|---|---|---|---|---|---|
//! | A1 | none | none found; search fails; no settings | none | none | same | Read-only |
//! | A2 | none | none found; search fails; no settings | read-only; workspace; full | none | same | The launch's mode |
//! | A3 | read-only; workspace; full | none found; search fails; no settings | any | none | same | The saved mode |
//! | A4 | none | read-only; workspace; full; workspace, then one cut off; workspace and full in two; workspace, then full in another; full, then workspace in another; read-only, then workspace alone in a reverted file; read-only, then full alone in a reverted file; workspace, then full alone in a reverted file; full, then read-only alone in a reverted file | any | none | same | The recorded mode |
//! | A5 | read-only; workspace; full | read-only; workspace; full; workspace, then one cut off; workspace and full in two; workspace, then full in another; full, then workspace in another; read-only, then workspace alone in a reverted file; read-only, then full alone in a reverted file; workspace, then full alone in a reverted file; full, then read-only alone in a reverted file; branched in read-only; branched in workspace; branched in full | any | none | same | The narrower of the two |
//! | A6 | read-only; workspace; full | unreadable | any | none | same | The saved mode |
//! | A7 | read-only; workspace; full | workspace, then unreadable | any | none | same | The narrower of the two |
//! | A8 | none | unreadable; workspace, then unreadable | none | none | same | Read-only |
//! | A9 | none | unreadable | read-only; workspace; full | none | same | The launch's mode |
//! | A10 | none | workspace, then unreadable | read-only; workspace; full | none | same | The narrower of the launch's and what was read last |
//! | A11 | none | branched in read-only; branched in workspace; branched in full | any | none | same | The recorded mode |
//! | B1 | any | none found; unreadable; read-only; workspace; full; full after P | none | none | same | The mode |
//! | B2 | none; full | full; full after P | none | P; another; unread | same | The mode |
//! | B3 | full | none found; unreadable | none | P; another; unread | same | The mode |
//! | B4 | none; read-only; workspace | none found; unreadable | none | P; another | same | Under the profile, then the mode |
//! | B5 | any | read-only; workspace | none | P; another | same | Under the profile, then the mode |
//! | B6 | read-only; workspace | full; full after P | none | P; another | same | Under the profile, then the mode |
//! | B7 | none; read-only; workspace | none found; unreadable | none | unread | same | Asks |
//! | B8 | any | read-only; workspace | none | unread | same | Asks |
//! | B9 | read-only; workspace | full; full after P | none | unread | same | Asks |
//! | B10 | none; workspace; full | under P | none | P | same | Under the profile |
//! | B11 | none; full | full under P | none | P | same | Under the profile |
//! | B12 | read-only | under P | none | P | same | Under the profile, then the mode |
//! | B13 | any | read-only after P; P without its name | none | P | same | Under the profile, then the mode |
//! | B14 | read-only; workspace | full under P | none | P | same | Under the profile, then the mode |
//! | B15 | any | under P; read-only after P; P without its name | none | none; another; unread | same | Asks |
//! | B16 | read-only; workspace | full under P | none | none; another; unread | same | Asks |
//! | B17 | none; full | full under P | none | none; another; unread | same | Without the profile, which it says |
//! | C1 | any | none found; unreadable; read-only; workspace; full | none | none | differs | Set to the mode |
//! | C2 | none; full | full under P | none | P | under another | Set to the mode |
//! | C3 | any | none found; unreadable; read-only; workspace; full | none | none | differs, then refuses the mode; differs, then gives none to the mode | Asks, and shows no mode |
//! | C4 | any | read-only after P; P without its name | none | P | same, then refuses the mode; same, then gives none to the mode | Asks, and shows no mode |
//! | C5 | none; workspace; full | workspace without the temporary folder | none | none | differs | Asks, and shows the saved mode, else its own |
//! | C6 | any | under P; read-only after P; P without its name | none | P | under another | Asks, and shows the saved mode, else its own |
//! | C7 | read-only; workspace | full under P | none | P | under another | Asks, and shows the saved mode, else its own |
//! | C8 | any | read-only; workspace | none | P | under another | Asks, and shows the saved mode, else its own |
//! | C9 | none; read-only; workspace | none found; unreadable | none | P | under another | Asks, and shows the saved mode, else its own |
//! | C10 | any | none found; unreadable; read-only; workspace; full | none | none | refuses the settings | Asks, not loaded |
//! | C11 | any | under P; read-only after P; P without its name | none | P | refuses the settings | Asks, not loaded |
//! | C12 | read-only; workspace | full under P | none | P | refuses the settings | Asks, not loaded |
//! | C13 | none; full | full under P | none | P | refuses the settings | Without the profile, which it says |
//! | C14 | any | read-only; workspace | none | P | refuses the settings | Without the profile, which it says |
//! | C15 | none; read-only; workspace | none found; unreadable | none | P | refuses the settings | Without the profile, which it says |
//! | C16 | any | none found; read-only; workspace; full; unreadable | none | none | another error | Closes, and says why |
//! | C17 | any | none found; read-only; workspace; full; unreadable | none | none | no answer | Stays opening |
//! | C18 | any | read-only; workspace; full | any | none | no such thread | A new thread in the mode |
//! | C19 | read-only; workspace; full | none found; unreadable | any | none | no such thread | A new thread in the mode |
//! | C20 | none | none found; unreadable | read-only; workspace; full | none | no such thread | A new thread in the mode |
//! | C21 | none | none found; unreadable | none | none | no such thread | Asks, then a new thread in the mode chosen |
//! | C22 | none | workspace, then unreadable | workspace; full | none | no such thread | A new thread in what was read last |
//! | C23 | read-only; workspace; full | none found | none | none | no such thread, and refuses the settings of a new one | Asks, and gives the message back |
//! | C24 | read-only; workspace; full | none found | none | none | no such thread, and another error for a new one | Gives the message back, and the next tries again |
//! | C25 | read-only; workspace; full | none found | none | none | no such thread, and no answer for a new one | Keeps the message back |
//! | D1 | none; workspace; full | workspace; full | none | none | runs it in less | As it runs |
//! | D2 | any | read-only; workspace | none | none | runs it in more | Set to the mode |
//! | D3 | read-only; workspace | full | none | none | runs it in more | Set to the mode |
//! | D4 | read-only; workspace | none found; unreadable | none | none | runs it in more | Set to the saved mode |
//! | D5 | none | none found; unreadable | read-only; workspace | none | runs it in more | Set to the mode |
//! | D6 | none | none found; unreadable | none; full | none | runs it in more | As it runs |
//! | D7 | none | workspace, then unreadable | none | none | runs it in more | As it runs |
//! | D8 | any | read-only after P | none | P | runs it without naming the profile | Set to the mode |
//! | D9 | none | none found; unreadable | none | P | runs it under another | As it runs |
//! | E1 | none | none found; unreadable; no settings | none, started in workspace; workspace, started in full; full, started in workspace | none | same | The launch's mode |
//! | E2 | read-only; workspace | none found; read-only; workspace; full; full after P | read-only; workspace; full | unread | same | Without the profile, which it says |
//! | E3 | none; full | read-only; workspace | read-only; workspace; full | unread | same | Without the profile, which it says |
//! | E4 | none | none found | read-only; workspace; none, started in workspace; full, started in workspace | unread | same | Without the profile, which it says |
//! | E5 | none; read-only; workspace | none found; read-only; workspace | none | unread | same | Asks |
//! | E6 | none | unreadable | none; read-only; workspace; none, started in workspace; full, started in workspace | unread | same | Asks |
//! | E7 | none | none found; unreadable | read-only; workspace; full; none, started in workspace; full, started in workspace | none | no such thread | A new thread in the launch's mode |
//! | E8 | none | none found; unreadable | none | none | no such thread | A new thread in the mode |
//! | E9 | none | workspace, then unreadable | workspace; full | none | no such thread | A new thread in what was read last |
//! | E10 | read-only; workspace | unreadable | any | unread | same | Asks |
//! | E11 | full | unreadable | any | unread | same | The mode |
//! | E12 | none | unreadable | full | unread | same | The mode |
//!
//! `Asks` starts nothing until the person chooses a mode, which then leads on.
//! Every other row starts nothing before the thread has its mode. An unread
//! goal, or a message still queued, asks as well where the mode is to be set
//! under the profile, as Codex would run it before. After a change of mode a
//! running server names no profile, but still denies its paths.
//!
//! The table tells how the adapter opens a chat. A saved mode that allows more
//! than the chat opened in, as in A5, A7 and D1, is the host's to set or not
//! once it is open. What shows while the chat asks counts there as had, so that
//! it isn't set in the person's place. The host goes by what was recorded since
//! the mode was saved, and what a branch begins with tells it nothing: nobody
//! chose that for the branch. So a branch opens in no more than Codex gave it, as
//! in A5, and then gets the mode saved for it.
//!
//! Where nothing is saved and something is recorded that can't be read, a chat
//! that opens in just the mode its launch names, as in A9, says so once. So does
//! one that opens in read-only as its launch names none, as in A8. That holds in
//! every part of the table. Where nothing is found, as in A1 and A2, the mode that
//! shows is enough, and a chat that asks says why anyway.
//!
//! What no row names goes like this:
//!
//! - A mode that is none of the three, as one that never asks in the workspace:
//!   of its approval policy and its sandbox, each is the narrower of the two.
//! - A launch's mode with a profile: as a saved one, where nothing is saved.
//! - No such thread, with a profile: the new thread is in the mode, under the
//!   profile selected now. Where a path was denied before settings that can't be
//!   read, it asks, unless a mode is saved and only the person started the chat.
//! - A path denied before settings that can't be read is still denied.
//! - A project that is off: the mode is within its limits. Where a goal that isn't
//!   paused or a queued message would go on at once, the chat only reads until a
//!   mode is set, unless it has a profile.
//! - A Codex that doesn't answer what it is asked of the chat's goal before the
//!   resume: after a while as if it had refused that.
//! - A branch without a record of its own settings, as an older Codex left it, has
//!   what the chat it was made from had last.
//!
//! A launch that names a mode starts its thread without the account's profile.
//! So where nothing recorded was denied, a chat of E loses nothing by going on
//! without one that can't be read. Without a launch's mode it may have had one,
//! and asks. Where a path was denied, it asks like any other. A change to full
//! access ended that, so of a chat with `full after P` nothing is lost either: E2
//! goes on without a profile where B9 asks.

use std::{
    cmp::Reverse,
    collections::BTreeMap,
    io::{BufRead as _, BufReader, ErrorKind},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use jiff::Timestamp;
use serde_json::{Value, json};

use super::confirmed::built_in;
use super::mode_switch::{NO_MODE, UNKNOWN_PROFILE};
use super::{
    Codex, Event, Pending, SANDBOXES, Step, WORKSPACE_WRITE, beyond_limits, beyond_sandbox, chat,
    on_failure, permission_mode, permission_settings, rollout, sandbox_limit, session_notice,
    string, thread_name,
};
use crate::agent::Provider;
use crate::chat::protocol::RecordedMode;
use crate::handoff::{codex_histories, codex_history};
use crate::project_trust::CodexTrust;

/// Why the mode of a chat isn't confirmed. [`Codex::ask_for_mode`] adds what
/// that means.
const DIFFERS: &str = "Codex has this chat open with other permissions than it had.";
pub(super) const QUEUED: &str = "A message is still queued in this chat, and Codex would run it before the chat has its permission mode. To keep the paths denied that this account's permission profile denies, remove the message before you choose a mode. With the message still queued, any mode, or full access, goes on without the profile.";
const GOAL_UNREAD: &str = "Codex didn't say whether this chat has a goal, and would go on with it before the chat has its permission mode. Any mode you choose goes on without this account's permission profile, so the paths that denies are no longer denied.";
const PROFILE_UNREAD: &str = "Codex didn't say which permission profile this account selects, so this chat's isn't known. Check the account's Codex configuration. With any mode you choose here, the paths a profile denied are no longer denied.";
const WITHOUT_PROFILE: &str = "This chat goes on without the account's permission profile, so the paths that denies aren't denied here.";
const UNSAVED: &str = "Codex has nothing saved of this chat yet.";
const CHILD_NOT_RESUMED: &str = "Codex can't resume this subagent with the permissions it had";
const CHILD_DIFFERS: &str = "Codex resumed this subagent with other permissions than it had.";

/// The longest record of settings read. A turn's can quote its instructions.
const RECORD_BYTES: u64 = 16 * 1024 * 1024;

/// Where in a record its kind shows.
const KIND_BYTES: usize = 256;

/// How Codex begins each record.
const RECORD: &[u8] = br#"{"timestamp":"#;

/// How many profiles one extends in turn are looked through.
const PROFILES: usize = 8;

#[derive(Clone, Debug)]
pub(super) struct ResumeSettings {
    approval: Value,
    /// Who answers an approval, the person or Codex's own reviewer.
    reviewer: Value,
    /// As [`sandbox_of`] spells it.
    sandbox: Value,
    /// The permission profile of the person's own that is in use, or was until
    /// the mode was changed. A sandbox named in its place would open the paths
    /// it denies.
    profile: Option<String>,
    /// Whether paths are denied, as only a profile does.
    denies: bool,
    /// The paths a record says are denied, `None` for what can't be told so.
    denied: Vec<Option<PathBuf>>,
    /// Whether `profile` is in use with these as its own settings.
    in_profile: bool,
    /// Whether `profile` is only what the account selects now, and the chat
    /// never had it.
    newly: bool,
    /// Whether something told these. The rest is read-only and asks.
    known: bool,
    /// Whether Codex recorded others since that can't be read.
    unread: bool,
}

/// What the rollouts of a thread tell of its settings.
#[derive(Debug, Default)]
struct Recorded {
    /// The last that can be read.
    settings: Option<ResumeSettings>,
    /// When Codex recorded those.
    at: Option<Timestamp>,
    /// Whether later ones can't be read.
    unread: bool,
    /// Whether they are the only ones of its own that a rollout has, and no turn
    /// began since.
    alone: bool,
}

/// What thread `id` of the account at `home` was last given. `None` where
/// nothing is recorded, or the last can't be read. What a branch begins with
/// wasn't chosen for it, so only what follows counts.
pub fn recorded_mode(home: &Path, id: &str) -> Option<RecordedMode> {
    let recorded = ResumeSettings::recorded(home, id, true);
    let settings = recorded.settings.filter(|_| !recorded.unread)?;
    Some(RecordedMode {
        mode: settings
            .mode()
            .filter(|_| !settings.denies && settings.approval.is_string()),
        at: recorded
            .at
            .and_then(|at| u64::try_from(at.as_microsecond()).ok())
            .map(|at| at.div_ceil(1000)),
    })
}

/// Whether thread `id` of the account at `home` was last in full access under a
/// permission profile. Resumed where another is selected, it goes on without
/// asking, and without what that profile denies.
pub fn may_lose_denied_paths(home: &Path, id: &str) -> bool {
    ResumeSettings::recorded(home, id, false)
        .settings
        .is_some_and(|settings| settings.full() && settings.denies)
}

/// Whether none of what is recorded of thread `id` of the account at `home` was
/// written at `since` or later, in Unix milliseconds, so that it needn't be
/// read. Where that isn't certain, it may have been.
pub fn unrecorded_since(home: &Path, id: &str, since: u64) -> bool {
    let Some(since) = SystemTime::UNIX_EPOCH.checked_add(Duration::from_millis(since)) else {
        return false;
    };
    let written_before = |path: &PathBuf| {
        std::fs::metadata(path)
            .and_then(|file| file.modified())
            .is_ok_and(|written| written < since)
    };
    codex_histories(home, id)
        .is_ok_and(|rollouts| !rollouts.is_empty() && rollouts.iter().all(written_before))
}

impl ResumeSettings {
    /// What thread `id` of the account at `home` goes on with: the mode
    /// `saved` for its agent and what Codex recorded last. Which of the two is
    /// newer isn't known, so the one that allows less counts. The mode its
    /// `launch` named takes the place of the saved one where nothing is
    /// recorded, or that can't be read. With neither, it is read-only and asks.
    pub(super) fn of(home: &Path, id: &str, saved: Option<&str>, launch: Option<&str>) -> Self {
        let recorded = Self::recorded(home, id, false);
        let unread = recorded.unread;
        let named = saved.and_then(Self::named).or_else(|| {
            (unread || recorded.settings.is_none()).then(|| {
                launch
                    .and_then(Self::named)
                    .unwrap_or_else(|| Self::of_record(&Value::Null))
            })
        });
        let settings = match (recorded.settings, named) {
            (Some(recorded), Some(mut named)) => {
                if named.known {
                    named.reviewer = recorded.reviewer.clone();
                }
                // A mode tells nothing of folders, network access or profiles.
                if named.known && level(&named.sandbox) == level(&recorded.sandbox) {
                    named = Self {
                        approval: named.approval,
                        ..recorded.clone()
                    };
                }
                recorded.at_most(named)
            }
            (Some(settings), None) | (None, Some(settings)) => settings,
            (None, None) => Self::of_record(&Value::Null),
        };
        Self { unread, ..settings }
    }

    /// The settings that `mode` names.
    fn named(mode: &str) -> Option<Self> {
        permission_settings(mode).map(|(approval, sandbox)| Self::of_mode(approval, sandbox))
    }

    /// What subagent `id` of a chat is resumed with, which is never more than
    /// the chat's own settings, its `limit`. Settings that can't be read count
    /// as read-only.
    fn of_child(home: &Path, id: &str, limit: Self) -> Self {
        let recorded = Self::recorded(home, id, false);
        let unread = recorded.unread.then(|| Self::of_record(&Value::Null));
        match recorded
            .settings
            .into_iter()
            .chain(unread)
            .reduce(Self::at_most)
        {
            Some(own) => own.at_most(limit),
            None => limit,
        }
    }

    /// The approval policy and sandbox a permission mode names.
    pub(super) fn of_mode(approval: &str, sandbox: &str) -> Self {
        Self::of_policy(
            &approval.into(),
            &Value::Null,
            &json!({"type":sandbox}),
            &[],
        )
    }

    /// The same, but no more than a mode, which doesn't tell who answers an
    /// approval.
    pub(super) fn within(self, approval: &str, sandbox: &str) -> Self {
        let mut mode = Self::of_mode(approval, sandbox);
        mode.reviewer = self.reviewer.clone();
        self.at_most(mode)
    }

    /// The same within the limits of `trust`, those of a project that is off.
    pub(super) fn held_to(mut self, trust: &CodexTrust) -> Self {
        let (_, sandbox) = SANDBOXES[level(&self.sandbox)];
        let sandbox = json!(sandbox);
        let mut limits = beyond_limits(trust, &self.approval, &sandbox);
        if let Some(approval) = limits.remove("approvalPolicy") {
            self.approval = approval;
        }
        if beyond_sandbox(trust, &sandbox)
            && let Some(limit) = sandbox_limit(trust)
        {
            let limit = json!({"type":limit});
            let limit = Self::of_policy(&self.approval, &self.reviewer, &limit, &[]);
            self = self.at_most(limit);
        }
        // What a profile in use lets be written is the profile's to say.
        if level(&self.sandbox) == 1 && !self.in_profile {
            let limits = trust.settings.get(WORKSPACE_WRITE);
            for (key, value) in limits.and_then(Value::as_object).into_iter().flatten() {
                self.sandbox[key.as_str()] = value.clone();
            }
            // Network access and temporary folders can have come from the project
            // while it was on.
            for (setting, on) in trust.saved.iter().flat_map(|saved| &saved.workspace) {
                let key = match *setting {
                    "networkAccess" => "network_access",
                    "excludeTmpdirEnvVar" => "exclude_tmpdir_env_var",
                    "excludeSlashTmp" => "exclude_slash_tmp",
                    _ => continue,
                };
                self.sandbox[key] = json!(on);
            }
        }
        self
    }

    /// Whether they name a permission profile, which a sandbox can't stand for.
    pub(super) fn names_profile(&self) -> bool {
        self.denies
    }

    /// The same, but only reading.
    pub(super) fn only_reading(mut self) -> Self {
        self.sandbox = json!({"type":"read-only"});
        self
    }

    /// The same under no profile, so that a request names all that is left.
    fn bare(self) -> Self {
        Self {
            profile: None,
            denies: false,
            denied: Vec::new(),
            in_profile: false,
            newly: false,
            ..self
        }
    }

    /// The same under the profile of the person's own that `id` names, or under
    /// one whose name isn't known. These are its own settings where it is
    /// `in_use`.
    pub(super) fn under(mut self, id: &Value, in_use: bool) -> Self {
        self.profile = own(id);
        self.denies = true;
        if self.profile.is_none() {
            self.denied.push(None);
        }
        self.in_profile = in_use && self.profile.is_some();
        self
    }

    /// The narrower of the two, with only the folders and network access that
    /// both have. What either denies stays denied, the person answers where
    /// they do in either, and they are known only where both are.
    pub(super) fn at_most(mut self, other: Self) -> Self {
        if other.reviewer == "user" {
            self.reviewer = other.reviewer;
        }
        if rank(&other.approval) < rank(&self.approval) {
            self.approval = other.approval;
        }
        let same_profile = self.in_profile && other.in_profile && self.profile == other.profile;
        if !same_profile && level(&other.sandbox) <= level(&self.sandbox) {
            self.in_profile = false;
            self.sandbox = common(&self.sandbox, other.sandbox);
        }
        self.known &= other.known;
        self.unread |= other.unread;
        self.denies |= other.denies;
        self.denied.extend(other.denied);
        self.profile = self.profile.or(other.profile);
        self
    }

    /// The same under the profile of the person's own that the configuration
    /// `selected`, or why that can't be told to be the one they had. Full access
    /// ends what a profile denies, so it needs none.
    fn of_profile(self, selected: Option<Option<&str>>) -> Result<Self, String> {
        if level(&self.sandbox) == 2 && !self.denies {
            return Ok(self);
        }
        let selected = selected.ok_or(PROFILE_UNREAD)?;
        let had = self.profile.as_deref();
        let ended = self.full() && !self.in_profile;
        if self.denies && (ended || had.is_none() || had != selected) {
            let had = had.map_or("a permission profile".into(), |id| {
                format!("the permission profile “{id}”")
            });
            return Err(format!(
                "This chat ran under {had}, and the account's Codex configuration doesn't tell that this is still the one to use. With any mode you choose here, the paths it denied are no longer denied, but for those that the profile selected now denies."
            ));
        }
        Ok(match selected {
            Some(id) if !self.denies => Self {
                newly: true,
                ..self.under(&id.into(), false)
            },
            _ => self,
        })
    }

    /// Whether these are full access, where nothing asks or is denied.
    fn full(&self) -> bool {
        self.approval == "never" && level(&self.sandbox) == 2
    }

    /// Whether the mode was changed from the profile's own. A resume can't name
    /// both, so the mode is set once the thread is under the profile.
    fn moved(&self) -> bool {
        self.profile.is_some() && !self.in_profile
    }

    /// What a resume can name of these.
    pub(super) fn nameable(self) -> Self {
        if self.moved() { self.bare() } else { self }
    }

    /// The permission mode these make. A granular approval policy has none, and
    /// counts as asking.
    fn mode(&self) -> Option<String> {
        let approval = json!(self.approval.as_str().unwrap_or("on-request"));
        let (_, sandbox) = SANDBOXES[level(&self.sandbox)];
        permission_mode(&approval, &json!({"type":sandbox}))
    }

    /// Asks as [`on_failure`] tells where these have that policy, and gives the
    /// mode they made with it.
    pub(super) fn leave_on_failure(&mut self) -> Option<String> {
        let mode = self.mode();
        on_failure::leave(&mut self.approval, &mut self.reviewer)
            .then_some(mode)
            .flatten()
    }

    /// The settings of thread `id` that Codex recorded last, over all of its
    /// rollouts. Where they don't tell which are the last, as one can't be read
    /// or names no time, the narrowest of them count. A search that fails finds
    /// none.
    ///
    /// As a chat is reverted, Codex begins a rollout with the settings the chat
    /// had earlier, and right after come those it has now. Where it ended between
    /// the two, the rollout before still tells the latter.
    ///
    /// Of a branch, only what was recorded `since_branched` can be asked for.
    fn recorded(home: &Path, id: &str, since_branched: bool) -> Recorded {
        let rollouts = codex_histories(home, id).unwrap_or_default();
        let mut found: Vec<_> = rollouts
            .iter()
            .map(|path| Self::recorded_in(path, id, since_branched))
            .collect();
        let unread = found.iter().any(|one| one.unread);
        found.retain(|one| one.settings.is_some());
        // The newest first, and before it any that may be newer still.
        found.sort_by_key(|one| (one.at.is_some(), Reverse(one.at)));
        if !unread && found.iter().all(|one| one.at.is_some()) {
            let mut count = 0;
            for same_time in found.chunk_by(|one, other| one.at == other.at) {
                count += same_time.len();
                if !same_time.iter().all(|one| one.alone) {
                    break;
                }
            }
            found.truncate(count);
        }
        let narrower = |last: Recorded, before: Recorded| {
            let (Some(settings), Some(less)) = (&last.settings, before.settings) else {
                return last;
            };
            let both = settings.clone().at_most(less);
            let allows = |one: &Self| (one.approval.clone(), level(&one.sandbox), one.denies);
            Recorded {
                // What makes them narrower isn't newer than it is.
                at: if allows(&both) == allows(settings) {
                    last.at
                } else {
                    before.at
                },
                settings: Some(both),
                ..last
            }
        };
        Recorded {
            unread,
            ..found.into_iter().reduce(narrower).unwrap_or_default()
        }
    }

    /// The same of the rollout at `path`: the last change of settings, or else
    /// the last turn's, whose record can be older than a change made during it.
    /// Where the newest may not be what the thread had, the narrower of it and
    /// the one before counts.
    ///
    /// A branch's rollout begins with what Codex copied, and then has the
    /// settings the branch was made with, the first under its own ID. The copies
    /// carry the time they were made at, so only the order tells what was
    /// recorded `since_branched`.
    fn recorded_in(path: &Path, id: &str, since_branched: bool) -> Recorded {
        let nothing = || Recorded {
            unread: true,
            ..Recorded::default()
        };
        let Ok((file, _)) = rollout::open(path) else {
            return nothing();
        };
        let Ok(history) = codex_history(path, &file) else {
            return nothing();
        };
        let mut reader = BufReader::with_capacity(256 * 1024, history);
        let mut line = Vec::new();
        let (mut changed, mut turned) = (Recorded::default(), Recorded::default());
        // A turn that began since the last change that can be read.
        let mut turned_since = false;
        // How many changes may be its own.
        let mut changes = 0;
        // After a change of mode Codex names no profile, but still records the
        // paths the last one denied.
        let mut profile = None;
        // The threads this one was branched from, whose history it begins with.
        let mut branched_from = Vec::new();
        // Whether what is read is still what a branch begins with, once its first
        // record told that it is one, and whether that was left out.
        let mut begins = None;
        let mut left_out = false;
        loop {
            line.clear();
            // A compressed one that breaks off ends with an error instead.
            match reader.fill_buf().map(<[u8]>::is_empty) {
                Ok(true) => break,
                Ok(false) => {}
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(_) => {
                    changed.unread = true;
                    break;
                }
            }
            let Ok((_, whole)) = rollout::read_record(&mut reader, RECORD_BYTES, &mut line) else {
                changed.unread = true;
                break;
            };
            let record = last_record(&line);
            let head = String::from_utf8_lossy(&record[..record.len().min(KIND_BYTES)]);
            let change = head.contains("\"thread_settings_applied\"");
            let turn = head.contains("\"turn_context\"");
            if !change && !turn && head.contains("\"session_meta\"") {
                // Its own is first, and then come copies of theirs.
                if let Ok(record) = serde_json::from_slice::<Value>(record)
                    && record["type"] == "session_meta"
                {
                    let payload = &record["payload"];
                    if begins.is_none() {
                        begins = Some(since_branched && payload["forked_from_id"].is_string());
                    }
                    let named = [&payload["id"], &payload["forked_from_id"]];
                    branched_from.extend(
                        named
                            .into_iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned),
                    );
                }
                continue;
            }
            if !change && !turn {
                continue;
            }
            let Ok(record) = serde_json::from_slice::<Value>(record) else {
                // The last one can have been cut off as Codex ended. The one
                // before it is the last that is whole. One too long to read
                // isn't cut off.
                if !whole || line.ends_with(b"\n") {
                    let kind = if turn { &mut turned } else { &mut changed };
                    kind.unread = true;
                }
                continue;
            };
            let payload = &record["payload"];
            let thread = payload["thread_id"].as_str();
            let own = thread == Some(id);
            if begins == Some(true) {
                if change && own {
                    // What couldn't be read before it was copied too.
                    (changed.unread, turned.unread) = (false, false);
                    changes += 1;
                    begins = Some(false);
                    left_out = true;
                }
                continue;
            }
            // Another thread's, unless this one was branched from it since.
            if change && !own && thread.is_some() && (left_out || changed.settings.is_some()) {
                continue;
            }
            let mut applied = Self::of_record(if turn {
                payload
            } else {
                &payload["thread_settings"]
            });
            // One that tells no sandbox says no more than what is denied.
            let vague = !applied.known;
            if vague && !applied.denies {
                let kind = if turn { &mut turned } else { &mut changed };
                kind.unread = true;
                continue;
            }
            if applied.denies {
                applied.profile = applied.profile.or(profile.take());
            }
            profile.clone_from(&applied.profile);
            let time = record["timestamp"].as_str();
            let at = time.and_then(|time| time.parse().ok());
            if turn {
                turned = Recorded {
                    settings: Some(applied),
                    at,
                    unread: vague,
                    alone: false,
                };
                turned_since = true;
                continue;
            }
            // One of a thread this one was branched from counts until it has its
            // own. One that names neither may be of either. And a profile is
            // also named on the way to a mode, which may not have been reached.
            let ours = own || thread.is_some_and(|id| branched_from.iter().any(|from| from == id));
            let sure = ours && !applied.in_profile;
            let last = changed.settings.as_ref().or(turned.settings.as_ref());
            let before = last
                .filter(|before| !ours || applied.in_profile && !before.in_profile)
                .cloned();
            let settings = Some(before.into_iter().fold(applied, Self::at_most));
            changes += usize::from(own || thread.is_none());
            turned_since = false;
            if own || changed.settings.is_some() {
                changed = Recorded {
                    settings,
                    at,
                    unread: vague || changed.unread && !sure,
                    alone: false,
                };
            } else {
                turned = Recorded {
                    settings,
                    at,
                    unread: vague || turned.unread && !sure,
                    alone: false,
                };
                changed.unread &= !sure;
            }
        }
        let alone = changes == 1 && !turned_since;
        if changed.settings.is_none() {
            turned.unread |= changed.unread;
            return Recorded { alone, ..turned };
        }
        // A turn after a change that can't be read tells of it.
        if changed.unread
            && turned_since
            && let Some(turned) = turned.settings
        {
            changed.settings = changed.settings.map(|settings| settings.at_most(turned));
        }
        Recorded { alone, ..changed }
    }

    /// Settings as a rollout records them. Read-only and asking for what it
    /// doesn't tell.
    fn of_record(settings: &Value) -> Self {
        let profile = &settings["permission_profile"];
        // An older Codex recorded a sandbox policy alone.
        let policy = if profile.is_object() {
            policy_of_profile(profile)
        } else {
            settings["sandbox_policy"].clone()
        };
        let own_folders: Vec<_> = std::iter::once(&settings["cwd"])
            .chain(list(&settings["workspace_roots"]))
            .chain(list(&settings["runtime_workspace_roots"]))
            .collect();
        let mut recorded = Self::of_policy(
            &settings["approval_policy"],
            &settings["approvals_reviewer"],
            &policy,
            &own_folders,
        );
        if !matches!(
            recorded.approval.as_str(),
            None | Some("untrusted" | "on-request" | "never")
        ) {
            // One Codex no longer has. Its own reviewer never answered under it.
            recorded.approval = "on-request".into();
            recorded.reviewer = "user".into();
        }
        recorded.profile = own(&settings["active_permission_profile"]["id"]);
        // A sandbox reads everything, and has no other access than these two.
        let entries = || list(&profile["file_system"]["entries"]);
        recorded.in_profile = recorded.profile.is_some();
        recorded.denies = recorded.in_profile
            || entries().any(|entry| entry["access"] != "read" && entry["access"] != "write")
            || entries().next().is_some()
                && !entries().any(|entry| entry["path"]["value"]["kind"] == "root");
        if recorded.denies {
            recorded.denied = denied_by(profile, &settings["cwd"]);
        }
        recorded
    }

    /// Settings as Codex tells them, for a thread that may write its `own`
    /// folders anyway.
    pub(super) fn of_policy(
        approval: &Value,
        reviewer: &Value,
        policy: &Value,
        own: &[&Value],
    ) -> Self {
        let sandbox = sandbox_of(policy, own);
        Self {
            approval: if approval.is_string() || approval["granular"].is_object() {
                approval.clone()
            } else {
                "on-request".into()
            },
            reviewer: match reviewer.as_str() {
                Some("auto_review" | "guardian_subagent") => reviewer.clone(),
                _ => "user".into(),
            },
            known: sandbox.is_some(),
            sandbox: sandbox.unwrap_or_else(|| json!({"type":"read-only"})),
            profile: None,
            denies: false,
            denied: Vec::new(),
            in_profile: false,
            newly: false,
            unread: false,
        }
    }

    /// Names these in the parameters that resume or start a thread.
    pub(super) fn name_in(&self, params: &mut Value) {
        params["approvalPolicy"] = self.approval.clone();
        params["approvalsReviewer"] = self.reviewer.clone();
        if self.denies {
            params["permissions"] = json!(self.profile);
            params
                .as_object_mut()
                .map(|params| params.remove("sandbox"));
            return;
        }
        params["sandbox"] = self.sandbox["type"].clone();
        if level(&self.sandbox) == 1 {
            let mut access = self.sandbox.clone();
            access.as_object_mut().map(|access| access.remove("type"));
            params["config"][WORKSPACE_WRITE] = access;
        }
    }

    /// Whether Codex's `answer` to a resume names the profile of these.
    fn under_profile(&self, answer: &Value) -> bool {
        self.profile.is_none() || own(&answer["activePermissionProfile"]["id"]) == self.profile
    }

    /// Whether Codex's `answer` to a resume has just these. Every Codex tells
    /// its approval policy and sandbox there.
    fn same_as(&self, answer: &Value) -> bool {
        let sandbox = &answer["sandbox"];
        let given = Self::of_answer(answer);
        if !answer["approvalPolicy"].is_null()
            && (given.approval != self.approval
                || given.reviewer != self.reviewer && self.approval != "never")
        {
            return false;
        }
        // What a profile in use lets be written is the profile's to say. And
        // read-only with network access is never asked for.
        sandbox.is_null()
            || self.in_profile && self.under_profile(answer)
            || given.known
                && given.sandbox == self.sandbox
                && (level(&self.sandbox) != 0 || sandbox["networkAccess"] != true)
    }

    /// Settings as Codex's `answer` to a resume tells them.
    fn of_answer(answer: &Value) -> Self {
        Self::of_policy(
            &answer["approvalPolicy"],
            &answer["approvalsReviewer"],
            &answer["sandbox"],
            &[],
        )
    }

    /// Whether no approval goes to Codex's own reviewer in `answer` that the
    /// person answers here. A change of mode wouldn't change that.
    fn reviewed_as(&self, answer: &Value) -> bool {
        let given = Self::of_answer(answer).reviewer;
        given == "user" || given == self.reviewer || self.approval == "never"
    }

    /// Whether Codex's `answer` allows no more than these.
    fn allows(&self, answer: &Value) -> bool {
        let given = Self::of_answer(answer);
        let network = level(&self.sandbox) == 2 || self.sandbox["network_access"] == true;
        given.known
            && self.reviewed_as(answer)
            && !answer["approvalPolicy"].is_null()
            && (given.approval == self.approval || rank(&given.approval) < rank(&self.approval))
            && level(&given.sandbox) <= level(&self.sandbox)
            && common(&self.sandbox, given.sandbox.clone()) == given.sandbox
            && (network || answer["sandbox"]["networkAccess"] != true)
    }
}

impl Codex {
    /// Takes the profile the configuration selects for the one the chat had,
    /// where Codex recorded only the paths that denied, as it does of a chat
    /// that began in another mode than the profile's own, and this one denies
    /// all of them.
    pub(super) fn find_profile(&mut self, config: &Value) {
        if let Some(settings) = &mut self.opening
            && settings.denies
            && settings.profile.is_none()
            && let Some(Some(id)) = self.confirmed_policy.selected()
            && denies_all(config, id, &self.cwd, &settings.denied)
        {
            settings.profile = Some(id.to_owned());
        }
    }

    /// Finds the settings of the thread to resume, unless they are given.
    pub(super) fn find_settings(&mut self) {
        if let Some(thread) = &self.thread
            && self.restore.is_none()
            && self.opening.is_none()
        {
            let settings = ResumeSettings::of(
                &self.expected_home,
                thread,
                self.awaited_mode.as_deref(),
                self.launch_mode.as_deref(),
            );
            let settings = self.within_limits(settings);
            let mode_of = |mode: &Option<String>| {
                let settings = mode.as_deref().and_then(ResumeSettings::named)?;
                settings.mode()
            };
            let launch = mode_of(&self.launch_mode).or_else(|| {
                // What names no mode is read-only.
                ResumeSettings::of_record(&Value::Null).mode()
            });
            self.launch_counts = launch.filter(|launch| {
                settings.unread
                    && !settings.denies
                    && mode_of(&self.awaited_mode).is_none()
                    && settings.mode().as_ref() == Some(launch)
            });
            self.opening = Some(settings);
        }
    }

    /// Says once that the chat is in the mode its launch named, or in read-only
    /// where that named none, as what Codex recorded can't be read. A chat that
    /// asks for a mode, or runs in another, tells that itself. The row keeps its
    /// ID, so that opening the chat again adds no second one.
    pub(super) fn tell_launch_counts(&mut self, step: &mut Step) {
        if !self.ready || self.switch.is_some() || self.mode_settles() {
            return;
        }
        let Some(launch) = self.launch_counts.take() else {
            return;
        };
        if self.unconfirmed.is_some() || self.permission_mode.as_ref() != Some(&launch) {
            return;
        }
        let mode = chat::permission_mode::label(Provider::Codex, &launch);
        let named = self.launch_mode.as_deref().and_then(ResumeSettings::named);
        let as_started = if named.is_some() {
            ", as it was started"
        } else {
            ""
        };
        let mut notice = session_notice(format!(
            "Codex's saved settings for this chat couldn't be read, so it opened with {mode}{as_started}. If you had chosen another, choose it again."
        ));
        if let Event::Item(item) = &mut notice {
            item.id = "codex-launch-mode".into();
        }
        step.events.push(notice);
    }

    /// `settings` within the limits of the chat's project where that is off. The
    /// person can choose a mode that allows more.
    pub(super) fn within_limits(&self, settings: ResumeSettings) -> ResumeSettings {
        match &self.trust {
            Some(trust) if !self.chose_permissions => settings.held_to(trust),
            _ => settings,
        }
    }

    /// Whether what the thread goes on with by itself is in its mode before
    /// that is confirmed: in full access, with nothing denied.
    pub(super) fn needs_no_pause(&mut self) -> bool {
        self.find_settings();
        self.opening
            .as_ref()
            .is_some_and(|settings| settings.full() && !settings.denies)
    }

    /// Goes on opening the thread, now that the configuration told whether it
    /// is resumed under a permission profile.
    pub(super) fn open_with_config(&mut self, step: &mut Step) -> Result<(), String> {
        let Some(settings) = self.opening.clone() else {
            return Ok(());
        };
        // A server that was kept has the thread as it last was.
        if self.retained_identity.is_none() {
            let settings = match settings.of_profile(self.confirmed_policy.selected()) {
                Ok(settings) => settings,
                Err(why) => return self.without_profile(&why, step),
            };
            // Codex begins a turn for a goal or a queued message in the
            // profile's own mode, before another is set.
            let begins_first =
                settings.moved() && level(&settings.sandbox) < 2 && self.thread.is_some();
            self.opening = Some(settings);
            if begins_first {
                return if self.goals.unread {
                    self.without_profile(GOAL_UNREAD, step)
                } else {
                    self.list_left_queue(step)
                };
            }
        }
        self.attach(None, step)
    }

    /// Goes on where the thread can't be opened under its profile, for the
    /// reason `why`. A chat in full access, one that never had the profile and
    /// one whose mode the person has just chosen open without it. So does one
    /// that an agent started in a mode, and that is known to have been denied
    /// nothing. Another would lose what the profile denies, so it asks.
    pub(super) fn without_profile(&mut self, why: &str, step: &mut Step) -> Result<(), String> {
        let settings = self.opening.clone();
        let launched = self.by_agent && self.launch_mode.is_some();
        let Some(settings) = settings.filter(|settings| {
            self.unloaded
                || settings.full()
                || settings.newly
                || launched && settings.known && !settings.unread && !settings.denies
        }) else {
            return self.read_unloaded(why, step);
        };
        let notice = if settings.denies {
            WITHOUT_PROFILE
        } else {
            UNKNOWN_PROFILE
        };
        step.events.push(session_notice(notice.into()));
        self.opening = Some(settings.bare());
        self.attach(None, step)
    }

    /// Goes on opening the chat where Codex didn't open its thread, but gave
    /// `error`, which can tell that it has `nothing` of the thread. A new one
    /// takes its place then, also where Codex still shows the old one.
    pub(super) fn open_after(
        &mut self,
        error: &Value,
        nothing: bool,
        step: &mut Step,
    ) -> Result<(), String> {
        if nothing && self.unloaded {
            // Its mode was just chosen, and a new thread takes that.
            self.materialized = false;
            self.thread = None;
            return self.attach(None, step);
        }
        if nothing {
            return self.show_unsaved(step);
        }
        let why = unopened(error);
        let denies = self
            .opening
            .as_ref()
            .is_some_and(|settings| settings.denies);
        if denies {
            self.without_profile(&why, step)
        } else {
            self.read_unloaded(&why, step)
        }
    }

    /// Asks for the thread without loading it, as `why` keeps its mode from
    /// being confirmed.
    pub(super) fn read_unloaded(&mut self, why: &str, step: &mut Step) -> Result<(), String> {
        self.ask_for_mode(why);
        let params = json!({"threadId":self.thread,"includeTurns":false});
        self.call(step, "thread/read", params, Pending::Unloaded)
    }

    /// Opens a chat of which Codex has nothing, as it was never used. It goes on
    /// in the mode it was to be resumed in, where one is known or an agent
    /// started it. The first thing to begin in it, or a choice of mode, starts
    /// it with a new thread, whose other ID the chat can take only once it is
    /// open.
    pub(super) fn show_unsaved(&mut self, step: &mut Step) -> Result<(), String> {
        let saved = self.awaited_mode.is_some();
        // Without a mode saved or named, what can't be read may have been any.
        self.opening = self
            .opening
            .take()
            .filter(|settings| settings.known || saved || self.by_agent);
        self.unconfirmed = None;
        // What was denied before may still be. An agent's mode counts as saved
        // without anyone having chosen it.
        let denied = |settings: &ResumeSettings| {
            settings.unread && settings.denies && (self.by_agent || !saved)
        };
        if self.opening.as_ref().is_none_or(denied) {
            self.ask_for_mode(UNSAVED);
        }
        self.materialized = false;
        step.events.push(Event::OpeningHistoryComplete);
        self.show_unloaded(&json!({"thread":{"id":self.thread}}), step)
    }

    /// Opens the chat on what is saved of its thread, which `result` tells of.
    pub(super) fn show_unloaded(&mut self, result: &Value, step: &mut Step) -> Result<(), String> {
        let thread = &result["thread"];
        let id = string(thread, "id")?;
        if self.thread.as_deref() != Some(id) {
            return Err("Codex read a different thread".into());
        }
        if !self.materialized {
            self.thread = None;
        }
        self.unloaded = true;
        self.attached = true;
        self.direct_input = true;
        // The mode chosen for it is still to be had, and nothing runs yet. What
        // begins in one that needn't ask has the mode shown.
        let asks = self.unconfirmed.is_some();
        let awaited = self.awaited_mode.as_deref().filter(|_| asks);
        let settings = self.opening.take();
        let shown = awaited.and_then(ResumeSettings::named).or(settings);
        let mode = shown.and_then(|settings| settings.mode());
        self.report_permission_mode(mode, step);
        step.events.push(Event::Session {
            id: id.into(),
            title: thread_name(&thread["name"]),
        });
        self.drop_startup_stop_quietly();
        step.events.push(Event::Status {
            busy: false,
            detail: "Connected to Codex".into(),
        });
        self.tell_unconfirmed(step);
        if !self.history_loading {
            self.history(step, None)?;
        }
        self.finish_setup(step);
        Ok(())
    }

    /// Loads the thread a chat only showed, with the mode the person chose.
    pub(super) fn load_with(
        &mut self,
        settings: ResumeSettings,
        step: &mut Step,
    ) -> Result<(), String> {
        if self.opening.is_some() {
            return Err("This chat is still opening. Choose the mode again in a moment.".into());
        }
        self.attached = false;
        self.ready = false;
        self.disconnected = false;
        step.events.push(Event::Ready(false));
        self.opening = Some(settings);
        if self.thread.is_none() {
            return self.attach_thread(step);
        }
        self.read_left_goal(step)
    }

    /// Starts the thread of a chat that was never used, once something in
    /// `step` is to begin in it. That is kept back until the thread is there.
    pub(super) fn load_for_work(&mut self, step: &mut Step) {
        if !self.unloaded || self.unconfirmed.is_some() || self.switch.is_some() {
            return;
        }
        let mode = self.permission_mode.clone().unwrap_or_default();
        let Some(settings) = ResumeSettings::named(&mode) else {
            return;
        };
        self.switch_mode(mode, step);
        if let Err(why) = self.load_with(settings, step) {
            self.ask_for_mode(&why);
            self.end_switch(NO_MODE, step);
        }
    }

    /// Goes back to showing a chat that was never used, whose thread Codex didn't
    /// start, but gave `error`. What was to begin in it is refused. The chat
    /// stays in the mode it was to start in, and asks for another only where
    /// Codex refused that.
    pub(super) fn start_refused(&mut self, error: &Value, step: &mut Step) {
        let why = unopened(error);
        let mode = self.opening.take().and_then(|settings| settings.mode());
        if mode != self.permission_mode {
            self.report_permission_mode(mode, step);
        }
        let refused = refuses_settings(error);
        if refused {
            self.ask_for_mode(&why);
        } else {
            // The mode stands, and the next message tries again in it.
            self.unconfirmed = None;
        }
        if self.switch.is_some() {
            self.end_switch(if refused { NO_MODE } else { &why }, step);
        } else if refused {
            self.tell_unconfirmed(step);
        } else {
            step.events.push(Event::Error {
                message: why,
                fatal: false,
            });
        }
        self.attached = true;
        self.finish_setup(step);
    }

    /// The mode to show of the thread Codex opened with `answer`, which was
    /// `asked` for with these settings. What shows counts as had, so none does
    /// while the thread's own is still `to_set`. Where the person has to choose,
    /// the one saved for the chat does, or else its own: it would be given again
    /// otherwise, and that would count as their choice.
    pub(super) fn mode_opened_in(
        &self,
        asked: Option<&ResumeSettings>,
        answer: &Value,
        to_set: bool,
    ) -> Option<String> {
        if self.unconfirmed.is_none() {
            return permission_mode(&answer["approvalPolicy"], &answer["sandbox"]);
        }
        if to_set {
            return None;
        }
        let saved = self.awaited_mode.as_deref();
        let saved = saved.and_then(ResumeSettings::named);
        saved.as_ref().or(asked).and_then(ResumeSettings::mode)
    }

    /// Compares the `settings` the thread was resumed with to Codex's `answer`.
    /// Where it has others, nothing starts until its mode is confirmed. Gives
    /// the mode to set where that brings back all of what it had.
    pub(super) fn check_settings(
        &mut self,
        settings: &ResumeSettings,
        answer: &Value,
        step: &mut Step,
    ) -> Option<String> {
        self.unloaded = false;
        self.unconfirmed = None;
        // One that a running server had loaded keeps its settings, and names no
        // profile after a change of mode.
        let loaded = self.terminals.joined_server || self.retained_identity.is_some();
        let under = settings.under_profile(answer);
        // What it has beyond its project's limits is set next, and asks nothing.
        let held = loaded.then(|| self.once_held(answer));
        let has = held.as_ref().unwrap_or(answer);
        // In a running server a narrower mode is a choice made there.
        if (under || loaded) && settings.same_as(has)
            || loaded && (!settings.known || settings.allows(has))
        {
            return None;
        }
        self.ask_for_mode(DIFFERS);
        if settings.denies && !under && settings.full() {
            step.events.push(session_notice(WITHOUT_PROFILE.into()));
        }
        // The mode alone names neither the profile, who answers an approval nor
        // a temporary folder that isn't to be written. A running server keeps
        // what the profile denied until full access.
        let kept = loaded
            && own(&answer["activePermissionProfile"]["id"]).is_none()
            && level(&ResumeSettings::of_answer(answer).sandbox) < 2;
        let named = (under || kept)
            && settings.reviewed_as(answer)
            && settings.sandbox["exclude_tmpdir_env_var"] != true
            && settings.sandbox["exclude_slash_tmp"] != true;
        settings
            .mode()
            .filter(|_| self.direct_input && (named || settings.full()))
    }

    /// The permissions in Codex's `answer` as they are once the thread is held to
    /// its project's limits.
    fn once_held(&self, answer: &Value) -> Value {
        let mut held = json!({
            "approvalPolicy": answer["approvalPolicy"],
            "approvalsReviewer": answer["approvalsReviewer"],
            "sandbox": answer["sandbox"],
            "activePermissionProfile": answer["activePermissionProfile"],
        });
        if !self.chose_permissions {
            let mut limits = self.looser_than_limits(answer, true);
            if let Some(approval) = limits.remove("approvalPolicy") {
                held["approvalPolicy"] = approval;
            }
            if let Some(sandbox) = limits.remove("sandboxPolicy") {
                held["sandbox"] = sandbox;
            }
        }
        held
    }

    /// Lets nothing start until the thread's mode is confirmed, because of
    /// `why`.
    fn ask_for_mode(&mut self, why: &str) {
        self.unconfirmed = Some(why.into());
    }

    /// Tells the person why, unless the mode is on its way. One that shows is to
    /// be chosen again.
    pub(super) fn tell_unconfirmed(&self, step: &mut Step) {
        let mode = if self.permission_mode.is_some() {
            "its permission mode again"
        } else {
            "a permission mode"
        };
        let why = self.unconfirmed.as_ref().filter(|_| self.switch.is_none());
        step.events.extend(why.map(|why| {
            session_notice(format!(
                "{why} Nothing starts in this chat until you choose {mode}."
            ))
        }));
    }

    /// What to resume subagent `id` with, which has no more than `limit`, or
    /// why it isn't resumed: its mode is confirmed only where a resume can name
    /// all of it. One that isn't `loaded` also waits for the chat's mode.
    pub(super) fn child_settings(
        &self,
        id: &str,
        limit: ResumeSettings,
        loaded: bool,
    ) -> Result<ResumeSettings, &'static str> {
        let settings = ResumeSettings::of_child(&self.expected_home, id, limit);
        let mut settings = self.within_limits(settings);
        if settings.denies {
            let selected = self.confirmed_policy.profile_to_name().flatten();
            settings = settings
                .of_profile(Some(selected))
                .map_err(|_| CHILD_NOT_RESUMED)?;
        }
        // While the chat's mode is on its way, the limit is no more than that.
        let waits = !loaded && self.unconfirmed.is_some() && self.switch.is_none();
        if waits || settings.moved() {
            return Err(CHILD_NOT_RESUMED);
        }
        Ok(settings)
    }

    /// Says so where subagent `id` came back with other settings than named.
    pub(super) fn check_child(&mut self, id: &str, answer: &Value, step: &mut Step) {
        let child = self.children.get_mut(id);
        let settings = child.and_then(|child| child.opening.take());
        if settings
            .is_some_and(|settings| !settings.under_profile(answer) || !settings.same_as(answer))
        {
            let notice = session_notice(CHILD_DIFFERS.into());
            step.events.extend(chat::child_events(id, vec![notice]));
        }
    }
}

/// The mode that allows no more than either of two, or the one there is.
pub(super) fn narrower(one: Option<&str>, other: Option<&str>) -> Option<String> {
    [one, other]
        .into_iter()
        .flatten()
        .filter_map(ResumeSettings::named)
        .reduce(ResumeSettings::at_most)
        .and_then(|settings| settings.mode())
}

/// Why Codex didn't open a thread, but gave `error`.
fn unopened(error: &Value) -> String {
    let reason = error["message"].as_str().unwrap_or_default();
    let reason = reason.trim_end().trim_end_matches('.');
    format!("Codex didn't open this chat: {reason}.")
}

/// Whether Codex refused to resume a thread because of its permission settings,
/// which an account's managed settings can rule out, or their profile.
pub(super) fn refuses_settings(error: &Value) -> bool {
    let message = error["message"].as_str().unwrap_or_default();
    error["data"]["reason"].is_null()
        && (message.contains("requirements") || message.contains("permission"))
}

/// Whether Codex refused what it was asked of a thread because nothing of that
/// is saved. One that was archived has its own error.
pub(super) fn has_no_record(error: &Value) -> bool {
    let message = error["message"].as_str().unwrap_or_default();
    ["no rollout found", "thread not loaded", "thread not found"]
        .iter()
        .any(|missing| message.starts_with(missing))
}

/// Whether Codex didn't list the queue of a thread because nothing of that is
/// saved, which it tells inside another error.
pub(super) fn queue_has_no_record(error: &Value) -> bool {
    let message = error["message"].as_str().unwrap_or_default();
    has_no_record(error) || message.contains("no rollout found")
}

/// The last record in `line`. Codex can have gone on after one that was cut off
/// before its end.
fn last_record(line: &[u8]) -> &[u8] {
    memchr::memmem::find_iter(line, RECORD)
        .last()
        .filter(|at| *at > 0)
        .map(|at| &line[at..])
        .filter(|record| serde_json::from_slice::<serde::de::IgnoredAny>(record).is_ok())
        .unwrap_or(line)
}

/// The paths a permission profile denies as a rollout records it, for a thread
/// in `cwd`. What isn't a path is `None`, and so is all that it leaves out.
fn denied_by(profile: &Value, cwd: &Value) -> Vec<Option<PathBuf>> {
    let entries = || list(&profile["file_system"]["entries"]);
    let mut denied: Vec<_> = entries()
        .filter(|entry| entry["access"] != "read" && entry["access"] != "write")
        .map(|entry| {
            let path = &entry["path"];
            let special = &path["value"];
            match path["type"].as_str()? {
                "path" => path["path"].as_str().map(PathBuf::from),
                "special" if special["kind"] == "project_roots" => {
                    let folder = Path::new(cwd.as_str()?);
                    Some(folder.join(special["subpath"].as_str().unwrap_or_default()))
                }
                _ => None,
            }
        })
        .collect();
    if !entries().any(|entry| entry["path"]["value"]["kind"] == "root") {
        denied.push(None);
    }
    denied
}

/// Whether the profile `id` of `config`, with those it extends, denies each of
/// the paths `denied` to a thread in `cwd`.
fn denies_all(config: &Value, id: &str, cwd: &Path, denied: &[Option<PathBuf>]) -> bool {
    let at = |key: &str| match key.strip_prefix("~/") {
        Some(rest) => std::env::home_dir().map(|home| home.join(rest)),
        None if [":project_roots", ":workspace_roots"].contains(&key) => Some(cwd.to_owned()),
        None => Some(PathBuf::from(key)),
    };
    let denies = |access: &Value| access == "deny" || access == "none";
    let mut paths = BTreeMap::<PathBuf, bool>::new();
    let mut next = Some(id);
    for _ in 0..PROFILES {
        let Some(id) = next.take() else { break };
        let profile = &config["permissions"][id];
        for (key, access) in profile["filesystem"].as_object().into_iter().flatten() {
            let Some(path) = at(key) else { continue };
            // What a profile says itself comes before what it extends.
            match access.as_object() {
                Some(below) => {
                    for (key, access) in below {
                        let path = path.join(key);
                        paths.entry(path).or_insert_with(|| denies(access));
                    }
                }
                None => {
                    paths.entry(path).or_insert_with(|| denies(access));
                }
            }
        }
        next = profile["extends"]
            .as_str()
            .filter(|_| !built_in(&profile["extends"]));
    }
    let is_denied = |path: &PathBuf| paths.get(path) == Some(&true);
    !denied.is_empty()
        && denied
            .iter()
            .all(|path| path.as_ref().is_some_and(is_denied))
}

/// The name of a permission profile, unless it is one of Codex's own. Those are
/// the sandboxes a request can name.
fn own(id: &Value) -> Option<String> {
    id.as_str().filter(|_| !built_in(id)).map(str::to_owned)
}

/// The sandbox `policy` tells, as a rollout spells it and with all of it told.
/// The thread's `own` folders are left out, and so is the network access of a
/// read-only one, which a resume can't name.
fn sandbox_of(policy: &Value, own: &[&Value]) -> Option<Value> {
    let (kind, _) = SANDBOXES
        .iter()
        .find(|(kind, name)| policy["type"] == *kind || policy["type"] == *name)?;
    if *kind != "workspace-write" {
        return Some(json!({ "type": kind }));
    }
    let is = |recorded: &str, told: &str| policy[recorded] == true || policy[told] == true;
    let mut folders: Vec<&Value> = list(&policy["writable_roots"])
        .chain(list(&policy["writableRoots"]))
        .filter(|folder| !own.contains(folder))
        .collect();
    folders.sort_by_key(|folder| folder.as_str());
    Some(json!({
        "type": kind,
        "writable_roots": folders,
        "network_access": is("network_access", "networkAccess"),
        "exclude_tmpdir_env_var": is("exclude_tmpdir_env_var", "excludeTmpdirEnvVar"),
        "exclude_slash_tmp": is("exclude_slash_tmp", "excludeSlashTmp"),
    }))
}

/// The sandbox policy that stands for the permission profile a newer Codex
/// records in its place.
fn policy_of_profile(profile: &Value) -> Value {
    let files = &profile["file_system"];
    let network = profile["network"] == "enabled";
    let writes: Vec<&Value> = list(&files["entries"])
        .filter(|entry| entry["access"] == "write")
        .map(|entry| &entry["path"])
        .collect();
    let writes_to = |kind: &str| writes.iter().any(|path| path["value"]["kind"] == kind);
    let full = network && (files["type"] == "unrestricted" || writes_to("root"));
    let folders = writes.iter().map(|path| &path["path"]);
    json!({
        "type": if full || profile["type"] == "disabled" {
            "danger-full-access"
        } else if writes.is_empty() {
            "read-only"
        } else {
            "workspace-write"
        },
        "network_access": network,
        "writable_roots": folders.filter(|folder| folder.is_string()).collect::<Vec<_>>(),
        "exclude_tmpdir_env_var": !writes_to("tmpdir"),
        "exclude_slash_tmp": !writes_to("slash_tmp"),
    })
}

fn list(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

/// How much `sandbox` lets commands do, from least to most.
fn level(sandbox: &Value) -> usize {
    SANDBOXES
        .iter()
        .position(|(kind, _)| sandbox["type"] == *kind)
        .unwrap_or_default()
}

/// What `one` and `other` both allow, of which the second is no wider a kind.
fn common(one: &Value, mut other: Value) -> Value {
    if level(one) == 1 && level(&other) == 1 {
        let both = |folder: &&Value| list(&one["writable_roots"]).any(|had| had == *folder);
        let folders: Value = list(&other["writable_roots"])
            .filter(both)
            .cloned()
            .collect();
        other["writable_roots"] = folders;
        let network = one["network_access"] == true && other["network_access"] == true;
        other["network_access"] = network.into();
        for excluded in ["exclude_tmpdir_env_var", "exclude_slash_tmp"] {
            other[excluded] = (one[excluded] == true || other[excluded] == true).into();
        }
    }
    other
}

/// How little an approval policy asks. A granular one refuses some of what
/// another asks for.
fn rank(approval: &Value) -> u8 {
    match approval.as_str() {
        Some("untrusted") => 0,
        None => 1,
        Some("on-request" | "on-failure") => 2,
        Some(_) => 3,
    }
}

/// Answers what Codex is asked before it resumes a saved thread, from `asked`
/// on: there is no goal, nothing is queued, and `config` is the reply that tells
/// the configuration. Gives all that was asked, the resume among it.
#[cfg(test)]
pub(crate) fn answer_until_resume(
    chat: &mut dyn super::Adapter,
    mut asked: Step,
    config: &Value,
) -> Result<Step, String> {
    let mut next = 0;
    while let Some(frame) = asked.writes.get(next) {
        next += 1;
        let mut reply = match frame["method"].as_str() {
            Some("config/read") => config.clone(),
            Some("thread/goal/get") => json!({"result":{"goal":null}}),
            Some("thread/queue/list") => json!({"result":{"data":[],"nextCursor":null}}),
            _ => continue,
        };
        reply["id"] = frame["id"].clone();
        let step = chat.receive(reply)?;
        asked.writes.extend(step.writes);
        asked.events.extend(step.events);
    }
    Ok(asked)
}

#[cfg(test)]
mod tests {
    use super::super::{
        PromptAcknowledgement, create, create_restored_for_start, create_with_listener_for_start,
    };
    use super::*;
    use crate::chat::protocol::Adapter;
    use crate::chat::{Command, Item, ItemContent, Launch, PromptMode, SideQuestion};
    use crate::project_trust::{CodexTrust, SavedSandbox};
    use std::os::unix::net::UnixListener;

    const THREAD: &str = "019c0000-0000-7000-8000-000000000001";
    const PARENT: &str = "019c0000-0000-7000-8000-000000000002";
    const CHILD: &str = "019c0000-0000-7000-8000-000000000003";
    const NESTED: &str = "019c0000-0000-7000-8000-000000000004";
    const READ_ONLY: &str = r#"{"type":"managed","file_system":{"type":"restricted","entries":[{"path":{"type":"special","value":{"kind":"root"}},"access":"read"}]},"network":"restricted"}"#;
    const FULL: &str = r#"{"type":"disabled"}"#;
    /// Writes the thread's own folder, `/data` and the temporary folders, with
    /// network.
    const WORKSPACE: &str = r#"{"type":"managed","file_system":{"type":"restricted","entries":[{"path":{"type":"special","value":{"kind":"root"}},"access":"read"},{"path":{"type":"special","value":{"kind":"tmpdir"}},"access":"write"},{"path":{"type":"special","value":{"kind":"slash_tmp"}},"access":"write"},{"path":{"type":"path","path":"/work"},"access":"write"},{"path":{"type":"path","path":"/work/.git"},"access":"read"},{"path":{"type":"path","path":"/data"},"access":"write"}]},"network":"enabled"}"#;
    /// Writes the thread's own folder and `/data`, and `$TMPDIR` but not `/tmp`.
    const DATA: &str = r#"{"type":"workspace-write","writable_roots":["/data"],"network_access":false,"exclude_slash_tmp":true}"#;
    const WORK: &str = r#"{"id":"work"}"#;
    const DISALLOWED: &str = "failed to load configuration: configured value for `approval_policy` is disallowed by requirements (allowed: on-request); fallback to a requirement-compliant value also failed";

    /// A chat opened again after `records`, and all that Codex was asked.
    struct Chat {
        codex: Box<dyn Adapter>,
        home: PathBuf,
        asked: Vec<Value>,
        /// The mode it shows.
        shown: Option<String>,
        /// What it says of the mode it opened in, as its record can't be read.
        unread: Vec<String>,
        _server: Option<UnixListener>,
        _directory: tempfile::TempDir,
    }

    impl Chat {
        fn of(records: &[String]) -> Self {
            Self::with(records, &[], false)
        }

        /// The chat a launch with `arguments` opens, on a server that already
        /// runs where that is `shared`.
        fn with(records: &[String], arguments: &[&str], shared: bool) -> Self {
            Self::after(|home| record(home, THREAD, records), arguments, shared)
        }

        /// The same, where `stores` what Codex saved before.
        fn after(stores: impl FnOnce(&Path), arguments: &[&str], shared: bool) -> Self {
            Self::made(stores, arguments, shared, |launch, home| {
                if shared {
                    create(launch).unwrap().1
                } else {
                    let own = home.join("own.sock");
                    create_with_listener_for_start(launch, own).unwrap().1
                }
            })
        }

        /// The chat as the next daemon takes it up from a server that went on, with
        /// what `project` held it to and the mode somebody `picked` for it.
        fn kept(records: &[String], project: &CodexTrust, picked: Option<&str>) -> Self {
            use crate::chat::native_holder::{ProjectLimits, fixture_recovery};
            let ProjectLimits::Kept(limits) = ProjectLimits::of(Some(project)) else {
                panic!("the project holds the chat to nothing");
            };
            let stores = |home: &Path| record(home, THREAD, records);
            Self::made(stores, &[], true, |launch, home| {
                let mut recovery = fixture_recovery();
                recovery.source.launch = launch.clone();
                recovery.server_identity = Some(crate::chat::protocol::ServerIdentity {
                    user_agent: "codex".into(),
                    canonical_home: home.into(),
                    reported_home: home.to_str().unwrap().into(),
                });
                let process = crate::daemon::holder_registry::Process { pid: 42, start: 1 };
                recovery.server_process = Some(process);
                let project = Some(limits.restored(picked));
                create_restored_for_start(&recovery, project).unwrap().1
            })
        }

        /// One that `opens` its launch, in a home of its own.
        fn made(
            stores: impl FnOnce(&Path),
            arguments: &[&str],
            shared: bool,
            opens: impl FnOnce(&Launch, &Path) -> Box<dyn Adapter>,
        ) -> Self {
            let directory = tempfile::tempdir().unwrap();
            let home = directory.path().canonicalize().unwrap();
            stores(&home);
            let mut arguments: Vec<_> = arguments.iter().map(|&one| one.into()).collect();
            let socket = home.join("shared.sock");
            if shared {
                arguments.push("--remote".into());
                arguments.push(format!("unix://{}", socket.display()));
            }
            let launch = Launch {
                provider: crate::agent::Provider::Codex,
                session_id: Some(THREAD.into()),
                recipe: crate::model::LaunchRecipe {
                    unset_environment: Default::default(),
                    program: "codex".into(),
                    arguments,
                    working_directory: home.clone(),
                    environment: [("CODEX_HOME".into(), home.to_str().unwrap().into())].into(),
                },
                draft_model: None,
            };
            let server = shared.then(|| crate::descriptor::bind(&socket).unwrap());
            Self {
                codex: opens(&launch, &home),
                home,
                asked: Vec::new(),
                shown: None,
                unread: Vec::new(),
                _server: server,
                _directory: directory,
            }
        }

        fn note(&mut self, step: Step) -> Step {
            self.asked.extend(step.writes.iter().cloned());
            for event in &step.events {
                match event {
                    Event::PermissionMode(mode) => self.shown.clone_from(mode),
                    Event::Item(Item {
                        content: ItemContent::Text { text, .. },
                        ..
                    }) if text.contains("couldn't be read, so it opened") => {
                        self.unread.push(text.clone())
                    }
                    _ => {}
                }
            }
            step
        }

        fn receive(&mut self, frame: Value) -> Step {
            let step = self.codex.receive(frame).unwrap();
            self.note(step)
        }

        fn command(&mut self, command: Command) -> Result<Step, String> {
            let step = self.codex.command(command)?;
            Ok(self.note(step))
        }

        fn choose(&mut self, mode: &str) -> Step {
            self.command(Command::SetPermissionMode { mode: mode.into() })
                .unwrap()
        }

        fn connect(&mut self) -> Step {
            let hello = self.codex.initialize().unwrap();
            self.note(hello);
            let server = json!({"userAgent":"codex","codexHome":self.home});
            self.reply("initialize", server)
        }

        /// Goes on from `asked` until the thread is asked for, where `config`
        /// is the answer that tells the configuration.
        fn goes_on(&mut self, asked: Step, config: &Value) -> Step {
            let step = answer_until_resume(self.codex.as_mut(), asked, config).unwrap();
            self.note(step)
        }

        /// Connects, up to the resume of the thread, and gives its parameters.
        fn resumes(&mut self, config: &Value) -> Value {
            let hello = self.connect();
            self.goes_on(hello, config);
            self.last("thread/resume")["params"].clone()
        }

        fn sent(&self, method: &str) -> Vec<&Value> {
            let asked = self.asked.iter();
            asked.filter(|frame| frame["method"] == method).collect()
        }

        /// The last request for `method`.
        fn last(&self, method: &str) -> Value {
            let sent = self.sent(method);
            (*sent.last().unwrap_or_else(|| panic!("no {method}"))).clone()
        }

        fn reply(&mut self, method: &str, result: Value) -> Step {
            let id = self.last(method)["id"].clone();
            self.receive(json!({"id":id,"result":result}))
        }

        fn refuse(&mut self, method: &str, code: i32, message: &str) -> Step {
            let id = self.last(method)["id"].clone();
            self.receive(json!({"id":id,"error":{"code":code,"message":message}}))
        }

        /// Codex's answer to the resume, with the `settings` it opened the
        /// thread with, and what the chat needs besides to take input.
        fn opened(&mut self, status: &str, settings: Value) -> Step {
            let mut result = settings;
            result["thread"] =
                json!({"id":THREAD,"status":{"type":status},"canAcceptDirectInput":true});
            result["initialTurnsPage"] = json!({"data":[],"nextCursor":null});
            let step = self.reply("thread/resume", result);
            self.set_up(step)
        }

        fn set_up(&mut self, mut step: Step) -> Step {
            let ready = self.reply("skills/list", json!({"data":[]}));
            step.events.extend(ready.events);
            assert!(step.events.contains(&Event::Ready(true)));
            let started = |event: &Event| matches!(event, Event::Session { .. });
            assert!(step.events.iter().any(started));
            step
        }

        /// Answers the read of the saved thread that is asked for in place of
        /// its resume, and sees that the chat opens for `why` and starts
        /// nothing.
        fn opens_unloaded(&mut self, resumes: usize, why: &str) {
            self.opens_unloaded_on(json!([]), resumes, why);
        }

        /// The same, with these `turns` saved.
        fn opens_unloaded_on(&mut self, turns: Value, resumes: usize, why: &str) {
            assert_eq!(self.sent("thread/resume").len(), resumes, "{why}");
            let saved = json!({"thread":{"id":THREAD,"status":{"type":"notLoaded"}}});
            let shown = self.reply("thread/read", saved);
            let shown = self.set_up(shown);
            assert!(says(&shown, why), "{why}");
            assert!(says(&shown, CHOOSE));
            assert_eq!(says(&shown, AGAIN), self.shown.is_some());
            assert_eq!(self.sent("thread/turns/list").len(), 1);
            assert!(!self.codex.thread_loaded());
            let saved = json!({"data":turns,"nextCursor":null});
            self.reply("thread/turns/list", saved);
            self.starts_nothing();
        }

        /// Codex has no message queued that could begin a turn by itself.
        fn has_nothing_queued(&mut self) {
            self.reply("thread/queue/list", json!({"data":[],"nextCursor":null}));
        }

        /// Codex has nothing of the thread.
        fn has_nothing_saved(&mut self) -> Step {
            let missing = format!("no rollout found for thread id {THREAD}");
            let shown = self.refuse("thread/resume", -32600, &missing);
            self.set_up(shown)
        }

        /// Codex tells that the thread is in a mode now.
        fn reports(&mut self, approval: &str, sandbox: &str) {
            let settings = json!({"approvalPolicy":approval,"sandboxPolicy":{"type":sandbox},
                "activePermissionProfile":null});
            let params = json!({"threadId":THREAD,"threadSettings":settings});
            self.receive(json!({"method":"thread/settings/updated","params":params}));
        }

        /// The thread has its mode, and a message goes to it.
        fn takes_input(&mut self) {
            assert!(self.updates().is_empty());
            self.command(prompt("Go on")).unwrap();
            assert_eq!(self.sent("turn/start").len(), 1);
        }

        /// A message starts a new thread, which it waits for.
        fn starts_anew(&mut self, config: &Value) {
            let step = self.command(prompt("Go on")).unwrap();
            self.goes_on(step, config);
            assert!(self.sent("turn/start").is_empty());
        }

        /// Codex tells of a turn.
        fn tell(&mut self, method: &str, status: &str) {
            let turn = json!({"id":"other","status":status,"items":[]});
            self.receive(json!({"method":method,"params":{"threadId":THREAD,"turn":turn}}));
        }

        /// Everything that would start something is refused.
        fn starts_nothing(&mut self) {
            let before = self.asked.len();
            for command in [
                prompt("Go on"),
                prompt("/goal Ship it"),
                Command::StartQueued { id: "one".into() },
                Command::Compact,
                Command::Branch { id: None },
                question(),
            ] {
                assert_eq!(self.command(command).err().unwrap(), NO_MODE);
            }
            let edited = self.codex.branch_before("one/message/input/0", "Edited");
            assert_eq!(edited.err().unwrap(), NO_MODE);
            let run = crate::model::RunId::new();
            let refused = self.codex.command_for_run(run, prompt("Go on"));
            assert_eq!(refused.err().unwrap(), NO_MODE);
            assert_eq!(self.asked.len(), before);
        }

        /// The parameters of the changes of settings.
        fn updates(&self) -> Vec<&Value> {
            let updates = self.sent("thread/settings/update").into_iter();
            updates.map(|update| &update["params"]).collect()
        }

        /// The chat was just asked to be in `sandbox`. What is sent before
        /// Codex took that goes to it afterwards.
        fn takes_input_once_in(&mut self, approval: &str, sandbox: &str) {
            let asked = json!({"threadId":THREAD,"approvalPolicy":approval,"sandboxPolicy":{"type":sandbox}});
            assert_eq!(self.updates(), [&asked]);
            self.command(prompt("Go on")).unwrap();
            assert!(self.sent("turn/start").is_empty());
            assert_eq!(self.command(question()).err().unwrap(), NO_MODE);
            self.reply("thread/settings/update", json!({}));
            assert_eq!(self.sent("turn/start").len(), 1);
        }
    }

    /// A turn's record, with its keys in Codex's own order.
    fn turn(approval: &str, sandbox: &str) -> String {
        format!(
            r#"{{"timestamp":"2026-01-02T00:00:00.000Z","type":"turn_context","payload":{{"turn_id":"turn","cwd":"/work","approval_policy":"{approval}","sandbox_policy":{sandbox},"model":"fixture-model"}}}}"#
        )
    }

    /// A record of changed settings, with its keys in Codex's own order.
    fn changed(thread: &str, approval: &str, profile: &str, named: &str) -> String {
        format!(
            r#"{{"timestamp":"2026-01-02T00:00:00.000Z","type":"event_msg","payload":{{"type":"thread_settings_applied","thread_id":"{thread}","thread_settings":{{"model":"fixture-model","approval_policy":"{approval}","permission_profile":{profile},"active_permission_profile":{named},"cwd":"/work"}}}}}}"#
        )
    }

    /// `record` as Codex would have made it an hour later.
    fn later(record: &str) -> String {
        record.replace("T00:00:00.000Z", "T01:00:00.000Z")
    }

    /// Has the saved sessions in another folder, which `home` only links to.
    fn links_sessions(home: &Path) {
        let (sessions, elsewhere) = (home.join("sessions"), home.join("elsewhere"));
        std::fs::rename(&sessions, &elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &sessions).unwrap();
    }

    /// A whole record of changed settings that nobody can read.
    fn unreadable() -> String {
        r#"{"type":"event_msg","payload":{"type":"thread_settings_applied",?}}"#.into()
    }

    /// `profile` with a path denied.
    fn denying(profile: &str) -> String {
        let denied =
            r#""entries":[{"path":{"type":"path","path":"/work/secret"},"access":"deny"},"#;
        profile.replace(r#""entries":["#, denied)
    }

    /// A change of [`THREAD`] to `profile`, which denies a path.
    fn under(profile: &str, named: &str) -> String {
        changed(THREAD, "on-request", &denying(profile), named)
    }

    /// A profile that lets everything be written.
    fn writes_all() -> String {
        READ_ONLY
            .replace(r#""access":"read""#, r#""access":"write""#)
            .replace("\"restricted\"}", "\"enabled\"}")
    }

    /// The records of a chat under the profile `work` that was changed to
    /// read-only.
    fn narrowed() -> [String; 2] {
        [under(WORKSPACE, WORK), under(READ_ONLY, "null")]
    }

    /// How the rollout of `thread` begins, which may be branched `from` another.
    fn meta(thread: &str, from: Option<&str>) -> String {
        let mut payload = json!({"id":thread});
        if let Some(from) = from {
            payload["forked_from_id"] = from.into();
        }
        format!(
            r#"{{"timestamp":"2026-01-02T00:00:00.000Z","type":"session_meta","payload":{payload}}}"#
        )
    }

    /// The rollout of [`THREAD`] as Codex branches it from [`PARENT`], whose
    /// `history` it copies before it records the branch's `own` settings.
    fn branch(history: &[String], own: &str) -> Vec<String> {
        let mut records = vec![meta(THREAD, Some(PARENT)), meta(PARENT, None)];
        records.extend(history.iter().map(|it| it.replace(THREAD, PARENT)));
        records.push(own.to_owned());
        records
    }

    fn record(home: &Path, thread: &str, records: &[String]) {
        store(home, thread, "02", records, false);
    }

    /// Saves a rollout of `thread` begun on `day`, which Codex may have `packed`.
    fn store(home: &Path, thread: &str, day: &str, records: &[String], packed: bool) {
        let folder = home.join("sessions/2026/01").join(day);
        std::fs::create_dir_all(&folder).unwrap();
        // A branch tells itself that it is one.
        let begun = |record: &String| record.contains("\"session_meta\"");
        let plain = (!records.first().is_some_and(begun)).then(|| meta(thread, None));
        let mut lines: String = plain
            .iter()
            .chain(records)
            .map(|line| format!("{line}\n"))
            .collect();
        if !lines.ends_with("}\n") {
            // The last record was cut off as it was written.
            lines.pop();
        }
        let name = format!("rollout-2026-01-{day}T00-00-00-{thread}.jsonl");
        if packed {
            std::fs::write(folder.join(name + ".zst"), pack(&lines)).unwrap();
        } else {
            std::fs::write(folder.join(name), lines).unwrap();
        }
    }

    /// `text` as one Zstandard frame that holds it as it is.
    fn pack(text: &str) -> Vec<u8> {
        let size = u32::try_from(text.len()).unwrap();
        assert!(size < 128 * 1024, "a block holds no more");
        // A single segment that tells its size in four bytes.
        let mut frame = vec![0x28, 0xb5, 0x2f, 0xfd, 0xa0];
        frame.extend(size.to_le_bytes());
        // Its last block, which isn't compressed.
        frame.extend(&((size << 3) | 1).to_le_bytes()[..3]);
        frame.extend(text.as_bytes());
        frame
    }

    fn prompt(text: &str) -> Command {
        Command::Prompt {
            text: text.into(),
            attachments: Vec::new(),
            mode: PromptMode::Send,
        }
    }

    fn question() -> Command {
        Command::SideQuestion(SideQuestion {
            id: "why".into(),
            question: "Why?".into(),
            history: Vec::new(),
        })
    }

    /// Whether the chat tells the person `text`.
    fn says(step: &Step, text: &str) -> bool {
        step.events.iter().any(|event| match event {
            Event::Item(Item {
                content: ItemContent::Text { text: told, .. },
                ..
            }) => told.contains(text),
            Event::Error { message, .. } => message.contains(text),
            _ => false,
        })
    }

    /// The reply that tells which profile the configuration selects.
    fn selects(profile: Value) -> Value {
        json!({"result":{"config":{"default_permissions":profile},"layers":[]}})
    }

    /// The same for profile `id`, which denies `path`.
    fn denies(id: &str, path: &str) -> Value {
        let profile = json!({"filesystem":{path:"deny"}});
        json!({"result":{"config":{"default_permissions":id,"permissions":{id:profile}},
            "layers":[]}})
    }

    fn no_profile() -> Value {
        selects(Value::Null)
    }

    /// The approval policy, sandbox and configuration that `params` name.
    fn named(params: &Value) -> Value {
        json!([
            params["approvalPolicy"],
            params["sandbox"],
            params["config"]
        ])
    }

    /// The profile and sandbox that `params` name.
    fn profile_of(params: &Value) -> Value {
        json!([params["permissions"], params["sandbox"]])
    }

    fn workspace(roots: &[&str], network: bool, tmpdir: bool) -> Value {
        json!({"sandbox_workspace_write":{"writable_roots":roots,"network_access":network,
            "exclude_tmpdir_env_var":!tmpdir,"exclude_slash_tmp":false}})
    }

    /// Settings as Codex tells them.
    fn told(approval: &str, sandbox: Value) -> Value {
        json!({"approvalPolicy":approval,"approvalsReviewer":"user","sandbox":sandbox})
    }

    fn full() -> Value {
        told("never", json!({"type":"dangerFullAccess"}))
    }

    fn read_only() -> Value {
        told("on-request", json!({"type":"readOnly"}))
    }

    /// What [`DATA`] records.
    fn data() -> Value {
        told(
            "on-request",
            json!({"type":"workspaceWrite","writableRoots":["/data"],"excludeSlashTmp":true}),
        )
    }

    /// What a thread has under the profile named `id`.
    fn told_under(id: &str) -> Value {
        let mut settings = told(
            "on-request",
            json!({"type":"workspaceWrite","writableRoots":["/data"],"networkAccess":true}),
        );
        settings["activePermissionProfile"] = json!({ "id": id });
        settings
    }

    fn goal(status: &str) -> Value {
        json!({"goal":{"threadId":THREAD,"objective":"Ship it","status":status,"createdAt":1}})
    }

    /// What a chat says that opened in the mode its `launch` names, or else in
    /// read-only, as nothing else could be read.
    fn opened_unread(launch: Option<&str>) -> String {
        let opened = match launch {
            None => "Read only".to_owned(),
            Some(mode) => format!(
                "{}, as it was started",
                chat::permission_mode::label(Provider::Codex, mode)
            ),
        };
        format!(
            "Codex's saved settings for this chat couldn't be read, so it opened with {opened}. If you had chosen another, choose it again."
        )
    }

    /// Each mode as the table calls it, then its approval policy, its sandbox as
    /// a launch and as Codex's server spell it, and its own name.
    const MODES: [[&str; 5]; 3] = [
        [
            "read-only",
            "on-request",
            "read-only",
            "readOnly",
            "readOnly",
        ],
        [
            "workspace",
            "on-request",
            "workspace-write",
            "workspaceWrite",
            "workspaceWrite",
        ],
        [
            "full",
            "never",
            "danger-full-access",
            "dangerFullAccess",
            "yolo",
        ],
    ];

    /// One combination of what the table's columns tell.
    #[derive(Clone, Copy, Debug)]
    struct Case {
        saved: &'static str,
        recorded: &'static str,
        launch: &'static str,
        profile: &'static str,
        codex: &'static str,
        /// Codex has its rollouts compressed.
        packed: bool,
        /// An agent or an automation started it.
        by_agent: bool,
    }

    /// A row of the table at the top of this file.
    struct Row {
        name: &'static str,
        /// The values that each column holds for.
        columns: [Vec<&'static str>; 5],
        becomes: &'static str,
    }

    fn table() -> Vec<Row> {
        let modes = MODES.map(|[mode, ..]| mode);
        include_str!("resume_settings.rs")
            .lines()
            .filter_map(|line| line.strip_prefix("//! | ")?.strip_suffix(" |"))
            .filter(|line| !line.starts_with("Row "))
            .map(|line| {
                let cells: Vec<_> = line.split(" | ").collect();
                let [name, columns @ .., becomes] = &cells[..] else {
                    panic!("{line}");
                };
                let columns: Vec<Vec<&'static str>> = columns
                    .iter()
                    .map(|cell| match *cell {
                        "any" => std::iter::once("none").chain(modes).collect(),
                        cell => cell.split("; ").collect(),
                    })
                    .collect();
                Row {
                    name,
                    columns: columns.try_into().expect(line),
                    becomes,
                }
            })
            .collect()
    }

    fn cases(columns: &[Vec<&'static str>; 5]) -> Vec<Case> {
        let [saved, recorded, launch, profile, codex] = columns;
        let mut cases = Vec::new();
        for &saved in saved {
            for &recorded in recorded {
                for &launch in launch {
                    for &profile in profile {
                        for &codex in codex {
                            cases.push(Case {
                                saved,
                                recorded,
                                launch,
                                profile,
                                codex,
                                packed: false,
                                by_agent: false,
                            });
                        }
                    }
                }
            }
        }
        cases
    }

    /// Which of [`MODES`] a cell names.
    fn mode_at(cell: &str) -> Option<usize> {
        MODES.iter().position(|[mode, ..]| *mode == cell)
    }

    impl Case {
        /// The mode of what is recorded.
        fn recorded_mode(&self) -> Option<usize> {
            Some(match self.recorded {
                "none found" | "search fails" | "no settings" | "unreadable" => return None,
                "read-only"
                | "read-only after P"
                | "read-only, then workspace alone in a reverted file"
                | "read-only, then full alone in a reverted file"
                | "full, then read-only alone in a reverted file"
                | "branched in read-only" => 0,
                "full"
                | "full after P"
                | "full under P"
                | "workspace, then full in another"
                | "branched in full" => 2,
                _ => 1,
            })
        }

        /// The mode the launch names, and the one it was started in.
        fn launched(&self) -> (Option<usize>, Option<usize>) {
            let (named, started) = self
                .launch
                .split_once(", started in ")
                .unwrap_or((self.launch, "none"));
            (mode_at(named), mode_at(started))
        }

        /// The narrower of the two.
        fn launch_mode(&self) -> Option<usize> {
            let (named, started) = self.launched();
            [named, started].into_iter().flatten().min()
        }

        /// The table's `Mode`.
        fn mode(&self) -> usize {
            let named = mode_at(self.saved).or_else(|| {
                let unread = self.recorded.ends_with("unreadable");
                unread.then(|| self.launch_mode().unwrap_or_default())
            });
            let modes = [named, self.recorded_mode()];
            let narrower = modes.into_iter().flatten().min();
            narrower.or(self.launch_mode()).unwrap_or_default()
        }

        /// The records of each rollout.
        fn rollouts(&self) -> Vec<Vec<String>> {
            let full = || changed(THREAD, "never", FULL, "null");
            let workspace = || changed(THREAD, "on-request", WORKSPACE, "null");
            let read_only = || changed(THREAD, "on-request", READ_ONLY, "null");
            let full_turn = || turn("never", r#"{"type":"danger-full-access"}"#);
            vec![match self.recorded {
                "none found" => return Vec::new(),
                "workspace and full in two" => return vec![vec![workspace()], vec![full()]],
                "workspace, then full in another" => {
                    return vec![
                        vec![workspace()],
                        [full(), full_turn()].map(|it| later(&it)).into(),
                    ];
                }
                "full, then workspace in another" => {
                    let turn = turn("on-request", DATA);
                    return vec![
                        vec![full()],
                        [workspace(), turn].map(|it| later(&it)).into(),
                    ];
                }
                // Codex ended before it repeated what the chat has now.
                "read-only, then workspace alone in a reverted file" => {
                    return vec![vec![workspace(), read_only()], vec![later(&workspace())]];
                }
                "read-only, then full alone in a reverted file" => {
                    return vec![vec![full(), read_only()], vec![later(&full())]];
                }
                "workspace, then full alone in a reverted file" => {
                    return vec![vec![full(), workspace()], vec![later(&full())]];
                }
                "full, then read-only alone in a reverted file" => {
                    return vec![vec![read_only(), full()], vec![later(&read_only())]];
                }
                // Were it found, it would count.
                "search fails" => vec![changed(THREAD, "untrusted", READ_ONLY, "null")],
                "no settings" => vec![],
                "read-only" => vec![read_only()],
                "workspace" => vec![workspace()],
                "full" => vec![full()],
                "workspace, then one cut off" => vec![workspace(), full()[..180].to_owned()],
                "workspace, then unreadable" => vec![workspace(), unreadable()],
                "unreadable" => vec![unreadable()],
                "workspace without the temporary folder" => vec![turn("on-request", DATA)],
                // What the chat had at the turn that was branched, or before.
                "branched in read-only" => branch(&[full(), full_turn()], &read_only()),
                "branched in workspace" => {
                    let turn = turn("on-request", r#"{"type":"read-only"}"#);
                    branch(&[full(), read_only(), turn], &workspace())
                }
                "branched in full" => branch(&[read_only(), workspace()], &full()),
                "under P" => vec![under(WORKSPACE, WORK)],
                "read-only after P" => narrowed().to_vec(),
                "full after P" => vec![under(WORKSPACE, WORK), full()],
                "P without its name" => vec![under(WORKSPACE, "null")],
                "full under P" => vec![changed(THREAD, "never", &denying(&writes_all()), WORK)],
                recorded => panic!("{recorded}"),
            }]
        }

        fn chat(&self) -> Chat {
            let (named, started) = self.launched();
            let launch = named.map_or(vec![], |mode| {
                let [_, approval, sandbox, ..] = MODES[mode];
                vec!["-a", approval, "-s", sandbox]
            });
            let store_all = |home: &Path| {
                for (records, day) in self.rollouts().iter().zip(["02", "03"]) {
                    store(home, THREAD, day, records, self.packed);
                }
                if self.recorded == "search fails" {
                    links_sessions(home);
                }
            };
            let mut chat = Chat::after(store_all, &launch, self.codex.starts_with("runs it"));
            if let Some(saved) = mode_at(self.saved) {
                let [.., mode] = MODES[saved];
                chat.codex.await_permission_mode(mode);
            }
            if self.by_agent {
                // As an agent's record names a mode.
                let started = started.map(|mode| {
                    let [_, approval, sandbox, ..] = MODES[mode];
                    format!("{approval}/{sandbox}")
                });
                chat.codex.started_by_agent(started.as_deref());
            }
            chat
        }

        /// The answer that tells the configuration.
        fn config(&self) -> Value {
            match self.profile {
                "none" => no_profile(),
                "P" => denies("work", "/work/secret"),
                "another" => denies("other", "/work/more"),
                "unread" => json!({"error":{"code":-32603,"message":"failed to read config"}}),
                profile => panic!("{profile}"),
            }
        }

        /// Codex's settings where it answers a resume that named `params`.
        fn answer(&self, params: &Value) -> Value {
            let approval = params["approvalPolicy"].as_str().unwrap();
            match self.codex.split(", then").next().unwrap() {
                "under another" | "runs it under another" => return told_under("other"),
                "runs it in more" => return full(),
                "runs it without naming the profile" => {
                    return told("on-request", json!({"type":"workspaceWrite"}));
                }
                "differs" if self.mode() < 2 => return full(),
                "differs" | "runs it in less" => return read_only(),
                "same" => {}
                codex => panic!("{codex}"),
            }
            if params["permissions"].is_string() {
                // In the profile's own mode.
                let sandbox = json!({"type":"workspaceWrite","writableRoots":["/own"]});
                let mut settings = told(approval, sandbox);
                settings["activePermissionProfile"] = json!({"id":params["permissions"]});
                return settings;
            }
            let access = &params["config"]["sandbox_workspace_write"];
            let sandbox = params["sandbox"].as_str().unwrap();
            let mode = MODES.iter().find(|[_, _, named, ..]| *named == sandbox);
            told(
                approval,
                json!({"type":mode.unwrap()[3],"writableRoots":access["writable_roots"],
                    "networkAccess":access["network_access"],
                    "excludeTmpdirEnvVar":access["exclude_tmpdir_env_var"],
                    "excludeSlashTmp":access["exclude_slash_tmp"]}),
            )
        }

        /// Opens such a chat, and sees that this `becomes` of it.
        fn check(&self, becomes: &str) {
            let mut chat = self.chat();
            self.opens(&mut chat, becomes);
            let launch = self.launch_mode().map(|mode| MODES[mode][4]);
            let says = self.saved == "none"
                && self.recorded.ends_with("unreadable")
                && chat.shown.as_deref() == Some(launch.unwrap_or("readOnly"))
                && !becomes.starts_with("Asks");
            assert_eq!(chat.unread, says.then(|| opened_unread(launch)).as_slice());
        }

        fn opens(&self, chat: &mut Chat, becomes: &str) {
            let hello = chat.connect();
            let asked = chat.goes_on(hello, &self.config());
            if becomes == "Asks" {
                return chat.opens_unloaded(0, CHOOSE);
            }
            let params = chat.last("thread/resume")["params"].clone();
            let mode = match becomes {
                "Read-only" => 0,
                "The saved mode" | "Set to the saved mode" => mode_at(self.saved).unwrap(),
                "The launch's mode" | "A new thread in the launch's mode" => {
                    self.launch_mode().unwrap()
                }
                "A new thread in what was read last" => 1,
                "The recorded mode" => self.recorded_mode().unwrap(),
                "The narrower of the two" => {
                    let recorded = self.recorded_mode().unwrap();
                    recorded.min(mode_at(self.saved).unwrap())
                }
                "The narrower of the launch's and what was read last" => {
                    self.launch_mode().unwrap().min(1)
                }
                _ => self.mode(),
            };
            let [_, approval, sandbox, kind, name] = MODES[mode];
            let names = |params: &Value, sandbox: Value| {
                assert_eq!(params["approvalPolicy"], approval);
                assert_eq!(params["sandbox"], sandbox);
            };
            match becomes {
                "Read-only"
                | "The saved mode"
                | "The launch's mode"
                | "The recorded mode"
                | "The narrower of the two"
                | "The narrower of the launch's and what was read last"
                | "The mode" => {
                    names(&params, sandbox.into());
                    assert!(params["permissions"].is_null());
                    chat.opened("idle", self.answer(&params));
                    assert_eq!(chat.shown.as_deref(), Some(name));
                    chat.takes_input();
                }
                "Under the profile" => {
                    names(&params, Value::Null);
                    assert_eq!(params["permissions"], "work");
                    chat.opened("idle", self.answer(&params));
                    chat.takes_input();
                }
                "Under the profile, then the mode"
                | "Set to the mode"
                | "Set to the saved mode" => {
                    if becomes.starts_with("Under") {
                        let profile = if self.profile == "P" { "work" } else { "other" };
                        assert_eq!(params["permissions"], profile);
                    }
                    let opened = chat.opened("idle", self.answer(&params));
                    assert!(!says(&opened, DIFFERS));
                    assert_eq!(chat.shown, None);
                    chat.has_nothing_queued();
                    chat.reports(approval, kind);
                    assert_eq!(chat.shown.as_deref(), Some(name));
                    chat.takes_input_once_in(approval, kind);
                }
                "Without the profile, which it says" => {
                    let said = if self.codex == "same" {
                        asked
                    } else {
                        assert!(params["permissions"].is_string());
                        chat.refuse("thread/resume", -32600, DISALLOWED)
                    };
                    assert!(says(&said, WITHOUT_PROFILE) || says(&said, UNKNOWN_PROFILE));
                    let params = chat.last("thread/resume")["params"].clone();
                    names(&params, sandbox.into());
                    assert!(params["permissions"].is_null());
                    let same = Self {
                        codex: "same",
                        ..*self
                    };
                    chat.opened("idle", same.answer(&params));
                    assert_eq!(chat.shown.as_deref(), Some(name));
                    chat.takes_input();
                }
                "Asks, and shows no mode" => {
                    chat.opened("idle", self.answer(&params));
                    let told = if self.codex.ends_with("refuses the mode") {
                        chat.refuse("thread/settings/update", -32600, "no")
                    } else {
                        let late = chat.codex.outcome_deadline().unwrap();
                        let step = chat.codex.expire_outcome(late).unwrap();
                        chat.note(step)
                    };
                    assert!(says(&told, CHOOSE) && !says(&told, AGAIN));
                    assert_eq!(chat.shown, None);
                    chat.starts_nothing();
                }
                "Asks, and shows the saved mode, else its own" => {
                    let shown = mode_at(self.saved).unwrap_or(self.mode());
                    let opened = chat.opened("idle", self.answer(&params));
                    assert!(says(&opened, CHOOSE));
                    assert!(chat.updates().is_empty());
                    assert_eq!(chat.shown.as_deref(), Some(MODES[shown][4]));
                    assert!(says(&opened, AGAIN));
                    chat.starts_nothing();
                }
                "Asks, not loaded" => {
                    chat.refuse("thread/resume", -32600, DISALLOWED);
                    chat.opens_unloaded(1, DISALLOWED);
                }
                "Closes, and says why" => {
                    let step = chat.refuse("thread/resume", -32001, "Server overloaded");
                    let closes = |event: &Event| matches!(event, Event::Error { fatal: true, .. });
                    assert!(step.writes.is_empty() && says(&step, "Server overloaded"));
                    assert!(step.events.iter().any(closes));
                }
                "Stays opening" => {
                    let step = chat.reply("skills/list", json!({"data":[]}));
                    assert!(!step.events.contains(&Event::Ready(true)));
                    let _ = chat.command(prompt("Go on"));
                    assert!(chat.sent("turn/start").is_empty());
                    assert_eq!(chat.shown, None);
                }
                "As it runs" => {
                    let answer = self.answer(&params);
                    let runs = permission_mode(&answer["approvalPolicy"], &answer["sandbox"]);
                    chat.opened("idle", answer);
                    assert_eq!(chat.shown, runs);
                    chat.takes_input();
                }
                "Asks, then a new thread in the mode chosen" => {
                    let shown = chat.has_nothing_saved();
                    assert!(says(&shown, UNSAVED) && says(&shown, CHOOSE));
                    chat.starts_nothing();
                    let chosen = chat.choose("workspaceWrite");
                    chat.goes_on(chosen, &self.config());
                    let params = &chat.last("thread/start")["params"];
                    assert_eq!(params["sandbox"], "workspace-write");
                }
                _ => {
                    let shown = chat.has_nothing_saved();
                    assert!(!says(&shown, CHOOSE));
                    assert_eq!(chat.shown.as_deref(), Some(name));
                    chat.starts_anew(&self.config());
                    names(&chat.last("thread/start")["params"], sandbox.into());
                    let refusal = match becomes {
                        "A new thread in the mode"
                        | "A new thread in the launch's mode"
                        | "A new thread in what was read last"
                        | "Keeps the message back" => return,
                        "Asks, and gives the message back" => DISALLOWED,
                        "Gives the message back, and the next tries again" => "Server overloaded",
                        becomes => panic!("{becomes}"),
                    };
                    let refused = chat.refuse("thread/start", -32600, refusal);
                    assert!(says(&refused, refusal));
                    assert!(matches!(
                        refused.prompt_acknowledgement,
                        Some(PromptAcknowledgement::Settled { result: Err(_), .. })
                    ));
                    let closes = |event: &Event| matches!(event, Event::Error { fatal: true, .. });
                    assert!(!refused.events.iter().any(closes));
                    let ready = chat.reply("skills/list", json!({"data":[]}));
                    assert!(ready.events.contains(&Event::Ready(true)));
                    assert_eq!(chat.shown.as_deref(), Some(name));
                    if refusal == DISALLOWED {
                        assert!(says(&refused, AGAIN));
                        chat.starts_nothing();
                        let chosen = chat.choose("readOnly");
                        chat.goes_on(chosen, &self.config());
                    } else {
                        assert!(!says(&refused, CHOOSE));
                        chat.starts_anew(&self.config());
                    }
                    assert_eq!(chat.sent("thread/start").len(), 2);
                }
            }
        }
    }

    /// What every chat that asks for a mode says.
    const CHOOSE: &str = "until you choose ";
    /// The same where a mode shows.
    const AGAIN: &str = "until you choose its permission mode again";

    #[test]
    fn a_chat_opens_as_its_row_of_the_table_tells() {
        let mut wrong = Vec::new();
        for row in table() {
            for case in cases(&row.columns) {
                for packed in [false, true] {
                    let by_agent = row.name.starts_with('E');
                    let case = Case {
                        packed,
                        by_agent,
                        ..case
                    };
                    // How it is stored matters only to what is read of it.
                    if packed && !row.name.starts_with('A') {
                        continue;
                    }
                    let check = std::panic::AssertUnwindSafe(|| case.check(row.becomes));
                    if std::panic::catch_unwind(check).is_err() {
                        wrong.push(format!("{}: {case:?}", row.name));
                    }
                }
            }
        }
        assert!(
            wrong.is_empty(),
            "Not as its row tells:\n{}",
            wrong.join("\n")
        );
    }

    /// Rows A9 and A8 of the table, and next to them A2 and A1, where nothing is
    /// found.
    #[test]
    fn a_chat_says_once_that_its_record_could_not_be_read() {
        let yolo = ["-a", "never", "-s", "danger-full-access"];
        for (arguments, launch, opens) in [
            (&yolo[..], Some("yolo"), full as fn() -> Value),
            (&yolo[..0], None, read_only as fn() -> Value),
        ] {
            for (records, times) in [(vec![unreadable()], 1), (vec![], 0)] {
                let mut chat = Chat::with(&records, arguments, false);
                chat.resumes(&no_profile());
                assert!(chat.unread.is_empty(), "it isn't open yet");
                chat.opened("idle", opens());
                assert_eq!(chat.unread, vec![opened_unread(launch); times]);
                chat.takes_input();
                assert_eq!(chat.unread.len(), times);
            }
        }
    }

    #[test]
    fn the_table_leaves_no_combination_out() {
        const ANY: &str = "none; read-only; workspace; full";
        const PLAIN: &str = "none found; unreadable; read-only; workspace; full";
        const DENIED: &str = "under P; read-only after P; P without its name; full under P";
        let whole_table = table();
        for (part, columns) in [
            (
                "A",
                [
                    ANY,
                    "none found; search fails; no settings; read-only; workspace; full; workspace, then one cut off; workspace and full in two; workspace, then full in another; full, then workspace in another; read-only, then workspace alone in a reverted file; read-only, then full alone in a reverted file; workspace, then full alone in a reverted file; full, then read-only alone in a reverted file; branched in read-only; branched in workspace; branched in full; unreadable; workspace, then unreadable",
                    ANY,
                    "none",
                    "same",
                ],
            ),
            (
                "B",
                [
                    ANY,
                    "none found; unreadable; read-only; workspace; full; full after P; under P; read-only after P; P without its name; full under P",
                    "none",
                    "none; P; another; unread",
                    "same",
                ],
            ),
            (
                "C",
                [
                    ANY,
                    PLAIN,
                    "none",
                    "none",
                    "differs; differs, then refuses the mode; differs, then gives none to the mode; refuses the settings; another error; no answer; no such thread",
                ],
            ),
            (
                "C",
                [
                    ANY,
                    DENIED,
                    "none",
                    "P",
                    "under another; refuses the settings",
                ],
            ),
            (
                "D",
                [
                    "none; read-only; workspace",
                    PLAIN,
                    "none",
                    "none",
                    "runs it in more",
                ],
            ),
            (
                "E",
                [
                    "none; read-only; workspace",
                    "none found; read-only; workspace; unreadable",
                    "none; read-only; workspace",
                    "unread",
                    "same",
                ],
            ),
            (
                "E",
                [
                    "none",
                    "none found; unreadable",
                    "none; read-only; workspace; full; none, started in workspace; full, started in workspace",
                    "none",
                    "no such thread",
                ],
            ),
        ] {
            for case in cases(&columns.map(|cell| cell.split("; ").collect())) {
                // Nothing allows more than full access.
                if part == "D" && case.mode() == 2 {
                    continue;
                }
                let rows: Vec<_> = whole_table
                    .iter()
                    .filter(|row| {
                        let [saved, recorded, launch, profile, codex] = &row.columns;
                        row.name.starts_with(part)
                            && saved.contains(&case.saved)
                            && recorded.contains(&case.recorded)
                            && launch.contains(&case.launch)
                            && profile.contains(&case.profile)
                            && codex.contains(&case.codex)
                    })
                    .map(|row| row.name)
                    .collect();
                assert_eq!(rows.len(), 1, "{part}: {case:?} is in {rows:?}");
            }
        }
    }

    #[test]
    fn a_chat_an_agent_started_asks_where_a_path_was_denied() {
        let mode = Some("workspaceWrite");
        // Its mode shows, so that it isn't set in the person's place.
        for (saved, started, shown) in [
            (None, Some("on-request/workspace-write"), mode),
            (mode, None, mode),
            (None, None, Some("readOnly")),
        ] {
            let mut chat = Chat::of(&[under(WORKSPACE, WORK), unreadable()]);
            chat.codex.started_by_agent(started);
            if let Some(mode) = saved {
                chat.codex.await_permission_mode(mode);
            }
            let hello = chat.connect();
            chat.goes_on(hello, &denies("work", "/work/secret"));
            assert!(says(&chat.has_nothing_saved(), AGAIN));
            assert_eq!(chat.shown.as_deref(), shown);
            chat.starts_nothing();
        }
    }

    #[test]
    fn a_path_denied_before_settings_nobody_can_read_still_is() {
        for (config, resumes) in [
            (denies("work", "/work/secret"), true),
            (denies("other", "/work/more"), false),
            (no_profile(), false),
        ] {
            for (saved, arguments) in [(Some("workspaceWrite"), vec![]), (None, vec!["--yolo"])] {
                let records = [under(WORKSPACE, WORK), unreadable()];
                let mut chat = Chat::with(&records, &arguments, false);
                if let Some(mode) = saved {
                    chat.codex.await_permission_mode(mode);
                }
                let hello = chat.connect();
                chat.goes_on(hello, &config);
                if resumes {
                    let params = &chat.last("thread/resume")["params"];
                    assert_eq!(params["permissions"], "work");
                } else {
                    chat.opens_unloaded(0, CHOOSE);
                }
            }
        }
    }

    #[test]
    fn of_several_histories_the_settings_recorded_last_count() {
        let full = || changed(THREAD, "never", FULL, "null");
        let workspace = || changed(THREAD, "on-request", WORKSPACE, "null");
        let full_turn = || turn("never", r#"{"type":"danger-full-access"}"#);
        let without_time = |record: String| {
            record.replace(
                r#""timestamp":"2026-01-02T00:00:00.000Z""#,
                r#""timestamp":null"#,
            )
        };
        let of = |records: [Vec<String>; 2]| {
            let directory = tempfile::tempdir().unwrap();
            let home = directory.path().canonicalize().unwrap();
            for (records, day) in records.iter().zip(["02", "03"]) {
                store(&home, THREAD, day, records, false);
            }
            let recorded = ResumeSettings::recorded(&home, THREAD, false);
            let read = recorded.settings.filter(|_| !recorded.unread);
            (
                read.and_then(|settings| settings.mode()),
                ResumeSettings::of(&home, THREAD, None, Some("yolo")).mode(),
            )
        };
        let (yolo, write) = (Some("yolo"), Some("workspaceWrite"));
        for (one, other, told, opened) in [
            (
                vec![workspace()],
                vec![later(&full()), later(&full_turn())],
                yolo,
                yolo,
            ),
            (vec![full()], vec![later(&workspace())], write, write),
            // Codex ended as it repeated the settings of a chat it reverted.
            (vec![workspace()], vec![later(&full())], write, write),
            // It got to those the chat was given just before.
            (
                vec![workspace(), full()],
                vec![later(&workspace()), later(&full())],
                yolo,
                yolo,
            ),
            // At the same time, or where one doesn't say when.
            (vec![workspace()], vec![full()], write, write),
            (vec![without_time(workspace())], vec![full()], write, write),
            (vec![workspace()], vec![without_time(full())], write, write),
            // One can't be read. The last of it that can still counts.
            (
                vec![workspace()],
                vec![later(&full()), unreadable()],
                None,
                write,
            ),
            (vec![unreadable()], vec![later(&full())], None, yolo),
            // One has none.
            (vec![], vec![full()], yolo, yolo),
            // A turn that goes on after a change can still name the settings
            // from before it.
            (
                vec![full(), later(&turn("on-request", DATA))],
                vec![],
                yolo,
                yolo,
            ),
        ] {
            for records in [[one.clone(), other.clone()], [other, one]] {
                let (recorded, mode) = of(records.clone());
                assert_eq!(recorded.as_deref(), told, "{records:?}");
                assert_eq!(mode.as_deref(), opened, "{records:?}");
            }
        }
    }

    #[test]
    fn a_record_is_read_unless_all_of_it_is_from_before() {
        const SINCE: u64 = 1_767_312_000_000;
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().canonicalize().unwrap();
        assert!(!unrecorded_since(&home, THREAD, SINCE), "nothing is found");

        for day in ["02", "03"] {
            let record = changed(THREAD, "never", FULL, "null");
            store(&home, THREAD, day, &[record], false);
        }
        let rollouts = codex_histories(&home, THREAD).unwrap();
        assert_eq!(rollouts.len(), 2);
        let before = SINCE - 1;
        for (written, since, unrecorded) in [
            ([before, before], SINCE, true),
            ([before, SINCE], SINCE, false),
            ([SINCE + 1, before], SINCE, false),
            // Nothing is known of the mode.
            ([before, before], 0, false),
        ] {
            for (path, written) in rollouts.iter().zip(written) {
                let file = std::fs::File::options().write(true).open(path).unwrap();
                file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_millis(written))
                    .unwrap();
            }
            assert_eq!(
                unrecorded_since(&home, THREAD, since),
                unrecorded,
                "{written:?} {since}"
            );
        }
    }

    #[test]
    fn the_mode_recorded_last_is_told_with_its_time() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().canonicalize().unwrap();
        assert_eq!(recorded_mode(&home, THREAD), None);
        let at = "2026-01-02T00:00:00.000Z";
        for (time, record, mode, told) in [
            (
                at,
                changed(THREAD, "never", FULL, "null"),
                Some("yolo"),
                Some(0),
            ),
            // Rounded up, so that it doesn't pass for earlier than it was.
            (
                "2026-01-02T00:00:00.0001Z",
                changed(THREAD, "on-request", READ_ONLY, "null"),
                Some("readOnly"),
                Some(1),
            ),
            (
                "soon",
                changed(THREAD, "never", FULL, "null"),
                Some("yolo"),
                None,
            ),
            // No mode denies a path.
            (at, under(WORKSPACE, WORK), None, Some(0)),
        ] {
            store(&home, THREAD, "02", &[record.replace(at, time)], false);
            let midnight = at.parse::<Timestamp>().unwrap().as_millisecond();
            let recorded = RecordedMode {
                mode: mode.map(str::to_owned),
                at: told.map(|after| u64::try_from(midnight).unwrap() + after),
            };
            assert_eq!(recorded_mode(&home, THREAD), Some(recorded));
        }
    }

    #[test]
    fn only_full_access_under_a_profile_may_lose_what_that_denies() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().canonicalize().unwrap();
        assert!(!may_lose_denied_paths(&home, THREAD));
        let under_profile = changed(THREAD, "never", &denying(&writes_all()), WORK);
        for (records, loses) in [
            (vec![under_profile.clone()], true),
            // Full access chosen since ended what the profile denied.
            (
                vec![
                    under_profile,
                    later(&changed(THREAD, "never", FULL, "null")),
                ],
                false,
            ),
            // These ask where their profile isn't the one selected.
            (vec![under(WORKSPACE, WORK)], false),
            (vec![under(READ_ONLY, WORK)], false),
        ] {
            store(&home, THREAD, "02", &records, false);
            assert_eq!(may_lose_denied_paths(&home, THREAD), loses, "{records:?}");
        }
    }

    /// The rollout of a reverted chat that ends with the settings it once had.
    #[test]
    fn a_reverted_chat_keeps_the_narrower_settings_with_their_own_time() {
        let full = || changed(THREAD, "never", FULL, "null");
        let read_only = || changed(THREAD, "on-request", READ_ONLY, "null");
        let never = || changed(THREAD, "never", READ_ONLY, "null");
        let asks = || changed(THREAD, "untrusted", FULL, "null");
        let denied = || changed(THREAD, "never", &denying(READ_ONLY), "null");
        let midnight = "2026-01-02T00:00:00Z".parse::<Timestamp>().unwrap();
        let midnight = u64::try_from(midnight.as_millisecond()).unwrap();
        for (before, reverted, mode, hours) in [
            (read_only(), vec![full()], Some("readOnly"), 0),
            // It is the narrower one itself, or as narrow.
            (full(), vec![read_only()], Some("readOnly"), 1),
            (read_only(), vec![read_only()], Some("readOnly"), 1),
            // The approval policy of one and the sandbox of the other.
            (never(), vec![asks()], Some("untrusted/read-only"), 0),
            // A path stays denied, which no mode does.
            (denied(), vec![full()], None, 0),
            // It has both, or was used since.
            (read_only(), vec![full(), full()], Some("yolo"), 1),
            (
                read_only(),
                vec![full(), turn("on-request", DATA)],
                Some("yolo"),
                1,
            ),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let home = directory.path().canonicalize().unwrap();
            let reverted: Vec<_> = reverted.iter().map(|record| later(record)).collect();
            store(&home, THREAD, "02", &[before], false);
            store(&home, THREAD, "03", &reverted, false);
            let recorded = RecordedMode {
                mode: mode.map(str::to_owned),
                at: Some(midnight + hours * 3_600_000),
            };
            assert_eq!(recorded_mode(&home, THREAD), Some(recorded), "{reverted:?}");
        }
    }

    #[test]
    fn a_chat_an_agent_started_has_the_narrower_of_two_modes() {
        let pair = "never/workspace-write";
        for (one, other, both) in [
            (None, None, None),
            (Some("yolo"), None, Some("yolo")),
            (None, Some(pair), Some(pair)),
            (Some("yolo"), Some(pair), Some(pair)),
            (Some("on-request/read-only"), Some("yolo"), Some("readOnly")),
            // A policy alone tells no sandbox.
            (None, Some("never"), None),
        ] {
            assert_eq!(narrower(one, other).as_deref(), both);
        }
    }

    #[test]
    fn a_chat_whose_thread_is_gone_starts_a_new_one_with_the_mode_chosen() {
        // Codex still tells of the thread, but can't load it.
        let mut chat = Chat::of(&narrowed());
        let hello = chat.connect();
        chat.goes_on(hello, &no_profile());
        chat.opens_unloaded(0, CHOOSE);
        let chosen = chat.choose("workspaceWrite");
        chat.goes_on(chosen, &no_profile());
        let missing = format!("no rollout found for thread id {THREAD}");
        chat.refuse("thread/resume", -32600, &missing);
        let params = &chat.last("thread/start")["params"];
        assert_eq!(params["sandbox"], "workspace-write");
        assert_eq!(chat.sent("thread/read").len(), 1);
    }

    #[test]
    fn a_chat_never_used_opens_where_its_queue_tells_so() {
        let mut chat = Chat::with(&[], &["-s", "workspace-write", "-a", "on-request"], false);
        chat.connect();
        chat.reply("thread/goal/get", json!({"goal":null}));
        chat.reply(
            "config/read",
            denies("work", "/work/secret")["result"].clone(),
        );
        let shown = chat.refuse(
            "thread/queue/list",
            -32603,
            &format!("failed to read thread: invalid thread-store request: no rollout found for thread id {THREAD}"),
        );
        let shown = chat.set_up(shown);
        assert!(!says(&shown, UNKNOWN_PROFILE) && !says(&shown, CHOOSE));
        assert_eq!(chat.shown.as_deref(), Some("workspaceWrite"));
        assert!(chat.sent("thread/resume").is_empty());
    }

    #[test]
    fn a_profile_is_the_one_a_chat_had_only_where_it_denies_the_same() {
        let secret = |entries: &str| {
            let denied = r#"{"path":{"type":"path","path":"/work/secret"},"access":"deny"}"#;
            under(WORKSPACE, "null").replace(denied, entries)
        };
        let project = r#"{"path":{"type":"special","value":{"kind":"project_roots","subpath":"secret"}},"access":"deny"}"#;
        let pattern = r#"{"path":{"type":"glob_pattern","pattern":"**/*.env"},"access":"deny"}"#;
        let path = r#"{"path":{"type":"path","path":"/work/secret"},"access":"deny"}"#;
        let profiles = |permissions: Value| {
            json!({"result":{"config":{"default_permissions":"work","permissions":permissions},
                "layers":[]}})
        };
        let extended = profiles(json!({
            "work":{"extends":"base","filesystem":{"/work/more":"deny"}},
            "base":{"extends":":workspace","filesystem":{"/work/secret":"none"}}}));
        let opened = profiles(json!({
            "work":{"extends":"base","filesystem":{"/work/secret":"read"}},
            "base":{"filesystem":{"/work/secret":"deny"}}}));
        // It extends itself.
        let circular = profiles(json!({"work":{"extends":"work"}}));
        for (entries, config, same) in [
            (path, denies("work", "/work/secret"), true),
            (path, extended, true),
            (path, opened, false),
            (path, circular, false),
            (path, denies("work", "/work/other"), false),
            (pattern, denies("work", "/work/secret"), false),
        ] {
            let mut chat = Chat::of(&[secret(entries)]);
            let hello = chat.connect();
            chat.goes_on(hello, &config);
            let resumed = !chat.sent("thread/resume").is_empty();
            assert_eq!(resumed, same, "{entries}: {config}");
        }
        // One of the chat's own folder.
        let mut chat = Chat::after(
            |home| {
                let cwd = format!(r#""cwd":"{}""#, home.display());
                record(
                    home,
                    THREAD,
                    &[secret(project).replace(r#""cwd":"/work""#, &cwd)],
                );
            },
            &[],
            false,
        );
        let within = json!({"work":{"filesystem":{":project_roots":{"secret":"deny"}}}});
        let params = chat.resumes(&profiles(within));
        assert_eq!(profile_of(&params), json!(["work", null]));
    }

    #[test]
    fn a_record_counts_as_cut_off_only_at_the_end() {
        let full = changed(THREAD, "never", FULL, "null");
        let workspace = changed(THREAD, "on-request", WORKSPACE, "null");
        let directory = tempfile::tempdir().unwrap();
        let path = directory
            .path()
            .canonicalize()
            .unwrap()
            .join("rollout.jsonl");
        let recorded = |text: String| {
            std::fs::write(&path, text).unwrap();
            let recorded = ResumeSettings::recorded_in(&path, THREAD, false);
            if recorded.unread {
                return "unreadable".into();
            }
            recorded.settings.unwrap().mode().unwrap()
        };
        assert_eq!(recorded(format!("{full}\n")), "yolo");
        // Codex went on in the line it was cut off in.
        let cut = &workspace[..180];
        assert_eq!(
            recorded(format!("{full}\n{cut}{workspace}\n")),
            "workspaceWrite"
        );
        assert_eq!(recorded(format!("{workspace}\n{cut}{full}\n")), "yolo");
        let message =
            r#"{"timestamp":"2026-01-02T00:00:00.000Z","type":"response_item","payload":{}}"#;
        assert_eq!(recorded(format!("{full}\n{cut}{message}\n")), "yolo");
        // It is whole, but longer than what is read of one.
        let long = "x".repeat(usize::try_from(RECORD_BYTES).unwrap());
        let long = workspace.replace("fixture-model", &long);
        assert_eq!(recorded(format!("{full}\n{long}")), "unreadable");
        // A later one that can be read counts again.
        assert_eq!(recorded(format!("{long}\n{full}\n")), "yolo");
    }

    #[test]
    fn a_compressed_rollout_that_breaks_off_is_one_nobody_can_read() {
        let mut chat = Chat::after(
            |home| {
                let full = changed(THREAD, "never", FULL, "null");
                store(home, THREAD, "02", &[full], true);
                let folder = home.join("sessions/2026/01/02");
                let file = std::fs::read_dir(folder).unwrap().next().unwrap().unwrap();
                let whole = std::fs::read(file.path()).unwrap();
                std::fs::write(file.path(), &whole[..whole.len() - 1]).unwrap();
            },
            &[],
            false,
        );
        let params = chat.resumes(&no_profile());
        assert_eq!(named(&params), json!(["on-request", "read-only", null]));
    }

    #[test]
    fn a_goal_codex_does_not_pause_goes_on_in_full_access() {
        for (profile, goes_on) in [(FULL, true), (WORKSPACE, false)] {
            for refused in [false, true] {
                let approval = if goes_on { "never" } else { "on-request" };
                let mut chat = Chat::of(&[changed(THREAD, approval, profile, "null")]);
                chat.connect();
                chat.reply("thread/goal/get", goal("active"));
                if refused {
                    let step = chat.refuse("thread/goal/set", -32600, "no");
                    let closes = |event: &Event| matches!(event, Event::Error { fatal: true, .. });
                    assert_eq!(step.events.iter().any(closes), !goes_on);
                } else {
                    let id = chat.last("thread/goal/set")["id"].clone();
                    let step = chat.codex.receive(json!({"id":id,"result":goal("active")}));
                    assert_eq!(step.is_ok(), goes_on);
                    if let Ok(step) = step {
                        chat.note(step);
                    }
                }
                assert_eq!(!chat.sent("config/read").is_empty(), goes_on);
            }
        }
    }

    /// Whether or not a mode is still to be set.
    #[test]
    fn a_goal_goes_on_only_within_the_limits_of_a_project_that_is_off() {
        use crate::project_trust::reads_until_chosen;
        let trust = CodexTrust {
            projects: json!({}),
            limits: [("sandbox", "workspace-write")].into(),
            saved: Some(SavedSandbox {
                workspace: [("networkAccess", false)].into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let reads = |step: &Step| step.events.contains(&Event::Item(reads_until_chosen()));
        for (had, approval, roots) in [
            (FULL, "never", &[][..]),
            (WORKSPACE, "on-request", &["/data"][..]),
        ] {
            let chat = || {
                let mut chat = Chat::of(&[changed(THREAD, approval, had, "null")]);
                chat.codex.trust_project(trust.clone());
                chat.connect();
                chat
            };
            // It is paused, and then goes on in no more than the resume named.
            let mut paused = chat();
            paused.reply("thread/goal/get", goal("active"));
            let asked = paused.reply("thread/goal/set", goal("paused"));
            paused.goes_on(asked, &no_profile());
            let mut config = workspace(roots, false, true);
            config["projects"] = json!({});
            let resume = &paused.last("thread/resume")["params"];
            assert_eq!(named(resume), json!([approval, "workspace-write", config]));
            let sandbox = json!({"type":"workspaceWrite","writableRoots":roots});
            let step = paused.opened("idle", told(approval, sandbox));
            assert!(!reads(&step));
            let goes_on = paused.last("thread/goal/set");
            assert_eq!(goes_on["params"]["status"], "active");

            // One that couldn't be read may go on at once.
            let mut unread = chat();
            let asked = unread.refuse("thread/goal/get", -32000, "no");
            unread.goes_on(asked, &no_profile());
            assert_eq!(unread.sent("thread/goal/get").len(), 1);
            let resume = &unread.last("thread/resume")["params"];
            let only = json!([approval, "read-only", {"projects":{}}]);
            assert_eq!(named(resume), only);
            let step = unread.opened("idle", told(approval, json!({"type":"readOnly"})));
            assert!(reads(&step));
            assert!(unread.sent("thread/settings/update").is_empty());
        }
    }

    /// A server goes on without the daemon that started it, and its thread with what
    /// that let it do. The next daemon knows what the project held it to then.
    #[test]
    fn a_chat_on_a_server_that_went_on_is_held_to_its_projects_limits() {
        let projects = json!({"/work":{"trust_level":"untrusted"}});
        let trust = CodexTrust {
            projects: projects.clone(),
            limits: [
                ("approvalPolicy", "on-request"),
                ("sandbox", "workspace-write"),
            ]
            .into(),
            saved: Some(SavedSandbox {
                workspace: [("networkAccess", false)].into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let about = |step: &Step| {
            step.events.iter().any(|event| {
                matches!(event, Event::Item(item) if item.id.starts_with("cagents-project-"))
            })
        };
        let full_access = changed(THREAD, "never", FULL, "null");
        let writes = changed(THREAD, "on-request", WORKSPACE, "null");
        let writing = |online: bool| {
            let roots = ["/data"];
            json!({"type":"workspaceWrite","writableRoots":roots,"networkAccess":online})
        };
        for (had, answer, held) in [
            (
                &full_access,
                full(),
                json!({"approvalPolicy":"on-request","sandboxPolicy":{"type":"workspaceWrite"}}),
            ),
            (
                &writes,
                told("on-request", writing(true)),
                json!({"sandboxPolicy":writing(false)}),
            ),
        ] {
            let mut chat = Chat::kept(std::slice::from_ref(had), &trust, None);
            let subagent = had.replace(THREAD, CHILD);
            record(&chat.home, CHILD, &[subagent]);
            chat.resumes(&no_profile());
            assert!(chat.sent("thread/goal/get").is_empty(), "it runs already");
            chat.reply("skills/list", json!({"data":[]}));
            let mut opened = answer;
            opened["thread"] =
                json!({"id":THREAD,"status":{"type":"idle"},"canAcceptDirectInput":true});
            opened["initialTurnsPage"] = json!({"data":[],"nextCursor":null});
            // It said so as its server started.
            opened["runtimeWorkspaceRoots"] = json!(["/theirs"]);
            let step = chat.reply("thread/resume", opened);
            assert!(!about(&step), "{:?}", step.events);
            assert!(!says(&step, DIFFERS), "{:?}", step.events);
            assert!(!step.events.contains(&Event::Ready(true)));
            let mut update = held;
            update["threadId"] = THREAD.into();
            assert_eq!(chat.updates(), [&update]);
            let step = chat.reply("thread/settings/update", json!({}));
            assert!(step.events.contains(&Event::Ready(true)));

            // What branches off it and what it started are held to them too.
            chat.command(Command::Branch { id: None }).unwrap();
            let fork = chat.last("thread/fork");
            assert_eq!(fork["params"]["config"]["projects"], projects);
            let children = json!([listed(CHILD, THREAD, "notLoaded")]);
            chat.reply("thread/list", json!({"data":children,"nextCursor":null}));
            let child = &chat.last("thread/resume")["params"];
            assert_eq!(child["threadId"], CHILD);
            assert_eq!(child["approvalPolicy"], "on-request");
            assert_eq!(child["sandbox"], "workspace-write");
            assert_eq!(child["config"]["projects"], projects);
            let written = &child["config"]["sandbox_workspace_write"];
            assert_eq!(written["network_access"], false);
        }

        // One that has no more goes on as it is, as does one in the mode that
        // somebody picked for it.
        let reads = changed(THREAD, "on-request", READ_ONLY, "null");
        for (had, picked, answer) in [
            (reads, None, read_only()),
            (full_access, Some("yolo"), full()),
        ] {
            let mut chat = Chat::kept(&[had], &trust, picked);
            chat.resumes(&no_profile());
            let step = chat.opened("idle", answer);
            assert!(!about(&step) && !says(&step, DIFFERS));
            chat.takes_input();
        }
    }

    #[test]
    fn a_chat_never_used_is_resumed_in_the_mode_its_launch_names() {
        let read_only = json!(["on-request", "read-only", null]);
        let full = json!(["never", "danger-full-access", null]);
        for (arguments, asked) in [
            // These don't name all of a mode.
            (vec!["--sandbox", "read-only"], read_only.clone()),
            (vec![], read_only),
            (
                vec!["-a", "never", "-s", "danger-full-access"],
                full.clone(),
            ),
            (vec!["--yolo"], full),
            (
                vec!["-a", "untrusted", "-s", "workspace-write"],
                json!(["untrusted", "workspace-write", workspace(&[], false, true)]),
            ),
        ] {
            let mut chat = Chat::with(&[], &arguments, false);
            assert_eq!(named(&chat.resumes(&no_profile())), asked);
            // Whether or not the project is trusted.
            for level in ["trusted", "untrusted"] {
                let projects = json!({"/work":{"trust_level":level}});
                let mut chat = Chat::with(&[], &arguments, false);
                chat.codex.trust_project(CodexTrust {
                    projects: projects.clone(),
                    modes: [("sandbox", "workspace-write")].into(),
                    ..Default::default()
                });
                let mut asked = asked.clone();
                asked[2]["projects"] = projects;
                assert_eq!(named(&chat.resumes(&no_profile())), asked);
            }
        }
    }

    #[test]
    fn a_used_chat_is_resumed_with_the_settings_codex_recorded_last() {
        let read_only = || changed(THREAD, "on-request", READ_ONLY, "null");
        let widest = changed(THREAD, "never", FULL, "null");
        let unnamed = widest.replace(&format!(r#""thread_id":"{THREAD}","#), "");
        let message = format!(r#"{{"type":"response_item","payload":"{}"#, "x".repeat(400));
        let writes = r#"{"type":"workspace-write","writable_roots":["/data"],"network_access":false,"exclude_tmpdir_env_var":true}"#;
        let full = r#"{"type":"danger-full-access"}"#;
        let asks = json!(["on-request", "read-only", null]);
        let never = json!(["never", "danger-full-access", null]);
        let networked = |approval: &str| {
            json!([
                approval,
                "workspace-write",
                workspace(&["/data"], true, true)
            ])
        };
        for (records, asked) in [
            (
                vec![turn("never", full), turn("on-request", writes)],
                json!([
                    "on-request",
                    "workspace-write",
                    workspace(&["/data"], false, false)
                ]),
            ),
            // A turn's record can be older than a change made during it.
            (vec![read_only(), turn("never", full)], asks.clone()),
            (vec![read_only(), widest.clone()], never.clone()),
            (
                vec![changed(THREAD, "untrusted", WORKSPACE, "null")],
                networked("untrusted"),
            ),
            // The chat this one was branched from.
            (
                vec![
                    turn("on-failure", r#"{"type":"read-only"}"#),
                    changed(PARENT, "never", FULL, "null"),
                ],
                asks.clone(),
            ),
            // One of Codex's own profiles is a sandbox a request can name.
            (
                vec![changed(
                    THREAD,
                    "on-request",
                    WORKSPACE,
                    r#"{"id":":workspace"}"#,
                )],
                networked("on-request"),
            ),
            // A later change that names no thread may be another's.
            (vec![read_only(), unnamed.clone()], asks.clone()),
            (
                vec![
                    unnamed,
                    changed(PARENT, "on-request", READ_ONLY, "null"),
                    widest.clone(),
                ],
                never.clone(),
            ),
            // The last record was cut off as Codex ended, before its kind or
            // after it. The one before is the last that is whole.
            (vec![widest.clone(), widest[..60].to_owned()], never.clone()),
            (
                vec![widest.clone(), widest[..180].to_owned()],
                never.clone(),
            ),
            // One that is whole can't be read, so the launch's mode counts, but
            // no more than the last that can be.
            (vec![widest.clone(), unreadable()], never.clone()),
            (vec![read_only(), unreadable()], asks.clone()),
            (vec![widest, message], never),
        ] {
            // The same goes for a server that already runs.
            for shared in [false, true] {
                let mut chat = Chat::with(&records, &["--yolo"], shared);
                let configured =
                    "sandbox_mode = \"danger-full-access\"\napproval_policy = \"never\"\n";
                std::fs::write(chat.home.join("config.toml"), configured).unwrap();
                let params = chat.resumes(&no_profile());
                assert_eq!(named(&params), asked, "{records:?}");
            }
        }
    }

    #[test]
    fn a_branched_chat_has_the_settings_its_chat_had_last() {
        let of = |thread: &str, approval: &str, profile: &str| {
            changed(thread, approval, profile, "null")
        };
        let narrow = of(PARENT, "on-request", READ_ONLY);
        let narrow_turn = turn("on-request", r#"{"type":"read-only"}"#);
        let full = of(PARENT, "never", FULL);
        let unread = unreadable();
        for (history, own, mode) in [
            // The chat was once narrower.
            (vec![&narrow, &full], None, "yolo"),
            (vec![&narrow, &narrow_turn, &full], None, "yolo"),
            (vec![&unread, &full], None, "yolo"),
            // It is when it is branched.
            (vec![&full, &narrow], None, "readOnly"),
            // The branch was given its own.
            (
                vec![&narrow, &narrow_turn],
                Some(of(THREAD, "never", FULL)),
                "yolo",
            ),
            (
                vec![&full],
                Some(of(THREAD, "on-request", READ_ONLY)),
                "readOnly",
            ),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let home = directory.path().canonicalize().unwrap();
            let mut records = vec![meta(THREAD, Some(PARENT)), meta(PARENT, None)];
            records.extend(history.into_iter().cloned());
            records.extend(own);
            store(&home, THREAD, "02", &records, false);
            let recorded = ResumeSettings::recorded(&home, THREAD, false);
            assert!(!recorded.unread, "{records:?}");
            let opens = recorded.settings.unwrap().mode();
            assert_eq!(opens.as_deref(), Some(mode), "{records:?}");
        }
    }

    /// The rollouts are as Codex writes them. All it copies carries the time of
    /// the copy, as the first settings under the branch's own ID do.
    #[test]
    fn what_a_branch_begins_with_is_not_chosen_for_it() {
        let read_only = |id: &str| changed(id, "on-request", READ_ONLY, "null");
        let never = |id: &str| changed(id, "never", READ_ONLY, "null");
        let workspace = |id: &str| changed(id, "on-request", WORKSPACE, "null");
        let full = |id: &str| changed(id, "never", FULL, "null");
        let unnamed = |record: String| record.replace(&format!(r#""thread_id":"{THREAD}","#), "");
        let read_only_turn = || turn("on-request", r#"{"type":"read-only"}"#);
        let full_turn = || turn("never", r#"{"type":"danger-full-access"}"#);
        let begins = || vec![meta(THREAD, Some(PARENT))];
        let copied = |records: Vec<String>| {
            let mut history = vec![meta(THREAD, Some(PARENT)), meta(PARENT, None)];
            history.extend(records);
            history
        };
        // A branch of a branch, which has the first one's whole rollout.
        let twice = || {
            vec![
                meta(THREAD, Some(PARENT)),
                meta(PARENT, Some(NESTED)),
                meta(NESTED, None),
                read_only_turn(),
                read_only(NESTED),
                never(PARENT),
                workspace(PARENT),
            ]
        };
        let mut subagent = meta(THREAD, Some(PARENT));
        subagent.insert_str(
            subagent.len() - 2,
            &format!(
                r#","parent_thread_id":"{PARENT}","source":{{"subagent":{{"thread_spawn":{{"parent_thread_id":"{PARENT}"}}}}}}"#
            ),
        );
        let (read, write, yolo) = (Some("readOnly"), Some("workspaceWrite"), Some("yolo"));
        for (began, first, since, told) in [
            // Codex can give the branch of a chat in Workspace write less.
            (begins(), never(THREAD), vec![], None),
            (copied(vec![workspace(PARENT)]), never(THREAD), vec![], None),
            // The chat was narrower at the turn that was branched, or before.
            (begins(), read_only(THREAD), vec![], None),
            (
                copied(vec![
                    read_only_turn(),
                    read_only(PARENT),
                    full(PARENT),
                    full_turn(),
                    read_only(PARENT),
                    read_only_turn(),
                ]),
                read_only(THREAD),
                vec![],
                None,
            ),
            (twice(), read_only(THREAD), vec![], None),
            (vec![subagent.clone()], read_only(THREAD), vec![], None),
            // What is chosen for the branch counts, also in the same instant.
            (begins(), full(THREAD), vec![read_only(THREAD)], read),
            (
                copied(vec![full(PARENT), full_turn()]),
                full(THREAD),
                vec![read_only(THREAD)],
                read,
            ),
            (twice(), workspace(THREAD), vec![read_only(THREAD)], read),
            (vec![subagent], full(THREAD), vec![workspace(THREAD)], write),
            (
                copied(vec![read_only(PARENT)]),
                read_only(THREAD),
                vec![full(THREAD)],
                yolo,
            ),
            // So does what it ran with, and what names no thread. Another
            // thread's doesn't.
            (begins(), full(THREAD), vec![read_only_turn()], read),
            (
                begins(),
                full(THREAD),
                vec![unnamed(read_only(THREAD))],
                read,
            ),
            (begins(), full(THREAD), vec![read_only(PARENT)], None),
            // Copied ones that nobody can read, or that name no thread.
            (
                copied(vec![unreadable()]),
                full(THREAD),
                vec![read_only(THREAD)],
                read,
            ),
            (
                copied(vec![unnamed(read_only(THREAD))]),
                full(THREAD),
                vec![],
                None,
            ),
            // None names the branch, so nothing tells what was copied.
            (
                copied(vec![read_only(PARENT)]),
                unnamed(read_only(THREAD)),
                vec![read_only_turn()],
                None,
            ),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let home = directory.path().canonicalize().unwrap();
            let records = [began, vec![first], since].concat();
            record(&home, THREAD, &records);
            // The chat it was made from was changed since.
            record(&home, PARENT, &[later(&read_only(PARENT))]);
            let recorded = recorded_mode(&home, THREAD);
            let mode = recorded.map(|recorded| recorded.mode.unwrap());
            assert_eq!(mode.as_deref(), told, "{records:#?}");
        }
    }

    /// As in any reverted chat, the first settings of the new rollout are those
    /// it once had.
    #[test]
    fn a_reverted_branch_has_what_was_chosen_for_it_before() {
        let begins = || meta(THREAD, Some(PARENT));
        let full = || changed(THREAD, "never", FULL, "null");
        let read_only = || changed(THREAD, "on-request", READ_ONLY, "null");
        for (before, reverted, told) in [
            (vec![full(), read_only()], vec![full()], Some("readOnly")),
            (
                vec![full(), read_only()],
                vec![full(), read_only()],
                Some("readOnly"),
            ),
            (vec![read_only()], vec![read_only()], None),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let home = directory.path().canonicalize().unwrap();
            let before = [vec![begins()], before].concat();
            let reverted = reverted.iter().map(|record| later(record)).collect();
            let reverted = [vec![begins()], reverted].concat();
            store(&home, THREAD, "02", &before, false);
            store(&home, THREAD, "03", &reverted, false);
            let mode = recorded_mode(&home, THREAD).map(|recorded| recorded.mode.unwrap());
            assert_eq!(mode.as_deref(), told, "{reverted:#?}");
        }
    }

    #[test]
    fn a_chat_is_resumed_with_no_more_than_the_mode_saved_for_it() {
        let read_only = json!(["on-request", "read-only", null]);
        let full = json!(["never", "danger-full-access", null]);
        for (records, mode, asked) in [
            (vec![], "yolo", &full),
            (vec![], "readOnly", &read_only),
            (
                vec![changed(THREAD, "never", FULL, "null")],
                "readOnly",
                &read_only,
            ),
            (
                vec![changed(THREAD, "on-request", READ_ONLY, "null")],
                "yolo",
                &read_only,
            ),
            // It goes on without a record that can be read.
            (vec![unreadable()], "yolo", &full),
            (
                vec![unreadable()],
                "workspaceWrite",
                &json!(["on-request", "workspace-write", workspace(&[], false, true)]),
            ),
            (
                vec![
                    changed(THREAD, "on-request", READ_ONLY, "null"),
                    unreadable(),
                ],
                "yolo",
                &read_only,
            ),
            // The mode doesn't tell of folders and network access.
            (
                vec![changed(THREAD, "never", WORKSPACE, "null")],
                "workspaceWrite",
                &json!([
                    "on-request",
                    "workspace-write",
                    workspace(&["/data"], true, true)
                ]),
            ),
        ] {
            let mut chat = Chat::of(&records);
            chat.codex.await_permission_mode(mode);
            assert_eq!(&named(&chat.resumes(&no_profile())), asked, "{mode}");
        }
    }

    /// `record` with `by` as who answers approvals.
    fn reviewed_by(record: &str, by: &str) -> String {
        let field = format!(r#""approvals_reviewer":"{by}","permission_profile""#);
        record.replace(r#""permission_profile""#, &field)
    }

    #[test]
    fn who_answers_approvals_is_named_with_the_rest() {
        let recorded = changed(THREAD, "on-request", READ_ONLY, "null");
        let reviewed = |by: &str| reviewed_by(&recorded, by);
        // Under this one the person answered, whoever was named.
        let on_failure = changed(THREAD, "on-failure", READ_ONLY, "null");
        for (record, asked) in [
            (reviewed("auto_review"), "auto_review"),
            (reviewed("user"), "user"),
            (recorded.clone(), "user"),
            (reviewed_by(&on_failure, "auto_review"), "user"),
        ] {
            let params = Chat::of(&[record]).resumes(&no_profile());
            assert_eq!(params["approvalsReviewer"], asked);
        }
    }

    #[test]
    fn a_chat_codex_opened_with_other_settings_starts_nothing() {
        let with = |key: &str, value: Value| {
            let mut settings = data();
            settings[key] = value;
            settings
        };
        let writes = |root: &str, network: bool| {
            json!({"type":"workspaceWrite","writableRoots":[root],"networkAccess":network,
                "excludeSlashTmp":true})
        };
        for (settings, same) in [
            (data(), true),
            (with("approvalPolicy", json!("untrusted")), false),
            (with("approvalPolicy", json!("never")), false),
            (with("approvalsReviewer", json!("auto_review")), false),
            (with("sandbox", writes("/other", false)), false),
            (with("sandbox", writes("/data", true)), false),
            (
                with(
                    "sandbox",
                    json!({"type":"workspaceWrite","writableRoots":["/data"]}),
                ),
                false,
            ),
            (with("sandbox", json!({"type":"readOnly"})), false),
            (with("sandbox", json!({"type":"externalSandbox"})), false),
            (full(), false),
        ] {
            let mut chat = Chat::of(&[turn("on-request", DATA)]);
            chat.resumes(&no_profile());
            let opened = chat.opened("idle", settings.clone());
            assert_eq!(says(&opened, DIFFERS), !same, "{settings}");
            assert!(chat.updates().is_empty());
            if same {
                chat.command(prompt("Go on")).unwrap();
                assert_eq!(chat.sent("turn/start").len(), 1);
            } else {
                chat.starts_nothing();
            }
        }
    }

    #[test]
    fn a_chat_codex_opened_with_other_settings_is_set_to_its_mode() {
        let writes = || changed(THREAD, "on-request", WORKSPACE, "null");
        let widest = || changed(THREAD, "never", FULL, "null");
        let mut more = told("on-request", json!({"type":"workspaceWrite"}));
        more["sandbox"]["writableRoots"] = json!(["/other"]);
        let mut reviewed = full();
        reviewed["approvalPolicy"] = json!("on-request");
        reviewed["approvalsReviewer"] = json!("auto_review");
        let write = ("on-request", "workspaceWrite");
        let never = ("never", "dangerFullAccess");
        for (record, settings, (approval, sandbox)) in [
            (writes(), read_only(), write),
            (writes(), full(), write),
            (writes(), more, write),
            (widest(), read_only(), never),
            // Nothing asks there.
            (widest(), reviewed, never),
        ] {
            for refused in [false, true] {
                let mut chat = Chat::of(std::slice::from_ref(&record));
                chat.resumes(&no_profile());
                let opened = chat.opened("idle", settings.clone());
                assert!(!says(&opened, DIFFERS), "{settings}");
                if refused {
                    let refused = chat.refuse("thread/settings/update", -32600, "no");
                    assert!(says(&refused, DIFFERS), "{settings}");
                    chat.starts_nothing();
                } else {
                    chat.takes_input_once_in(approval, sandbox);
                }
            }
        }
        // Who answers an approval doesn't matter where nothing asks.
        let mut chat = Chat::of(&[widest()]);
        chat.resumes(&no_profile());
        let mut settings = full();
        settings["approvalsReviewer"] = json!("auto_review");
        chat.opened("idle", settings);
        assert!(chat.updates().is_empty());
        chat.command(prompt("Go on")).unwrap();
        assert_eq!(chat.sent("turn/start").len(), 1);
    }

    #[test]
    fn a_message_waits_for_a_turn_that_runs_in_another_mode() {
        let steer = || Command::Prompt {
            text: "And this".into(),
            attachments: Vec::new(),
            mode: PromptMode::Steer,
        };
        for (settings, same) in [(read_only(), true), (full(), false)] {
            let records = [changed(THREAD, "on-request", READ_ONLY, "null")];
            let mut chat = Chat::with(&records, &[], true);
            chat.resumes(&no_profile());
            chat.opened("active", settings);
            chat.has_nothing_queued();
            chat.tell("turn/started", "inProgress");
            assert_eq!(chat.codex.courier_steers(), same);
            chat.command(steer()).unwrap();
            assert_eq!(chat.sent("turn/steer").len(), usize::from(same));
            if same {
                continue;
            }
            chat.reply("thread/settings/update", json!({}));
            assert!(chat.sent("thread/queue/add").is_empty());
            chat.tell("turn/completed", "completed");
            // Once nothing began by itself for a moment.
            let quiet = chat.codex.outcome_deadline().unwrap();
            let step = chat.codex.expire_outcome(quiet).unwrap();
            chat.note(step);
            assert_eq!(chat.sent("thread/queue/add").len(), 1);
        }
    }

    #[test]
    fn the_mode_codex_opened_a_chat_in_can_be_chosen_to_confirm_it() {
        let mut chat = Chat::of(&[turn("on-request", DATA)]);
        chat.connect();
        // A goal rests from before the thread is loaded.
        chat.reply("thread/goal/get", goal("active"));
        assert_eq!(chat.last("thread/goal/set")["params"]["status"], "paused");
        assert!(chat.sent("config/read").is_empty());
        let paused = chat.reply("thread/goal/set", goal("paused"));
        chat.goes_on(paused, &no_profile());
        let opened = chat.opened("idle", full());
        assert!(says(&opened, DIFFERS) && says(&opened, AGAIN));
        // Its own shows, as none is saved.
        assert_eq!(chat.shown.as_deref(), Some("workspaceWrite"));
        assert!(says(&opened, "The goal goes on once"));
        chat.starts_nothing();
        // Asking for the goal leaves it to go on.
        chat.command(prompt("/goal")).unwrap();
        chat.reply("thread/goal/get", goal("paused"));

        // Refused, it is as before.
        chat.choose("yolo");
        let refused = chat.refuse("thread/settings/update", -32600, "no");
        assert!(says(&refused, DIFFERS));
        chat.starts_nothing();
        assert_eq!(chat.sent("thread/goal/set").len(), 1);

        chat.asked
            .retain(|frame| frame["method"] != "thread/settings/update");
        chat.choose("yolo");
        chat.takes_input_once_in("never", "dangerFullAccess");
        // Codex tells of no change, as there was none.
        assert_eq!(chat.shown.as_deref(), Some("yolo"));
        assert_eq!(chat.last("thread/goal/set")["params"]["status"], "active");
    }

    #[test]
    fn what_waits_for_the_mode_waits_for_a_turn_in_the_one_before_too() {
        // The mode chosen allows less, or just as much.
        for mode in ["readOnly", "yolo"] {
            let mut chat = Chat::of(&[turn("on-request", DATA)]);
            chat.resumes(&no_profile());
            chat.opened("idle", full());
            chat.has_nothing_queued();
            chat.choose(mode);
            chat.command(prompt("Go on")).unwrap();
            chat.tell("turn/started", "inProgress");
            chat.reply("thread/settings/update", json!({}));
            assert!(chat.sent("turn/start").is_empty());
            assert_eq!(chat.command(question()).err().unwrap(), NO_MODE);
            chat.tell("turn/completed", "completed");
            assert_eq!(chat.sent("turn/start").len(), 1, "{mode}");
        }
    }

    #[test]
    fn a_goal_goes_on_once_the_chat_has_its_settings() {
        let mut chat = Chat::of(&[turn("on-request", DATA)]);
        chat.connect();
        chat.reply("thread/goal/get", goal("active"));
        let paused = chat.reply("thread/goal/set", goal("paused"));
        chat.goes_on(paused, &no_profile());
        chat.opened("idle", data());
        assert_eq!(chat.last("thread/goal/set")["params"]["status"], "active");
    }

    #[test]
    fn a_chat_goes_on_under_the_profile_that_denies_it_a_path() {
        let first = under(WORKSPACE, WORK);
        // A mode chosen since leaves the paths denied, and names no profile.
        let since = under(WORKSPACE, "null");
        let cut = first[..180].to_owned();
        for (records, selected, named) in [
            (vec![first.clone()], json!("work"), json!(["work", null])),
            (
                vec![first.clone(), since.clone()],
                json!("work"),
                json!(["work", null]),
            ),
            (
                vec![first.clone(), since, cut],
                json!("work"),
                json!(["work", null]),
            ),
            // It was given up for a sandbox, whose record denies nothing.
            (
                vec![
                    first.clone(),
                    changed(THREAD, "on-request", WORKSPACE, "null"),
                ],
                Value::Null,
                json!([null, "workspace-write"]),
            ),
        ] {
            let params = Chat::of(&records).resumes(&selects(selected));
            assert_eq!(profile_of(&params), named, "{records:?}");
        }

        // Codex opens it under that one, whatever that lets be written now, or
        // under another.
        for (active, same) in [("work", true), ("other", false)] {
            let mut chat = Chat::of(std::slice::from_ref(&first));
            chat.resumes(&selects(json!("work")));
            assert!(chat.sent("thread/queue/list").is_empty());
            let mut settings = told_under(active);
            settings["sandbox"]["writableRoots"] = json!(["/new"]);
            let opened = chat.opened("idle", settings);
            assert_eq!(says(&opened, DIFFERS), !same);
            assert!(chat.updates().is_empty());
        }
    }

    #[test]
    fn a_chat_gets_its_mode_under_its_profile_before_it_takes_input() {
        let own = WORKSPACE
            .replace(r#","access":"write"}]}"#, r#","access":"read"}]}"#)
            .replace("enabled", "restricted");
        let [profile, read_only] = narrowed();
        let workspace = under(&own, "null");
        for (records, sandbox) in [
            (vec![profile.clone(), read_only.clone()], "readOnly"),
            // The profile was only named on the way to the mode.
            (
                vec![profile.clone(), read_only, profile.clone()],
                "readOnly",
            ),
            (vec![profile.clone(), workspace.clone()], "workspaceWrite"),
            (vec![profile.clone(), workspace, profile], "workspaceWrite"),
        ] {
            let mut chat = Chat::of(&records);
            let params = chat.resumes(&selects(json!("work")));
            assert_eq!(profile_of(&params), json!(["work", null]));
            let opened = chat.opened("idle", told_under("work"));
            // Neither the profile's mode shows, nor the chat's before it is there.
            assert_eq!(chat.shown, None);
            assert!(!says(&opened, DIFFERS));
            chat.takes_input_once_in("on-request", sandbox);
        }
    }

    #[test]
    fn a_read_only_chat_is_resumed_without_network_access() {
        let networked = READ_ONLY.replace("\"restricted\"}", "\"enabled\"}");
        for network in [false, true] {
            let mut chat = Chat::of(&[changed(THREAD, "on-request", &networked, "null")]);
            let params = chat.resumes(&no_profile());
            assert_eq!(named(&params), json!(["on-request", "read-only", null]));
            let sandbox = json!({"type":"readOnly","networkAccess":network});
            let opened = chat.opened("idle", told("on-request", sandbox));
            assert!(!says(&opened, DIFFERS));
            if network {
                chat.takes_input_once_in("on-request", "readOnly");
            } else {
                assert!(chat.updates().is_empty());
            }
        }
    }

    #[test]
    fn a_chat_in_full_access_goes_on_without_a_profile() {
        let unread = || json!({"error":{"code":-32603,"message":"failed to read config"}});
        let never = json!(["never", "danger-full-access", null]);
        let since = changed(THREAD, "never", FULL, "null");
        for config in [unread(), no_profile(), selects(json!("other"))] {
            let mut chat = Chat::of(&[under(WORKSPACE, WORK), since.clone()]);
            assert_eq!(named(&chat.resumes(&config)), never);
            // What is queued runs in that mode too.
            assert!(chat.sent("thread/queue/list").is_empty());
            let opened = chat.opened("idle", full());
            assert!(!says(&opened, WITHOUT_PROFILE) && !says(&opened, DIFFERS));
            chat.command(prompt("Go on")).unwrap();
            assert_eq!(chat.sent("turn/start").len(), 1);
        }

        // Its profile denied a path, and can't be had.
        let denied = changed(THREAD, "never", &denying(&writes_all()), WORK);
        for config in [unread(), no_profile(), selects(json!("other"))] {
            let mut chat = Chat::of(std::slice::from_ref(&denied));
            let hello = chat.connect();
            let asked = chat.goes_on(hello, &config);
            assert!(says(&asked, WITHOUT_PROFILE));
            assert_eq!(named(&chat.last("thread/resume")["params"]), never);
        }
        let mut chat = Chat::of(&[denied]);
        let params = chat.resumes(&selects(json!("work")));
        assert_eq!(profile_of(&params), json!(["work", null]));
        let gone = "default_permissions refers to undefined profile `work`: permission";
        let step = chat.refuse("thread/resume", -32600, gone);
        assert!(says(&step, WITHOUT_PROFILE));
        assert_eq!(named(&chat.last("thread/resume")["params"]), never);
    }

    #[test]
    fn a_chat_whose_goal_is_not_known_opens_without_loading_its_thread() {
        // Where Codex has nothing of the thread, it has no goal either.
        for (message, loads) in [
            ("internal error".to_owned(), false),
            (format!("thread not found: {THREAD}"), true),
        ] {
            let mut chat = Chat::of(&narrowed());
            chat.connect();
            let step = chat.refuse("thread/goal/get", -32600, &message);
            chat.goes_on(step, &selects(json!("work")));
            if loads {
                assert_eq!(chat.sent("thread/resume").len(), 1);
            } else {
                chat.opens_unloaded(0, GOAL_UNREAD);
            }
        }
    }

    #[test]
    fn a_chat_that_only_shows_its_thread_resumes_no_subagent() {
        let mut chat = Chat::of(&narrowed());
        let hello = chat.connect();
        chat.goes_on(hello, &no_profile());
        let turns = json!([{"id":"turn","status":"completed","items":[{
            "type":"collabAgentToolCall","id":"spawn","tool":"spawnAgent","status":"completed",
            "senderThreadId":THREAD,"receiverThreadIds":[CHILD],"prompt":"Look",
            "agentsStates":{CHILD:{"status":"completed"}}}]}]);
        chat.opens_unloaded_on(turns, 0, "profile “work”");
        assert!(chat.sent("thread/resume").is_empty());
    }

    #[test]
    fn a_chat_with_a_queued_message_opens_without_loading_its_thread() {
        for shared in [false, true] {
            let mut chat = Chat::with(&narrowed(), &[], shared);
            chat.connect();
            chat.reply("thread/goal/get", json!({"goal":null}));
            chat.reply("config/read", selects(json!("work"))["result"].clone());
            let queue = json!({"data":[{"id":"one","input":[]}],"nextCursor":null});
            chat.reply("thread/queue/list", queue.clone());
            chat.opens_unloaded(0, QUEUED);

            // A choice leads on, with the message where it is.
            chat.choose("readOnly");
            chat.reply("thread/goal/get", json!({"goal":null}));
            chat.reply("config/read", selects(json!("work"))["result"].clone());
            let step = chat.reply("thread/queue/list", queue);
            assert!(says(&step, WITHOUT_PROFILE));
            let params = &chat.last("thread/resume")["params"];
            assert_eq!(named(params), json!(["on-request", "read-only", null]));
            assert!(params["permissions"].is_null());
            let opened = chat.opened("idle", read_only());
            assert!(!says(&opened, DIFFERS));
            chat.command(prompt("Go on")).unwrap();
            assert_eq!(chat.sent("turn/start").len(), 1);
        }
    }

    #[test]
    fn a_chat_whose_profile_is_not_known_opens_without_loading_its_thread() {
        let unread = json!({"error":{"code":-32603,"message":"failed to read config"}});
        let known = narrowed().to_vec();
        let unnamed = vec![under(WORKSPACE, "null")];
        for (records, config, why) in [
            (&known, selects(json!("other")), "profile “work”"),
            (&known, no_profile(), "profile “work”"),
            (&known, unread, PROFILE_UNREAD),
            (&unnamed, selects(json!("other")), "a permission profile"),
            (
                &unnamed,
                selects(json!(":workspace")),
                "a permission profile",
            ),
        ] {
            let mut chat = Chat::of(records);
            let hello = chat.connect();
            chat.goes_on(hello, &config);
            chat.opens_unloaded(0, why);
            chat.has_nothing_queued();

            // The mode the person chooses goes with what is selected now.
            let chosen = chat.choose("readOnly");
            chat.goes_on(chosen, &selects(json!("other")));
            let params = &chat.last("thread/resume")["params"];
            assert_eq!(profile_of(params), json!(["other", null]));
            chat.opened("idle", told_under("other"));
            chat.takes_input_once_in("on-request", "readOnly");
        }
    }

    #[test]
    fn a_choice_of_mode_goes_on_where_the_configuration_cannot_be_read() {
        let unread = json!({"error":{"code":-32603,"message":"failed to read config"}});
        for (mode, asked, settings) in [
            (
                "readOnly",
                json!(["on-request", "read-only", null]),
                read_only(),
            ),
            ("yolo", json!(["never", "danger-full-access", null]), full()),
        ] {
            let mut chat = Chat::of(&[changed(THREAD, "on-request", READ_ONLY, "null")]);
            let hello = chat.connect();
            chat.goes_on(hello, &unread);
            chat.opens_unloaded(0, PROFILE_UNREAD);

            let chosen = chat.choose(mode);
            let step = chat.goes_on(chosen, &unread);
            // Full access has no use for one.
            assert_eq!(says(&step, UNKNOWN_PROFILE), mode == "readOnly");
            assert_eq!(named(&chat.last("thread/resume")["params"]), asked);
            let opened = chat.opened("idle", settings);
            assert!(!says(&opened, DIFFERS));
            chat.command(prompt("Go on")).unwrap();
            assert_eq!(chat.sent("turn/start").len(), 1);
        }
    }

    #[test]
    fn a_chat_codex_has_nothing_of_opens_and_starts_with_the_mode_chosen() {
        let mut chat = Chat::of(&[]);
        chat.resumes(&no_profile());
        let shown = chat.has_nothing_saved();
        assert!(says(&shown, UNSAVED));
        assert!(chat.sent("thread/turns/list").is_empty());
        chat.starts_nothing();

        let chosen = chat.choose("workspaceWrite");
        chat.goes_on(chosen, &no_profile());
        let params = &chat.last("thread/start")["params"];
        assert_eq!(
            named(params),
            json!(["on-request", "workspace-write", workspace(&[], false, true)])
        );
        let mut settings = told("on-request", json!({"type":"workspaceWrite"}));
        settings["thread"] =
            json!({"id":CHILD,"status":{"type":"idle"},"canAcceptDirectInput":true});
        let step = chat.reply("thread/start", settings);
        let opened = chat.set_up(step);
        let session = |event: &Event| matches!(event, Event::Session { id, .. } if id == CHILD);
        assert!(opened.events.iter().any(session) && !says(&opened, DIFFERS));
        chat.command(prompt("Go on")).unwrap();
        assert_eq!(chat.last("turn/start")["params"]["threadId"], CHILD);
    }

    #[test]
    fn a_chat_codex_has_nothing_of_starts_in_its_mode_with_the_first_message() {
        let writes = ("on-request", "workspace-write", "workspaceWrite");
        for (arguments, saved, (approval, sandbox, kind)) in [
            (
                vec!["--yolo"],
                None,
                ("never", "danger-full-access", "dangerFullAccess"),
            ),
            (vec!["--yolo"], Some("workspaceWrite"), writes),
            (vec![], Some("workspaceWrite"), writes),
        ] {
            let mut chat = Chat::with(&[], &arguments, false);
            if let Some(mode) = saved {
                chat.codex.await_permission_mode(mode);
            }
            chat.resumes(&no_profile());
            let shown = chat.has_nothing_saved();
            assert!(!says(&shown, UNSAVED));
            assert!(!chat.codex.thread_loaded());
            assert!(chat.sent("thread/start").is_empty());

            let step = chat.command(prompt("Go on")).unwrap();
            chat.goes_on(step, &no_profile());
            let params = &chat.last("thread/start")["params"];
            assert_eq!(params["approvalPolicy"], approval);
            assert_eq!(params["sandbox"], sandbox);
            assert!(chat.sent("turn/start").is_empty());
            let mut settings = told(approval, json!({"type":kind}));
            settings["thread"] =
                json!({"id":CHILD,"status":{"type":"idle"},"canAcceptDirectInput":true});
            let step = chat.reply("thread/start", settings);
            chat.set_up(step);
            assert!(chat.codex.thread_loaded());
            chat.reply("thread/settings/update", json!({}));
            let turns = chat.sent("turn/start");
            assert_eq!(turns.len(), 1);
            assert_eq!(turns[0]["params"]["threadId"], CHILD);
        }
    }

    /// What a Codex without the policy `on-failure` answers where a thread is
    /// asked for with it.
    const NO_ON_FAILURE: &str = "Invalid request: unknown variant `on-failure`, expected one of `untrusted`, `on-request`, `granular`, `never`";

    #[test]
    fn a_chat_saved_with_on_failure_is_resumed_with_on_request_where_codex_refuses_that() {
        let mut chat = Chat::of(&[]);
        chat.codex
            .await_permission_mode("on-failure/workspace-write");
        let first = chat.resumes(&no_profile());
        let asked =
            |approval: &str| json!([approval, "workspace-write", workspace(&[], false, true)]);
        assert_eq!(named(&first), asked("on-failure"));

        let refused = chat.refuse("thread/resume", -32600, NO_ON_FAILURE);
        assert!(refused.events.is_empty());
        assert_eq!(chat.sent("thread/resume").len(), 2);
        let second = chat.last("thread/resume")["params"].clone();
        assert_eq!(named(&second), asked("on-request"));
        assert_eq!(second["approvalsReviewer"], "user");
        let opened = chat.opened("idle", told("on-request", json!({"type":"workspaceWrite"})));
        assert!(says(&opened, "“Workspace write, ask on failure”"));
        assert!(says(&opened, "“Workspace write” instead"));
        assert!(!says(&opened, CHOOSE) && !says(&opened, DIFFERS));
        assert_eq!(chat.shown.as_deref(), Some("workspaceWrite"));
        chat.takes_input();
    }

    /// Codex's own reviewer answers under `on-request`, and never did under
    /// `on-failure`.
    #[test]
    fn settings_that_leave_on_failure_have_the_person_answer() {
        let of = |approval: &str| {
            let policy = json!({"type":"workspace-write"});
            ResumeSettings::of_policy(&json!(approval), &json!("auto_review"), &policy, &[])
        };
        let mut settings = of("on-failure");
        assert!(settings.leave_on_failure().is_some());
        assert_eq!(
            (settings.approval, settings.reviewer),
            (json!("on-request"), json!("user"))
        );
        let mut settings = of("on-request");
        assert!(settings.leave_on_failure().is_none());
        assert_eq!(settings.reviewer, "auto_review");
    }

    #[test]
    fn a_chat_never_used_starts_with_on_request_where_codex_refuses_on_failure() {
        let mut chat = Chat::of(&[]);
        chat.codex.await_permission_mode("on-failure/read-only");
        chat.resumes(&no_profile());
        chat.refuse("thread/resume", -32600, NO_ON_FAILURE);
        chat.has_nothing_saved();
        assert_eq!(chat.shown.as_deref(), Some("readOnly"));

        // The same where Codex refuses it only as the first message starts one.
        let mut chat = Chat::of(&[]);
        chat.codex.await_permission_mode("on-failure/read-only");
        chat.resumes(&no_profile());
        chat.has_nothing_saved();
        assert_eq!(chat.shown.as_deref(), Some("on-failure/read-only"));
        chat.starts_anew(&no_profile());
        let refused = chat.refuse("thread/start", -32600, NO_ON_FAILURE);
        assert!(refused.prompt_acknowledgement.is_none());
        let start = chat.last("thread/start");
        assert_eq!(start["params"]["approvalPolicy"], "on-request");
        assert_eq!(start["params"]["sandbox"], "read-only");
        let mut settings = read_only();
        settings["thread"] =
            json!({"id":CHILD,"status":{"type":"idle"},"canAcceptDirectInput":true});
        let step = chat.reply("thread/start", settings);
        let opened = chat.set_up(step);
        assert!(says(&opened, "“Read only, ask on failure”"));
        // The message that waited goes out, and nothing asks for `on-failure`.
        for update in chat.updates() {
            assert_eq!(update["approvalPolicy"], "on-request");
        }
        chat.reply("thread/settings/update", json!({}));
        let turns = chat.sent("turn/start");
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0]["params"]["threadId"], CHILD);
    }

    #[test]
    fn a_trusted_projects_profile_comes_before_the_accounts() {
        let config = json!({"result":{"config":{"default_permissions":"account"},"layers":[
            {"name":{"type":"project"},"disabledReason":"not trusted",
                "config":{"default_permissions":"project"}},
            {"name":{"type":"user"},"config":{"default_permissions":"account"}},
        ]}});
        for (level, named) in [("trusted", "project"), ("untrusted", "account")] {
            let mut chat = Chat::of(&[changed(THREAD, "on-request", WORKSPACE, "null")]);
            chat.codex.trust_project(CodexTrust {
                projects: json!({"/work":{"trust_level":level}}),
                ..Default::default()
            });
            assert_eq!(profile_of(&chat.resumes(&config)), json!([named, null]));
        }
    }

    #[test]
    fn a_chat_whose_settings_codex_refuses_opens_without_loading_its_thread() {
        const GONE: &str = "default_permissions refers to undefined profile `work`: permission";
        for (records, config, refusal) in [
            (
                vec![changed(THREAD, "never", FULL, "null")],
                no_profile(),
                DISALLOWED,
            ),
            (narrowed().to_vec(), selects(json!("work")), GONE),
        ] {
            let mut chat = Chat::of(&records);
            chat.resumes(&config);
            chat.refuse("thread/resume", -32600, refusal);
            chat.opens_unloaded(1, refusal);
        }

        // Any other error says nothing of them, and closes it.
        for (code, message) in [
            (-32001, "Server overloaded; retry later."),
            (
                -32600,
                "thread is closing; retry thread/resume after the thread is closed",
            ),
            (
                -32600,
                "failed to load configuration: invalid type: integer `7`",
            ),
            (-32600, ARCHIVED),
        ] {
            let mut chat = Chat::of(&[]);
            chat.resumes(&no_profile());
            let step = chat.refuse("thread/resume", code, message);
            let closes = |event: &Event| matches!(event, Event::Error { fatal: true, .. });
            assert!(step.writes.is_empty() && says(&step, message));
            assert!(step.events.iter().any(closes), "{message}");
        }
    }

    const ARCHIVED: &str = "session 019c0000-0000-7000-8000-000000000001 is archived. Run `codex unarchive 019c0000-0000-7000-8000-000000000001` to unarchive it first.";
    /// What the process that made a fork tells of one it can have left archived.
    const ARCHIVED_FORK: &str = r#"{"goal":null,"profile":null,"unarchive":true}"#;

    /// A chat that Codex keeps archived, with these `records`.
    fn archived(records: &[String]) -> Chat {
        let stores = |home: &Path| {
            record(home, THREAD, records);
            let archive = home.join("archived_sessions");
            std::fs::create_dir(&archive).unwrap();
            let name = format!("rollout-2026-01-02T00-00-00-{THREAD}.jsonl");
            let saved = home.join("sessions/2026/01/02").join(&name);
            std::fs::rename(saved, archive.join(name)).unwrap();
        };
        Chat::after(stores, &[], false)
    }

    fn closes(step: &Step) -> bool {
        let closes = |event: &Event| matches!(event, Event::Error { fatal: true, .. });
        step.events.iter().any(closes)
    }

    #[test]
    fn a_fork_left_archived_opens_in_its_mode_after_it_is_brought_back() {
        let told_left = |step: &Step| {
            step.events.iter().rev().find_map(|event| match event {
                Event::LeftToDo(left) => Some(left.clone()),
                _ => None,
            })
        };
        // The mode is the one saved for it, or what Codex recorded.
        for (saved, recorded) in [(Some("readOnly"), WORKSPACE), (None, READ_ONLY)] {
            let mut chat = archived(&[changed(THREAD, "on-request", recorded, "null")]);
            if let Some(mode) = saved {
                chat.codex.await_permission_mode(mode);
            }
            chat.codex.take_over(ARCHIVED_FORK);
            let asked = chat.resumes(&no_profile());
            assert_eq!(asked["sandbox"], "read-only");
            let refused = chat.refuse("thread/resume", -32600, ARCHIVED);
            assert!(!closes(&refused));
            assert_eq!(refused.writes.len(), 1);
            let unarchive = chat.last("thread/unarchive");
            assert_eq!(unarchive["params"], json!({"threadId":THREAD}));

            let back = chat.reply("thread/unarchive", json!({}));
            assert_eq!(back.writes.len(), 1);
            assert_eq!(chat.sent("thread/resume").len(), 2);
            assert_eq!(chat.last("thread/resume")["params"], asked);
            let opened = chat.opened("idle", told("on-request", json!({"type":"readOnly"})));
            assert_eq!(chat.shown.as_deref(), Some("readOnly"));
            assert_eq!(chat.sent("thread/unarchive").len(), 1);
            // The next process leaves it as it finds it.
            assert_eq!(told_left(&opened).as_deref(), Some(""));
        }

        // One that wasn't archived after all is open as well.
        let mut chat = Chat::of(&[changed(THREAD, "on-request", READ_ONLY, "null")]);
        chat.codex.take_over(ARCHIVED_FORK);
        chat.resumes(&no_profile());
        let opened = chat.opened("idle", told("on-request", json!({"type":"readOnly"})));
        assert_eq!(told_left(&opened).as_deref(), Some(""));
        assert!(chat.sent("thread/unarchive").is_empty());
    }

    #[test]
    fn an_archived_fork_is_brought_back_once_and_no_other_chat_is() {
        let records = [changed(THREAD, "on-request", READ_ONLY, "null")];
        // Codex doesn't open it even so, or doesn't bring it back.
        let mut chat = archived(&records);
        chat.codex.take_over(ARCHIVED_FORK);
        chat.resumes(&no_profile());
        chat.refuse("thread/resume", -32600, ARCHIVED);
        chat.reply("thread/unarchive", json!({}));
        let again = chat.refuse("thread/resume", -32600, ARCHIVED);
        assert!(again.writes.is_empty() && closes(&again) && says(&again, ARCHIVED));

        let mut chat = archived(&records);
        chat.codex.take_over(ARCHIVED_FORK);
        chat.resumes(&no_profile());
        chat.refuse("thread/resume", -32600, ARCHIVED);
        let kept = chat.refuse("thread/unarchive", -32600, "no archived rollout found");
        assert!(kept.writes.is_empty() && closes(&kept));
        assert!(says(&kept, "no archived rollout found"));

        // Its goal is read again too, before anything else is asked.
        let mut chat = archived(&records);
        chat.codex.take_over(ARCHIVED_FORK);
        chat.connect();
        let refused = chat.refuse("thread/goal/get", -32600, ARCHIVED);
        assert_eq!(refused.writes.len(), 1);
        let back = chat.reply("thread/unarchive", json!({}));
        assert_eq!(back.writes.len(), 1);
        assert_eq!(chat.sent("thread/goal/get").len(), 2);

        // Of these nobody told that cagents archived them.
        for left in [
            None,
            Some(r#"{"goal":null,"profile":{"id":"work"}}"#),
            Some(r#"{"goal":{"createdAt":7,"objective":"Fix the build"},"profile":null}"#),
        ] {
            let mut chat = archived(&records);
            if let Some(left) = left {
                chat.codex.take_over(left);
            }
            chat.resumes(&no_profile());
            let refused = chat.refuse("thread/resume", -32600, ARCHIVED);
            assert!(refused.writes.is_empty() && closes(&refused), "{left:?}");
        }
    }

    #[test]
    fn the_narrower_of_two_settings_has_only_what_both_have() {
        let policy = |approval: &str, sandbox: Value| {
            ResumeSettings::of_policy(&approval.into(), &"user".into(), &sandbox, &[])
        };
        let named = |settings: ResumeSettings| {
            let mut params = json!({});
            settings.name_in(&mut params);
            params
        };
        let wide = policy(
            "on-request",
            json!({"type":"workspaceWrite","writableRoots":["/data","/other"],"networkAccess":true}),
        );
        let narrow = policy(
            "untrusted",
            json!({"type":"workspaceWrite","writableRoots":["/data"],"excludeSlashTmp":true}),
        );
        let both = json!({"approvalPolicy":"untrusted","approvalsReviewer":"user","sandbox":"workspace-write",
            "config":{"sandbox_workspace_write":{"writable_roots":["/data"],"network_access":false,
                "exclude_tmpdir_env_var":false,"exclude_slash_tmp":true}}});
        assert_eq!(named(wide.clone().at_most(narrow.clone())), both);
        assert_eq!(named(narrow.at_most(wide.clone())), both);
        // Of full access it keeps all of its own.
        let full = policy("never", json!({"type":"dangerFullAccess"}));
        assert_eq!(
            named(full.clone().at_most(wide.clone())),
            named(wide.clone())
        );
        assert_eq!(named(wide.clone().at_most(full)), named(wide.clone()));

        // What either denies stays denied, and both have to be known.
        let read_only = || ResumeSettings::of_mode("on-request", "readOnly");
        let profiled = || wide.clone().under(&"work".into(), true);
        for settings in [
            profiled().at_most(read_only()),
            read_only().at_most(profiled()),
            wide.clone().at_most(profiled()),
        ] {
            assert_eq!(named(settings)["permissions"], "work");
        }
        // The person answers where they do in either.
        let reviewed = |by: &str| {
            let sandbox = json!({"type":"readOnly"});
            ResumeSettings::of_policy(&"on-request".into(), &by.into(), &sandbox, &[])
        };
        for (one, other, both) in [
            ("auto_review", "user", "user"),
            ("user", "auto_review", "user"),
            ("auto_review", "auto_review", "auto_review"),
        ] {
            let settings = reviewed(one).at_most(reviewed(other));
            assert_eq!(settings.reviewer, both);
        }
        // A mode doesn't tell.
        let within = reviewed("auto_review").within("on-request", "readOnly");
        assert_eq!(within.reviewer, "auto_review");

        let unknown = || ResumeSettings::of_record(&Value::Null);
        assert!(read_only().at_most(wide.clone()).known);
        assert!(!read_only().at_most(unknown()).known);
        assert!(!unknown().at_most(read_only()).known);
    }

    #[test]
    fn a_chat_already_loaded_keeps_its_settings_where_none_are_recorded() {
        let recorded = vec![changed(THREAD, "on-request", READ_ONLY, "null")];
        for (records, status, keeps) in [
            (vec![], "idle", true),
            (recorded.clone(), "idle", false),
            (recorded, "active", false),
        ] {
            let mut chat = Chat::with(&records, &[], true);
            chat.resumes(&no_profile());
            let opened = chat.opened(status, full());
            assert!(!says(&opened, DIFFERS));
            assert_eq!(chat.updates().is_empty(), keeps, "{status}");
            assert_eq!(chat.shown.as_deref(), keeps.then_some("yolo"), "{status}");
        }
    }

    fn listed(id: &str, parent: &str, status: &str) -> Value {
        json!({"id":id,"parentThreadId":parent,"status":{"type":status}})
    }

    #[test]
    fn a_subagent_goes_on_with_its_own_settings_within_the_chats() {
        let writes = json!(["on-request", "workspace-write"]);
        for (records, asked) in [
            (
                vec![changed(CHILD, "on-request", READ_ONLY, "null")],
                json!(["on-request", "read-only"]),
            ),
            (vec![], writes.clone()),
            (vec![changed(CHILD, "never", FULL, "null")], writes.clone()),
            (vec![unreadable()], json!(["on-request", "read-only"])),
        ] {
            let nested: Vec<_> = records
                .iter()
                .map(|line| line.replace(CHILD, NESTED))
                .collect();
            // One that is loaded takes them up where nothing follows it.
            for (shared, status) in [
                (false, "notLoaded"),
                (true, "notLoaded"),
                (true, "idle"),
                (false, "idle"),
            ] {
                let mut chat = Chat::with(&[turn("on-request", DATA)], &[], shared);
                record(&chat.home, CHILD, &records);
                record(&chat.home, NESTED, &nested);
                chat.resumes(&no_profile());
                chat.opened("idle", data());
                let children = [listed(NESTED, CHILD, status), listed(CHILD, THREAD, status)];
                let step = chat.reply("thread/list", json!({"data":children,"nextCursor":null}));
                // A nested one waits for its parent.
                let first = step
                    .writes
                    .iter()
                    .find(|frame| frame["method"] == "thread/resume")
                    .unwrap();
                let reply = json!({"id":first["id"],"result":{
                    "thread":{"id":first["params"]["threadId"],"status":{"type":"idle"}},
                    "initialTurnsPage":{"data":[],"nextCursor":null}}});
                chat.receive(reply);
                let resumed = &chat.sent("thread/resume")[1..];
                assert_eq!(resumed.len(), 2);
                for frame in resumed {
                    let params = &frame["params"];
                    let named = json!([params["approvalPolicy"], params["sandbox"]]);
                    assert_eq!(named, asked, "{status}: {records:?}");
                }
            }
        }
    }

    #[test]
    fn a_subagent_has_its_chats_settings_where_the_search_for_its_own_fails() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().canonicalize().unwrap();
        record(
            &home,
            CHILD,
            &[changed(CHILD, "on-request", READ_ONLY, "null")],
        );
        let limit = || ResumeSettings::named("yolo").unwrap();
        let own = ResumeSettings::of_child(&home, CHILD, limit());
        assert_eq!(own.mode().as_deref(), Some("readOnly"));
        links_sessions(&home);
        let own = ResumeSettings::of_child(&home, CHILD, limit());
        assert_eq!(own.mode().as_deref(), Some("yolo"));
    }

    #[test]
    fn a_subagent_goes_on_under_the_profile_of_its_chat() {
        let of_child = |profile: &str, named: &str| under(profile, named).replace(THREAD, CHILD);
        let resumes_child = |records: &[String], opened: Value, status: &str| {
            let mut chat = Chat::of(&[under(WORKSPACE, WORK)]);
            record(&chat.home, CHILD, records);
            chat.resumes(&selects(json!("work")));
            chat.opened("idle", opened);
            let children = json!([listed(CHILD, THREAD, status)]);
            let step = chat.reply("thread/list", json!({"data":children,"nextCursor":null}));
            (chat, step)
        };
        let tells = |step: &Step, text: &str| format!("{:?}", step.events).contains(text);
        let own = [of_child(WORKSPACE, WORK)];
        let (mut chat, _) = resumes_child(&own, told_under("work"), "notLoaded");
        let params = &chat.last("thread/resume")["params"];
        assert_eq!(params["threadId"], CHILD);
        assert_eq!(profile_of(params), json!(["work", null]));
        // It is compared as its chat was.
        let mut other = told_under("other");
        other["thread"] = json!({"id":CHILD,"status":{"type":"idle"}});
        other["initialTurnsPage"] = json!({"data":[],"nextCursor":null});
        let step = chat.reply("thread/resume", other);
        assert!(tells(&step, CHILD_DIFFERS));

        // One whose mode a resume can't name isn't resumed, and says so: its
        // chat's mode was changed after or before it began, it had another
        // profile, or the chat's own isn't confirmed.
        for (records, opened) in [
            (
                vec![of_child(WORKSPACE, WORK), of_child(READ_ONLY, "null")],
                "work",
            ),
            (vec![of_child(READ_ONLY, "null")], "work"),
            (vec![of_child(WORKSPACE, r#"{"id":"other"}"#)], "work"),
            (own.to_vec(), "other"),
        ] {
            for status in ["notLoaded", "idle"] {
                let (chat, step) = resumes_child(&records, told_under(opened), status);
                assert_eq!(chat.sent("thread/resume").len(), 1);
                assert!(tells(&step, CHILD_NOT_RESUMED), "{status}: {records:?}");
            }
        }
    }
}
