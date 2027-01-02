//! Antigravity (`agy`), Google's terminal coding agent. Its native chat is
//! its Agent Client Protocol server, `agy acp`.
use std::{ops::Range, path::Path};

use super::{Provider, ProviderAdapter};

pub const HOME_OPTION: &str = "--gemini_dir";
pub const ACP_HOME_ALIAS: &str = "--gemini-dir";
const HOME_PATH_ERROR: &str = "Antigravity needs an absolute account home";

/// What SQLite has yet to move into the database of conversation `id`, its
/// latest steps. Antigravity has it flush only as it does (`synchronous=NORMAL`).
#[cfg(feature = "host")]
pub(super) fn write_ahead_log(root: &Path, id: &str) -> Option<std::path::PathBuf> {
    let id = uuid::Uuid::try_parse(id).ok()?;
    Some(root.join("conversations").join(format!("{id}.db-wal")))
}

/// Whether `name` takes the argument after it as its value.
pub(crate) fn takes_value(name: &str) -> bool {
    Provider::Antigravity.is_value_option(name)
        || Provider::Antigravity.is_identity_option(name)
        || matches!(
            name,
            "--input-format"
                | "--json-schema"
                | "--output-format"
                | "--print"
                | "--print-timeout"
                | "--prompt"
                | "--prompt-interactive"
                | "-i"
                | "-p"
        )
}

fn arguments(arguments: &[String]) -> impl Iterator<Item = (Range<usize>, &str, Option<&str>)> {
    let mut args = arguments.iter().enumerate();
    std::iter::from_fn(move || {
        let (index, argument) = args.next()?;
        let (name, value) = argument
            .split_once('=')
            .map_or((argument.as_str(), None), |(name, value)| {
                (name, Some(value))
            });
        if argument == "--" {
            args = [].iter().enumerate();
        } else if value.is_none()
            && takes_value(name)
            && let Some((end, value)) = args.next()
        {
            return Some((index..end + 1, name, Some(value.as_str())));
        }
        Some((index..index + 1, name, value))
    })
    .fuse()
}

fn options<'a>(
    argv: &'a [String],
    names: &'static [&'static str],
) -> impl Iterator<Item = (Range<usize>, Option<&'a str>)> {
    arguments(argv)
        .filter_map(|(range, name, value)| names.contains(&name).then_some((range, value)))
}

fn validate_home(value: Option<&str>) -> Result<&Path, &'static str> {
    let value = value.ok_or(HOME_PATH_ERROR)?;
    let path = Path::new(value);
    if !path.is_absolute() || value.contains('\0') {
        return Err(HOME_PATH_ERROR);
    }
    Ok(path)
}

/// Read the explicit data directory from a saved recipe or an ACP command.
/// An invalid selection must never be interpreted as the system login.
pub fn selected_home(arguments: &[String]) -> Result<Option<&Path>, &'static str> {
    let mut selected = None;
    for (_, value) in options(arguments, &[HOME_OPTION, ACP_HOME_ALIAS]) {
        if selected.is_some() {
            return Err("Antigravity needs exactly one selected account home");
        }
        selected = Some(validate_home(value)?);
    }
    Ok(selected)
}

/// Read a terminal or native recipe if it runs the Antigravity executable.
#[cfg(feature = "host")]
pub fn launch_home(recipe: &crate::model::LaunchRecipe) -> Result<Option<&Path>, &'static str> {
    if Provider::from_program(&recipe.program) == Some(Provider::Antigravity) {
        selected_home(&recipe.arguments)
    } else {
        Ok(None)
    }
}

/// Replace all account-home options without affecting other options or their
/// operands. The canonical spelling works for both ACP and the top-level CLI.
pub fn bind_home(arguments: &mut Vec<String>, home: Option<&Path>) -> Result<(), &'static str> {
    let home = home
        .map(|path| {
            path.to_str()
                .ok_or(HOME_PATH_ERROR)
                .and_then(|s| validate_home(Some(s)).map(|_| s))
        })
        .transpose()?;
    let mut rewritten = Vec::with_capacity(arguments.len() + 2);
    let mut offset = 0;
    if let Some(home) = home {
        if arguments.first().is_some_and(|arg| arg == "acp") {
            rewritten.push(arguments[0].clone());
            offset = 1;
        }
        rewritten.extend([HOME_OPTION.into(), home.into()]);
    }
    for (range, value) in options(arguments, &[HOME_OPTION, ACP_HOME_ALIAS]) {
        validate_home(value)?;
        rewritten.extend_from_slice(&arguments[offset..range.start]);
        offset = range.end;
    }
    rewritten.extend_from_slice(&arguments[offset..]);
    *arguments = rewritten;
    Ok(())
}

pub const ACCOUNT_HOME_UNSUPPORTED: &str = "This Antigravity CLI cannot open a separate account home. Update Antigravity to 1.5.22 or later and retry.";
pub const TERMINAL_PERMISSION_UNSUPPORTED: &str = "This Antigravity CLI cannot keep the chat's permission mode in a terminal. Update Antigravity to 1.5.22 or later and try again.";

pub const ACCOUNT_HISTORY_STAYS_HOME: &str =
    "Antigravity keeps this conversation in its original account home. Resume it on that account.";

pub fn supports_account_home(version: &str) -> bool {
    semver::Version::parse(version.trim().trim_start_matches('v'))
        .is_ok_and(|version| version >= semver::Version::new(1, 5, 22))
}

