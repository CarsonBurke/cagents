//! Muse, Meta's terminal coding agent. Its native chat is its Agent Client
//! Protocol server, `muse acp` (see `chat::protocol::acp::muse`).
use super::{Provider, ProviderAdapter};
use crate::fs_safety::{Root, first_entries_beneath, open_beneath, open_directory_beneath};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
    fs::File,
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
};

pub(super) const ADAPTER: ProviderAdapter = ProviderAdapter {
    provider: Provider::Muse,
    executable: "muse",
    // `muse` is often a wrapper that adds options to Meta's launcher.
    aliases: &["muse-upstream"],
    packaged_program: |_| false,
    label: "Muse",
    // A shell launcher and a native executable, never a script an
    // interpreter cagents recognises runs.
    recognizes_script: |_| false,
    // Servers (ACP, MSP and MXP), one-shot runs, listings, exports and
    // account management. `resume` opens a conversation and stays.
    background_command: |arg| {
        matches!(
            arg,
            "acp"
                | "attach"
                | "auth"
                | "config"
                | "exec"
                | "export"
                | "help"
                | "init"
                | "login"
                | "logout"
                | "mcp"
                | "model-profile"
                | "mxp"
                | "plugins"
                | "sandbox"
                | "schema"
                | "serve"
                | "session-message"
                | "sessions"
                | "skills"
                | "trace"
                | "usage"
                | "voice"
        )
    },
    // Sessions are directories of event logs, not one transcript file.
    session_file_id: |_| None,
    session_root: |launch, home| {
        Some(
            launch
                .environment
                .get("XDG_DATA_HOME")
                .map(PathBuf::from)
                // The base directory spec ignores a relative value.
                .filter(|data| data.is_absolute())
                .unwrap_or_else(|| home.join(".local/share"))
                .join("muse"),
        )
    },
    #[cfg(feature = "host")]
    session_directory: "sessions",
    // Its terminal title has no lifecycle grammar.
    activity_from_title: |_| None,
    identity_options: &["resume"],
    // What Muse tells the agents a session starts about the session that
    // started them.
    session_environment: |name| name.starts_with("MUSE_PARENT_SESSION_"),
    cwd_options: &[],
    value_options: &[
        "--agents",
        "--provider",
        "--preset",
        "--model",
        "--contributor-mode",
        "--config",
        "-c",
        "--reasoning-effort",
        "--effort",
        "--base-url",
        "--workspace",
        "--worktree-base",
        "--worktree-existing",
        "--approval-mode",
        "--permission-profile",
        "--approval-judge",
        "--sandbox-network",
    ],
    switches: &[
        "--parallel-tool-calls",
        "--no-parallel-tool-calls",
        "--subagent-worktree-isolation",
        "--no-session-log",
        "--yolo",
        "--disable-request-user-input",
        "--trust-workspace",
        "--disable-approval",
        "--disable-sandbox",
        "--disable-write",
        "--disable-shell",
        "--enable-shell-tool",
    ],
    resume_flag: "resume",
    resume_precedes_options: true,
    // `muse resume` alone opens the session picker for the workspace.
    resume_picker: true,
    latest_selectors: &["--last"],
    native_chat: true,
    keeps_history_by_session_id: false,
    // What each of its session modes means; "Deny unmatched actions"
    // (dontAsk) has no terminal option, but a native conversation sets it.
    permission_modes: &["manual", "auto", "dontAsk", "bypassPermissions"],
    // Its terminal's `--approval-mode` names, the own names of `acp.modes`.
    permission_mode_aliases: &["untrusted", "on-request", "never"],
    permission_sandboxes: &[],
    approves_through_questions: false,
    acp: Some(super::Acp {
        acp_program: None,
        // Contributor mode stays off for cagents' ACP sessions.
        acp_args: &["acp", "--contributor-mode", "off"],
        mode_option: "--approval-mode",
        effort_option: "--reasoning-effort",
        // Its terminal's approval modes, which its sessions call "Ask before
        // unmatched actions", "Ask on request" and "Allow all". The session's
        // fourth, "Deny unmatched actions", has no terminal option.
        modes: &[
            ("untrusted", "manual"),
            ("on-request", "auto"),
            ("never", "bypassPermissions"),
        ],
        default_mode: "on-request",
    }),
    chat_title: "Muse chat",
    family_label: "Muse",
    search_aliases: &["muse", "meta"],
    login_args: Some(&["login"]),
    device_login_args: None,
    home_variable: None,
    preserved_env_prefixes: &["MUSE"],
    ambient_root_env_vars: &["HOME", "XDG_DATA_HOME"],
    #[cfg(feature = "host")]
    forwards_to_native_child: false,
};

