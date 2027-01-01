//! The permission ceiling a hosted agent places on the agents it starts.
//!
//! An agent never grants a child more than it has itself: a child's
//! permission mode and sandbox are equal to or stricter than its spawning
//! session's. Within one provider modes compare exactly. Across providers they
//! compare on a coarse [`Tier`], which each mode reaches by what it lets the
//! agent do without asking anyone. A mode this module cannot rank is refused
//! for an agent caller; a session whose own mode it cannot confirm or rank
//! counts as [`Tier::Ask`]. A person's own connection has no ceiling.

use crate::agent::{Provider, claude::READ_ONLY};

#[cfg(feature = "host")]
mod claude_live;
mod launched;
#[cfg(feature = "host")]
#[doc(hidden)]
pub use claude_live::read_regular_settings_bounded;
#[cfg(feature = "host")]
pub use claude_live::{ClaudeLine, LiveModeOutcome, claude_terminal_mode, read_claude_line};
pub use launched::LaunchedCeiling;

/// What an agent may do without anyone approving it, from strictest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tier {
    /// It reads; edits and commands need approval or cannot happen.
    ReadOnly,
    /// Edits or commands need approval.
    Ask,
    /// Edits apply without asking; risky commands still ask, or stay inside
    /// a sandbox.
    AutoEdit,
    /// Edits and the commands the agent judges safe run without asking or a
    /// sandbox; only irreversible ones still ask.
    AutoRun,
    /// Nothing asks.
    Full,
}

/// Provider-independent permission levels accepted by `--permission-mode` /
/// `--permissions`. Each level translates to a provider's concrete launch mode
/// (never escalating silently when a provider has no mode for that level) and
/// then passes through [`Ceiling::child`] unchanged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortablePermission {
    /// Read/explore only, whatever the person's settings allow where the
    /// provider can say so, and within any read-only agent's own mode.
    ReadOnly,
    /// Ask before edits and commands.
    Ask,
    /// Apply edits automatically; ask before or sandbox commands.
    Edit,
    /// Nothing asks (`bypassPermissions`, `never/danger-full-access`, `yolo`).
    Full,
}

impl PortablePermission {
    /// All portable level names, from strictest to loosest.
    pub const NAMES: [&'static str; 4] = ["read-only", "ask", "edit", "full"];

    /// Parses one of [`Self::NAMES`] (case-insensitive).
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "read-only" => Some(Self::ReadOnly),
            "ask" => Some(Self::Ask),
            "edit" => Some(Self::Edit),
            "full" => Some(Self::Full),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::Ask => "ask",
            Self::Edit => "edit",
            Self::Full => "full",
        }
    }

    pub fn tier(self) -> Tier {
        match self {
            Self::ReadOnly => Tier::ReadOnly,
            Self::Ask => Tier::Ask,
            Self::Edit => Tier::AutoEdit,
            Self::Full => Tier::Full,
        }
    }

    /// Resolves this portable level to `provider`'s concrete spec mode, or
    /// refuses when `provider` has no matching mode rather than silently
    /// escalating to a looser one.
    pub fn resolve(self, provider: Provider) -> Result<&'static str, String> {
        match (self, provider) {
            (Self::ReadOnly, Provider::Claude) => Ok(READ_ONLY),
            (Self::ReadOnly, Provider::Antigravity) => Ok("plan"),
            (Self::ReadOnly, Provider::Codex) => Ok("untrusted/read-only"),
            (Self::ReadOnly, Provider::Muse) => Ok(crate::agent::muse::READ_ONLY),
            (Self::ReadOnly, Provider::Omp | Provider::OpenCode | Provider::Vibe) => Err(format!(
                "{} has no read-only permission mode; choose {}",
                provider.label(),
                provider.permission_mode_choices()
            )),
            (Self::Ask, Provider::Claude | Provider::Antigravity | Provider::Vibe) => Ok("default"),
            (Self::Ask, Provider::OpenCode) => Err(format!(
                "{} has no permission mode that always asks; choose {}",
                provider.label(),
                provider.permission_mode_choices()
            )),
            (Self::Ask, Provider::Codex) => Ok("untrusted/workspace-write"),
            (Self::Ask, Provider::Muse) => Ok("manual"),
            (Self::Ask, Provider::Omp) => Ok("always-ask"),
            (Self::Edit, Provider::Claude | Provider::Antigravity | Provider::Vibe) => {
                Ok("acceptEdits")
            }
            (Self::Edit, Provider::Codex) => Ok("on-request/workspace-write"),
            (Self::Edit, Provider::Omp) => Ok("write"),
            (Self::Edit, Provider::Muse | Provider::OpenCode) => Err(format!(
                "{} has no edit-only permission mode; choose {}",
                provider.label(),
                provider.permission_mode_choices()
            )),
            (
                Self::Full,
                Provider::Claude | Provider::Antigravity | Provider::Muse | Provider::Vibe,
            ) => Ok("bypassPermissions"),
            (Self::Full, Provider::Codex) => Ok("never/danger-full-access"),
            (Self::Full, Provider::Omp) => Ok("yolo"),
            (Self::Full, Provider::OpenCode) => Err(format!(
                "{} has no full-access permission mode; choose {}",
                provider.label(),
                provider.permission_mode_choices()
            )),
        }
    }
}

/// Claude's modes, which an ACP agent also names its own by, from strictest.
///
/// `dontAsk/read-only` is no mode of Claude Code's but the options cagents
/// launches an agent with ([`crate::agent::claude::READ_ONLY_OPTIONS`]). They
/// leave it no tool that acts, whatever the settings allow, and `plan` still
/// runs what the settings allow, so it ranks below `plan`. Its process reports
/// `dontAsk`, and counts as that.
///
/// `dontAsk` runs only what the settings already allow and denies the rest
/// where `default` would ask, so it allows no more than `default` without
/// anyone approving it, and never asks. `auto` approves edits and the commands
/// it judges safe, outside any sandbox, and still stops before irreversible
/// ones, so it allows more than `acceptEdits` and less than
/// `bypassPermissions`. Muse's "Ask for approval only when the action
/// requires it" is its `auto`: the agent, not a sandbox, decides what asks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Claude {
    ReadOnly,
    Plan,
    DontAsk,
    Default,
    AcceptEdits,
    Auto,
    BypassPermissions,
}

/// Codex's approval policy. `on-request` and `on-failure` both run a command
/// in the sandbox without asking and ask before leaving it, so they rank
/// equally.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Approval {
    Untrusted,
    OnRequest,
    OnFailure,
    Never,
}

/// Codex's sandbox, from strictest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Sandbox {
    ReadOnly,
    WorkspaceWrite,
    DangerFullAccess,
}

/// Oh My Pi's approval modes, its `tools.approvalMode`, from strictest. Each
/// approves the tools of its tier and those below without asking, and asks
/// before the rest: `always-ask` approves only reading tools, `write` also
/// the tools that write, such as edits, and `yolo` every tool, commands
/// included.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Omp {
    AlwaysAsk,
    Write,
    Yolo,
}

/// The meaning of an ACP agent's bypass, which Antigravity takes as a switch
/// rather than a mode.
const BYPASS: &str = "bypassPermissions";

/// One provider's rankable permission setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Claude(Claude),
    /// An ACP agent's mode, by the cagents name of what it means, which
    /// ranks as Claude's mode of that name.
    Acp(Claude, &'static str),
    Codex(Approval, Sandbox),
    Omp(Omp),
}

impl Approval {
    fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "untrusted" => Self::Untrusted,
            "on-request" => Self::OnRequest,
            "on-failure" => Self::OnFailure,
            "never" => Self::Never,
            _ => return None,
        })
    }

    fn name(self) -> &'static str {
        match self {
            Self::Untrusted => "untrusted",
            Self::OnRequest => "on-request",
            Self::OnFailure => "on-failure",
            Self::Never => "never",
        }
    }

    fn rank(self) -> u8 {
        match self {
            Self::Untrusted => 0,
            Self::OnRequest | Self::OnFailure => 1,
            Self::Never => 2,
        }
    }
}

impl Sandbox {
    fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "read-only" => Self::ReadOnly,
            "workspace-write" => Self::WorkspaceWrite,
            "danger-full-access" => Self::DangerFullAccess,
            _ => return None,
        })
    }

    fn name(self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::WorkspaceWrite => "workspace-write",
            Self::DangerFullAccess => "danger-full-access",
        }
    }
}

impl Claude {
    fn parse(value: &str) -> Option<Self> {
        Some(match value {
            READ_ONLY => Self::ReadOnly,
            "plan" => Self::Plan,
            "dontAsk" => Self::DontAsk,
            "default" | "manual" => Self::Default,
            "acceptEdits" => Self::AcceptEdits,
            "auto" => Self::Auto,
            "bypassPermissions" => Self::BypassPermissions,
            _ => return None,
        })
    }

    fn name(self) -> &'static str {
        match self {
            Self::ReadOnly => READ_ONLY,
            Self::Plan => "plan",
            Self::DontAsk => "dontAsk",
            Self::Default => "default",
            Self::AcceptEdits => "acceptEdits",
            Self::Auto => "auto",
            Self::BypassPermissions => "bypassPermissions",
        }
    }
}

/// A Codex mode as cagents names it: the approval policy, optionally followed
/// by `/` and the sandbox, as in `on-request/workspace-write`.
fn codex(value: &str) -> Option<(Approval, Option<Sandbox>)> {
    match value.split_once('/') {
        Some((approval, sandbox)) => {
            Some((Approval::parse(approval)?, Some(Sandbox::parse(sandbox)?)))
        }
        None => Some((Approval::parse(value)?, None)),
    }
}

/// Splits a Codex mode into its approval policy and sandbox, for the
/// provider's own `--ask-for-approval` and `--sandbox` options. A value that is
/// not of that form is the approval policy alone, as given.
pub fn codex_launch(value: &str) -> (&str, Option<&str>) {
    match value.split_once('/') {
        Some((approval, sandbox)) if codex(value).is_some() => (approval, Some(sandbox)),
        _ => (value, None),
    }
}