/// Query the terminal's CLI before it can start a scoped interactive process.
#[cfg(feature = "host")]
pub fn check_terminal_version(
    program: &str,
    directory: &Path,
    path: Option<&std::ffi::OsStr>,
    home: Option<&std::ffi::OsStr>,
) -> Result<(), &'static str> {
    use crate::process::{CancellationToken, CommandSpec, ProcessExecutor, SystemProcessExecutor};

    let mut command = CommandSpec::new(program)
        .cwd(directory)
        .arg("--version")
        .env(FILE_TOKEN_STORAGE, FILE_TOKEN_STORAGE_ON)
        .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
        .timeout(std::time::Duration::from_secs(3))
        .output_limits(4096, 4096);
    for (name, value) in [("PATH", path), ("HOME", home)] {
        command = match value {
            Some(value) => command.env(name, value),
            None => command.env_remove(name),
        };
    }
    let output = SystemProcessExecutor
        .execute(&command, &CancellationToken::new())
        .map_err(|_| ACCOUNT_HOME_UNSUPPORTED)?;
    let version = std::str::from_utf8(&output.stdout).map_err(|_| ACCOUNT_HOME_UNSUPPORTED)?;
    if output.success && version.split_ascii_whitespace().any(supports_account_home) {
        Ok(())
    } else {
        Err(ACCOUNT_HOME_UNSUPPORTED)
    }
}

#[cfg(feature = "host")]
pub fn check_terminal_permission_support(
    program: &str,
    directory: &Path,
    path: Option<&std::ffi::OsStr>,
    home: Option<&std::ffi::OsStr>,
) -> Result<(), &'static str> {
    check_terminal_version(program, directory, path, home)
        .map_err(|_| TERMINAL_PERMISSION_UNSUPPORTED)
}

pub fn oauth_token(home: &Path) -> std::path::PathBuf {
    home.join("antigravity-cli/antigravity-oauth-token")
}

/// Whose sign-in the file at [`oauth_token`] holds, as far as it says.
#[cfg(any(feature = "ui", feature = "host"))]
#[derive(Clone, PartialEq, Eq)]
#[cfg_attr(test, derive(Debug))]
pub(crate) enum SignInAddress {
    /// This address's.
    Given(String),
    /// It doesn't say. Antigravity has written the address since some release
    /// before 1.6.7, so an older one's sign-in has none.
    NotGiven,
    /// There is no whole sign-in to ask: none was made, it was signed out,
    /// it can't be read, or `agy` is part way through writing it.
    Unread,
}

/// Reads whose sign-in `home` holds, and only that. The same file holds the
/// account's live tokens, so nothing else in it is kept, the bytes are wiped
/// once the address is found, and no failure says what the file held. The
/// file itself is never changed, and a link or another user's is not read.
#[cfg(any(feature = "ui", feature = "host"))]
pub(crate) fn sign_in_address(home: &Path) -> SignInAddress {
    use std::io::Read;

    /// Every other field is skipped over where it stands.
    #[derive(serde::Deserialize)]
    struct SignIn {
        #[serde(default)]
        id_token_email: Option<serde_json::Value>,
    }

    let Ok((file, metadata)) =
        crate::secure_file::open_owned_regular_file_readonly(&oauth_token(home))
    else {
        return SignInAddress::Unread;
    };
    if metadata.len() > MAX_SIGN_IN_BYTES {
        return SignInAddress::Unread;
    }
    // Sized up front, so that growing it leaves no copy of the tokens behind.
    let mut bytes = zeroize::Zeroizing::new(Vec::with_capacity(MAX_SIGN_IN_BYTES as usize + 1));
    match file.take(MAX_SIGN_IN_BYTES + 1).read_to_end(&mut bytes) {
        Ok(read) if read as u64 <= MAX_SIGN_IN_BYTES => {}
        _ => return SignInAddress::Unread,
    }
    match serde_json::from_slice::<SignIn>(&bytes) {
        Ok(sign_in) => sign_in
            .id_token_email
            .as_ref()
            .and_then(serde_json::Value::as_str)
            .and_then(shown_address)
            .map_or(SignInAddress::NotGiven, SignInAddress::Given),
        Err(error) if error.is_data() => SignInAddress::NotGiven,
        Err(_) => SignInAddress::Unread,
    }
}

/// Well above what a sign-in takes, which is a few kilobytes.
#[cfg(any(feature = "ui", feature = "host"))]
const MAX_SIGN_IN_BYTES: u64 = 64 * 1024;

/// `value` if it is fit to name an account by: an address on one line.
#[cfg(any(feature = "ui", feature = "host"))]
fn shown_address(value: &str) -> Option<String> {
    let value = value.trim();
    let (name, domain) = value.rsplit_once('@')?;
    // The longest address mail can be sent to.
    (value.len() <= 254
        && !name.is_empty()
        && !domain.is_empty()
        && !value.contains(|c: char| c.is_whitespace() || c.is_control()))
    .then(|| value.to_owned())
}

pub fn rejects_home_option(message: &str) -> bool {
    (message.contains("gemini_dir") || message.contains("gemini-dir"))
        && (message.contains("flag provided but not defined")
            || message.contains("flags provided but not defined")
            || message.contains("unknown flag"))
}

/// The variable that has Antigravity keep its sign-in in a file of its home,
/// `~/.gemini/antigravity-cli/antigravity-oauth-token`, rather than in the
/// desktop keyring. With it set, `agy` never consults the keyring, so a
/// keyring left locked by a headless boot cannot sign it out. See
/// [`crate::account::credential_storage`].
pub const FILE_TOKEN_STORAGE: &str = "AGY_CLI_FORCE_FILE_TOKEN_STORAGE";
pub const FILE_TOKEN_STORAGE_ON: &str = "1";

/// The earliest Antigravity known to honour [`FILE_TOKEN_STORAGE`]: 1.5.18
/// does, and 1.5.15 has no such variable. 1.5.16 and 1.5.17 were not
/// checked, so they are treated as not honouring it.
#[cfg(any(feature = "ui", feature = "host", test))]
const FILE_TOKEN_STORAGE_SINCE: [u64; 3] = [1, 5, 18];

