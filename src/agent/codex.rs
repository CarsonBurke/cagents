use super::{Provider, ProviderAdapter};
use serde_json::Value;
use std::path::PathBuf;

pub(super) const ADAPTER: ProviderAdapter = ProviderAdapter {
    provider: Provider::Codex,
    executable: "codex",
    aliases: &[],
    packaged_program: |_| false,
    label: "Codex",
    recognizes_script: |path| {
        matches!(
            path.file_name().and_then(|name| name.to_str()),
            Some("codex" | "codex.js")
        )
    },
    background_command: super::shared_background_command,
    session_file_id: |stem| {
        (stem.starts_with("rollout-") && stem.len() >= 36).then_some(())?;
        stem.get(stem.len() - 36..)
    },
    session_root: |launch, home| {
        Some(
            launch
                .environment
                .get("CODEX_HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".codex")),
        )
    },
    #[cfg(feature = "host")]
    session_directory: "sessions",
    // Configurable titles do not provide an unconditional lifecycle grammar.
    activity_from_title: |_| None,
    identity_options: &["resume"],
    // What Codex exports to the commands a session runs: its thread, its
    // sandbox and the socket through which they ask it to escalate.
    session_environment: |name| {
        matches!(
            name,
            "CODEX_THREAD_ID"
                | "CODEX_SESSION_ID"
                | "CODEX_SANDBOX"
                | "CODEX_SANDBOX_NETWORK_DISABLED"
                | "CODEX_ESCALATE_SOCKET"
                | "CODEX_CI"
        )
    },
    cwd_options: &["-C", "--cd"],
    value_options: &[
        "--model",
        "-m",
        "--profile",
        "-p",
        "--config",
        "-c",
        "--sandbox",
        "-s",
        "--ask-for-approval",
        "-a",
        "--add-dir",
        "--remote",
        "--remote-auth-token-env",
    ],
    switches: &["--no-alt-screen", "--search", BYPASS_SWITCH],
    resume_flag: "resume",
    resume_precedes_options: true,
    resume_picker: true,
    latest_selectors: &["--last"],
    native_chat: true,
    keeps_history_by_session_id: true,
    permission_modes: &["untrusted", "on-failure", "on-request", "never"],
    permission_mode_aliases: &[],
    permission_sandboxes: &["read-only", "workspace-write", "danger-full-access"],
    approves_through_questions: false,
    acp: None,
    #[cfg(feature = "host")]
    forwards_to_native_child: true,
};

/// Runs every command without asking and without a sandbox.
pub const BYPASS_SWITCH: &str = "--dangerously-bypass-approvals-and-sandbox";
/// Codex's other name for [`BYPASS_SWITCH`].
pub const BYPASS_ALIAS: &str = "--yolo";

/// The approval policy and sandbox a permission mode of cagents names, as
/// Codex spells them: one of the named modes, or a pair such as
/// `never/workspace-write`.
fn permission_pair(mode: &str) -> Option<(&str, &str)> {
    let (approval, sandbox) = match mode {
        "readOnly" => ("on-request", "read-only"),
        "workspaceWrite" => ("on-request", "workspace-write"),
        "yolo" => ("never", "danger-full-access"),
        pair => pair.split_once('/')?,
    };
    (ADAPTER.permission_modes.contains(&approval)
        && ADAPTER.permission_sandboxes.contains(&sandbox))
    .then_some((approval, sandbox))
}

/// The options that start Codex with this approval policy and sandbox. Codex's
/// `--ask-for-approval` no longer takes every policy its configuration does.
fn permission_options((approval, sandbox): (&str, &str)) -> Vec<String> {
    if (approval, sandbox) == ("never", "danger-full-access") {
        return vec![BYPASS_SWITCH.into()];
    }
    let mut options = if matches!(approval, "on-request" | "never") {
        vec!["--ask-for-approval".into(), approval.into()]
    } else {
        vec!["--config".into(), format!("approval_policy={approval}")]
    };
    options.extend(["--sandbox".into(), sandbox.into()]);
    options
}

/// Which options [`take_options`] takes out.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Taking {
    /// The ones that choose an approval policy or a sandbox.
    Mode,
    /// Every one Codex counts as choosing a resumed thread's permissions.
    /// Codex then sets the thread to this launch's permissions, or won't
    /// resume a thread that another server runs.
    Overrides,
}

