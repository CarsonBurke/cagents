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
//!
//! Either way the call's result is written for Claude, and the model often
//! calls `ExitPlanMode` with an empty input, leaving the plan only in the
//! request. Once answered, the call is settled to show the plan it proposed
//! and how the person answered it, as [`chat::plan`] records that.

use super::{UNKNOWN_FIELDS, choice, string, unknown_fields};
use crate::chat::{self, Answer, Field, ItemContent, Request, ToolStatus, plan::Outcome};
use serde_json::{Value, json};
use std::{
    io::Read as _,
    path::{Path, PathBuf},
};

pub(super) const TOOL: &str = "ExitPlanMode";
/// The call that puts the session in plan mode, which Claude Code allows
/// without asking.
const ENTER: &str = "EnterPlanMode";
/// Where the pending request keeps the modes it offered, which are the only
/// ones an answer may approve the plan in.
const OFFERED: &str = "_cagents_plan_modes";
const TITLE: &str = "Claude proposed a plan";
const FEEDBACK: &str = "feedback";
/// The most of a plan shown. A plan is Markdown a person reads; anything
/// longer is cut short with a note, and Claude still has all of it.
const MAX_PLAN: usize = 256 * 1024;
/// The most proposals remembered until their call's result settles them.
/// Claude proposes one plan at a time; a few cover a revision in flight and
/// a history read back while the session runs.
pub(super) const MAX_PROPOSALS: usize = 8;
/// What Claude Code reports a plan it approved as, before the plan itself.
const APPROVED_PLAN: &str = "## Approved Plan:\n";
const KEEP_PLANNING: &str = "The user wants to keep planning";
const CHANGED: &str = "\n\nWhat they want changed:\n";

/// A plan Claude proposed for a person to answer, kept for the call that
/// proposed it.
#[derive(Debug)]
pub(super) struct Proposal {
    /// The `ExitPlanMode` call.
    pub(super) call: String,
    /// The plan as it was shown, when it had one.
    plan: Option<String>,
    /// The mode the person approved it in.
    pub(super) approved: Option<String>,
}

/// The account's plans directory, where Claude Code writes the plan it
/// proposes: `plans` in its configuration directory.
pub(super) fn directory(config: &Path) -> PathBuf {
    config.join("plans")
}

/// The modes a person may approve a plan into: first the one the session had
/// before it planned, so approving a plan changes no setting by itself, then
/// accepting edits and asking before each, which the person can choose
/// instead. A session whose earlier mode isn't one of these, or isn't known,
/// goes back to asking.
fn modes(before: Option<&str>) -> Vec<&'static str> {
    let before = match before {
        Some("bypassPermissions") => "bypassPermissions",
        Some("auto") => "auto",
        Some("acceptEdits") => "acceptEdits",
        _ => "manual",
    };
    let mut modes = vec![before];
    modes.extend(
        ["acceptEdits", "manual"]
            .into_iter()
            .filter(|mode| *mode != before),
    );
    modes
}

/// What approving a plan into a mode does to the session's setting.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kept {
    /// It is the mode the session had before it planned.
    Known,
    /// It is the mode that asks first, for a session whose earlier mode
    /// isn't known or can't be returned to.
    Assumed,
    /// The person chooses another.
    Changed,
}

/// The answer that approves a plan into `mode`.
fn approval(mode: &str, kept: Kept) -> chat::Choice {
    let after = match mode {
        "bypassPermissions" => "Claude won\u{2019}t ask before any action",
        "auto" => "Claude asks only before actions that look risky",
        "acceptEdits" => "Claude edits files without asking and still asks before other actions",
        _ => "Claude asks before each edit",
    };
    let (label, description) = match kept {
        Kept::Known => {
            let name = chat::permission_mode::label(crate::agent::Provider::Claude, mode);
            (
                "Approve",
                format!("Keeps the permission setting from before the plan, {name}: {after}."),
            )
        }
        Kept::Assumed => ("Approve", format!("{after}, from now on in this chat.")),
        Kept::Changed if mode == "acceptEdits" => (
            "Approve and accept edits automatically",
            format!("{after}, from now on in this chat."),
        ),
        Kept::Changed => (
            "Approve and ask before edits",
            format!("{after}, from now on in this chat."),
        ),
    };
    let mut choice = choice(&format!("{}{mode}", chat::PLAN_APPROVAL), label);
    choice.description = description;
    choice
}