impl Mode {
    /// `value` as `provider` names a complete mode. A Codex value without a
    /// sandbox is incomplete; see [`codex`].
    fn parse(provider: Provider, value: &str) -> Option<Self> {
        match provider {
            Provider::Claude => Claude::parse(value).map(Self::Claude),
            Provider::Codex => match codex(value)? {
                (approval, Some(sandbox)) => Some(Self::Codex(approval, sandbox)),
                (_, None) => None,
            },
            Provider::Omp => match value {
                "always-ask" => Some(Self::Omp(Omp::AlwaysAsk)),
                "write" => Some(Self::Omp(Omp::Write)),
                "yolo" => Some(Self::Omp(Omp::Yolo)),
                _ => None,
            },
            // Antigravity's bypass is a switch of its launch, which a spec
            // and its native chat name by its meaning, as Claude's mode
            // where nothing asks.
            Provider::Antigravity if value == BYPASS => {
                Some(Self::Acp(Claude::BypassPermissions, BYPASS))
            }
            // Muse's read-only mode pairs `denyUnmatched` with tool-withholding
            // server switches (`--disable-write --disable-shell`).
            Provider::Muse if value == crate::agent::muse::READ_ONLY => {
                Some(Self::Acp(Claude::ReadOnly, crate::agent::muse::READ_ONLY))
            }
            // A terminal alias, such as Muse's `untrusted`, names its meaning.
            provider if provider.is_acp() => {
                let meaning = provider.acp()?.mode_meaning(value);
                let meaning = *provider
                    .permission_modes()
                    .iter()
                    .find(|mode| **mode == meaning)?;
                Claude::parse(meaning).map(|mode| Self::Acp(mode, meaning))
            }
            _ => None,
        }
    }

    /// The mode of `provider` that [`Self::name`] calls `name`.
    fn named(provider: Provider, name: &str) -> Option<Self> {
        match provider {
            Provider::Muse if name == crate::agent::muse::READ_ONLY => {
                Some(Self::Acp(Claude::ReadOnly, crate::agent::muse::READ_ONLY))
            }
            // By meaning only, so an agent's own alias of one meaning cannot
            // be read as another. Antigravity's bypass switch is named by its
            // meaning too.
            provider if provider.is_acp() => {
                let meaning = *provider
                    .permission_modes()
                    .iter()
                    .chain([&BYPASS])
                    .find(|meaning| **meaning == name)?;
                Claude::parse(meaning).map(|mode| Self::Acp(mode, meaning))
            }
            _ => Self::parse(provider, name),
        }
    }

    /// This mode, which Codex confirmed for a conversation launched with
    /// `options`: `on-failure` in the place of `on-request` where they name
    /// that. Newer versions of Codex have no `on-failure`, so the conversation
    /// asks with `on-request` and names the person as who answers, which this
    /// mode can't say. A child given `on-request` alone could be answered by
    /// Codex's own reviewer, and one given `on-failure` never is.
    #[cfg(feature = "host")]
    fn as_launched(self, options: Option<Options<'_>>) -> Self {
        let on_failure = || {
            options
                .into_iter()
                .flatten()
                .rfind(|(flag, _)| matches!(*flag, "-a" | "--ask-for-approval"))
                .is_some_and(|(_, value)| *value == Some(Approval::OnFailure.name()))
        };
        match self {
            Self::Codex(Approval::OnRequest, sandbox) if on_failure() => {
                Self::Codex(Approval::OnFailure, sandbox)
            }
            mode => mode,
        }
    }

    /// Whether an agent in this mode asks a person before going beyond it,
    /// rather than never asking or never needing to.
    fn asks(self) -> bool {
        match self {
            // These deny what they would otherwise ask about.
            Self::Codex(Approval::Never, _)
            | Self::Claude(Claude::ReadOnly | Claude::DontAsk)
            | Self::Acp(Claude::ReadOnly | Claude::DontAsk, _) => false,
            mode => mode.tier() < Tier::Full,
        }
    }

    fn name(self) -> String {
        match self {
            Self::Claude(mode) => mode.name().into(),
            Self::Acp(_, meaning) => meaning.into(),
            Self::Codex(approval, sandbox) => format!("{}/{}", approval.name(), sandbox.name()),
            Self::Omp(Omp::AlwaysAsk) => "always-ask".into(),
            Self::Omp(Omp::Write) => "write".into(),
            Self::Omp(Omp::Yolo) => "yolo".into(),
        }
    }

    fn tier(self) -> Tier {
        match self {
            Self::Acp(mode, _) => Self::Claude(mode).tier(),
            Self::Claude(Claude::ReadOnly | Claude::Plan) => Tier::ReadOnly,
            // What the settings allow runs unasked in both, and `dontAsk`
            // denies what `default` would ask about.
            Self::Claude(Claude::DontAsk | Claude::Default) => Tier::Ask,
            Self::Claude(Claude::AcceptEdits) => Tier::AutoEdit,
            // Irreversible actions still stop in `auto`.
            Self::Claude(Claude::Auto) => Tier::AutoRun,
            Self::Claude(Claude::BypassPermissions) => Tier::Full,
            // A read-only sandbox writes nothing, whoever would be asked.
            Self::Codex(_, Sandbox::ReadOnly) => Tier::ReadOnly,
            // `untrusted` asks before any edit and any command it does not
            // know to be read-only.
            Self::Codex(Approval::Untrusted, _) => Tier::Ask,
            // The others edit the workspace and run sandboxed commands
            // without asking; `never` also never leaves the sandbox.
            Self::Codex(_, Sandbox::WorkspaceWrite) => Tier::AutoEdit,
            Self::Codex(_, Sandbox::DangerFullAccess) => Tier::Full,
            Self::Omp(Omp::AlwaysAsk) => Tier::Ask,
            // Edits apply without asking; commands still ask.
            Self::Omp(Omp::Write) => Tier::AutoEdit,
            Self::Omp(Omp::Yolo) => Tier::Full,
        }
    }

    /// The tier a session must reach to give a child of another provider
    /// this mode: its [`tier`](Self::tier), except where the mode allows
    /// more than that tier says. Oh My Pi's `write` approves a write to any
    /// path, outside the workspace too, and every MCP tool, which can come
    /// to as much as running commands, so only a session where nothing asks
    /// gives it. Nor does any mode of OpenCode's: unless its own settings say
    /// otherwise, `build` edits and runs commands without asking, and `plan`
    /// withholds only the tools that edit, and still runs any command.
    fn reach(self, provider: Provider) -> Tier {
        match self {
            _ if provider == Provider::OpenCode => Tier::Full,
            Self::Omp(Omp::Write) => Tier::Full,
            mode => mode.tier(),
        }
    }

    /// Whether this mode allows no more than `ceiling`, the mode of a
    /// session of the same provider.
    fn within(self, ceiling: Self) -> bool {
        match (self, ceiling) {
            (Self::Claude(mode), Self::Claude(ceiling))
            | (Self::Acp(mode, _), Self::Acp(ceiling, _)) => mode <= ceiling,
            (Self::Codex(approval, sandbox), Self::Codex(ceiling_approval, ceiling_sandbox)) => {
                approval.rank() <= ceiling_approval.rank() && sandbox <= ceiling_sandbox
            }
            (Self::Omp(mode), Self::Omp(ceiling)) => mode <= ceiling,
            // A provider's modes are all of one kind.
            _ => false,
        }
    }

    /// The mode an omitted mode carries each of the provider's tiers to, from
    /// strictest: the strictest of each tier that still asks a person rather
    /// than denying, so not `dontAsk`, and for [`Tier::Full`] the mode where
    /// nothing asks, as Codex's `yolo` is `never/danger-full-access`.
    /// Claude's `auto` is left out: whether the account, model and settings
    /// of a child cagents starts allow it is not known here, and Claude Code
    /// starts one that can't in `default` instead.
    fn strictest(provider: Provider) -> Vec<Mode> {
        use Approval::*;
        use Sandbox::*;
        match provider {
            Provider::Claude => vec![
                Self::Claude(Claude::Plan),
                Self::Claude(Claude::Default),
                Self::Claude(Claude::AcceptEdits),
                Self::Claude(Claude::BypassPermissions),
            ],
            Provider::Codex => vec![
                Self::Codex(Untrusted, ReadOnly),
                Self::Codex(Untrusted, WorkspaceWrite),
                Self::Codex(OnRequest, WorkspaceWrite),
                Self::Codex(Never, DangerFullAccess),
            ],
            Provider::Omp => vec![
                Self::Omp(Omp::AlwaysAsk),
                Self::Omp(Omp::Write),
                Self::Omp(Omp::Yolo),
            ],
            // Only the modes every session of the agent has, the strictest of
            // each tier.
            provider if provider.is_acp() => {
                let unassured = provider.acp().map_or(&[][..], |acp| acp.unassured_modes);
                let mut modes: Vec<_> = provider
                    .permission_modes()
                    .iter()
                    .filter(|mode| !unassured.contains(mode))
                    .filter_map(|mode| match Self::parse(provider, mode) {
                        Some(Self::Acp(Claude::DontAsk, _)) => None,
                        Some(Self::Acp(mode, meaning)) => Some((mode, meaning)),
                        _ => None,
                    })
                    .collect();
                // Antigravity reaches nothing asking through its bypass
                // switch rather than a mode.
                if provider == Provider::Antigravity {
                    modes.push((Claude::BypassPermissions, BYPASS));
                }
                modes.sort();
                modes.dedup_by_key(|(mode, _)| Self::Claude(*mode).tier());
                modes
                    .into_iter()
                    .map(|(mode, meaning)| Self::Acp(mode, meaning))
                    .collect()
            }
            _ => Vec::new(),
        }
    }
}

/// Whether an agent started in `provider`'s `mode` asks a person before going
/// beyond it, when cagents can tell: what OpenCode asks about, in any mode,
/// is for its own settings to say, and by default is almost nothing.
pub fn asks(provider: Provider, mode: &str) -> Option<bool> {
    if provider == Provider::OpenCode {
        return None;
    }
    Mode::parse(provider, mode).map(Mode::asks)
}

/// Whether an agent of `provider` in `mode`, as its drafts name it, applies
/// edits or runs commands that nobody approved, when cagents can rank it.
pub fn acts_unasked(provider: Provider, mode: &str) -> Option<bool> {
    let mode = crate::chat::permission_mode::spec_mode(provider, mode);
    Mode::parse(provider, mode).map(|mode| mode.tier() > Tier::Ask)
}

/// Whether `mode` lets an agent of `provider` do no more than `chosen` does,
/// both as its drafts name them. A mode cagents can't rank is only ever
/// within itself.
pub fn allows_no_more(provider: Provider, chosen: &str, mode: &str) -> bool {
    let parse = |mode: &str| {
        Mode::parse(
            provider,
            crate::chat::permission_mode::spec_mode(provider, mode),
        )
    };
    mode == chosen
        || parse(mode)
            .zip(parse(chosen))
            .is_some_and(|(mode, chosen)| mode.within(chosen))
}