/// Where Muse keeps its durable session data: `$XDG_DATA_HOME/muse`, by the
/// XDG Base Directory Specification (which ignores a relative `XDG_DATA_HOME`),
/// falling back to `$HOME/.local/share/muse`.
pub fn data_root_in(environment: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    environment("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|data| data.is_absolute())
        .or_else(|| {
            environment("HOME")
                .filter(|home| !home.is_empty())
                .map(|home| Path::new(&home).join(".local/share"))
        })
        .map(|data| data.join("muse"))
}

/// Directory entries looked at when finding a conversation by its ID, which
/// alone does not say which day it was started on.
const MAX_DATE_ENTRIES: usize = 50_000;
/// How much of a log's start is read for what the conversation opened with.
/// Muse names a session, and records what it was first asked, within the
/// first few kilobytes; a pasted request can be longer.
const OPENING_BYTES: u64 = 256 * 1024;

/// The log of conversation `id` in Muse's data folder, `root`.
pub fn open_session_log(root: &Root, id: &str) -> Result<File, String> {
    let parsed = uuid::Uuid::parse_str(id).map_err(|_| "Muse's conversation ID is invalid")?;
    if !parsed.hyphenated().to_string().eq_ignore_ascii_case(id) {
        return Err("Muse's conversation ID is invalid".into());
    }
    let sessions =
        open_directory_beneath(root, Path::new("sessions")).map_err(|error| error.to_string())?;
    let file = Path::new(id).join("session.jsonl");
    let mut remaining = MAX_DATE_ENTRIES;
    let mut found = None;
    for date in dates(&sessions, &mut remaining)? {
        match open_beneath(&sessions, &date.join(&file)) {
            Ok(log) if log.metadata().is_ok_and(|metadata| metadata.is_file()) => {
                if found.replace(log).is_some() {
                    return Err("Muse saved more than one log for this conversation".into());
                }
            }
            Err(error) if error.is_not_found() => {}
            // A symlink or a file can look like a date when listing
            // the month. It cannot contain a candidate conversation.
            Err(_) if open_directory_beneath(&sessions, &date).is_err() => {}
            Err(error) => return Err(error.to_string()),
            Ok(_) => return Err("Muse's conversation log is not a regular file".into()),
        }
    }
    found.ok_or_else(|| "Muse's saved conversation log is missing".into())
}

/// Every `YEAR/MONTH/DAY` folder Muse keeps conversations in.
fn dates(sessions: &Root, remaining: &mut usize) -> Result<Vec<PathBuf>, String> {
    let mut dates = Vec::new();
    for year in date_entries(sessions, Path::new(""), 4, 1..=9_999, remaining)? {
        for month in date_entries(sessions, Path::new(&year), 2, 1..=12, remaining)? {
            let month = Path::new(&year).join(month);
            dates.extend(
                date_entries(sessions, &month, 2, 1..=31, remaining)?
                    .into_iter()
                    .map(|day| month.join(day)),
            );
        }
    }
    Ok(dates)
}

fn date_entries(
    root: &Root,
    path: &Path,
    digits: usize,
    range: std::ops::RangeInclusive<u16>,
    remaining: &mut usize,
) -> Result<Vec<OsString>, String> {
    let (entries, more) = match first_entries_beneath(root, path, *remaining) {
        Ok(entries) => entries,
        // A date-shaped entry that isn't a searchable directory is not a
        // source of history. Its children cannot be resolved through it.
        Err(_) if !path.as_os_str().is_empty() => return Ok(Vec::new()),
        Err(error) => return Err(error.to_string()),
    };
    if more {
        return Err("Muse's saved conversation tree is too large to search".into());
    }
    *remaining -= entries.len();
    Ok(entries
        .into_iter()
        .filter(|entry| {
            entry.to_str().is_some_and(|name| {
                name.len() == digits
                    && name.bytes().all(|byte| byte.is_ascii_digit())
                    && name
                        .parse::<u16>()
                        .is_ok_and(|value| range.contains(&value))
            })
        })
        .collect())
}

/// How a conversation's log opens.
///
/// Muse 1.4.24 gives every session two random words for a name, such as
/// "quiet-heron", and never writes a title about the conversation. ACP
/// reports that name as the session's `title` with nothing to tell it from
/// one the person chose with `/rename`. The log does tell: a
/// `session.name.changed` record's `source` is `automatic` or `user`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Opening {
    own_names: Vec<String>,
    /// The first thing asked in the conversation.
    pub request: Option<String>,
}

