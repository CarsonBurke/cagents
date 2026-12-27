//! Live permission-mode tracking for Claude Code terminals (#7856).
//!
//! When the person switches Claude Code's mode inside a terminal (for example
//! with Shift+Tab), Claude records `"permissionMode"` on each subsequent main-
//! chain `type: "user"` entry in its `.jsonl` transcript.
//!
//! Security model:
//! - **Tightening** (`baseline.within(live)`) is always applied once a fresh
//!   entry is confirmed, because tightening can never raise privileges.
//! - **Loosening** above the launch baseline is allowed only when the caller
//!   is in the terminal's process tree (`allow_loosen`), `baseline` is not
//!   already `AutoRun` (`Claude::Auto`) or restricted by unreadable/capped
//!   settings, the reported mode is rankable, the entry's timestamp is at or
//!   after the Claude process's launch time (preventing `--resume` escalation
//!   from older transcripts), and the agent cannot write the transcript or
//!   session directory (outside `cwd`, all `--add-dir` paths, and all settings
//!   `permissions.additionalDirectories`; no symlink traversal; no uninspected
//!   CLI flags; and only strictly read-only `permissions.allow` rules across
//!   every Claude settings layer including managed policy).
//! - Any provider sandbox restriction carried by `baseline` is always preserved.

use std::{
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    time::SystemTime,
};

use serde::Deserialize;

use crate::{
    agent::{ClaudeTranscriptError, Provider},
    model::{LaunchRecipe, agent_recovery},
};

use super::{Ceiling, Restriction, Tier};

const CHUNK_BYTES: usize = 64 * 1024;
const MAX_SCAN_BYTES: usize = 32 * 1024 * 1024;
const MAX_LINE_BYTES: usize = 32 * 1024 * 1024;
const MAX_SETTINGS_BYTES: u64 = 1024 * 1024;

/// What a live Claude Code terminal's transcript says of its permission mode.
#[derive(Debug, PartialEq, Eq)]
pub enum LiveModeOutcome {
    /// No main-chain user entry with `permissionMode` at or after `started_at`.
    NoFreshMode,
    /// Confirmed main-chain user entry at or after `started_at`.
    Mode(String),
    /// A newer entry or the transcript itself was unreadable, corrupt, missing
    /// a timestamp, or exceeded scan bounds, so the live mode could not be
    /// established safely.
    UnreadableNewer,
}

#[derive(Deserialize)]
struct TranscriptEnvelope {
    #[serde(rename = "type")]
    kind: Option<String>,
    #[serde(rename = "permissionMode")]
    permission_mode: Option<String>,
    timestamp: Option<String>,
    #[serde(rename = "sessionId")]
    session_id: Option<serde_json::Value>,
    #[serde(rename = "isSidechain")]
    is_sidechain: Option<bool>,
    #[serde(rename = "isReplay")]
    is_replay: Option<bool>,
    #[serde(rename = "teamName")]
    team_name: Option<String>,
    parent_tool_use_id: Option<String>,
}

impl Ceiling {
    /// Refines a Claude terminal's launch/observed `baseline` ceiling with the
    /// live `permissionMode` from its active `.jsonl` transcript, when `process`
    /// identifies a live Claude Code process.
    pub fn claude_terminal_live(
        recipe: &LaunchRecipe,
        process: Option<(i32, u64)>,
        baseline: Self,
        allow_loosen: bool,
    ) -> Self {
        let Some((pid, start)) = process else {
            return baseline;
        };
        let Some((Provider::Claude, arguments)) = Provider::launched(recipe) else {
            return baseline;
        };
        let conversation = match LiveConversation::of(recipe, arguments, pid, start, None) {
            Ok(Some(conversation)) => conversation,
            Ok(None) => return baseline,
            Err(_) => return baseline.within(Self::unknown()),
        };
        let resolved = resolve_claude_live_ceiling(
            recipe,
            arguments,
            &conversation.session_root,
            &conversation.transcript,
            Some(pid),
            &conversation.id,
            conversation.started_at,
            baseline.clone(),
            allow_loosen,
        );
        // Re-verify process identity after I/O to prevent PID-reuse TOCTOU.
        if !agent_recovery::process_identity_matches(pid, start) {
            return baseline;
        }
        resolved
    }
}

/// The permission mode that the live Claude Code process `(pid, start)`, which
/// `recipe` launched in a terminal, had when somebody last wrote to it. Where
/// it doesn't say which conversation it holds, that is the one `known`.
pub fn claude_terminal_mode(
    recipe: &LaunchRecipe,
    (pid, start): (i32, u64),
    known: Option<&str>,
) -> LiveModeOutcome {
    let Some((Provider::Claude, arguments)) = Provider::launched(recipe) else {
        return LiveModeOutcome::NoFreshMode;
    };
    match LiveConversation::of(recipe, arguments, pid, start, known) {
        Ok(Some(conversation)) => read_live_claude_mode(
            &conversation.transcript,
            &conversation.id,
            conversation.started_at,
        ),
        Ok(None) => LiveModeOutcome::NoFreshMode,
        Err(_) => LiveModeOutcome::UnreadableNewer,
    }
}

/// The conversation that a live Claude Code process holds.
struct LiveConversation {
    id: String,
    session_root: PathBuf,
    transcript: PathBuf,
    /// When the process started, which is when its own entries begin.
    started_at: SystemTime,
}

impl LiveConversation {
    /// The one that the process `(pid, start)` holds, which is the one `known`
    /// where it names none. `None` where that isn't known either, or nothing is
    /// written yet. Fails where its transcript can't be told.
    fn of(
        recipe: &LaunchRecipe,
        arguments: &[String],
        pid: i32,
        start: u64,
        known: Option<&str>,
    ) -> Result<Option<Self>, ClaudeTranscriptError> {
        let Some((_, session_root)) = crate::chat::claude_launch_homes(recipe) else {
            return Ok(None);
        };
        let named = resolve_session_id(&session_root, arguments, pid, start);
        let Some(id) = named.or_else(|| known.map(str::to_owned)) else {
            return Ok(None);
        };
        let Ok(canonical_cwd) = fs::canonicalize(&recipe.working_directory) else {
            return Ok(None);
        };
        let transcript =
            match crate::agent::claude_transcript_for_start(&session_root, &canonical_cwd, &id) {
                Ok(path) => path,
                Err(ClaudeTranscriptError::Missing(_)) => return Ok(None),
                Err(error) => return Err(error),
            };
        Ok(u32::try_from(pid)
            .ok()
            .and_then(|pid| crate::process::clock::started_at(pid, start))
            .map(|started_at| Self {
                id,
                session_root,
                transcript,
                started_at,
            }))
    }
}