impl Taking {
    fn takes_config(self, value: &str) -> bool {
        let key = value.split('=').next().unwrap_or_default();
        match key.trim().split('.').next().unwrap_or_default() {
            "approval_policy" | "sandbox_mode" | "default_permissions" | "permissions" => true,
            "approvals_reviewer" | "sandbox_workspace_write" | "network" => self == Self::Overrides,
            _ => false,
        }
    }
}

/// Takes permission options out of `arguments`, and returns the approval
/// policy and sandbox they set when they say both.
fn take_options(arguments: &mut Vec<String>, taking: Taking) -> Option<(String, String)> {
    let mut kept = Vec::with_capacity(arguments.len());
    let (mut bypasses, mut configured) = (false, false);
    let (mut approval, mut sandbox) = (None, None);
    let mut original = std::mem::take(arguments).into_iter();
    while let Some(argument) = original.next() {
        let (flag, inline) = argument
            .split_once('=')
            .map_or((argument.as_str(), None), |(flag, value)| {
                (flag, Some(value.to_owned()))
            });
        let separate = inline.is_none();
        match flag {
            BYPASS_SWITCH | BYPASS_ALIAS if separate => bypasses = true,
            "-a" | "--ask-for-approval" => approval = inline.or_else(|| original.next()),
            "-s" | "--sandbox" => sandbox = inline.or_else(|| original.next()),
            _ if Provider::Codex.is_value_option(flag) => {
                let value = inline.or_else(|| original.next());
                match flag {
                    "--add-dir" if taking == Taking::Overrides => continue,
                    "-c" | "--config"
                        if value
                            .as_deref()
                            .is_some_and(|value| taking.takes_config(value)) =>
                    {
                        configured = true;
                        continue;
                    }
                    _ => {}
                }
                kept.push(argument);
                kept.extend(value.filter(|_| separate));
            }
            _ => kept.push(argument),
        }
    }
    *arguments = kept;
    if bypasses {
        Some(("never".into(), "danger-full-access".into()))
    } else if configured {
        None
    } else {
        approval.zip(sandbox)
    }
}

/// Takes the options that choose an approval policy or a sandbox out of
/// `arguments`.
pub fn clear_permission_mode(arguments: &mut Vec<String>) {
    take_options(arguments, Taking::Mode);
}

/// Makes a terminal launch run in its chat's permission mode.
///
/// A saved thread keeps its own permissions, including the ones last chosen
/// in its chat, and Codex restores them when a resume names none. A new
/// thread starts in `mode` once its chat reported one, and as launched until
/// then.
pub fn apply_permission_mode(
    arguments: &mut Vec<String>,
    mode: Option<&str>,
) -> Result<(), &'static str> {
    if arguments
        .first()
        .is_some_and(|argument| argument == ADAPTER.resume_flag)
    {
        take_options(arguments, Taking::Overrides);
        return Ok(());
    }
    let Some(mode) = mode else {
        return Ok(());
    };
    let pair = permission_pair(mode).ok_or(
        "Codex's permission mode is unknown. Choose a supported mode in chat before switching to terminal.",
    )?;
    let mut others = arguments.clone();
    let named = take_options(&mut others, Taking::Mode);
    if named
        .as_ref()
        .is_none_or(|(approval, sandbox)| (approval.as_str(), sandbox.as_str()) != pair)
    {
        others.extend(permission_options(pair));
        *arguments = others;
    }
    Ok(())
}

/// Directory entries a rollout search visits before giving up.
#[cfg(any(feature = "ui", feature = "host"))]
const ROLLOUT_SCAN: usize = 262_144;