impl Opening {
    /// How conversation `id` opens, by its log in Muse's data folder.
    pub fn read(data: &Path, id: &str) -> Result<Self, String> {
        let root = Root::open(data).map_err(|error| error.to_string())?;
        Ok(Self::of(id, open_session_log(&root, id)?))
    }

    /// [`Self::read`] for each of `ids`, finding them in one look through
    /// Muse's folders. One whose log cannot be read is left out.
    pub fn read_all(data: &Path, ids: &HashSet<&str>) -> Vec<(String, Self)> {
        let Ok(sessions) = Root::open(data)
            .map_err(|error| error.to_string())
            .and_then(|root| {
                open_directory_beneath(&root, Path::new("sessions"))
                    .map_err(|error| error.to_string())
            })
        else {
            return Vec::new();
        };
        let mut remaining = MAX_DATE_ENTRIES;
        let mut found = Vec::new();
        for date in dates(&sessions, &mut remaining).unwrap_or_default() {
            let Ok((entries, _)) = first_entries_beneath(&sessions, &date, remaining) else {
                continue;
            };
            remaining -= entries.len();
            for id in entries.iter().filter_map(|entry| entry.to_str()) {
                if ids.contains(id)
                    && let Ok(log) = open_beneath(&sessions, &date.join(id).join("session.jsonl"))
                    && log.metadata().is_ok_and(|metadata| metadata.is_file())
                {
                    found.push((id.to_owned(), Self::of(id, log)));
                }
            }
        }
        found
    }

    fn of(id: &str, log: impl Read) -> Self {
        let mut opening = Self::default();
        let mut log = BufReader::new(log.take(OPENING_BYTES));
        let mut line = Vec::new();
        while (opening.own_names.is_empty() || opening.request.is_none())
            && log.read_until(b'\n', &mut line).is_ok_and(|read| read > 0)
        {
            if let Ok(record) = serde_json::from_slice::<Value>(&line) {
                if record["retained_frame"].is_string() {
                    for child in record["children"].as_array().into_iter().flatten() {
                        if let Some(record) = child["record_json"]
                            .as_str()
                            .and_then(|record| serde_json::from_str(record).ok())
                        {
                            opening.note(id, &record);
                        }
                    }
                } else {
                    opening.note(id, &record);
                }
            }
            line.clear();
        }
        opening
    }

    fn note(&mut self, id: &str, record: &Value) {
        if record["record_type"] != "event"
            || record["stream"]["kind"] != "session"
            || !record["stream"]["id"]
                .as_str()
                .is_some_and(|stream| stream.eq_ignore_ascii_case(id))
        {
            return;
        }
        let payload = &record["payload"];
        match record["payload_type"].as_str() {
            Some("session.name.changed") if payload["source"] == "automatic" => {
                self.own_names
                    .extend(payload["new_name"].as_str().map(str::to_owned));
            }
            Some("runtime.session") if self.request.is_none() && payload["kind"] == "run" => {
                let event = &payload["event"];
                if matches!(
                    event["kind"].as_str(),
                    Some("started" | "user_prompt_display")
                ) {
                    self.request = event["prompt"]
                        .as_str()
                        .filter(|prompt| !prompt.trim().is_empty())
                        .map(str::to_owned);
                }
            }
            _ => {}
        }
    }

    /// Whether `title` is the name Muse picked for the conversation.
    pub fn is_own_name(&self, title: &str) -> bool {
        self.own_names.iter().any(|own| own == title)
    }

    /// Whether `title`, which Muse gives the conversation, is one the person
    /// chose. A log that records no name of Muse's own cannot say, and a name
    /// nobody vouches for is not a title.
    pub fn is_chosen(&self, title: &str) -> bool {
        !self.own_names.is_empty() && !self.is_own_name(title)
    }
}