/// Positive evidence that this release can use the file selected by cagents.
#[cfg(feature = "host")]
pub(crate) fn supports_file_token_storage(version: &str) -> bool {
    let [major, minor, patch] = FILE_TOKEN_STORAGE_SINCE;
    semver::Version::parse(version.trim().trim_start_matches('v'))
        .is_ok_and(|version| version >= semver::Version::new(major, minor, patch))
}

/// The `major.minor.patch` of an Antigravity that, by the `version` its ACP
/// server's `agentInfo` names, still keeps its sign-in in the desktop keyring
/// whatever cagents asks. An unknown or unreadable version is taken for one
/// that keeps it in a file: that is every version cagents supports from here.
/// Only these numbers are ever shown, never what the agent sent.
#[cfg(any(feature = "ui", feature = "host", test))]
pub(crate) fn keyring_version(version: Option<&str>) -> Option<[u64; 3]> {
    let mut parts = version?
        .trim()
        .trim_start_matches('v')
        .split(|c: char| !c.is_ascii_digit())
        .map(str::parse::<u64>);
    let mut parsed = [0; 3];
    for part in &mut parsed {
        *part = parts.next()?.ok()?;
    }
    (parsed < FILE_TOKEN_STORAGE_SINCE).then_some(parsed)
}

/// Why an Antigravity is signed out for the agents cagents starts, and what
/// to do about it, given the version its ACP server reported.
#[cfg(any(feature = "ui", feature = "host", test))]
pub(crate) fn sign_in_advice(version: Option<&str>) -> String {
    match keyring_advice(version) {
        Some(advice) => advice,
        None => {
            format!("{FILE_SIGN_IN} Sign in from cagents, even if `agy` is signed in elsewhere.")
        }
    }
}

/// What a conversation that Antigravity refused for want of a sign-in tells
/// the reader to do, given the version its ACP server reported.
#[cfg(any(feature = "host", test))]
pub fn chat_sign_in_advice(version: Option<&str>) -> String {
    keyring_advice(version).unwrap_or_else(|| {
        format!("sign in to Antigravity from cagents, then try again. {FILE_SIGN_IN}")
    })
}

/// Where the agents cagents starts read Antigravity's sign-in from.
#[cfg(any(feature = "ui", feature = "host", test))]
const FILE_SIGN_IN: &str =
    "Agents in cagents read this sign-in from a file, not the desktop keyring.";

/// For an Antigravity too old to keep its sign-in in a file, why agents
/// can't read it, and how to let them.
#[cfg(any(feature = "ui", feature = "host", test))]
fn keyring_advice(version: Option<&str>) -> Option<String> {
    keyring_version(version).map(|[major, minor, patch]| {
        format!(
            "Antigravity {major}.{minor}.{patch} {KEYRING_SIGN_IN}, which agents can't read while it's locked, as it stays until someone logs in to the desktop. Update it by running agy update, then sign in from cagents."
        )
    })
}

/// How [`sign_in_advice`] says the sign-in is held where a locked keyring
/// keeps it from agents, which a failure's summary recognizes it by.
pub(crate) const KEYRING_SIGN_IN: &str = "keeps its sign-in in the desktop keyring";

/// Antigravity's permission modes beside the cagents mode each means. In its
/// own words: "Ask before edits and commands", "Approve file edits in the
/// workspace without asking", "Approve edits and safe commands; ask before
/// irreversible actions" and "Plan carefully before executing a task".
pub const MODES: &[(&str, &str)] = &[
    ("default", "default"),
    ("accept-edits", "acceptEdits"),
    ("auto", "auto"),
    ("plan", "plan"),
];

/// The switch that has Antigravity approve every tool request itself. It is
/// the documented command-line spelling of `toolPermission: always-proceed`,
/// and the only way its ACP server's documentation gives to skip prompts.
pub const BYPASS_SWITCH: &str = "--dangerously-skip-permissions";

/// The session mode a conversation started with [`BYPASS_SWITCH`] also takes,
/// in a chat and in the terminal it is handed to.
/// On an organisation's account the switch covers commands only: Antigravity
/// 1.6.4 still asks before each file edit unless the session accepts edits.
/// Antigravity applies both itself, so what the organisation forbids still
/// asks.
pub const BYPASS_SESSION_MODE: &str = "accept-edits";

/// Whether a switch given `value` is off. Antigravity reads one as Go does.
fn is_off(value: Option<&str>) -> bool {
    matches!(value, Some("0" | "f" | "F" | "false" | "FALSE" | "False"))
}

/// Where the bypass switch is on.
pub fn bypass_options(argv: &[String]) -> impl Iterator<Item = Range<usize>> + '_ {
    options(argv, &[BYPASS_SWITCH]).filter_map(|(range, value)| (!is_off(value)).then_some(range))
}

/// Whether the last `--sandbox`, which is the one that counts, is on.
pub fn names_sandbox(argv: &[String]) -> bool {
    options(argv, &["--sandbox"])
        .last()
        .is_some_and(|(_, value)| !is_off(value))
}

pub fn remove_bypass_options(argv: &mut Vec<String>) {
    let ranges = bypass_options(argv).collect::<Vec<_>>();
    for range in ranges.into_iter().rev() {
        argv.drain(range);
    }
}

pub fn mode_options(argv: &[String]) -> impl Iterator<Item = (Range<usize>, Option<&str>)> {
    options(argv, &["--mode"])
}

pub fn permission_insertion_index(argv: &[String]) -> usize {
    let Some((last, name, _)) = arguments(argv).last() else {
        return 0;
    };
    if name == "--" || Provider::Antigravity.is_identity_option(name) {
        last.start
    } else {
        argv.len()
    }
}

/// The session's review policy takes precedence over the account's own
/// setting, including always-proceed. Antigravity's terminal rejects
/// `--mode default`, so the settings also pin the default execution mode.
/// An explicit `--mode` for Accept Edits, Auto or Plan still wins.
pub const TERMINAL_REVIEW_SETTINGS: &str = r#"{"agentMode":"","toolPermission":"request-review"}"#;
pub const TERMINAL_STRICT_SETTINGS: &str = r#"{"agentMode":"","toolPermission":"strict"}"#;

