use super::{Provider, ProviderAdapter};
use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
};

#[cfg(feature = "host")]
pub mod attribution;

pub const PLUGIN_DIRS_ENV: &str = "CLAUDE_CODE_PLUGIN_DIRS";
pub const REPORT_PLUGIN_ENV: &str = "CAGENTS_CONVERSATION_PLUGIN";
const REPORT_PLUGIN_NAME: &str = "terminal-conversation-reports";

/// How long Claude Code keeps the prompt cache of a session's subagents.
pub const SUBAGENT_CACHE_ENV: &str = "CLAUDE_CODE_SUBAGENT_PROMPT_CACHE_TTL";
/// Repeats the value cagents gave [`SUBAGENT_CACHE_ENV`] by default, to tell
/// it from one the person set.
pub const SUBAGENT_CACHE_DEFAULT_ENV: &str = "CAGENTS_SUBAGENT_CACHE_DEFAULT";

/// The variables to drop from a session's environment before anything else
/// takes it for the person's configuration: cagents' own subagent cache
/// default, which the next launch decides again. A value changed since is
/// the person's, and stays.
pub(crate) fn defaulted_subagent_cache<V: PartialEq>(
    value: impl Fn(&str) -> Option<V>,
) -> &'static [&'static str] {
    match value(SUBAGENT_CACHE_DEFAULT_ENV) {
        None => &[],
        default if default == value(SUBAGENT_CACHE_ENV) => {
            &[SUBAGENT_CACHE_ENV, SUBAGENT_CACHE_DEFAULT_ENV]
        }
        Some(_) => &[SUBAGENT_CACHE_DEFAULT_ENV],
    }
}

#[cfg(feature = "host")]
pub(crate) fn report_plugin_path() -> Result<PathBuf, crate::daemon::PlatformError> {
    Ok(crate::daemon::RuntimePaths::discover()?
        .directory
        .join(REPORT_PLUGIN_NAME))
}

/// Drop the terminal's plugin while retaining the rest of the provider's
/// list, including an explicitly empty value and edits made in the shell.
pub(crate) fn without_report_plugin<'a>(
    value: &'a std::ffi::OsStr,
    marker: &std::ffi::OsStr,
) -> Option<std::borrow::Cow<'a, std::ffi::OsStr>> {
    use std::{
        borrow::Cow,
        os::unix::ffi::{OsStrExt, OsStringExt},
        path::Path,
    };

    let path = Path::new(marker);
    if !path.is_absolute()
        || path
            .file_name()
            .is_none_or(|name| name != REPORT_PLUGIN_NAME)
    {
        return Some(Cow::Borrowed(value));
    }
    let mut paths = value
        .as_bytes()
        .split(|byte| *byte == b':')
        .collect::<Vec<_>>();
    let Some(position) = paths.iter().rposition(|path| *path == marker.as_bytes()) else {
        return Some(Cow::Borrowed(value));
    };
    paths.remove(position);
    (!paths.is_empty()).then(|| Cow::Owned(std::ffi::OsString::from_vec(paths.join(&b':'))))
}

/// The permission mode, as a launch spec names it, in which Claude Code can
/// only read and never asks: the one an agent that reads what anyone could
/// have written runs in. Claude Code has no such mode of its own, and its
/// `dontAsk` still runs whatever the person's rules allow, so the launch
/// spells it as [`READ_ONLY_OPTIONS`].
pub const READ_ONLY: &str = "dontAsk/read-only";

/// The built-in tools a [`READ_ONLY`] agent has. A tool that isn't there
/// can't be allowed by any setting.
pub const READ_ONLY_TOOLS: &str = "Read,Grep,Glob";

/// The options that launch Claude Code in [`READ_ONLY`]. Each closes a way
/// the agent, or what it reads, could act:
///
/// - `dontAsk` refuses what nothing allows without asking, such as a read
///   outside its folders, so nobody is asked for more;
/// - only the tools that read exist, so no rule of the person's runs a
///   command or writes a file;
/// - no MCP server runs, the person's, a project's, a plugin's or an
///   account's connectors, nor Chrome's, and no MCP tool is allowed if one
///   does: their tools could act just the same;
/// - a project's own settings files are left out: Claude Code runs their
///   hooks and helpers without trust, and any agent that writes in the
///   project could have put them there.
pub const READ_ONLY_OPTIONS: [&str; 10] = [
    "--permission-mode",
    "dontAsk",
    "--tools",
    READ_ONLY_TOOLS,
    "--disallowedTools",
    "mcp__*",
    "--strict-mcp-config",
    "--no-chrome",
    "--setting-sources",
    "user",
];

/// Whether `path` is the npm package's native executable, `bin/claude.exe` on
/// every system. An update first renames the package's directory, so a Claude
/// that is still running is in `.claude-code-` and up to eight characters.
fn is_npm_program(path: &Path) -> bool {
    let mut names = path.iter().rev();
    names.next() == Some(OsStr::new("claude.exe"))
        && names.next() == Some(OsStr::new("bin"))
        && names.next().and_then(OsStr::to_str).is_some_and(|package| {
            package == "claude-code"
                || package.strip_prefix(".claude-code-").is_some_and(|hash| {
                    matches!(hash.len(), 1..=8)
                        && hash.bytes().all(|byte| byte.is_ascii_alphanumeric())
                })
        })
        && names.next() == Some(OsStr::new("@anthropic-ai"))
}