fn resolve_session_id(
    session_root: &Path,
    arguments: &[String],
    pid: i32,
    start: u64,
) -> Option<String> {
    if let Some(from_record) = agent_recovery::claude_live_session_id(session_root, pid, start) {
        // A matching `sessions/<pid>.json` outranks argv even when parked or
        // empty, so never fall back to `--resume` once the record exists.
        return from_record;
    }
    // Older Claude CLI without `sessions/<pid>.json`: parse options before `--`
    // and accept only an explicit UUID `--resume`/`-r` selector, never
    // `--continue`/`-c`.
    let parsed = claude_all_option_values(arguments)?;
    let mut resume_id = None;
    for (flag, values) in parsed {
        match flag {
            "--continue" | "-c" => return None,
            "--resume" | "-r" => {
                resume_id = values
                    .last()
                    .copied()
                    .filter(|id| uuid::Uuid::try_parse(id).is_ok());
            }
            _ => {}
        }
    }
    resume_id.map(str::to_owned)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn resolve_claude_live_ceiling(
    recipe: &LaunchRecipe,
    arguments: &[String],
    session_root: &Path,
    transcript_path: &Path,
    pid: Option<i32>,
    session_id: &str,
    started_at: SystemTime,
    baseline: Ceiling,
    allow_loosen: bool,
) -> Ceiling {
    match read_live_claude_mode(transcript_path, session_id, started_at) {
        LiveModeOutcome::NoFreshMode => baseline,
        LiveModeOutcome::UnreadableNewer => baseline.within(Ceiling::unknown()),
        LiveModeOutcome::Mode(mode) => {
            let mut live = Ceiling::confirmed(Provider::Claude, Some(&mode));
            // Propagate only an actual provider sandbox restriction; non-sandbox
            // restrictions (such as `UnreadableSettings`) keep `can_loosen = false`
            // so `baseline.within(live)` preserves the cap and its reason.
            if baseline.provider_sandbox {
                live = live.restricted(Restriction::Sandbox);
            }
            let baseline_blocks_loosen = baseline.capped.is_some()
                || (baseline.sandbox.is_some() && !baseline.provider_sandbox)
                // Claude's `auto` mode runs non-irreversible Bash unasked
                // outside a sandbox, so it must not self-promote to `Full`.
                || (!baseline.provider_sandbox && baseline.tier() >= Tier::AutoRun);
            let can_loosen = allow_loosen
                && !baseline_blocks_loosen
                && live.mode.is_some()
                && transcript_dir_safe_to_loosen(
                    recipe,
                    arguments,
                    session_root,
                    transcript_path,
                    pid,
                );
            if can_loosen {
                live
            } else {
                baseline.within(live)
            }
        }
    }
}

/// Parses Claude CLI options before `--`, preserving every value of multi-value
/// options (such as `--add-dir a b`) and `--resume`/`-r` selectors. Returns
/// `None` if an unknown option appears or a switch carries an unexpected inline
/// value (such as `--bare=false`).
pub(super) fn claude_all_option_values(arguments: &[String]) -> Option<Vec<(&str, Vec<&str>)>> {
    use crate::chat::fresh::{ArgumentArity, claude_arity};

    let arity = |flag: &str| {
        if Provider::Claude.is_switch(flag) || Provider::Claude.is_latest_selector(flag) {
            Some(ArgumentArity::Switch)
        } else if Provider::Claude.is_value_option(flag) || Provider::Claude.is_cwd_option(flag) {
            Some(ArgumentArity::Value)
        } else {
            claude_arity(flag).or(match flag {
                "-p"
                | "--print"
                | "--verbose"
                | "--include-partial-messages"
                | "--replay-user-messages" => Some(ArgumentArity::Switch),
                "--output-format" | "--input-format" | "--permission-prompt-tool" => {
                    Some(ArgumentArity::Value)
                }
                _ => None,
            })
        }
    };

    let mut options = Vec::new();
    let mut iter = arguments.iter().map(String::as_str).peekable();
    while let Some(argument) = iter.next() {
        if argument == "--" {
            break;
        }
        if !argument.starts_with('-') || argument == "-" {
            continue;
        }
        let (flag, inline) = argument
            .split_once('=')
            .map_or((argument, None), |(flag, value)| (flag, Some(value)));
        if Provider::Claude.is_identity_option(flag) {
            let values = match inline {
                Some(value) => vec![value],
                None => iter
                    .next_if(|next| !next.starts_with('-'))
                    .into_iter()
                    .collect(),
            };
            options.push((flag, values));
            continue;
        }
        let values = match (arity(flag)?, inline) {
            // A switch flag like `--bare=false` has an unexpected inline value:
            // fail closed instead of treating it as `--bare`.
            (ArgumentArity::Switch, Some(_)) => return None,
            (ArgumentArity::Switch, None) => Vec::new(),
            (_, Some(value)) => vec![value],
            (ArgumentArity::Value, None) => vec![iter.next()?],
            (ArgumentArity::Values, None) => {
                let mut collected = Vec::new();
                while let Some(next) = iter.next_if(|next| !next.starts_with('-')) {
                    collected.push(next);
                }
                collected
            }
        };
        options.push((flag, values));
    }
    Some(options)
}

/// Returns `true` only when the agent cannot write Claude's transcript or
/// session directory unasked.
pub(super) fn transcript_dir_safe_to_loosen(
    recipe: &LaunchRecipe,
    arguments: &[String],
    session_root: &Path,
    transcript_path: &Path,
    pid: Option<i32>,
) -> bool {
    if !session_root.is_absolute() || !transcript_path.is_absolute() {
        return false;
    }
    let Some(options) = claude_all_option_values(arguments) else {
        return false;
    };
    let mut add_dirs = Vec::new();
    for (flag, values) in &options {
        match *flag {
            // Uninspected settings, tool allowlists, custom prompt tools, MCP
            // servers, plugins, or custom agents could grant unasked write
            // access to the transcript directory.
            "--settings"
            | "--setting-sources"
            | "--allowedTools"
            | "--allowed-tools"
            | "--permission-prompt-tool"
            | "--mcp-config"
            | "--plugin-dir"
            | "--agent" => {
                return false;
            }
            "--add-dir" => add_dirs.extend(values.iter().copied()),
            _ => {}
        }
    }

    // Collect every directory the agent is allowed to edit inside its workspace.
    let Ok(canonical_cwd) = fs::canonicalize(&recipe.working_directory) else {
        return false;
    };
    let mut writable_roots = vec![canonical_cwd.clone()];
    for dir in add_dirs {
        let Some(canonical) = resolve_writable_dir(dir, &canonical_cwd, recipe) else {
            return false;
        };
        writable_roots.push(canonical);
    }

    // Refuse symlink traversal AT or BELOW `session_root` while still allowing
    // OS-level symlinks above `session_root` (such as `/home -> /var/home` or
    // `/var -> /private/var`).
    let Ok(raw_root_meta) = fs::symlink_metadata(session_root) else {
        return false;
    };
    if raw_root_meta.file_type().is_symlink() {
        return false;
    }
    let Ok(canonical_session_root) = fs::canonicalize(session_root) else {
        return false;
    };
    let projects_dir = session_root.join("projects");
    if let Ok(meta) = fs::symlink_metadata(&projects_dir)
        && meta.file_type().is_symlink()
    {
        return false;
    }
    let sessions_dir = session_root.join("sessions");
    if let Ok(meta) = fs::symlink_metadata(&sessions_dir)
        && meta.file_type().is_symlink()
    {
        return false;
    }
    if let Some(pid) = pid {
        let record = sessions_dir.join(format!("{pid}.json"));
        if fs::symlink_metadata(&record).is_ok() && !no_symlinks_under(session_root, &record) {
            return false;
        }
    }
    // `transcript_path` may be canonicalized (from `claude_transcript`) or
    // lexical under `session_root`: verify no symlinks beneath `session_root`
    // in either representation.
    let transcript_under_raw = no_symlinks_under(session_root, transcript_path);
    let transcript_under_canonical = no_symlinks_under(&canonical_session_root, transcript_path);
    if !transcript_under_raw && !transcript_under_canonical {
        return false;
    }

    // Inspect every Claude settings layer (user, project, local, primary
    // worktree checkout, and managed policy including `managed-settings.d`),
    // all of which apply under `--bare` too, for non-read-only allow rules or
    // `permissions.additionalDirectories`.
    let Ok(settings_files) = crate::chat::claude_permission_settings_files(recipe, session_root)
    else {
        return false;
    };
    for path in settings_files {
        let Ok(extra_dirs) = inspect_settings_file(&path, &canonical_cwd, recipe) else {
            return false;
        };
        writable_roots.extend(extra_dirs);
    }

    let Some(transcript_dir) = transcript_path.parent() else {
        return false;
    };
    let mut protected_dirs = vec![
        session_root.to_path_buf(),
        canonical_session_root,
        projects_dir.clone(),
        transcript_dir.to_path_buf(),
        sessions_dir.clone(),
    ];
    for path in [&projects_dir, transcript_dir, &sessions_dir] {
        if let Ok(canonical) = fs::canonicalize(path) {
            protected_dirs.push(canonical);
        }
    }

    for protected in &protected_dirs {
        if writable_roots
            .iter()
            .any(|root| protected.starts_with(root))
        {
            return false;
        }
    }

    true
}

fn resolve_writable_dir(dir: &str, canonical_cwd: &Path, recipe: &LaunchRecipe) -> Option<PathBuf> {
    if dir.is_empty() {
        return None;
    }
    let candidate = if let Some(rest) = dir.strip_prefix("~/") {
        let (home, _) = crate::chat::claude_launch_homes(recipe)?;
        home?.join(rest)
    } else if dir == "~" {
        let (home, _) = crate::chat::claude_launch_homes(recipe)?;
        home?
    } else {
        let path = Path::new(dir);
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            canonical_cwd.join(path)
        }
    };
    fs::canonicalize(&candidate).ok()
}