pub fn is_terminal_permission_override(value: &str) -> bool {
    matches!(value, TERMINAL_REVIEW_SETTINGS | TERMINAL_STRICT_SETTINGS)
}

pub fn terminal_settings_options(
    arguments: &[String],
) -> impl Iterator<Item = (Range<usize>, Option<&str>)> {
    options(arguments, &["--settings"])
}

/// The CLI uses the last --settings option if more than one is present.
pub fn terminal_permission_override(arguments: &[String]) -> Option<Range<usize>> {
    let (range, value) = terminal_settings_options(arguments).last()?;
    value.filter(|value| is_terminal_permission_override(value))?;
    Some(range)
}

pub fn remove_terminal_permission_overrides(arguments: &mut Vec<String>) {
    let overrides: Vec<_> = terminal_settings_options(arguments)
        .filter(|(_, value)| value.is_some_and(is_terminal_permission_override))
        .map(|(range, _)| range)
        .collect();
    for range in overrides.into_iter().rev() {
        arguments.drain(range);
    }
}

/// Where Antigravity reads the settings it starts from: under an account's
/// own home when the launch selects one with `--gemini_dir`, which replaces
/// `~/.gemini`, and otherwise under `home`, the home of the user the agent
/// runs as. Everything that reads them asks this.
#[cfg(any(feature = "ui", feature = "host", test))]
pub fn settings_path(
    selected_home: Option<&std::path::Path>,
    home: &std::path::Path,
) -> std::path::PathBuf {
    selected_home
        .map_or_else(
            || home.join(CLI_DIRECTORY),
            |selected| selected.join("antigravity-cli"),
        )
        .join("settings.json")
}

/// Where `agy` keeps its own files, relative to the home it runs in.
const CLI_DIRECTORY: &str = ".gemini/antigravity-cli";

/// What Antigravity's `toolPermission` setting says the agent may do without
/// asking, as the CLI reference documents each value (Antigravity 1.5.22,
/// `antigravity.google/docs/cli/reference`):
///
/// - `request-review`, the default, prompts for writes, commands, web and MCP
///   tools unless an allow rule covers them.
/// - `strict` prompts before every tool action, even reads an allow rule
///   covers. It takes precedence over every execution mode.
/// - `proceed-in-sandbox` runs terminal commands without prompting while they
///   stay in the terminal sandbox, and asks for writes and anything outside
///   it; with no sandbox available it behaves as `request-review`.
/// - `always-proceed` runs commands, web requests and MCP tools without
///   prompting unless an ask or deny rule matches; the CLI's
///   `--dangerously-skip-permissions` is the same setting for one session.
#[cfg(any(feature = "ui", feature = "host", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolPermission {
    RequestReview,
    Strict,
    ProceedInSandbox,
    AlwaysProceed,
}

#[cfg(any(feature = "ui", feature = "host", test))]
impl ToolPermission {
    fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "request-review" => Self::RequestReview,
            "strict" => Self::Strict,
            "proceed-in-sandbox" => Self::ProceedInSandbox,
            "always-proceed" => Self::AlwaysProceed,
            _ => return None,
        })
    }

    /// Whether a conversation that follows this setting asks nothing, which
    /// only `always-proceed` says. Every other value leaves edits or commands
    /// asking, which is what Antigravity's own default mode does, so the
    /// conversation starts there: `strict` asks at least as much, and
    /// `proceed-in-sandbox` approves nothing cagents could confirm is
    /// sandboxed, nor any write.
    pub fn proceeds_without_asking(self) -> bool {
        self == Self::AlwaysProceed
    }

    pub fn from_settings(settings: &serde_json::Map<String, serde_json::Value>) -> Option<Self> {
        match settings.get("toolPermission") {
            None => Some(Self::RequestReview),
            Some(value) => Self::parse(value.as_str()?),
        }
    }
}

/// The folders of a directory that Antigravity takes customizations from.
pub const CUSTOMIZATION_FOLDERS: [&str; 4] = [".agents", ".agent", "_agents", "_agent"];

/// Whether Antigravity may take `key` for the setting `name`. Go's decoder can
/// ignore case, and dashes and underscores with it.
#[cfg(any(feature = "ui", feature = "host", test))]
pub fn same_name(key: &str, name: &str) -> bool {
    folded_name(key) == folded_name(name)
}

/// What the names that [`same_name`] takes for one have in common.
#[cfg(any(feature = "ui", feature = "host", test))]
pub fn folded_name(name: &str) -> String {
    name.chars()
        .filter(|c| !matches!(c, '-' | '_'))
        // Through capitals, as those of some letters are ASCII.
        .flat_map(char::to_uppercase)
        .flat_map(char::to_lowercase)
        .collect()
}

/// The values `settings` has for `name`, however it is spelled.
#[cfg(any(feature = "ui", feature = "host", test))]
pub fn spelled<'a>(
    settings: &'a serde_json::Map<String, serde_json::Value>,
    name: &str,
) -> impl Iterator<Item = &'a serde_json::Value> {
    settings
        .iter()
        .filter(move |(key, _)| same_name(key, name))
        .map(|(_, value)| value)
}