/// Whether a chat of `provider` goes on in the mode it has, `in_force`, where
/// its process refuses the one it is to have, `asked`, or doesn't answer in
/// time. Only where that is known to allow no more: otherwise nothing begins a
/// turn before it has the other.
pub fn goes_on_without(provider: Provider, asked: &str, in_force: Option<&str>) -> bool {
    in_force.is_some_and(|in_force| allows_no_more(provider, asked, in_force))
}

/// The draft mode among `offered` that allows the most without allowing more
/// than `chosen`, a draft mode of `provider` that a new agent can't start in.
/// Planning is a stance for one task and a mode that denies what it would ask
/// about stops the work, so neither stands in for it. `None` when nothing
/// stricter is left, or cagents can't rank `chosen`.
pub fn nearest_stricter<'a>(
    provider: Provider,
    chosen: &str,
    offered: &'a [String],
) -> Option<&'a str> {
    let parse = |mode: &str| {
        Mode::parse(
            provider,
            crate::chat::permission_mode::spec_mode(provider, mode),
        )
    };
    let ceiling = parse(chosen)?;
    offered
        .iter()
        .filter(|mode| *mode != crate::chat::permission_mode::PLAN)
        .filter_map(|mode| Some((mode.as_str(), parse(mode)?)))
        .filter(|(_, mode)| mode.asks() && mode.within(ceiling))
        .reduce(|nearest, next| {
            if nearest.1.within(next.1) {
                next
            } else {
                nearest
            }
        })
        .map(|(mode, _)| mode)
}

/// Whether the agents a session starts, and those they start, keep to its
/// sandbox (#7872).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum KeepsSandbox {
    No,
    /// Its settings, or what runs in it, can't be read.
    Unknown,
    Yes,
}

/// The most a spawning agent session may give the agents it starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ceiling {
    /// The session's provider, when it runs one cagents recognises.
    provider: Option<Provider>,
    /// The session's own mode, when it is known and rankable.
    mode: Option<Mode>,
    /// The mode the provider reported, and why it counts as asking, when
    /// cagents can't rank it as reported, so that a refusal names what it
    /// saw, as in "auto mode, which cagents can't rank".
    reported: Option<String>,
    /// The mode a restriction capped, which still says whether the mode
    /// itself confines the session's commands.
    capped: Option<Mode>,
    /// Where a sandbox its mode doesn't name confines the session's own
    /// commands, as Antigravity's `--sandbox` does, or why one can't be ruled
    /// out: see [`Ceiling::restricted`] and [`Ceiling::sandbox`].
    sandbox: Option<std::borrow::Cow<'static, str>>,
    /// Whether a known provider sandbox (Muse's default sandbox, Antigravity's
    /// `--sandbox` / `enableTerminalSandbox`, or Claude Code's
    /// `sandbox.enabled`) confines commands to the workspace, capping tier at
    /// [`Tier::AutoEdit`] (#7872, #8594). Muse and Antigravity still admit
    /// same-provider children in the same sandbox; Claude Code caps
    /// same-provider delegation at `AutoEdit` too.
    provider_sandbox: bool,
    /// Whether an unrecognised ceiling (`Ceiling::unknown()`) or a non-provider
    /// child terminal contributed to this ceiling, disabling Linux unconfined
    /// sandbox bypass even when `provider` is `Some(...)`.
    unproven_origin: bool,
    /// Whether the agents it starts keep to its sandbox, whatever their own
    /// provider. Muse enables its sandbox by default unless
    /// `--disable-sandbox` is passed; an Antigravity agent takes `--sandbox`
    /// for it.
    keeps_sandbox: KeepsSandbox,
}

/// What restricts a session beyond what its provider reports of its mode,
/// which neither the agents it starts nor its own terminals may escape.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Restriction {
    /// Muse's `--disable-write` or `--disable-shell`.
    WithheldTools,
    /// A sandbox confines its commands, as Antigravity's terminal sandbox
    /// does.
    Sandbox,
    /// Antigravity's strict review, which asks before every tool action
    /// whatever the mode.
    StrictReview,
    /// The review policy cagents gives an Antigravity terminal's session,
    /// which asks before tool actions the mode would run unasked.
    Review,
    /// Permission rules that ask or deny beyond what the mode would.
    PermissionRules,
    /// Settings cagents couldn't read, which may do any of these.
    UnreadableSettings,
}

impl Restriction {
    /// How a refusal names it after the mode, as in "auto mode inside a
    /// sandbox".
    pub fn describe(self) -> &'static str {
        match self {
            Self::WithheldTools => "with writes or the shell withheld",
            Self::Sandbox => "inside a sandbox",
            Self::StrictReview => "with strict review",
            Self::Review => "with its tool actions reviewed",
            Self::PermissionRules => "with additional permission restrictions",
            Self::UnreadableSettings => "with settings cagents couldn't read",
        }
    }

    /// Where it confines, or may confine, a session of `provider`'s commands
    /// to a sandbox, for [`Ceiling::sandbox`].
    fn sandbox(self, provider: Option<Provider>) -> Option<std::borrow::Cow<'static, str>> {
        match self {
            Self::Sandbox => Some(
                format!(
                    "inside {}'s sandbox",
                    provider.map_or("its provider", Provider::label)
                )
                .into(),
            ),
            Self::UnreadableSettings => {
                Some("with settings cagents couldn't read, which may keep it in a sandbox".into())
            }
            _ => None,
        }
    }
}

impl Ceiling {
    /// A native conversation's provider-confirmed mode, as its snapshot
    /// names it.
    pub fn confirmed(provider: Provider, mode: Option<&str>) -> Self {
        let reported = mode;
        // The native thread names Codex's approval and sandbox pairs as its
        // draft does, and any other pair as a launch spells it.
        let mode = mode.and_then(|mode| {
            Mode::parse(
                provider,
                crate::chat::permission_mode::spec_mode(provider, mode),
            )
        });
        Self {
            provider: Some(provider),
            mode,
            capped: None,
            reported: reported
                .filter(|_| mode.is_none())
                .map(|mode| format!("{mode} mode, which cagents can't rank")),
            sandbox: (provider == Provider::Muse)
                .then(|| Restriction::Sandbox.sandbox(Some(provider)))
                .flatten(),
            provider_sandbox: provider == Provider::Muse,
            unproven_origin: false,
            keeps_sandbox: KeepsSandbox::No,
        }
    }

    /// A session whose mode cannot be confirmed, such as a plain shell.
    pub fn unknown() -> Self {
        Self {
            provider: None,
            mode: None,
            capped: None,
            reported: None,
            sandbox: None,
            provider_sandbox: false,
            unproven_origin: false,
            keeps_sandbox: KeepsSandbox::Unknown,
        }
    }

    /// A provider CLI's mode as its terminal launched it. For Claude Code
    /// terminals, [`Self::claude_terminal_live`] refines this with the live
    /// `permissionMode` recorded in the process's transcript after launch.
    #[cfg(feature = "host")]
    pub fn launched(recipe: &crate::model::LaunchRecipe) -> Self {
        Self::launched_reading(recipe, Settings::Current, ClaudeSettings::Configured)
    }

    /// [`Self::launched`] for the running terminal `session`, which is never
    /// counted above the mode its settings first gave it: an agent whose
    /// mode lets it write them unasked doesn't raise its own ceiling.
    #[cfg(feature = "host")]
    pub fn terminal(recipe: &crate::model::LaunchRecipe, session: &str) -> Self {
        Self::launched_reading(
            recipe,
            Settings::Session(session),
            ClaudeSettings::Configured,
        )
    }

    /// [`Self::terminal`] for an agent CLI observed inside a shell or beneath
    /// another process whose settings were not snapshotted when its terminal
    /// launched (#7870): any settings-derived Claude `defaultMode` above
    /// [`Tier::Ask`] is capped at asking, while explicit CLI flags and
    /// `CLAUDE_CODE_PERMISSION_MODE` still apply.
    #[cfg(feature = "host")]
    pub fn observed_terminal(recipe: &crate::model::LaunchRecipe, session: &str) -> Self {
        Self::launched_reading(
            recipe,
            Settings::Session(session),
            ClaudeSettings::CappedAtAsk,
        )
    }

    #[cfg(feature = "host")]
    fn launched_reading(
        recipe: &crate::model::LaunchRecipe,
        settings: Settings<'_>,
        claude_settings_policy: ClaudeSettings,
    ) -> Self {
        let Some((provider, arguments)) = Provider::launched(recipe) else {
            return Self::unknown();
        };
        let options = launched_options(provider, arguments);
        let muse_sandboxed = muse_sandbox(provider, options.as_deref());
        let observed = matches!(claude_settings_policy, ClaudeSettings::CappedAtAsk);
        let mut ceiling = Self {
            provider: Some(provider),
            mode: launched_mode(
                provider,
                recipe,
                options.as_deref(),
                || crate::chat::claude_settings_default_mode(recipe),
                claude_settings_policy,
                settings,
            ),
            capped: None,
            reported: None,
            sandbox: muse_sandboxed.and_then(|restriction| restriction.sandbox(Some(provider))),
            provider_sandbox: muse_sandboxed.is_some(),
            unproven_origin: false,
            keeps_sandbox: KeepsSandbox::No,
        };
        if let Some(restriction) = claude_sandbox(provider, recipe, arguments, observed) {
            ceiling = ceiling.restricted(restriction);
        }
        if provider == Provider::Antigravity {
            for restriction in antigravity_terminal_restrictions(recipe, arguments) {
                ceiling = ceiling.restricted(restriction);
            }
        }
        ceiling
    }