/// Muse's data folder for a conversation run as `recipe`.
pub fn data_root(recipe: &crate::model::LaunchRecipe) -> Option<PathBuf> {
    Provider::Muse.session_root(recipe).or_else(|| {
        // Muse can save sessions in an explicit data directory even on a
        // launch with no HOME.
        let data = Path::new(recipe.environment.get("XDG_DATA_HOME")?);
        data.is_absolute().then(|| data.join("muse"))
    })
}

/// What to call the conversation of `launch` instead of `saved`, a title
/// saved for it, where that is only the name Muse picked: builds before this
/// took that name for a title. `None` keeps `saved`. It reads files, once for
/// each conversation, so call it off the UI's thread.
pub fn instead_of_own_name(launch: &crate::chat::Launch, saved: &str) -> Option<String> {
    if saved.is_empty() || !opening(launch)?.is_own_name(saved) {
        return None;
    }
    Some(request_title(launch).unwrap_or_else(|| Provider::Muse.chat_title().to_owned()))
}

/// The short form of the first request in the conversation of `launch`. It
/// reads files, as [`instead_of_own_name`] does.
pub fn request_title(launch: &crate::chat::Launch) -> Option<String> {
    crate::workspace_model::request_title(opening(launch)?.request.as_deref()?)
}

fn opening(launch: &crate::chat::Launch) -> Option<Opening> {
    static READ: LazyLock<Mutex<HashMap<String, Opening>>> = LazyLock::new(Mutex::default);
    let id = launch.session_id.as_deref()?;
    if launch.provider != Provider::Muse {
        return None;
    }
    let known = READ
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(id)
        .cloned();
    if known.is_some() {
        return known;
    }
    let opening = Opening::read(&data_root(&launch.recipe)?, id).ok()?;
    // A conversation with no request yet may still get one.
    if opening.request.is_some() {
        READ.lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(id.to_owned(), opening.clone());
    }
    Some(opening)
}

/// The permission mode, as a launch spec names it, in which Muse can only
/// read and never asks: `denyUnmatched` (`dontAsk`) paired with
/// `--disable-write` and `--disable-shell`, which `muse acp` fixes for the
/// server's lifetime.
pub const READ_ONLY: &str = "dontAsk/read-only";

/// The options that launch Muse in [`READ_ONLY`]: deny unmatched actions and
/// withhold non-shell workspace writes and shell execution.
pub const READ_ONLY_OPTIONS: [&str; 4] = [
    "--approval-mode",
    "dontAsk",
    "--disable-write",
    "--disable-shell",
];

/// The permission mode of a chat that runs every action unasked while Muse's
/// sandbox still confines it: Muse's own `never` without
/// [`DISABLE_SANDBOX`], as its terminal starts. cagents shows a chat in it and
/// keeps it there, but offers only `bypassPermissions`, which has no sandbox.
pub const SANDBOXED_ALLOW_ALL: &str = "bypassPermissions/sandboxed";

/// Starts Muse without its sandbox, for as long as the process runs.
pub const DISABLE_SANDBOX: &str = "--disable-sandbox";

/// Whether Muse's command line `arguments`, its terminal's or its ACP
/// server's, turn its sandbox off. An option's value is never read as one.
pub fn disables_sandbox(arguments: &[String]) -> bool {
    let mut arguments = arguments.iter().map(String::as_str);
    while let Some(argument) = arguments.next() {
        match argument {
            DISABLE_SANDBOX | "--yolo" => return true,
            "--" => return false,
            option if Provider::Muse.is_value_option(option) => {
                arguments.next();
            }
            _ => {}
        }
    }
    false
}

/// Takes what turns the sandbox off, or approves everything, out of a command
/// line that is to start in another mode. `--yolo` also trusts the folder,
/// which stays.
pub fn restore_sandbox(arguments: &mut Vec<String>) {
    let mut given = std::mem::take(arguments).into_iter();
    let trusts = |kept: &[String]| kept.iter().any(|argument| argument == "--trust-workspace");
    while let Some(argument) = given.next() {
        match argument.as_str() {
            DISABLE_SANDBOX | "--disable-approval" => {}
            "--yolo" if trusts(arguments) || trusts(given.as_slice()) => {}
            "--yolo" => arguments.push("--trust-workspace".into()),
            "--" => {
                arguments.push(argument);
                arguments.extend(given);
                return;
            }
            option => {
                let value = Provider::Muse
                    .is_value_option(option)
                    .then(|| given.next())
                    .flatten();
                arguments.push(argument);
                arguments.extend(value);
            }
        }
    }
}