/// What the call carries besides its plan, such as commands to allow with it,
/// and the `unknown` fields beside the call, as a Markdown block. Approving
/// the plan hands Claude all of its call back.
fn beyond_plan(input: &Value, unknown: Option<&str>) -> Option<String> {
    let others: serde_json::Map<String, Value> = input
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(key, value)| {
            !["plan", "planFilePath"].contains(&key.as_str())
                && !value.is_null()
                && !value.as_array().is_some_and(Vec::is_empty)
        })
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let others = (!others.is_empty()).then(|| crate::chat::readable::value(&Value::Object(others)));
    let lines: Vec<String> = others
        .as_deref()
        .into_iter()
        .chain(unknown)
        .flat_map(str::lines)
        .map(|line| format!("    {line}"))
        .collect();
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// The request a person answers for Claude's `ExitPlanMode` call, offering
/// to approve the plan in each mode `before` allows, or to keep planning.
/// The pending `raw` request records which modes were offered.
pub(super) fn request(
    id: &str,
    raw: &mut Value,
    plans: Option<&Path>,
    before: Option<&str>,
) -> (Request, Proposal) {
    let modes = modes(before);
    raw[OFFERED] = json!(modes);
    let known = matches!(
        before,
        Some("bypassPermissions" | "auto" | "acceptEdits" | "manual" | "default")
    );
    let (plan, cut) = text(&raw["request"]["input"], plans).unzip();
    let unshown = match cut {
        Some(false) => "",
        Some(true) => "The plan is too long to show in full.",
        None => "Claude didn\u{2019}t include its plan.",
    };
    let unknown = unknown_fields(&raw["request"]);
    let mut unshown = vec![unshown];
    unshown.extend(unknown.is_some().then_some(UNKNOWN_FIELDS));
    unshown.retain(|sentence| !sentence.is_empty());
    let subject = chat::Subject {
        heading: TITLE.into(),
        unshown: unshown.join(" "),
        // Going back to a mode that never asks is a choice to make, not one
        // to be nudged into.
        allows: modes
            .first()
            .filter(|mode| **mode != "bypassPermissions")
            .map(|mode| format!("{}{mode}", chat::PLAN_APPROVAL)),
        refuses: Some(chat::DENY.into()),
        ..chat::Subject::default()
    };
    let proposal = Proposal {
        call: string(&raw["request"], "tool_use_id").into(),
        plan: plan.clone(),
        approved: None,
    };
    let mut description = plan.unwrap_or_else(|| {
        "Claude is ready to leave plan mode but didn't include its plan. Keep planning to ask it for one.".into()
    });
    if let Some(more) = beyond_plan(&raw["request"]["input"], unknown.as_deref()) {
        // Ahead of the plan, whose own Markdown can't then swallow it.
        description =
            format!("**Claude asks for more than this plan:**\n\n{more}\n\n---\n\n{description}");
    }
    let mut actions: Vec<_> = modes
        .into_iter()
        .enumerate()
        .map(|(index, mode)| {
            let kept = match index {
                0 if known => Kept::Known,
                0 => Kept::Assumed,
                _ => Kept::Changed,
            };
            approval(mode, kept)
        })
        .collect();
    let mut keep = choice("deny", "Keep planning");
    keep.description = "Claude stays in plan mode and revises the plan.".into();
    actions.push(keep);
    let request = Request {
        kind: chat::RequestKind::Plan,
        id: id.into(),
        title: TITLE.into(),
        description,
        fields: vec![Field {
            id: FEEDBACK.into(),
            label: "What should change?".into(),
            description: "Optional. Goes back to Claude with Keep planning.".into(),
            choices: vec![],
            multiple: false,
            secret: false,
            initial: String::new(),
            choices_only: false,
        }],
        actions,
        subject: Some(Box::new(subject)),
    };
    (request, proposal)
}