pub(super) const ADAPTER: ProviderAdapter = ProviderAdapter {
    provider: Provider::Claude,
    executable: "claude",
    aliases: &[],
    packaged_program: is_npm_program,
    label: "Claude Code",
    recognizes_script: |path| match path.file_name().and_then(|name| name.to_str()) {
        Some("claude") => true,
        Some("cli.js") => path
            .to_str()
            .is_some_and(|path| path.contains("@anthropic-ai/claude-code/")),
        _ => false,
    },
    background_command: super::shared_background_command,
    session_file_id: |stem| Some(stem),
    session_root: |launch, home| {
        Some(
            launch
                .environment
                .get("CLAUDE_CONFIG_DIR")
                .filter(|config| !config.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".claude")),
        )
    },
    #[cfg(feature = "host")]
    session_directory: "projects",
    // No authoritative lifecycle title grammar: CLI activity uses its agents API.
    activity_from_title: |_| None,
    identity_options: &["--resume", "-r", "--session-id"],
    // What Claude Code exports to the commands and subagents a session runs,
    // and the socket through which other sessions message that session. Its
    // job directory is where that session writes without asking, so another
    // session must never be handed it.
    session_environment: |name| {
        matches!(
            name,
            "CLAUDECODE"
                | "CLAUDE_CODE_ENTRYPOINT"
                | "CLAUDE_CODE_SESSION_ID"
                | "CLAUDE_CODE_CHILD_SESSION"
                | "CLAUDE_CODE_SESSION_ATTENDED"
                | "CLAUDE_CODE_MESSAGING_SOCKET"
                | "CLAUDE_CODE_MESSAGING_TOKEN"
                | "CLAUDE_CODE_SSE_PORT"
                | "CLAUDE_CODE_EXECPATH"
                | "CLAUDE_CODE_BRIDGE_SESSION_ID"
                | "CLAUDE_CODE_REMOTE"
                | "CLAUDE_CODE_REMOTE_SESSION_ID"
                | "CLAUDE_JOB_DIR"
                | "CLAUDE_CODE_INVOKED_SKILLS"
                | "CLAUDE_PID"
                | "CLAUDE_EFFORT"
                | "AI_AGENT"
                | "TRACEPARENT"
        )
    },
    cwd_options: &[],
    value_options: &[
        "--model",
        "--agent",
        "--permission-mode",
        "--settings",
        "--setting-sources",
        "--effort",
        "--thinking-display",
    ],
    new_conversation_options: &[],
    switches: &[
        "--dangerously-skip-permissions",
        "--bare",
        "--safe-mode",
        "--no-chrome",
    ],
    resume_flag: "--resume",
    resume_precedes_options: false,
    resume_picker: true,
    latest_selectors: &["--continue", "-c"],
    native_chat: true,
    keeps_history_by_session_id: true,
    permission_modes: &[
        "default",
        "manual",
        "auto",
        "acceptEdits",
        "plan",
        "dontAsk",
        "bypassPermissions",
    ],
    permission_mode_aliases: &[],
    permission_sandboxes: &[],
    approves_through_questions: false,
    acp: None,
    chat_title: "Claude chat",
    family_label: "Claude",
    search_aliases: &["claude", "anthropic"],
    login_args: Some(&["auth", "login", "--claudeai"]),
    device_login_args: None,
    home_variable: Some("CLAUDE_CONFIG_DIR"),
    preserved_env_prefixes: &[
        "ANTHROPIC",
        "CLAUDE",
        "AWS_",
        "GOOGLE_",
        "GCLOUD",
        "FOUNDRY",
        "AZURE",
    ],
    ambient_root_env_vars: &["HOME", "CLAUDE_CONFIG_DIR"],
    #[cfg(feature = "host")]
    forwards_to_native_child: false,
};

/// Claude Code's project key for a working directory, as its
/// `cwd.replace(/[^a-zA-Z0-9]/g, "-")` spells it. JavaScript strings are
/// UTF-16, so each code unit that is not an ASCII letter or digit becomes one
/// hyphen: a character outside the Basic Multilingual Plane, such as an emoji,
/// becomes two.
#[cfg(any(feature = "ui", feature = "host"))]
fn project_key(cwd: &str) -> String {
    cwd.encode_utf16()
        .map(|unit| match u8::try_from(unit) {
            Ok(byte) if byte.is_ascii_alphanumeric() => char::from(byte),
            _ => '-',
        })
        .collect()
}

#[cfg(any(feature = "ui", feature = "host"))]
const PROJECT_KEY_LIMIT: usize = 200;

/// The directory prefix that identifies a long Claude project independently
/// of the hash suffix used by the provider.
#[cfg(feature = "host")]
#[doc(hidden)]
pub fn transcript_project_directory_key(directory: &std::ffi::OsStr) -> &std::ffi::OsStr {
    let prefix = directory
        .as_encoded_bytes()
        .get(..=PROJECT_KEY_LIMIT)
        .filter(|prefix| prefix.is_ascii() && prefix[PROJECT_KEY_LIMIT] == b'-');
    prefix
        .and_then(|prefix| std::str::from_utf8(prefix).ok())
        .map_or(directory, std::ffi::OsStr::new)
}

/// Claude Code's project-key and candidate-directory rules, shared by the
/// presence probe and the stricter reader. They intentionally apply different
/// file policies: presence includes unreadable or symlinked transcripts.
#[cfg(any(feature = "ui", feature = "host"))]
struct TranscriptLookup {
    project: String,
    filename: String,
}
#[cfg(any(feature = "ui", feature = "host"))]
impl TranscriptLookup {
    fn new(cwd: &Path, id: &str) -> Result<Self, String> {
        if id.len() != 36 || uuid::Uuid::parse_str(id).is_err() {
            return Err("Claude session ID is not an exact UUID".into());
        }
        let cwd = cwd
            .to_str()
            .ok_or("Claude history directory is not UTF-8")?;
        Ok(Self {
            project: project_key(cwd),
            filename: format!("{id}.jsonl"),
        })
    }
    /// Claude Code cuts a key longer than 200 UTF-16 code units and appends a
    /// hash. The key is ASCII, so its byte length is that count.
    fn hashed(&self) -> bool {
        self.project.len() > PROJECT_KEY_LIMIT
    }