/// How Antigravity's command line and settings restrict what the agent does
/// beyond its mode, which neither its children nor its own terminals may
/// escape. A sandbox comes first, since it also keeps the agent from its own
/// terminals; strict review or permission rules are reported alongside it so a
/// sandboxed session with additional rules still caps at asking (#7872). Strict
/// review counts only where the settings decide approvals, `reviewed`, as they
/// don't once its bypass switch approves everything.
#[cfg(any(feature = "ui", feature = "host", test))]
pub fn restrictions(
    arguments: &[String],
    settings: &serde_json::Map<String, serde_json::Value>,
    reviewed: bool,
) -> Vec<crate::agent_execution::permission::Restriction> {
    use crate::agent_execution::permission::Restriction;
    let mut active = Vec::new();
    if names_sandbox(arguments)
        || settings
            .get("enableTerminalSandbox")
            .and_then(serde_json::Value::as_bool)
            == Some(true)
    {
        active.push(Restriction::Sandbox);
    }
    if reviewed && ToolPermission::from_settings(settings) == Some(ToolPermission::Strict) {
        active.push(Restriction::StrictReview);
    } else if let Some(rules) = settings.get("permissions")
        && let Some(rules) = rules.as_object()
        // Antigravity takes these names in any case.
        && ["ask", "deny"].into_iter().any(|kind| {
            spelled(rules, kind)
                .filter_map(serde_json::Value::as_array)
                .any(|rules| !rules.is_empty())
        })
    {
        active.push(Restriction::PermissionRules);
    }
    active
}

/// The first restriction from [`restrictions`], if any.
#[cfg(any(feature = "ui", feature = "host", test))]
pub fn restriction(
    arguments: &[String],
    settings: &serde_json::Map<String, serde_json::Value>,
    reviewed: bool,
) -> Option<crate::agent_execution::permission::Restriction> {
    restrictions(arguments, settings, reviewed)
        .into_iter()
        .next()
}

/// The `toolPermission` a settings document sets, or `RequestReview` when it
/// sets none. A document that cannot be read as a JSON object, or that names
/// a value Antigravity does not document, is `None`: what it means is not
/// known, so nothing is granted for it. The CLI itself tolerates a leading
/// byte order mark, and so does this.
#[cfg(any(feature = "ui", feature = "host", test))]
pub fn tool_permission(settings: &[u8]) -> Option<ToolPermission> {
    ToolPermission::from_settings(&parse_settings(settings).ok()?)
}

#[cfg(any(feature = "ui", feature = "host", test))]
pub fn parse_settings(
    bytes: &[u8],
) -> serde_json::Result<serde_json::Map<String, serde_json::Value>> {
    serde_json::from_slice(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes))
}

/// Whether the settings at `path` say to proceed without asking. A file that
/// does not exist sets nothing; one that cannot be read keeps asking.
#[cfg(any(feature = "ui", feature = "host", test))]
pub fn settings_proceed_without_asking(path: &std::path::Path) -> bool {
    settings_permission(path).is_some_and(ToolPermission::proceeds_without_asking)
}

#[cfg(any(feature = "ui", feature = "host", test))]
pub fn settings_permission(path: &Path) -> Option<ToolPermission> {
    ToolPermission::from_settings(&read_settings(path).ok()??)
}

/// A settings document whose opened target is a regular file owned by this
/// user. A missing document is distinct from one whose rules cannot be read.
#[cfg(any(feature = "ui", feature = "host", test))]
pub fn read_settings(
    path: &Path,
) -> std::io::Result<Option<serde_json::Map<String, serde_json::Value>>> {
    parsed(read_settings_bytes(path)?)
}

/// The bytes of what [`read_settings`] reads.
#[cfg(any(feature = "ui", feature = "host", test))]
pub fn read_settings_bytes(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    // SAFETY: geteuid has no preconditions.
    read_settings_bytes_for_user(path, unsafe { libc::geteuid() })
}

#[cfg(any(feature = "ui", feature = "host", test))]
fn parsed(
    bytes: Option<Vec<u8>>,
) -> std::io::Result<Option<serde_json::Map<String, serde_json::Value>>> {
    let Some(bytes) = bytes else {
        return Ok(None);
    };
    parse_settings(&bytes).map(Some).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "settings must be a valid JSON object",
        )
    })
}

#[cfg(any(feature = "ui", feature = "host", test))]
const MAX_SETTINGS_BYTES: u64 = 1024 * 1024;

