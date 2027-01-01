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
    session_file_id: |stem| Some(rollout_ids(stem)?.0),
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
    new_conversation_options: &[],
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
    chat_title: "Codex chat",
    family_label: "Codex",
    search_aliases: &["chatgpt", "codex", "openai"],
    login_args: Some(&["login"]),
    device_login_args: Some(&["login", "--device-auth"]),
    home_variable: Some("CODEX_HOME"),
    preserved_env_prefixes: &["CODEX", "OPENAI"],
    ambient_root_env_vars: &["HOME", "CODEX_HOME"],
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

/// The IDs in a rollout's name, given without its extension: the thread's
/// and, in one that Codex began when the person went back to an earlier
/// message, the rollout's own. Such a rollout is named
/// `rollout-<time>-<thread>_<rollout>`, any other `rollout-<time>-<thread>`.
#[doc(hidden)]
pub fn rollout_ids(stem: &str) -> Option<(&str, Option<&str>)> {
    fn last_id(text: &str) -> Option<&str> {
        text.get(text.len().checked_sub(36)?..)
    }
    let last = last_id(stem.strip_prefix("rollout-")?)?;
    let thread = stem[..stem.len() - last.len()]
        .strip_suffix('_')
        .and_then(last_id)
        .filter(|thread| uuid::Uuid::parse_str(thread).is_ok());
    Some(match thread {
        Some(thread) => (thread, Some(last)),
        None => (last, None),
    })
}

/// Directory entries a rollout search visits before giving up.
#[cfg(any(feature = "ui", feature = "host"))]
#[doc(hidden)]
pub const ROLLOUT_SCAN: usize = 262_144;

#[cfg(any(feature = "ui", feature = "host"))]
pub const MISSING: &str = "The Codex thread's rollout is missing";

/// Where Codex keeps, among other things, which rollout each thread is at.
#[cfg(any(feature = "ui", feature = "host"))]
const STATE_DB: &str = "state_5.sqlite";

/// The rollout that thread `id` under a Codex home is at.
///
/// Codex files each as `sessions/YYYY/MM/DD/rollout-<time>-<id>.jsonl`, dated
/// locally. When the person goes back to an earlier message it leaves that
/// file as it was and goes on in a new one, filed on the day it did; its index
/// says which one the thread is at.
///
/// Without it, every day is searched. An index that doesn't have the thread
/// tells of no later rollout, so the days around the one that a time-ordered
/// thread ID names are searched first. The home itself may be a link, as when
/// it is kept with other configuration; links inside it are refused and the
/// scan is bounded, so a damaged or hostile history cannot redirect or stall
/// it.
#[cfg(any(feature = "ui", feature = "host"))]
pub fn rollout(home: &std::path::Path, id: &str) -> Result<PathBuf, String> {
    check_thread_id(id)?;
    let home = resolved_home(home)?;
    let sessions = home.join("sessions");
    let mut budget = ROLLOUT_SCAN;
    let named = |thread: &str, _: Option<&str>| thread == id;
    match indexed_rollout(&home, id) {
        Ok(Some(path)) if path.starts_with(&sessions) => return Ok(path),
        // The thread is archived. Rollouts it left behind stay in the tree.
        Ok(Some(_)) => return Err(MISSING.into()),
        Ok(None) => {
            let mut found = Vec::new();
            for day in creation_days(id) {
                find_rollouts(&sessions.join(day), 1, &named, &mut budget, &mut found)?;
            }
            if !found.is_empty() {
                return current_rollout(found);
            }
        }
        // The thread may have gone on in a rollout filed on any later day.
        Err(error) => tracing::debug!(%error, "Codex's thread index does not help"),
    }
    let mut found = Vec::new();
    find_rollouts(&sessions, 4, &named, &mut budget, &mut found)?;
    current_rollout(found)
}