    /// A native conversation's mode: the one its provider confirmed, or,
    /// while it has confirmed none cagents can rank, the stricter of asking
    /// and the mode it was launched in. A native Codex thread names no mode
    /// for a policy or sandbox cagents doesn't know, such as a granular
    /// policy, so a child started strictly keeps its launch's ceiling until
    /// its thread confirms one. A mode cagents can't rank never borrows a
    /// looser launched or earlier mode: it may be stricter than either.
    ///
    /// One launched with Codex's `on-failure` keeps that where a Codex without
    /// it confirms `on-request`, so that a child gets it too
    /// ([`Mode::as_launched`]).
    #[cfg(feature = "host")]
    pub fn conversation(
        provider: Provider,
        confirmed: Option<&str>,
        recipe: &crate::model::LaunchRecipe,
    ) -> Self {
        // What an agent the person defined in OpenCode may do, its settings
        // say, and every mode OpenCode has lets a child of its own run
        // commands unasked, so neither counts in the other's place.
        let other_agent = provider == Provider::OpenCode && confirmed.is_some();
        let options = launched_options(provider, &recipe.arguments);
        let muse_sandboxed = muse_sandbox(provider, options.as_deref());
        let confirmed = Self {
            sandbox: muse_sandboxed.and_then(|restriction| restriction.sandbox(Some(provider))),
            provider_sandbox: muse_sandboxed.is_some(),
            ..Self::confirmed(provider, confirmed)
        };
        let mut ceiling = if let Some(mode) = confirmed.mode {
            Self {
                mode: Some(mode.as_launched(options.as_deref())),
                ..confirmed
            }
        } else {
            let launched = Self {
                provider: Some(provider),
                // A native Oh My Pi conversation confirms the mode its settings
                // gave it, so one that confirmed none couldn't read them.
                mode: launched_mode(
                    provider,
                    recipe,
                    options.as_deref(),
                    || crate::chat::claude_settings_default_mode(recipe),
                    ClaudeSettings::Configured,
                    Settings::Unread,
                ),
                capped: None,
                reported: None,
                sandbox: confirmed.sandbox.clone(),
                provider_sandbox: confirmed.provider_sandbox,
                unproven_origin: false,
                keeps_sandbox: KeepsSandbox::No,
            };
            if !other_agent && launched.mode.is_some() && launched.tier() <= Tier::Ask {
                launched
            } else {
                confirmed
            }
        };
        if let Some(restriction) = claude_sandbox(provider, recipe, &recipe.arguments, false) {
            ceiling = ceiling.restricted(restriction);
        }
        for restriction in tool_restrictions(provider, &recipe.arguments) {
            ceiling = ceiling.restricted(restriction);
        }
        ceiling
    }

    /// [`Self::conversation`] for one whose process has ended, by the `mode`
    /// it last had.
    #[cfg(feature = "host")]
    pub fn ended_conversation(
        provider: Provider,
        mode: &str,
        recipe: &crate::model::LaunchRecipe,
    ) -> Self {
        let ceiling = Self::conversation(provider, Some(mode), recipe);
        if provider != Provider::Antigravity {
            return ceiling;
        }
        // A running one's process says how its settings restrict it.
        antigravity_terminal_restrictions(recipe, &recipe.arguments)
            .into_iter()
            .fold(ceiling, Self::restricted)
    }

    /// This ceiling under `restriction`, which the provider's reported mode
    /// omits. A provider sandbox on Muse, Antigravity, or Claude Code confines
    /// commands as Codex's `workspace-write` does — capping tier and
    /// cross-provider delegation at [`Tier::AutoEdit`], and dropping
    /// linked-peer `StatedCeiling` modes strictly above `AutoEdit` to `None`
    /// (#7872, #8594). Muse and Antigravity still admit same-provider children
    /// in the same sandbox; Claude Code caps same-provider delegation at
    /// `AutoEdit` too because its sandbox is controlled by per-directory
    /// settings rather than inherited. Any other restriction keeps any
    /// stricter known mode and otherwise counts as asking, so the agents the
    /// session starts ask a person for what the restriction would have
    /// stopped. A sandbox also keeps the session from starting its own
    /// terminals; see [`Ceiling::sandbox`].
    pub fn restricted(mut self, restriction: Restriction) -> Self {
        if self.provider == Some(Provider::Antigravity) {
            self.keeps_sandbox = self.keeps_sandbox.max(match restriction {
                Restriction::Sandbox => KeepsSandbox::Yes,
                Restriction::UnreadableSettings => KeepsSandbox::Unknown,
                _ => KeepsSandbox::No,
            });
        }
        if restriction == Restriction::Sandbox
            && matches!(
                self.provider,
                Some(Provider::Antigravity | Provider::Muse | Provider::Claude)
            )
        {
            self.provider_sandbox = true;
            if self.sandbox.is_none() {
                self.sandbox = restriction.sandbox(self.provider);
            }
            return self;
        }
        if let Some(mode) = self.mode.filter(|mode| mode.tier() > Tier::Ask) {
            self.mode = None;
            self.capped = Some(mode);
            self.reported = Some(format!("{} mode {}", mode.name(), restriction.describe()));
        }
        if self.sandbox.is_none() {
            self.sandbox = restriction.sandbox(self.provider);
        }
        self
    }

    pub fn tier(&self) -> Tier {
        let tier = self.mode.map_or(Tier::Ask, Mode::tier);
        if self.provider_sandbox {
            tier.min(Tier::AutoEdit)
        } else {
            tier
        }
    }

    /// Whether the agents started under this ceiling, and those they start,
    /// keep to its sandbox.
    pub fn keeps_sandbox(&self) -> KeepsSandbox {
        self.keeps_sandbox
    }

    /// The stricter of two ceilings on one caller, as on an agent CLI running
    /// in a terminal another agent started: the one that lets less happen
    /// without asking, or `self` when both let as much happen.
    /// A sandbox either one confines it in still confines it.
    pub fn within(self, other: Self) -> Self {
        let other_stricter = other.tier() < self.tier()
            || (other.tier() == self.tier()
                && self.provider.is_some()
                && other.provider == self.provider
                && match (self.mode, other.mode) {
                    (Some(own), Some(other_mode)) => {
                        (other_mode.within(own) && !own.within(other_mode))
                            || (own == other_mode
                                && other.provider_sandbox
                                && !self.provider_sandbox)
                    }
                    // An unranked `Tier::Ask` ceiling admits `default`, whereas
                    // `dontAsk` denies what `default` would ask about.
                    (None, Some(Mode::Claude(Claude::DontAsk) | Mode::Acp(Claude::DontAsk, _))) => {
                        true
                    }
                    _ => false,
                });
        let (mut stricter, looser) = if other_stricter {
            (other, self)
        } else {
            (self, other)
        };
        if looser.provider_sandbox && stricter.provider == looser.provider {
            stricter.provider_sandbox = true;
        }
        // It starts its own provider's agents in its own mode, which can
        // allow more than its tier says, and so more than the other could
        // give them ([`Mode::reach`]). Then only its tier counts, as Claude's
        // mode of that tier, which goes to a linked device as well.
        if let (Some(provider), Some(mode)) = (stricter.provider, stricter.mode)
            && mode.reach(provider) > mode.tier()
            && !looser.admits(provider, mode)
        {
            stricter.provider = Some(Provider::Claude);
            stricter.mode = Mode::strictest(Provider::Claude)
                .into_iter()
                .rev()
                .find(|claude| claude.tier() <= mode.tier());
        }
        if stricter.sandbox().is_none()
            && let Some(sandbox) = looser.sandbox()
        {
            stricter.sandbox = Some(sandbox.into());
        }
        if looser.unproven_origin || looser.provider.is_none() || stricter.provider.is_none() {
            stricter.unproven_origin = true;
        }
        stricter.keeps_sandbox = stricter.keeps_sandbox.max(looser.keeps_sandbox);
        stricter
    }

    /// Marks a ceiling inherited by a non-provider child terminal (such as a
    /// plain shell started by a sandboxed agent) so it cannot bypass its
    /// inherited sandbox via Linux unconfined-peer detection.
    pub fn without_provider_escalation(mut self) -> Self {
        self.unproven_origin = true;
        self
    }

    /// Whether the session may approve a tool request for an agent it
    /// started: only when it runs with nothing asking itself.
    pub fn may_approve(&self) -> bool {
        self.tier() == Tier::Full
    }

    /// Whether an unconfined Linux peer may bypass this ceiling's sandbox
    /// prompt: only when the ceiling comes strictly from known providers
    /// (never `Ceiling::unknown()` or a non-provider child shell).
    pub fn allows_unconfined_bypass(&self) -> bool {
        self.provider.is_some() && !self.unproven_origin
    }

    /// Where a sandbox confines the session's own commands, as in "inside
    /// Codex's workspace-write sandbox" or "inside Claude Code's sandbox", or
    /// why cagents can't rule one out; `None` when its provider runs them
    /// unsandboxed. A terminal or browser pane the daemon starts for the
    /// session runs outside any sandbox, so it is the session's own to start
    /// only when nothing confines it: its provider already approved the
    /// `cagents` command that asks, as it would have approved running the
    /// program itself, but a sandbox the daemon's socket is reachable from
    /// would be escaped. Oh My Pi modes keep no sandbox; Claude Code is
    /// sandboxed when `sandbox.enabled` is true in its settings layers (or
    /// when a layer cannot be read); Muse keeps one whatever its mode unless
    /// its launch turns it off; a session cagents doesn't recognise, such as a
    /// plain shell, may run in one.
    pub fn sandbox(&self) -> Option<String> {
        if let Some(sandbox) = &self.sandbox {
            return Some(sandbox.to_string());
        }
        match (self.provider, self.mode.or(self.capped)) {
            (_, Some(Mode::Codex(_, sandbox @ (Sandbox::ReadOnly | Sandbox::WorkspaceWrite)))) => {
                Some(format!("inside Codex's {} sandbox", sandbox.name()))
            }
            (_, Some(_))
            | (
                Some(
                    Provider::Claude
                    | Provider::Omp
                    | Provider::Muse
                    | Provider::OpenCode
                    | Provider::Vibe,
                ),
                None,
            ) => None,
            (Some(provider), None) => Some(format!(
                "in a {} mode cagents can't confirm, which may keep it in a sandbox",
                provider.label()
            )),
            (None, None) => Some(
                "as a program cagents doesn't recognise, which may keep it in a sandbox".into(),
            ),
        }
    }

    /// How this session's mode reads in a refusal.
    fn describe(&self, agent: &str) -> String {
        match (self.mode, &self.reported) {
            (Some(mode), _) if self.provider_sandbox => {
                format!(
                    "{agent} runs in {} mode {}",
                    mode.name(),
                    Restriction::Sandbox.describe()
                )
            }
            (Some(mode), _) => format!("{agent} runs in {} mode", mode.name()),
            (None, Some(reported)) => {
                format!("{agent} runs in {reported}, so it counts as asking for approval")
            }
            (None, None) => format!(
                "{agent}'s own permission mode isn't confirmed, so it counts as asking for approval"
            ),
        }
    }

    /// The refusal of an agent approving its child's tool request. A person
    /// answering it in cagents leaves the child with this agent.
    pub fn approval_refusal(&self) -> String {
        format!(
            "{}, {} it can't approve its child's tool requests. Ask the person to answer it in the child's pane in cagents; the child stays yours.",
            self.describe("This agent"),
            if self.mode.is_some() { "so" } else { "and" },
        )
    }