#[cfg(any(feature = "ui", feature = "host", test))]
fn read_settings_bytes_for_user(path: &Path, uid: libc::uid_t) -> std::io::Result<Option<Vec<u8>>> {
    use std::{
        fs::OpenOptions,
        io::{Error, ErrorKind, Read},
        os::unix::fs::{MetadataExt, OpenOptionsExt},
    };

    // Follow dotfile symlinks and check the opened target. O_NONBLOCK lets us
    // reject a FIFO without waiting for a writer.
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.uid() != uid {
        return Err(Error::new(
            ErrorKind::PermissionDenied,
            "settings must be a regular file owned by this user",
        ));
    }
    let oversized = || Error::new(ErrorKind::InvalidData, "settings file exceeds 1 MiB");
    if metadata.len() > MAX_SETTINGS_BYTES {
        return Err(oversized());
    }

    let mut bytes = Vec::new();
    file.take(MAX_SETTINGS_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_SETTINGS_BYTES {
        return Err(oversized());
    }
    Ok(Some(bytes))
}

pub(super) const ADAPTER: ProviderAdapter = ProviderAdapter {
    provider: Provider::Antigravity,
    executable: "agy",
    aliases: &[],
    packaged_program: |_| false,
    label: "Antigravity",
    // A native executable, never a script an interpreter runs.
    recognizes_script: |_| false,
    // `agy acp` is the ACP server an editor drives; the rest list, configure
    // or update the installation.
    background_command: |arg| {
        matches!(
            arg,
            "acp"
                | "agent"
                | "agents"
                | "changelog"
                | "help"
                | "install"
                | "mcp"
                | "mic-serve"
                | "models"
                | "plugin"
                | "plugins"
                | "remote-control"
                | "update"
        )
    },
    // Conversations are databases, `conversations/<id>.db`, not transcripts.
    session_file_id: |_| None,
    session_root: |_, home| Some(home.join(CLI_DIRECTORY)),
    #[cfg(feature = "host")]
    session_directory: "conversations",
    // Its terminal title has no lifecycle grammar.
    activity_from_title: |_| None,
    // `agy` documents `--resume` and `-r` as aliases of `--conversation`. A
    // terminal started with either still runs one named conversation, and
    // reading the alias as an unknown option left that conversation unknown:
    // its pane could neither resume it nor hand it to a native chat.
    identity_options: &["--conversation", "--resume", "-r"],
    // What Antigravity exports to the commands a conversation runs: the
    // conversation, its language server and the token that server expects.
    session_environment: |name| {
        matches!(
            name,
            "ANTIGRAVITY_AGENT"
                | "ANTIGRAVITY_AGENTAPI_EXE"
                | "ANTIGRAVITY_CONVERSATION_ID"
                | "ANTIGRAVITY_CSRF_TOKEN"
                | "ANTIGRAVITY_LS_ADDRESS"
                | "ANTIGRAVITY_LS_VERSION"
                | "ANTIGRAVITY_PROJECT_ID"
                | "ANTIGRAVITY_SOURCE_METADATA"
                | "ANTIGRAVITY_TRAJECTORY_ID"
        )
    },
    cwd_options: &[],
    value_options: &[
        "--add-dir",
        "--agent",
        "--effort",
        HOME_OPTION,
        ACP_HOME_ALIAS,
        "--log-file",
        "--mode",
        "--model",
        "--project",
        "--settings",
    ],
    new_conversation_options: &[],
    switches: &["--dangerously-skip-permissions", "--sandbox"],
    resume_flag: "--conversation",
    resume_precedes_options: false,
    // `--conversation` requires an ID.
    resume_picker: false,
    latest_selectors: &["--continue", "-c"],
    native_chat: true,
    keeps_history_by_session_id: false,
    permission_modes: &["default", "acceptEdits", "auto", "plan"],
    permission_mode_aliases: &[],
    permission_sandboxes: &[],
    approves_through_questions: false,
    acp: Some(super::Acp {
        acp_program: None,
        // Telemetry stays off for cagents' ACP sessions.
        acp_args: &["acp", "--disable-telemetry"],
        mode_option: "--mode",
        unassured_modes: &[],
        mode_switches: &[],
        mode_fallback_option: None,
        effort_option: "--effort",
        modes: MODES,
        // `--mode` takes only the other three.
        default_mode: Some("default"),
        names_default_mode: false,
    }),
    chat_title: "Antigravity chat",
    family_label: "Antigravity",
    search_aliases: &["antigravity", "agy", "gemini", "google"],
    login_args: Some(&["acp", "--login", "--disable-telemetry"]),
    device_login_args: None,
    home_variable: None,
    preserved_env_prefixes: &["ANTIGRAVITY", "GEMINI", "GOOGLE_", "GCLOUD"],
    ambient_root_env_vars: &["HOME"],
    #[cfg(feature = "host")]
    forwards_to_native_child: false,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn isolated_homes_require_a_supported_cli() {
        for version in ["1.5.21", "1.5.22-rc.1", "dev"] {
            assert!(!supports_account_home(version));
        }
        for version in ["1.5.22", "v1.6.4"] {
            assert!(supports_account_home(version));
        }
        assert!(rejects_home_option(
            "flags provided but not defined: --gemini_dir"
        ));
        assert!(!rejects_home_option("Authentication required"));
    }

    #[test]
    fn a_sandbox_turned_off_is_not_one() {
        let sandboxed = |arguments: &[&str]| {
            let arguments: Vec<String> = arguments.iter().map(|&a| a.to_owned()).collect();
            names_sandbox(&arguments)
        };
        for value in ["0", "f", "F", "false", "FALSE", "False"] {
            let off = format!("--sandbox={value}");
            assert!(!sandboxed(&[&off]), "{off}");
            assert!(!sandboxed(&["--sandbox", &off]), "{off}");
            assert!(sandboxed(&[&off, "--sandbox"]), "{off}");
        }
        assert!(sandboxed(&["--sandbox"]));
        assert!(sandboxed(&["--sandbox=true"]));
        assert!(!sandboxed(&[]));
    }

    #[test]
    fn the_bypass_switch_is_found_with_a_value_too() {
        let mut arguments = [
            "--dangerously-skip-permissions=true",
            "--dangerously-skip-permissions=false",
            "--model",
            "--dangerously-skip-permissions",
            "--dangerously-skip-permissions",
            "--dangerously-skip-permissions=1",
            "--",
            "--dangerously-skip-permissions=true",
        ]
        .map(String::from)
        .to_vec();
        assert_eq!(
            bypass_options(&arguments).collect::<Vec<_>>(),
            [0..1, 4..5, 5..6]
        );
        remove_bypass_options(&mut arguments);
        assert_eq!(
            arguments,
            [
                "--dangerously-skip-permissions=false",
                "--model",
                "--dangerously-skip-permissions",
                "--",
                "--dangerously-skip-permissions=true",
            ]
        );
    }

    #[test]
    fn an_account_home_is_argv_and_never_a_positional_operand() {
        let args = |parts: &[&str]| {
            parts
                .iter()
                .map(|part| (*part).to_owned())
                .collect::<Vec<_>>()
        };
        let mut arguments = args(&[
            "--model",
            "--gemini_dir",
            "--gemini-dir=/account/home",
            "--",
            "--gemini_dir=/prompt",
        ]);
        assert_eq!(
            selected_home(&arguments),
            Ok(Some(Path::new("/account/home")))
        );
        bind_home(&mut arguments, Some(Path::new("/second home"))).unwrap();
        assert_eq!(
            arguments,
            [
                "--gemini_dir",
                "/second home",
                "--model",
                "--gemini_dir",
                "--",
                "--gemini_dir=/prompt",
            ]
        );
        bind_home(&mut arguments, None).unwrap();
        assert_eq!(selected_home(&arguments), Ok(None));
        assert_eq!(
            arguments,
            ["--model", "--gemini_dir", "--", "--gemini_dir=/prompt"]
        );

        for mut arguments in [
            args(&["--gemini_dir"]),
            args(&["--gemini-dir=relative"]),
            args(&["--gemini_dir", ""]),
        ] {
            assert!(selected_home(&arguments).is_err(), "{arguments:?}");
            let original = arguments.clone();
            assert!(bind_home(&mut arguments, None).is_err());
            assert_eq!(arguments, original);
        }
    }

    #[test]
    fn saved_conversations_resolve_the_selected_home_without_changing_home() {
        let mut launch = crate::model::LaunchRecipe {
            program: "agy".into(),
            working_directory: "/work".into(),
            arguments: vec![],
            environment: [("HOME".into(), "/user".into())].into(),
            unset_environment: Default::default(),
        };
        let provider = Provider::Antigravity;
        assert_eq!(
            provider.session_root(&launch).unwrap(),
            Path::new("/user/.gemini/antigravity-cli"),
        );
        let managed = crate::account::Account::managed(
            provider,
            uuid::Uuid::new_v4(),
            "/account/home".into(),
        );
        managed.bind_home(&mut launch).unwrap();
        assert_eq!(
            provider.session_root(&launch).unwrap(),
            Path::new("/account/home/antigravity-cli"),
        );
        assert_eq!(launch.environment["HOME"], "/user");
        crate::account::Account::system(provider)
            .bind_home(&mut launch)
            .unwrap();
        assert!(launch.arguments.is_empty());
        assert_eq!(
            provider.session_root(&launch).unwrap(),
            Path::new("/user/.gemini/antigravity-cli"),
        );
    }

    #[test]
    fn only_an_antigravity_from_before_file_storage_keeps_its_sign_in_in_the_keyring() {
        for version in ["1.5.15", "1.5.17", "v1.4.99", "0.9.0"] {
            assert!(keyring_version(Some(version)).is_some(), "{version}");
        }
        for version in ["1.5.18", "1.5.18-rc1", "1.6.0", "2.0.0", " 1.10.1 "] {
            assert!(!keyring_version(Some(version)).is_some(), "{version}");
        }
        // What cannot be read is taken for a current Antigravity.
        for version in [None, Some(""), Some("dev"), Some("1.5")] {
            assert!(!keyring_version(version).is_some(), "{version:?}");
        }
    }

    #[test]
    fn the_advice_names_the_keyring_only_where_it_still_holds_the_sign_in() {
        let old = sign_in_advice(Some("1.5.15"));
        assert!(old.contains(KEYRING_SIGN_IN), "{old}");
        assert!(old.contains("Antigravity 1.5.15 "), "{old}");
        assert!(old.contains("agy update"), "{old}");
        assert_eq!(chat_sign_in_advice(Some("1.5.15")), old);
        // Only the numbers it parsed are shown, whatever else it sent.
        let sent = sign_in_advice(Some("v1.5.15\u{1b}[31m-build with a very long tail"));
        assert!(sent.contains("Antigravity 1.5.15 keeps"), "{sent}");
        assert!(!sent.contains('\u{1b}') && !sent.contains("tail"), "{sent}");
        for version in [Some("1.5.18"), None] {
            let current = sign_in_advice(version);
            assert!(!current.contains(KEYRING_SIGN_IN), "{current}");
            assert!(current.contains("Sign in from cagents"), "{current}");
            let chat = chat_sign_in_advice(version);
            assert!(chat.starts_with("sign in to Antigravity from cagents, then try again."));
            assert!(chat.contains("not the desktop keyring"), "{chat}");
        }
    }

    #[test]
    fn permission_rules_count_in_whatever_case_their_names_are() {
        use crate::agent_execution::permission::Restriction;
        for (rules, counted) in [
            (r#"{"deny":["command(rm)"]}"#, true),
            (r#"{"Deny":["command(rm)"]}"#, true),
            (r#"{"ASK":["command(rm)"]}"#, true),
            (r#"{"deny":[],"Deny":["command(rm)"]}"#, true),
            (r#"{"Deny":[],"Allow":["command(rm)"]}"#, false),
            ("null", false),
        ] {
            let settings = format!(r#"{{"permissions":{rules}}}"#);
            let settings = serde_json::from_str(&settings).unwrap();
            let expected: &[_] = if counted {
                &[Restriction::PermissionRules]
            } else {
                &[]
            };
            assert_eq!(restrictions(&[], &settings, false), expected, "{rules}");
        }
    }

    #[test]
    fn only_always_proceed_is_taken_to_ask_nothing() {
        let setting =
            |value: &str| tool_permission(format!(r#"{{"toolPermission":"{value}"}}"#).as_bytes());
        // Every value the CLI reference documents, and what each grants.
        for (value, permission, proceeds) in [
            ("request-review", ToolPermission::RequestReview, false),
            ("strict", ToolPermission::Strict, false),
            (
                "proceed-in-sandbox",
                ToolPermission::ProceedInSandbox,
                false,
            ),
            ("always-proceed", ToolPermission::AlwaysProceed, true),
        ] {
            assert_eq!(setting(value), Some(permission), "{value}");
            assert_eq!(permission.proceeds_without_asking(), proceeds, "{value}");
        }
        // Left unsaid, it is the default, which asks.
        for settings in [&b"{}"[..], br#"{"agentMode":"auto","model":"x"}"#] {
            assert_eq!(
                tool_permission(settings),
                Some(ToolPermission::RequestReview)
            );
        }
        // Whatever cannot be read or is not a documented value is unknown.
        for settings in [
            &br#"{"toolPermission":"always_proceed"}"#[..],
            br#"{"toolPermission":"ALWAYS-PROCEED"}"#,
            br#"{"toolPermission":true}"#,
            br#"{"toolPermission":null}"#,
            br#"["always-proceed"]"#,
            br#"{"toolPermission":"always-proceed""#,
            b"",
            &[0xff, 0xfe],
        ] {
            assert_eq!(tool_permission(settings), None, "{settings:?}");
        }
        // A byte order mark, as Windows editors save, is tolerated by the CLI.
        assert_eq!(
            tool_permission("\u{feff}{\"toolPermission\":\"always-proceed\"}".as_bytes()),
            Some(ToolPermission::AlwaysProceed)
        );
    }

    #[test]
    fn settings_that_are_missing_or_unreadable_ask() {
        let home = tempfile::tempdir().unwrap();
        let path = settings_path(None, home.path());
        assert!(path.ends_with(".gemini/antigravity-cli/settings.json"));
        assert!(!settings_proceed_without_asking(&path), "missing");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        // A directory where the file belongs cannot be read.
        std::fs::create_dir(&path).unwrap();
        assert!(!settings_proceed_without_asking(&path), "unreadable");
        std::fs::remove_dir(&path).unwrap();
        std::fs::write(&path, r#"{"toolPermission":"always-proceed"}"#).unwrap();
        assert!(settings_proceed_without_asking(&path));
        std::fs::write(&path, r#"{"toolPermission":"strict"}"#).unwrap();
        assert!(!settings_proceed_without_asking(&path));
    }

    #[test]
    fn settings_follow_symlinks_to_owned_regular_files_only() {
        use std::os::unix::fs::{MetadataExt, symlink};

        let home = tempfile::tempdir().unwrap();
        let target = home.path().join("dotfile.json");
        let link = home.path().join("settings.json");
        std::fs::write(&target, br#"{"toolPermission":"always-proceed"}"#).unwrap();
        symlink(&target, &link).unwrap();
        assert!(settings_proceed_without_asking(&link));
        let uid = std::fs::metadata(&target).unwrap().uid();
        assert_eq!(
            read_settings_bytes_for_user(&link, uid.wrapping_add(1))
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::PermissionDenied,
        );

        let fifo = home.path().join("fifo");
        let fifo_path = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: The path is a valid C string pointing inside the test directory.
        assert_eq!(unsafe { libc::mkfifo(fifo_path.as_ptr(), 0o600) }, 0);
        std::fs::remove_file(&link).unwrap();
        symlink(&fifo, &link).unwrap();
        assert!(!settings_proceed_without_asking(&link));
    }

    #[test]
    fn settings_above_the_byte_limit_ask() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("settings.json");
        let mut settings = br#"{"toolPermission":"always-proceed"}"#.to_vec();
        settings.resize(MAX_SETTINGS_BYTES as usize, b' ');
        std::fs::write(&path, &settings).unwrap();
        assert!(settings_proceed_without_asking(&path));
        settings.push(b' ');
        std::fs::write(&path, &settings).unwrap();
        assert!(!settings_proceed_without_asking(&path));
    }

    /// Made-up sign-ins, shaped as `agy` 1.6.7 writes one.
    #[cfg(any(feature = "ui", feature = "host"))]
    #[test]
    fn a_sign_in_file_gives_its_address_and_nothing_else() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let path = oauth_token(home.path());
        assert_eq!(sign_in_address(home.path()), SignInAddress::Unread);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let reads = |contents: &str| {
            std::fs::write(&path, contents).unwrap();
            let address = sign_in_address(home.path());
            assert_eq!(std::fs::read(&path).unwrap(), contents.as_bytes());
            address
        };
        let whole = r#"{"auth_method":"made-up","id_token_email":"me@example.test","token":{"access_token":"made-up","expiry":"made-up"}}"#;
        let given = || SignInAddress::Given("me@example.test".into());
        assert_eq!(reads(whole), given());
        // Reading it changes neither its contents nor its mode.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(sign_in_address(home.path()), given());
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644);

        // Wherever `agy` has got to in writing it, no part is taken.
        for cut in 0..whole.len() {
            assert_eq!(reads(&whole[..cut]), SignInAddress::Unread, "{cut}");
        }
        assert_eq!(reads("not JSON"), SignInAddress::Unread);
        // An older `agy`'s sign-in, or a field that names nobody.
        for contents in [
            r#"{"auth_method":"made-up","token":{"access_token":"made-up"}}"#,
            r#"{"id_token_email":null}"#,
            r#"{"id_token_email":""}"#,
            r#"{"id_token_email":"  "}"#,
            r#"{"id_token_email":7}"#,
            r#"{"id_token_email":"nobody"}"#,
            r#"{"id_token_email":"@example.test"}"#,
            r#"{"id_token_email":"me@example.test\nand more"}"#,
            r#""me@example.test""#,
        ] {
            assert_eq!(reads(contents), SignInAddress::NotGiven, "{contents}");
        }
        let long = format!(r#"{{"id_token_email":"{}@example.test"}}"#, "m".repeat(254));
        assert_eq!(reads(&long), SignInAddress::NotGiven);
        let padded = format!("{whole}{}", " ".repeat(MAX_SIGN_IN_BYTES as usize));
        assert_eq!(reads(&padded), SignInAddress::Unread);

        // A link in its place is not followed, and nothing else is waited on.
        let elsewhere = home.path().join("elsewhere");
        std::fs::write(&elsewhere, whole).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &path).unwrap();
        assert_eq!(sign_in_address(home.path()), SignInAddress::Unread);
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert_eq!(sign_in_address(home.path()), SignInAddress::Unread);
    }

    #[test]
    fn settings_parse_errors_do_not_reveal_file_contents() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("settings.json");
        std::fs::write(&path, br#""private fixture value""#).unwrap();
        let error = read_settings(&path).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(error.to_string(), "settings must be a valid JSON object");
    }
}