    fn hashed_prefix(&self) -> String {
        format!("{}-", &self.project[..PROJECT_KEY_LIMIT])
    }

    fn projects(
        &self,
        root: &Path,
    ) -> std::io::Result<Box<dyn Iterator<Item = std::io::Result<PathBuf>>>> {
        if !self.hashed() {
            return Ok(Box::new(std::iter::once(Ok(root.join(&self.project)))));
        }
        let prefix = self.hashed_prefix();
        Ok(Box::new(std::fs::read_dir(root)?.filter_map(
            move |entry| match entry {
                Ok(entry) if entry.file_name().to_string_lossy().starts_with(&prefix) => {
                    Some(Ok(entry.path()))
                }
                Ok(_) => None,
                Err(error) => Some(Err(error)),
            },
        )))
    }
}

/// Evidence available without following links into provider data.
#[cfg(feature = "host")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TranscriptPresence {
    Present,
    Missing,
    Unknown,
}

#[cfg(feature = "host")]
impl TranscriptLookup {
    fn presence(&self, root: &crate::fs_safety::Root, projects: &Path) -> TranscriptPresence {
        use crate::fs_safety;
        use TranscriptPresence::{Missing, Present, Unknown};

        let projects = match fs_safety::open_directory_beneath(root, projects) {
            Ok(projects) => projects,
            Err(error) if error.is_not_found() => return Missing,
            Err(_) => return Unknown,
        };
        let inspect = |project: &std::ffi::OsStr| {
            let path = Path::new(project).join(&self.filename);
            match fs_safety::metadata_beneath(&projects, &path) {
                Ok(metadata) if metadata.is_file() => Present,
                Err(error) if error.is_not_found() => Missing,
                _ => Unknown,
            }
        };
        if !self.hashed() {
            return inspect(self.project.as_ref());
        }

        // A present transcript wins over ambiguous siblings. Bound discovery
        // because a large provider directory may contain many hashed projects.
        let prefix = self.hashed_prefix();
        let mut scanned = 0;
        let mut presence = Missing;
        let entries = fs_safety::any_entry_within(&projects, |project| {
            scanned += 1;
            if scanned > 4096 {
                presence = Unknown;
                return true;
            }
            if project.as_encoded_bytes().starts_with(prefix.as_bytes()) {
                match inspect(project) {
                    Present => {
                        presence = Present;
                        return true;
                    }
                    Unknown => presence = Unknown,
                    Missing => {}
                }
            }
            false
        });
        if entries.is_ok() { presence } else { Unknown }
    }
}

/// Look for a session under the exact pinned account directory. An unavailable
/// account directory or an unsafe path is not evidence that a session was deleted.
#[cfg(feature = "host")]
pub fn transcript_presence(
    config: &crate::fs_safety::Root,
    cwd: &Path,
    id: &str,
) -> TranscriptPresence {
    TranscriptLookup::new(cwd, id).map_or(TranscriptPresence::Unknown, |lookup| {
        lookup.presence(config, Path::new("projects"))
    })
}

/// Whether the account directory `config` certainly has no transcript of `id`
/// left, in any project: a working directory that is now found under another
/// path left it in another one. The folder of projects has to be there and hold
/// something, as an empty one can be where a disk is yet to be mounted, and
/// each project has to be looked into, which a link isn't.
#[cfg(feature = "host")]
pub fn transcript_is_gone(config: &Path, id: &str) -> bool {
    use crate::fs_safety;

    let Ok(lookup) = TranscriptLookup::new(Path::new("/"), id) else {
        return false;
    };
    let Ok(projects) = config
        .join("projects")
        .canonicalize()
        .and_then(|projects| fs_safety::Root::open(&projects))
    else {
        return false;
    };
    let mut projects_seen = 0;
    let undecided = fs_safety::any_entry_within(&projects, |entry| {
        if fs_safety::metadata_beneath(&projects, Path::new(entry))
            .is_ok_and(|metadata| metadata.is_file())
        {
            return false;
        }
        projects_seen += 1;
        projects_seen > 4096
            || !fs_safety::metadata_beneath(&projects, &Path::new(entry).join(&lookup.filename))
                .is_err_and(|error| error.is_not_found())
    });
    projects_seen > 0 && undecided.is_ok_and(|undecided| !undecided)
}

/// Whether Claude Code has a transcript for `id` in `cwd`, even one that
/// [`transcript`] refuses, such as a symlink. Claude Code resumes from any
/// file it finds there; with none, it has nothing to resume.
#[cfg(feature = "host")]
pub fn transcript_exists(config: &Path, cwd: &Path, id: &str) -> bool {
    let Ok(lookup) = TranscriptLookup::new(cwd, id) else {
        return false;
    };
    lookup
        .projects(&config.join("projects"))
        .is_ok_and(|projects| {
            projects
                .filter_map(Result::ok)
                .any(|project| std::fs::symlink_metadata(project.join(&lookup.filename)).is_ok())
        })
}