/// A rollout Codex archived, which it moves out of the dated tree into one
/// flat directory.
#[cfg(feature = "host")]
pub fn archived_rollout(home: &std::path::Path, id: &str) -> Result<PathBuf, String> {
    check_thread_id(id)?;
    let home = resolved_home(home)?;
    let archive = home.join("archived_sessions");
    if let Ok(Some(path)) = indexed_rollout(&home, id)
        && path.starts_with(&archive)
    {
        return Ok(path);
    }
    let mut found = Vec::new();
    let mut budget = ROLLOUT_SCAN;
    let named = |thread: &str, _: Option<&str>| thread == id;
    find_rollouts(&archive, 1, &named, &mut budget, &mut found)?;
    current_rollout(found)
}

/// What a rollout's first record says of the conversation in it.
#[cfg(feature = "host")]
#[derive(Default, serde::Deserialize)]
pub struct RolloutHead {
    /// The thread, which stays the same in every rollout of it.
    pub id: Option<String>,
    #[doc(hidden)]
    pub history_mode: Option<String>,
    #[doc(hidden)]
    pub history_base: Option<HistoryBase>,
    subagent_history_start_ordinal: Option<u64>,
}

/// The rollout that holds what came before another's first record, and how
/// much of it does. It may have gone on since, without the other.
#[cfg(feature = "host")]
#[derive(serde::Deserialize)]
pub struct HistoryBase {
    /// Codex's name for it is older than rollouts with an ID of their own.
    #[serde(rename = "thread_id")]
    pub rollout: String,
    #[doc(hidden)]
    pub end_ordinal_exclusive: u64,
    pub end_byte_offset: u64,
}

#[cfg(feature = "host")]
impl RolloutHead {
    /// Reads it from the start of a rollout. One that says nothing, as an
    /// empty file does, leaves everything out.
    pub fn read(rollout: impl std::io::Read) -> Self {
        Self::try_read(rollout).unwrap_or_default()
    }

    /// Like [`Self::read`], for what may only go on from a rollout that says
    /// what it is.
    #[doc(hidden)]
    pub fn try_read(rollout: impl std::io::Read) -> std::io::Result<Self> {
        use std::io::BufRead as _;
        const BYTES: u64 = 1024 * 1024;
        #[derive(serde::Deserialize)]
        #[serde(tag = "type", content = "payload", rename_all = "snake_case")]
        enum Record {
            SessionMeta(RolloutHead),
        }
        let mut reader = std::io::BufReader::new(rollout.take(BYTES));
        let mut line = Vec::new();
        while line.trim_ascii().is_empty() {
            line.clear();
            if reader.read_until(b'\n', &mut line)? == 0 {
                return Err(std::io::Error::other(
                    "The rollout is missing bounded session metadata.",
                ));
            }
        }
        let Record::SessionMeta(head) = serde_json::from_slice(&line).map_err(|_| {
            std::io::Error::other("The rollout starts with unsupported session metadata.")
        })?;
        Ok(head)
    }

    /// Whether Codex records everything said in it as items, whose messages
    /// are only what was said, beside the messages its model is given.
    pub fn paginated(&self) -> bool {
        self.history_mode.as_deref() == Some("paginated")
    }

    /// Where the conversation before this rollout is. What a subagent only
    /// inherited for its model to know is not part of its own.
    pub fn base(self) -> Option<HistoryBase> {
        let own = self.subagent_history_start_ordinal.unwrap_or(0);
        self.history_base
            .filter(|base| base.end_byte_offset > 0 && base.end_ordinal_exclusive > own)
    }
}