    /// Whether the session may approve its child's plan, which `provider`'s
    /// agent then carries out in `mode`: only into a mode it could start
    /// that child in, since approving the plan leaves the child in it.
    pub fn may_approve_plan(&self, provider: Provider, mode: &str) -> bool {
        Mode::parse(provider, mode).is_some_and(|mode| self.admits(provider, mode))
    }

    /// The refusal of an agent approving its child's plan into a mode looser
    /// than its own, naming the approvals it may give, `within`, if any.
    pub fn plan_approval_refusal(&self, mode: &str, within: &[&str]) -> String {
        let instead = match within {
            [] => "It can only keep the child planning (`deny`).".to_owned(),
            within => format!(
                "It can approve with {}, or keep the child planning (`deny`).",
                within
                    .iter()
                    .map(|action| format!("`{action}`"))
                    .collect::<Vec<_>>()
                    .join(" or ")
            ),
        };
        format!(
            "{}, {} it can't approve its child's plan with `{}{mode}`. {instead} Or ask the person to answer it in the child's pane in cagents; the child stays yours.",
            self.describe("This agent"),
            if self.mode.is_some() { "so" } else { "and" },
            crate::chat::PLAN_APPROVAL,
        )
    }

    /// The mode a child of `provider` launches in when this session asks for
    /// `requested`: the request itself when it is within this ceiling, and
    /// otherwise a refusal. An omitted mode is pinned: a child of the same
    /// provider inherits this session's mode, and any other gets its
    /// provider's mode for this session's tier, or the nearest stricter one
    /// it has, so that a session where nothing asks starts children where
    /// nothing asks. A Codex request without a sandbox takes this session's
    /// sandbox when it is a Codex session too, and otherwise the strictest
    /// pinned mode's no looser than accepting edits: a policy named alone asks
    /// for that policy, not for leaving the sandbox. A Codex session with
    /// `on-failure` gives that for `on-request` too ([`Self::keeps_person`]).
    pub fn child(&self, provider: Provider, requested: Option<&str>) -> Result<String, String> {
        self.child_of("This agent", provider, requested)
    }

    /// Whether this is held to a mode a session was seen in, rather than only
    /// to asking because none could be confirmed.
    #[cfg(feature = "host")]
    pub fn names_mode(&self) -> bool {
        self.mode.is_some() || self.reported.is_some() || self.capped.is_some()
    }

    /// [`Self::child`] for one that this session asked for earlier. A person
    /// can read its refusal too.
    #[cfg(feature = "host")]
    pub fn waiting_child(
        &self,
        provider: Provider,
        requested: Option<&str>,
    ) -> Result<String, String> {
        self.child_of("The agent that asked for it", provider, requested)
    }

    /// [`Self::child`], whose refusal calls this session `agent`.
    fn child_of(
        &self,
        agent: &str,
        provider: Provider,
        requested: Option<&str>,
    ) -> Result<String, String> {
        let Some(requested) = requested else {
            return self.omitted(provider).map(Mode::name);
        };
        let unrankable = || {
            format!(
                "cagents can't compare {} mode {requested} with this agent's own, so an agent can't start a child in it; start it yourself.",
                provider.label()
            )
        };
        let mode = match provider {
            Provider::Codex => {
                let (approval, sandbox) = codex(requested).ok_or_else(unrankable)?;
                let sandbox = sandbox.unwrap_or_else(|| self.codex_child_sandbox());
                self.keeps_person(Mode::Codex(approval, sandbox))
            }
            _ => Mode::parse(provider, requested).ok_or_else(unrankable)?,
        };
        if !self.admits(provider, mode) {
            let child = if Some(provider) == self.provider {
                String::new()
            } else {
                format!("{} ", provider.label())
            };
            let article = if child.starts_with(['A', 'E', 'I', 'O', 'U']) {
                "an"
            } else {
                "a"
            };
            // Name what the agent may do instead, so that it neither gives
            // up on the child nor starts it weaker without saying why.
            let instead = match self.omitted(provider) {
                Ok(omitted) if omitted.asks() => format!(
                    " Without --permission-mode it starts in {}, and a person approves in cagents what it asks beyond that.",
                    omitted.name()
                ),
                Ok(omitted) => format!(
                    " Without --permission-mode it starts in {}.",
                    omitted.name()
                ),
                Err(_) => String::new(),
            };
            return Err(format!(
                "{}, {} it can't start {article} {child}child in {}.{instead} Only a person can start it in that mode.",
                self.describe(agent),
                if self.mode.is_some() { "so" } else { "and" },
                if provider == Provider::Codex {
                    mode.name()
                } else {
                    requested.into()
                }
            ));
        }
        Ok(match provider {
            Provider::Codex => mode.name(),
            _ => requested.into(),
        })
    }

    /// Whether a terminal this session starts may run `recipe`. The
    /// terminal's own commands, and the `cagents` requests made from it, count
    /// as its launch's mode, so it may run nothing looser than this session's
    /// own: a provider CLI is a child, as with `agent spawn`, and any other
    /// program, or a provider CLI whose mode is left to its settings, counts
    /// as asking. One whose command line cagents can't read, or that names
    /// permissions it can't rank, is refused. Settings files could change
    /// after the terminal starts, so a cap Antigravity's account settings set
    /// doesn't count, and a Claude Code mode its settings choose is named on
    /// the command line unless nothing asks this session.
    #[cfg(feature = "host")]
    pub fn terminal_child(&self, recipe: &crate::model::LaunchRecipe) -> Result<(), String> {
        // Nothing runs looser than nothing asking.
        if self.may_approve() {
            return Ok(());
        }
        let so = if self.mode.is_some() { "so" } else { "and" };
        let agent = Provider::launched(recipe)
            .filter(|(provider, arguments)| !only_prints(*provider, arguments));
        let Some((provider, arguments)) = agent else {
            return if self.tier() >= Tier::Ask {
                Ok(())
            } else {
                Err(format!(
                    "{}, {so} it can't start a terminal, whose commands would count as asking. Ask the person to start the terminal.",
                    self.describe("This agent"),
                ))
            };
        };
        // A Claude terminal that enables interactive bypass switching (or
        // passes bypass directly alongside an unparsed flag) must be refused
        // unless the starter may approve everything itself (#7856). Scan raw
        // arguments before `--` so an unknown CLI flag cannot hide these flags.
        if provider == Provider::Claude {
            let mut raw = arguments.iter().map(String::as_str);
            for argument in raw.by_ref() {
                if argument == "--" {
                    break;
                }
                let flag = argument.split_once('=').map_or(argument, |(flag, _)| flag);
                if flag == "--allow-dangerously-skip-permissions" {
                    return Err(format!(
                        "{}, {so} it can't start a {} terminal with --allow-dangerously-skip-permissions. Ask the person to start the terminal.",
                        self.describe("This agent"),
                        provider.label(),
                    ));
                }
                if flag == "--dangerously-skip-permissions" {
                    return Err(format!(
                        "{}, {so} it can't start a terminal running {} in bypassPermissions mode. Start it in a mode within this agent's own, or ask the person to start the terminal.",
                        self.describe("This agent"),
                        provider.label(),
                    ));
                }
            }
        }
        let Some(options) = terminal_options(provider, arguments) else {
            return Err(format!(
                "{}, {so} it can't start a {} terminal with options cagents can't confirm. Ask the person to start the terminal.",
                self.describe("This agent"),
                provider.label(),
            ));
        };
        // Before any cap its account settings set, which can change after the
        // terminal starts.
        let mode = launched_mode(
            provider,
            recipe,
            Some(&options),
            || crate::chat::claude_settings_default_mode(recipe),
            ClaudeSettings::Configured,
            Settings::Current,
        );
        if provider == Provider::Vibe && crate::chat::vibe_configured_bypass(recipe) {
            return Err(format!(
                "{}, {so} it can't start a {label} terminal: {label}'s own settings (bypass_tool_permissions) may let one run everything without asking. Ask the person to start the terminal.",
                self.describe("This agent"),
                label = provider.label(),
            ));
        }
        let mode = match provider {
            Provider::Antigravity => antigravity_terminal_mode(recipe, arguments, mode)?,
            // Either approves everything, whatever `--approval-mode` says.
            Provider::Muse
                if options
                    .iter()
                    .any(|(flag, _)| matches!(*flag, "--yolo" | "--disable-approval")) =>
            {
                Mode::parse(provider, BYPASS)
            }
            _ => mode,
        };
        let unranked = names_unranked_permissions(provider, &options, mode);
        let mode = mode.filter(|_| !unranked);
        let within = match mode {
            Some(mode) if self.provider_sandbox && self.provider == Some(provider) => {
                let child_sandboxed = match provider {
                    Provider::Muse => muse_sandbox(provider, Some(&options)).is_some(),
                    Provider::Antigravity => crate::agent::antigravity::names_sandbox(arguments),
                    _ => false,
                };
                if child_sandboxed {
                    self.admits(provider, mode)
                } else {
                    self.admits(provider, mode) && mode.reach(provider) <= self.tier()
                }
            }
            Some(mode) => self.admits(provider, mode),
            None => !unranked && self.tier() >= Tier::Ask,
        };
        if !within {
            let mode = mode.map_or_else(
                || "a mode cagents can't confirm".to_owned(),
                |mode| format!("{} mode", mode.name()),
            );
            let instead = if self.omitted(provider).is_ok() {
                "Start it in a mode within this agent's own, or ask"
            } else {
                "Ask"
            };
            return Err(format!(
                "{}, {so} it can't start a terminal running {} in {mode}. {instead} the person to start the terminal.",
                self.describe("This agent"),
                provider.label(),
            ));
        }
        let from_settings = std::cell::Cell::new(false);
        launched_mode(
            provider,
            recipe,
            Some(&options),
            || {
                from_settings.set(true);
                None
            },
            ClaudeSettings::Configured,
            Settings::Unread,
        );
        let naming = if from_settings.get() {
            Some("--permission-mode default".to_owned())
        } else {
            // An ACP agent without a mode of its own to fall back on.
            provider
                .acp()
                .filter(|acp| acp.default_mode.is_none() && acp.named_mode(&options).is_none())
                .map(|acp| format!("{} {}", acp.mode_option, acp.own_mode("default")))
        };
        if let Some(naming) = naming {
            return Err(format!(
                "Name the mode {} starts in, as with {naming}: the settings that would choose it can change after the terminal starts.",
                provider.label(),
            ));
        }
        Ok(())
    }

