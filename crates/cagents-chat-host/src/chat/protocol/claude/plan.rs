//! The plan Claude Code proposes when it leaves plan mode, which waits for
//! the person to approve it, or to keep it planning, as Claude Code's own
//! plan dialog does.
//!
//! Claude asks to run `ExitPlanMode` with the plan in its input, and marks
//! the request as one only a person may answer. Approving it allows the call
//! and names the permission mode the session continues in: without one,
//! Claude returns to the mode the session had before it planned, which may
//! be looser than what the person chose. Keeping it planning denies the call,
//! with what the person wants changed as the reason Claude reads.

use super::{choice, string};
use crate::chat::{self, Answer, Field, Request};
use serde_json::{Value, json};
use std::{
    io::Read as _,
    path::{Path, PathBuf},
};

pub(super) const TOOL: &str = "ExitPlanMode";
/// Where the pending request keeps the modes it offered, which are the only
/// ones an answer may approve the plan in.
const OFFERED: &str = "_cagents_plan_modes";
const FEEDBACK: &str = "feedback";
/// The most of a plan shown. A plan is Markdown a person reads; anything
/// longer is cut short with a note, and Claude still has all of it.
const MAX_PLAN: usize = 256 * 1024;

/// The account's plans directory, where Claude Code writes the plan it
/// proposes: `plans` in its configuration directory.
pub(super) fn directory(config: &Path) -> PathBuf {
    config.join("plans")
}

/// The modes a person may approve a plan into, most permissive first, as
/// Claude Code's plan dialog offers them: a session that had bypassed
/// permissions or used auto mode before it planned may go back to that;
/// any may continue accepting edits or asking before each.
fn modes(before: Option<&str>) -> Vec<&'static str> {
    let mut modes = Vec::with_capacity(3);
    match before {
        Some("bypassPermissions") => modes.push("bypassPermissions"),
        Some("auto") => modes.push("auto"),
        _ => {}
    }
    modes.extend(["acceptEdits", "manual"]);
    modes
}

fn approval(mode: &str) -> chat::Choice {
    let (label, description) = match mode {
        "bypassPermissions" => (
            "Approve and bypass permissions",
            "Claude carries out the plan without asking before any action.",
        ),
        "auto" => (
            "Approve and use auto mode",
            "Claude carries out the plan and asks only before actions that look risky.",
        ),
        "acceptEdits" => (
            "Approve and auto-accept edits",
            "Claude carries out the plan, editing files without asking. It still asks before other actions.",
        ),
        _ => (
            "Approve and review edits",
            "Claude carries out the plan and asks before each edit.",
        ),
    };
    let mut choice = choice(&format!("{}{mode}", chat::PLAN_APPROVAL), label);
    choice.description = description.into();
    choice
}

/// The request a person answers for Claude's `ExitPlanMode` call, offering
/// to approve the plan in each mode `before` allows, or to keep planning.
/// The pending `raw` request records which modes were offered.
pub(super) fn request(
    id: &str,
    raw: &mut Value,
    plans: Option<&Path>,
    before: Option<&str>,
) -> Request {
    let modes = modes(before);
    raw[OFFERED] = json!(modes);
    let description = text(&raw["request"]["input"], plans).unwrap_or_else(|| {
        "Claude is ready to leave plan mode but didn't include its plan. Keep planning to ask it for one.".into()
    });
    let mut actions: Vec<_> = modes.into_iter().map(approval).collect();
    let mut keep = choice("deny", "Keep planning");
    keep.description = "Claude stays in plan mode and revises the plan.".into();
    actions.push(keep);
    Request {
        kind: chat::RequestKind::Plan,
        id: id.into(),
        title: "Claude proposed a plan".into(),
        description,
        fields: vec![Field {
            id: FEEDBACK.into(),
            label: "What should change?".into(),
            description: "Optional. Anything written here goes back to Claude with Keep planning; clear it to approve.".into(),
            choices: vec![],
            multiple: false,
            secret: false,
            initial: String::new(),
            choices_only: false,
        }],
        actions,
    }
}

/// Whether the pending request `raw` is a plan this module asked about.
pub(super) fn is_plan(raw: &Value) -> bool {
    // The pending frame is Claude's own; only an `ExitPlanMode` request
    // carries the modes this module wrote over whatever it sent.
    string(&raw["request"], "tool_name") == TOOL && raw[OFFERED].is_array()
}

/// Claude's response to the person's `action` on the plan `raw` asked about.
pub(super) fn response(raw: &Value, action: &str, answers: &[Answer]) -> Result<Value, String> {
    let request = &raw["request"];
    let mut feedback = String::new();
    for answer in answers {
        if answer.field != FEEDBACK || answer.values.len() > 1 {
            return Err("Claude's plan takes only what should change".into());
        }
        if let Some(value) = answer.values.first() {
            feedback = value.trim().to_owned();
        }
    }
    if action == "deny" {
        let mut message = "The user wants to keep planning and hasn't approved this plan. Stay in plan mode and revise it.".to_owned();
        if feedback.is_empty() {
            message.push_str(" Ask them what to change if it isn't clear.");
        } else {
            message.push_str("\n\nWhat they want changed:\n");
            message.push_str(&feedback);
        }
        return Ok(json!({"behavior":"deny", "message":message}));
    }
    let mode = chat::plan_approval_mode(action)
        .ok_or("Approve Claude's plan in one of the modes offered, or keep planning")?;
    if !raw[OFFERED]
        .as_array()
        .into_iter()
        .flatten()
        .any(|offered| offered == mode)
    {
        return Err(format!(
            "Claude's plan can't be approved in {mode} mode here"
        ));
    }
    if !feedback.is_empty() {
        return Err(
            "What should change is sent only when you keep planning; clear it to approve the plan"
                .into(),
        );
    }
    Ok(json!({
        "behavior":"allow",
        "updatedInput":request["input"],
        "updatedPermissions":[{
            "type":"setMode",
            "mode": if mode == "manual" { "default" } else { mode },
            "destination":"session",
        }],
    }))
}

