//! Provider accounts and the usage limits each one is working against.
//!
//! An account is a provider plus the home directory its CLI keeps its login
//! in. Ordinary account metadata comes from that CLI: its identity
//! from `claude auth status` or Codex's `account/read`, and its limits from
//! Claude's `get_usage` control request or Codex's `account/rateLimits/read`.
//! Omp keeps several logins of its own and picks between them itself; its
//! accounts, and their limits, come from the usage record it keeps.
//! The reset transport is a narrow exception for Claude's private reset API:
//! it reads the stored subscription bearer in memory and never copies or
//! refreshes it. Login remains owned by the provider CLI. The account model
//! contains only non-secret metadata.
//!
//! The model is shared by every lane. The parsers are pure functions over the
//! JSON a CLI printed, so they are fixture-tested here. A running native chat
//! forwards the account frames its CLI already streams as a [`LiveReport`],
//! which spares a probe while the conversation is busy. Probing a CLI is the
//! interface's job and lives in [`probe`].

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::agent::Provider;
use crate::chat::local_time;

pub use cagents_repository::timestamp::parse_rfc3339;

#[cfg(any(feature = "ui", feature = "host"))]
pub mod cache;
pub mod capacity;
pub mod claude;
pub mod claude_settings;
pub mod codex;
pub mod codex_settings;
#[cfg(any(feature = "ui", test))]
pub mod folder;
pub mod forecasts;
pub mod history;
pub mod home;
pub mod info;
#[cfg(any(feature = "ui", feature = "host"))]
pub mod install;
pub mod login;
pub mod login_activity;
pub mod login_history;
pub mod name_order;
pub mod observations;
pub mod omp;
pub mod preferences;
pub mod resets;
pub use resets::{ResetKind, ResetScope, UsageReset};
#[cfg(any(feature = "ui", feature = "host"))]
pub mod probe;
pub mod provider_install;
pub mod reference;
pub mod registry;
pub mod remote;
pub mod routing;
pub mod schedule;
#[cfg(feature = "host")]
pub mod scope;
#[cfg(any(feature = "ui", feature = "host"))]
pub mod shell_route;
pub mod workload;

/// A used fraction past which an account is reported as approaching its
/// limit. It is the same point past which the shell draws a budget in its
/// warning tone, so a status and a ring cannot disagree.
pub const WARNING_FRACTION: f32 = 0.75;

/// A used fraction past which a budget is next to its end (the same point
/// as the shell's critical threshold). A shorter rolling window warns only
/// past this point, because it refills within hours.
pub const CRITICAL_FRACTION: f32 = 0.9;

/// The most of a window a provider is believed about. A window can run past
/// its limit - Claude reports overage above one - but a figure beyond this
/// is noise, and clamping it keeps it finite once narrowed to `f32`.
const MAX_FRACTION: f64 = 10.0;

/// A used fraction read from a provider, which the parsers have already
/// checked is finite, clamped to what a window can plausibly report.
fn fraction(value: f64) -> f32 {
    value.clamp(0.0, MAX_FRACTION) as f32
}

/// Where an account's CLI keeps its login.
///
/// The system default is whatever the CLI would use on its own - the
/// `CLAUDE_CONFIG_DIR` or `CODEX_HOME` cagents itself was started with, and
/// otherwise the CLI's documented default under the user's home - except a
/// home cagents selected for the launch cagents was started from, which is
/// that account's and never the system's (see [`inherited_selections`]). It
/// is never moved or rewritten. A managed home is a directory cagents created for a
/// further login of the same provider. The CLI selects it through its own
/// home variable or option.
///
/// A managed home is named by the key cagents gave it, and its path is kept
/// beside the key only so nothing has to recompute it: the key alone decides
/// the account's identity, so the same account keeps its name however the
/// data directory is spelled.
///
/// A brokered account is one a CLI keeps among several of its own and picks
/// between itself, as Omp does: cagents has no home to point it at, only the
/// record the CLI keeps of each account's usage. It is named by the service
/// the login is for and the key the CLI files it under.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum AccountHome {
    System,
    /// A selected daemon's system login, resolved on that host.
    SystemAt {
        path: PathBuf,
    },
    Managed {
        key: uuid::Uuid,
        path: PathBuf,
    },
    /// A provider home the reader linked from elsewhere. cagents never owns
    /// or removes its files.
    Linked {
        key: uuid::Uuid,
        path: PathBuf,
    },
    Brokered {
        service: String,
        key: String,
    },
}

/// One provider login, identified by the home its CLI keeps it in.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Account {
    pub provider: Provider,
    pub home: AccountHome,
}

/// The stable name of an account inside one cagents installation.
///
/// Derived from the provider and the home rather than from anything the
/// provider reports, because an account has to be nameable before its first
/// successful probe - that is exactly when it needs a "Sign in" chip.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct AccountId(String);

impl AccountId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::str::FromStr for AccountId {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let Some((provider, key)) = value.split_once('/') else {
            return Err("Use a provider/account ID, such as claude/system".into());
        };
        let brokered = provider == "omp"
            && key.split_once('/').is_some_and(|(service, digest)| {
                !service.is_empty()
                    && service.as_bytes()[0].is_ascii_alphanumeric()
                    && service.len() <= 128
                    && service.bytes().all(|byte| {
                        byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')
                    })
                    && digest.len() == 16
                    && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
            });
        if !Provider::ALL
            .iter()
            .any(|candidate| candidate.executable() == provider)
            || !(key == "system" || uuid::Uuid::parse_str(key).is_ok() || brokered)
        {
            return Err("Use a provider followed by /system or a registered account UUID".into());
        }
        Ok(Self(value.into()))
    }
}

impl std::fmt::Display for AccountId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// A short, stable stand-in for a brokered account's key in its id and lock
/// name. The key is the broker's own filing name and often spells out the
/// login's address, which an id - read in logs and tests - has no need of.
fn brokered_digest(service: &str, key: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::new()
        .chain_update(service.as_bytes())
        .chain_update([0])
        .chain_update(key.as_bytes())
        .finalize();
    crate::digest::hex(&digest[..8])
}

/// Validate an existing-home operand without interpreting it on this device.
/// CLI callers retain the original spelling; native fields may trim it first.
pub(crate) fn validate_linked_home_operand(value: &str) -> Result<(), String> {
    // The destination's established linker trims text-field input. Refuse an
    // ambiguous CLI operand rather than silently selecting a different home.
    if value.trim() != value {
        return Err("Use an account home without leading or trailing whitespace".into());
    }
    if value
        .strip_prefix("~/")
        .is_some_and(|relative| Path::new(relative).is_absolute())
    {
        return Err("Use one slash after ~ so the account home stays relative to the selected device's home".into());
    }
    if value.contains('\0') || !(Path::new(value).is_absolute() || value.starts_with("~/")) {
        return Err(
            "Use an absolute account home on the selected device, or one starting with ~/".into(),
        );
    }
    Ok(())
}

/// Expand only on the device that owns the account registry. An absolute
/// remainder after ~/ would replace HOME during Path::join, so reject it first.
#[cfg(any(feature = "ui", feature = "host", test))]
pub fn expand_linked_home(value: &str, home: Option<&std::ffi::OsStr>) -> Result<PathBuf, String> {
    validate_linked_home_operand(value)?;
    let path = if let Some(relative) = value.strip_prefix("~/") {
        PathBuf::from(home.ok_or("HOME is unavailable")?).join(relative)
    } else {
        PathBuf::from(value)
    };
    if !path.is_absolute() {
        return Err("Use an absolute account home on the selected device".into());
    }
    Ok(path)
}

/// Where Muse keeps its login: `$XDG_CONFIG_HOME/muse`, by the base
/// directory spec, which ignores a relative value.
fn muse_config(environment: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    environment("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|config| config.is_absolute())
        .or_else(|| {
            environment("HOME")
                .filter(|home| !home.is_empty())
                .map(|home| Path::new(&home).join(".config"))
        })
        .map(|config| config.join("muse"))
}

/// Where OpenCode keeps its data and sign-in state: `$XDG_DATA_HOME/opencode`,
/// by the base directory spec, which ignores a relative value.
fn opencode_data(environment: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    environment("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|data| data.is_absolute())
        .or_else(|| {
            environment("HOME")
                .filter(|home| !home.is_empty())
                .map(|home| Path::new(&home).join(".local/share"))
        })
        .map(|data| data.join("opencode"))
}

/// Where Mistral Vibe keeps its configuration and sign-in tokens:
/// `$VIBE_HOME`, or `~/.vibe`. An API key is in the desktop keyring instead.
fn vibe_home(environment: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let set = |name| environment(name).filter(|value| !value.is_empty());
    set(crate::agent::vibe::HOME_VARIABLE)
        .map(PathBuf::from)
        .or_else(|| Some(Path::new(&set("HOME")?).join(".vibe")))
}

/// Where a provider keeps its sign-in, by the environment it runs in.
type SignInHome = fn(&dyn Fn(&str) -> Option<String>) -> Option<PathBuf>;

/// Where a provider whose conversations all run on its system sign-in keeps
/// it. None for one that has accounts of their own homes, or brokered ones.
fn only_home(provider: Provider) -> Option<SignInHome> {
    match provider {
        Provider::Muse => Some(muse_config),
        Provider::OpenCode => Some(opencode_data),
        Provider::Vibe => Some(vibe_home),
        Provider::Claude | Provider::Codex | Provider::Antigravity | Provider::Omp => None,
    }
}

/// The environment variable a provider's CLI reads its home from.
pub fn home_variable(provider: Provider) -> Option<&'static str> {
    provider.home_variable()
}

/// Whether a provider reports its accounts' usage limits. One that does not
/// has limits all the same; cagents just cannot show them.
pub fn reports_usage_limits(provider: Provider) -> bool {
    !matches!(provider, Provider::OpenCode | Provider::Vibe)
}

/// Why Muse's answer has no limits to show: its own hint is that its server can
/// leave them out until the login's first use in a window.
pub const MUSE_LIMITS_NOT_REPORTED_YET: &str = "Muse hasn't said how much is used. It can leave that out until you first use it in a new window.";

/// Whether what a provider's accounts last reported, `snapshots`, says how
/// much is left, or that nothing limits them. Muse leaves its limits out until
/// a login is first used in a window, and for one without an allowance, so an
/// answer of its without any is neither.
pub fn shows_usage_limits<'a>(
    provider: Provider,
    snapshots: impl IntoIterator<Item = &'a UsageSnapshot>,
) -> bool {
    reports_usage_limits(provider)
        && (provider != Provider::Muse
            || snapshots
                .into_iter()
                .any(|snapshot| !snapshot.windows.is_empty()))
}

/// Whether every signed-in account of a provider that reports its limits
/// has some, so an answer without any means they could not be read rather
/// than that there are none. Antigravity gives each pool of its models an
/// allowance; a Claude or Codex login can have none to report.
pub fn limits_expected(provider: Provider) -> bool {
    provider == Provider::Antigravity
}

/// The pool of models an Antigravity window's allowance belongs to, such as
/// "Gemini Models": its label is the pool's name, then the window's.
pub fn model_pool(window: &UsageWindow) -> Option<&str> {
    window
        .key
        .starts_with("agy:")
        .then(|| window.label.rsplit_once(" · ").map(|(pool, _)| pool))
        .flatten()
}

/// `window`'s own name within its model pool, such as "5-hour", or its
/// whole label for a window that belongs to no pool. Unifies Claude's
/// "Session" with "5-hour" for display without changing stored labels.
pub fn window_name(window: &UsageWindow) -> &str {
    if window.kind == WindowKind::Session {
        return "5-hour";
    }
    model_pool(window)
        .and_then(|pool| window.label.strip_prefix(pool))
        .and_then(|rest| rest.strip_prefix(" · "))
        .unwrap_or(&window.label)
}

/// How `window` is named wherever people read its full label (details,
/// tooltips, and CLI `account info`): unifying Claude's "Session" with
/// "5-hour" while leaving stored `UsageWindow::label`, JSON, and phone
/// payloads untouched.
pub fn display_window_label(window: &UsageWindow) -> std::borrow::Cow<'_, str> {
    if window.kind == WindowKind::Session {
        match model_pool(window) {
            Some(pool) => std::borrow::Cow::Owned(format!("{pool} · 5-hour")),
            None => std::borrow::Cow::Borrowed("5-hour"),
        }
    } else {
        std::borrow::Cow::Borrowed(&window.label)
    }
}

/// Explanatory tooltip note where a Claude 5-hour limit is shown, since
/// Claude's own UI calls it the session limit.
pub fn claude_session_note(provider: Provider, window: &UsageWindow) -> Option<&'static str> {
    (provider == Provider::Claude && window.kind == WindowKind::Session)
        .then_some("Claude calls this the session limit.")
}

/// Which Antigravity model pool `window` belongs to, if any.
fn antigravity_pool(window: &UsageWindow) -> Option<routing::AntigravityPool> {
    if window.kind != WindowKind::Scoped {
        return None;
    }
    if let Some((_, bucket)) = routing::AntigravityPool::bucket(window) {
        if bucket.starts_with("gemini-") {
            return Some(routing::AntigravityPool::Gemini);
        }
        if bucket.starts_with("3p-") {
            return Some(routing::AntigravityPool::ClaudeAndGpt);
        }
    }
    model_pool(window).map(|pool| {
        if pool
            .as_bytes()
            .get(..6)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"gemini"))
        {
            routing::AntigravityPool::Gemini
        } else {
            routing::AntigravityPool::ClaudeAndGpt
        }
    })
}

/// Whether `window` is a special allowance rather than the account's main
/// models: for Claude, Codex and Omp, any scoped model/surface allowance; for
/// Antigravity, any pool other than its main Gemini pool (such as the
/// third-party `3p-…` pool, "Claude and GPT models").
pub fn is_special_allowance(window: &UsageWindow) -> bool {
    window.kind == WindowKind::Scoped
        && antigravity_pool(window) != Some(routing::AntigravityPool::Gemini)
}

/// How a summary row or bar names `window`: the account's main pool needs no
/// pool prefix ("Weekly", "5-hour"), while a special allowance keeps its full
/// label ("Claude and GPT models · Weekly", "Weekly · Fable").
pub fn summary_label(window: &UsageWindow) -> &str {
    if is_special_allowance(window) {
        &window.label
    } else {
        window_name(window)
    }
}

/// Which pool of an account a summary targets: the account's main models, or
/// Antigravity's third-party pool for a chat or agent running on a Claude or
/// GPT model through Antigravity.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AllowanceFocus {
    #[default]
    Main,
    AntigravityThirdParty,
}

impl AllowanceFocus {
    pub fn for_model(provider: Provider, model: Option<&str>) -> Self {
        if provider == Provider::Antigravity
            && matches!(
                model.and_then(routing::AntigravityPool::for_model),
                Some(routing::AntigravityPool::ClaudeAndGpt)
            )
        {
            Self::AntigravityThirdParty
        } else {
            Self::Main
        }
    }
}

/// How urgent the shorter limit beside a leading week is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShorterState {
    Calm,
    /// Past [`CRITICAL_FRACTION`]: warn and say when it resets.
    Critical,
    /// Used up while ordinary usage isn't explicitly allowed: work stops now.
    Out,
}

/// The single summary rule shared by every surface (pop-up, status bar, chat
/// footer, account pickers, table, CLI and phone): the ring/leading window,
/// the shorter limit on the same models, whether the target allowance has
/// refilled, what window the account waits on while limited, and whether the
/// account needs attention.
#[derive(Clone, Copy, Debug)]
pub struct UsageSummary<'a> {
    pub standing: UsageStatus,
    pub lead: Option<&'a UsageWindow>,
    pub shorter: Option<(&'a UsageWindow, ShorterState)>,
    pub waiting: Option<&'a UsageWindow>,
    pub refilled: bool,
    pub limited_beyond: bool,
    /// Whether the account belongs in "Running low" / needs attention: its
    /// main leading window is past [`WARNING_FRACTION`], the provider refuses
    /// work beyond what the meters explain, the provider warns without any
    /// window explaining it, or it needs signing in. Never because a shorter
    /// limit or special allowance ran out.
    pub needs_attention: bool,
}

impl UsageSummary<'_> {
    /// Whether the shorter limit warns (past [`CRITICAL_FRACTION`] or used up).
    pub fn shorter_warns(&self) -> bool {
        matches!(
            self.shorter,
            Some((_, ShorterState::Critical | ShorterState::Out))
        )
    }

    /// Whether work on the target models has stopped right now.
    pub fn is_exhausted(&self) -> bool {
        self.limited_beyond
            || self.lead.is_some_and(|window| window.used >= 1.0)
            || matches!(self.shorter, Some((_, ShorterState::Out)))
    }
}

/// Documented process credentials and provider selectors that outrank a CLI's
/// stored login. Keep this list explicit: cloud credentials may still be needed
/// by the agent's tools, and account-local configuration remains user-owned.
/// See docs/user-guide.md, "Account credential isolation", for provider sources.
pub fn credential_overrides(provider: Provider) -> &'static [&'static str] {
    match provider {
        Provider::Claude => &[
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "CLAUDE_CODE_OAUTH_REFRESH_TOKEN",
            "CLAUDE_CODE_OAUTH_SCOPES",
            "CLAUDE_CODE_USE_ANTHROPIC_AWS",
            "CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD",
            "CLAUDE_CODE_USE_BEDROCK",
            "CLAUDE_CODE_USE_MANTLE",
            "CLAUDE_CODE_USE_VERTEX",
            "CLAUDE_CODE_USE_FOUNDRY",
            "ANTHROPIC_PROFILE",
            "ANTHROPIC_FEDERATION_RULE_ID",
            "ANTHROPIC_ORGANIZATION_ID",
        ],
        Provider::Codex => &[
            "OPENAI_API_KEY",
            "CODEX_API_KEY",
            "CODEX_ACCESS_TOKEN",
            "OPENAI_FEDERATION_RULE_ID",
            "OPENAI_IDENTITY_TOKEN_FILE",
            "OPENAI_WORKLOAD_IDENTITY_CONTEXT",
        ],
        Provider::Antigravity => &[
            "GEMINI_API_KEY",
            "GOOGLE_API_KEY",
            "GOOGLE_APPLICATION_CREDENTIALS",
            "GOOGLE_CLOUD_PROJECT",
            "GOOGLE_CLOUD_LOCATION",
        ],
        Provider::Omp | Provider::Muse | Provider::OpenCode | Provider::Vibe => &[],
    }
}