/// The answer that keeps a plan in planning with `feedback`.
pub(super) fn feedback(feedback: String) -> Vec<Answer> {
    vec![Answer {
        field: FEEDBACK.into(),
        values: vec![feedback],
    }]
}

/// Whether the pending request `raw` is a plan this module asked about.
pub(super) fn is_plan(raw: &Value) -> bool {
    // The pending frame is Claude's own; only an `ExitPlanMode` request
    // carries the modes this module wrote over whatever it sent.
    string(&raw["request"], "tool_name") == TOOL && raw[OFFERED].is_array()
}

/// Whether `action` approves the plan `raw` asked about in a mode it offered.
pub(super) fn offers(raw: &Value, action: &str) -> bool {
    let mut modes = raw[OFFERED].as_array().into_iter().flatten();
    chat::plan_approval_mode(action).is_some_and(|mode| modes.any(|offered| offered == mode))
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
        let mut message = format!(
            "{KEEP_PLANNING} and hasn't approved this plan. Stay in plan mode and revise it."
        );
        if feedback.is_empty() {
            message.push_str(" Ask them what to change if it isn't clear.");
        } else {
            message.push_str(CHANGED);
            message.push_str(&feedback);
        }
        return Ok(json!({"behavior":"deny", "message":message}));
    }
    let mode = chat::plan_approval_mode(action)
        .ok_or("Approve Claude's plan in one of the modes offered, or keep planning")?;
    if !offers(raw, action) {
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

/// Settle the `ExitPlanMode` call `content`, whose result Claude reported
/// as `text` and `structured`, to show its plan and how the person answered
/// it. `proposal` is what was asked, when this session asked it; a history
/// read back afterwards has only the result. A result that is neither an
/// approval nor a request to keep planning, such as an interrupt, shows the
/// plan but stays as reported.
pub(super) fn settle(
    content: &mut ItemContent,
    text: &str,
    structured: &Value,
    proposal: Option<&Proposal>,
) {
    let ItemContent::Tool {
        input,
        output,
        status,
        ..
    } = content
    else {
        return;
    };
    // Whatever became of it, the call shows the plan it proposed.
    let mut call = serde_json::from_str::<Value>(input).unwrap_or_else(|_| json!({}));
    if call.is_object()
        && call["plan"]
            .as_str()
            .is_none_or(|plan| plan.trim().is_empty())
    {
        let plan = proposal
            .and_then(|proposal| proposal.plan.as_deref())
            .or_else(|| structured["plan"].as_str())
            .or_else(|| text.split_once(APPROVED_PLAN).map(|(_, plan)| plan))
            .filter(|plan| !plan.trim().is_empty());
        if let Some(plan) = plan {
            call["plan"] = plan.into();
            *input = call.to_string();
        }
    }
    let outcome = match status {
        ToolStatus::Succeeded => {
            Outcome::Approved(proposal.and_then(|proposal| proposal.approved.as_deref()))
        }
        ToolStatus::Failed | ToolStatus::Denied => match kept_planning(text) {
            Some(feedback) => Outcome::KeptPlanning(feedback),
            None => return,
        },
        _ => return,
    };
    *output = outcome.record();
    // Keeping it planning is an answer, not a failure of the call.
    *status = ToolStatus::Succeeded;
}

/// The `ExitPlanMode` call `content`, when [`settle`] has already recorded
/// how its plan was answered.
pub(super) fn answered(content: &ItemContent) -> Option<ItemContent> {
    matches!(
        content,
        ItemContent::Tool { name, output, status: ToolStatus::Succeeded, .. }
            if name == TOOL && Outcome::read(output).is_some()
    )
    .then(|| content.clone())
}

/// Settle Claude's `EnterPlanMode` call `content` to what Claude Code
/// reported beside its result, one line of what plan mode is for, rather
/// than the result itself: the model's instructions for planning.
pub(super) fn entered(content: &mut ItemContent, structured: &Value) {
    if let ItemContent::Tool {
        name,
        output,
        status: ToolStatus::Succeeded,
        ..
    } = content
        && name == ENTER
        && let Some(message) = structured["message"].as_str().map(str::trim)
        && !message.is_empty()
    {
        *output = message.to_owned();
    }
}

/// What the person wanted changed, when `text` is the result of keeping
/// Claude planning: by this module, or by Claude Code's own dialog, which
/// refuses the call with what they said.
fn kept_planning(text: &str) -> Option<&str> {
    let text = text.trim();
    let text = text
        .strip_prefix("<tool_use_error>")
        .and_then(|text| text.strip_suffix("</tool_use_error>"))
        .unwrap_or(text)
        .trim();
    if text.starts_with(KEEP_PLANNING) {
        return Some(
            text.split_once(CHANGED)
                .map_or("", |(_, feedback)| feedback),
        );
    }
    text.starts_with("The user doesn't want to proceed with this tool use")
        .then(|| {
            text.split_once("the user said:\n")
                .map_or("", |(_, feedback)| feedback)
        })
}

/// The plan to show: the input's own, which Claude Code reads from the plan
/// file, or else that file, when it lies in the account's `plans` directory.
/// Also whether it was cut short.
fn text(input: &Value, plans: Option<&Path>) -> Option<(String, bool)> {
    let plan = match input["plan"]
        .as_str()
        .filter(|plan| !plan.trim().is_empty())
    {
        Some(plan) => plan.as_bytes().to_vec(),
        None => read(plans?, Path::new(string(input, "planFilePath")))?,
    };
    let shown = plan.len().min(MAX_PLAN);
    let cut = shown < plan.len();
    let mut text = String::from_utf8_lossy(&plan[..shown]).into_owned();
    if cut {
        // A cut through a character leaves its replacement at the end.
        text.truncate(text.trim_end_matches('\u{FFFD}').len());
        text.push_str("\n\n*The plan continues beyond what cagents shows; Claude has all of it.*");
    }
    (!text.trim().is_empty()).then_some((text, cut))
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
    #[cfg(target_os = "linux")]
    let opened = std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd())).ok()?;
    #[cfg(target_os = "macos")]
    let opened = crate::fs_safety::descriptor_path(file.as_raw_fd()).ok()?;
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

    fn call(input: &str) -> ItemContent {
        ItemContent::Tool {
            name: TOOL.into(),
            input: input.into(),
            output: String::new(),
            status: ToolStatus::Running,
        }
    }

    fn settled(
        input: &str,
        text: &str,
        status: ToolStatus,
        structured: Value,
        proposal: Option<&Proposal>,
    ) -> (Value, String, ToolStatus) {
        let mut content = call(input);
        if let ItemContent::Tool { status: s, .. } = &mut content {
            *s = status;
        }
        settle(&mut content, text, &structured, proposal);
        let ItemContent::Tool {
            input,
            output,
            status,
            ..
        } = content
        else {
            unreachable!()
        };
        (serde_json::from_str(&input).unwrap(), output, status)
    }

    #[test]
    fn an_answered_plan_shows_what_was_proposed_and_how_it_was_answered() {
        let proposal = Proposal {
            call: "call".into(),
            plan: Some("# Plan\n\n1. Edit".into()),
            approved: Some("acceptEdits".into()),
        };
        let approval = "User has approved your plan. You can now start coding.\n\n## Approved Plan:\n# Plan\n\n1. Edit";
        // The model's empty input gets the plan it proposed.
        assert_eq!(
            settled(
                "{}",
                approval,
                ToolStatus::Succeeded,
                Value::Null,
                Some(&proposal)
            ),
            (
                json!({"plan": "# Plan\n\n1. Edit"}),
                "Approved · auto-accept edits".into(),
                ToolStatus::Succeeded
            )
        );
        // A history has the result alone: the plan Claude Code reported
        // beside it, or else in it, and no mode.
        assert_eq!(
            settled(
                "{}",
                approval,
                ToolStatus::Succeeded,
                json!({"plan": "From history", "filePath": "/plans/a.md"}),
                None
            ),
            (
                json!({"plan": "From history"}),
                "Approved".into(),
                ToolStatus::Succeeded
            )
        );
        assert_eq!(
            settled("{}", approval, ToolStatus::Succeeded, Value::Null, None).0,
            json!({"plan": "# Plan\n\n1. Edit"})
        );
        // The model's own plan stays.
        assert_eq!(
            settled(
                r#"{"plan":"Own","planFilePath":"/p.md"}"#,
                approval,
                ToolStatus::Succeeded,
                Value::Null,
                Some(&proposal)
            )
            .0,
            json!({"plan": "Own", "planFilePath": "/p.md"})
        );

        let kept = response(
            &json!({"request": {"tool_name": TOOL}, OFFERED: ["acceptEdits"]}),
            "deny",
            &[Answer {
                field: FEEDBACK.into(),
                values: vec![" Smaller steps\nwith tests ".into()],
            }],
        )
        .unwrap();
        let message = kept["message"].as_str().unwrap();
        let keeping = Proposal {
            approved: None,
            ..proposal
        };
        // Keeping it planning is no failure.
        assert_eq!(
            settled(
                "{}",
                message,
                ToolStatus::Failed,
                json!(format!("Error: {message}")),
                Some(&keeping)
            ),
            (
                json!({"plan": "# Plan\n\n1. Edit"}),
                "Kept planning\n\nSmaller steps\nwith tests".into(),
                ToolStatus::Succeeded
            )
        );
        let unexplained = response(
            &json!({"request": {"tool_name": TOOL}, OFFERED: ["acceptEdits"]}),
            "deny",
            &[],
        )
        .unwrap();
        assert_eq!(
            settled(
                "{}",
                &format!(
                    "<tool_use_error>{}</tool_use_error>",
                    unexplained["message"].as_str().unwrap()
                ),
                ToolStatus::Failed,
                Value::Null,
                None
            )
            .1,
            "Kept planning"
        );
        // Claude Code's own dialog refuses the call with what was said.
        assert_eq!(
            settled(
                "{}",
                "The user doesn't want to proceed with this tool use. The tool use was rejected. To tell you how to proceed, the user said:\nFewer steps",
                ToolStatus::Denied,
                Value::Null,
                None
            )
            .1,
            "Kept planning\n\nFewer steps"
        );
        // Entering plan mode keeps the line Claude Code reported for it.
        let mut entered = ItemContent::Tool {
            name: ENTER.into(),
            input: "{}".into(),
            output: "Entered plan mode. You should now focus on exploring...\n\nDO NOT write or edit any files yet.".into(),
            status: ToolStatus::Succeeded,
        };
        super::entered(
            &mut entered,
            &json!({"message": "Entered plan mode. Explore and design first."}),
        );
        assert!(
            matches!(&entered, ItemContent::Tool { output, .. } if output == "Entered plan mode. Explore and design first."),
            "{entered:?}"
        );
        // Anything else is left as reported.
        assert_eq!(
            settled(
                "{}",
                "[Request interrupted by user]",
                ToolStatus::Stopped,
                Value::Null,
                None
            ),
            (json!({}), String::new(), ToolStatus::Stopped)
        );
        // An interrupted proposal still shows its plan.
        assert_eq!(
            settled(
                "{}",
                "[Request interrupted by user]",
                ToolStatus::Stopped,
                Value::Null,
                Some(&keeping)
            ),
            (
                json!({"plan": "# Plan\n\n1. Edit"}),
                String::new(),
                ToolStatus::Stopped
            )
        );
        assert_eq!(
            settled(
                "{}",
                "You are not in plan mode.",
                ToolStatus::Failed,
                Value::Null,
                None
            ),
            (json!({}), String::new(), ToolStatus::Failed)
        );
    }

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

        let shown =
            |path: &Path| text(&json!({"planFilePath": path}), Some(&plans)).map(|(plan, _)| plan);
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
            ),
            Some(("Inline".into(), false))
        );
    }

    #[test]
    fn a_long_plan_is_cut_short_on_a_character() {
        let plan = format!("{}é", "a".repeat(MAX_PLAN - 1));
        let (shown, cut) = text(&json!({ "plan": plan }), None).unwrap();
        assert!(cut, "a card must know it isn't the whole plan");
        assert!(shown.starts_with(&"a".repeat(MAX_PLAN - 1)));
        assert!(!shown.contains('\u{FFFD}'), "no broken character");
        assert!(
            shown.ends_with("Claude has all of it.*"),
            "{}",
            &shown[MAX_PLAN - 8..]
        );
    }
}