/// Checks that `target` is lexically beneath `root` and no path component from
/// `root` (inclusive) down to `target` is a symlink.
fn no_symlinks_under(root: &Path, target: &Path) -> bool {
    let Ok(root_meta) = fs::symlink_metadata(root) else {
        return false;
    };
    if root_meta.file_type().is_symlink() {
        return false;
    }
    let Ok(relative) = target.strip_prefix(root) else {
        return false;
    };
    let mut current = root.to_path_buf();
    for component in relative.components() {
        match component {
            std::path::Component::Normal(part) => {
                current.push(part);
                let Ok(meta) = fs::symlink_metadata(&current) else {
                    return false;
                };
                if meta.file_type().is_symlink() {
                    return false;
                }
            }
            std::path::Component::CurDir => {}
            _ => return false,
        }
    }
    true
}

/// Reads a Claude settings file safely (bounded, non-blocking, regular file)
/// and returns any canonicalized `permissions.additionalDirectories`, or
/// `Err(())` if the file is unreadable/unparseable or grants any non-read-only
/// `permissions.allow` rule.
fn inspect_settings_file(
    path: &Path,
    canonical_cwd: &Path,
    recipe: &LaunchRecipe,
) -> Result<Vec<PathBuf>, ()> {
    let bytes = match read_regular_settings_bounded(path) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return Ok(Vec::new()),
        Err(()) => return Err(()),
    };
    let value: serde_json::Value = serde_json::from_slice(&bytes).map_err(|_| ())?;
    let Some(permissions) = value.get("permissions") else {
        return Ok(Vec::new());
    };
    let Some(permissions) = permissions.as_object() else {
        return Err(());
    };
    if let Some(allow) = permissions.get("allow") {
        let rules = allow.as_array().ok_or(())?;
        for rule in rules {
            let rule = rule.as_str().ok_or(())?;
            if !is_strictly_readonly_allow_rule(rule) {
                return Err(());
            }
        }
    }
    let mut extra_dirs = Vec::new();
    if let Some(additional) = permissions.get("additionalDirectories") {
        let dirs = additional.as_array().ok_or(())?;
        for entry in dirs {
            let dir = entry.as_str().ok_or(())?;
            let canonical = resolve_writable_dir(dir, canonical_cwd, recipe).ok_or(())?;
            extra_dirs.push(canonical);
        }
    }
    Ok(extra_dirs)
}