/// The rollout with the ID `id` that the one at `rollout` continues, wherever
/// in the same Codex home it is.
#[cfg(feature = "host")]
pub fn base_rollout(rollout: &std::path::Path, id: &str) -> Result<PathBuf, String> {
    check_thread_id(id)?;
    let home = rollout
        .ancestors()
        .find(|directory| {
            directory
                .file_name()
                .is_some_and(|name| name == "sessions" || name == "archived_sessions")
        })
        .and_then(std::path::Path::parent)
        .ok_or(MISSING)?;
    let sessions = home.join("sessions");
    let mut budget = ROLLOUT_SCAN;
    // The first rollout of a thread goes by the thread's ID.
    let named = |thread: &str, own: Option<&str>| own.unwrap_or(thread) == id;
    let mut found = Vec::new();
    for day in creation_days(id) {
        find_rollouts(&sessions.join(day), 1, &named, &mut budget, &mut found)?;
    }
    for (directory, depth) in [(home.join("archived_sessions"), 1), (sessions, 4)] {
        if found.is_empty() {
            find_rollouts(&directory, depth, &named, &mut budget, &mut found)?;
        }
    }
    match <[PathBuf; 1]>::try_from(found) {
        Ok([path]) => Ok(path),
        Err(found) if found.is_empty() => Err(MISSING.into()),
        Err(_) => Err("Codex has more than one rollout of that ID".into()),
    }
}

/// The rollout Codex's index has thread `id` at, or nothing when it doesn't
/// have the thread. It is an error when there is no index in the canonical
/// `home`, as when Codex was told to keep it elsewhere, or when what it names
/// is not a file of that thread's there.
#[cfg(any(feature = "ui", feature = "host"))]
fn indexed_rollout(home: &std::path::Path, id: &str) -> Result<Option<PathBuf>, String> {
    use rusqlite::OptionalExtension as _;
    let index = thread_index(home)?.ok_or("Codex keeps no thread index in its home")?;
    let Some(path) = index
        .query_row(
            "SELECT rollout_path FROM threads WHERE id = ?1",
            [id],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|error| error.to_string())?
    else {
        return Ok(None);
    };
    PathBuf::from(path)
        .canonicalize()
        .ok()
        .filter(|path| {
            path.is_file()
                && path
                    .extension()
                    .is_some_and(|extension| extension == "jsonl")
                && ["sessions", "archived_sessions"]
                    .iter()
                    .any(|directory| path.starts_with(home.join(directory)))
                && path
                    .file_stem()
                    .and_then(|stem| rollout_ids(stem.to_str()?))
                    .is_some_and(|(thread, _)| thread == id)
        })
        .map(Some)
        .ok_or_else(|| "Codex's thread index names no rollout of the thread".into())
}

/// Codex's thread index in the canonical `home`, opened to read, or nothing
/// where Codex keeps none.
#[cfg(any(feature = "ui", feature = "host"))]
#[doc(hidden)]
pub fn thread_index(home: &std::path::Path) -> Result<Option<rusqlite::Connection>, String> {
    use rusqlite::{OpenFlags, config::DbConfig};
    let regular_file = |name: &str| {
        let path = home.join(name);
        match std::fs::symlink_metadata(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Ok(metadata) if metadata.is_file() => Ok(Some(path)),
            Ok(_) => Err(format!("{} is not a regular file.", path.display())),
            Err(error) => Err(error.to_string()),
        }
    };
    let Some(path) = regular_file(STATE_DB)? else {
        return Ok(None);
    };
    for suffix in ["-wal", "-shm", "-journal"] {
        regular_file(&format!("{STATE_DB}{suffix}"))?;
    }
    let index = rusqlite::Connection::open_with_flags(
        crate::secure_file::sqlite_path(&path),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|error| error.to_string())?;
    index
        .set_db_config(DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, false)
        .and_then(|_| index.busy_timeout(std::time::Duration::from_millis(500)))
        .map_err(|error| error.to_string())?;
    Ok(Some(index))
}