/// The one rollout recording thread `id` under a Codex home: Codex files each
/// as `sessions/YYYY/MM/DD/rollout-<time>-<id>.jsonl`, dated locally. A
/// time-ordered thread ID names its day, so the days around it are searched
/// first; otherwise, or when they hold none, every day is. The home itself
/// may be a link, as when it is kept with other configuration; links inside
/// it are refused and the scan is bounded, so a damaged or hostile history
/// cannot redirect or stall it.
#[cfg(any(feature = "ui", feature = "host"))]
pub fn rollout(home: &std::path::Path, id: &str) -> Result<PathBuf, String> {
    let suffix = rollout_suffix(id)?;
    let sessions = resolved_home(home)?.join("sessions");
    let mut budget = ROLLOUT_SCAN;
    let mut found = Vec::new();
    for day in creation_days(id) {
        find_rollouts(&sessions.join(day), 1, &suffix, &mut budget, &mut found)?;
    }
    if !found.is_empty() {
        return one_rollout(found);
    }
    let mut found = Vec::new();
    find_rollouts(&sessions, 4, &suffix, &mut budget, &mut found)?;
    one_rollout(found)
}

/// A rollout Codex archived, which it moves out of the dated tree into one
/// flat directory.
#[cfg(feature = "host")]
pub fn archived_rollout(home: &std::path::Path, id: &str) -> Result<PathBuf, String> {
    let suffix = rollout_suffix(id)?;
    let mut found = Vec::new();
    let mut budget = ROLLOUT_SCAN;
    find_rollouts(
        &resolved_home(home)?.join("archived_sessions"),
        1,
        &suffix,
        &mut budget,
        &mut found,
    )?;
    one_rollout(found)
}

/// The Codex home with its links resolved, or a missing history when there
/// is none.
#[cfg(any(feature = "ui", feature = "host"))]
fn resolved_home(home: &std::path::Path) -> Result<PathBuf, String> {
    match home.canonicalize() {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Err("The Codex thread's rollout is missing".into())
        }
        result => result.map_err(|error| format!("The Codex history is unavailable: {error}")),
    }
}

#[cfg(any(feature = "ui", feature = "host"))]
fn rollout_suffix(id: &str) -> Result<String, String> {
    if id.len() != 36 || uuid::Uuid::parse_str(id).is_err() {
        return Err("Codex thread ID is not an exact UUID".into());
    }
    Ok(format!("-{id}.jsonl"))
}

#[cfg(any(feature = "ui", feature = "host"))]
fn one_rollout(found: Vec<PathBuf>) -> Result<PathBuf, String> {
    match <[PathBuf; 1]>::try_from(found) {
        Ok([path]) => Ok(path),
        Err(found) if found.is_empty() => Err("The Codex thread's rollout is missing".into()),
        Err(_) => Err("The Codex thread has more than one rollout".into()),
    }
}

/// `YYYY/MM/DD` for the UTC day a version-7 thread ID was minted and the
/// days either side, which cover every local time zone.
#[cfg(any(feature = "ui", feature = "host"))]
fn creation_days(id: &str) -> Vec<String> {
    let Ok(uuid) = uuid::Uuid::parse_str(id) else {
        return Vec::new();
    };
    let Some((seconds, _)) = uuid
        .get_timestamp()
        .filter(|_| uuid.get_version_num() == 7)
        .map(|time| time.to_unix())
    else {
        return Vec::new();
    };
    let Ok(at) = jiff::Timestamp::from_second(seconds as i64) else {
        return Vec::new();
    };
    let day = at.to_zoned(jiff::tz::TimeZone::UTC).date();
    [day.yesterday(), Ok(day), day.tomorrow()]
        .into_iter()
        .flatten()
        .map(|day| day.strftime("%Y/%m/%d").to_string())
        .collect()
}

#[cfg(any(feature = "ui", feature = "host"))]
fn find_rollouts(
    root: &std::path::Path,
    depth: usize,
    suffix: &str,
    budget: &mut usize,
    found: &mut Vec<PathBuf>,
) -> Result<(), String> {
    if depth == 0 {
        return Ok(());
    }
    crate::secure_file::reject_symlink_components(root).map_err(|error| error.to_string())?;
    let entries = match std::fs::read_dir(root) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        entries => entries.map_err(|error| error.to_string())?,
    };
    for entry in entries {
        if *budget == 0 {
            return Err("The Codex history is too large to search".into());
        }
        *budget -= 1;
        let entry = entry.map_err(|error| error.to_string())?;
        let kind = entry.file_type().map_err(|error| error.to_string())?;
        if kind.is_dir() {
            find_rollouts(&entry.path(), depth - 1, suffix, budget, found)?;
        } else if kind.is_file() && entry.file_name().to_string_lossy().ends_with(suffix) {
            found.push(entry.path());
        }
    }
    Ok(())
}