/// Allowlist of strictly read-only Claude Code tool names that cannot modify
/// files or run commands. Any other allow rule (including `Bash`, `Write`,
/// `Edit`, `MultiEdit`, `NotebookEdit`, or `mcp__*`) refuses loosening.
fn is_strictly_readonly_allow_rule(rule: &str) -> bool {
    let trimmed = rule.trim();
    let tool = trimmed
        .split_once('(')
        .map_or(trimmed, |(tool, _)| tool.trim());
    matches!(
        tool,
        "Read"
            | "Glob"
            | "Grep"
            | "LS"
            | "WebFetch"
            | "WebSearch"
            | "TodoRead"
            | "TaskList"
            | "TaskGet"
            | "AskUserQuestion"
    )
}

/// Reads a settings file non-blockingly and with a hard byte bound, returning
/// `Ok(None)` when absent, `Ok(Some(bytes))` for a regular file within the
/// limit, and `Err(())` for FIFOs, unreadable files, or oversized files.
#[doc(hidden)]
#[allow(clippy::result_unit_err)]
pub fn read_regular_settings_bounded(path: &Path) -> Result<Option<Vec<u8>>, ()> {
    #[cfg(unix)]
    let open = {
        use std::os::unix::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY | libc::O_CLOEXEC)
            .open(path)
    };
    #[cfg(not(unix))]
    let open = File::open(path);
    let mut file = match open {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(()),
    };
    let meta = file.metadata().map_err(|_| ())?;
    if !meta.is_file() {
        return Err(());
    }
    let bytes = crate::fs_safety::read_bounded(&mut file, MAX_SETTINGS_BYTES).map_err(|_| ())?;
    if bytes.len() as u64 > MAX_SETTINGS_BYTES {
        return Err(());
    }
    Ok(Some(bytes))
}

/// Scans `transcript_path` backwards from EOF for the newest main-chain
/// `type: "user"` entry with `permissionMode` at or after `started_at`.
pub(super) fn read_live_claude_mode(
    transcript_path: &Path,
    session_id: &str,
    started_at: SystemTime,
) -> LiveModeOutcome {
    let Ok(started_ts) = jiff::Timestamp::try_from(started_at) else {
        return LiveModeOutcome::UnreadableNewer;
    };
    let file = match open_regular_owned_file(transcript_path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return LiveModeOutcome::NoFreshMode;
        }
        Err(_) => return LiveModeOutcome::UnreadableNewer,
    };
    let Ok(metadata) = file.metadata() else {
        return LiveModeOutcome::UnreadableNewer;
    };
    let file_len = metadata.len();
    if file_len == 0 {
        return LiveModeOutcome::NoFreshMode;
    }

    let mut offset = file_len;
    let mut scanned = 0usize;
    let mut carry: Vec<u8> = Vec::new();
    let mut discard_trailing_partial = false;
    let mut first_chunk = true;
    let mut chunk = vec![0u8; CHUNK_BYTES];
    let mut oldest_main_chain_ts: Option<jiff::Timestamp> = None;

    while offset > 0 && scanned < MAX_SCAN_BYTES {
        let to_read = (offset as usize)
            .min(CHUNK_BYTES)
            .min(MAX_SCAN_BYTES - scanned);
        offset -= to_read as u64;
        if read_exact_at(&file, &mut chunk[..to_read], offset).is_err() {
            return LiveModeOutcome::UnreadableNewer;
        }
        scanned += to_read;

        if first_chunk {
            first_chunk = false;
            if chunk[to_read - 1] != b'\n' {
                discard_trailing_partial = true;
            }
        }

        if discard_trailing_partial {
            // Keep discarding bytes of an incomplete trailing line across chunk
            // boundaries until the preceding `\n` is found.
            if let Some(pos) = chunk[..to_read].iter().rposition(|&b| b == b'\n') {
                discard_trailing_partial = false;
                if let Some(outcome) = scan_chunk_lines(
                    &chunk[..pos],
                    offset == 0,
                    &mut carry,
                    session_id,
                    started_ts,
                    &mut oldest_main_chain_ts,
                ) {
                    return outcome;
                }
            }
            continue;
        }

        // Combine this chunk with the partial leading bytes carried from the
        // newer chunk to the right.
        let mut combined = Vec::with_capacity(to_read + carry.len());
        combined.extend_from_slice(&chunk[..to_read]);
        combined.extend_from_slice(&carry);
        carry.clear();
        if combined.ends_with(b"\n") {
            combined.pop();
        }
        if let Some(outcome) = scan_chunk_lines(
            &combined,
            offset == 0,
            &mut carry,
            session_id,
            started_ts,
            &mut oldest_main_chain_ts,
        ) {
            return outcome;
        }
    }

    if offset > 0 && oldest_main_chain_ts.is_none_or(|ts| ts >= started_ts) {
        // Scan budget exhausted while still inside entries from this process
        // launch (or without seeing any main-chain timestamp before `started_ts`).
        return LiveModeOutcome::UnreadableNewer;
    }
    LiveModeOutcome::NoFreshMode
}

fn scan_chunk_lines(
    combined: &[u8],
    at_file_start: bool,
    carry: &mut Vec<u8>,
    session_id: &str,
    started_ts: jiff::Timestamp,
    oldest_main_chain_ts: &mut Option<jiff::Timestamp>,
) -> Option<LiveModeOutcome> {
    let mut end = combined.len();
    loop {
        let start = combined[..end]
            .iter()
            .rposition(|&b| b == b'\n')
            .map(|pos| pos + 1);
        match start {
            Some(line_start) => {
                let line = trim_cr(&combined[line_start..end]);
                if let Some(outcome) =
                    inspect_line(line, session_id, started_ts, oldest_main_chain_ts)
                {
                    return Some(outcome);
                }
                end = line_start - 1;
            }
            None => {
                if at_file_start {
                    let line = trim_cr(&combined[..end]);
                    if let Some(outcome) =
                        inspect_line(line, session_id, started_ts, oldest_main_chain_ts)
                    {
                        return Some(outcome);
                    }
                } else {
                    if end > MAX_LINE_BYTES {
                        return Some(LiveModeOutcome::UnreadableNewer);
                    }
                    *carry = combined[..end].to_vec();
                }
                break;
            }
        }
    }
    None
}