/// Find the expected path of a new transcript at a single exact, unsymlinked
/// location. A fresh launch may not have written its account directory yet.
#[cfg(feature = "host")]
pub(super) fn absent_transcript_path(config: &Path, cwd: &Path, id: &str) -> Option<PathBuf> {
    use crate::fs_safety;

    let lookup = TranscriptLookup::new(cwd, id).ok()?;
    if lookup.hashed() {
        return None;
    }
    let system = fs_safety::Root::open(Path::new("/")).ok()?;
    let relative = crate::secure_file::sealed_system_path(config);
    let projects = relative.strip_prefix("/").ok()?.join("projects");
    (lookup.presence(&system, &projects) == TranscriptPresence::Missing).then(|| {
        config
            .join("projects")
            .join(lookup.project)
            .join(lookup.filename)
    })
}

/// The transcript of conversation `id` that Claude Code keeps under `config`
/// for a session started in `cwd`, which must already be canonical.
///
/// Claude names a project directory after its working directory with every
/// UTF-16 code unit but ASCII alphanumerics replaced (see [`project_key`]), and
/// cuts a long name at 200 code units followed by a hash this does not
/// reproduce. Such a name is found
/// by the transcript it holds and refused when more than one does.
#[cfg(any(feature = "ui", feature = "host"))]
pub fn transcript(config: &Path, cwd: &Path, id: &str) -> Result<PathBuf, String> {
    transcript_for_start(config, cwd, id).map_err(|error| error.to_string())
}

/// Invalid identity/path evidence cannot be repaired by repeating this exact
/// lookup. Missing or inaccessible history can become available without
/// changing the selected conversation.
#[cfg(any(feature = "ui", feature = "host"))]
#[derive(Debug)]
pub enum TranscriptError {
    Invalid(String),
    Missing(String),
    Unavailable(String),
}

#[cfg(any(feature = "ui", feature = "host"))]
impl std::fmt::Display for TranscriptError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(message) | Self::Missing(message) | Self::Unavailable(message) => {
                message.fmt(formatter)
            }
        }
    }
}

#[cfg(any(feature = "ui", feature = "host"))]
pub fn transcript_for_start(
    config: &Path,
    cwd: &Path,
    id: &str,
) -> Result<PathBuf, TranscriptError> {
    use TranscriptError::{Invalid, Missing, Unavailable};

    let inspect = |label: &str, path: &Path, error: std::io::Error| {
        let details = format!("{label} at {}: {error}", path.display());
        if error.kind() == std::io::ErrorKind::NotFound {
            Missing(details)
        } else {
            Unavailable(details)
        }
    };
    let lookup = TranscriptLookup::new(cwd, id).map_err(Invalid)?;
    let projects_path = config.join("projects");
    let root = projects_path.canonicalize().map_err(|error| {
        inspect(
            "Claude history project directory is unavailable",
            &projects_path,
            error,
        )
    })?;
    let mut projects = lookup
        .projects(&root)
        .map_err(|error| inspect("Cannot list Claude history projects", &root, error))?;
    let project = if lookup.hashed() {
        let mut candidate = None;
        let mut dangling_transcript = false;
        let mut irregular_transcript = false;
        for project in projects {
            let project = project.map_err(|e| Unavailable(e.to_string()))?;
            let path = project.join(&lookup.filename);
            // Match Claude's file selection before applying the strict reader's
            // symlink policy. An unrelated dangling link is not a second match.
            match std::fs::metadata(&path) {
                Ok(metadata) if metadata.is_file() => {
                    if candidate.replace(project).is_some() {
                        return Err(Invalid(
                            "Ambiguous Claude project hash; refusing to choose a history directory"
                                .into(),
                        ));
                    }
                }
                // Something other than a transcript holds its name, so the
                // transcript is not simply missing.
                Ok(_) => irregular_transcript = true,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    match std::fs::symlink_metadata(&path) {
                        Ok(metadata) => dangling_transcript |= metadata.file_type().is_symlink(),
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        Err(error) => return Err(Unavailable(error.to_string())),
                    }
                }
                Err(error) => return Err(Unavailable(error.to_string())),
            }
        }
        candidate.ok_or_else(|| {
            if dangling_transcript {
                Invalid("Exact Claude transcript not found for this long project path".into())
            } else if irregular_transcript {
                Unavailable(format!(
                    "{} under {} is not a regular file",
                    lookup.filename,
                    root.display()
                ))
            } else {
                Missing(format!(
                    "{} was not found under {}",
                    lookup.filename,
                    root.display()
                ))
            }
        })?
    } else {
        projects
            .next()
            .expect("an exact project has one candidate")
            .map_err(|e| Unavailable(e.to_string()))?
    };
    let project = project
        .canonicalize()
        .map_err(|error| inspect("Claude project history is unavailable", &project, error))?;
    if !project.starts_with(&root) {
        return Err(Invalid(
            "Claude project history escapes its configuration directory".into(),
        ));
    }
    let path = project.join(lookup.filename);
    if std::fs::symlink_metadata(&path)
        .map_err(|error| inspect("Exact Claude session history is unavailable", &path, error))?
        .file_type()
        .is_symlink()
    {
        return Err(Invalid(
            "Refusing a symlinked Claude session transcript".into(),
        ));
    }
    Ok(path)
}

#[cfg(any(feature = "ui", feature = "host"))]
/// Whether a user message is Claude Code's record that the person stopped
/// the turn, which it adds as though the person had written it.
pub fn stop_record(message: &serde_json::Value) -> bool {
    let text = match &message["content"] {
        serde_json::Value::String(text) => text.as_str(),
        serde_json::Value::Array(blocks) => match blocks.as_slice() {
            [block] if block["type"] == "text" => block["text"].as_str().unwrap_or_default(),
            _ => return false,
        },
        _ => return false,
    };
    matches!(
        text.trim(),
        "[Request interrupted by user]" | "[Request interrupted by user for tool use]"
    )
}