/// What a saved chat shows for a [`GoalRecord::AskedLong`] whose text no
/// record has. It is not the person's wording, so it names no chat.
pub const LONG_GOAL: &str = "/goal [Codex didn't save the text of this goal]";

/// What a user message in a rollout is when Codex wrote it about a goal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GoalRecord {
    /// The person set a goal: the `/goal` that did.
    Asked(String),
    /// The person set one too long for Codex to repeat here. The next
    /// [`long_goal`] has it.
    AskedLong,
    /// What Codex tells the model, such as to go on with the goal, or that
    /// the person paused or cleared it.
    Hidden,
}

/// Reads a user message's `text` as one Codex wrote about a goal. A person's
/// message that only quotes one, with words of their own around it, is not.
pub fn goal_record(text: &str) -> Option<GoalRecord> {
    let text = text.trim();
    let within = |open: &str, close: &str| text.strip_prefix(open)?.strip_suffix(close);
    if within("<goal_context>", "</goal_context>").is_some()
        || within("<external_goal_objective>", "</external_goal_objective>").is_some()
    {
        return Some(GoalRecord::Hidden);
    }
    let (source, body) = within(
        "<codex_internal_context source=\"",
        "</codex_internal_context>",
    )?
    .split_once("\">")?;
    if !source
        .bytes()
        .all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'_'))
    {
        return None;
    }
    // Only this source is the person's doing.
    let objective = (source == "user_goal")
        .then(|| body.trim_start().strip_prefix("User set the goal: "))
        .flatten();
    let Some(objective) = objective else {
        return Some(GoalRecord::Hidden);
    };
    // A JSON string, on a line of its own, or a remark that it was left out.
    let objective = objective.lines().next().unwrap_or_default();
    Some(
        serde_json::from_str::<String>(objective).map_or(GoalRecord::AskedLong, |objective| {
            GoalRecord::Asked(goal_request(&objective))
        }),
    )
}

/// The `/goal` behind a [`GoalRecord::AskedLong`], from the
/// `thread_goal_updated` record Codex writes after it. `None` for a goal
/// short enough to have been repeated, which is another one.
pub fn long_goal(payload: &Value) -> Option<String> {
    /// The longest objective, as JSON, that Codex repeats.
    const REPEATED: usize = 700;
    let objective = &payload["goal"]["objective"];
    let text = objective.as_str()?;
    (objective.to_string().len() > REPEATED).then(|| goal_request(text))
}

fn goal_request(objective: &str) -> String {
    format!("/goal {objective}")
}

#[cfg(all(test, feature = "host"))]
mod tests {
    use super::*;

    #[test]
    fn a_goal_record_is_told_from_a_message_that_quotes_one() {
        let note = |source: &str, body: &str| {
            format!(
                "<codex_internal_context source=\"{source}\">\n{body}\n</codex_internal_context>"
            )
        };
        let asked = |goal: &str| Some(GoalRecord::Asked(goal.into()));
        let objective = "Say \"done\"\nand </codex_internal_context> too";
        let set = format!(
            "User set the goal: {}\nUser set goal status: \"active\".",
            serde_json::json!(objective)
        );
        assert_eq!(
            goal_record(&note("user_goal", &set)),
            asked(&format!("/goal {objective}"))
        );
        assert_eq!(
            goal_record(&note("user_goal", "User set the goal: \"Fix it\"")),
            asked("/goal Fix it")
        );
        assert_eq!(
            goal_record(&note(
                "user_goal",
                "User set the goal: [objective omitted; exceeds the evidence limit].\nUser set goal status: \"active\"."
            )),
            Some(GoalRecord::AskedLong)
        );
        for hidden in [
            note("user_goal", "User set goal status: \"paused\"."),
            note("user_goal", "User cleared the goal."),
            note("goal", "Continue working toward the active thread goal."),
            // Nor is a goal's prompt the person's for repeating these words.
            note("goal", "User set the goal: \"Fix it\""),
            "<goal_context>\nContinue working\n</goal_context>\n".into(),
            "<external_goal_objective>Fix it</external_goal_objective>".into(),
        ] {
            assert_eq!(goal_record(&hidden), Some(GoalRecord::Hidden), "{hidden}");
            for written in [
                format!("{hidden}\nWhy does this show?"),
                format!("Why does this show?\n{hidden}"),
            ] {
                assert_eq!(goal_record(&written), None, "{written}");
            }
        }
    }