/// Every rollout file under a Codex home, live and archived, relative to it.
/// Unlike [`rollout`] this includes compressed ones and those a thread that
/// went back to an earlier message has besides. The archive itself may be a
/// link, as to another disk, and one that can't be read counts as empty: few
/// threads need it. Other links inside the home aren't followed.
#[cfg(feature = "host")]
pub fn rollout_files(home: &std::path::Path) -> std::io::Result<Vec<PathBuf>> {
    let home = match home.canonicalize() {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        home => home?,
    };
    let mut budget = ROLLOUT_SCAN;
    let mut live = Vec::new();
    let listed = |name: &str| {
        name.strip_suffix(".zst")
            .unwrap_or(name)
            .strip_suffix(".jsonl")
            .and_then(rollout_ids)
            .is_some()
    };
    find_files(&home.join("sessions"), 4, &listed, &mut budget, &mut live)?;
    let mut archived = Vec::new();
    if let Ok(archive) = home.join("archived_sessions").canonicalize()
        && let Err(error) = find_files(&archive, 1, &listed, &mut budget, &mut archived)
    {
        if budget == 0 {
            return Err(error);
        }
        tracing::warn!(%error, "cannot read the Codex archive");
    }
    let live = live
        .iter()
        .filter_map(|file| file.strip_prefix(&home).ok())
        .map(PathBuf::from);
    let archived = archived
        .iter()
        .filter_map(|file| file.file_name())
        .map(|name| std::path::Path::new("archived_sessions").join(name));
    Ok(live.chain(archived).collect())
}

/// The Codex home with its links resolved, or a missing history when there
/// is none.
#[cfg(any(feature = "ui", feature = "host"))]
fn resolved_home(home: &std::path::Path) -> Result<PathBuf, String> {
    match home.canonicalize() {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Err(MISSING.into()),
        result => result.map_err(|error| format!("The Codex history is unavailable: {error}")),
    }
}

#[cfg(any(feature = "ui", feature = "host"))]
fn check_thread_id(id: &str) -> Result<(), String> {
    if id.len() != 36 || uuid::Uuid::parse_str(id).is_err() {
        return Err("Codex thread ID is not an exact UUID".into());
    }
    Ok(())
}