#[cfg(any(feature = "ui", feature = "host"))]
/// Whether a user record is a message in the main conversation, whoever sent
/// it, rather than a tool's, a subagent's, a replay or a summary.
fn root_message(value: &serde_json::Value) -> bool {
    value["message"]["role"] == "user"
        && !stop_record(&value["message"])
        && value["uuid"].as_str().is_some_and(|id| !id.is_empty())
        && value["parent_tool_use_id"].is_null()
        && value["sourceToolUseID"].is_null()
        && value["teamName"].as_str().is_none_or(str::is_empty)
        && ![
            "isSidechain",
            "isReplay",
            "isCompactSummary",
            "isVisibleInTranscriptOnly",
        ]
        .iter()
        .any(|key| value[*key] == true)
}

#[cfg(feature = "host")]
/// Whether a user record says it began a turn, whoever wrote it. Claude Code
/// begins turns itself for a wakeup, a scheduled run, a background task that
/// ended or another agent's message. The record that begins the turn names
/// what did in `turnOrigin`, or only its sender in `origin`.
pub(crate) fn begins_turn(value: &serde_json::Value) -> bool {
    root_message(value)
        && (value["turnOrigin"].is_string()
            || matches!(
                value["origin"]["kind"].as_str(),
                Some("task-notification" | "peer")
            ))
}

#[cfg(any(feature = "ui", feature = "host"))]
pub(crate) fn root_input(value: &serde_json::Value) -> bool {
    let origin = value.get("origin").filter(|origin| !origin.is_null());
    if !root_message(value)
        || value["isMeta"] == true
        || value["isSynthetic"] == true
        || origin.is_some_and(|origin| origin["kind"] != "human")
    {
        return false;
    }
    let input_text = |text: &str| {
        let text = text.trim();
        !text.is_empty() && (origin.is_some() || !claude_context_only(text))
    };
    let content = &value["message"]["content"];
    if let Some(text) = content.as_str() {
        return input_text(text);
    }
    let Some(blocks) = content.as_array() else {
        return false;
    };
    let mut has_input = false;
    for block in blocks {
        match block["type"].as_str() {
            Some("text") => {
                let Some(text) = block["text"].as_str() else {
                    return false;
                };
                has_input |= input_text(text);
            }
            Some("image" | "document") if block["source"].is_object() => has_input = true,
            _ => return false,
        }
    }
    has_input
}

/// The content of a message the reader sent while a turn was under way, when
/// `record` is one. Claude Code records a message it takes into the running
/// turn only as a `queued_command` attachment, never as a `user` record.
/// That includes one cagents delivered from another session, which looks no
/// different here, as it doesn't among `user` records.
pub fn queued_prompt(record: &serde_json::Value) -> Option<&serde_json::Value> {
    let attachment = &record["attachment"];
    let prompt = &attachment["prompt"];
    (record["type"] == "attachment"
        && attachment["type"] == "queued_command"
        && attachment["commandMode"] == "prompt"
        && attachment["origin"]["kind"] == "human"
        && attachment["isMeta"] != true
        && match prompt {
            serde_json::Value::String(text) => !text.trim().is_empty(),
            serde_json::Value::Array(blocks) => !blocks.is_empty(),
            _ => false,
        })
    .then_some(prompt)
}

#[cfg(any(feature = "ui", feature = "host"))]
/// `content` after the `Another Claude session sent a message:` line the
/// harness introduces a peer's envelope with, where there is one.
pub fn without_preface(content: &str) -> &str {
    match content.split_once('\n') {
        Some((preface, rest))
            if preface.starts_with("Another Claude session sent a message")
                && preface.ends_with(':') =>
        {
            rest
        }
        _ => content,
    }
}

#[cfg(any(feature = "ui", feature = "host"))]
/// Splits an element whose opening tag is a line of its own into its
/// attributes, its body and whatever follows its closing tag, which must
/// also stand on a line of its own. `content` starts at the opening tag.
pub fn element<'a>(content: &'a str, tag: &str) -> Option<(&'a str, &'a str, &'a str)> {
    let (open, rest) = content.split_once('\n')?;
    let attributes = open
        .strip_prefix('<')?
        .strip_prefix(tag)?
        .strip_suffix('>')?;
    if !(attributes.is_empty() || attributes.starts_with(' ')) {
        return None;
    }
    let close = format!("</{tag}>");
    if let Some(after) = rest.strip_prefix(&close) {
        return Some((attributes, "", after));
    }
    let end = rest.find(&format!("\n{close}"))?;
    Some((attributes, &rest[..end], &rest[end + 1 + close.len()..]))
}

#[cfg(any(feature = "ui", feature = "host"))]
fn claude_context_only(mut text: &str) -> bool {
    // Only a whole context envelope is a note. Preserve human text after
    // the envelope, including when Claude puts both in one text block.
    const WRAPPERS: &[(&str, &str)] = &[
        ("<system-reminder>", "</system-reminder>"),
        ("<task-notification>", "</task-notification>"),
        ("<fork-boilerplate>", "</fork-boilerplate>"),
        ("<local-command-caveat>", "</local-command-caveat>"),
        ("<local-command-stdout>", "</local-command-stdout>"),
        ("<local-command-stderr>", "</local-command-stderr>"),
    ];
    while let Some((rest, close)) = WRAPPERS
        .iter()
        .find_map(|&(open, close)| text.strip_prefix(open).map(|rest| (rest, close)))
    {
        let Some((_, trailing)) = rest.split_once(close) else {
            return false;
        };
        text = trailing.trim_start();
    }
    let peer = without_preface(text);
    text.is_empty()
        || model_only_note(text)
        || ["agent-message", "cross-session-message", "teammate-message"]
            .into_iter()
            .any(|tag| element(peer, tag).is_some())
}