/// What every process cagents starts sets so that the provider keeps its
/// sign-in where an unattended daemon can read it: a file in the account's
/// home, readable only by its owner. These outrank whatever a launch recipe,
/// the daemon or a terminal's shell would set, since a recipe saved before
/// cagents set them, or the reader's own configuration, would otherwise
/// decide where the sign-in is looked for.
///
/// Antigravity otherwise keeps its sign-in in the desktop keyring, which
/// stays locked until someone logs in graphically, so every conversation a
/// daemon resumed after a headless boot found itself signed out. With
/// `AGY_CLI_FORCE_FILE_TOKEN_STORAGE` set (Antigravity 1.5.18 and later), it
/// keeps the sign-in in `~/.gemini/antigravity-cli/antigravity-oauth-token`
/// instead, as Claude Code and Codex keep theirs in files in their homes.
/// See docs/account-configuration.md, "Antigravity's sign-in".
pub fn credential_storage(provider: Provider) -> &'static [(&'static str, &'static str)] {
    match provider {
        Provider::Antigravity => &[(
            crate::agent::antigravity::FILE_TOKEN_STORAGE,
            crate::agent::antigravity::FILE_TOKEN_STORAGE_ON,
        )],
        Provider::Claude
        | Provider::Codex
        | Provider::Omp
        | Provider::Muse
        | Provider::OpenCode
        | Provider::Vibe => &[],
    }
}

/// Every provider's [`credential_storage`], for a process that may start any
/// of them, such as a terminal's shell.
pub fn all_credential_storage() -> impl Iterator<Item = (&'static str, &'static str)> {
    Provider::ALL
        .into_iter()
        .flat_map(|provider| credential_storage(provider).iter().copied())
}

/// Sets `provider`'s [`credential_storage`] in a process's environment,
/// replacing any value it had and any removal of it.
pub fn pin_credential_storage(
    provider: Provider,
    environment: &mut std::collections::BTreeMap<String, String>,
    unset_environment: &mut std::collections::BTreeSet<String>,
) {
    for (name, value) in credential_storage(provider) {
        unset_environment.remove(*name);
        environment.insert((*name).to_owned(), (*value).to_owned());
    }
}

/// Whether two environments a process was or would be started with run it
/// with the same settings, telling apart neither [`credential_storage`] nor
/// the graphical session's variables.
///
/// Every process cagents starts has its provider's credential storage pinned,
/// and a terminal every provider's, so one a daemon started before cagents
/// pinned them resumes the same as one started since. The display, desktop
/// and agent variables ([`crate::instance::GRAPHICAL_SESSION_VARIABLES`])
/// belong to the login a process runs in, not to its account or
/// configuration: a successor takes the login current when it starts.
pub fn same_execution_settings(
    left: &std::collections::BTreeMap<String, String>,
    right: &std::collections::BTreeMap<String, String>,
) -> bool {
    let settings = |environment: &std::collections::BTreeMap<String, String>| {
        let mut environment = environment.clone();
        environment.retain(|name, _| !crate::instance::is_session_runtime_variable(name));
        for (name, value) in all_credential_storage() {
            environment.insert(name.to_owned(), value.to_owned());
        }
        environment
    };
    settings(left) == settings(right)
}

/// Recognize only the canonical home namespace owned by this installation.
/// Merely pointing a system account at an arbitrary directory is not isolation.
pub fn managed_home_identity(root: &Path, path: &Path) -> Option<(Provider, uuid::Uuid)> {
    let mut components = path.strip_prefix(root).ok()?.components();
    let provider = components.next()?.as_os_str().to_str()?;
    let provider = Account::PROVIDERS
        .into_iter()
        .find(|candidate| candidate.executable() == provider)?;
    let key = uuid::Uuid::parse_str(components.next()?.as_os_str().to_str()?).ok()?;
    (components.next().is_none()
        && root
            .join(provider.executable())
            .join(key.hyphenated().to_string())
            == path)
        .then_some((provider, key))
}

/// Whether `path` has the shape of a home a cagents installation manages:
/// `<data dir>/accounts/<provider>/<uuid>`. Every installation - a development
/// instance included - uses that shape, so a path that has it is an account
/// cagents selected, never the provider's own default.
pub fn is_account_namespace(provider: Provider, path: &Path) -> bool {
    let mut components = path.components().rev();
    let mut name = || {
        components
            .next()
            .and_then(|component| component.as_os_str().to_str())
    };
    name().is_some_and(|key| uuid::Uuid::parse_str(key).is_ok())
        && name() == Some(provider.executable())
        && name() == Some("accounts")
}

/// Carried by every terminal and conversation cagents starts on a managed or
/// linked account: the provider homes it selected, as `VARIABLE=path` lines.
/// A home the reader's own environment chose - the system account's - is
/// never listed, so it survives into a cagents process started from there.
pub const SELECTION_MARKER: &str = "CAGENTS_ACCOUNT_HOMES";

/// Carried by every terminal and conversation cagents starts on the system
/// Claude login with a `CLAUDE_CONFIG_DIR` the reader started cagents with -
/// the one the daemon that starts it was started with - as a
/// `CLAUDE_CONFIG_DIR=path` line. It tells a cagents process started
/// there that the home is the reader's own choice, which a launch by earlier
/// cagents, exporting Claude's default for every system launch, could not
/// (see [`inherited_selections`]).
pub const SYSTEM_HOME_MARKER: &str = "CAGENTS_SYSTEM_HOMES";

/// The value of [`SYSTEM_HOME_MARKER`] for a process about to start with the
/// provider homes `home_of` names and the [`SELECTION_MARKER`] `selection`,
/// from a process whose own environment is `own`: the Claude home it exports
/// when that is the one this process was started with and no account
/// selected it. A conversation saved by earlier cagents, resuming with the
/// default it exported, is not listed.
pub fn system_home_marker(
    home_of: impl Fn(&str) -> Option<String>,
    selection: Option<&str>,
    own: impl Fn(&str) -> Option<String>,
) -> Option<String> {
    let variable = home_variable(Provider::Claude)?;
    let home = home_of(variable).filter(|home| !home.is_empty())?;
    let line = format!("{variable}={home}");
    let selected = selection.is_some_and(|selection| selection.lines().any(|l| l == line));
    (!selected && own(variable).is_some_and(|own| own == home)).then_some(line)
}

/// The provider home variables to drop from an inherited environment, read
/// through `environment`: those that only record an account cagents selected
/// for a launch, which a cagents process started under that launch must not
/// take for the provider's own default. A variable is dropped while it still
/// holds the home [`SELECTION_MARKER`] lists for it, or when it names a
/// directory with the shape of a managed home.
///
/// The system account is whatever home the provider's CLI resolves outside
/// cagents. cagents points every terminal it starts, and every conversation,
/// at the home of the account chosen for it. A cagents window, daemon or
/// command started from inside one - by an agent running `cagents`, by the
/// reader, or by a daemon such a command started - inherited that choice and
/// took it for the system account: the system and the chosen account then
/// named one home and reported one login, system work ran on the chosen
/// account, and signing in to the system account signed the chosen
/// account's home in to the system login.
///
/// In a process cagents started, `CLAUDE_CONFIG_DIR` naming Claude Code's
/// default `~/.claude` is dropped too, unless [`SYSTEM_HOME_MARKER`] lists
/// it. Earlier cagents exported it for every launch on the system login, and
/// it selects no other home: it only moves the login's record of who it is
/// from `~/.claude.json` into that directory. Kept, a window, daemon or
/// command started from such a launch would read and write a second record
/// of who the system login is, unlike the reader's own `claude` and every
/// other cagents process. Outside a cagents launch, or listed by one, the
/// variable is the reader's own setting and kept.
pub fn inherited_selections(environment: &dyn Fn(&str) -> Option<String>) -> Vec<&'static str> {
    let marker = environment(SELECTION_MARKER).unwrap_or_default();
    Account::PROVIDERS
        .into_iter()
        .filter_map(|provider| {
            let variable = home_variable(provider)?;
            let value = environment(variable)?;
            let selected = marker.lines().any(|line| {
                line.split_once('=')
                    .is_some_and(|(name, home)| name == variable && home == value)
            });
            (selected
                || is_account_namespace(provider, Path::new(&value))
                || legacy_claude_default(provider, variable, &value, environment))
            .then_some(variable)
        })
        .collect()
}

/// Whether `value` of `variable` is Claude Code's default directory as an
/// earlier cagents launch exported it: `environment`'s `HOME` joined with
/// `.claude`, compared by path components, in a process cagents started,
/// and not listed by [`SYSTEM_HOME_MARKER`]. Only a lexical comparison, as
/// the account views read this on every render.
fn legacy_claude_default(
    provider: Provider,
    variable: &str,
    value: &str,
    environment: &dyn Fn(&str) -> Option<String>,
) -> bool {
    let launched = LAUNCH_MARKERS
        .iter()
        .any(|marker| environment(marker).is_some_and(|value| !value.is_empty()));
    let declared = environment(SYSTEM_HOME_MARKER).is_some_and(|listed| {
        listed
            .lines()
            .any(|line| line.split_once('=') == Some((variable, value)))
    });
    provider == Provider::Claude
        && launched
        && !declared
        && environment("HOME")
            .filter(|user| !user.is_empty())
            .is_some_and(|user| Path::new(value) == Path::new(&user).join(".claude"))
}

/// Set in the environment of every terminal cagents starts
/// (`CAGENTS_TERMINAL_ID`) and of every conversation agent it hosts
/// ([`crate::agent_execution::AUTHORITY_ENV`]).
pub(crate) const LAUNCH_MARKERS: [&str; 2] =
    ["CAGENTS_TERMINAL_ID", crate::agent_execution::AUTHORITY_ENV];

/// Forgets the provider homes this process inherited from an account
/// cagents selected (see [`inherited_selections`]), so that neither it nor
/// any process it starts takes that account for the system one.
///
/// # Safety
///
/// Must be called before the process starts a second thread: it changes the
/// process environment, which another thread may be reading.
pub unsafe fn detach_inherited_selections() {
    let removed = inherited_selections(&|name| {
        std::env::var_os(name).map(|value| value.to_string_lossy().into_owned())
    });
    for variable in removed.into_iter().chain([SELECTION_MARKER]) {
        // SAFETY: the caller guarantees the process is still single-threaded.
        unsafe { std::env::remove_var(variable) };
    }
}

/// Effective spawn policy also protects recipes saved before explicit removals
/// existed. Do not rewrite a live descriptor: its identity is daemon evidence.
/// Where an added account's process would follow a [route](shell_route) in the
/// environment, it goes without that too, which reads a small file.
#[cfg(any(feature = "host", feature = "ui"))]
pub fn launch_credential_overrides(
    recipe: &crate::model::LaunchRecipe,
) -> std::collections::BTreeSet<String> {
    let mut names = login_overrides(recipe);
    shell_route::withhold(recipe, &mut names);
    names
}

/// Those that would take the place of the login that `recipe` selects.
#[cfg(any(feature = "host", feature = "ui"))]
fn login_overrides(recipe: &crate::model::LaunchRecipe) -> std::collections::BTreeSet<String> {
    let mut names = recipe.unset_environment.clone();
    if Provider::from_program(&recipe.program) == Some(Provider::Antigravity)
        && crate::agent::antigravity::selected_home(&recipe.arguments)
            .is_ok_and(|home| home.is_some())
    {
        names.extend(
            credential_overrides(Provider::Antigravity)
                .iter()
                .map(|name| (*name).into()),
        );
    }
    if let Some(dirs) = crate::instance::project_dirs() {
        let root = dirs.data_dir().join("accounts");
        for provider in Account::PROVIDERS {
            // Antigravity's home is an argument, handled above.
            let Some(variable) = home_variable(provider) else {
                continue;
            };
            if recipe.environment.get(variable).is_some_and(|home| {
                managed_home_identity(&root, Path::new(home))
                    .is_some_and(|(owner, _)| owner == provider)
            }) {
                names.extend(
                    credential_overrides(provider)
                        .iter()
                        .map(|name| (*name).to_owned()),
                );
            }
        }
    }
    names
}

impl Account {
    /// Selecting a home selects its login, for both owned and linked homes.
    /// The system account deliberately retains the caller's credential policy.
    pub fn credential_overrides(&self) -> &'static [&'static str] {
        match self.home {
            AccountHome::Managed { .. } | AccountHome::Linked { .. } => {
                credential_overrides(self.provider)
            }
            AccountHome::System | AccountHome::SystemAt { .. } | AccountHome::Brokered { .. } => {
                &[]
            }
        }
    }

    /// The account a provider's CLI uses when nothing chooses another.
    pub fn system(provider: Provider) -> Self {
        Self {
            provider,
            home: AccountHome::System,
        }
    }

    /// A further login cagents keeps in a home of its own.
    pub fn managed(provider: Provider, key: uuid::Uuid, path: PathBuf) -> Self {
        Self {
            provider,
            home: AccountHome::Managed { key, path },
        }
    }

    pub fn linked(provider: Provider, key: uuid::Uuid, path: PathBuf) -> Self {
        Self {
            provider,
            home: AccountHome::Linked { key, path },
        }
    }

    /// An account a CLI brokers among its own, known only from its record of
    /// the account's usage.
    pub fn brokered(provider: Provider, service: String, key: String) -> Self {
        Self {
            provider,
            home: AccountHome::Brokered { service, key },
        }
    }

    /// The system accounts, which every installation reports on whether or
    /// not it added any account of its own. Omp brokers its own accounts,
    /// which are found in its usage record rather than listed here.
    /// Muse, OpenCode and Mistral Vibe have only their system sign-in.
    pub fn system_accounts() -> [Self; 6] {
        [
            Self::system(Provider::Claude),
            Self::system(Provider::Codex),
            Self::system(Provider::Antigravity),
            Self::system(Provider::Muse),
            Self::system(Provider::OpenCode),
            Self::system(Provider::Vibe),
        ]
    }

    /// The providers with additional sign-ins, each in a home of its own:
    /// Claude and Codex name theirs in an environment variable, Antigravity
    /// on its command line (`--gemini_dir`).
    pub const PROVIDERS: [Provider; 3] = [Provider::Claude, Provider::Codex, Provider::Antigravity];

    /// The providers whose usage is reported, in the order they are listed.
    pub const REPORTED: [Provider; Provider::DISPLAY_ORDER.len()] = Provider::DISPLAY_ORDER;

    pub fn id(&self) -> AccountId {
        let provider = self.provider.executable();
        AccountId(match &self.home {
            AccountHome::System | AccountHome::SystemAt { .. } => format!("{provider}/system"),
            AccountHome::Managed { key, .. } | AccountHome::Linked { key, .. } => {
                format!("{provider}/{key}")
            }
            AccountHome::Brokered { service, key } => {
                format!("{provider}/{service}/{}", brokered_digest(service, key))
            }
        })
    }

    /// The key of an account registered in cagents, `None` for the system or
    /// a provider-brokered account.
    pub fn registry_key(&self) -> Option<uuid::Uuid> {
        match &self.home {
            AccountHome::System | AccountHome::SystemAt { .. } | AccountHome::Brokered { .. } => {
                None
            }
            AccountHome::Managed { key, .. } | AccountHome::Linked { key, .. } => Some(*key),
        }
    }

    pub fn is_linked(&self) -> bool {
        matches!(self.home, AccountHome::Linked { .. })
    }

    /// Whether cagents can stop listing this account while keeping its home.
    /// A linked home can always be forgotten; of the managed ones, only an
    /// Antigravity home, which the registry releases and leaves in place.
    pub fn can_forget(&self) -> bool {
        self.is_linked()
            || (self.provider == Provider::Antigravity
                && matches!(self.home, AccountHome::Managed { .. }))
    }

    /// Whether the daemon can sign this account out and archive it, keeping
    /// its files.
    pub fn can_archive(&self) -> bool {
        Self::PROVIDERS.contains(&self.provider)
            && self.provider != Provider::Antigravity
            && matches!(self.home, AccountHome::Managed { .. })
    }

    pub fn is_system(&self) -> bool {
        matches!(
            self.home,
            AccountHome::System | AccountHome::SystemAt { .. }
        )
    }

    /// Whether a CLI keeps this account among its own and picks between
    /// them itself, so cagents only reads what the CLI records of it.
    pub fn is_brokered(&self) -> bool {
        matches!(self.home, AccountHome::Brokered { .. })
    }

    /// The service a brokered account's login is for, `None` for any other.
    pub fn brokered_service(&self) -> Option<&str> {
        match &self.home {
            AccountHome::Brokered { service, .. } => Some(service),
            AccountHome::System
            | AccountHome::SystemAt { .. }
            | AccountHome::Managed { .. }
            | AccountHome::Linked { .. } => None,
        }
    }

    /// The name of this account's probe lock, which keeps two windows from
    /// probing the same account at once while leaving different accounts of
    /// one provider free to be probed side by side.
    pub fn lock_name(&self) -> String {
        match &self.home {
            AccountHome::System | AccountHome::SystemAt { .. } => {
                self.provider.executable().to_owned()
            }
            AccountHome::Managed { key, .. } | AccountHome::Linked { key, .. } => {
                format!("{}-{}", self.provider.executable(), key.simple())
            }
            AccountHome::Brokered { service, key } => format!(
                "{}-{}",
                self.provider.executable(),
                brokered_digest(service, key)
            ),
        }
    }

    /// The directory the CLI keeps this account's login in, resolved against
    /// `environment` the way the CLI itself resolves it. A brokered account
    /// has none of its own.
    pub fn home_directory(&self, environment: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
        match &self.home {
            AccountHome::Brokered { .. } => None,
            AccountHome::SystemAt { path }
            | AccountHome::Managed { path, .. }
            | AccountHome::Linked { path, .. } => Some(path.clone()),
            AccountHome::System => {
                if let Some(only) = only_home(self.provider) {
                    return only(environment);
                }
                if let Some(variable) = home_variable(self.provider)
                    && let Some(explicit) = environment(variable).filter(|value| !value.is_empty())
                    && !inherited_selections(environment).contains(&variable)
                {
                    return Some(PathBuf::from(explicit));
                }
                let home = environment("HOME").filter(|value| !value.is_empty())?;
                let directory = match self.provider {
                    Provider::Claude => ".claude",
                    Provider::Codex => ".codex",
                    // Its sign-in, beside every Gemini CLI's.
                    Provider::Antigravity => ".gemini",
                    Provider::Omp | Provider::Muse | Provider::OpenCode | Provider::Vibe => {
                        return None;
                    }
                };
                Some(Path::new(&home).join(directory))
            }
        }
    }

    /// The home in the running process's own environment.
    pub fn resolved_home(&self) -> Option<PathBuf> {
        self.home_directory(&|name| std::env::var(name).ok())
    }

    /// Whether its home exists. One that was never created was never signed
    /// in to.
    pub fn is_set_up(&self) -> bool {
        self.resolved_home().is_some_and(|home| home.is_dir())
    }

    /// The home a conversation, terminal or sign-in on this account exports
    /// through its provider's home variable or option, or `None` when the
    /// CLI should resolve its own default.
    ///
    /// A managed, linked or selected device's home is always exported, as is
    /// the system account's when cagents itself was started with one, unless
    /// it was inherited from a cagents launch (see [`inherited_selections`]);
    /// every cagents process started alike resolves the same. The system Claude login
    /// otherwise exports nothing, so every launch reads
    /// the same records as the reader's own `claude`: Claude Code keeps who a
    /// login belongs to in its global configuration, which any explicit
    /// `CLAUDE_CONFIG_DIR` moves from `~/.claude.json` into that directory -
    /// even when the variable names the default `~/.claude`. Exporting the
    /// default would give one login two records of who it is, one that only
    /// cagents' launches keep.
    pub fn launch_home(&self) -> Option<PathBuf> {
        self.launch_home_in(&|name| std::env::var(name).ok())
    }

    /// [`Self::launch_home`] against `environment`.
    pub fn launch_home_in(&self, environment: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
        if self.provider == Provider::Antigravity && self.is_system() {
            return None;
        }
        let home = self.home_directory(environment)?;
        if !matches!(self.home, AccountHome::System) || self.provider != Provider::Claude {
            return Some(home);
        }
        let variable = home_variable(self.provider)?;
        let explicit = environment(variable).is_some_and(|value| !value.is_empty())
            && !inherited_selections(environment).contains(&variable);
        explicit.then_some(home)
    }

    /// Binds `recipe`'s provider home to this account, replacing whatever
    /// binding it had. Antigravity uses an argument and leaves the process
    /// home alone. For environment-based bindings, exports [`Self::launch_home`], or, where that is
    /// `None` for the system Claude login, unsets the variable, so the CLI
    /// resolves its default as the reader's own `claude` and this account's
    /// probe do, whatever the process that spawns it inherited. A daemon
    /// started with its own `CLAUDE_CONFIG_DIR` would otherwise hand it on.
    ///
    /// Leaves `recipe` unchanged when the home is not a path it can record.
    pub fn bind_home(&self, recipe: &mut crate::model::LaunchRecipe) -> Result<(), String> {
        self.bind_home_in(recipe, &|name| std::env::var(name).ok())
    }

    /// Moves `recipe` to this account: its home, and the credential policy
    /// that goes with it. Every other launch option stays.
    pub fn bind_launch(&self, recipe: &mut crate::model::LaunchRecipe) -> Result<(), String> {
        self.bind_credentials(recipe);
        self.bind_home(recipe)
    }

    /// The credential half of [`Self::bind_launch`], for a home only the
    /// device that owns it can resolve.
    pub fn bind_credentials(&self, recipe: &mut crate::model::LaunchRecipe) {
        let names = credential_overrides(self.provider);
        recipe
            .environment
            .retain(|name, _| !names.contains(&name.as_str()));
        recipe
            .unset_environment
            .retain(|name| !names.contains(&name.as_str()));
        recipe.unset_environment.extend(
            self.credential_overrides()
                .iter()
                .map(|name| (*name).to_owned()),
        );
    }

    /// [`Self::bind_home`] against `environment`.
    pub fn bind_home_in(
        &self,
        recipe: &mut crate::model::LaunchRecipe,
        environment: &dyn Fn(&str) -> Option<String>,
    ) -> Result<(), String> {
        if self.provider == Provider::Antigravity {
            return crate::agent::antigravity::bind_home(
                &mut recipe.arguments,
                self.launch_home_in(environment).as_deref(),
            )
            .map_err(str::to_owned);
        }
        let Some(variable) = home_variable(self.provider) else {
            return Ok(());
        };
        let home = self
            .launch_home_in(environment)
            .map(|home| {
                home.into_os_string()
                    .into_string()
                    .map_err(|_| "The account's home is not a path a launch can record".to_owned())
            })
            .transpose()?;
        recipe.environment.remove(variable);
        recipe.unset_environment.remove(variable);
        match home {
            Some(home) => {
                recipe.environment.insert(variable.to_owned(), home);
            }
            None if self.provider == Provider::Claude
                && matches!(self.home, AccountHome::System) =>
            {
                recipe.unset_environment.insert(variable.to_owned());
            }
            None => {}
        }
        Ok(())
    }

    /// The environment a probe of this account sets on the CLI.
    ///
    /// The system account sets nothing, so the CLI resolves its default
    /// exactly as it would in the user's own shell, and as the system
    /// account's launches have it resolve (see [`Self::launch_home`]).
    pub fn probe_environment(&self) -> Option<(&'static str, PathBuf)> {
        match &self.home {
            AccountHome::System | AccountHome::SystemAt { .. } | AccountHome::Brokered { .. } => {
                None
            }
            AccountHome::Managed { path, .. } | AccountHome::Linked { path, .. } => {
                Some((home_variable(self.provider)?, path.clone()))
            }
        }
    }

    /// The key the cross-window cache files this account under: the provider
    /// and the canonical home, so two windows started with differently
    /// spelled paths to the same directory share one entry.
    ///
    /// A brokered account has no home, and needs no cache: the record it is
    /// read from is one every window reads alike.
    pub fn cache_key(&self) -> Option<String> {
        Some(self.key_for(&self.resolved_home()?))
    }

    /// Where the CLI keeps what decides which models this account offers:
    /// its home, or for Omp, which signs in to its providers itself, the
    /// directory it keeps those sign-ins in.
    #[cfg(any(feature = "ui", feature = "host"))]
    pub fn models_home(&self) -> Option<PathBuf> {
        if self.provider == Provider::Omp && self.is_system() {
            omp::database(&|name| std::env::var(name).ok())?
                .parent()
                .map(Path::to_path_buf)
        } else {
            self.resolved_home()
        }
    }

    /// The key the cache files this account's models under, as
    /// [`Self::cache_key`] is its figures'.
    #[cfg(any(feature = "ui", feature = "host"))]
    pub fn models_key(&self) -> Option<String> {
        let home = self.models_home()?;
        Some(self.key_for(&home))
    }

    fn key_for(&self, home: &Path) -> String {
        let canonical = std::fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf());
        format!("{}:{}", self.provider.executable(), canonical.display())
    }
}