    /// `mode` for a child, with `on-failure` in the place of Codex's
    /// `on-request` where this session has that itself. Both allow as much, but
    /// Codex's own reviewer can answer under `on-request`, as the account's
    /// configuration says, and only the person ever does under `on-failure`.
    fn keeps_person(&self, mode: Mode) -> Mode {
        match (self.mode, mode) {
            (
                Some(Mode::Codex(Approval::OnFailure, _)),
                Mode::Codex(Approval::OnRequest, sandbox),
            ) => Mode::Codex(Approval::OnFailure, sandbox),
            _ => mode,
        }
    }

    fn codex_child_sandbox(&self) -> Sandbox {
        match self.mode {
            Some(Mode::Codex(_, sandbox)) => sandbox,
            _ if self.tier() == Tier::ReadOnly => Sandbox::ReadOnly,
            _ => Sandbox::WorkspaceWrite,
        }
    }

    /// Bind a launch to both the requesting agent and the original creator of
    /// a saved command. An approval-only Codex request uses the stricter of
    /// their default sandboxes. For an omitted mode, try either agent's default
    /// before looking for the most permissive mode both admit. Where only the
    /// person answers for either, so it is for the child
    /// ([`Self::keeps_person`]).
    #[cfg(feature = "host")]
    pub fn child_within_both(
        &self,
        creator: &Self,
        provider: Provider,
        requested: Option<&str>,
    ) -> Result<String, String> {
        if let Some(requested) = requested {
            let mode = if provider == Provider::Codex
                && let Some((approval, None)) = codex(requested)
            {
                let sandbox = self
                    .codex_child_sandbox()
                    .min(creator.codex_child_sandbox());
                self.child(provider, Some(&Mode::Codex(approval, sandbox).name()))?
            } else {
                self.child(provider, Some(requested))?
            };
            let ranked = Mode::parse(provider, &mode).expect("a validated child mode is rankable");
            if creator.admits(provider, ranked) {
                return Ok(if provider == Provider::Codex {
                    creator.keeps_person(ranked).name()
                } else {
                    mode
                });
            }
            return Err(format!(
                "{}. This command cannot use {} mode {mode} within its creator's permission ceiling.",
                creator.describe("The command's creator"),
                provider.label(),
            ));
        }
        let name = |mode| self.keeps_person(creator.keeps_person(mode)).name();
        let candidate = self.omitted(provider)?;
        if creator.admits(provider, candidate) {
            return Ok(name(candidate));
        }
        if let Ok(candidate) = creator.omitted(provider)
            && self.admits(provider, candidate)
        {
            return Ok(name(candidate));
        }
        Mode::strictest(provider)
            .into_iter()
            .rev()
            .find(|mode| self.admits(provider, *mode) && creator.admits(provider, *mode))
            .map(name)
            .ok_or_else(|| {
                format!(
                    "{}. {} has no mode within both agents' permission ceilings.",
                    creator.describe("The command's creator"),
                    provider.label()
                )
            })
    }

    /// Whether a same-provider child is guaranteed to remain inside this
    /// session's sandbox (Muse enables its sandbox by default; Antigravity
    /// inherits `--sandbox` via [`Self::keeps_sandbox`]). Claude Code's
    /// sandbox is controlled by per-directory settings rather than inherited,
    /// so same-provider delegation is capped at [`Self::tier`] too (#8594).
    fn same_provider_keeps_sandbox(&self) -> bool {
        !self.provider_sandbox
            || matches!(self.provider, Some(Provider::Muse | Provider::Antigravity))
    }

    /// The mode a child of `provider` gets when its mode is omitted: this
    /// session's own for the same provider, when the provider takes it as a
    /// mode and this ceiling admits it, and otherwise its pin.
    fn omitted(&self, provider: Provider) -> Result<Mode, String> {
        match self.mode.filter(|own| {
            self.provider == Some(provider)
                && provider.check_permission_mode(&own.name()).is_ok()
                && self.admits(provider, *own)
        }) {
            Some(own) => Ok(own),
            None => self.pin(provider, Tier::Full),
        }
    }

    /// Whether a child of `provider` in `mode` gets no more than this
    /// session: exactly within its own mode for the same provider (and within
    /// [`Self::tier`] when a same-provider child is not guaranteed to keep
    /// this session's sandbox), and otherwise within its tier.
    fn admits(&self, provider: Provider, mode: Mode) -> bool {
        match self.mode.filter(|_| self.provider == Some(provider)) {
            Some(own) => {
                mode.within(own)
                    && (self.same_provider_keeps_sandbox() || mode.reach(provider) <= self.tier())
            }
            None => mode.reach(provider) <= self.tier(),
        }
    }

    /// `provider`'s mode, as [`Mode::strictest`] names one for each tier, for
    /// the highest tier up to `cap` that this session admits, so that the pin
    /// is always within the ceiling.
    fn pin(&self, provider: Provider, cap: Tier) -> Result<Mode, String> {
        Mode::strictest(provider)
            .into_iter()
            .rev()
            .find(|mode| mode.tier() <= cap && self.admits(provider, *mode))
            .ok_or_else(|| {
                format!(
                    "{}, and {} has no mode that strict, so it can't start one.",
                    self.describe("This agent"),
                    provider.label(),
                )
            })
    }
}

/// The mode an Antigravity terminal runs in as it starts, for
/// [`Ceiling::terminal_child`]: the one its command line names, capped at
/// asking by cagents' own review policy, which its settings can't change
/// afterwards; or, when it names none, its account's `always-proceed` as its
/// bypass. Refused when settings cagents doesn't read or can't rank decide.
#[cfg(feature = "host")]
fn antigravity_terminal_mode(
    recipe: &crate::model::LaunchRecipe,
    arguments: &[String],
    named: Option<Mode>,
) -> Result<Option<Mode>, String> {
    use crate::agent::antigravity::{self, ToolPermission};
    const NAME: &str =
        "Name its mode, as with --mode default, or ask the person to start the terminal.";
    if antigravity::terminal_settings_options(arguments)
        .any(|(_, value)| !value.is_some_and(antigravity::is_terminal_permission_override))
    {
        return Err(
            "cagents doesn't read the settings file this terminal's --settings names, which could let Antigravity run with nothing asking. Leave it out and name its mode, as with --mode default, or ask the person to start the terminal.".to_owned(),
        );
    }
    // Its bypass switch approves what cagents' review policy would review.
    if antigravity::bypass_options(arguments).next().is_some() {
        return Ok(Some(Mode::Acp(Claude::BypassPermissions, BYPASS)));
    }
    if antigravity::terminal_permission_override(arguments).is_some() {
        return Ok(named.filter(|mode| mode.tier() <= Tier::Ask));
    }
    if crate::chat::antigravity_names_permissions(recipe) {
        return Ok(named);
    }
    let settings = crate::chat::antigravity_account_settings(recipe).map_err(|_| {
        format!("cagents can't read this terminal's Antigravity settings, which could let it run with nothing asking. {NAME}")
    })?;
    let Some(settings) = settings else {
        return Ok(named);
    };
    let permission = ToolPermission::from_settings(&settings).ok_or_else(|| {
        format!("cagents doesn't recognize the toolPermission in this terminal's Antigravity settings, which could let it run with nothing asking. {NAME}")
    })?;
    Ok(if permission.proceeds_without_asking() {
        Some(Mode::Acp(Claude::BypassPermissions, BYPASS))
    } else {
        named
    })
}

/// Muse's sandbox, which is on in every mode unless its launch turns it off
/// with `--disable-sandbox` or `--yolo`. A command line cagents can't read,
/// a switch given a value, or a wrapper script that adds the switch out of
/// cagents' sight keeps it. It confines the session's own commands without
/// ranking its mode lower.
#[cfg(feature = "host")]
fn muse_sandbox(provider: Provider, options: Option<Options<'_>>) -> Option<Restriction> {
    if provider != Provider::Muse {
        return None;
    }
    let disabled = options.is_some_and(|options| {
        options
            .iter()
            .any(|(flag, value)| value.is_none() && matches!(*flag, "--disable-sandbox" | "--yolo"))
    });
    (!disabled).then_some(Restriction::Sandbox)
}

/// What restricts an Antigravity terminal beyond its mode: its `--sandbox`,
/// and its account settings' sandbox, strict review or permission rules, as
/// [`crate::agent::antigravity::restrictions`] reads them. Settings named on
/// the command line, other than cagents' own review policy, or account
/// settings that can't be read, may restrict it in any of those ways.
#[cfg(feature = "host")]
fn antigravity_terminal_restrictions(
    recipe: &crate::model::LaunchRecipe,
    arguments: &[String],
) -> Vec<Restriction> {
    use crate::agent::antigravity;
    let mut active = Vec::new();
    let cli_sandbox = antigravity::names_sandbox(arguments);
    if cli_sandbox {
        active.push(Restriction::Sandbox);
    }
    let overrides = antigravity::terminal_settings_options(arguments)
        .map(|(_, value)| value)
        .collect::<Vec<_>>();
    if overrides
        .iter()
        .any(|value| !value.is_some_and(antigravity::is_terminal_permission_override))
    {
        active.push(Restriction::UnreadableSettings);
        return active;
    }
    // Its bypass switch approves what the settings would review, but keeps
    // their sandbox and rules. With a value, it doesn't lift the review here.
    let reviewed = !antigravity::bypass_options(arguments)
        .any(|range| arguments[range.start] == antigravity::BYPASS_SWITCH);
    match crate::chat::antigravity_account_settings(recipe) {
        Ok(settings) => {
            for restriction in
                antigravity::restrictions(arguments, &settings.unwrap_or_default(), reviewed)
            {
                if !(restriction == Restriction::Sandbox && cli_sandbox) {
                    active.push(restriction);
                }
            }
        }
        Err(_) => active.push(Restriction::UnreadableSettings),
    }
    // cagents' own review policy sits over the account's settings, which
    // keep their sandbox.
    if active
        .iter()
        .all(|restriction| *restriction == Restriction::Sandbox)
    {
        match overrides.last() {
            Some(Some(antigravity::TERMINAL_STRICT_SETTINGS)) => {
                active.push(Restriction::StrictReview);
            }
            Some(_) => active.push(Restriction::Review),
            None => {}
        }
    }
    active
}