/// Which of a thread's rollouts it is at: the newest, once Codex began
/// another for it. Two that Codex never named so are not told apart.
#[cfg(any(feature = "ui", feature = "host"))]
fn current_rollout(mut found: Vec<PathBuf>) -> Result<PathBuf, String> {
    found.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
    let newest = found.pop().ok_or(MISSING)?;
    let has_own_id = newest
        .file_stem()
        .and_then(|stem| rollout_ids(stem.to_str()?))
        .is_some_and(|(_, rollout)| rollout.is_some());
    if found.is_empty() || has_own_id {
        Ok(newest)
    } else {
        Err("The Codex thread has more than one rollout".into())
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

/// Finds the rollouts whose IDs `named` accepts. Compressed ones, which only
/// Codex reads, are left out.
#[cfg(any(feature = "ui", feature = "host"))]
fn find_rollouts(
    root: &std::path::Path,
    depth: usize,
    named: &dyn Fn(&str, Option<&str>) -> bool,
    budget: &mut usize,
    found: &mut Vec<PathBuf>,
) -> Result<(), String> {
    let wanted = |name: &str| {
        name.strip_suffix(".jsonl")
            .and_then(rollout_ids)
            .is_some_and(|(thread, rollout)| named(thread, rollout))
    };
    find_files(root, depth, &wanted, budget, found).map_err(|error| error.to_string())
}

/// Finds the files whose names `wanted` accepts, `depth` directories deep.
#[cfg(any(feature = "ui", feature = "host"))]
#[doc(hidden)]
pub fn find_files(
    root: &std::path::Path,
    depth: usize,
    wanted: &dyn Fn(&str) -> bool,
    budget: &mut usize,
    found: &mut Vec<PathBuf>,
) -> std::io::Result<()> {
    if depth == 0 {
        return Ok(());
    }
    crate::secure_file::reject_symlink_components(root)?;
    let entries = match std::fs::read_dir(root) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        entries => entries?,
    };
    for entry in entries {
        if *budget == 0 {
            return Err(std::io::Error::other(
                "The Codex history is too large to search",
            ));
        }
        *budget -= 1;
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            find_files(&entry.path(), depth - 1, wanted, budget, found)?;
        } else if kind.is_file() && entry.file_name().to_str().is_some_and(wanted) {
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

        // Only Codex reads one it compressed, but it is there.
        let compressed = path.with_extension("jsonl.zst");
        std::fs::rename(&path, &compressed).unwrap();
        assert!(rollout(&home, id).unwrap_err().contains("missing"));
        let listed = rollout_files(&home).unwrap();
        assert!(listed.contains(&compressed.strip_prefix(&home).unwrap().to_owned()));
        std::fs::rename(&compressed, &path).unwrap();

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

    #[test]
    fn a_thread_taken_back_to_an_earlier_message_is_read_where_it_went_on() {
        let id = "01a1b0ba-e200-7000-8000-000000000002";
        let own = "01a1bf2d-9600-7000-8000-000000000003";
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().canonicalize().unwrap();
        let file = |directory: &str, name: String| {
            let directory = home.join(directory);
            std::fs::create_dir_all(&directory).unwrap();
            let path = directory.join(name);
            std::fs::write(&path, "").unwrap();
            path
        };
        let first = file(
            "sessions/2026/11/06",
            format!("rollout-2026-11-06T10-00-00-{id}.jsonl"),
        );
        // Days later, so not where a search by the thread's age begins.
        let name = format!("rollout-2026-11-09T10-00-00-{id}_{own}.jsonl");
        let later = file("sessions/2026/11/09", name.clone());
        assert_eq!(rollout_ids("rollout-other"), None);
        for (path, rollout) in [(&first, None), (&later, Some(own))] {
            let stem = path.file_stem().unwrap().to_str().unwrap();
            assert_eq!(rollout_ids(stem), Some((id, rollout)));
            assert_eq!(Provider::Codex.session_file_id(path).as_deref(), Some(id));
        }

        // Codex may keep its index elsewhere.
        assert_eq!(rollout(&home, id).unwrap(), later);
        std::fs::write(home.join(STATE_DB), "").unwrap();
        let index = rusqlite::Connection::open(home.join(STATE_DB)).unwrap();
        // An index that can't be asked leaves the files' names to say.
        assert_eq!(rollout(&home, id).unwrap(), later);
        index
            .execute_batch("CREATE TABLE threads (id TEXT PRIMARY KEY, rollout_path TEXT NOT NULL)")
            .unwrap();
        let point = |path: &std::path::Path| {
            index
                .execute(
                    "INSERT OR REPLACE INTO threads VALUES (?1, ?2)",
                    [id, path.to_str().unwrap()],
                )
                .unwrap();
        };
        point(&later);
        assert_eq!(rollout(&home, id).unwrap(), later);
        point(&first);
        assert_eq!(rollout(&home, id).unwrap(), first);
        // It is not followed out of the history, nor to another thread.
        let outside = file("elsewhere", name.clone());
        point(&outside);
        assert_eq!(rollout(&home, id).unwrap(), later);
        let other = file(
            "sessions/2026/11/09",
            format!("rollout-2026-11-09T10-00-00-{own}.jsonl"),
        );
        point(&other);
        assert_eq!(rollout(&home, id).unwrap(), later);
        // One the index doesn't have is found by its name.
        assert_eq!(rollout(&home, own).unwrap(), other);

        // Archiving moves only the rollout the thread is at.
        std::fs::remove_file(&later).unwrap();
        let archived = file("archived_sessions", name);
        point(&archived);
        assert!(rollout(&home, id).unwrap_err().contains("missing"));
        assert_eq!(archived_rollout(&home, id).unwrap(), archived);
    }
}