/// Who an account is signed in as. Only what the CLI reports as display
/// metadata: never a token, a key, or anything that authorizes a request.
///
/// Records - the shared cache, a device's probe reply - keep every field.
/// The daemon's binary wire keeps the fields it has always carried, in their
/// order, so that adding [`Self::disputed_by`] and [`Self::sign_in_name`]
/// did not change its protocol: what the wire's readers need of a dispute,
/// they are told as a conflict, and of a name, as [`Self::named`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Identity {
    pub email: Option<String>,
    pub organization: Option<String>,
    /// The reported plan name, or a legacy subscription identifier.
    /// Older providers may supply only an identifier; see [`plan_label`].
    pub plan: Option<String>,
    /// The login another record of the same credentials names, when the
    /// records disagree.
    ///
    /// Claude Code keeps who a login is in its global configuration file,
    /// apart from its credentials, and `claude auth status` reports that
    /// record without asking the service. One set of credentials can therefore be
    /// described by two records naming two logins (see
    /// [`Account::launch_home`]). The probe asks the service whose they are,
    /// and where it doesn't confirm the reported login, reports both rather
    /// than vouch for either. Only the system account's default home can have
    /// a second record.
    pub disputed_by: Option<String>,
    /// What the provider's own client calls the login, where its account
    /// check reports no [`Self::email`]: Antigravity's, Muse's and OpenCode's.
    ///
    /// It names the account for the reader and settles nothing else. It is
    /// kept apart from [`Self::email`] because every comparison of logins
    /// goes by that: which accounts are duplicates, whether a home changed
    /// hands, and where work and resets may go. An older cagents reading
    /// the same record passes over this field, and compares as before.
    pub sign_in_name: Option<SignInName>,
}

/// What a provider's client names a login by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignInName {
    /// The address of who signed in.
    Address(String),
    /// The services signed in to, as the provider lists them, where it runs on
    /// logins to others and has none of its own. Never empty.
    Services(Vec<String>),
}

impl SignInName {
    pub fn address(&self) -> Option<&str> {
        match self {
            Self::Address(address) => Some(address),
            Self::Services(_) => None,
        }
    }

    /// Every service signed in to, as the reader knows them, in the order of
    /// their names. Empty for a login with an address.
    pub fn services(&self) -> Vec<String> {
        let Self::Services(services) = self else {
            return Vec::new();
        };
        let mut services: Vec<_> = services
            .iter()
            .map(|service| match service.split_once("://") {
                // One that an organization runs is known by its address.
                Some((_, address)) => address.trim_end_matches('/').to_owned(),
                None if service.contains(char::is_uppercase) => service.clone(),
                // A bare ID, which has no name there.
                None => omp::service_label(service),
            })
            .collect();
        services.sort_by_cached_key(|service| service.to_lowercase());
        services.dedup();
        services
    }

    /// The services in the space a name has: "Anthropic, OpenAI +2".
    pub fn short_services(&self) -> Option<String> {
        const NAMED: usize = 2;
        let services = self.services();
        let (named, rest) = services.split_at(services.len().min(NAMED));
        let name = named.join(", ");
        match rest.len() {
            _ if named.is_empty() => None,
            0 => Some(name),
            more => Some(format!("{name} +{more}")),
        }
    }
}

/// [`Identity`] as a record keeps it.
#[derive(Deserialize)]
#[serde(rename = "Identity")]
struct IdentityRecord {
    email: Option<String>,
    organization: Option<String>,
    plan: Option<String>,
    #[serde(default)]
    disputed_by: Option<String>,
    #[serde(default)]
    sign_in_address: Option<String>,
    #[serde(default)]
    sign_in_services: Vec<String>,
}

/// [`IdentityRecord`], written.
#[derive(Serialize)]
#[serde(rename = "Identity")]
struct IdentityRecordRef<'a> {
    email: &'a Option<String>,
    organization: &'a Option<String>,
    plan: &'a Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    disputed_by: Option<&'a String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sign_in_address: Option<&'a str>,
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    sign_in_services: &'a [String],
}

/// [`Identity`] as the binary wire carries it.
#[derive(Deserialize)]
#[serde(rename = "Identity")]
struct IdentityWire {
    email: Option<String>,
    organization: Option<String>,
    plan: Option<String>,
}

/// [`IdentityWire`], written.
#[derive(Serialize)]
#[serde(rename = "Identity")]
struct IdentityWireRef<'a> {
    email: &'a Option<String>,
    organization: &'a Option<String>,
    plan: &'a Option<String>,
}

impl Serialize for Identity {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let (email, organization, plan) = (&self.email, &self.organization, &self.plan);
        if serializer.is_human_readable() {
            IdentityRecordRef {
                email,
                organization,
                plan,
                disputed_by: self.disputed_by.as_ref(),
                sign_in_address: self.sign_in_name.as_ref().and_then(SignInName::address),
                sign_in_services: match &self.sign_in_name {
                    Some(SignInName::Services(services)) => services,
                    _ => &[],
                },
            }
            .serialize(serializer)
        } else {
            IdentityWireRef {
                email,
                organization,
                plan,
            }
            .serialize(serializer)
        }
    }
}

impl<'de> Deserialize<'de> for Identity {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if deserializer.is_human_readable() {
            let record = IdentityRecord::deserialize(deserializer)?;
            Ok(Self {
                email: record.email,
                organization: record.organization,
                plan: record.plan,
                disputed_by: record.disputed_by,
                sign_in_name: record.sign_in_address.map(SignInName::Address).or_else(|| {
                    (!record.sign_in_services.is_empty())
                        .then_some(SignInName::Services(record.sign_in_services))
                }),
            })
        } else {
            let wire = IdentityWire::deserialize(deserializer)?;
            Ok(Self {
                email: wire.email,
                organization: wire.organization,
                plan: wire.plan,
                disputed_by: None,
                sign_in_name: None,
            })
        }
    }
}

impl Identity {
    /// The address this login goes by: the one its CLI reports, or else the
    /// one in [`Self::sign_in_name`].
    pub fn address(&self) -> Option<&str> {
        self.email
            .as_deref()
            .or_else(|| self.sign_in_name.as_ref()?.address())
    }

    /// The services that name this login where no address does; see
    /// [`SignInName::short_services`].
    pub fn short_services(&self) -> Option<String> {
        self.sign_in_name
            .as_ref()
            .filter(|_| self.email.is_none())?
            .short_services()
    }

    /// This login as a report gives it to people, whose `email` is
    /// [`Self::address`]. Not for comparing logins.
    pub fn named(mut self) -> Self {
        if let Some(SignInName::Address(address)) = self.sign_in_name.take() {
            self.email.get_or_insert(address);
        }
        self
    }

    /// Whether `self` and `other` are the same provider login seen through
    /// two homes, which is what makes a second home for it redundant.
    ///
    /// Only an email both sides reported can say so: two logins with no
    /// email are not known to be anyone in particular. Organizations are
    /// compared where both sides name one, because one person can belong to
    /// a personal and a team organization under the same address, and those
    /// are separate allowances.
    ///
    /// Nor can a login whose records disagree about who it is (see
    /// [`Self::disputed_by`]): it claims a login, which
    /// [`Self::claims_same_login`] compares, but is not known to be it.
    pub fn same_login(&self, other: &Identity) -> bool {
        self.disputed_by.is_none() && other.disputed_by.is_none() && self.claims_same_login(other)
    }

    /// Whether `self` and `other` name the same login, as [`Self::same_login`]
    /// compares them, whether or not either is disputed.
    pub fn claims_same_login(&self, other: &Identity) -> bool {
        let (Some(mine), Some(theirs)) = (self.email.as_deref(), other.email.as_deref()) else {
            return false;
        };
        if !mine.trim().eq_ignore_ascii_case(theirs.trim()) {
            return false;
        }
        match (self.organization.as_deref(), other.organization.as_deref()) {
            (Some(mine), Some(theirs)) => mine.trim() == theirs.trim(),
            _ => true,
        }
    }
}

/// What tells `account` from the others in `sharing`: the accounts in the
/// list that no one named and that go by one address, itself included, in the
/// order they were added.
///
/// Only Antigravity's need it. Two homes on one Claude or Codex login are
/// reported as such, and neither goes on being used as an account of its own.
/// Antigravity's address only names an account, so both stay usable and the
/// reader has to choose between them. A linked account is
/// told apart by its folder instead.
pub fn shared_address_hint<'a>(
    account: &Account,
    sharing: impl IntoIterator<Item = &'a Account>,
) -> Option<String> {
    if account.provider != Provider::Antigravity {
        return None;
    }
    let (mut others, mut alike, mut position) = (0, 0, None);
    for other in sharing {
        let same = other.id() == account.id();
        others += usize::from(!same);
        if matches!(other.home, AccountHome::Managed { .. }) {
            alike += 1;
            if same {
                position = Some(alike);
            }
        }
    }
    if account.is_system() {
        (others > 0).then(|| "Own login".to_owned())
    } else {
        position
            .filter(|_| alike > 1)
            .map(|number| format!("Account {number}"))
    }
}

/// The longest name a reader can give an account.
pub const LABEL_LIMIT: usize = 64;

/// A name the reader typed for an account, as it is stored: trimmed, without
/// control characters, and at most [`LABEL_LIMIT`] characters. `None` for a
/// name with nothing left, which clears the name back to the account's email.
pub fn clean_label(label: &str) -> Option<String> {
    let cleaned: String = label
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(LABEL_LIMIT)
        .collect();
    let cleaned = cleaned.trim().to_owned();
    (!cleaned.is_empty()).then_some(cleaned)
}

/// What a usage window limits, which decides how it is labelled and grouped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WindowKind {
    /// A short rolling window, Claude's five hours or Codex's primary limit.
    Session,
    /// A weekly allowance shared by everything the account does.
    Weekly,
    /// An allowance for one model, model pool or surface.
    Scoped,
    /// A limit the provider reported under a name cagents does not know. It
    /// is still shown, under the provider's own words, rather than dropped.
    Other,
}

/// One rate-limit window an account is subject to.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageWindow {
    /// Stable identity across observations, so a live update can replace the
    /// window a probe reported rather than adding a second copy of it.
    pub key: String,
    pub kind: WindowKind,
    pub label: String,
    /// The fraction of the window used. May exceed one: a provider can let
    /// lower-priority work run past a window's cap.
    pub used: f32,
    /// Unix seconds at which the window resets, where the provider said.
    pub resets_at: Option<i64>,
    /// How long the window is, where known.
    pub span_secs: Option<u64>,
    /// The provider named this window as the one currently limiting the
    /// account.
    pub binding: bool,
}

impl UsageWindow {
    /// The fraction still available, never negative.
    pub fn left(&self) -> f32 {
        (1.0 - self.used).clamp(0.0, 1.0)
    }

    /// The reported reset in Unix milliseconds.
    pub fn reset_ms(&self) -> Option<u64> {
        self.resets_at
            .and_then(|seconds| u64::try_from(seconds).ok())
            .filter(|seconds| *seconds > 0)
            .map(|seconds| seconds.saturating_mul(1_000))
    }

    pub fn reset_since(&self, observed_at: u64, now: u64) -> bool {
        self.reset_ms()
            .is_some_and(|reset| reset > observed_at && reset <= now)
    }
}

/// An amount of money in a currency's minor units, `exponent` places below
/// the major unit. Parsers accept at most six places, which covers every
/// currency and keeps the scale well inside an `i64`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Money {
    pub minor: i64,
    pub exponent: u32,
    pub currency: String,
}

impl std::fmt::Display for Money {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let exponent = self.exponent.min(6);
        let scale = 10_i64.pow(exponent);
        let sign = if self.minor < 0 { "-" } else { "" };
        let magnitude = self.minor.unsigned_abs();
        let whole = magnitude / scale as u64;
        let fraction = magnitude % scale as u64;
        let amount = if exponent == 0 {
            format!("{whole}")
        } else {
            format!("{whole}.{fraction:0width$}", width = exponent as usize)
        };
        match self.currency.as_str() {
            "USD" => write!(formatter, "{sign}${amount}"),
            "EUR" => write!(formatter, "{sign}€{amount}"),
            "GBP" => write!(formatter, "{sign}£{amount}"),
            other => write!(formatter, "{sign}{amount} {other}"),
        }
    }
}

/// Paid usage beyond the plan's included limits: Claude's extra usage or
/// Codex's credits.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Credits {
    pub enabled: bool,
    pub unlimited: bool,
    pub used: Option<Money>,
    pub limit: Option<Money>,
    /// Codex's credit balance, as the text it reports: a decimal count of
    /// credits, such as `23292.7457325000`. [`Credits::summary`] writes it
    /// as Codex does.
    pub balance: Option<String>,
    /// The fraction of a spending limit used, where there is one.
    pub used_fraction: Option<f32>,
}

impl Credits {
    /// One line describing the allowance, for the popover and the table.
    pub fn summary(&self) -> String {
        if self.unlimited {
            return "Unlimited".into();
        }
        if !self.enabled {
            return "Off".into();
        }
        match (&self.used, &self.limit, &self.balance) {
            (Some(used), Some(limit), _) => format!("{used} of {limit} used"),
            (Some(used), None, _) => format!("{used} used"),
            (None, _, Some(balance)) => format!("{} left", credit_balance(balance)),
            (None, _, None) => match self.used_fraction {
                Some(used) => format!("{:.0}% used", used * 100.0),
                None => "On".into(),
            },
        }
    }
}