#[cfg(any(feature = "ui", feature = "host"))]
/// Whether `text` is wholly one of the notes Claude Code writes for the
/// model alone.
pub fn model_only_note(text: &str) -> bool {
    let text = text.trim();
    let wrapped = |tag: &str| {
        let mut rest = text;
        let (open, close) = (format!("<{tag}>"), format!("</{tag}>"));
        while let Some(inner) = rest.strip_prefix(open.as_str()) {
            let Some((_, after)) = inner.split_once(close.as_str()) else {
                return false;
            };
            rest = after.trim_start();
            if rest.is_empty() {
                return true;
            }
        }
        false
    };
    image_note(text)
        || wrapped("system-reminder")
        || wrapped("local-command-caveat")
        || wrapped("fork-boilerplate")
        || (text.starts_with("(Re-invocation of /") && text.ends_with(')'))
}

#[cfg(any(feature = "ui", feature = "host"))]
/// Claude Code's notes on an image: how it scaled one a tool returned, such
/// as `[Image: original 2600x1800, displayed at 2306x1596. Multiply
/// coordinates by 1.13 to map to original image.]`, or where it saved one the
/// reader attached, as `[Image: source: /path/1.png]`. Every line must be one
/// whole note, so a note followed by anything else still shows, even when
/// that ends in a bracket of its own. A saved path may hold brackets, but a
/// closing one before more words ends its note.
fn image_note(text: &str) -> bool {
    let note = |line: &str| {
        line.strip_prefix("[Image: ")
            .and_then(|rest| rest.strip_suffix(']'))
            .is_some_and(|rest| match rest.strip_prefix("source: ") {
                Some(path) => !path.contains("] "),
                None => {
                    !rest.contains(['[', ']'])
                        && rest
                            .strip_prefix("original ")
                            .is_some_and(|rest| rest.contains(", displayed at "))
                }
            })
    };
    let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    lines.next().is_some_and(note) && lines.all(note)
}

#[cfg(all(test, feature = "host"))]
mod tests {
    use super::*;
    use std::os::unix::{ffi::OsStringExt, fs::symlink};

    const SESSION: &str = "d1ffb0e0-d588-478a-94e4-be7d954d3c5b";

    #[test]
    fn only_an_unchanged_subagent_cache_default_is_dropped() {
        let default = SUBAGENT_CACHE_DEFAULT_ENV;
        for (lifetime, marker, dropped) in [
            (None, None, &[][..]),
            // The person's own, even where it asks for the same hour.
            (Some("1h"), None, &[]),
            (Some("1h"), Some("1h"), &[SUBAGENT_CACHE_ENV, default]),
            // Changed or removed inside the session.
            (Some("5m"), Some("1h"), &[default]),
            (None, Some("1h"), &[default]),
        ] {
            let environment = |name: &str| match name {
                SUBAGENT_CACHE_ENV => lifetime,
                SUBAGENT_CACHE_DEFAULT_ENV => marker,
                name => panic!("read {name}"),
            };
            assert_eq!(
                defaulted_subagent_cache(environment),
                dropped,
                "{lifetime:?} {marker:?}"
            );
        }
    }

    fn project(config: &Path, cwd: &Path) -> PathBuf {
        config.join("projects").join(
            cwd.to_str()
                .unwrap()
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
                .collect::<String>(),
        )
    }

    #[test]
    fn project_key_replaces_utf16_code_units_as_claude_does() {
        // Oracle: node -e 'console.log(s.replace(/[^a-zA-Z0-9]/g, "-"))'.
        assert_eq!(
            project_key("/home/u/a\u{1F600}\u{e9}\u{10FFFF}z"),
            "-home-u-a-----z"
        );
        assert_eq!(project_key("/srv/Repo_2.d"), "-srv-Repo-2-d");
    }

    #[test]
    fn supplementary_characters_count_twice_toward_the_hashed_name_limit() {
        // 101 characters, but 202 UTF-16 code units: Claude hashes this name.
        let root = crate::test_fixture::tempdir().unwrap();
        let config = root.path().join("claude");
        let cwd = PathBuf::from(format!("/x/{}a", "\u{1F600}".repeat(99)));
        let key = project_key(cwd.to_str().unwrap());
        assert_eq!(key.len(), 202);
        let directory = config
            .join("projects")
            .join(format!("{}-1k2j3h", &key[..200]));
        std::fs::create_dir_all(&directory).unwrap();
        let file = directory.join(format!("{SESSION}.jsonl"));
        std::fs::write(&file, b"{}").unwrap();
        assert_eq!(transcript_for_start(&config, &cwd, SESSION).unwrap(), file);
    }

    #[test]
    fn missing_claude_history_is_reported_until_the_same_path_is_restored() {
        let root = crate::test_fixture::tempdir().unwrap();
        let config = root.path().join("claude");
        let cwd = root.path().join("project");
        std::fs::create_dir(&cwd).unwrap();
        let directory = project(&config, &cwd);
        let file = directory.join(format!("{SESSION}.jsonl"));
        for repair in 0..3 {
            let failure = transcript_for_start(&config, &cwd, SESSION).unwrap_err();
            assert!(
                matches!(&failure, TranscriptError::Missing(details) if details.contains(config.to_str().unwrap()))
            );
            assert_eq!(
                transcript(&config, &cwd, SESSION).unwrap_err(),
                failure.to_string(),
                "the existing string API preserves the diagnostic"
            );
            match repair {
                0 => std::fs::create_dir_all(config.join("projects")).unwrap(),
                1 => std::fs::create_dir(&directory).unwrap(),
                2 => std::fs::write(&file, b"{}").unwrap(),
                _ => unreachable!(),
            }
        }
        assert_eq!(transcript_for_start(&config, &cwd, SESSION).unwrap(), file);
    }