/// Muse's ACP mode identifiers paired with their cagents names.
pub const SESSION_MODES: &[(&str, &str)] = &[
    ("promptUnmatched", "manual"),
    ("onRequest", "auto"),
    ("denyUnmatched", "dontAsk"),
    ("allowAll", "bypassPermissions"),
];

/// Resolve a terminal spelling, an ACP identifier, or a cagents mode name
/// to the cagents name used to translate between launch surfaces.
pub fn approval_meaning(mode: &str) -> Option<&'static str> {
    let mode = ADAPTER.acp?.mode_meaning(mode);
    SESSION_MODES
        .iter()
        .find(|(session, meaning)| *session == mode || *meaning == mode)
        .map(|(_, meaning)| *meaning)
}

/// Returns an actionable explanation when `stderr` shows a misconfigured
/// `muse` wrapper script (for example, one that injects root options before a
/// subcommand or points to a missing `muse-upstream`).
pub fn wrapper_diagnostic(stderr: &str) -> Option<&'static str> {
    let lower = stderr
        .chars()
        .take(4096)
        .collect::<String>()
        .to_ascii_lowercase();
    if lower.contains("muse-upstream")
        && (lower.contains("no such file")
            || lower.contains("not found")
            || lower.contains("cannot execute")
            || lower.contains("permission denied"))
    {
        return Some(
            "Your `muse` wrapper points to a missing or unrunnable `muse-upstream` binary. Reinstall Muse or put `muse-upstream` on PATH.",
        );
    }
    let bad_arg = lower.contains("unexpected argument")
        || lower.contains("unknown argument")
        || lower.contains("unrecognized option");
    let mentions_subcommand = lower.contains("'acp'")
        || lower.contains("\"acp\"")
        || lower.contains("`acp`")
        || lower.contains("'usage'")
        || lower.contains("\"usage\"")
        || lower.contains("`usage`")
        || lower.contains("before a subcommand");
    if bad_arg && mentions_subcommand {
        return Some(
            "Your `muse` wrapper appears to pass options before the subcommand (`acp`/`usage`), which Muse refuses. Expose the unwrapped launcher as `muse-upstream` beside `muse` (or on PATH), or update the wrapper so subcommands come first.",
        );
    }
    None
}

