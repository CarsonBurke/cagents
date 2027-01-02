//! The permission mode and the model a conversation had last, as its
//! provider's own record of it says: for a chat from before cagents kept its
//! mode itself, and for one that is only read.

use super::{json_lines::Lines, saved_path};
use crate::{
    agent::Provider,
    agent_execution::permission::{ClaudeLine, allows_no_more, codex_launch, read_claude_line},
    chat::{
        Launch,
        permission_mode::{draft_modes, meaning, spec_mode},
    },
};
use serde_json::Value;
use std::{
    collections::HashSet,
    fs::{File, OpenOptions},
    os::unix::fs::OpenOptionsExt as _,
};

/// How much of the end of a record is read. A mode named before that is as
/// good as none.
const LOOKS_BACK: u64 = 32 * 1024 * 1024;

/// The mode the conversation of `launch` had last, by the name its provider
/// takes it under. `None` where its record doesn't say so beyond doubt, or
/// can't be read. It can miss a change that nothing was sent after.
pub(in crate::host::agent_execution) fn last_mode(launch: &Launch) -> Option<String> {
    let read: fn(&mut End, &str) -> Option<String> = match launch.provider {
        Provider::Claude => claude,
        Provider::Codex => codex,
        Provider::Omp
        | Provider::Antigravity
        | Provider::Muse
        | Provider::OpenCode
        | Provider::Vibe => return None,
    };
    read(&mut End::of_record(launch)?, launch.session_id.as_deref()?)
}

/// A model as a record names it, and the reasoning effort it was set to where
/// the conversation keeps that.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::host) struct LastModel {
    pub(in crate::host) id: String,
    pub(in crate::host) reasoning: Option<String>,
}

/// The model the conversation of `launch` had last. `None` where its record
/// doesn't say, or can't be read, and where the next process doesn't go by it:
/// what answered last in Claude Code isn't what it is started with again.
pub(in crate::host) fn last_model(launch: &Launch) -> Option<LastModel> {
    match launch.provider {
        Provider::Codex => codex_model(&mut End::of_record(launch)?, launch.session_id.as_deref()?),
        Provider::Claude
        | Provider::Omp
        | Provider::Antigravity
        | Provider::Muse
        | Provider::OpenCode
        | Provider::Vibe => None,
    }
}

/// The end of a record, last line first.
struct End {
    lines: Lines,
    /// Nothing before this is read.
    stops: u64,
}

impl End {
    fn of_record(launch: &Launch) -> Option<Self> {
        let path = saved_path(launch).ok()?;
        // A pipe in its place would never answer.
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(path)
            .ok()?;
        Self::of(file, LOOKS_BACK)
    }

    /// The last `bytes` of `file`.
    fn of(file: File, bytes: u64) -> Option<Self> {
        let metadata = file.metadata().ok()?;
        let mut lines = Lines::new(file, &metadata).ok()?;
        // What follows the last line break may still be being written.
        lines.line(false).ok()?;
        Some(Self {
            lines,
            stops: metadata.len().saturating_sub(bytes),
        })
    }

    fn previous(&mut self) -> Option<&str> {
        self.lines.line(true).ok()??;
        (self.lines.position() >= self.stops)
            .then(|| std::str::from_utf8(self.lines.record()).ok())?
    }
}

/// What was sent last names the mode. A plan approved since ended planning,
/// and the record doesn't say in favor of which mode.
fn claude(end: &mut End, id: &str) -> Option<String> {
    let mut succeeded = HashSet::new();
    let mut left_plan = false;
    loop {
        let line = end.previous()?;
        match read_claude_line(line.as_bytes(), id) {
            ClaudeLine::Unreadable => return None,
            ClaudeLine::Other => {}
            ClaudeLine::Message { mode: Some(mode) } => {
                return (mode != "plan" || !left_plan)
                    .then(|| meaning(Provider::Claude, &mode).to_owned())
                    .filter(|mode| draft_modes(Provider::Claude).contains(mode));
            }
            ClaudeLine::Message { mode: None } => {
                left_plan |= approves_plan(line, &mut succeeded);
            }
        }
    }
}