    #[test]
    fn invalid_claude_history_identity_and_symlinks_remain_invalid() {
        let root = crate::test_fixture::tempdir().unwrap();
        let config = root.path().join("claude");
        let cwd = root.path().join("project");
        std::fs::create_dir(&cwd).unwrap();
        assert!(matches!(
            transcript_for_start(&config, &cwd, "../not-a-session"),
            Err(TranscriptError::Invalid(_))
        ));
        let non_utf8 = PathBuf::from(std::ffi::OsString::from_vec(vec![b'/', 0xff]));
        assert!(matches!(
            transcript_for_start(&config, &non_utf8, SESSION),
            Err(TranscriptError::Invalid(_))
        ));

        let directory = project(&config, &cwd);
        std::fs::create_dir_all(&directory).unwrap();
        let outside = root.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        let file = outside.join("saved.jsonl");
        std::fs::write(&file, b"{}").unwrap();
        let selected = directory.join(format!("{SESSION}.jsonl"));
        symlink(&file, &selected).unwrap();
        assert!(matches!(
            transcript_for_start(&config, &cwd, SESSION),
            Err(TranscriptError::Invalid(message)) if message.contains("symlinked")
        ));
        std::fs::remove_file(&selected).unwrap();
        std::fs::remove_dir(&directory).unwrap();
        symlink(&outside, &directory).unwrap();
        assert!(matches!(
            transcript_for_start(&config, &cwd, SESSION),
            Err(TranscriptError::Invalid(message)) if message.contains("escapes")
        ));
    }

    #[test]
    fn hashed_claude_history_directory_io_is_unavailable_until_repaired() {
        let root = crate::test_fixture::tempdir().unwrap();
        let config = root.path().join("claude");
        let cwd = root.path().join("a".repeat(210));
        std::fs::create_dir(&config).unwrap();
        let projects = config.join("projects");
        std::fs::write(&projects, b"not a directory").unwrap();
        assert!(matches!(
            transcript_for_start(&config, &cwd, SESSION),
            Err(TranscriptError::Unavailable(_))
        ));
        std::fs::remove_file(&projects).unwrap();
        let sanitized = project(&config, &cwd);
        let prefix = &sanitized.file_name().unwrap().to_str().unwrap()[..200];
        let directory = projects.join(format!("{prefix}-repaired"));
        std::fs::create_dir_all(&directory).unwrap();
        let file = directory.join(format!("{SESSION}.jsonl"));
        std::fs::write(&file, b"{}").unwrap();
        assert_eq!(transcript_for_start(&config, &cwd, SESSION).unwrap(), file);
    }

    #[test]
    fn hashed_history_distinguishes_missing_transcripts_from_ambiguous_paths() {
        let root = crate::test_fixture::tempdir().unwrap();
        let config = root.path().join("claude");
        let cwd = root.path().join("a".repeat(210));
        std::fs::create_dir(&cwd).unwrap();
        let sanitized = project(&config, &cwd);
        let prefix = &sanitized.file_name().unwrap().to_str().unwrap()[..200];
        std::fs::create_dir_all(config.join("projects")).unwrap();
        assert!(matches!(
            transcript_for_start(&config, &cwd, SESSION),
            Err(TranscriptError::Missing(_))
        ));
        // A directory under the transcript's name is not a missing transcript.
        let irregular = config.join("projects").join(format!("{prefix}-irregular"));
        std::fs::create_dir_all(irregular.join(format!("{SESSION}.jsonl"))).unwrap();
        assert!(matches!(
            transcript_for_start(&config, &cwd, SESSION),
            Err(TranscriptError::Unavailable(message)) if message.contains("not a regular file")
        ));
        std::fs::remove_dir_all(&irregular).unwrap();
        let first = config.join("projects").join(format!("{prefix}-first"));
        let second = config.join("projects").join(format!("{prefix}-second"));
        for directory in [&first, &second] {
            std::fs::create_dir(directory).unwrap();
            std::fs::write(directory.join(format!("{SESSION}.jsonl")), b"{}").unwrap();
            if directory == &first {
                assert_eq!(
                    transcript_for_start(&config, &cwd, SESSION).unwrap(),
                    first.join(format!("{SESSION}.jsonl"))
                );
            }
        }
        assert!(matches!(
            transcript_for_start(&config, &cwd, SESSION),
            Err(TranscriptError::Invalid(message)) if message.contains("Ambiguous")
        ));
    }
}

#[cfg(all(test, feature = "host"))]
mod transcript_lookup_tests {
    use super::*;
    const ID: &str = "00000000-0000-4000-8000-000000000001";