/// A reported credit balance as Codex's own status shows it: whole credits,
/// here with thousands separated, so `23292.7457325000` is `23,293 credits`.
/// A fraction of one is not rounded away to nothing, and a balance that is
/// not a number is shown as it came.
fn credit_balance(reported: &str) -> String {
    let Some(credits) = reported
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|credits| credits.is_finite())
    else {
        return reported.to_owned();
    };
    if credits > 0.0 && credits < 0.5 {
        return "Under 1 credit".into();
    }
    let whole = credits.round();
    let digits = format!("{:.0}", whole.abs());
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3 + 1);
    if whole < 0.0 {
        grouped.push('-');
    }
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    let unit = if whole.abs() == 1.0 {
        "credit"
    } else {
        "credits"
    };
    format!("{grouped} {unit}")
}

/// How an account stands against its limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum UsageStatus {
    Ok,
    /// A window is past [`WARNING_FRACTION`], or the provider said so.
    Warning,
    /// A window the whole account depends on is exhausted.
    Limited,
    /// The CLI is installed and has a home, but its login no longer works.
    NeedsLogin,
    /// There is nothing to report: the CLI is missing, the account has never
    /// been set up, or the provider does not report limits for it.
    Unavailable,
}

/// Where a snapshot came from, which is how old its figures can be.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum UsageSource {
    /// Reported by a conversation that is running on the account right now.
    Live,
    /// Asked of the CLI by cagents.
    Probe,
    /// Read back from the cache another window, or an earlier run, wrote.
    Cache,
    /// Read from the record a CLI that brokers its own accounts keeps of what
    /// it observed, as of when it observed it.
    Recorded,
}

/// Everything known about an account's limits at one moment.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageSnapshot {
    #[serde(default)]
    pub resets: Vec<UsageReset>,
    pub windows: Vec<UsageWindow>,
    pub credits: Option<Credits>,
    pub status: UsageStatus,
    /// Latest explicit backend permission for ordinary Codex usage. Sparse
    /// window notifications do not replace this account-wide evidence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ordinary_usage_allowed: Option<bool>,
    /// Unix milliseconds of the account-wide reading. Partial Codex updates
    /// can leave individual windows and credits with different dates.
    pub observed_at: u64,
    pub source: UsageSource,
    /// The plan the usage response named, where it named one.
    pub plan: Option<String>,
    /// When partial Codex updates observed individual windows and credits.
    #[serde(default, skip_serializing_if = "codex::PartialObservations::is_empty")]
    pub codex_partial_observations: codex::PartialObservations,
    /// When Codex named this plan, independently of its usage figures.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_plan_observed_at: Option<u64>,
    /// The provider's literal display name, kept separate from legacy labels.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_display_name: Option<String>,
    /// Reported allowance tier for details; never used to invent a plan name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit_tier: Option<String>,
    /// Why a snapshot has no figures, in the provider's or cagents' words.
    pub detail: Option<String>,
    /// Why the last check could not read every limit reset. Resets it left
    /// unread are kept from an earlier check: a usable one with that check's
    /// time, any other as unknown. The reason names no credential or login.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_unread: Option<String>,
    /// The setting in the account's own settings file, or the variable that
    /// [`Self::shell_key`] tells of, by name alone, that stands between its
    /// work and the login stored there. One that the work is charged to leaves
    /// no figures. One that only sends requests elsewhere keeps them, as the
    /// login may still pay: see [`Self::payer_unknown`]. `None` also from a
    /// cagents that didn't look.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_setting: Option<String>,
    /// The provider said that its sign-in here is no plan's: a key, or
    /// another service that takes the work. False also from a cagents that
    /// didn't record it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub off_plan: bool,
    /// What became of the credentials in the environment that the cagents
    /// which read this was started with, where it set any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell_key: Option<ShellKey>,
}

/// What a Claude account's work does with the credentials cagents was started
/// with. Names of variables alone, never a value.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShellKey {
    /// Its chats start without these.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub withheld: Vec<String>,
    /// Whether the reader told Claude to use the key could not be read.
    #[serde(default)]
    pub approval_unread: bool,
    /// The one that says where its requests go: another address, or a cloud
    /// provider's switch. What belongs to it is kept with it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route: Option<String>,
    /// The account was added, for its own sign-in, so it goes without the
    /// route.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub added: bool,
    /// The plan's own token that its chats use ahead of a stored sign-in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sign_in: Option<String>,
    /// [`UsageSnapshot::key_setting`] is in the account's own settings, rather
    /// than one of these.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub own_key: bool,
}

/// Whether `setting` sends an account's requests elsewhere, or other
/// credentials with them, rather than saying what its work is charged to.
pub fn redirects(setting: &str) -> bool {
    codex_settings::sends_elsewhere(setting) || claude_settings::redirects(setting)
}

/// How far apart, in seconds, two reports of one weekly allowance may place
/// its reset: providers round it, and report it at different moments.
pub const RESET_TOLERANCE: u64 = 3_600;

impl UsageSnapshot {
    /// A snapshot that reports a state rather than figures.
    pub fn state(status: UsageStatus, detail: impl Into<String>, observed_at: u64) -> Self {
        Self {
            windows: Vec::new(),
            resets: Vec::new(),
            credits: None,
            status,
            ordinary_usage_allowed: None,
            observed_at,
            source: UsageSource::Probe,
            plan: None,
            codex_partial_observations: Default::default(),
            codex_plan_observed_at: None,
            plan_display_name: None,
            rate_limit_tier: None,
            detail: Some(detail.into()),
            resets_unread: None,
            key_setting: None,
            off_plan: false,
            shell_key: None,
        }
    }

    /// The setting Claude charges the account's work to, if any.
    fn charged_setting(&self) -> Option<&str> {
        self.key_setting
            .as_deref()
            .filter(|setting| !redirects(setting))
    }

    /// Whether the account's own settings, or the environment, send its
    /// requests elsewhere, or other credentials with them, so that nothing
    /// here says who pays. What its login has left still shows, as that may be
    /// what pays.
    pub fn payer_unknown(&self) -> bool {
        !self.off_plan && self.key_setting.as_deref().is_some_and(redirects)
    }

    /// Whether the account's work doesn't draw on a plan it is signed in to,
    /// so that no plan limit says anything of it.
    pub fn plan_unused(&self) -> bool {
        self.off_plan || self.charged_setting().is_some()
    }

    /// Whether each use of the account is billed. Claude's long-lived token
    /// isn't: it draws on a plan, though not on the one signed in to here.
    pub fn pays_by_use(&self) -> bool {
        self.off_plan
            || self
                .charged_setting()
                .is_some_and(|setting| setting != claude_settings::PLAN_TOKEN)
    }

    /// What an account with its [plan unused](Self::plan_unused) says in place
    /// of its figures, and one with its [payer unknown](Self::payer_unknown)
    /// beside them.
    pub fn off_plan_label(&self) -> &'static str {
        let route = self.shell_key.as_ref().and_then(|key| key.route.as_deref());
        match route.or(self.key_setting.as_deref()) {
            Some(setting) if codex_settings::sends_elsewhere(setting) => {
                codex_settings::label(setting)
            }
            Some(setting) => claude_settings::label(setting),
            None => "Not on a plan",
        }
    }

    /// Has this reading say that the account's work is charged to `setting`
    /// in its own settings, in place of the figures of the login they
    /// outrank. The plan stays: it is what the account is signed in to.
    pub fn charge_to_setting(&mut self, setting: &str) {
        *self = Self {
            plan: self.plan.take(),
            plan_display_name: self.plan_display_name.take(),
            rate_limit_tier: self.rate_limit_tier.take(),
            key_setting: Some(setting.to_owned()),
            ..Self::state(
                UsageStatus::Unavailable,
                format!(
                    "This account's {} sets {setting}. Claude uses that, so plan limits don't apply.",
                    claude_settings::FILE
                ),
                self.observed_at,
            )
        };
    }

    /// When the provider supplied this window's occupancy.
    pub fn window_observed_at(&self, window: &UsageWindow) -> u64 {
        self.codex_partial_observations
            .windows
            .get(&window.key)
            .copied()
            .or(self.codex_partial_observations.baseline)
            .unwrap_or(self.observed_at)
    }

    pub fn window_has_reset(&self, window: &UsageWindow, now: u64) -> bool {
        window.reset_since(self.window_observed_at(window), now)
    }

    /// Whether an exhausted account-wide window reset after the account verdict.
    pub fn account_limit_has_reset(&self, now: u64) -> bool {
        self.windows.iter().any(|window| {
            window.kind != WindowKind::Scoped
                && window.used >= 1.0
                && window.reset_since(self.observed_at, now)
        })
    }

    /// The summary of this snapshot's main models as of `now` (ring window,
    /// shorter limit, refill, waiting window, attention).
    pub fn summary(&self, now: u64) -> UsageSummary<'_> {
        self.summary_for(AllowanceFocus::Main, now)
    }

    /// Like [`Self::summary`], targeting `focus`.
    pub fn summary_for(&self, focus: AllowanceFocus, now: u64) -> UsageSummary<'_> {
        summarize(Some(self.verdict()), self.windows_with_resets(now), focus)
    }

    /// The window every summary of an account leads with as of `now`: the
    /// longest non-reset limit of the account's main models.
    pub fn lead_window(&self, now: u64) -> Option<&UsageWindow> {
        self.summary(now).lead
    }

    /// The shorter non-reset limit on the same models as `lead` (Claude's
    /// session, Antigravity's 5-hour), if any.
    pub fn shorter_window(&self, lead: &UsageWindow, now: u64) -> Option<&UsageWindow> {
        shorter_of(self.windows_with_resets(now), lead)
    }

    /// All windows in display order: the main models' longest limit first (the
    /// week), then their shorter limit(s), then special allowances grouped by
    /// pool or scope with each group's longest limit first.
    pub fn ordered_windows(&self) -> Vec<&UsageWindow> {
        self.ordered_windows_for(AllowanceFocus::Main)
    }

    /// Like [`Self::ordered_windows`], placing `focus`'s pool first when it is
    /// reported.
    pub fn ordered_windows_for(&self, focus: AllowanceFocus) -> Vec<&UsageWindow> {
        fn group_index<'a>(window: &'a UsageWindow, groups: &mut Vec<&'a UsageWindow>) -> usize {
            if let Some(pos) = groups
                .iter()
                .position(|representative| same_allowance_group(representative, window))
            {
                pos
            } else {
                groups.push(window);
                groups.len() - 1
            }
        }
        let target_third_party = focus == AllowanceFocus::AntigravityThirdParty
            && self.windows.iter().any(|window| {
                antigravity_pool(window) == Some(routing::AntigravityPool::ClaudeAndGpt)
            });
        let mut special_groups: Vec<&UsageWindow> = Vec::new();
        let mut indexed: Vec<(u8, usize, u64, u8, usize, &UsageWindow)> = self
            .windows
            .iter()
            .enumerate()
            .map(|(pos, window)| {
                let tier = if target_third_party
                    && antigravity_pool(window) == Some(routing::AntigravityPool::ClaudeAndGpt)
                {
                    0
                } else if !is_special_allowance(window) {
                    1
                } else {
                    2
                };
                let group = if tier == 2 {
                    group_index(window, &mut special_groups)
                } else {
                    0
                };
                (
                    tier,
                    group,
                    u64::MAX - effective_span(window),
                    u8::MAX - window_kind_length_rank(window.kind),
                    pos,
                    window,
                )
            })
            .collect();
        indexed.sort_by_key(|&(tier, group, rev_span, rev_kind, pos, _)| {
            (tier, group, rev_span, rev_kind, pos)
        });
        indexed.into_iter().map(|(.., window)| window).collect()
    }

    /// The used-up window holding this account while it is limited as of
    /// `now`: the one that [`Self::back_at`] dates. None while the account is
    /// not limited, or while no spent window explains the refusal.
    pub fn waiting_window(&self, now: u64) -> Option<&UsageWindow> {
        (self.summary_status(now) == UsageStatus::Limited)
            .then(|| holding(self.windows_with_resets(now)))
            .flatten()
    }

    /// When this account, out as of `now`, can take work again, in Unix
    /// milliseconds: what every surface says, for every kind of account.
    /// None while it isn't out, or where nothing read says when.
    pub fn back_at(&self, now: u64) -> Option<u64> {
        self.waiting_window(now)?.reset_ms().filter(|at| *at > now)
    }

    /// When the model whose own allowance `window` is can work again on this
    /// account, out as of `now`: once the account is back and every limit of
    /// the model's own has reset. None as for [`Self::back_at`].
    pub fn model_back_at(&self, window: &UsageWindow, now: u64) -> Option<u64> {
        let model = model_of(window);
        self.windows_with_resets(now)
            .filter(|(other, reset)| {
                other.kind == WindowKind::Scoped
                    && model_of(other) == model
                    && other.used >= 1.0
                    && !reset
            })
            .try_fold(self.back_at(now)?, |last, (other, _)| {
                let at = other.reset_ms().filter(|at| *at > now)?;
                Some(last.max(at))
            })
    }

    /// The provider's word that [`Self::summary_status`] goes by.
    fn verdict(&self) -> Verdict {
        Verdict {
            status: self.status,
            ordinary_usage_allowed: self.ordinary_usage_allowed,
            observed_at: Some(self.observed_at),
        }
    }

    /// When the figures a summary leads with as of `now` were supplied. A
    /// running Codex chat's reports date the windows they name and leave the
    /// reading's own date, which routing goes by, alone.
    pub fn summary_observed_at(&self, now: u64) -> u64 {
        self.waiting_window(now)
            .or_else(|| self.lead_window(now))
            .map_or(self.observed_at, |window| self.window_observed_at(window))
    }

    /// Each window with whether it has reset since it was read, as of `now`.
    fn windows_with_resets(&self, now: u64) -> impl Iterator<Item = (&UsageWindow, bool)> + Clone {
        self.windows
            .iter()
            .map(move |window| (window, self.window_has_reset(window, now)))
    }

    /// Whether every window that could lead a summary has reset since it was
    /// read, as of `now`: refilled, though only the next check can give the
    /// figures. A special allowance still running does not hold the account.
    pub fn refilled(&self, now: u64) -> bool {
        self.summary(now).refilled
    }

    /// How the account stands as of `now`, given the windows that have reset
    /// since its status was read: see `standing`.
    pub fn summary_status(&self, now: u64) -> UsageStatus {
        standing(self.verdict(), self.windows_with_resets(now))
    }

    /// Whether, as of `now`, the account is limited in a way that `shown` and
    /// its shorter limit don't say: there is no figure, no spent window
    /// explains the refusal, or the spent window is neither the lead nor its
    /// shorter limit.
    pub fn limited_beyond(&self, shown: Option<&UsageWindow>, now: u64) -> bool {
        let summary = self.summary(now);
        summary.standing == UsageStatus::Limited && (shown.is_none() || summary.limited_beyond)
    }

    /// The window that decides when this account next runs out.
    ///
    /// The provider's own choice where it made one - Claude marks the limit
    /// currently binding the account. Otherwise the fullest window, and of
    /// equally full windows the one that resets soonest, because that is the
    /// figure the reader has to plan around.
    pub fn binding_window(&self) -> Option<&UsageWindow> {
        self.windows
            .iter()
            .find(|window| window.binding)
            .or_else(|| tightest(&self.windows))
    }

    /// Whether `self` and `other` are the figures of two separate
    /// allowances, as of `now` in Unix seconds: a weekly window both report
    /// under one key still runs in both and resets more than
    /// [`RESET_TOLERANCE`] apart. One login seen through two homes draws on
    /// one allowance, whose every window resets once.
    pub fn separate_allowance(&self, other: &UsageSnapshot, now: i64) -> bool {
        let running = |window: &UsageWindow| {
            window.kind == WindowKind::Weekly
                && window.resets_at.is_some_and(|resets_at| resets_at > now)
        };
        self.windows
            .iter()
            .filter(|window| running(window))
            .any(|mine| {
                other
                    .windows
                    .iter()
                    .filter(|window| running(window) && window.key == mine.key)
                    .any(|theirs| {
                        mine.resets_at
                            .zip(theirs.resets_at)
                            .is_some_and(|(mine, theirs)| mine.abs_diff(theirs) > RESET_TOLERANCE)
                    })
            })
    }

    /// Recomputes the status from the windows after they changed, keeping a
    /// state the windows cannot express.
    pub fn refresh_status(&mut self, provider_limited: bool, provider_warning: bool) {
        if matches!(
            self.status,
            UsageStatus::NeedsLogin | UsageStatus::Unavailable
        ) && self.windows.is_empty()
        {
            return;
        }
        self.status = status_for(&self.windows, provider_limited, provider_warning);
    }
}

/// What a running conversation's CLI reported about the account it runs on,
/// from the frames it streams anyway: Claude's `rate_limit_event`, Codex's
/// `account/rateLimits/updated` and `account/updated`.
///
/// It names no account. The conversation's environment decides that, and
/// only the interface knows which account an environment belongs to.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum LiveReport {
    Claude(claude::LiveUpdate),
    CodexLimits(codex::LimitsUpdate),
    CodexLogin(codex::LoginUpdate),
}

impl LiveReport {
    pub fn provider(&self) -> Provider {
        match self {
            Self::Claude(_) => Provider::Claude,
            Self::CodexLimits(_) | Self::CodexLogin(_) => Provider::Codex,
        }
    }

    /// Folds the figures this report carries into `current`, the reading the
    /// account already has from a probe or the cache, observed at
    /// `observed_at`, and says whether it took any usage figures.
    ///
    /// An account without a reading waits for its probe. Within a reading,
    /// newer figures take precedence unless the clock was set back. Codex
    /// plans are ordered separately from usage figures.
    pub fn apply(self, current: &mut UsageSnapshot, observed_at: u64, now: u64) -> bool {
        self.apply_with_inventory(current, observed_at, now, None)
    }

    /// When the last complete inventory is known, let Claude's tracked
    /// reset windows advance independently of unrelated live account figures.
    pub fn apply_with_inventory(
        self,
        current: &mut UsageSnapshot,
        observed_at: u64,
        now: u64,
        inventory_observed_at: Option<u64>,
    ) -> bool {
        // Whatever a conversation streams, its account has no plan limits
        // until a check finds it on its plan again.
        if current.plan_unused() {
            return false;
        }
        match self {
            Self::Claude(mut update) => {
                let inventory_at = inventory_observed_at
                    .filter(|at| *at != 0)
                    .unwrap_or(current.observed_at);
                let keep_account_status =
                    update.discard_older_evidence(current, inventory_at, observed_at, now);
                if update.windows.is_empty() && update.status.is_none() {
                    return false;
                }
                let previous_status = current.status;
                if claude::merge_live_at(current, update, observed_at, now) {
                    current.observed_at = observed_at;
                } else if keep_account_status {
                    current.status = previous_status;
                }
                true
            }
            Self::CodexLimits(update) => codex::merge_update(current, update, observed_at, now),
            Self::CodexLogin(_) => false,
        }
    }
}