fn trim_cr(line: &[u8]) -> &[u8] {
    line.strip_suffix(b"\r").unwrap_or(line)
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

fn inspect_line(
    line: &[u8],
    session_id: &str,
    started_ts: jiff::Timestamp,
    oldest_main_chain_ts: &mut Option<jiff::Timestamp>,
) -> Option<LiveModeOutcome> {
    if line.is_empty() {
        return None;
    }
    if line.len() > MAX_LINE_BYTES {
        if contains_bytes(line, b"\"permissionMode\"")
            || contains_bytes(line, b"\"type\":\"user\"")
            || contains_bytes(line, b"\"type\": \"user\"")
        {
            return Some(LiveModeOutcome::UnreadableNewer);
        }
        return None;
    }

    let has_permission_mode = contains_bytes(line, b"\"permissionMode\"");
    let envelope: TranscriptEnvelope = match serde_json::from_slice(line) {
        Ok(envelope) => envelope,
        Err(_) => {
            return has_permission_mode.then_some(LiveModeOutcome::UnreadableNewer);
        }
    };

    // Only main-chain entries for this exact session can report mode or prove
    // we have crossed back before `started_ts`. Ignore sidechains, replays,
    // subagent/team lines, non-matching sessions, or non-string sessionId.
    if envelope.is_sidechain == Some(true)
        || envelope.is_replay == Some(true)
        || envelope.team_name.as_deref().is_some_and(|s| !s.is_empty())
        || envelope
            .parent_tool_use_id
            .as_deref()
            .is_some_and(|s| !s.is_empty())
    {
        return None;
    }
    if let Some(entry_session) = &envelope.session_id {
        match entry_session.as_str() {
            Some(id) if id == session_id => {}
            _ => return None,
        }
    }

    let kind = envelope.kind.as_deref();
    let parsed_ts = envelope
        .timestamp
        .as_deref()
        .and_then(|raw| raw.parse::<jiff::Timestamp>().ok());

    if kind == Some("user")
        && let Some(mode) = envelope
            .permission_mode
            .as_deref()
            .filter(|s| !s.is_empty())
    {
        let Some(entry_ts) = parsed_ts else {
            return Some(LiveModeOutcome::UnreadableNewer);
        };
        *oldest_main_chain_ts = Some(entry_ts);
        if entry_ts < started_ts {
            return Some(LiveModeOutcome::NoFreshMode);
        }
        return Some(LiveModeOutcome::Mode(mode.to_owned()));
    }

    // Confirmed main-chain user/assistant entry without `permissionMode`:
    // track its verified top-level timestamp to stop scanning once we pass
    // before the process's launch time.
    if matches!(kind, Some("user" | "assistant"))
        && let Some(ts) = parsed_ts
    {
        *oldest_main_chain_ts = Some(ts);
        if ts < started_ts {
            return Some(LiveModeOutcome::NoFreshMode);
        }
    }
    None
}

/// What a line of a Claude transcript is to one conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaudeLine {
    /// A message of the conversation itself. What the person, or whoever
    /// writes in their place, sent names the permission mode it had then.
    Message { mode: Option<String> },
    /// Anything else, as a subagent's message or another conversation's.
    Other,
    /// It names a permission mode and can't be read.
    Unreadable,
}

/// Reads a line of a Claude transcript for the conversation `session_id`.
pub fn read_claude_line(line: &[u8], session_id: &str) -> ClaudeLine {
    let mut written = None;
    let mode = match inspect_line(line, session_id, jiff::Timestamp::MIN, &mut written) {
        Some(LiveModeOutcome::UnreadableNewer) => return ClaudeLine::Unreadable,
        Some(LiveModeOutcome::Mode(mode)) => Some(mode),
        Some(LiveModeOutcome::NoFreshMode) | None => None,
    };
    // Only a message of this conversation has its time noted.
    match written {
        Some(_) => ClaudeLine::Message { mode },
        None => ClaudeLine::Other,
    }
}

#[cfg(unix)]
fn open_regular_owned_file(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    if meta.nlink() != 1 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "transcript has multiple hard links",
        ));
    }
    // SAFETY: `geteuid` has no preconditions and returns the effective UID.
    let uid = unsafe { libc::geteuid() };
    if meta.uid() != uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "transcript owned by another user",
        ));
    }
    Ok(file)
}

#[cfg(not(unix))]
fn open_regular_owned_file(path: &Path) -> io::Result<File> {
    let file = File::open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    Ok(file)
}

#[cfg(unix)]
fn read_exact_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.read_exact_at(buf, offset)
}