/// Whether an Antigravity session started from `recipe` with `arguments` runs
/// in its sandbox, by its command line or its account's settings. `None` when
/// those can't be read.
#[cfg(feature = "host")]
pub fn antigravity_launch_sandboxed(
    recipe: &crate::model::LaunchRecipe,
    arguments: &[String],
) -> Option<bool> {
    let active = antigravity_terminal_restrictions(recipe, arguments);
    if active.contains(&Restriction::Sandbox) {
        Some(true)
    } else if active.contains(&Restriction::UnreadableSettings) {
        None
    } else {
        Some(false)
    }
}

/// Whether a Muse command line withholds writes or the shell, whatever the
/// rest of it is: a value that reads as either only makes the ceiling
/// stricter.
#[cfg(feature = "host")]
fn withholds_tools(provider: Provider, arguments: &[String]) -> bool {
    provider == Provider::Muse
        && arguments
            .iter()
            .take_while(|argument| *argument != "--")
            .any(|argument| WITHHOLDING.contains(&argument.split('=').next().unwrap_or(argument)))
}

/// A provider may confirm the approval mode without reporting restrictions
/// on what that mode actually authorizes. Never delegate the unrestricted
/// mode from a conversation with either kind of restriction.
#[cfg(feature = "host")]
fn tool_restrictions(provider: Provider, arguments: &[String]) -> Vec<Restriction> {
    let mut active = Vec::new();
    if withholds_tools(provider, arguments) {
        active.push(Restriction::WithheldTools);
    }
    if provider == Provider::Antigravity && crate::agent::antigravity::names_sandbox(arguments) {
        active.push(Restriction::Sandbox);
    }
    if provider == Provider::Antigravity
        && crate::agent::antigravity::terminal_settings_options(arguments)
            .last()
            .is_some_and(|(_, value)| {
                value == Some(crate::agent::antigravity::TERMINAL_STRICT_SETTINGS)
            })
    {
        active.push(Restriction::StrictReview);
    }
    active
}

/// Muse's switches that withhold a tool from every mode.
#[cfg(feature = "host")]
const WITHHOLDING: [&str; 2] = ["--disable-write", "--disable-shell"];

/// How a command line that names no mode of its own is counted, where its
/// provider's settings choose one.
#[cfg(feature = "host")]
#[derive(Clone, Copy)]
enum Settings<'a> {
    /// Not read: as naming none.
    Unread,
    /// As they are now, for a session about to start with them.
    Starting,
    /// As they are now.
    Current,
    /// As they are now, but never above what they gave this session before.
    Session(&'a str),
}

/// How a settings-derived Claude `defaultMode` is bounded when no explicit
/// command-line flag or environment variable named the mode.
#[cfg(feature = "host")]
#[derive(Clone, Copy)]
enum ClaudeSettings {
    /// Trust the configured mode (for launch-time snapshots and terminals
    /// already bounded by their launch snapshot).
    Configured,
    /// Cap any settings-derived mode above [`Tier::Ask`] at asking so an
    /// observed agent CLI cannot raise its own ceiling by editing Claude's
    /// settings files (#7870).
    CappedAtAsk,
}

/// The options of a provider command line, as [`launched_options`] reads them.
#[cfg(feature = "host")]
type Options<'a> = &'a [(&'a str, Option<&'a str>)];

/// The mode a provider CLI's command line and environment start it in, when
/// they name one cagents can rank, falling back to the mode Claude's settings
/// choose, which `claude_settings` reads, or Oh My Pi's, as `omp_settings`
/// says to read them.
#[cfg(feature = "host")]
fn launched_mode(
    provider: Provider,
    recipe: &crate::model::LaunchRecipe,
    options: Option<Options<'_>>,
    claude_settings: impl FnOnce() -> Option<String>,
    claude_settings_policy: ClaudeSettings,
    omp_settings: Settings<'_>,
) -> Option<Mode> {
    let environment = |name: &str| {
        (!recipe.unset_environment.contains(name))
            .then(|| recipe.environment.get(name).cloned())
            .flatten()
    };
    let options = options?;
    let last = |flags: &[&str]| {
        options
            .iter()
            .rev()
            .find(|(flag, _)| flags.contains(flag))
            .map(|(_, value)| *value)
    };
    let switch = |flags: &[&str]| options.iter().any(|(flag, _)| flags.contains(flag));
    match provider {
        Provider::Claude => {
            if switch(&["--dangerously-skip-permissions"]) {
                return Some(Mode::Claude(Claude::BypassPermissions));
            }
            let named = last(&["--permission-mode"])
                .flatten()
                .map(str::to_owned)
                .or_else(|| environment("CLAUDE_CODE_PERMISSION_MODE"));
            // Settings the command line names or leaves out decide the rest,
            // which the account's own settings then do not show. `--bare` and
            // `--safe-mode` leave none out.
            if named.is_none() && switch(&["--settings", "--setting-sources"]) {
                return None;
            }
            let (named, from_settings) = match named {
                Some(named) => (named, false),
                None => (claude_settings()?, true),
            };
            // Only the options cagents launches it with make it read-only.
            // Claude Code knows no mode by this name, and starts in `default`
            // where its environment or settings give it.
            if named == READ_ONLY {
                return None;
            }
            let mode = Mode::parse(provider, &named)?;
            if from_settings
                && matches!(claude_settings_policy, ClaudeSettings::CappedAtAsk)
                && mode.tier() > Tier::Ask
            {
                return None;
            }
            Some(mode)
        }
        Provider::Codex => {
            if switch(&["--yolo", "--dangerously-bypass-approvals-and-sandbox"]) {
                return Some(Mode::Codex(Approval::Never, Sandbox::DangerFullAccess));
            }
            // A profile or configuration override may set either, so only
            // a command line naming both is known. The reasoning effort and
            // the instructions an agent's launch names set neither.
            if switch(&["-p", "--profile"])
                || options.iter().any(|(flag, value)| {
                    matches!(*flag, "-c" | "--config")
                        && !value.is_some_and(crate::chat::fresh::codex_config_carries)
                })
            {
                return None;
            }
            let full_auto = switch(&["--full-auto"]);
            let approval = last(&["-a", "--ask-for-approval"])
                .map(|value| value.and_then(Approval::parse))
                .unwrap_or(full_auto.then_some(Approval::OnRequest))?;
            let sandbox = last(&["-s", "--sandbox"])
                .map(|value| value.and_then(Sandbox::parse))
                .unwrap_or(full_auto.then_some(Sandbox::WorkspaceWrite))?;
            Some(Mode::Codex(approval, sandbox))
        }
        Provider::Omp => {
            // Oh My Pi approves every tool for a session started with
            // `--auto-approve`, or `--yolo`, whatever `--approval-mode` says.
            if switch(&["--auto-approve", "--yolo"]) {
                return Some(Mode::Omp(Omp::Yolo));
            }
            if let Some(named) = last(&["--approval-mode"]) {
                return Mode::parse(provider, named?);
            }
            // Otherwise its settings choose, as Oh My Pi itself reads them.
            let values = |flag: &'static str| {
                options
                    .iter()
                    .filter(move |(named, _)| *named == flag)
                    .filter_map(|(_, value)| *value)
            };
            let scope = crate::agent::OmpSettingsScope {
                profile: values("--profile").next_back(),
                config: values("--config").collect(),
                cwd: values("--cwd").next_back(),
            };
            let configured =
                |session| crate::agent::omp_configured_approval_mode(recipe, &scope, session);
            let mode = match omp_settings {
                Settings::Unread => None,
                Settings::Starting => crate::agent::omp_read_approval_mode(recipe, &scope),
                Settings::Current => configured(None),
                Settings::Session(session) => configured(Some(session)),
            };
            Mode::parse(provider, &mode?)
        }
        provider if provider.is_acp() => {
            // Antigravity's sandbox and settings, which can restrict any
            // mode, including its bypass switch, cap it as a restriction.
            match provider {
                Provider::Antigravity if switch(&["--dangerously-skip-permissions"]) => {
                    return Some(Mode::Acp(Claude::BypassPermissions, BYPASS));
                }
                Provider::Muse if switch(&WITHHOLDING) => {
                    return None;
                }
                _ => {}
            }
            let acp = provider.acp()?;
            let named = acp.named_mode(options);
            // OpenCode's settings may start it in any agent when its command
            // line names none.
            if provider == Provider::OpenCode && named.is_none() {
                return None;
            }
            // Only the options cagents launches Muse with make it read-only.
            if provider == Provider::Muse && named == Some(crate::agent::muse::READ_ONLY) {
                return None;
            }
            let meaning = acp.mode_meaning(named.or(acp.default_mode)?);
            // Its bypass is the switch above, never a value of its mode
            // option.
            if provider == Provider::Antigravity && meaning == BYPASS {
                return None;
            }
            Mode::parse(provider, meaning)
        }
        _ => None,
    }
}

#[cfg(feature = "host")]
fn claude_sandbox(
    provider: Provider,
    recipe: &crate::model::LaunchRecipe,
    arguments: &[String],
    observed: bool,
) -> Option<Restriction> {
    if provider != Provider::Claude {
        return None;
    }
    match crate::chat::claude_settings_sandbox(recipe, arguments, observed) {
        crate::chat::ClaudeSandbox::Disabled => None,
        crate::chat::ClaudeSandbox::Enabled => Some(Restriction::Sandbox),
        crate::chat::ClaudeSandbox::Unreadable => Some(Restriction::UnreadableSettings),
    }
}

/// Whether a provider's command line has it only print its help or version,
/// so that it starts no agent and is a program like any other. Codex reads the
/// option after any words, Claude after a command's own name.
#[cfg(feature = "host")]
fn only_prints(provider: Provider, arguments: &[String]) -> bool {
    arguments.split_last().is_some_and(|(last, words)| {
        matches!(last.as_str(), "--help" | "-h" | "--version" | "-V")
            && match provider {
                Provider::Codex => words.iter().all(|word| !word.starts_with('-')),
                Provider::Claude if words.len() == 1 => {
                    matches!(words[0].as_str(), "mcp" | "plugin")
                }
                _ => words.is_empty(),
            }
    })
}