/// Whether `line` asks for the approval of a plan that a later one gives. The
/// calls that `succeeded` are noted on the way.
fn approves_plan(line: &str, succeeded: &mut HashSet<String>) -> bool {
    const LEAVES_PLAN: &str = "ExitPlanMode";
    if !line.contains("\"tool_result\"") && !line.contains(LEAVES_PLAN) {
        return false;
    }
    let Ok(line) = serde_json::from_str::<Value>(line) else {
        return false;
    };
    let blocks = line["message"]["content"].as_array();
    blocks.into_iter().flatten().any(|block| {
        let id = |name: &str| block[name].as_str();
        match block["type"].as_str() {
            Some("tool_result") if block["is_error"] != true => {
                succeeded.extend(id("tool_use_id").map(str::to_owned));
                false
            }
            Some("tool_use") => {
                block["name"] == LEAVES_PLAN && id("id").is_some_and(|id| succeeded.contains(id))
            }
            _ => false,
        }
    })
}

/// The thread's own settings name the mode. A turn's settings can be out of
/// date, or another thread's this one was forked from, so a turn since counts
/// only where it allowed less.
fn codex(end: &mut End, id: &str) -> Option<String> {
    let mut turn = None;
    loop {
        let line = end.previous()?;
        if !line.contains("\"turn_context\"") && !line.contains("\"thread_settings_applied\"") {
            continue;
        }
        let line: Value = serde_json::from_str(line).ok()?;
        let payload = &line["payload"];
        match (line["type"].as_str()?, payload["type"].as_str()) {
            ("turn_context", _) if turn.is_none() => turn = Some(codex_mode(payload)?),
            ("event_msg", Some("thread_settings_applied")) if payload["thread_id"] == id => {
                let settings = codex_mode(&payload["thread_settings"])?;
                let turn = turn.filter(|turn| allows_no_more(Provider::Codex, &settings, turn));
                return Some(turn.unwrap_or(settings));
            }
            _ => {}
        }
    }
}

/// The thread's own settings name the model, and so does a turn since.
fn codex_model(end: &mut End, id: &str) -> Option<LastModel> {
    loop {
        let line = end.previous()?;
        if !line.contains("\"turn_context\"") && !line.contains("\"thread_settings_applied\"") {
            continue;
        }
        let line: Value = serde_json::from_str(line).ok()?;
        let payload = &line["payload"];
        let (settings, effort) = match (line["type"].as_str()?, payload["type"].as_str()) {
            ("turn_context", _) => (payload, "effort"),
            ("event_msg", Some("thread_settings_applied")) if payload["thread_id"] == id => {
                (&payload["thread_settings"], "reasoning_effort")
            }
            _ => continue,
        };
        return Some(LastModel {
            id: settings["model"].as_str()?.to_owned(),
            reasoning: settings[effort].as_str().map(str::to_owned),
        });
    }
}

/// The mode that `settings` of a thread or a turn make. `None` where they are
/// the person's own profile, or say anything a mode of cagents would drop.
fn codex_mode(settings: &Value) -> Option<String> {
    let approval = settings["approval_policy"].as_str()?;
    let own = settings["active_permission_profile"]["id"].as_str();
    if own.is_some_and(|profile| !profile.starts_with(':')) {
        return None;
    }
    let profile = &settings["permission_profile"];
    let sandbox = if profile.is_null() {
        settings["sandbox_policy"]["type"].as_str()?
    } else {
        codex_sandbox(profile)?
    };
    let pair = format!("{approval}/{sandbox}");
    // Codex takes only a pair that is split here.
    codex_launch(&pair).1?;
    let named = draft_modes(Provider::Codex)
        .into_iter()
        .find(|mode| spec_mode(Provider::Codex, mode) == pair);
    Some(named.unwrap_or(pair))
}

/// The sandbox that allows no more than `profile`, and forbids what it does.
fn codex_sandbox(profile: &Value) -> Option<&'static str> {
    let files = &profile["file_system"];
    match profile["type"].as_str()? {
        "disabled" => return Some("danger-full-access"),
        "managed" if files["type"] == "restricted" => {}
        _ => return None,
    }
    let mut writes = false;
    for entry in files["entries"].as_array()? {
        match entry["access"].as_str()? {
            "read" => {}
            // Writing anywhere is more than a workspace.
            "write" if entry["path"]["value"]["kind"] != "root" => writes = true,
            _ => return None,
        }
    }
    Some(if writes {
        "workspace-write"
    } else {
        "read-only"
    })
}

#[cfg(test)]
#[path = "last_mode/tests.rs"]
mod tests;