/// The plan to show: the input's own, which Claude Code reads from the plan
/// file, or else that file, when it lies in the account's `plans` directory.
fn text(input: &Value, plans: Option<&Path>) -> Option<String> {
    let plan = match input["plan"]
        .as_str()
        .filter(|plan| !plan.trim().is_empty())
    {
        Some(plan) => plan.as_bytes().to_vec(),
        None => read(plans?, Path::new(string(input, "planFilePath")))?,
    };
    let shown = plan.len().min(MAX_PLAN);
    let mut text = String::from_utf8_lossy(&plan[..shown]).into_owned();
    if shown < plan.len() {
        // A cut through a character leaves its replacement at the end.
        text.truncate(text.trim_end_matches('\u{FFFD}').len());
        text.push_str("\n\n*The plan continues beyond what cagents shows; Claude has all of it.*");
    }
    (!text.trim().is_empty()).then_some(text)
}

/// At most one byte more than [`MAX_PLAN`] of the Markdown file at `path`,
/// when it resolves inside `plans`. Claude names the file it wrote; nothing
/// outside its plans directory is read for it.
fn read(plans: &Path, path: &Path) -> Option<Vec<u8>> {
    use std::os::{fd::AsRawFd as _, unix::fs::OpenOptionsExt as _};
    let markdown = |path: &Path| path.extension().is_some_and(|extension| extension == "md");
    if !path.is_absolute() || !markdown(path) {
        return None;
    }
    let named = plans;
    let plans = plans.canonicalize().ok()?;
    // Nothing is opened unless its path, as written, names a place in the
    // plans directory: opening a device, or a path on a mount that hangs,
    // can do harm before the file's real location can be checked.
    let written = lexical(path);
    if !written.starts_with(named) && !written.starts_with(&plans) {
        return None;
    }
    // Opened without blocking, so a FIFO waiting for a writer can't hold
    // the conversation, and without following a link it ends in.
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)
        .ok()?;
    // Where the file opened actually is, whatever the path's directories
    // turned into on the way.
    let opened = std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd())).ok()?;
    if !opened.starts_with(&plans) || !markdown(&opened) || !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut plan = Vec::new();
    file.take(MAX_PLAN as u64 + 1).read_to_end(&mut plan).ok()?;
    Some(plan)
}

/// `path` with its `.` and `..` components resolved as written, without
/// asking the file system what they lead to.
fn lexical(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut resolved = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            component => resolved.push(component),
        }
    }
    resolved
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plan_file_is_read_only_inside_the_plans_directory() {
        let config = tempfile::tempdir().unwrap();
        let plans = directory(config.path());
        std::fs::create_dir(&plans).unwrap();
        let inside = plans.join("plan-a.md");
        std::fs::write(&inside, "# Plan\n\n1. Do it").unwrap();
        let outside = config.path().join("secret.md");
        std::fs::write(&outside, "secret").unwrap();
        let link = plans.join("link.md");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        let other = plans.join("notes.txt");
        std::fs::write(&other, "notes").unwrap();

        let shown = |path: &Path| text(&json!({"planFilePath": path}), Some(&plans));
        assert_eq!(shown(&inside).as_deref(), Some("# Plan\n\n1. Do it"));
        assert_eq!(shown(&outside), None);
        assert_eq!(shown(&link), None, "a link out of the plans directory");
        assert_eq!(shown(&other), None, "only Markdown");
        assert_eq!(
            shown(&plans.join("../secret.md")),
            None,
            "a path that climbs out"
        );
        assert_eq!(shown(Path::new("plan-a.md")), None, "a relative path");
        let fifo = plans.join("fifo.md");
        let name = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        assert_eq!(shown(&fifo), None, "a FIFO, without waiting for a writer");
        let elsewhere = config.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("plan.md"), "secret").unwrap();
        std::os::unix::fs::symlink(&elsewhere, plans.join("dir")).unwrap();
        assert_eq!(
            shown(&plans.join("dir/plan.md")),
            None,
            "a linked directory"
        );
        assert_eq!(
            text(&json!({"planFilePath": inside}), None),
            None,
            "an account whose plans directory is unknown"
        );
        // The input's own plan comes first.
        assert_eq!(
            text(
                &json!({"plan": "Inline", "planFilePath": inside}),
                Some(&plans)
            )
            .as_deref(),
            Some("Inline")
        );
    }

    #[test]
    fn a_long_plan_is_cut_short_on_a_character() {
        let plan = format!("{}é", "a".repeat(MAX_PLAN - 1));
        let shown = text(&json!({ "plan": plan }), None).unwrap();
        assert!(shown.starts_with(&"a".repeat(MAX_PLAN - 1)));
        assert!(!shown.contains('\u{FFFD}'), "no broken character");
        assert!(
            shown.ends_with("Claude has all of it.*"),
            "{}",
            &shown[MAX_PLAN - 8..]
        );
    }
}