    #[test]
    fn a_goal_too_long_to_repeat_is_read_from_its_update() {
        let update = |objective: &str| serde_json::json!({"type":"thread_goal_updated","goal":{"objective":objective}});
        // Codex measures it quoted.
        assert_eq!(long_goal(&update(&"x".repeat(698))), None);
        let long = "x".repeat(699);
        assert_eq!(long_goal(&update(&long)), Some(format!("/goal {long}")));
        assert_eq!(long_goal(&serde_json::json!({})), None);
    }

    #[test]
    fn rollout_finds_one_dated_thread_file_and_refuses_ambiguity_and_links() {
        let id = "019a0000-0000-7000-8000-000000000001";
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().canonicalize().unwrap();
        let day = home.join("sessions/2026/11/06");
        std::fs::create_dir_all(&day).unwrap();
        assert!(rollout(&home, id).unwrap_err().contains("missing"));
        let path = day.join(format!("rollout-2026-11-06T10-00-00-{id}.jsonl"));
        std::fs::write(&path, "").unwrap();
        std::fs::write(day.join("rollout-2026-11-06T10-00-00-other.jsonl"), "").unwrap();
        assert_eq!(rollout(&home, id).unwrap(), path);
        assert!(rollout(&home, "../sessions").unwrap_err().contains("UUID"));

        let later = home.join("sessions/2026/11/07");
        std::fs::create_dir_all(&later).unwrap();
        let copy = later.join(format!("rollout-2026-11-07T10-00-00-{id}.jsonl"));
        std::fs::write(&copy, "").unwrap();
        assert!(rollout(&home, id).unwrap_err().contains("more than one"));
        std::fs::remove_file(&copy).unwrap();
        std::os::unix::fs::symlink(&path, &copy).unwrap();
        assert_eq!(rollout(&home, id).unwrap(), path, "a link is not a rollout");

        // A time-ordered ID is found on the days around its creation, even
        // when the full tree would be too large to search.
        let dated = "01a1b0ba-e200-7000-8000-000000000002";
        assert_eq!(
            creation_days(dated),
            ["2026/11/05", "2026/11/06", "2026/11/07"]
        );
        let near = later.join(format!("rollout-2026-11-07T01-00-00-{dated}.jsonl"));
        std::fs::write(&near, "").unwrap();
        assert_eq!(rollout(&home, dated).unwrap(), near);
        assert!(creation_days("00000000-0000-4000-8000-000000000001").is_empty());

        let archived = home.join("archived_sessions");
        std::fs::create_dir(&archived).unwrap();
        let old = archived.join(format!("rollout-2026-11-01T10-00-00-{id}.jsonl"));
        std::fs::write(&old, "").unwrap();
        assert_eq!(archived_rollout(&home, id).unwrap(), old);
        assert!(
            archived_rollout(&home, dated)
                .unwrap_err()
                .contains("missing")
        );

        let elsewhere = tempfile::tempdir().unwrap();
        let linked = elsewhere.path().join("sessions");
        std::os::unix::fs::symlink(home.join("sessions"), &linked).unwrap();
        assert!(
            rollout(elsewhere.path(), id).is_err(),
            "a linked history root is refused"
        );
        // A home kept elsewhere through a link, as with dotfiles, is read.
        let link = elsewhere.path().join("codex");
        std::os::unix::fs::symlink(&home, &link).unwrap();
        assert_eq!(rollout(&link, id).unwrap(), path);
        assert!(
            rollout(&elsewhere.path().join("absent"), id)
                .unwrap_err()
                .contains("missing")
        );
    }
}