    #[test]
    fn transcript_presence_and_reader_share_exact_session_validation() {
        let root = crate::test_fixture::tempdir().unwrap();
        let directory = root.path().join("projects/-project");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("not-a-uuid.jsonl"), b"{}").unwrap();
        assert!(transcript(root.path(), Path::new("/project"), "not-a-uuid").is_err());
        assert!(!transcript_exists(
            root.path(),
            Path::new("/project"),
            "not-a-uuid"
        ));
    }

    #[test]
    fn a_transcript_is_gone_only_where_every_project_was_looked_into() {
        let root = crate::test_fixture::tempdir().unwrap();
        let gone = || transcript_is_gone(root.path(), ID);
        let projects = root.path().join("projects");
        assert!(!gone(), "without the folder of projects");
        std::fs::create_dir(&projects).unwrap();
        assert!(!gone(), "an empty one can be where a disk belongs");
        std::fs::write(projects.join("a-file"), b"").unwrap();
        assert!(!gone(), "and so can one without a project");
        std::fs::create_dir(projects.join("-project")).unwrap();
        assert!(gone());
        assert!(!transcript_is_gone(root.path(), "not-a-uuid"));

        // The working directory had another path when it was saved.
        let elsewhere = projects.join("-mnt-project");
        std::fs::create_dir(&elsewhere).unwrap();
        let transcript = elsewhere.join(format!("{ID}.jsonl"));
        std::fs::write(&transcript, b"{}").unwrap();
        assert!(!gone());
        std::fs::remove_file(&transcript).unwrap();
        std::os::unix::fs::symlink("nowhere", &transcript).unwrap();
        assert!(!gone(), "a link has its name");
        std::fs::remove_file(transcript).unwrap();
        assert!(gone());

        let unmounted = projects.join("-linked");
        std::os::unix::fs::symlink("/nowhere/project", &unmounted).unwrap();
        assert!(!gone(), "what a link leads to can come back");
        std::fs::remove_file(unmounted).unwrap();
        let kept = root.path().join("kept");
        std::fs::rename(&projects, &kept).unwrap();
        std::os::unix::fs::symlink(&kept, &projects).unwrap();
        assert!(gone(), "the folder of projects can be a link that works");
    }

    #[test]
    fn transcript_presence_and_reader_agree_on_unicode_and_long_path_candidates() {
        use std::os::unix::fs::symlink;
        let root = crate::test_fixture::tempdir().unwrap();
        let unicode = root.path().join("projects/-work-na-ve-app-project");
        std::fs::create_dir_all(&unicode).unwrap();
        let exact = unicode.join(format!("{ID}.jsonl"));
        std::fs::write(&exact, b"{}").unwrap();
        assert!(transcript_exists(
            root.path(),
            Path::new("/work/naïve app/project"),
            ID
        ));
        assert_eq!(
            transcript(root.path(), Path::new("/work/naïve app/project"), ID).unwrap(),
            exact.canonicalize().unwrap()
        );
        let cwd = format!("/{}", "a".repeat(210));
        let prefix = format!("-{}-", "a".repeat(199));
        let first = root.path().join("projects").join(format!("{prefix}first"));
        let second = root.path().join("projects").join(format!("{prefix}second"));
        std::fs::create_dir(&first).unwrap();
        std::fs::create_dir(&second).unwrap();
        let file = first.join(format!("{ID}.jsonl"));
        std::fs::write(&file, b"{}").unwrap();
        symlink("missing.jsonl", second.join(format!("{ID}.jsonl"))).unwrap();
        assert!(transcript_exists(root.path(), Path::new(&cwd), ID));
        assert_eq!(
            transcript(root.path(), Path::new(&cwd), ID).unwrap(),
            file.canonicalize().unwrap()
        );
        std::fs::remove_file(&file).unwrap();
        assert!(
            transcript_exists(root.path(), Path::new(&cwd), ID),
            "presence includes a dangling transcript link"
        );
        assert!(matches!(
            transcript_for_start(root.path(), Path::new(&cwd), ID),
            Err(TranscriptError::Invalid(message))
                if message == "Exact Claude transcript not found for this long project path"
        ));
        assert_eq!(
            transcript(root.path(), Path::new(&cwd), ID).unwrap_err(),
            "Exact Claude transcript not found for this long project path"
        );
        std::fs::remove_file(second.join(format!("{ID}.jsonl"))).unwrap();
        assert!(!transcript_exists(root.path(), Path::new(&cwd), ID));
        assert!(matches!(
            transcript_for_start(root.path(), Path::new(&cwd), ID),
            Err(TranscriptError::Missing(_))
        ));
    }

    #[test]
    fn transcript_reader_keeps_long_path_ambiguity_and_escape_checks() {
        use std::os::unix::fs::symlink;
        let root = crate::test_fixture::tempdir().unwrap();
        let cwd = format!("/{}", "a".repeat(210));
        let prefix = format!("-{}-", "a".repeat(199));
        let projects = root.path().join("projects");
        std::fs::create_dir(&projects).unwrap();
        for suffix in ["first", "second"] {
            let project = projects.join(format!("{prefix}{suffix}"));
            std::fs::create_dir(&project).unwrap();
            std::fs::write(project.join(format!("{ID}.jsonl")), b"{}").unwrap();
        }
        assert!(transcript_exists(root.path(), Path::new(&cwd), ID));
        assert!(
            transcript(root.path(), Path::new(&cwd), ID)
                .unwrap_err()
                .contains("Ambiguous")
        );
        for suffix in ["first", "second"] {
            std::fs::remove_dir_all(projects.join(format!("{prefix}{suffix}"))).unwrap();
        }
        let outside = root.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join(format!("{ID}.jsonl")), b"{}").unwrap();
        symlink(&outside, projects.join(format!("{prefix}escape"))).unwrap();
        assert!(transcript_exists(root.path(), Path::new(&cwd), ID));
        assert!(
            transcript(root.path(), Path::new(&cwd), ID)
                .unwrap_err()
                .contains("escapes")
        );
    }
}