/// Recognizes a pushed Muse `subagent_result` event or `<subagent_result>`
/// runtime context envelope and renders it as a subagent report delivery.
pub fn subagent_result_delivery(
    text: &str,
    meta: Option<&Value>,
) -> Option<crate::chat::ItemContent> {
    let meta_source = meta.and_then(|meta| {
        meta["source"]
            .as_str()
            .or_else(|| meta["dev.muse"]["source"].as_str())
            .or_else(|| meta["sessionUpdate"].as_str())
    });
    let from_meta = meta_source == Some("subagent_result");
    let trimmed = text.trim();
    let wrapped = unwrap_tag(trimmed, "subagent_result");
    if !from_meta && wrapped.is_none() {
        return None;
    }

    let (open_attrs, inner) = match wrapped {
        Some((attrs, body)) => (attrs, body.trim()),
        None => ("", trimmed),
    };

    let mut sender = meta
        .and_then(|meta| {
            meta["subagent_id"]
                .as_str()
                .or_else(|| meta["dev.muse"]["subagent_id"].as_str())
                .or_else(|| meta["agent_path"].as_str())
                .or_else(|| meta["dev.muse"]["agent_path"].as_str())
        })
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .unwrap_or_default();
    let mut from = meta
        .and_then(|meta| {
            meta["task_name"]
                .as_str()
                .or_else(|| meta["dev.muse"]["task_name"].as_str())
                .or_else(|| meta["agent_path"].as_str())
                .or_else(|| meta["dev.muse"]["agent_path"].as_str())
        })
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .unwrap_or_default();
    let mut summary = meta
        .and_then(|meta| {
            meta["summary"]
                .as_str()
                .or_else(|| meta["dev.muse"]["summary"].as_str())
        })
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .unwrap_or_default();

    if sender.is_empty()
        && let Some(attr) = xml_attr(open_attrs, "subagent_id")
            .or_else(|| xml_attr(open_attrs, "id"))
            .or_else(|| xml_attr(open_attrs, "agent_path"))
    {
        sender = attr.to_owned();
    }
    if from.is_empty()
        && let Some(attr) = xml_attr(open_attrs, "task_name")
            .or_else(|| xml_attr(open_attrs, "name"))
            .or_else(|| xml_attr(open_attrs, "agent_path"))
    {
        from = attr.to_owned();
    }

    let mut body = inner.to_owned();
    if let Ok(parsed) = serde_json::from_str::<Value>(inner)
        && parsed.is_object()
    {
        if sender.is_empty()
            && let Some(id) = parsed["subagent_id"]
                .as_str()
                .or_else(|| parsed["agent_path"].as_str())
                .map(str::trim)
                .filter(|value| !value.is_empty())
        {
            sender = id.to_owned();
        }
        if from.is_empty()
            && let Some(name) = parsed["task_name"]
                .as_str()
                .or_else(|| parsed["agent_path"].as_str())
                .map(str::trim)
                .filter(|value| !value.is_empty())
        {
            from = name.to_owned();
        }
        if summary.is_empty()
            && let Some(text) = parsed["summary"]
                .as_str()
                .map(str::trim)
                .filter(|value| !value.is_empty())
        {
            summary = text.to_owned();
        }
        if let Some(result) = ["result", "final_answer", "answer", "message", "summary"]
            .into_iter()
            .find_map(|key| {
                parsed[key]
                    .as_str()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
            })
        {
            body = result.to_owned();
        }
    } else if wrapped.is_some() {
        if sender.is_empty()
            && let Some((_, id)) = unwrap_tag(inner, "subagent_id")
                .or_else(|| unwrap_tag(inner, "agent_path"))
                .filter(|(_, value)| !value.trim().is_empty())
        {
            sender = id.trim().to_owned();
        }
        if from.is_empty()
            && let Some((_, name)) = unwrap_tag(inner, "task_name")
                .or_else(|| unwrap_tag(inner, "agent_path"))
                .filter(|(_, value)| !value.trim().is_empty())
        {
            from = name.trim().to_owned();
        }
        if summary.is_empty()
            && let Some((_, text)) =
                unwrap_tag(inner, "summary").filter(|(_, value)| !value.trim().is_empty())
        {
            summary = text.trim().to_owned();
        }
        if let Some((_, result)) = unwrap_tag(inner, "result")
            .or_else(|| unwrap_tag(inner, "final_answer"))
            .or_else(|| unwrap_tag(inner, "output"))
            .or_else(|| unwrap_tag(inner, "message"))
        {
            body = result.trim().to_owned();
        }
    }

    if from == sender {
        from.clear();
    }
    if summary == body {
        summary.clear();
    }
    if sender.is_empty() && from.is_empty() && body.is_empty() && summary.is_empty() {
        return None;
    }
    Some(crate::chat::ItemContent::Delivery {
        kind: crate::chat::DeliveryKind::Report,
        from,
        sender,
        summary,
        body,
    })
}

fn unwrap_tag<'a>(text: &'a str, tag: &str) -> Option<(&'a str, &'a str)> {
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let start = text.find(&open)?;
    let after_name = &text[start + open.len()..];
    let first = after_name.chars().next()?;
    if first != '>' && !first.is_ascii_whitespace() {
        return None;
    }
    let gt = after_name.find('>')?;
    let attrs = &after_name[..gt];
    let rest = &after_name[gt + 1..];
    let end = rest.rfind(&close)?;
    Some((attrs, &rest[..end]))
}

fn xml_attr<'a>(attrs: &'a str, name: &str) -> Option<&'a str> {
    for quote in ['"', '\''] {
        let prefix = format!("{name}={quote}");
        if let Some(start) = attrs.find(&prefix) {
            let rest = &attrs[start + prefix.len()..];
            if let Some(end) = rest.find(quote) {
                let value = rest[..end].trim();
                if !value.is_empty() {
                    return Some(value);
                }
            }
        }
    }
    None
}

/// The executable a wrapper named `muse` conventionally runs.
const UPSTREAM: &str = "muse-upstream";