/// Whether a terminal's command line, which starts it in `mode` as far as
/// cagents can tell, also names permissions that could let it do more: part
/// of a Codex mode, or a configuration value or profile that sets one. What a
/// Codex profile, a project it is told to trust or a feature may do isn't
/// known from here.
#[cfg(feature = "host")]
fn names_unranked_permissions(
    provider: Provider,
    options: Options<'_>,
    mode: Option<Mode>,
) -> bool {
    let named = |flags: &[&str]| {
        options
            .iter()
            .rev()
            .find(|(flag, _)| flags.contains(flag))
            .and_then(|(_, value)| *value)
    };
    let configures = |matches: fn(&str) -> bool| {
        options.iter().any(|(flag, value)| {
            matches!(*flag, "-c" | "--config")
                && value.is_some_and(|value| {
                    let key = value.split_once('=').map_or(value, |(key, _)| key);
                    matches(key.trim())
                })
        })
    };
    fn names_permission(key: &str) -> bool {
        ["approval", "sandbox", "permission"]
            .iter()
            .any(|part| key.contains(part))
    }
    match provider {
        Provider::Codex if mode.is_none() => {
            let sandbox = named(&["-s", "--sandbox"]);
            options
                .iter()
                .any(|(flag, _)| matches!(*flag, "-p" | "--profile"))
                || configures(|key| {
                    names_permission(key)
                        || ["profile", "projects", "features"]
                            .iter()
                            .any(|start| key.starts_with(start))
                })
                || sandbox == Some("danger-full-access")
                || (named(&["-a", "--ask-for-approval"]) == Some("never")
                    && sandbox != Some("read-only"))
        }
        Provider::Muse => {
            configures(names_permission) || named(&["--permission-profile"]).is_some()
        }
        // `--auto` approves what the mode would ask about, and its settings
        // say what any other agent it starts in may do.
        Provider::OpenCode => mode.is_none() || options.iter().any(|(flag, _)| *flag == "--auto"),
        // Each trusts a folder without asking, whose hooks and tool
        // permissions then hold, or lets Vibe work in one more.
        Provider::Vibe => options
            .iter()
            .any(|(flag, _)| matches!(*flag, "--trust" | "--worktree" | "--add-dir")),
        _ => false,
    }
}

/// The options a provider command line passes, as `(flag, value)`, the last
/// of each counting as in each CLI. A positional argument, such as a prompt or
/// a subcommand, is skipped, and everything after `--` is the prompt's. An
/// option this does not know leaves unknown whether the next argument is its
/// value or an option of its own, so the whole command line is unknown.
#[cfg(feature = "host")]
pub(crate) fn launched_options(
    provider: Provider,
    arguments: &[String],
) -> Option<Vec<(&str, Option<&str>)>> {
    read_options(provider, arguments, |_| None).map(|(options, _)| options)
}

/// [`launched_options`] for a terminal an agent asks to start, which also
/// knows the options that have no part in what it may do: refusing those
/// would refuse ordinary launches. What each takes is from its CLI's help. A
/// session's own ceiling isn't read with these, so none is raised by them.
#[cfg(feature = "host")]
fn terminal_options(provider: Provider, arguments: &[String]) -> Option<Vec<(&str, Option<&str>)>> {
    use crate::chat::fresh::ArgumentArity::{Switch, Value, Values};
    let (mut options, words) = read_options(provider, arguments, |flag| match provider {
        Provider::Claude => None,
        Provider::Codex => match flag {
            "--image" | "-i" => Some(Values),
            "--color"
            | "--local-provider"
            | "--output-last-message"
            | "-o"
            | "--output-schema"
            | "--thread-source"
            // `review`
            | "--base"
            | "--commit"
            | "--title" => Some(Value),
            "--all"
            | "--device-auth"
            | "--ephemeral"
            | "--include-non-interactive"
            | "--json"
            | "--no-daemon"
            | "--oss"
            | "--skip-git-repo-check"
            | "--strict-config"
            | "--uncommitted"
            | "--with-api-key"
            | "--worktree" => Some(Switch),
            _ => None,
        },
        Provider::Omp => match flag {
            "--alias"
            | "--api-key"
            | "--export"
            | "--max-time"
            | "--prewalk-into"
            | "--system-prompt-template" => Some(Value),
            "--allow-home"
            | "--external-thinking"
            | "--from-claude"
            | "--from-codex"
            | "--no-prewalk"
            | "--no-session"
            | "--prewalk"
            | "--print"
            | "-p"
            | "--print-thoughts" => Some(Switch),
            _ => None,
        },
        Provider::Antigravity => match flag {
            "--disable-slash-commands"
            | "--hub"
            | "--new-project"
            | "--no-server"
            | "--remote-agent"
            | "--remote-control"
            | "--server" => Some(Switch),
            "--hub-port" => Some(Value),
            _ => crate::agent::antigravity::takes_value(flag).then_some(Value),
        },
        Provider::Muse => match flag {
            "--echo-delay-ms" | "--image" => Some(Value),
            // Its optional value reads as a prompt.
            "--worktree" | "-w" => Some(Switch),
            _ => None,
        },
        Provider::OpenCode => match flag {
            "--version" | "-v" | "--help" | "-h" => Some(Switch),
            _ => None,
        },
        Provider::Vibe => match flag {
            "--max-price"
            | "--max-tokens"
            | "--max-turns"
            | "--output"
            | "--output-dir"
            | "--prompt-file"
            | "--system-prompt-file"
            | "--time-limit" => Some(Value),
            // The optional value of `-p` and `--worktree` reads as a prompt.
            "-p" | "--prompt" | "--worktree" | "--check-upgrade" | "--setup" | "--version"
            | "-v" | "--help" | "-h" => Some(Switch),
            _ => None,
        },
    })?;
    // `codex exec` asks nobody: whatever its approval policy, it runs what
    // its sandbox allows and turns down the rest. So does a review, which
    // takes a prompt too. Codex reads either after other words, as in
    // `codex hi exec`; one that is only a word here is refused as well.
    let asks_nobody = provider == Provider::Codex
        && words
            .iter()
            .any(|word| matches!(*word, "exec" | "e" | "review"));
    if asks_nobody {
        options.push(("--ask-for-approval", Some("never")));
    }
    Some(options)
}

#[cfg(feature = "host")]
type ReadOptions<'a> = Vec<(&'a str, Option<&'a str>)>;

/// The options `arguments` pass, and the other words, any of which may be a
/// subcommand.
#[cfg(feature = "host")]
fn read_options<'a>(
    provider: Provider,
    arguments: &'a [String],
    unlisted: impl Fn(&str) -> Option<crate::chat::fresh::ArgumentArity>,
) -> Option<(ReadOptions<'a>, Vec<&'a str>)> {
    use crate::chat::fresh::{ArgumentArity, claude_arity};
    let arity = |flag: &str| {
        let acp = provider.acp();
        if provider.is_switch(flag) || provider.is_latest_selector(flag) {
            Some(ArgumentArity::Switch)
        } else if provider.is_value_option(flag)
            || provider.is_cwd_option(flag)
            || acp.is_some_and(|acp| flag == acp.mode_option || flag == acp.effort_option)
        {
            Some(ArgumentArity::Value)
        } else if provider == Provider::Claude {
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
        } else if provider == Provider::Codex && matches!(flag, "--full-auto" | "--yolo") {
            Some(ArgumentArity::Switch)
        } else if provider == Provider::Omp && flag == "--mode" {
            Some(ArgumentArity::Value)
        } else {
            unlisted(flag)
        }
    };
    let mut options = Vec::new();
    let mut words = Vec::new();
    let mut arguments = arguments.iter().map(String::as_str).peekable();
    while let Some(argument) = arguments.next() {
        if argument == "--" {
            break;
        }
        if !argument.starts_with('-') || argument == "-" {
            words.push(argument);
            continue;
        }
        let (flag, inline) = argument
            .split_once('=')
            .map_or((argument, None), |(flag, value)| (flag, Some(value)));
        // A conversation selector's value is optional, as in `claude --resume`.
        if provider.is_identity_option(flag) {
            if inline.is_none() {
                arguments.next_if(|next| !next.starts_with('-'));
            }
            continue;
        }
        let value = match (arity(flag)?, inline) {
            (_, Some(value)) => Some(value),
            (ArgumentArity::Switch, None) => None,
            (ArgumentArity::Value, None) => Some(arguments.next()?),
            (ArgumentArity::Values, None) => {
                let first = arguments.next_if(|next| !next.starts_with('-'));
                while let Some(word) = arguments.next_if(|next| !next.starts_with('-')) {
                    words.push(word);
                }
                first
            }
        };
        options.push((flag, value));
    }
    Some((options, words))
}

/// A session's ceiling as its own daemon states it to a linked device, which
/// then holds the session's capability there to it. The names are the ones
/// [`Mode`] reads, so the device ranks the same mode the session runs in.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StatedCeiling {
    pub provider: Option<Provider>,
    pub mode: Option<String>,
}

impl StatedCeiling {
    /// The bytes a device proof signs for this ceiling, so that no one
    /// relaying the proof can raise it.
    pub fn signed_bytes(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(2 + self.mode.as_ref().map_or(0, String::len));
        bytes.push(self.provider.map_or(0, |provider| provider as u8 + 1));
        match &self.mode {
            Some(mode) => {
                bytes.push(1);
                bytes.extend_from_slice(mode.as_bytes());
            }
            None => bytes.push(0),
        }
        bytes
    }
}

impl Ceiling {
    /// This ceiling as a linked device is told it.
    pub fn stated(&self) -> StatedCeiling {
        // `StatedCeiling` carries no separate sandbox bit, so a sandboxed
        // session whose mode exceeds `Tier::AutoEdit` cannot be stated at that
        // mode without risking an unsandboxed child on the peer.
        let mode = if self.provider_sandbox
            && self.mode.is_some_and(|mode| mode.tier() > Tier::AutoEdit)
        {
            None
        } else {
            self.mode.map(Mode::name)
        };
        StatedCeiling {
            provider: self.provider,
            mode,
        }
    }

    /// The ceiling another daemon stated. A mode this one cannot read is
    /// refused rather than counted as asking, which could be more than the
    /// session has.
    pub fn from_stated(stated: &StatedCeiling) -> Result<Self, String> {
        let unreadable = || "The device could not read this session's permission mode".to_owned();
        let mode = match (&stated.mode, stated.provider) {
            (None, _) => None,
            (Some(_), None) => return Err(unreadable()),
            (Some(name), Some(provider)) => {
                Some(Mode::named(provider, name).ok_or_else(unreadable)?)
            }
        };
        Ok(Self {
            provider: stated.provider,
            mode,
            capped: None,
            reported: None,
            sandbox: None,
            provider_sandbox: false,
            unproven_origin: false,
            keeps_sandbox: if stated.provider.is_some() {
                KeepsSandbox::No
            } else {
                KeepsSandbox::Unknown
            },
        })
    }
}

#[cfg(test)]
mod tests;