#[cfg(not(unix))]
fn read_exact_at(file: &File, mut buf: &mut [u8], offset: u64) -> io::Result<()> {
    use std::io::{Read, Seek, SeekFrom};
    let mut handle = file;
    handle.seek(SeekFrom::Start(offset))?;
    handle.read_exact(&mut buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::time::Duration;

    fn claude_recipe(cwd: &Path, session_root: &Path, args: &[&str]) -> LaunchRecipe {
        let mut environment = BTreeMap::new();
        environment.insert(
            "CLAUDE_CONFIG_DIR".into(),
            session_root.to_string_lossy().into_owned(),
        );
        LaunchRecipe {
            program: "/usr/bin/claude".into(),
            arguments: args.iter().map(|s| (*s).to_owned()).collect(),
            working_directory: cwd.to_path_buf(),
            environment,
            unset_environment: Default::default(),
        }
    }

    fn write_transcript(dir: &Path, session_id: &str, lines: &[&str]) -> PathBuf {
        let project_dir = dir.join("projects/test-proj");
        fs::create_dir_all(&project_dir).unwrap();
        let path = project_dir.join(format!("{session_id}.jsonl"));
        let mut body = lines.join("\n");
        if !body.is_empty() {
            body.push('\n');
        }
        fs::write(&path, body).unwrap();
        path
    }

    fn ts(iso: &str) -> SystemTime {
        SystemTime::from(iso.parse::<jiff::Timestamp>().unwrap())
    }

    #[test]
    fn live_mode_loosens_and_tightens_with_fresh_entries_and_ignores_stale_or_sidechain() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("project");
        let session_root = tmp.path().join("claude-config");
        fs::create_dir_all(&cwd).unwrap();
        fs::create_dir_all(&session_root).unwrap();
        let session_id = "11111111-1111-4111-8111-111111111111";
        let started_at = ts("2026-12-19T12:00:00Z");

        // 1. Pre-start bypassPermissions entry (e.g. from --resume) must NOT loosen default launch.
        let path = write_transcript(
            &session_root,
            session_id,
            &[
                r#"{"type":"user","sessionId":"11111111-1111-4111-8111-111111111111","permissionMode":"bypassPermissions","timestamp":"2026-12-19T11:59:59Z"}"#,
            ],
        );
        let recipe = claude_recipe(&cwd, &session_root, &["--permission-mode", "default"]);
        let baseline = Ceiling::confirmed(Provider::Claude, Some("default"));
        let ceiling = resolve_claude_live_ceiling(
            &recipe,
            &recipe.arguments,
            &session_root,
            &path,
            None,
            session_id,
            started_at,
            baseline.clone(),
            true,
        );
        assert_eq!(ceiling.tier(), Tier::Ask);

        // 2. Fresh Shift+Tab to bypassPermissions followed by tool_result and sidechain loosens to Full.
        let path = write_transcript(
            &session_root,
            session_id,
            &[
                r#"{"type":"user","sessionId":"11111111-1111-4111-8111-111111111111","permissionMode":"default","timestamp":"2026-12-19T12:00:01Z"}"#,
                r#"{"type":"user","sessionId":"11111111-1111-4111-8111-111111111111","permissionMode":"bypassPermissions","timestamp":"2026-12-19T12:01:00Z"}"#,
                r#"{"type":"user","sessionId":"11111111-1111-4111-8111-111111111111","isSidechain":true,"permissionMode":"plan","timestamp":"2026-12-19T12:01:05Z"}"#,
                r#"{"type":"user","sessionId":"22222222-2222-4222-8222-222222222222","permissionMode":"plan","timestamp":"2026-12-19T12:01:06Z"}"#,
                r#"{"type":"user","sessionId":"11111111-1111-4111-8111-111111111111","timestamp":"2026-12-19T12:01:10Z","message":{"role":"user","content":[{"type":"tool_result"}]}}"#,
            ],
        );
        let ceiling = resolve_claude_live_ceiling(
            &recipe,
            &recipe.arguments,
            &session_root,
            &path,
            None,
            session_id,
            started_at,
            baseline.clone(),
            true,
        );
        assert_eq!(ceiling.tier(), Tier::Full);

        // 3. Detached process (allow_loosen = false) cannot loosen above baseline.
        let detached = resolve_claude_live_ceiling(
            &recipe,
            &recipe.arguments,
            &session_root,
            &path,
            None,
            session_id,
            started_at,
            baseline.clone(),
            false,
        );
        assert_eq!(detached.tier(), Tier::Ask);

        // 4. Provider sandbox restriction on baseline is preserved even when mode loosens.
        let sandboxed_baseline = baseline.clone().restricted(Restriction::Sandbox);
        let sandboxed_live = resolve_claude_live_ceiling(
            &recipe,
            &recipe.arguments,
            &session_root,
            &path,
            None,
            session_id,
            started_at,
            sandboxed_baseline,
            true,
        );
        assert!(sandboxed_live.sandbox().is_some());
        assert_eq!(sandboxed_live.tier(), Tier::AutoEdit);

        // 5. UnreadableSettings restriction on baseline must NEVER escalate Ask -> AutoEdit.
        let unreadable_baseline = baseline.clone().restricted(Restriction::UnreadableSettings);
        assert_eq!(unreadable_baseline.tier(), Tier::Ask);
        let unreadable_live = resolve_claude_live_ceiling(
            &recipe,
            &recipe.arguments,
            &session_root,
            &path,
            None,
            session_id,
            started_at,
            unreadable_baseline,
            true,
        );
        assert_eq!(unreadable_live.tier(), Tier::Ask);
        assert!(!unreadable_live.provider_sandbox);

        // 6. Claude `auto` baseline cannot loosen to `Full` (it runs Bash unasked).
        let auto_baseline = Ceiling::confirmed(Provider::Claude, Some("auto"));
        let auto_live = resolve_claude_live_ceiling(
            &recipe,
            &recipe.arguments,
            &session_root,
            &path,
            None,
            session_id,
            started_at,
            auto_baseline,
            true,
        );
        assert_eq!(auto_live.tier(), Tier::AutoRun);

        // 7. Tightening from bypassPermissions -> plan applies even when allow_loosen is false.
        let plan_path = write_transcript(
            &session_root,
            session_id,
            &[
                r#"{"type":"user","sessionId":"11111111-1111-4111-8111-111111111111","permissionMode":"plan","timestamp":"2026-12-19T12:02:00Z"}"#,
            ],
        );
        let full_baseline = Ceiling::confirmed(Provider::Claude, Some("bypassPermissions"));
        let tightened = resolve_claude_live_ceiling(
            &recipe,
            &recipe.arguments,
            &session_root,
            &plan_path,
            None,
            session_id,
            started_at,
            full_baseline,
            false,
        );
        assert_eq!(tightened.tier(), Tier::ReadOnly);
    }

    #[test]
    fn nested_tool_use_timestamp_and_replay_lines_cannot_bypass_plan_downgrade() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("project");
        let session_root = tmp.path().join("claude-config");
        fs::create_dir_all(&cwd).unwrap();
        fs::create_dir_all(&session_root).unwrap();
        let session_id = "11111111-1111-4111-8111-111111111111";
        let started_at = ts("2026-12-19T12:00:00Z");

        // An assistant entry whose tool_use input contains `"timestamp"` + an
        // old ISO timestamp, PLUS a replay entry with a pre-start timestamp,
        // both written AFTER a Shift+Tab downgrade to `plan`, must NOT stop the
        // reverse scan before seeing `plan`.
        let path = write_transcript(
            &session_root,
            session_id,
            &[
                r#"{"type":"user","sessionId":"11111111-1111-4111-8111-111111111111","permissionMode":"plan","timestamp":"2026-12-19T12:01:00Z"}"#,
                r#"{"type":"assistant","sessionId":"11111111-1111-4111-8111-111111111111","message":{"role":"assistant","content":[{"type":"tool_use","name":"Grep","input":{"pattern":"timestamp","path":"2020-01-01T00:00:00Z","timestamp":"2020-01-01T00:00:00Z"}}]},"timestamp":"2026-12-19T12:01:05Z"}"#,
                r#"{"type":"user","sessionId":"11111111-1111-4111-8111-111111111111","isReplay":true,"timestamp":"2020-01-01T00:00:00Z"}"#,
            ],
        );
        assert_eq!(
            read_live_claude_mode(&path, session_id, started_at),
            LiveModeOutcome::Mode("plan".into())
        );
    }

    #[test]
    fn write_safety_blocks_loosening_when_agent_could_write_transcript_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let project = home.join("project");
        let session_root = home.join(".claude");
        let extra = tmp.path().join("extra");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&session_root).unwrap();
        fs::create_dir_all(&extra).unwrap();
        let session_id = "11111111-1111-4111-8111-111111111111";
        let started_at = ts("2026-12-19T12:00:00Z");
        let path = write_transcript(
            &session_root,
            session_id,
            &[
                r#"{"type":"user","sessionId":"11111111-1111-4111-8111-111111111111","permissionMode":"bypassPermissions","timestamp":"2026-12-19T12:01:00Z"}"#,
            ],
        );
        let baseline = Ceiling::confirmed(Provider::Claude, Some("default"));
        let full = Ceiling::confirmed(Provider::Claude, Some("bypassPermissions"));

        // Safe baseline: project is sibling of .claude, no unsafe flags/settings.
        let safe_recipe = claude_recipe(&project, &session_root, &["--permission-mode", "default"]);
        assert!(transcript_dir_safe_to_loosen(
            &safe_recipe,
            &safe_recipe.arguments,
            &session_root,
            &path,
            None,
        ));

        // 1. cwd == home (contains .claude): refuses loosening, still allows tightening.
        let home_cwd = claude_recipe(&home, &session_root, &["--permission-mode", "default"]);
        assert!(!transcript_dir_safe_to_loosen(
            &home_cwd,
            &home_cwd.arguments,
            &session_root,
            &path,
            None,
        ));
        assert_eq!(
            resolve_claude_live_ceiling(
                &home_cwd,
                &home_cwd.arguments,
                &session_root,
                &path,
                None,
                session_id,
                started_at,
                baseline.clone(),
                true,
            )
            .tier(),
            Tier::Ask
        );
        let plan_path = write_transcript(
            &session_root,
            session_id,
            &[
                r#"{"type":"user","sessionId":"11111111-1111-4111-8111-111111111111","permissionMode":"plan","timestamp":"2026-12-19T12:01:00Z"}"#,
            ],
        );
        assert_eq!(
            resolve_claude_live_ceiling(
                &home_cwd,
                &home_cwd.arguments,
                &session_root,
                &plan_path,
                None,
                session_id,
                started_at,
                full,
                true,
            )
            .tier(),
            Tier::ReadOnly
        );

        // 2. Multi-value --add-dir where the SECOND directory covers session_root.
        let add_dir_recipe = claude_recipe(
            &project,
            &session_root,
            &[
                "--permission-mode",
                "default",
                "--add-dir",
                extra.to_str().unwrap(),
                session_root.to_str().unwrap(),
            ],
        );
        assert!(!transcript_dir_safe_to_loosen(
            &add_dir_recipe,
            &add_dir_recipe.arguments,
            &session_root,
            &path,
            None,
        ));

        // 3. Uninspected CLI flags (including --bare=false, --permission-prompt-tool,
        //    --mcp-config, --plugin-dir, --agent).
        for flag in [
            "--settings",
            "--setting-sources",
            "--allowedTools",
            "--allowed-tools",
            "--permission-prompt-tool",
            "--mcp-config",
            "--plugin-dir",
            "--agent",
        ] {
            let flagged = claude_recipe(
                &project,
                &session_root,
                &["--permission-mode", "default", flag, "Read"],
            );
            assert!(
                !transcript_dir_safe_to_loosen(
                    &flagged,
                    &flagged.arguments,
                    &session_root,
                    &path,
                    None,
                ),
                "{flag} must block loosening"
            );
        }
        let bare_false = claude_recipe(
            &project,
            &session_root,
            &["--permission-mode", "default", "--bare=false"],
        );
        assert!(!transcript_dir_safe_to_loosen(
            &bare_false,
            &bare_false.arguments,
            &session_root,
            &path,
            None,
        ));

        // 4. Strictly read-only allow rules remain allowed, while ANY Bash/Write/Edit/MCP
        //    allow rule or permissions.additionalDirectories covering .claude blocks loosening.
        fs::write(
            session_root.join("settings.json"),
            r#"{"permissions":{"allow":["Read","Glob","Grep"]}}"#,
        )
        .unwrap();
        assert!(transcript_dir_safe_to_loosen(
            &safe_recipe,
            &safe_recipe.arguments,
            &session_root,
            &path,
            None,
        ));
        for unsafe_rule in [
            r#"{"permissions":{"allow":["Write(/home/user/**)"]}}"#,
            r#"{"permissions":{"allow":["Bash(sed -i *)"]}}"#,
            r#"{"permissions":{"allow":["mcp__filesystem__write_file"]}}"#,
        ] {
            fs::write(session_root.join("settings.json"), unsafe_rule).unwrap();
            assert!(
                !transcript_dir_safe_to_loosen(
                    &safe_recipe,
                    &safe_recipe.arguments,
                    &session_root,
                    &path,
                    None,
                ),
                "{unsafe_rule} must block loosening"
            );
        }
        fs::write(
            session_root.join("settings.json"),
            serde_json::json!({
                "permissions": {
                    "additionalDirectories": [home.to_string_lossy()]
                }
            })
            .to_string(),
        )
        .unwrap();
        assert!(!transcript_dir_safe_to_loosen(
            &safe_recipe,
            &safe_recipe.arguments,
            &session_root,
            &path,
            None,
        ));
        fs::remove_file(session_root.join("settings.json")).unwrap();

        // `--bare` still reads the project's settings files.
        let bare_recipe = claude_recipe(
            &project,
            &session_root,
            &["--permission-mode", "default", "--bare"],
        );
        let bare_is_safe = || {
            transcript_dir_safe_to_loosen(
                &bare_recipe,
                &bare_recipe.arguments,
                &session_root,
                &path,
                None,
            )
        };
        assert!(bare_is_safe());
        fs::create_dir_all(project.join(".claude")).unwrap();
        for name in ["settings.json", "settings.local.json"] {
            let file = project.join(".claude").join(name);
            for settings in [
                serde_json::json!({"permissions": {"allow": ["Bash(sed -i *)"]}}),
                serde_json::json!({
                    "permissions": {"additionalDirectories": [home.to_string_lossy()]}
                }),
            ] {
                fs::write(&file, settings.to_string()).unwrap();
                assert!(!bare_is_safe(), "{name}: {settings}");
            }
            fs::remove_file(&file).unwrap();
        }
        assert!(bare_is_safe());

        // 5. Symlink at session_root blocks loosening.
        #[cfg(unix)]
        {
            let link_root = tmp.path().join("linked-claude");
            std::os::unix::fs::symlink(&session_root, &link_root).unwrap();
            let linked_path = link_root.join(format!("projects/test-proj/{session_id}.jsonl"));
            assert!(!transcript_dir_safe_to_loosen(
                &safe_recipe,
                &safe_recipe.arguments,
                &link_root,
                &linked_path,
                None,
            ));
        }
    }

    #[test]
    fn unrankable_corrupt_oversized_partial_and_hardlinked_transcripts_behave_safely() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("project");
        let session_root = tmp.path().join("claude-config");
        fs::create_dir_all(&cwd).unwrap();
        fs::create_dir_all(&session_root).unwrap();
        let session_id = "11111111-1111-4111-8111-111111111111";
        let started_at = ts("2026-12-19T12:00:00Z");
        let recipe = claude_recipe(&cwd, &session_root, &["--permission-mode", "plan"]);

        // Unknown/unrankable mode never loosens plan -> Ask, and tightens Full -> Ask.
        let path = write_transcript(
            &session_root,
            session_id,
            &[
                r#"{"type":"user","sessionId":"11111111-1111-4111-8111-111111111111","permissionMode":"futureCustomMode","timestamp":"2026-12-19T12:01:00Z"}"#,
            ],
        );
        assert_eq!(
            resolve_claude_live_ceiling(
                &recipe,
                &recipe.arguments,
                &session_root,
                &path,
                None,
                session_id,
                started_at,
                Ceiling::confirmed(Provider::Claude, Some("plan")),
                true,
            )
            .tier(),
            Tier::ReadOnly
        );
        assert_eq!(
            resolve_claude_live_ceiling(
                &recipe,
                &recipe.arguments,
                &session_root,
                &path,
                None,
                session_id,
                started_at,
                Ceiling::confirmed(Provider::Claude, Some("bypassPermissions")),
                true,
            )
            .tier(),
            Tier::Ask
        );

        // Missing timestamp on a permissionMode line fails closed.
        let no_ts = write_transcript(
            &session_root,
            session_id,
            &[
                r#"{"type":"user","sessionId":"11111111-1111-4111-8111-111111111111","permissionMode":"bypassPermissions"}"#,
            ],
        );
        assert_eq!(
            read_live_claude_mode(&no_ts, session_id, started_at),
            LiveModeOutcome::UnreadableNewer
        );

        // Corrupt JSON containing permissionMode fails closed.
        let corrupt = write_transcript(
            &session_root,
            session_id,
            &[r#"{"type":"user","permissionMode":"bypassPermissions""#],
        );
        assert_eq!(
            read_live_claude_mode(&corrupt, session_id, started_at),
            LiveModeOutcome::UnreadableNewer
        );

        // Incomplete trailing line larger than 64 KiB without newline is discarded cleanly.
        let big_partial_path = session_root.join("projects/test-proj/big-partial.jsonl");
        let mut content = String::from(
            r#"{"type":"user","sessionId":"11111111-1111-4111-8111-111111111111","permissionMode":"acceptEdits","timestamp":"2026-12-19T12:01:00Z"}"#,
        );
        content.push('\n');
        content.push_str(r#"{"type":"user","permissionMode":"bypassPermissions","blob":""#);
        content.push_str(&"x".repeat(CHUNK_BYTES + 4096));
        fs::write(&big_partial_path, content).unwrap();
        assert_eq!(
            read_live_claude_mode(
                &big_partial_path,
                session_id,
                started_at - Duration::from_secs(1)
            ),
            LiveModeOutcome::Mode("acceptEdits".into())
        );

        // Hardlinked transcript (nlink > 1) fails closed on Unix.
        #[cfg(unix)]
        {
            let linked = tmp.path().join("hardlink.jsonl");
            fs::hard_link(&path, &linked).unwrap();
            assert_eq!(
                read_live_claude_mode(&path, session_id, started_at),
                LiveModeOutcome::UnreadableNewer
            );
            fs::remove_file(&linked).unwrap();
        }
    }

    #[test]
    fn resume_selector_stops_at_double_dash_and_supports_short_flag() {
        let tmp = tempfile::tempdir().unwrap();
        let uuid = "11111111-1111-4111-8111-111111111111";
        // `--resume` after `--` is prompt text, not a session selector.
        assert_eq!(
            resolve_session_id(
                tmp.path(),
                &[
                    "--permission-mode".into(),
                    "default".into(),
                    "--".into(),
                    "--resume".into(),
                    uuid.into()
                ],
                1,
                1,
            ),
            None
        );
        // `-r <uuid>` before other flags works.
        assert_eq!(
            resolve_session_id(
                tmp.path(),
                &[
                    "-r".into(),
                    uuid.into(),
                    "--permission-mode".into(),
                    "bypassPermissions".into()
                ],
                1,
                1,
            ),
            Some(uuid.to_owned())
        );
        // `--continue` refuses argv fallback.
        assert_eq!(
            resolve_session_id(
                tmp.path(),
                &["--continue".into(), "--resume".into(), uuid.into()],
                1,
                1,
            ),
            None
        );
    }

    #[test]
    fn terminal_child_refuses_bypass_and_unknown_flags_for_limited_agent() {
        let tmp = tempfile::tempdir().unwrap();
        let ask = Ceiling::confirmed(Provider::Claude, Some("default"));
        let full = Ceiling::confirmed(Provider::Claude, Some("bypassPermissions"));

        for args in [
            vec![
                "--permission-mode",
                "default",
                "--allow-dangerously-skip-permissions",
            ],
            vec!["--debug", "--allow-dangerously-skip-permissions"],
            vec!["--debug", "--dangerously-skip-permissions"],
            vec!["--debug", "--permission-mode", "default"],
        ] {
            let recipe = claude_recipe(tmp.path(), tmp.path(), &args);
            assert!(
                ask.terminal_child(&recipe).is_err(),
                "{args:?} must be refused for Ask agent"
            );
            assert!(
                full.terminal_child(&recipe).is_ok(),
                "{args:?} remains allowed for Full agent"
            );
        }
    }
}