/// The Muse executable that takes a subcommand first, for `program`. Muse
/// refuses a root option before a subcommand, so a `muse` that is a wrapper
/// adding root options cannot run `acp`, `login` or `usage`; the launcher it
/// wraps, `muse-upstream`, can. That is chosen when it is beside `program`
/// or on `path`; otherwise `program` is. A relative `program` or `path` entry
/// is taken from `directory`, as a launch's is.
pub(super) fn subcommand_program(program: &str, directory: &Path, path: &str) -> String {
    let named = Path::new(program);
    if named.file_name().and_then(|name| name.to_str()) != Some(ADAPTER.executable) {
        return program.to_owned();
    }
    let runnable = |path: &Path| {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(directory.join(path))
            .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
    };
    if program.contains('/') {
        let beside = named.with_file_name(UPSTREAM);
        if runnable(&beside) {
            return beside.to_string_lossy().into_owned();
        }
    }
    if std::env::split_paths(path)
        .map(|directory| directory.join(UPSTREAM))
        .any(|candidate| runnable(&candidate))
    {
        return UPSTREAM.to_owned();
    }
    program.to_owned()
}

/// Models Muse marks "contributor": cheaper because Meta may use the
/// conversation, including messages between sessions, for product
/// improvement. cagents shares no data unless asked, so it never offers them.
#[cfg(any(feature = "ui", feature = "host"))]
pub fn offers_model(model: &str) -> bool {
    !model.ends_with("-contributor")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    const SESSION: &str = "01a1f155-1f9e-7081-b35f-88ead0a9187d";
    const CHILD: &str = "01a1f155-1f9e-7081-b35f-88ead0a9187e";

    fn log_path(root: &Path, year: &str, session: &str) -> std::path::PathBuf {
        root.join("sessions")
            .join(year)
            .join("12/02")
            .join(session)
            .join("session.jsonl")
    }

    #[test]
    fn finds_only_an_exact_saved_session_in_its_date_tree() {
        let directory = tempfile::tempdir().unwrap();
        let root = Root::open(directory.path()).unwrap();
        let earlier = log_path(directory.path(), "2025", SESSION);
        let other = log_path(directory.path(), "2026", CHILD);
        let outside_dates = log_path(directory.path(), "archive", SESSION);
        for (path, text) in [
            (&earlier, "wanted"),
            (&other, "other"),
            (&outside_dates, "archive"),
        ] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        let mut contents = String::new();
        open_session_log(&root, SESSION)
            .unwrap()
            .read_to_string(&mut contents)
            .unwrap();
        assert_eq!(contents, "wanted");
        assert!(open_session_log(&root, &SESSION[..8]).is_err());
        assert!(open_session_log(&root, "../other/session.jsonl").is_err());

        let duplicate = log_path(directory.path(), "2026", SESSION);
        fs::create_dir_all(duplicate.parent().unwrap()).unwrap();
        fs::write(duplicate, "duplicate").unwrap();
        assert!(
            open_session_log(&root, SESSION)
                .unwrap_err()
                .contains("more than one")
        );
    }

    #[test]
    fn a_session_or_log_symlink_is_not_a_transcript_source() {
        let directory = tempfile::tempdir().unwrap();
        let root = Root::open(directory.path()).unwrap();
        let log = log_path(directory.path(), "2026", SESSION);
        let session = log.parent().unwrap();
        fs::create_dir_all(session.parent().unwrap()).unwrap();
        let unrelated = directory.path().join("unrelated");
        fs::create_dir(&unrelated).unwrap();
        let other_log = unrelated.join("session.jsonl");
        fs::write(&other_log, "not the requested conversation").unwrap();

        symlink(&unrelated, session).unwrap();
        assert!(open_session_log(&root, SESSION).is_err());
        fs::remove_file(session).unwrap();
        fs::create_dir(session).unwrap();
        symlink(other_log, log).unwrap();
        assert!(open_session_log(&root, SESSION).is_err());
    }

    #[test]
    fn wrapper_diagnostic_explains_misconfigured_muse_wrappers() {
        assert!(
            wrapper_diagnostic(
                "/home/user/.local/bin/muse: line 3: muse-upstream: No such file or directory"
            )
            .is_some_and(|msg| msg.contains("muse-upstream"))
        );
        assert!(
            wrapper_diagnostic("error: unexpected argument 'acp' found")
                .is_some_and(|msg| msg.contains("before the subcommand"))
        );
        assert!(
            wrapper_diagnostic("muse: unknown argument 'usage'")
                .is_some_and(|msg| msg.contains("before the subcommand"))
        );
        assert_eq!(wrapper_diagnostic("network unreachable"), None);
    }

    #[test]
    fn subagent_result_delivery_parses_xml_json_and_metadata() {
        use crate::chat::{DeliveryKind, ItemContent};
        let xml = "<subagent_result subagent_id=\"sub-1\" task_name=\"Reviewer\"><summary>Review done</summary><result>All tests pass.</result></subagent_result>";
        assert_eq!(
            subagent_result_delivery(xml, None),
            Some(ItemContent::Delivery {
                kind: DeliveryKind::Report,
                from: "Reviewer".into(),
                sender: "sub-1".into(),
                summary: "Review done".into(),
                body: "All tests pass.".into(),
            })
        );

        let meta = serde_json::json!({
            "dev.muse": {
                "source": "subagent_result",
                "subagent_id": "sub-2",
                "task_name": "Scout",
            }
        });
        assert_eq!(
            subagent_result_delivery("Found 3 call sites.", Some(&meta)),
            Some(ItemContent::Delivery {
                kind: DeliveryKind::Report,
                from: "Scout".into(),
                sender: "sub-2".into(),
                summary: String::new(),
                body: "Found 3 call sites.".into(),
            })
        );

        let json_wrapped = "<subagent_result>{\"subagent_id\":\"sub-3\",\"final_answer\":\"Clean diff.\"}</subagent_result>";
        assert_eq!(
            subagent_result_delivery(json_wrapped, None),
            Some(ItemContent::Delivery {
                kind: DeliveryKind::Report,
                from: String::new(),
                sender: "sub-3".into(),
                summary: String::new(),
                body: "Clean diff.".into(),
            })
        );

        assert_eq!(subagent_result_delivery("Ordinary prompt", None), None);
    }

    #[test]
    fn data_root_in_follows_xdg_data_home_or_home_fallback() {
        let env = |vars: &[(&str, &str)]| {
            let map: HashMap<String, String> = vars
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect();
            move |name: &str| map.get(name).cloned()
        };
        assert_eq!(
            data_root_in(&env(&[("HOME", "/home/alice")])),
            Some(PathBuf::from("/home/alice/.local/share/muse"))
        );
        assert_eq!(
            data_root_in(&env(&[
                ("HOME", "/home/alice"),
                ("XDG_DATA_HOME", "relative/data"),
            ])),
            Some(PathBuf::from("/home/alice/.local/share/muse"))
        );
        assert_eq!(
            data_root_in(&env(&[
                ("HOME", "/home/alice"),
                ("XDG_DATA_HOME", "/srv/xdg-data"),
            ])),
            Some(PathBuf::from("/srv/xdg-data/muse"))
        );
        assert_eq!(data_root_in(&env(&[])), None);
    }

    #[test]
    fn the_switches_that_turn_the_sandbox_off_are_read_and_taken_out_again() {
        let strings = |arguments: &[&str]| -> Vec<String> {
            arguments.iter().map(|&argument| argument.into()).collect()
        };
        for (arguments, off, restored) in [
            (&[][..], false, &[][..]),
            (&["--disable-sandbox"], true, &[]),
            (
                &["--model", "m", "--yolo", "-c", "k=v"],
                true,
                &["--model", "m", "--trust-workspace", "-c", "k=v"],
            ),
            (
                &["--yolo", "--trust-workspace"],
                true,
                &["--trust-workspace"],
            ),
            (&["--disable-approval"], false, &[]),
            // Another option's value, and a prompt, turn nothing off.
            (
                &["-c", "--disable-sandbox"],
                false,
                &["-c", "--disable-sandbox"],
            ),
            (&["--", "--yolo"], false, &["--", "--yolo"]),
        ] {
            let mut arguments = strings(arguments);
            assert_eq!(disables_sandbox(&arguments), off, "{arguments:?}");
            restore_sandbox(&mut arguments);
            assert_eq!(arguments, restored);
            assert!(!disables_sandbox(&arguments), "{arguments:?}");
        }
    }
}