/// The ones of `windows` that govern whether the whole account can take work:
/// the account-wide ones, or, for an account with nothing else (Antigravity's
/// pools), all of its models' own allowances. Each comes with whether it has
/// reset since it was read.
fn account_windows<'a>(
    windows: impl Iterator<Item = (&'a UsageWindow, bool)> + Clone,
) -> impl Iterator<Item = (&'a UsageWindow, bool)> + Clone {
    let account_wide = windows
        .clone()
        .any(|(window, _)| window.kind != WindowKind::Scoped);
    windows.filter(move |(window, _)| !account_wide || window.kind != WindowKind::Scoped)
}

/// How long `window` runs in seconds, falling back to its kind or name when
/// the provider omitted a span.
fn effective_span(window: &UsageWindow) -> u64 {
    const FIVE_HOURS: u64 = 5 * 3_600;
    const SEVEN_DAYS: u64 = 7 * 86_400;
    if let Some(span) = window.span_secs {
        return span;
    }
    match window.kind {
        WindowKind::Weekly => SEVEN_DAYS,
        WindowKind::Session => FIVE_HOURS,
        WindowKind::Scoped | WindowKind::Other => {
            let name = window_name(window);
            if name.eq_ignore_ascii_case("weekly")
                || name.eq_ignore_ascii_case("week")
                || window.key.ends_with("weekly")
            {
                SEVEN_DAYS
            } else if name.eq_ignore_ascii_case("5-hour")
                || name.eq_ignore_ascii_case("5h")
                || name.eq_ignore_ascii_case("session")
                || window.key.ends_with("5h")
            {
                FIVE_HOURS
            } else {
                0
            }
        }
    }
}

fn window_kind_length_rank(kind: WindowKind) -> u8 {
    match kind {
        WindowKind::Weekly => 3,
        WindowKind::Other => 2,
        WindowKind::Scoped => 1,
        WindowKind::Session => 0,
    }
}

/// Whether `left` and `right` meter the same set of models.
fn same_allowance_group(left: &UsageWindow, right: &UsageWindow) -> bool {
    if model_pool(left).is_some() || model_pool(right).is_some() {
        return match (
            routing::AntigravityPool::bucket(left),
            routing::AntigravityPool::bucket(right),
        ) {
            (Some((a, _)), Some((b, _))) => a == b,
            _ => model_pool(left) == model_pool(right),
        };
    }
    if left.kind != WindowKind::Scoped && right.kind != WindowKind::Scoped {
        return true;
    }
    if left.kind == WindowKind::Scoped && right.kind == WindowKind::Scoped {
        return match (left.key.split_once(':'), right.key.split_once(':')) {
            (Some((lp, ls)), Some((rp, rs)))
                if lp.ends_with("_scoped") && rp.ends_with("_scoped") =>
            {
                ls == rs
            }
            (Some((lp, _)), Some((rp, _))) => lp == rp,
            _ => left.key == right.key,
        };
    }
    false
}

/// The fullest of the account-level `windows` that haven't reset, for
/// [`info::RemainingWindow::tightest`].
fn tightest_lead<'a>(
    windows: impl Iterator<Item = (&'a UsageWindow, bool)> + Clone,
) -> Option<&'a UsageWindow> {
    tightest(
        account_windows(windows)
            .filter(|(_, reset)| !reset)
            .map(|(window, _)| window),
    )
}

/// The shorter non-reset limit on the same models as `lead`.
fn shorter_of<'a>(
    windows: impl Iterator<Item = (&'a UsageWindow, bool)>,
    lead: &UsageWindow,
) -> Option<&'a UsageWindow> {
    let lead_span = effective_span(lead);
    if lead_span == 0 {
        return None;
    }
    tightest(
        windows
            .filter(|(window, reset)| {
                !reset
                    && !std::ptr::eq(*window, lead)
                    && (window.key.is_empty() || window.key != lead.key)
                    && same_allowance_group(window, lead)
                    && {
                        let span = effective_span(window);
                        span > 0 && span < lead_span
                    }
            })
            .map(|(window, _)| window),
    )
}

/// Compute [`UsageSummary`] from any `(window, reset)` iterator (shared by
/// [`UsageSnapshot`] and [`info::RemainingWindow`]).
fn summarize<'a>(
    verdict: Option<Verdict>,
    windows: impl Iterator<Item = (&'a UsageWindow, bool)> + Clone,
    focus: AllowanceFocus,
) -> UsageSummary<'a> {
    let current_standing = verdict.map_or(UsageStatus::Ok, |v| standing(v, windows.clone()));
    if matches!(
        current_standing,
        UsageStatus::NeedsLogin | UsageStatus::Unavailable
    ) {
        return UsageSummary {
            standing: current_standing,
            lead: None,
            shorter: None,
            waiting: None,
            refilled: false,
            limited_beyond: false,
            needs_attention: current_standing == UsageStatus::NeedsLogin,
        };
    }
    let waiting = (current_standing == UsageStatus::Limited)
        .then(|| holding(windows.clone()))
        .flatten();
    let target_third_party = focus == AllowanceFocus::AntigravityThirdParty
        && windows
            .clone()
            .any(|(w, _)| antigravity_pool(w) == Some(routing::AntigravityPool::ClaudeAndGpt));
    let has_main = !target_third_party && windows.clone().any(|(w, _)| !is_special_allowance(w));
    let in_target = |window: &UsageWindow| -> bool {
        if target_third_party {
            antigravity_pool(window) == Some(routing::AntigravityPool::ClaudeAndGpt)
        } else if has_main {
            !is_special_allowance(window)
        } else {
            true
        }
    };
    let mut target_any = false;
    let mut all_reset = true;
    let mut lead: Option<&'a UsageWindow> = None;
    for (window, reset) in windows.clone() {
        if !in_target(window) {
            continue;
        }
        target_any = true;
        if reset {
            continue;
        }
        all_reset = false;
        let better = lead.is_none_or(|best| {
            effective_span(window)
                .cmp(&effective_span(best))
                .then_with(|| {
                    window_kind_length_rank(window.kind).cmp(&window_kind_length_rank(best.kind))
                })
                .then_with(|| {
                    window
                        .used
                        .partial_cmp(&best.used)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .then_with(|| {
                    best.resets_at
                        .unwrap_or(i64::MAX)
                        .cmp(&window.resets_at.unwrap_or(i64::MAX))
                })
                .is_gt()
        });
        if better {
            lead = Some(window);
        }
    }
    let refilled = target_any && all_reset;
    let raw_shorter = lead.and_then(|lead| shorter_of(windows.clone(), lead));
    let explained = waiting.is_some()
        && (lead.is_some_and(|w| w.used >= 1.0) || raw_shorter.is_some_and(|w| w.used >= 1.0));
    let limited_beyond = current_standing == UsageStatus::Limited && !explained;
    let ordinary_allowed = verdict.and_then(|v| v.ordinary_usage_allowed);
    let shorter = if limited_beyond || lead.is_some_and(|w| w.used >= 1.0) {
        None
    } else {
        raw_shorter.map(|window| {
            let state = if window.used >= 1.0 && ordinary_allowed != Some(true) {
                ShorterState::Out
            } else if window.used > CRITICAL_FRACTION {
                ShorterState::Critical
            } else {
                ShorterState::Calm
            };
            (window, state)
        })
    };
    let longer_refilled = lead.is_some_and(|lead| {
        windows.clone().any(|(w, reset)| {
            reset
                && in_target(w)
                && (effective_span(w), window_kind_length_rank(w.kind))
                    > (effective_span(lead), window_kind_length_rank(lead.kind))
        })
    });
    let warned_elsewhere = windows.clone().any(|(w, reset)| {
        !reset
            && lead.is_none_or(|lead| !std::ptr::eq(lead, w))
            && (w.used > WARNING_FRACTION || w.binding)
    });
    let needs_attention = limited_beyond
        || (!longer_refilled && lead.is_some_and(|w| w.used > WARNING_FRACTION))
        || (current_standing == UsageStatus::Warning && !warned_elsewhere && !longer_refilled);
    UsageSummary {
        standing: current_standing,
        lead,
        shorter,
        waiting,
        refilled,
        limited_beyond,
        needs_attention,
    }
}

/// The provider's own word on an account, as last read.
#[derive(Debug, Clone, Copy)]
pub struct Verdict {
    pub status: UsageStatus,
    /// Whether ordinary use is allowed, where the provider said.
    pub ordinary_usage_allowed: Option<bool>,
    /// Unix milliseconds of the reading, where known.
    pub observed_at: Option<u64>,
}

/// How an account last read as `verdict` stands now that some of `windows`
/// may have reset since, which each comes with.
///
/// Routing turns such an account down until a used-up window has reset, and
/// so must every summary: one that was out stays out while a window it had
/// used up holds it, and until one that explains the verdict has reset. A
/// reset from before an explicit word on ordinary use doesn't.
fn standing<'a>(
    verdict: Verdict,
    mut windows: impl Iterator<Item = (&'a UsageWindow, bool)> + Clone,
) -> UsageStatus {
    let status = verdict.status;
    if matches!(status, UsageStatus::NeedsLogin | UsageStatus::Unavailable) {
        return status;
    }
    let denied = verdict.ordinary_usage_allowed == Some(false);
    if !denied && status != UsageStatus::Limited {
        return if account_windows(windows).any(|(_, reset)| reset) {
            UsageStatus::Ok
        } else {
            status
        };
    }
    if holding(windows.clone()).is_some() {
        return UsageStatus::Limited;
    }
    let lifted = windows.any(|(window, reset)| {
        reset
            && window.used >= 1.0
            && if window.kind == WindowKind::Scoped {
                !denied && model_pool(window).is_some()
            } else {
                verdict.ordinary_usage_allowed.is_none()
                    || window
                        .reset_ms()
                        .zip(verdict.observed_at)
                        .is_none_or(|(reset, said_at)| reset > said_at)
            }
    });
    if lifted {
        UsageStatus::Ok
    } else {
        UsageStatus::Limited
    }
}

/// What tells a model's own windows from those of the others.
fn model_of(window: &UsageWindow) -> &str {
    model_pool(window).unwrap_or(&window.key)
}

/// The used-up window whose reset gives an account that is out its usage
/// back, or none while no such window holds it.
///
/// An account waits for the last of its account-wide windows. One of only
/// its models' allowances is held while each model has used one up, and is
/// back with the first model whose every window has reset. A reset nobody
/// named counts as the last.
fn holding<'a>(
    windows: impl Iterator<Item = (&'a UsageWindow, bool)> + Clone,
) -> Option<&'a UsageWindow> {
    fn back(window: &UsageWindow) -> u64 {
        window.reset_ms().unwrap_or(u64::MAX)
    }
    let mut models = std::collections::BTreeMap::<&str, Option<&UsageWindow>>::new();
    for (window, reset) in account_windows(windows) {
        let model = match window.kind {
            WindowKind::Scoped => model_of(window),
            _ => "",
        };
        let last = models.entry(model).or_default();
        if window.used >= 1.0 && !reset && last.is_none_or(|last| back(window) > back(last)) {
            *last = Some(window);
        }
    }
    models
        .into_values()
        .collect::<Option<Vec<_>>>()?
        .into_iter()
        .min_by_key(|window| back(window))
}

/// How much of a window is gone, as the whole percentage every surface
/// shows. Rounded up, toward caution: 42.4% used is 43% used, or 57% left.
/// Float noise doesn't turn an exact 43% into 44%. Providers can report more
/// than the whole.
pub fn percent_used(used: f32) -> u32 {
    (used * 100.0 - 0.001).ceil().max(0.0) as u32
}

/// What is left of a window where the fraction `used` is gone: see
/// [`percent_used`]. Rounded down, so the last of a window reads as 0% while
/// some of it is left.
pub fn percent_left(used: f32) -> u32 {
    100_u32.saturating_sub(percent_used(used))
}

/// The fullest of `windows`, and of equally full windows the one that resets
/// soonest.
pub fn tightest<'a>(windows: impl IntoIterator<Item = &'a UsageWindow>) -> Option<&'a UsageWindow> {
    windows.into_iter().max_by(|left, right| {
        left.used
            .partial_cmp(&right.used)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                // Sooner resets rank higher; an unknown reset ranks last.
                let left = left.resets_at.unwrap_or(i64::MAX);
                let right = right.resets_at.unwrap_or(i64::MAX);
                right.cmp(&left)
            })
    })
}

/// The status a set of windows describes.
///
/// Only a window the whole account depends on makes it Limited: one model's
/// allowance running out leaves other models usable, which is a
/// warning about that model rather than an account that cannot work.
pub fn status_for(
    windows: &[UsageWindow],
    provider_limited: bool,
    provider_warning: bool,
) -> UsageStatus {
    let exhausted = windows
        .iter()
        .any(|window| window.kind != WindowKind::Scoped && window.used >= 1.0);
    if exhausted || provider_limited {
        return UsageStatus::Limited;
    }
    if provider_warning || windows.iter().any(|window| window.used > WARNING_FRACTION) {
        return UsageStatus::Warning;
    }
    UsageStatus::Ok
}

/// A plan identifier as a person would write it.
pub fn plan_label(plan: &str) -> String {
    match plan {
        "prolite" => "Pro Lite".into(),
        "edu_plus" => "Edu Plus".into(),
        "edu_pro" => "Edu Pro".into(),
        // Underscores identify older machine names. Otherwise preserve the
        // provider's punctuation and capitalization within its display name.
        other => humanize_words(other, &['_', ' ']),
    }
}

/// The plan a `provider`'s account is on, as the app's badge and the CLI
/// name it: its reported `subscription` identifier made legible, and for
/// Claude, the profile's `display_name` and any matching multiplier from its
/// `rate_limit_tier` (see [`claude::plan_name`]). None when nothing names
/// it; a plan is never inferred from anything else.
pub fn plan_display(
    provider: Provider,
    subscription: Option<&str>,
    display_name: Option<&str>,
    rate_limit_tier: Option<&str>,
) -> Option<String> {
    let subscription = subscription.map(plan_label);
    if provider != Provider::Claude {
        return subscription;
    }
    claude::plan_name(subscription.as_deref(), display_name, rate_limit_tier)
}

/// `weekly_scoped` as `Weekly scoped`: a provider's identifier made legible
/// for the one place it has to be shown verbatim.
pub fn humanize(identifier: &str) -> String {
    humanize_words(identifier, &['_', '-', ' '])
}

fn humanize_words(identifier: &str, separators: &[char]) -> String {
    let mut words = identifier.split(separators).filter(|word| !word.is_empty());
    let mut label = String::with_capacity(identifier.len());
    if let Some(first) = words.next() {
        let mut characters = first.chars();
        if let Some(initial) = characters.next() {
            label.extend(initial.to_uppercase());
            label.push_str(characters.as_str());
        }
    }
    for word in words {
        label.push(' ');
        label.push_str(word);
    }
    label
}

/// A window's length as a label: `5h`, `Weekly`, `3-day`. Any calendar
/// month's length is `Monthly`.
pub fn span_label(span_secs: u64) -> String {
    const HOUR: u64 = 3_600;
    const DAY: u64 = 24 * HOUR;
    match span_secs {
        seconds if seconds == 7 * DAY => "Weekly".into(),
        seconds if seconds == DAY => "Daily".into(),
        seconds if seconds % DAY == 0 => match seconds / DAY {
            28..=31 => "Monthly".into(),
            days => format!("{days}-day"),
        },
        seconds if seconds % HOUR == 0 => format!("{}h", seconds / HOUR),
        seconds => format!("{}m", seconds.div_ceil(60)),
    }
}

/// A duration until something happens, at the two most significant units:
/// `3d 4h`, `2h 14m`, `14m`, `<1m`.
pub fn format_remaining(seconds: i64) -> String {
    let seconds = seconds.max(0);
    let (days, hours, minutes) = (
        seconds / 86_400,
        seconds % 86_400 / 3_600,
        seconds % 3_600 / 60,
    );
    if days > 0 {
        if hours > 0 {
            format!("{days}d {hours}h")
        } else {
            format!("{days}d")
        }
    } else if hours > 0 {
        format!("{hours}h {minutes:02}m")
    } else if minutes > 0 {
        format!("{minutes}m")
    } else {
        "<1m".into()
    }
}

/// A moment as the reader would name it from `now`: `18:00` today,
/// `Wed 18:00` within the week, `Sep 30` beyond it, and `Jan 5, 2027` in
/// another year.
pub fn format_local_moment(unix_seconds: i64, now_seconds: i64) -> String {
    const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let (Some(moment), Some(now)) = (local_time(unix_seconds), local_time(now_seconds)) else {
        return String::new();
    };
    let clock = moment.clock();
    if moment.year == now.year && moment.day_of_year == now.day_of_year {
        clock
    } else if (unix_seconds - now_seconds).abs() < 6 * 86_400 {
        format!("{} {clock}", WEEKDAYS[moment.weekday])
    } else if moment.year != now.year {
        format!(
            "{} {}, {}",
            MONTHS[moment.month],
            moment.day,
            moment.year + 1900
        )
    } else {
        format!("{} {}", MONTHS[moment.month], moment.day)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_process_started_before_its_sign_in_was_pinned_resumes_the_same() {
        let recorded: std::collections::BTreeMap<String, String> =
            [("AGY_SETTING".to_owned(), "chosen".to_owned())].into();
        let mut pinned = recorded.clone();
        pin_credential_storage(Provider::Antigravity, &mut pinned, &mut Default::default());
        assert_ne!(pinned, recorded);
        assert!(same_execution_settings(&recorded, &pinned));
        // A recipe that turned it off is overruled, so it resumes pinned too.
        let mut refused = recorded.clone();
        refused.insert(
            crate::agent::antigravity::FILE_TOKEN_STORAGE.into(),
            "0".into(),
        );
        assert!(same_execution_settings(&refused, &pinned));
        // Anything else still counts.
        let mut changed = pinned.clone();
        changed.insert("AGY_SETTING".into(), "other".into());
        assert!(!same_execution_settings(&recorded, &changed));
    }

    #[test]
    fn a_successor_takes_the_login_current_when_it_starts() {
        let recorded: std::collections::BTreeMap<String, String> = [
            ("AGY_SETTING".to_owned(), "chosen".to_owned()),
            ("XDG_SESSION_TYPE".to_owned(), "wayland".to_owned()),
            (
                "NIRI_SOCKET".to_owned(),
                "/run/user/1000/niri.1.sock".to_owned(),
            ),
        ]
        .into();
        // A daemon started at boot has no session; a later login another socket.
        let mut restored = recorded.clone();
        restored.remove("XDG_SESSION_TYPE");
        restored.insert("NIRI_SOCKET".into(), "/run/user/1000/niri.2.sock".into());
        assert!(same_execution_settings(&recorded, &restored));
    }

    #[test]
    fn linked_home_expansion_keeps_destination_home_and_refuses_absolute_remainders() {
        use std::ffi::OsStr;
        let destination = OsStr::new("/selected-device/home");
        // The defect selected /other/account instead of the chosen device HOME.
        #[allow(clippy::join_absolute_paths, reason = "the defect this guards against")]
        let replaced = Path::new(destination).join("/other/account");
        assert_eq!(replaced, Path::new("/other/account"));
        for value in [
            "~//other/account",
            "~///other/account",
            "relative/account",
            "",
            "~/bad\0home",
        ] {
            assert!(
                expand_linked_home(value, Some(destination)).is_err(),
                "{value:?}"
            );
        }
        assert_eq!(
            expand_linked_home("~/account homes/work", Some(destination)).unwrap(),
            Path::new("/selected-device/home/account homes/work")
        );
        assert_eq!(
            expand_linked_home("/explicit/other home", None).unwrap(),
            Path::new("/explicit/other home")
        );
        assert_eq!(
            expand_linked_home("~/", Some(destination)).unwrap(),
            Path::new("/selected-device/home")
        );
        assert!(expand_linked_home("~/account", None).is_err());
        assert!(expand_linked_home("~/account", Some(OsStr::new("relative/home"))).is_err());
        // Neither UI normalization nor CLI validation may rebind the operand.
        assert_eq!(
            expand_linked_home("  ~/account homes/work  ".trim(), Some(destination)).unwrap(),
            Path::new("/selected-device/home/account homes/work")
        );
        assert!(validate_linked_home_operand("  ~/account homes/work  ").is_err());
        assert!(validate_linked_home_operand("~/account homes/work").is_ok());
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let home = OsStr::from_bytes(b"/selected-device/\xff");
            assert_eq!(
                expand_linked_home("~/account", Some(home)).unwrap(),
                Path::new(home).join("account")
            );
        }
    }

    #[test]
    fn managed_identity_requires_exact_provider_and_canonical_uuid_path() {
        let root = Path::new("/installation/accounts");
        let key = uuid::Uuid::parse_str("12345678-1234-4234-8234-123456789abc").unwrap();
        let valid = root.join("claude").join(key.hyphenated().to_string());
        assert_eq!(
            managed_home_identity(root, &valid),
            Some((Provider::Claude, key))
        );
        for path in [
            PathBuf::from("/elsewhere/claude/12345678-1234-4234-8234-123456789abc"),
            root.join("omp").join(key.hyphenated().to_string()),
            root.join("claude").join(key.simple().to_string()),
            root.join("claude/not-an-account"),
            valid.join("nested"),
        ] {
            assert_eq!(managed_home_identity(root, &path), None);
        }
    }

    #[cfg(any(feature = "host", feature = "ui"))]
    #[test]
    fn legacy_isolation_does_not_treat_an_external_system_home_as_managed() {
        let mut recipe = crate::model::LaunchRecipe::shell("/fixture".into()).unwrap();
        recipe.environment.insert(
            "CLAUDE_CONFIG_DIR".into(),
            "/external/claude/12345678-1234-4234-8234-123456789abc".into(),
        );
        assert!(launch_credential_overrides(&recipe).is_empty());
        let home = crate::instance::project_dirs()
            .unwrap()
            .data_dir()
            .join("accounts/claude/12345678-1234-4234-8234-123456789abc");
        recipe
            .environment
            .insert("CLAUDE_CONFIG_DIR".into(), home.to_string_lossy().into());
        let overrides = launch_credential_overrides(&recipe);
        assert!(overrides.contains("ANTHROPIC_API_KEY"));
        // Each of Claude's cloud providers outranks the account's login.
        for provider in [
            "ANTHROPIC_AWS",
            "ANTHROPIC_GOOGLE_CLOUD",
            "BEDROCK",
            "FOUNDRY",
            "MANTLE",
            "VERTEX",
        ] {
            let selector = format!("CLAUDE_CODE_USE_{provider}");
            assert!(overrides.contains(selector.as_str()), "{selector}");
        }
        assert!(!overrides.contains("CODEX_API_KEY"));
    }

    fn window(key: &str, kind: WindowKind, used: f32, resets_at: Option<i64>) -> UsageWindow {
        UsageWindow {
            key: key.into(),
            kind,
            label: key.into(),
            used,
            resets_at,
            span_secs: None,
            binding: false,
        }
    }

    #[test]
    fn an_account_stays_out_while_another_spent_window_is_yet_to_reset() {
        let mut usage = snapshot(vec![
            window("session", WindowKind::Session, 1.0, Some(100)),
            window("weekly", WindowKind::Weekly, 1.0, Some(500)),
        ]);
        usage.status = UsageStatus::Limited;
        for allowed in [None, Some(false)] {
            usage.ordinary_usage_allowed = allowed;
            assert_eq!(usage.summary_status(200_000), UsageStatus::Limited);
            for now in [0, 200_000] {
                assert_eq!(usage.lead_window(now).unwrap().key, "weekly");
                assert_eq!(usage.back_at(now), Some(500_000));
            }
            assert_eq!(usage.summary_status(500_000), UsageStatus::Ok);
        }
        // A window with some left never held it.
        usage.windows[1].used = 0.2;
        for allowed in [None, Some(false)] {
            usage.ordinary_usage_allowed = allowed;
            assert_eq!(usage.summary_status(200_000), UsageStatus::Ok);
        }
        // Codex can allow work with a window used up.
        usage.windows[1].used = 1.0;
        usage.ordinary_usage_allowed = Some(true);
        usage.status = UsageStatus::Warning;
        assert_eq!(usage.summary_status(0), UsageStatus::Warning);
    }

    #[test]
    fn model_pools_hold_the_account_only_while_each_has_a_spent_window() {
        let pool = |name: &str, period: &str, used, resets_at| {
            let mut window = window(
                &format!("agy:{name}:{period}"),
                WindowKind::Scoped,
                used,
                Some(resets_at),
            );
            window.label = format!("{name} · {period}");
            window
        };
        let mut usage = snapshot(vec![
            pool("Gemini", "5h", 1.0, 100),
            pool("Gemini", "weekly", 1.0, 500),
            pool("Others", "5h", 0.3, 100),
            pool("Others", "weekly", 1.0, 400),
        ]);
        usage.status = UsageStatus::Limited;
        assert_eq!(usage.summary_status(0), UsageStatus::Limited);
        // Gemini is back only at 500, so the other models are first for the
        // account's return, while summaries still lead with Gemini's week.
        assert_eq!(usage.back_at(0), Some(400_000));
        assert_eq!(usage.waiting_window(0).unwrap().key, "agy:Others:weekly");
        assert_eq!(usage.lead_window(0).unwrap().key, "agy:Gemini:weekly");
        // Whichever of Gemini's limits is asked about.
        for gemini in &usage.windows[..2] {
            assert_eq!(usage.model_back_at(gemini, 0), Some(500_000));
        }
        assert_eq!(usage.model_back_at(&usage.windows[3], 0), Some(400_000));
        assert_eq!(usage.summary_status(200_000), UsageStatus::Limited);
        assert_eq!(usage.back_at(200_000), Some(400_000));
        assert_eq!(usage.summary_status(400_000), UsageStatus::Ok);
        assert_eq!(usage.back_at(400_000), None);
        // A pool whose reset nobody named isn't the first back.
        usage.windows[3].resets_at = None;
        assert_eq!(usage.back_at(0), Some(500_000));
        assert_eq!(usage.model_back_at(&usage.windows[3], 0), None);
        usage.windows[0].resets_at = None;
        assert_eq!(usage.back_at(0), None);
        assert_eq!(usage.summary_status(0), UsageStatus::Limited);
    }

    #[test]
    fn a_model_is_back_once_its_account_and_its_own_limit_are() {
        let mut usage = snapshot(vec![
            window("weekly", WindowKind::Weekly, 1.0, Some(500)),
            window("weekly_scoped:a", WindowKind::Scoped, 1.0, Some(300)),
            window("weekly_scoped:b", WindowKind::Scoped, 1.0, Some(900)),
        ]);
        usage.status = UsageStatus::Limited;
        assert_eq!(usage.model_back_at(&usage.windows[1], 0), Some(500_000));
        assert_eq!(usage.model_back_at(&usage.windows[2], 0), Some(900_000));
        // Nothing says when a refusal with some left ends.
        usage.windows[0].used = 0.5;
        assert_eq!(usage.model_back_at(&usage.windows[1], 0), None);
    }

    /// No account that routing turns down may read as having usage, and both
    /// date its return alike.
    #[test]
    fn a_summary_never_shows_usage_on_an_account_routing_refuses() {
        let window = |kind, used, resets_at| {
            let key = match kind {
                WindowKind::Session => "codex:primary",
                WindowKind::Weekly => "codex:secondary",
                _ => "scoped:model",
            };
            window(key, kind, used, Some(resets_at))
        };
        let read = 1_000_000;
        for used in [[0.5, 0.5], [1.0, 0.5], [0.5, 1.0], [1.0, 1.0]] {
            for allowed in [None, Some(false), Some(true)] {
                for status in [UsageStatus::Ok, UsageStatus::Warning, UsageStatus::Limited] {
                    // A chat's refusal can be newer than the figures.
                    for figures in [None, Some(read - 600_000)] {
                        let mut usage = snapshot(vec![
                            window(WindowKind::Session, used[0], 1_100),
                            window(WindowKind::Weekly, used[1], 1_300),
                            window(WindowKind::Scoped, 1.0, 1_050),
                        ]);
                        usage.status = status;
                        usage.ordinary_usage_allowed = allowed;
                        usage.observed_at = read;
                        usage.codex_partial_observations.baseline = figures;
                        // The session's reset can precede the refusal too.
                        for session in [900, 1_100] {
                            usage.windows[0].resets_at = Some(session);
                            for now in [1_000_000, 1_060_000, 1_200_000, 1_400_000] {
                                let case = format!("{usage:?} at {now}");
                                let refused = routing::exhausted(&usage, now)
                                    || allowed == Some(false)
                                        && !usage.account_limit_has_reset(now);
                                let out = usage.summary_status(now) == UsageStatus::Limited;
                                assert!(out || !refused, "{case}");
                                if out {
                                    assert_eq!(
                                        usage.back_at(now),
                                        routing::back_at(&usage, now),
                                        "{case}"
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn a_reset_before_the_refusal_does_not_lift_it() {
        use serde_json::json;
        let mut usage = codex::parse_rate_limits(
            &json!({"ordinaryUsageAllowed": true, "rateLimits": {
                "primary": {"usedPercent": 100, "windowDurationMins": 300, "resetsAt": 1_100},
                "secondary": {"usedPercent": 40, "windowDurationMins": 10_080, "resetsAt": 9_000},
            }}),
            1_000_000,
        );
        let refusal = codex::parse_update(&json!({"rateLimits": {
            "rateLimitReachedType": "primary",
        }}))
        .unwrap();
        assert!(LiveReport::CodexLimits(refusal).apply(&mut usage, 1_200_000, 1_200_000));
        assert_eq!(usage.ordinary_usage_allowed, Some(false));
        assert_eq!(usage.summary_status(1_200_000), UsageStatus::Limited);
        assert_eq!(usage.back_at(1_200_000), None);

        // Nor does one of a window that had some left.
        let mut usage = snapshot(vec![
            window("session", WindowKind::Session, 0.5, Some(100)),
            window("weekly", WindowKind::Weekly, 0.9, Some(500)),
        ]);
        usage.status = UsageStatus::Limited;
        assert_eq!(usage.summary_status(200_000), UsageStatus::Limited);
        usage.windows[0].used = 1.0;
        assert_eq!(usage.summary_status(200_000), UsageStatus::Ok);
    }

    #[test]
    fn a_refusal_while_the_leading_window_has_some_left_is_beyond_it() {
        let mut usage = snapshot(vec![
            window("session", WindowKind::Session, 0.2, None),
            window("weekly", WindowKind::Weekly, 0.9, None),
        ]);
        usage.status = UsageStatus::Limited;
        assert!(usage.limited_beyond(usage.lead_window(0), 0));
        // A window used up says so itself, whichever one is shown.
        usage.windows[1].used = 1.0;
        assert!(!usage.limited_beyond(usage.lead_window(0), 0));
        assert!(!usage.limited_beyond(Some(&usage.windows[0]), 0));
    }

    #[test]
    fn lead_window_prefers_main_week_over_shorter_and_special_allowances() {
        let agy = |pool: &str, bucket: &str, period: &str, used: f32, span: u64, resets_at| {
            let mut w = window(
                &format!("agy:{pool}:{bucket}"),
                WindowKind::Scoped,
                used,
                Some(resets_at),
            );
            w.label = format!("{pool} · {period}");
            w.span_secs = Some(span);
            w
        };
        const H5: u64 = 5 * 3_600;
        const W7: u64 = 7 * 86_400;
        let usage = snapshot(vec![
            agy("Gemini Models", "gemini-5h", "5-hour", 0.94, H5, 3_300),
            agy(
                "Gemini Models",
                "gemini-weekly",
                "Weekly",
                0.69,
                W7,
                600_000,
            ),
            agy("Claude and GPT models", "3p-5h", "5-hour", 1.0, H5, 3_300),
            agy(
                "Claude and GPT models",
                "3p-weekly",
                "Weekly",
                1.0,
                W7,
                600_000,
            ),
        ]);
        // Main week leads even when 3p is 0% left and Gemini 5-hour is 6% left,
        // and neither a spent special pool nor a critical shorter limit puts
        // an account with a healthy week in "Running low" / needs_attention.
        let summary = usage.summary(0);
        let lead = summary.lead.unwrap();
        assert_eq!(lead.key, "agy:Gemini Models:gemini-weekly");
        assert_eq!(summary_label(lead), "Weekly");
        assert!(!is_special_allowance(lead));
        assert!(!summary.needs_attention);
        let shorter = usage.shorter_window(lead, 0).unwrap();
        assert_eq!(shorter.key, "agy:Gemini Models:gemini-5h");
        assert_eq!(summary_label(shorter), "5-hour");
        // Once the main week itself runs low, needs_attention turns on.
        let mut low_week = usage.clone();
        low_week.windows[1].used = 0.85;
        assert!(low_week.summary(0).needs_attention);

        // A chat on a Claude/GPT model through Antigravity leads with 3p's week.
        let special = usage
            .summary_for(
                AllowanceFocus::for_model(Provider::Antigravity, Some("claude-sonnet-4-5")),
                0,
            )
            .lead
            .unwrap();
        assert_eq!(special.key, "agy:Claude and GPT models:3p-weekly");
        assert_eq!(summary_label(special), "Claude and GPT models · Weekly");
        assert!(is_special_allowance(special));
        assert_eq!(
            usage.shorter_window(special, 0).unwrap().key,
            "agy:Claude and GPT models:3p-5h"
        );
        // Gemini model still gets Gemini week.
        assert_eq!(
            usage
                .summary_for(
                    AllowanceFocus::for_model(Provider::Antigravity, Some("gemini-3.8-flash")),
                    0,
                )
                .lead
                .unwrap()
                .key,
            "agy:Gemini Models:gemini-weekly"
        );

        // Ordered windows: main week, main 5-hour, then special pool week & 5-hour.
        let keys: Vec<&str> = usage
            .ordered_windows()
            .into_iter()
            .map(|w| w.key.as_str())
            .collect();
        assert_eq!(
            keys,
            [
                "agy:Gemini Models:gemini-weekly",
                "agy:Gemini Models:gemini-5h",
                "agy:Claude and GPT models:3p-weekly",
                "agy:Claude and GPT models:3p-5h",
            ]
        );

        // A refilled weekly window falls back to the main shorter window for
        // display, never to a special pool, and does not put the freshly
        // refilled account in needs_attention just because 5-hour is critical.
        let mut refilled = usage.clone();
        refilled.windows[1].resets_at = Some(10);
        let refilled_summary = refilled.summary(20_000);
        assert_eq!(
            refilled_summary.lead.unwrap().key,
            "agy:Gemini Models:gemini-5h"
        );
        assert!(!refilled_summary.needs_attention);
        // Once every main window has refilled, the special pool still never leads.
        refilled.windows[0].resets_at = Some(10);
        assert_eq!(refilled.lead_window(20_000), None);
        assert!(refilled.refilled(20_000));

        // A provider warning marked as binding on a shorter window below the
        // warning fraction still does not put a healthy-week account in
        // needs_attention.
        let mut binding_shorter = snapshot(vec![
            UsageWindow {
                binding: true,
                ..window("session", WindowKind::Session, 0.70, Some(3_300))
            },
            window("weekly", WindowKind::Weekly, 0.30, Some(500_000)),
        ]);
        binding_shorter.status = UsageStatus::Warning;
        assert!(!binding_shorter.summary(0).needs_attention);

        // Session exhausted with plenty of week left: lead stays Weekly, while
        // waiting_window names the session that holds the account.
        let mut claude = snapshot(vec![
            window("session", WindowKind::Session, 1.0, Some(3_300)),
            window("weekly", WindowKind::Weekly, 0.52, Some(500_000)),
            window(
                "weekly_scoped:fable",
                WindowKind::Scoped,
                1.0,
                Some(500_000),
            ),
        ]);
        claude.status = UsageStatus::Limited;
        assert_eq!(claude.lead_window(0).unwrap().key, "weekly");
        assert_eq!(claude.waiting_window(0).unwrap().key, "session");
        assert_eq!(
            claude
                .shorter_window(claude.lead_window(0).unwrap(), 0)
                .unwrap()
                .key,
            "session"
        );
        // Claude's Session window reads as "5-hour" everywhere people read it,
        // while keeping its stored label untouched for JSON/cache/phone.
        let claude_session = claude
            .shorter_window(claude.lead_window(0).unwrap(), 0)
            .unwrap();
        assert_eq!(claude_session.label, "session");
        assert_eq!(window_name(claude_session), "5-hour");
        assert_eq!(summary_label(claude_session), "5-hour");
        assert_eq!(display_window_label(claude_session), "5-hour");
        assert_eq!(
            claude_session_note(Provider::Claude, claude_session),
            Some("Claude calls this the session limit.")
        );
        assert_eq!(claude_session_note(Provider::Codex, claude_session), None);
        assert!(!claude.limited_beyond(claude.lead_window(0), 0));
        assert!(!claude.summary(0).needs_attention);
    }

    #[test]
    fn whole_percentages_survive_float_noise_and_round_toward_caution() {
        for whole in 0..=100_u16 {
            let used = f32::from(whole) / 100.0;
            assert_eq!(percent_used(used), u32::from(whole));
            assert_eq!(percent_left(used), 100 - u32::from(whole));
            // As a fraction left is turned back into one used.
            assert_eq!(percent_left(1.0 - (1.0 - used)), 100 - u32::from(whole));
        }
        assert_eq!((percent_used(0.424), percent_left(0.424)), (43, 57));
        assert_eq!((percent_used(1.2), percent_left(1.2)), (120, 0));
        assert_eq!((percent_used(-0.1), percent_left(-0.1)), (0, 100));
    }

    fn snapshot(windows: Vec<UsageWindow>) -> UsageSnapshot {
        UsageSnapshot {
            resets: Vec::new(),
            windows,
            credits: None,
            status: UsageStatus::Ok,
            ordinary_usage_allowed: None,
            observed_at: 0,
            source: UsageSource::Probe,
            plan: None,
            codex_partial_observations: Default::default(),
            codex_plan_observed_at: None,
            plan_display_name: None,
            rate_limit_tier: None,
            detail: None,
            resets_unread: None,
            key_setting: None,
            off_plan: false,
            shell_key: None,
        }
    }

    /// The provider's own choice of binding window wins even over a fuller
    /// one, because it knows which limit actually stops the next request.
    #[test]
    fn the_binding_window_is_the_providers_choice_when_it_makes_one() {
        let mut marked = window("scoped", WindowKind::Scoped, 0.4, Some(200));
        marked.binding = true;
        let usage = snapshot(vec![
            window("session", WindowKind::Session, 0.9, Some(100)),
            marked,
        ]);
        assert_eq!(usage.binding_window().unwrap().key, "scoped");
    }

    #[test]
    fn without_a_marked_window_the_fullest_then_soonest_reset_binds() {
        let usage = snapshot(vec![
            window("weekly", WindowKind::Weekly, 0.5, Some(1_000)),
            window("session", WindowKind::Session, 0.8, Some(5_000)),
            window("other", WindowKind::Other, 0.8, Some(2_000)),
            window("unknown", WindowKind::Other, 0.8, None),
        ]);
        assert_eq!(usage.binding_window().unwrap().key, "other");
        assert!(snapshot(Vec::new()).binding_window().is_none());
    }

    #[test]
    fn only_an_account_wide_window_makes_the_account_limited() {
        let scoped = window("fable", WindowKind::Scoped, 1.0, None);
        assert_eq!(
            status_for(std::slice::from_ref(&scoped), false, false),
            UsageStatus::Warning
        );
        let weekly = window("weekly", WindowKind::Weekly, 1.02, None);
        assert_eq!(
            status_for(&[scoped, weekly], false, false),
            UsageStatus::Limited
        );
        let calm = window("session", WindowKind::Session, 0.3, None);
        assert_eq!(
            status_for(std::slice::from_ref(&calm), false, false),
            UsageStatus::Ok
        );
        assert_eq!(
            status_for(std::slice::from_ref(&calm), false, true),
            UsageStatus::Warning
        );
        assert_eq!(status_for(&[calm], true, false), UsageStatus::Limited);
    }

    #[test]
    fn an_antigravity_window_names_its_model_pool() {
        let mut pooled = window("agy:Gemini Models:gemini-5h", WindowKind::Scoped, 0.2, None);
        pooled.label = "Gemini Models · 5-hour".into();
        assert_eq!(model_pool(&pooled), Some("Gemini Models"));
        assert_eq!(window_name(&pooled), "5-hour");
        // Claude's model allowances name their period first, and no pool.
        let mut fable = window("weekly_scoped:fable", WindowKind::Scoped, 0.2, None);
        fable.label = "Weekly · Fable".into();
        assert_eq!(model_pool(&fable), None);
        assert_eq!(window_name(&fable), "Weekly · Fable");
        assert!(reports_usage_limits(Provider::Antigravity));
        assert!(!reports_usage_limits(Provider::OpenCode));
        // Muse's answer without limits isn't one that it has none.
        let mut answer = snapshot(Vec::new());
        assert!(shows_usage_limits(Provider::Claude, None));
        assert!(!shows_usage_limits(Provider::Muse, [&answer]));
        answer.windows = vec![window("weekly", WindowKind::Weekly, 0.2, None)];
        assert!(shows_usage_limits(Provider::Muse, [&answer]));
        assert!(limits_expected(Provider::Antigravity));
        assert!(!limits_expected(Provider::Claude));
    }

    #[test]
    fn system_homes_resolve_like_the_clis_resolve_them() {
        let environment = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| (*value).to_owned())
            }
        };
        let claude = Account::system(Provider::Claude);
        assert_eq!(
            claude.home_directory(&environment(&[("HOME", "/home/a")])),
            Some(PathBuf::from("/home/a/.claude"))
        );
        assert_eq!(
            claude.home_directory(&environment(&[
                ("HOME", "/home/a"),
                ("CLAUDE_CONFIG_DIR", "/elsewhere")
            ])),
            Some(PathBuf::from("/elsewhere"))
        );
        // An empty variable is unset as far as the CLI is concerned.
        let codex = Account::system(Provider::Codex);
        assert_eq!(
            codex.home_directory(&environment(&[("HOME", "/home/a"), ("CODEX_HOME", "")])),
            Some(PathBuf::from("/home/a/.codex"))
        );
        assert_eq!(codex.home_directory(&environment(&[])), None);
        // Antigravity names no variable for its home, and shares Gemini's.
        let antigravity = Account::system(Provider::Antigravity);
        assert_eq!(
            antigravity.home_directory(&environment(&[("HOME", "/home/a")])),
            Some(PathBuf::from("/home/a/.gemini"))
        );
        // Its system launches resolve that home without a selector.
        assert_eq!(
            antigravity.launch_home_in(&environment(&[("HOME", "/home/a")])),
            None
        );
        // Muse keeps its login in its XDG configuration, which it too
        // resolves on its own.
        let muse = Account::system(Provider::Muse);
        assert_eq!(
            muse.home_directory(&environment(&[("HOME", "/home/a")])),
            Some(PathBuf::from("/home/a/.config/muse"))
        );
        assert_eq!(
            muse.home_directory(&environment(&[
                ("HOME", "/home/a"),
                ("XDG_CONFIG_HOME", "/config")
            ])),
            Some(PathBuf::from("/config/muse"))
        );
        assert_eq!(
            muse.launch_home_in(&environment(&[("HOME", "/home/a")])),
            Some(PathBuf::from("/home/a/.config/muse"))
        );
        assert_eq!(claude.probe_environment(), None);
        // The system Claude login exports no home of its own, so the CLI
        // reads `~/.claude.json` as in the reader's shell: an explicit
        // `CLAUDE_CONFIG_DIR=~/.claude` would have it read and write
        // `~/.claude/.claude.json` instead, a second record of who it is.
        let user = environment(&[("HOME", "/home/a")]);
        assert_eq!(claude.launch_home_in(&user), None);
        // A directory the reader started cagents with is theirs, and kept.
        let chosen = environment(&[
            ("HOME", "/home/a"),
            ("CLAUDE_CONFIG_DIR", "/home/a/claude-config"),
        ]);
        assert_eq!(
            claude.launch_home_in(&chosen),
            Some(PathBuf::from("/home/a/claude-config"))
        );
        // In a cagents terminal, the default spelled out is no choice of
        // another home, only the second record earlier cagents exported.
        for spelled in ["/home/a/.claude", "/home/a/.claude/", "/home/a//.claude"] {
            let pinned = move |name: &str| match name {
                "HOME" => Some("/home/a".to_owned()),
                "CLAUDE_CONFIG_DIR" => Some(spelled.to_owned()),
                "CAGENTS_TERMINAL_ID" => Some("terminal".to_owned()),
                _ => None,
            };
            assert_eq!(inherited_selections(&pinned), ["CLAUDE_CONFIG_DIR"]);
            assert_eq!(claude.launch_home_in(&pinned), None);
            assert_eq!(
                claude.home_directory(&pinned),
                Some(PathBuf::from("/home/a/.claude"))
            );
        }
        // Outside one it is the reader's own setting, and Codex's default
        // is never dropped.
        let own = environment(&[
            ("HOME", "/home/a"),
            ("CLAUDE_CONFIG_DIR", "/home/a/.claude"),
        ]);
        assert!(inherited_selections(&own).is_empty());
        assert_eq!(
            claude.launch_home_in(&own),
            Some(PathBuf::from("/home/a/.claude"))
        );
        let codex_default = environment(&[
            ("HOME", "/home/a"),
            ("CODEX_HOME", "/home/a/.claude"),
            ("CAGENTS_TERMINAL_ID", "terminal"),
        ]);
        assert!(inherited_selections(&codex_default).is_empty());
        // A conversation agent's process is a cagents launch as well; an
        // empty marker is none.
        for (marker, value, dropped) in [
            ("CAGENTS_AGENT_AUTHORITY", "token", true),
            ("CAGENTS_TERMINAL_ID", "", false),
        ] {
            let launched = move |name: &str| match name {
                "HOME" => Some("/home/a".to_owned()),
                "CLAUDE_CONFIG_DIR" => Some("/home/a/.claude".to_owned()),
                name if name == marker => Some(value.to_owned()),
                _ => None,
            };
            assert_eq!(!inherited_selections(&launched).is_empty(), dropped);
        }
        // A launch by this cagents of a reader who chose the default lists
        // it, so a cagents process started there keeps it too.
        let home_of =
            |name: &str| (name == "CLAUDE_CONFIG_DIR").then(|| "/home/a/.claude".to_owned());
        let declared = system_home_marker(home_of, None, home_of).unwrap();
        assert_eq!(declared, "CLAUDE_CONFIG_DIR=/home/a/.claude");
        let kept = |name: &str| match name {
            SYSTEM_HOME_MARKER => Some(declared.clone()),
            "HOME" => Some("/home/a".to_owned()),
            "CLAUDE_CONFIG_DIR" => Some("/home/a/.claude".to_owned()),
            "CAGENTS_TERMINAL_ID" => Some("terminal".to_owned()),
            _ => None,
        };
        assert!(inherited_selections(&kept).is_empty());
        assert_eq!(
            claude.launch_home_in(&kept),
            Some(PathBuf::from("/home/a/.claude"))
        );
        // A selected home is never listed as the system's, nor one the
        // spawning process was not started with - a conversation earlier
        // cagents saved with the default - and an unset one lists nothing.
        assert_eq!(
            system_home_marker(home_of, Some("CLAUDE_CONFIG_DIR=/home/a/.claude"), home_of),
            None
        );
        assert_eq!(system_home_marker(home_of, None, |_| None), None);
        assert_eq!(system_home_marker(|_| None, None, home_of), None);
        // One inherited from an account cagents selected is not.
        let selected = environment(&[
            ("HOME", "/home/a"),
            ("CLAUDE_CONFIG_DIR", "/home/a/.claude"),
            (SELECTION_MARKER, "CLAUDE_CONFIG_DIR=/home/a/.claude"),
        ]);
        assert_eq!(claude.launch_home_in(&selected), None);
        // Codex keeps its login in its home either way.
        assert_eq!(
            codex.launch_home_in(&user),
            Some(PathBuf::from("/home/a/.codex"))
        );
        // Every other home is the account's own and always exported.
        let linked = Account::linked(
            Provider::Claude,
            uuid::Uuid::from_u128(2),
            "/home/a/.claude-work".into(),
        );
        assert_eq!(
            linked.launch_home_in(&user),
            Some(PathBuf::from("/home/a/.claude-work"))
        );
        let key = uuid::Uuid::from_u128(1);
        let managed = Account::managed(Provider::Codex, key, "/data/accounts/codex/1".into());
        assert_eq!(
            managed.probe_environment(),
            Some(("CODEX_HOME", PathBuf::from("/data/accounts/codex/1")))
        );
        assert_ne!(managed.id(), codex.id());
        assert_eq!(codex.id().as_str(), "codex/system");
        assert_eq!(
            managed.id().as_str(),
            "codex/00000000-0000-0000-0000-000000000001"
        );
        // The same key under a differently spelled data directory is still
        // the same account.
        assert_eq!(
            Account::managed(Provider::Codex, key, "/elsewhere".into()).id(),
            managed.id()
        );
        assert_ne!(managed.lock_name(), codex.lock_name());
        assert!(!managed.is_system() && codex.is_system());
    }

    /// A launch on the system Claude login unsets the home variable rather
    /// than leaving it out, so a daemon started with its own
    /// `CLAUDE_CONFIG_DIR` cannot hand it on and split the login's record
    /// from the one its probe reads. Every other binding replaces the last.
    #[test]
    fn a_launch_binds_the_home_its_account_resolves_whatever_spawns_it() {
        let environment = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| (*value).to_owned())
            }
        };
        let user = environment(&[("HOME", "/home/a")]);
        let chosen = environment(&[("HOME", "/home/a"), ("CLAUDE_CONFIG_DIR", "/chosen")]);
        let recipe = || crate::model::LaunchRecipe {
            program: "claude".into(),
            arguments: Vec::new(),
            working_directory: "/".into(),
            environment: [("CLAUDE_CONFIG_DIR".into(), "/home/a/.claude".into())].into(),
            unset_environment: ["ANTHROPIC_API_KEY".into()].into(),
        };
        let bound = |account: &Account, environment: &dyn Fn(&str) -> Option<String>| {
            let mut recipe = recipe();
            account.bind_home_in(&mut recipe, environment).unwrap();
            (recipe.environment, recipe.unset_environment)
        };
        let system = Account::system(Provider::Claude);
        assert_eq!(
            bound(&system, &user),
            (
                Default::default(),
                ["ANTHROPIC_API_KEY".into(), "CLAUDE_CONFIG_DIR".into()].into()
            )
        );
        assert_eq!(
            bound(&system, &chosen),
            (
                [("CLAUDE_CONFIG_DIR".into(), "/chosen".into())].into(),
                ["ANTHROPIC_API_KEY".into()].into()
            )
        );
        // Moving a system launch onto another account exports its home
        // instead of leaving the default unset.
        let linked = Account::linked(
            Provider::Claude,
            uuid::Uuid::from_u128(2),
            "/home/a/.claude-work".into(),
        );
        let mut moved = recipe();
        system.bind_home_in(&mut moved, &user).unwrap();
        linked.bind_home_in(&mut moved, &user).unwrap();
        assert_eq!(
            (moved.environment, moved.unset_environment),
            (
                [("CLAUDE_CONFIG_DIR".into(), "/home/a/.claude-work".into())].into(),
                ["ANTHROPIC_API_KEY".into()].into()
            )
        );
        // Codex keeps its login in its home, which it always exports.
        let (environment, unset) = bound(&Account::system(Provider::Codex), &user);
        assert_eq!(
            environment.get("CODEX_HOME").map(String::as_str),
            Some("/home/a/.codex")
        );
        assert!(!unset.contains("CODEX_HOME"));
    }

    /// Regression for #520: a cagents process started from inside a
    /// conversation or terminal on a chosen account inherited that account's
    /// home and took it for the system account.
    #[test]
    fn the_system_account_is_never_a_home_cagents_selected() {
        let environment = |pairs: Vec<(&'static str, String)>| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| value.clone())
            }
        };
        let key = uuid::Uuid::new_v4();
        let chosen_codex = format!("/data/cagents/accounts/codex/{key}");
        let chosen_claude = format!("/data-dev/cagents-dev/accounts/claude/{key}/");
        assert!(is_account_namespace(
            Provider::Codex,
            Path::new(&chosen_codex)
        ));
        assert!(is_account_namespace(
            Provider::Claude,
            Path::new(&chosen_claude)
        ));
        // Only that exact shape, for that provider.
        for (provider, path) in [
            (Provider::Claude, chosen_codex.clone()),
            (Provider::Codex, format!("/data/accounts/codex/{key}/sub")),
            (Provider::Codex, format!("/data/homes/codex/{key}")),
            (Provider::Codex, "/data/accounts/codex/not-a-key".into()),
            (Provider::Codex, "/home/a/.codex".into()),
        ] {
            assert!(!is_account_namespace(provider, Path::new(&path)), "{path}");
        }

        // A daemon started by `cagents` in an agent's shell on a chosen
        // Codex account, with the reader's own Claude directory.
        let inherited = environment(vec![
            ("HOME", "/home/a".into()),
            ("CODEX_HOME", chosen_codex.clone()),
            ("CLAUDE_CONFIG_DIR", "/home/a/work-claude".into()),
        ]);
        assert_eq!(inherited_selections(&inherited), ["CODEX_HOME"]);
        let codex = Account::system(Provider::Codex);
        let claude = Account::system(Provider::Claude);
        assert_eq!(
            codex.home_directory(&inherited),
            Some(PathBuf::from("/home/a/.codex"))
        );
        // A directory the reader chose themselves is still their default.
        assert_eq!(
            claude.home_directory(&inherited),
            Some(PathBuf::from("/home/a/work-claude"))
        );

        // A terminal or conversation on a linked account lists the homes
        // cagents selected for it. The reader's own directory, pinned for
        // the system account, is not listed and stays their default; a home
        // the reader exported after cagents selected one is theirs too.
        let launched = |codex_home: &str| {
            environment(vec![
                ("HOME", "/home/a".into()),
                (SELECTION_MARKER, "CODEX_HOME=/home/a/linked-codex".into()),
                ("CODEX_HOME", codex_home.into()),
                ("CLAUDE_CONFIG_DIR", "/home/a/own-claude".into()),
            ])
        };
        assert_eq!(
            inherited_selections(&launched("/home/a/linked-codex")),
            ["CODEX_HOME"]
        );
        assert_eq!(
            codex.home_directory(&launched("/home/a/linked-codex")),
            Some(PathBuf::from("/home/a/.codex"))
        );
        assert_eq!(
            claude.home_directory(&launched("/home/a/linked-codex")),
            Some(PathBuf::from("/home/a/own-claude"))
        );
        assert!(inherited_selections(&launched("/home/a/exported")).is_empty());
        // Nothing inherited, nothing dropped.
        assert!(inherited_selections(&environment(vec![("HOME", "/home/a".into())])).is_empty());
    }

    /// The binaries forget an inherited selection before anything reads the
    /// environment, so every daemon, window and terminal they start inherits
    /// the reader's own default instead.
    #[test]
    fn a_cagents_process_forgets_an_inherited_account_selection() {
        const CHILD: &str = "CAGENTS_TEST_DETACH_SELECTIONS";
        if std::env::var_os(CHILD).is_none() {
            let key = uuid::Uuid::new_v4();
            // Preserve the caller's scope; override only these fixture inputs.
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "account::tests::a_cagents_process_forgets_an_inherited_account_selection",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env(CHILD, "1")
                .env("HOME", "/home/a")
                .env("CODEX_HOME", format!("/data/accounts/codex/{key}"))
                .env("CLAUDE_CONFIG_DIR", "/home/a/own-claude")
                .env(SELECTION_MARKER, "CLAUDE_CONFIG_DIR=/home/a/other")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stdout)
            );
            return;
        }
        // SAFETY: the harness runs this child with a single test thread, and
        // nothing else in it reads the environment concurrently.
        unsafe { detach_inherited_selections() };
        assert_eq!(std::env::var_os("CODEX_HOME"), None);
        assert_eq!(std::env::var_os(SELECTION_MARKER), None);
        assert_eq!(
            std::env::var("CLAUDE_CONFIG_DIR").as_deref(),
            Ok("/home/a/own-claude")
        );
        assert_eq!(
            Account::system(Provider::Codex).resolved_home(),
            Some(PathBuf::from("/home/a/.codex"))
        );
    }

    #[test]
    fn a_login_is_the_same_only_when_both_sides_name_one_address() {
        let identity = |email: Option<&str>, organization: Option<&str>| Identity {
            email: email.map(str::to_owned),
            organization: organization.map(str::to_owned),
            plan: None,
            disputed_by: None,
            sign_in_name: None,
        };
        let work = identity(Some("Me@Example.com"), Some("Acme"));
        assert!(work.same_login(&identity(Some("me@example.com "), Some("Acme"))));
        assert!(work.same_login(&identity(Some("me@example.com"), None)));
        assert!(!work.same_login(&identity(Some("me@example.com"), Some("Personal"))));
        assert!(!work.same_login(&identity(Some("you@example.com"), Some("Acme"))));
        assert!(!identity(None, None).same_login(&identity(None, None)));
        // A login whose records disagree claims an address, but is not known
        // to be it.
        let disputed = Identity {
            disputed_by: Some("other@example.com".into()),
            ..identity(Some("me@example.com"), Some("Acme"))
        };
        assert!(disputed.claims_same_login(&work) && work.claims_same_login(&disputed));
        assert!(!disputed.same_login(&work) && !work.same_login(&disputed));
    }

    /// A dispute is kept wherever an identity is recorded, and the daemon's
    /// binary wire carries an identity exactly as before it existed.
    #[test]
    fn a_dispute_is_recorded_but_leaves_the_binary_wire_as_it_was() {
        #[derive(Serialize, Deserialize, PartialEq, Debug)]
        struct Before {
            email: Option<String>,
            organization: Option<String>,
            plan: Option<String>,
        }
        let disputed = Identity {
            email: Some("me@example.com".into()),
            organization: None,
            plan: Some("max".into()),
            disputed_by: Some("other@example.com".into()),
            sign_in_name: None,
        };
        let before = Before {
            email: disputed.email.clone(),
            organization: None,
            plan: disputed.plan.clone(),
        };
        let wire = postcard::to_allocvec(&disputed).unwrap();
        assert_eq!(wire, postcard::to_allocvec(&before).unwrap());
        assert_eq!(
            postcard::from_bytes::<Identity>(&wire).unwrap(),
            Identity {
                disputed_by: None,
                ..disputed.clone()
            }
        );
        let record = serde_json::to_value(&disputed).unwrap();
        assert_eq!(record["disputed_by"], "other@example.com");
        assert_eq!(
            serde_json::from_value::<Identity>(record).unwrap(),
            disputed
        );
        // A record written before disputes existed, or of an undisputed
        // login, reads as undisputed, and is written as it was.
        let undisputed = serde_json::to_value(&before).unwrap();
        let identity = serde_json::from_value::<Identity>(undisputed.clone()).unwrap();
        assert_eq!(identity.disputed_by, None);
        assert_eq!(serde_json::to_value(&identity).unwrap(), undisputed);
        assert_eq!(
            serde_json::from_value::<Identity>(serde_json::json!({})).unwrap(),
            Identity::default()
        );
    }

    /// An address that only names a login goes wherever an identity is recorded,
    /// past a release that doesn't know of it, and settles nothing.
    #[test]
    fn a_sign_in_address_names_a_login_and_never_compares_as_one() {
        let named = Identity {
            sign_in_name: Some(SignInName::Address("me@example.test".into())),
            plan: Some("pro".into()),
            ..Identity::default()
        };
        assert_eq!(named.address(), Some("me@example.test"));
        assert!(!named.same_login(&named) && !named.claims_same_login(&named));
        assert!(!resets::may_act_for(Some(&named), Some(&named)));
        let record = serde_json::to_value(&named).unwrap();
        assert_eq!(
            record,
            serde_json::json!({
                "email": null, "organization": null, "plan": "pro",
                "sign_in_address": "me@example.test",
            })
        );
        assert_eq!(
            serde_json::from_value::<Identity>(record.clone()).unwrap(),
            named
        );
        /// An identity as earlier releases read and write it.
        #[derive(Serialize, Deserialize)]
        struct Before {
            email: Option<String>,
            organization: Option<String>,
            plan: Option<String>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            disputed_by: Option<String>,
        }
        let before = serde_json::from_value::<Before>(record).unwrap();
        assert_eq!(before.email, None);
        let rewritten =
            serde_json::from_value::<Identity>(serde_json::to_value(before).unwrap()).unwrap();
        assert_eq!(rewritten.address(), None);
        assert_eq!(rewritten.plan.as_deref(), Some("pro"));

        // The binary wire has no place for it, so a report folds it in.
        let sent = |identity: &Identity| {
            postcard::from_bytes::<Identity>(&postcard::to_allocvec(identity).unwrap()).unwrap()
        };
        assert_eq!(sent(&named).address(), None);
        let told = sent(&named.clone().named());
        assert_eq!(told.email.as_deref(), Some("me@example.test"));
        // The address a CLI reports is the better one.
        let reported = Identity {
            email: Some("reported@example.test".into()),
            ..named
        };
        assert_eq!(reported.address(), Some("reported@example.test"));
        assert_eq!(
            reported.named().email.as_deref(),
            Some("reported@example.test")
        );
    }

    #[test]
    fn a_login_to_services_is_named_by_them() {
        let signed_in_to = |services: &[&str]| Identity {
            sign_in_name: Some(SignInName::Services(
                services.iter().map(|id| (*id).to_owned()).collect(),
            )),
            ..Identity::default()
        };
        let name = |services: &[&str]| signed_in_to(services).short_services();
        assert_eq!(name(&["openai"]).as_deref(), Some("OpenAI"));
        assert_eq!(
            name(&["Z.AI Coding-Plan", "https://ai.example.test/"]).as_deref(),
            Some("ai.example.test, Z.AI Coding-Plan")
        );
        assert_eq!(
            name(&["openai", "anthropic"]).as_deref(),
            Some("Anthropic, OpenAI")
        );
        let many = ["xai", "openai", "google", "gemini", "anthropic"];
        assert_eq!(name(&many).as_deref(), Some("Anthropic, Google +2"));

        let login = signed_in_to(&many);
        assert_eq!(login.address(), None);
        assert!(!login.same_login(&login));
        let record = serde_json::to_value(&login).unwrap();
        assert_eq!(record["sign_in_services"], serde_json::json!(many));
        assert!(record.get("sign_in_address").is_none());
        assert_eq!(serde_json::from_value::<Identity>(record).unwrap(), login);
        // A report has nowhere but its account's label for them.
        assert_eq!(login.named(), Identity::default());
    }

    #[test]
    fn antigravity_accounts_on_one_address_are_told_apart() {
        let own = Account::system(Provider::Antigravity);
        let managed = [1, 2].map(|key| {
            let key = uuid::Uuid::from_u128(key);
            Account::managed(Provider::Antigravity, key, format!("/homes/{key}").into())
        });
        let linked = Account::linked(
            Provider::Antigravity,
            uuid::Uuid::from_u128(3),
            "/work/.gemini".into(),
        );
        let hint = |account: &Account, sharing: &[&Account]| {
            shared_address_hint(account, sharing.iter().copied())
        };
        let [first, second] = &managed;
        assert_eq!(hint(&own, &[&own]), None);
        assert_eq!(hint(first, &[first]), None);
        // The CLI's own login says so, which leaves a single other alone.
        assert_eq!(hint(&own, &[&own, first]).as_deref(), Some("Own login"));
        assert_eq!(hint(first, &[&own, first]), None);
        let all = [&own, first, &linked, second];
        assert_eq!(hint(first, &all).as_deref(), Some("Account 1"));
        assert_eq!(hint(second, &all).as_deref(), Some("Account 2"));
        assert_eq!(hint(&linked, &all), None);
        let claude = Account::system(Provider::Claude);
        assert_eq!(hint(&claude, &[&claude, &claude]), None);
    }

    #[test]
    fn one_allowance_resets_once_and_only_running_windows_are_compared() {
        let window = |key: &str, kind: WindowKind, resets_at: Option<i64>| UsageWindow {
            key: key.into(),
            kind,
            label: String::new(),
            used: 0.5,
            resets_at,
            span_secs: None,
            binding: false,
        };
        let snapshot = |windows: Vec<UsageWindow>| {
            let mut snapshot = UsageSnapshot::state(UsageStatus::Ok, "", 0);
            snapshot.windows = windows;
            snapshot
        };
        let now = 1_000_000;
        let weekly = |resets_at: i64| window("weekly_all", WindowKind::Weekly, Some(resets_at));
        let week = snapshot(vec![
            window("session", WindowKind::Session, Some(now + 60)),
            weekly(now + 86_400),
        ]);
        // Reported a moment apart, or rounded: one allowance.
        assert!(!week.separate_allowance(&snapshot(vec![weekly(now + 86_400 + 1_800)]), now));
        assert!(week.separate_allowance(&snapshot(vec![weekly(now + 3 * 86_400)]), now));
        // The session window says nothing about the weekly allowance.
        let session = window("session", WindowKind::Session, Some(now + 9_000));
        assert!(!week.separate_allowance(&snapshot(vec![session]), now));
        // A window that has already reset is a figure from before it.
        assert!(!week.separate_allowance(&snapshot(vec![weekly(now - 3 * 86_400)]), now));
        // Another weekly window of the same login - one model's, listed
        // first by one report - resets on its own schedule, and is compared
        // only with itself.
        let model = |resets_at: i64| window("weekly_opus", WindowKind::Weekly, Some(resets_at));
        let listed = snapshot(vec![model(now + 5 * 86_400), weekly(now + 86_400)]);
        assert!(!week.separate_allowance(&listed, now));
        assert!(!listed.separate_allowance(&week, now));
        assert!(listed.separate_allowance(&snapshot(vec![model(now + 86_400)]), now));
    }

    #[test]
    fn a_typed_label_is_trimmed_bounded_and_single_line() {
        assert_eq!(clean_label("  Work  "), Some("Work".into()));
        assert_eq!(clean_label("a\nb\tc"), Some("a b c".into()));
        assert_eq!(clean_label(" \n "), None);
        assert_eq!(
            clean_label(&"x".repeat(200)).map(|label| label.chars().count()),
            Some(LABEL_LIMIT)
        );
    }

    #[test]
    fn durations_read_at_their_two_most_significant_units() {
        assert_eq!(format_remaining(-5), "<1m");
        assert_eq!(format_remaining(59), "<1m");
        assert_eq!(format_remaining(14 * 60 + 59), "14m");
        assert_eq!(format_remaining(2 * 3_600 + 14 * 60), "2h 14m");
        assert_eq!(format_remaining(2 * 3_600 + 4 * 60), "2h 04m");
        assert_eq!(format_remaining(3 * 86_400 + 4 * 3_600 + 59), "3d 4h");
        assert_eq!(format_remaining(2 * 86_400), "2d");
    }

    #[test]
    fn labels_are_legible_without_a_table_of_every_identifier() {
        assert_eq!(humanize("weekly_scoped"), "Weekly scoped");
        assert_eq!(humanize("max"), "Max");
        assert_eq!(humanize(""), "");
        assert_eq!(plan_label("prolite"), "Pro Lite");
        assert_eq!(plan_label("team"), "Team");
        assert_eq!(plan_label("Max 20x"), "Max 20x");
        assert_eq!(plan_label("Ultra"), "Ultra");
        assert_eq!(plan_label("Fixture-Horizon 37x"), "Fixture-Horizon 37x");
        // Claude's profile name and matching tier make its badge; another
        // provider's plan is its own identifier, and nothing names no plan.
        assert_eq!(
            plan_display(
                Provider::Claude,
                Some("max"),
                Some("Max"),
                Some("default_claude_max_20x")
            )
            .as_deref(),
            Some("Max 20x")
        );
        assert_eq!(
            plan_display(
                Provider::Codex,
                Some("prolite"),
                Some("ignored"),
                Some("default_claude_max_20x")
            )
            .as_deref(),
            Some("Pro Lite")
        );
        assert_eq!(plan_display(Provider::Claude, None, None, None), None);
        assert_eq!(plan_display(Provider::Codex, None, Some("Pro"), None), None);
        assert_eq!(span_label(300 * 60), "5h");
        assert_eq!(span_label(10_080 * 60), "Weekly");
        for (days, label) in [
            (3, "3-day"),
            (14, "14-day"),
            (28, "Monthly"),
            (30, "Monthly"),
            (31, "Monthly"),
            (90, "90-day"),
        ] {
            assert_eq!(span_label(days * 86_400), label);
        }
        assert_eq!(span_label(90), "2m");
    }

    #[test]
    fn money_is_written_in_its_currency() {
        let money = |minor, exponent, currency: &str| Money {
            minor,
            exponent,
            currency: currency.into(),
        };
        assert_eq!(money(1_234, 2, "USD").to_string(), "$12.34");
        assert_eq!(money(5, 2, "USD").to_string(), "$0.05");
        assert_eq!(money(-250, 2, "EUR").to_string(), "-€2.50");
        assert_eq!(money(7, 0, "JPY").to_string(), "7 JPY");
        let credits = Credits {
            enabled: true,
            unlimited: false,
            used: Some(money(1_000, 2, "USD")),
            limit: Some(money(5_000, 2, "USD")),
            balance: None,
            used_fraction: Some(0.2),
        };
        assert_eq!(credits.summary(), "$10.00 of $50.00 used");
        let off = Credits {
            enabled: false,
            ..credits.clone()
        };
        assert_eq!(off.summary(), "Off");
    }

    /// Codex reports its credit balance as a bare decimal count of credits.
    #[test]
    fn a_credit_balance_is_whole_credits() {
        let left = |balance: &str| {
            Credits {
                enabled: true,
                unlimited: false,
                used: None,
                limit: None,
                balance: Some(balance.into()),
                used_fraction: None,
            }
            .summary()
        };
        assert_eq!(left("23292.7457325000"), "23,293 credits left");
        assert_eq!(left("1234567"), "1,234,567 credits left");
        assert_eq!(left("999.4"), "999 credits left");
        assert_eq!(left("12.50"), "13 credits left");
        assert_eq!(left("1"), "1 credit left");
        assert_eq!(left("0.2"), "Under 1 credit left");
        assert_eq!(left("0"), "0 credits left");
        assert_eq!(left("-3.6"), "-4 credits left");
        assert_eq!(left("$12.34"), "$12.34 left");
    }

    #[test]
    fn a_moment_is_named_relative_to_today() {
        let now = 1_790_119_800;
        assert_eq!(format_local_moment(now, now).len(), 5);
        let later_this_week = format_local_moment(now + 3 * 86_400, now);
        assert!(
            later_this_week.len() == 9,
            "{later_this_week:?} should be a weekday and a clock"
        );
        let next_month = format_local_moment(now + 30 * 86_400, now);
        assert!(next_month.starts_with("Oct"), "{next_month:?}");
        assert!(!next_month.contains(','), "{next_month:?}");
        // Without its year, a day of another reads as this year's.
        let next_year = format_local_moment(now + 365 * 86_400, now);
        assert!(
            next_year.starts_with("Sep 2") && next_year.ends_with(", 2027"),
            "{next_year:?}"
        );
        assert!(format_local_moment(now - 365 * 86_400, now).ends_with(", 2025"));
    }

    #[test]
    fn a_reading_on_a_key_keeps_only_its_settings_name_and_the_plan() {
        let mut usage = snapshot(vec![window("five_hour", WindowKind::Session, 1.0, None)]);
        assert!(
            serde_json::to_value(&usage)
                .unwrap()
                .get("key_setting")
                .is_none(),
            "an account without a key is saved as it was before"
        );
        usage.plan = Some("max".into());
        usage.status = UsageStatus::Limited;
        usage.observed_at = 5;
        usage.charge_to_setting("ANTHROPIC_API_KEY");
        assert_eq!(usage.status, UsageStatus::Unavailable);
        assert_eq!(usage.observed_at, 5);
        assert_eq!(usage.plan.as_deref(), Some("max"));
        assert!(usage.windows.is_empty());

        let mut stored = serde_json::to_value(&usage).unwrap();
        assert_eq!(
            serde_json::from_value::<UsageSnapshot>(stored.clone()).unwrap(),
            usage
        );
        // One that an older cagents saved says nothing about a key.
        stored.as_object_mut().unwrap().remove("key_setting");
        let older: UsageSnapshot = serde_json::from_value(stored).unwrap();
        assert_eq!(older.key_setting, None);

        // A conversation's figures don't bring the plan's limits back.
        let before = usage.clone();
        let report = LiveReport::Claude(claude::LiveUpdate {
            windows: vec![window("five_hour", WindowKind::Session, 0.4, None)],
            status: None,
        });
        assert!(!report.apply(&mut usage, 10, 10));
        assert_eq!(usage, before);
    }

    /// A report older than the reading is dropped, however slightly - unless
    /// the reading is stamped past any drift of the present, which only a
    /// clock set back leaves behind.
    #[test]
    fn a_live_report_never_rewinds_a_newer_reading() {
        const NOW: u64 = 1_790_000_000_000;
        let report = || {
            LiveReport::Claude(claude::LiveUpdate {
                windows: vec![window("five_hour", WindowKind::Session, 0.4, None)],
                status: None,
            })
        };
        let reading = |observed_at| UsageSnapshot {
            resets: Vec::new(),
            windows: vec![window("five_hour", WindowKind::Session, 0.1, None)],
            credits: None,
            status: UsageStatus::Ok,
            ordinary_usage_allowed: None,
            observed_at,
            source: UsageSource::Probe,
            plan: Some("max".into()),
            codex_partial_observations: Default::default(),
            codex_plan_observed_at: None,
            plan_display_name: None,
            rate_limit_tier: None,
            detail: None,
            resets_unread: None,
            key_setting: None,
            off_plan: false,
            shell_key: None,
        };

        let mut newer = reading(NOW);
        assert!(!report().apply(&mut newer, NOW - 1, NOW));
        assert_eq!(newer, reading(NOW));
        // However much older: the drift allowed is the reading's from the
        // present, not the report's from the reading.
        assert!(!report().apply(&mut newer, NOW - 10 * schedule::CLOCK_SLACK, NOW));
        assert_eq!(newer, reading(NOW));

        let mut older = reading(NOW - 1);
        assert!(report().apply(&mut older, NOW, NOW));
        assert_eq!(older.observed_at, NOW);
        assert_eq!(older.source, UsageSource::Live);
        assert_eq!(older.plan.as_deref(), Some("max"));
        assert!((older.windows[0].used - 0.4).abs() < 1e-6);

        // Stamped an hour ahead of a present that has not reached it.
        let mut ahead = reading(NOW + 3_600_000);
        assert!(report().apply(&mut ahead, NOW, NOW));
        assert_eq!(ahead.observed_at, NOW);

        let login = LiveReport::CodexLogin(codex::LoginUpdate {
            chatgpt: true,
            plan: None,
        });
        let mut untouched = reading(NOW - 1);
        assert!(!login.apply(&mut untouched, NOW, NOW));
        assert_eq!(untouched, reading(NOW - 1));
    }
}
