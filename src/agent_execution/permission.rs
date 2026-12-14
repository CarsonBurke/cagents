//! The permission ceiling a hosted agent places on the agents it starts.
//!
//! An agent never grants a child more than it has itself: a child's
//! permission mode and sandbox are equal to or stricter than its spawning
//! session's. Within one provider modes compare exactly. Across providers they
//! compare on a coarse [`Tier`], which each mode reaches by what it lets the
//! agent do without asking anyone. A mode this module cannot rank is refused
//! for an agent caller; a session whose own mode it cannot confirm or rank
//! counts as [`Tier::Ask`]. A person's own connection has no ceiling.

use crate::agent::Provider;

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

/// Claude's modes, which an ACP agent also names its own by, from strictest.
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
            // A terminal alias, such as Muse's `untrusted`, names its meaning.
            Provider::Antigravity | Provider::Muse => {
                let meaning = provider.acp()?.mode_meaning(value);
                let meaning = *provider
                    .permission_modes()
                    .iter()
                    .find(|mode| **mode == meaning)?;
                Claude::parse(meaning).map(|mode| Self::Acp(mode, meaning))
            }
        }
    }

    /// Whether an agent in this mode asks a person before going beyond it,
    /// rather than never asking or never needing to.
    fn asks(self) -> bool {
        match self {
            // These deny what they would otherwise ask about.
            Self::Codex(Approval::Never, _)
            | Self::Claude(Claude::DontAsk)
            | Self::Acp(Claude::DontAsk, _) => false,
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
            Self::Claude(Claude::Plan) => Tier::ReadOnly,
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
    /// gives it.
    fn reach(self) -> Tier {
        match self {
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
            _ => self.reach() <= ceiling.tier(),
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
            // Only the modes the agent has, the strictest of each tier.
            Provider::Antigravity | Provider::Muse => {
                let mut modes: Vec<_> = provider
                    .permission_modes()
                    .iter()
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
        }
    }
}

/// Whether an agent started in `provider`'s `mode` asks a person before going
/// beyond it, when cagents can rank the mode.
pub fn asks(provider: Provider, mode: &str) -> Option<bool> {
    Mode::parse(provider, mode).map(Mode::asks)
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
}

/// What restricts a session beyond what its provider reports of its mode,
/// which neither the agents it starts nor its own terminals may escape.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
        }
    }

    /// A provider CLI's mode as its terminal launched it. A person can change
    /// it in the terminal afterwards, as with Claude's Shift+Tab, which the
    /// launch does not show.
    #[cfg(feature = "host")]
    pub fn launched(recipe: &crate::model::LaunchRecipe) -> Self {
        Self::launched_reading(recipe, Settings::Current)
    }

    /// [`Self::launched`] for the running terminal `session`, which is never
    /// counted above the mode its settings first gave it: an agent whose
    /// mode lets it write them unasked doesn't raise its own ceiling.
    #[cfg(feature = "host")]
    pub fn terminal(recipe: &crate::model::LaunchRecipe, session: &str) -> Self {
        Self::launched_reading(recipe, Settings::Session(session))
    }

    #[cfg(feature = "host")]
    fn launched_reading(recipe: &crate::model::LaunchRecipe, settings: Settings<'_>) -> Self {
        let Some((provider, arguments)) = Provider::launched(recipe) else {
            return Self::unknown();
        };
        let ceiling = Self {
            provider: Some(provider),
            mode: launched_mode(
                provider,
                recipe,
                arguments,
                || crate::chat::claude_settings_default_mode(recipe),
                settings,
            ),
            capped: None,
            reported: None,
            sandbox: muse_sandbox(provider, arguments)
                .and_then(|restriction| restriction.sandbox(Some(provider))),
        };
        match (provider == Provider::Antigravity)
            .then(|| antigravity_terminal_restriction(recipe, arguments))
            .flatten()
        {
            Some(restriction) => ceiling.restricted(restriction),
            None => ceiling,
        }
    }

    /// A native conversation's mode: the one its provider confirmed, or,
    /// while it has confirmed none cagents can rank, the stricter of asking
    /// and the mode it was launched in. A native Codex thread names no mode
    /// for a policy or sandbox cagents doesn't know, such as a granular
    /// policy, so a child started strictly keeps its launch's ceiling until
    /// its thread confirms one. A mode cagents can't rank never borrows a
    /// looser launched or earlier mode: it may be stricter than either.
    #[cfg(feature = "host")]
    pub fn conversation(
        provider: Provider,
        confirmed: Option<&str>,
        recipe: &crate::model::LaunchRecipe,
    ) -> Self {
        let confirmed = Self {
            sandbox: muse_sandbox(provider, &recipe.arguments)
                .and_then(|restriction| restriction.sandbox(Some(provider))),
            ..Self::confirmed(provider, confirmed)
        };
        let ceiling = if confirmed.mode.is_some() {
            confirmed
        } else {
            let launched = Self {
                provider: Some(provider),
                // A native Oh My Pi conversation confirms the mode its settings
                // gave it, so one that confirmed none couldn't read them.
                mode: launched_mode(
                    provider,
                    recipe,
                    &recipe.arguments,
                    || crate::chat::claude_settings_default_mode(recipe),
                    Settings::Unread,
                ),
                capped: None,
                reported: None,
                sandbox: confirmed.sandbox.clone(),
            };
            if launched.mode.is_some() && launched.tier() <= Tier::Ask {
                launched
            } else {
                confirmed
            }
        };
        match tool_restriction(provider, &recipe.arguments) {
            Some(restriction) => ceiling.restricted(restriction),
            None => ceiling,
        }
    }

    /// This ceiling under `restriction`, which the provider's reported mode
    /// omits: it keeps any stricter known mode and otherwise counts as
    /// asking, so the agents the session starts ask a person for what the
    /// restriction would have stopped. A sandbox also keeps the session from
    /// starting its own terminals; see [`Ceiling::sandbox`].
    pub fn restricted(mut self, restriction: Restriction) -> Self {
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
        self.mode.map_or(Tier::Ask, Mode::tier)
    }

    /// The stricter of two ceilings on one caller, as on an agent CLI running
    /// in a terminal another agent started: the one that lets less happen
    /// without asking, or `self` when both let as much happen.
    /// A sandbox either one confines it in still confines it.
    pub fn within(self, other: Self) -> Self {
        let (mut stricter, looser) = if other.tier() < self.tier() {
            (other, self)
        } else {
            (self, other)
        };
        if stricter.sandbox().is_none()
            && let Some(sandbox) = looser.sandbox()
        {
            stricter.sandbox = Some(sandbox.into());
        }
        stricter
    }

    /// Whether the session may approve a tool request for an agent it
    /// started: only when it runs with nothing asking itself.
    pub fn may_approve(&self) -> bool {
        self.tier() == Tier::Full
    }

    /// Where a sandbox confines the session's own commands, as in "inside
    /// Codex's workspace-write sandbox", or why cagents can't rule one out;
    /// `None` when its provider runs them unsandboxed. A terminal or browser
    /// pane the daemon starts for the session runs outside any sandbox, so
    /// it is the session's own to start only when nothing confines it: its
    /// provider already approved the `cagents` command that asks, as it
    /// would have approved running the program itself, but a sandbox the
    /// daemon's socket is reachable from would be escaped. Claude and Oh My
    /// Pi modes keep no sandbox; Muse keeps one whatever its mode unless its
    /// launch turns it off; a session cagents doesn't recognise, such as a
    /// plain shell, may run in one.
    pub fn sandbox(&self) -> Option<String> {
        if let Some(sandbox) = &self.sandbox {
            return Some(sandbox.to_string());
        }
        match (self.provider, self.mode.or(self.capped)) {
            (_, Some(Mode::Codex(_, sandbox @ (Sandbox::ReadOnly | Sandbox::WorkspaceWrite)))) => {
                Some(format!("inside Codex's {} sandbox", sandbox.name()))
            }
            (_, Some(_)) | (Some(Provider::Claude | Provider::Omp | Provider::Muse), None) => None,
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
    /// for that policy, not for leaving the sandbox.
    pub fn child(&self, provider: Provider, requested: Option<&str>) -> Result<String, String> {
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
                Mode::Codex(approval, sandbox)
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
                self.describe("This agent"),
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
    /// program, or a provider CLI whose mode cagents can't tell, counts as
    /// asking. Settings files could change after the terminal starts, so a
    /// cap Antigravity's account settings set doesn't count, and a Claude
    /// Code mode its settings choose is named on the command line unless
    /// nothing asks this session.
    #[cfg(feature = "host")]
    pub fn terminal_child(&self, recipe: &crate::model::LaunchRecipe) -> Result<(), String> {
        // Nothing runs looser than nothing asking.
        if self.may_approve() {
            return Ok(());
        }
        let so = if self.mode.is_some() { "so" } else { "and" };
        let Some((provider, arguments)) = Provider::launched(recipe) else {
            return if self.tier() >= Tier::Ask {
                Ok(())
            } else {
                Err(format!(
                    "{}, {so} it can't start a terminal, whose commands would count as asking. Ask the person to start the terminal.",
                    self.describe("This agent"),
                ))
            };
        };
        // Before any cap its account settings set, which can change after the
        // terminal starts.
        let mode = launched_mode(
            provider,
            recipe,
            arguments,
            || crate::chat::claude_settings_default_mode(recipe),
            Settings::Current,
        );
        let mode = match provider {
            Provider::Antigravity => antigravity_terminal_mode(recipe, arguments, mode)?,
            _ => mode,
        };
        let within = match mode {
            Some(mode) => self.admits(provider, mode),
            None => self.tier() >= Tier::Ask,
        };
        if !within {
            let mode = mode.map_or_else(
                || "a mode cagents can't confirm".to_owned(),
                |mode| format!("{} mode", mode.name()),
            );
            return Err(format!(
                "{}, {so} it can't start a terminal running {} in {mode}. Start it in a mode within this agent's own, or ask the person to start the terminal.",
                self.describe("This agent"),
                provider.label(),
            ));
        }
        let from_settings = std::cell::Cell::new(false);
        launched_mode(
            provider,
            recipe,
            arguments,
            || {
                from_settings.set(true);
                None
            },
            Settings::Unread,
        );
        if from_settings.get() {
            return Err(format!(
                "Name the mode {} starts in, as with --permission-mode default: the settings that would choose it can change after the terminal starts.",
                provider.label(),
            ));
        }
        Ok(())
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
    /// before looking for the most permissive mode both admit.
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
                return Ok(mode);
            }
            return Err(format!(
                "{}. This command cannot use {} mode {mode} within its creator's permission ceiling.",
                creator.describe("The command's creator"),
                provider.label(),
            ));
        }
        let candidate = self.omitted(provider)?;
        if creator.admits(provider, candidate) {
            return Ok(candidate.name());
        }
        if let Ok(candidate) = creator.omitted(provider)
            && self.admits(provider, candidate)
        {
            return Ok(candidate.name());
        }
        Mode::strictest(provider)
            .into_iter()
            .rev()
            .find(|mode| self.admits(provider, *mode) && creator.admits(provider, *mode))
            .map(Mode::name)
            .ok_or_else(|| {
                format!(
                    "{}. {} has no mode within both agents' permission ceilings.",
                    creator.describe("The command's creator"),
                    provider.label()
                )
            })
    }

    /// The mode a child of `provider` gets when its mode is omitted: this
    /// session's own for the same provider, when the provider takes it as a
    /// mode, and otherwise its pin.
    fn omitted(&self, provider: Provider) -> Result<Mode, String> {
        match self.mode.filter(|own| {
            self.provider == Some(provider) && provider.check_permission_mode(&own.name()).is_ok()
        }) {
            Some(own) => Ok(own),
            None => self.pin(provider, Tier::Full),
        }
    }

    /// Whether a child of `provider` in `mode` gets no more than this
    /// session: exactly within its own mode for the same provider, and
    /// otherwise within its tier.
    fn admits(&self, provider: Provider, mode: Mode) -> bool {
        match self.mode.filter(|_| self.provider == Some(provider)) {
            Some(own) => mode.within(own),
            None => mode.reach() <= self.tier(),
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
    if antigravity::terminal_permission_override(arguments).is_some()
        && antigravity::bypass_options(arguments).next().is_none()
    {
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
fn muse_sandbox(provider: Provider, arguments: &[String]) -> Option<Restriction> {
    if provider != Provider::Muse {
        return None;
    }
    let disabled = launched_options(provider, arguments).is_some_and(|options| {
        options
            .iter()
            .any(|(flag, value)| value.is_none() && matches!(*flag, "--disable-sandbox" | "--yolo"))
    });
    (!disabled).then_some(Restriction::Sandbox)
}

/// What restricts an Antigravity terminal beyond its mode: its `--sandbox`,
/// or its account settings' sandbox, strict review or permission rules, as
/// [`crate::agent::antigravity::restriction`] reads them. Settings named on
/// the command line, other than cagents' own review policy, or account
/// settings that can't be read, may restrict it in any of those ways.
#[cfg(feature = "host")]
fn antigravity_terminal_restriction(
    recipe: &crate::model::LaunchRecipe,
    arguments: &[String],
) -> Option<Restriction> {
    use crate::agent::antigravity;
    if antigravity::names_sandbox(arguments) {
        return Some(Restriction::Sandbox);
    }
    let overrides = antigravity::terminal_settings_options(arguments)
        .map(|(_, value)| value)
        .collect::<Vec<_>>();
    if overrides
        .iter()
        .any(|value| !value.is_some_and(antigravity::is_terminal_permission_override))
    {
        return Some(Restriction::UnreadableSettings);
    }
    // Its bypass switch approves what the settings would review, but keeps
    // their sandbox and rules.
    let reviewed = antigravity::bypass_options(arguments).next().is_none();
    let settings = match crate::chat::antigravity_account_settings(recipe) {
        Ok(settings) => {
            antigravity::restriction(arguments, &settings.unwrap_or_default(), reviewed)
        }
        Err(_) => Some(Restriction::UnreadableSettings),
    };
    // cagents' own review policy sits over the account's settings, which
    // keep their sandbox.
    settings.or_else(|| match overrides.last() {
        Some(Some(antigravity::TERMINAL_STRICT_SETTINGS)) => Some(Restriction::StrictReview),
        Some(_) => Some(Restriction::Review),
        None => None,
    })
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
fn tool_restriction(provider: Provider, arguments: &[String]) -> Option<Restriction> {
    if withholds_tools(provider, arguments) {
        Some(Restriction::WithheldTools)
    } else if provider == Provider::Antigravity
        && crate::agent::antigravity::names_sandbox(arguments)
    {
        Some(Restriction::Sandbox)
    } else if provider == Provider::Antigravity
        && crate::agent::antigravity::terminal_settings_options(arguments)
            .last()
            .is_some_and(|(_, value)| {
                value == Some(crate::agent::antigravity::TERMINAL_STRICT_SETTINGS)
            })
    {
        Some(Restriction::StrictReview)
    } else {
        None
    }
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
    /// As they are now.
    Current,
    /// As they are now, but never above what they gave this session before.
    Session(&'a str),
}

/// The mode a provider CLI's command line and environment start it in, when
/// they name one cagents can rank, falling back to the mode Claude's settings
/// choose, which `claude_settings` reads, or Oh My Pi's, as `omp_settings`
/// says to read them.
#[cfg(feature = "host")]
fn launched_mode(
    provider: Provider,
    recipe: &crate::model::LaunchRecipe,
    arguments: &[String],
    claude_settings: impl FnOnce() -> Option<String>,
    omp_settings: Settings<'_>,
) -> Option<Mode> {
    let environment = |name: &str| {
        (!recipe.unset_environment.contains(name))
            .then(|| recipe.environment.get(name).cloned())
            .flatten()
    };
    let options = launched_options(provider, arguments)?;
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
            // which the account's own settings then do not show.
            if named.is_none() && switch(&["--settings", "--setting-sources"]) {
                return None;
            }
            let named = named.or_else(claude_settings)?;
            Mode::parse(provider, &named)
        }
        Provider::Codex => {
            if switch(&["--yolo", "--dangerously-bypass-approvals-and-sandbox"]) {
                return Some(Mode::Codex(Approval::Never, Sandbox::DangerFullAccess));
            }
            // A profile or configuration override may set either, so only
            // a command line naming both is known. The reasoning effort an
            // agent's launch names is the one override that sets neither.
            if switch(&["-p", "--profile"])
                || options.iter().any(|(flag, value)| {
                    matches!(*flag, "-c" | "--config")
                        && value
                            .and_then(crate::chat::fresh::codex_config_effort)
                            .is_none()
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
            let session = match omp_settings {
                Settings::Unread => return None,
                Settings::Current => None,
                Settings::Session(session) => Some(session),
            };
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
            Mode::parse(
                provider,
                &crate::agent::omp_configured_approval_mode(recipe, &scope, session)?,
            )
        }
        Provider::Antigravity | Provider::Muse => {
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
            let named = last(&[acp.mode_option]).flatten();
            let meaning = acp.mode_meaning(named.unwrap_or(acp.default_mode));
            // Its bypass is the switch above, never a value of its mode
            // option.
            if provider == Provider::Antigravity && meaning == BYPASS {
                return None;
            }
            Mode::parse(provider, meaning)
        }
    }
}

/// The options a provider command line passes, as `(flag, value)`, the last
/// of each counting as in each CLI. A positional argument, such as a prompt or
/// a subcommand, is skipped, and everything after `--` is the prompt's. An
/// option this does not know leaves unknown whether the next argument is its
/// value or an option of its own, so the whole command line is unknown.
#[cfg(feature = "host")]
fn launched_options(provider: Provider, arguments: &[String]) -> Option<Vec<(&str, Option<&str>)>> {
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
                "-p" | "--print" | "--verbose" => Some(ArgumentArity::Switch),
                "--output-format" | "--input-format" => Some(ArgumentArity::Value),
                _ => None,
            })
        } else if provider == Provider::Codex && matches!(flag, "--full-auto" | "--yolo") {
            Some(ArgumentArity::Switch)
        } else if provider == Provider::Omp && flag == "--mode" {
            Some(ArgumentArity::Value)
        } else {
            None
        }
    };
    let mut options = Vec::new();
    let mut arguments = arguments.iter().map(String::as_str).peekable();
    while let Some(argument) = arguments.next() {
        if argument == "--" {
            break;
        }
        if !argument.starts_with('-') || argument == "-" {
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
                while arguments.next_if(|next| !next.starts_with('-')).is_some() {}
                first
            }
        };
        options.push((flag, value));
    }
    Some(options)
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
        StatedCeiling {
            provider: self.provider,
            mode: self.mode.map(Mode::name),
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
            (Some(name), Some(provider)) => Some(match provider {
                // Named by meaning only, so an agent's own alias of one
                // meaning cannot be read as another.
                // Antigravity's bypass switch is stated by its meaning too.
                Provider::Antigravity | Provider::Muse => {
                    let meaning = *provider
                        .permission_modes()
                        .iter()
                        .chain([&BYPASS])
                        .find(|meaning| **meaning == name)
                        .ok_or_else(unreadable)?;
                    Mode::Acp(Claude::parse(meaning).ok_or_else(unreadable)?, meaning)
                }
                _ => Mode::parse(provider, name).ok_or_else(unreadable)?,
            }),
        };
        Ok(Self {
            provider: stated.provider,
            mode,
            capped: None,
            reported: None,
            sandbox: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stated_ceiling_reads_back_as_the_same_ceiling() {
        let providers = [
            Provider::Omp,
            Provider::Claude,
            Provider::Codex,
            Provider::Antigravity,
            Provider::Muse,
        ];
        let mut ceilings = vec![Ceiling::unknown()];
        for provider in providers {
            ceilings.push(Ceiling {
                provider: Some(provider),
                mode: None,
                capped: None,
                reported: None,
                sandbox: None,
            });
            let modes = provider
                .permission_modes()
                .iter()
                .filter_map(|mode| Mode::parse(provider, mode));
            for mode in Mode::strictest(provider).into_iter().chain(modes) {
                ceilings.push(Ceiling {
                    provider: Some(provider),
                    mode: Some(mode),
                    capped: None,
                    reported: None,
                    sandbox: None,
                });
            }
        }
        // Antigravity's bypass switch.
        ceilings.push(Ceiling {
            provider: Some(Provider::Antigravity),
            mode: Some(Mode::Acp(Claude::BypassPermissions, BYPASS)),
            capped: None,
            reported: None,
            sandbox: None,
        });
        for ceiling in ceilings {
            assert_eq!(
                Ceiling::from_stated(&ceiling.stated()).as_ref(),
                Ok(&ceiling),
                "{ceiling:?}"
            );
        }
        for unreadable in [
            StatedCeiling {
                provider: Some(Provider::Codex),
                mode: Some("never".into()),
            },
            StatedCeiling {
                provider: None,
                mode: Some("bypassPermissions".into()),
            },
            StatedCeiling {
                provider: Some(Provider::Claude),
                mode: Some("yolo".into()),
            },
        ] {
            assert!(Ceiling::from_stated(&unreadable).is_err(), "{unreadable:?}");
        }
    }

    #[test]
    fn every_rankable_mode_reaches_its_tier() {
        use Tier::*;
        for (provider, mode, tier) in [
            (Provider::Claude, "plan", ReadOnly),
            (Provider::Claude, "dontAsk", Ask),
            (Provider::Claude, "default", Ask),
            (Provider::Claude, "manual", Ask),
            (Provider::Claude, "acceptEdits", AutoEdit),
            (Provider::Claude, "auto", AutoRun),
            (Provider::Claude, "bypassPermissions", Full),
            (Provider::Codex, "untrusted/read-only", ReadOnly),
            (Provider::Codex, "on-request/read-only", ReadOnly),
            (Provider::Codex, "on-failure/read-only", ReadOnly),
            (Provider::Codex, "never/read-only", ReadOnly),
            (Provider::Codex, "untrusted/workspace-write", Ask),
            (Provider::Codex, "on-request/workspace-write", AutoEdit),
            (Provider::Codex, "on-failure/workspace-write", AutoEdit),
            (Provider::Codex, "never/workspace-write", AutoEdit),
            (Provider::Codex, "untrusted/danger-full-access", Ask),
            (Provider::Codex, "on-request/danger-full-access", Full),
            (Provider::Codex, "on-failure/danger-full-access", Full),
            (Provider::Codex, "never/danger-full-access", Full),
            (Provider::Omp, "always-ask", Ask),
            (Provider::Omp, "write", AutoEdit),
            (Provider::Omp, "yolo", Full),
            (Provider::Antigravity, "plan", ReadOnly),
            (Provider::Antigravity, "default", Ask),
            (Provider::Antigravity, "acceptEdits", AutoEdit),
            (Provider::Antigravity, "accept-edits", AutoEdit),
            (Provider::Antigravity, "auto", AutoRun),
            (Provider::Muse, "dontAsk", Ask),
            (Provider::Muse, "manual", Ask),
            (Provider::Muse, "untrusted", Ask),
            (Provider::Muse, "auto", AutoRun),
            (Provider::Muse, "on-request", AutoRun),
            (Provider::Muse, "bypassPermissions", Full),
            (Provider::Muse, "never", Full),
        ] {
            assert_eq!(
                Mode::parse(provider, mode).map(Mode::tier),
                Some(tier),
                "{provider:?} {mode}"
            );
        }
    }

    #[test]
    fn modes_cagents_cannot_rank_are_not_modes() {
        for (provider, mode) in [
            (Provider::Claude, "Default"),
            (Provider::Claude, "yolo"),
            (Provider::Claude, ""),
            (Provider::Codex, "on-request"),
            (Provider::Codex, "yolo"),
            (Provider::Codex, "never/full"),
            (Provider::Codex, "sometimes/read-only"),
            (Provider::Omp, "Write"),
            (Provider::Antigravity, "yolo"),
            (Provider::Muse, "default"),
            (Provider::Muse, "acceptEdits"),
            (Provider::Muse, "plan"),
        ] {
            assert_eq!(Mode::parse(provider, mode), None, "{provider:?} {mode}");
        }
    }

    /// Every mode this module names is one its provider takes, so a pinned
    /// or inherited mode always launches.
    #[test]
    fn every_named_mode_is_one_its_provider_takes() {
        for provider in Provider::ALL {
            for mode in Mode::strictest(provider) {
                assert_eq!(
                    provider.check_permission_mode(&mode.name()),
                    Ok(()),
                    "{provider:?} {mode:?}"
                );
            }
        }
        for sandbox in [
            Sandbox::ReadOnly,
            Sandbox::WorkspaceWrite,
            Sandbox::DangerFullAccess,
        ] {
            assert!(
                Provider::Codex
                    .permission_sandboxes()
                    .contains(&sandbox.name())
            );
        }
        assert_eq!(Provider::Codex.permission_sandboxes().len(), 3);
        // A Muse child of a Claude agent is pinned to its tier, and a Muse
        // agent's own mode is inherited by its own name.
        assert_eq!(
            Ceiling::confirmed(Provider::Claude, Some("default"))
                .child(Provider::Muse, None)
                .as_deref(),
            Ok("manual")
        );
        let claude = Ceiling::confirmed(Provider::Claude, Some("acceptEdits"));
        assert_eq!(claude.child(Provider::Muse, None).as_deref(), Ok("manual"));
        assert!(claude.child(Provider::Muse, Some("never")).is_err());
        assert_eq!(
            claude.child(Provider::Muse, Some("untrusted")).as_deref(),
            Ok("untrusted")
        );
        assert!(
            Ceiling::confirmed(Provider::Claude, Some("plan"))
                .child(Provider::Muse, None)
                .is_err()
        );
        let muse = Ceiling::confirmed(Provider::Muse, Some("bypassPermissions"));
        assert_eq!(muse.tier(), Tier::Full);
        assert_eq!(
            muse.child(Provider::Muse, None).as_deref(),
            Ok("bypassPermissions")
        );
    }

    #[test]
    fn native_conversations_confirm_their_modes() {
        for (provider, mode, tier) in [
            (Provider::Claude, Some("plan"), Tier::ReadOnly),
            (Provider::Claude, Some("acceptEdits"), Tier::AutoEdit),
            (Provider::Claude, Some("bypassPermissions"), Tier::Full),
            (Provider::Claude, Some("auto"), Tier::AutoRun),
            (Provider::Claude, Some("dontAsk"), Tier::Ask),
            (Provider::Claude, Some("yolo"), Tier::Ask),
            (Provider::Claude, None, Tier::Ask),
            (Provider::Codex, Some("readOnly"), Tier::ReadOnly),
            (Provider::Codex, Some("workspaceWrite"), Tier::AutoEdit),
            (Provider::Codex, Some("yolo"), Tier::Full),
            // A pair that isn't a named mode, as its thread names it.
            (
                Provider::Codex,
                Some("on-request/danger-full-access"),
                Tier::Full,
            ),
            (
                Provider::Codex,
                Some("never/workspace-write"),
                Tier::AutoEdit,
            ),
            (Provider::Codex, Some("untrusted/read-only"), Tier::ReadOnly),
            (Provider::Codex, None, Tier::Ask),
            (Provider::Antigravity, Some("acceptEdits"), Tier::AutoEdit),
            (Provider::Antigravity, Some("auto"), Tier::AutoRun),
            (Provider::Antigravity, Some("yolo"), Tier::Ask),
            // Its native chat confirms its bypass switch by its meaning.
            (Provider::Antigravity, Some("bypassPermissions"), Tier::Full),
            (Provider::Muse, Some("dontAsk"), Tier::Ask),
            (Provider::Muse, Some("auto"), Tier::AutoRun),
        ] {
            assert_eq!(
                Ceiling::confirmed(provider, mode).tier(),
                tier,
                "{provider:?} {mode:?}"
            );
        }
    }

    #[test]
    fn a_child_of_the_same_provider_compares_exactly() {
        let claude = |mode| Ceiling::confirmed(Provider::Claude, Some(mode));
        let child = |ceiling: &Ceiling, mode| ceiling.child(Provider::Claude, Some(mode));
        assert_eq!(child(&claude("default"), "plan").as_deref(), Ok("plan"));
        assert_eq!(child(&claude("default"), "manual").as_deref(), Ok("manual"));
        assert_eq!(
            child(&claude("default"), "bypassPermissions"),
            Err(
                "This agent runs in default mode, so it can't start a child in bypassPermissions. Without --permission-mode it starts in default, and a person approves in cagents what it asks beyond that. Only a person can start it in that mode."
                    .into()
            )
        );
        assert!(child(&claude("default"), "acceptEdits").is_err());
        assert!(child(&claude("acceptEdits"), "acceptEdits").is_ok());
        assert!(child(&claude("bypassPermissions"), "bypassPermissions").is_ok());
        // Each mode allows every stricter one and none looser.
        let order = [
            "plan",
            "dontAsk",
            "default",
            "acceptEdits",
            "auto",
            "bypassPermissions",
        ];
        for (lead, own) in order.iter().enumerate() {
            for (other, requested) in order.iter().enumerate() {
                assert_eq!(
                    child(&claude(own), requested).is_ok(),
                    other <= lead,
                    "{own} starting {requested}"
                );
            }
        }
        for unrankable in ["Default", "--dangerously-skip-permissions"] {
            assert_eq!(
                child(&claude("bypassPermissions"), unrankable),
                Err(format!(
                    "cagents can't compare Claude Code mode {unrankable} with this agent's own, so an agent can't start a child in it; start it yourself."
                ))
            );
        }

        // Codex compares the approval policy and the sandbox each.
        let codex = |mode| Ceiling::confirmed(Provider::Codex, Some(mode));
        let child = |ceiling: &Ceiling, mode| ceiling.child(Provider::Codex, Some(mode));
        assert_eq!(
            child(&codex("workspaceWrite"), "untrusted").as_deref(),
            Ok("untrusted/workspace-write")
        );
        assert_eq!(
            child(&codex("workspaceWrite"), "on-failure").as_deref(),
            Ok("on-failure/workspace-write")
        );
        assert_eq!(
            child(&codex("workspaceWrite"), "on-request/read-only").as_deref(),
            Ok("on-request/read-only")
        );
        assert_eq!(
            child(&codex("workspaceWrite"), "never"),
            Err("This agent runs in on-request/workspace-write mode, so it can't start a child in never/workspace-write. Without --permission-mode it starts in on-request/workspace-write, and a person approves in cagents what it asks beyond that. Only a person can start it in that mode.".into())
        );
        assert!(child(&codex("workspaceWrite"), "on-request/danger-full-access").is_err());
        // Never leaving the sandbox does not make a read-only one writable.
        assert!(child(&codex("readOnly"), "never").is_err());
        assert!(child(&codex("yolo"), "never/danger-full-access").is_ok());
    }

    #[cfg(feature = "host")]
    #[test]
    fn a_saved_command_refusal_names_its_creator() {
        let requester = Ceiling::confirmed(Provider::Claude, Some("acceptEdits"));
        let creator = Ceiling::confirmed(Provider::Claude, Some("plan"));
        assert_eq!(
            requester.child_within_both(&creator, Provider::Claude, Some("acceptEdits")),
            Err("The command's creator runs in plan mode. This command cannot use Claude Code mode acceptEdits within its creator's permission ceiling.".into())
        );
        assert_eq!(
            requester
                .child_within_both(&creator, Provider::Claude, None)
                .as_deref(),
            Ok("plan")
        );
    }

    #[cfg(feature = "host")]
    #[test]
    fn an_approval_only_codex_command_uses_the_stricter_default_sandbox() {
        let requester = Ceiling::confirmed(Provider::Codex, Some("yolo"));
        let creator = Ceiling::confirmed(Provider::Codex, Some("readOnly"));
        for (requester, creator) in [(&requester, &creator), (&creator, &requester)] {
            assert_eq!(
                requester
                    .child_within_both(creator, Provider::Codex, Some("on-request"))
                    .as_deref(),
                Ok("on-request/read-only")
            );
        }
        assert_eq!(
            requester.child_within_both(
                &creator,
                Provider::Codex,
                Some("on-request/workspace-write")
            ),
            Err("The command's creator runs in on-request/read-only mode. This command cannot use Codex mode on-request/workspace-write within its creator's permission ceiling.".into())
        );
        assert_eq!(
            requester.child_within_both(&creator, Provider::Codex, Some("never")),
            Err("The command's creator runs in on-request/read-only mode. This command cannot use Codex mode never/read-only within its creator's permission ceiling.".into())
        );
    }

    #[test]
    fn an_omitted_mode_is_inherited_from_the_same_provider() {
        for (provider, mode, inherited) in [
            (Provider::Claude, "plan", "plan"),
            (Provider::Claude, "bypassPermissions", "bypassPermissions"),
            (Provider::Codex, "readOnly", "on-request/read-only"),
            (Provider::Codex, "yolo", "never/danger-full-access"),
        ] {
            assert_eq!(
                Ceiling::confirmed(provider, Some(mode))
                    .child(provider, None)
                    .as_deref(),
                Ok(inherited),
                "{provider:?} {mode}"
            );
        }
    }

    #[test]
    fn another_provider_compares_and_pins_on_the_tier() {
        let claude = |mode| Ceiling::confirmed(Provider::Claude, Some(mode));
        for (mode, pinned) in [
            ("plan", "untrusted/read-only"),
            ("default", "untrusted/workspace-write"),
            ("acceptEdits", "on-request/workspace-write"),
            // Codex has nothing between leaving its sandbox unasked and
            // nothing asking, so `auto` keeps the sandbox.
            ("auto", "on-request/workspace-write"),
            // Where nothing asks, nothing asks of the child either.
            ("bypassPermissions", "never/danger-full-access"),
        ] {
            assert_eq!(
                claude(mode).child(Provider::Codex, None).as_deref(),
                Ok(pinned),
                "{mode}"
            );
        }
        assert_eq!(
            claude("default").child(Provider::Codex, Some("never")),
            Err("This agent runs in default mode, so it can't start a Codex child in never/workspace-write. Without --permission-mode it starts in untrusted/workspace-write, and a person approves in cagents what it asks beyond that. Only a person can start it in that mode.".into())
        );
        assert_eq!(
            claude("default")
                .child(Provider::Codex, Some("untrusted"))
                .as_deref(),
            Ok("untrusted/workspace-write")
        );
        assert_eq!(
            claude("bypassPermissions")
                .child(Provider::Codex, Some("never/danger-full-access"))
                .as_deref(),
            Ok("never/danger-full-access")
        );
        assert_eq!(
            claude("plan")
                .child(Provider::Codex, Some("never"))
                .as_deref(),
            Ok("never/read-only")
        );

        let codex = |mode| Ceiling::confirmed(Provider::Codex, Some(mode));
        for (mode, pinned) in [
            ("readOnly", "plan"),
            ("workspaceWrite", "acceptEdits"),
            ("yolo", "bypassPermissions"),
        ] {
            assert_eq!(
                codex(mode).child(Provider::Claude, None).as_deref(),
                Ok(pinned),
                "{mode}"
            );
        }
        assert!(
            codex("workspaceWrite")
                .child(Provider::Claude, Some("bypassPermissions"))
                .is_err()
        );
        assert!(
            codex("yolo")
                .child(Provider::Claude, Some("bypassPermissions"))
                .is_ok()
        );
        // Oh My Pi has nothing read-only to pin.
        assert_eq!(
            claude("plan").child(Provider::Omp, None),
            Err("This agent runs in plan mode, and Oh My Pi has no mode that strict, so it can't start one.".into())
        );
    }

    /// An omitted mode carries the lead's tier to every other provider: the
    /// child gets its provider's mode for that tier, or the nearest stricter
    /// one it has.
    #[test]
    fn an_omitted_mode_carries_the_lead_s_tier_to_each_provider() {
        let none = "";
        // Lead, then its Claude, Codex, Antigravity, Muse and Oh My Pi child;
        // an empty one is a provider with no mode that strict.
        for ((provider, mode), [claude, codex, antigravity, muse, omp]) in [
            (
                (Provider::Claude, "plan"),
                ["plan", "untrusted/read-only", "plan", none, none],
            ),
            (
                (Provider::Claude, "default"),
                [
                    "default",
                    "untrusted/workspace-write",
                    "default",
                    "manual",
                    "always-ask",
                ],
            ),
            (
                (Provider::Claude, "acceptEdits"),
                [
                    "acceptEdits",
                    "on-request/workspace-write",
                    "acceptEdits",
                    "manual",
                    "always-ask",
                ],
            ),
            (
                (Provider::Claude, "auto"),
                [
                    "auto",
                    "on-request/workspace-write",
                    "auto",
                    "auto",
                    "always-ask",
                ],
            ),
            (
                (Provider::Claude, "bypassPermissions"),
                [
                    "bypassPermissions",
                    "never/danger-full-access",
                    "bypassPermissions",
                    "bypassPermissions",
                    "yolo",
                ],
            ),
            (
                (Provider::Codex, "readOnly"),
                ["plan", "on-request/read-only", "plan", none, none],
            ),
            (
                (Provider::Codex, "workspaceWrite"),
                [
                    "acceptEdits",
                    "on-request/workspace-write",
                    "acceptEdits",
                    "manual",
                    "always-ask",
                ],
            ),
            (
                (Provider::Codex, "yolo"),
                [
                    "bypassPermissions",
                    "never/danger-full-access",
                    "bypassPermissions",
                    "bypassPermissions",
                    "yolo",
                ],
            ),
            (
                (Provider::Antigravity, "auto"),
                [
                    "acceptEdits",
                    "on-request/workspace-write",
                    "auto",
                    "auto",
                    "always-ask",
                ],
            ),
            (
                (Provider::Muse, "bypassPermissions"),
                [
                    "bypassPermissions",
                    "never/danger-full-access",
                    "bypassPermissions",
                    "bypassPermissions",
                    "yolo",
                ],
            ),
            (
                (Provider::Omp, "yolo"),
                [
                    "bypassPermissions",
                    "never/danger-full-access",
                    "bypassPermissions",
                    "bypassPermissions",
                    "yolo",
                ],
            ),
            (
                (Provider::Omp, "write"),
                [
                    "acceptEdits",
                    "on-request/workspace-write",
                    "acceptEdits",
                    "manual",
                    "write",
                ],
            ),
            (
                (Provider::Omp, "always-ask"),
                [
                    "default",
                    "untrusted/workspace-write",
                    "default",
                    "manual",
                    "always-ask",
                ],
            ),
        ] {
            let lead = Ceiling::confirmed(provider, Some(mode));
            for (child, expected) in [
                (Provider::Claude, claude),
                (Provider::Codex, codex),
                (Provider::Antigravity, antigravity),
                (Provider::Muse, muse),
                (Provider::Omp, omp),
            ] {
                assert_eq!(
                    lead.child(child, None).ok().as_deref(),
                    (!expected.is_empty()).then_some(expected),
                    "{provider:?} {mode} starting {child:?}"
                );
            }
        }
        // An Antigravity conversation with permissions bypassed, as its
        // native chat confirms it, gives a child its own bypass, or any mode
        // of any provider (#7753).
        let switch = Ceiling::confirmed(Provider::Antigravity, Some(BYPASS));
        assert_eq!(switch.tier(), Tier::Full);
        assert_eq!(
            switch.child(Provider::Antigravity, None).as_deref(),
            Ok(BYPASS)
        );
        for (provider, requested) in [
            (Provider::Antigravity, "auto"),
            (Provider::Antigravity, BYPASS),
            (Provider::Claude, "auto"),
            (Provider::Claude, "bypassPermissions"),
            (Provider::Codex, "never/danger-full-access"),
        ] {
            assert_eq!(
                switch.child(provider, Some(requested)).as_deref(),
                Ok(requested),
                "{provider:?} {requested}"
            );
        }
        assert_eq!(
            switch.child(Provider::Codex, None).as_deref(),
            Ok("never/danger-full-access")
        );
        // Nothing short of nothing asking gives an Antigravity child its
        // bypass.
        assert!(
            Ceiling::confirmed(Provider::Claude, Some("auto"))
                .child(Provider::Antigravity, Some(BYPASS))
                .is_err()
        );
        // A Codex policy named alone, from a lead of another provider,
        // keeps the workspace sandbox however loose the lead is: a stricter
        // policy asked for is not a request to leave the sandbox.
        let bypass = Ceiling::confirmed(Provider::Claude, Some("bypassPermissions"));
        for (requested, resolved) in [
            ("untrusted", "untrusted/workspace-write"),
            ("on-request", "on-request/workspace-write"),
            ("never", "never/workspace-write"),
            ("never/danger-full-access", "never/danger-full-access"),
        ] {
            assert_eq!(
                bypass.child(Provider::Codex, Some(requested)).as_deref(),
                Ok(resolved),
                "{requested}"
            );
        }
        assert_eq!(
            Ceiling::confirmed(Provider::Claude, Some("plan"))
                .child(Provider::Codex, Some("untrusted"))
                .as_deref(),
            Ok("untrusted/read-only")
        );
    }

    /// Whatever the lead and the child's provider, an omitted mode is the
    /// highest the child's provider has within the lead's tier, and the
    /// lead could have asked for it.
    #[test]
    fn an_omitted_mode_never_exceeds_the_lead() {
        use Approval::*;
        use Sandbox::*;
        let mut leads = vec![
            Ceiling::unknown(),
            // Antigravity's bypass switch, and a mode cagents can't rank.
            Ceiling {
                provider: Some(Provider::Antigravity),
                mode: Some(Mode::Acp(Claude::BypassPermissions, BYPASS)),
                capped: None,
                reported: None,
                sandbox: None,
            },
            Ceiling::confirmed(Provider::Omp, Some("write")),
        ];
        // Every Codex approval and sandbox pair.
        for approval in [Untrusted, OnRequest, OnFailure, Never] {
            for sandbox in [ReadOnly, WorkspaceWrite, DangerFullAccess] {
                leads.push(Ceiling {
                    provider: Some(Provider::Codex),
                    mode: Some(Mode::Codex(approval, sandbox)),
                    capped: None,
                    reported: None,
                    sandbox: None,
                });
            }
        }
        for provider in Provider::ALL {
            leads.push(Ceiling {
                provider: Some(provider),
                mode: None,
                capped: None,
                reported: None,
                sandbox: None,
            });
            let named = provider
                .permission_modes()
                .iter()
                .chain(provider.permission_mode_aliases())
                .filter_map(|mode| Mode::parse(provider, mode));
            for mode in Mode::strictest(provider).into_iter().chain(named) {
                leads.push(Ceiling {
                    provider: Some(provider),
                    mode: Some(mode),
                    capped: None,
                    reported: None,
                    sandbox: None,
                });
            }
        }
        for lead in &leads {
            for provider in Provider::ALL {
                let Ok(omitted) = lead.child(provider, None) else {
                    // Only when the provider has nothing that strict.
                    assert!(
                        Mode::strictest(provider)
                            .iter()
                            .all(|mode| mode.reach() > lead.tier()),
                        "{lead:?} starting {provider:?}"
                    );
                    continue;
                };
                let mode = Mode::parse(provider, &omitted).expect("a pinned mode parses");
                assert!(mode.tier() <= lead.tier(), "{lead:?} starting {provider:?}");
                if let Some(own) = lead.mode.filter(|_| lead.provider == Some(provider)) {
                    assert!(mode.within(own), "{lead:?} starting {provider:?}");
                }
                assert_eq!(
                    lead.child(provider, Some(&omitted)).as_deref(),
                    Ok(omitted.as_str()),
                    "{lead:?} asking for {provider:?} {omitted}"
                );
                if lead.provider != Some(provider) {
                    let highest = Mode::strictest(provider)
                        .iter()
                        .map(|mode| mode.reach())
                        .filter(|reach| *reach <= lead.tier())
                        .max();
                    assert_eq!(
                        Some(mode.reach()),
                        highest,
                        "{lead:?} starting {provider:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_refusal_names_the_mode_an_omitted_one_gives() {
        // An Antigravity lead in Auto-accept edits asking for Codex and
        // Claude children where nothing asks.
        let lead = Ceiling::confirmed(Provider::Antigravity, Some("acceptEdits"));
        assert_eq!(
            lead.child(Provider::Codex, Some("never/danger-full-access")),
            Err("This agent runs in acceptEdits mode, so it can't start a Codex child in never/danger-full-access. Without --permission-mode it starts in on-request/workspace-write, and a person approves in cagents what it asks beyond that. Only a person can start it in that mode.".into())
        );
        assert_eq!(
            lead.child(Provider::Claude, Some("bypassPermissions")),
            Err("This agent runs in acceptEdits mode, so it can't start a Claude Code child in bypassPermissions. Without --permission-mode it starts in acceptEdits, and a person approves in cagents what it asks beyond that. Only a person can start it in that mode.".into())
        );
        // An inherited mode that never asks is named without a person's
        // approval to offer.
        let never = Ceiling {
            provider: Some(Provider::Codex),
            mode: Some(Mode::Codex(Approval::Never, Sandbox::WorkspaceWrite)),
            capped: None,
            reported: None,
            sandbox: None,
        };
        assert_eq!(
            never.child(Provider::Codex, Some("never/danger-full-access")),
            Err("This agent runs in never/workspace-write mode, so it can't start a child in never/danger-full-access. Without --permission-mode it starts in never/workspace-write. Only a person can start it in that mode.".into())
        );
        // With no mode to offer, only the person's remedy is named.
        assert_eq!(
            Ceiling::confirmed(Provider::Claude, Some("plan")).child(Provider::Omp, Some("yolo")),
            Err("This agent runs in plan mode, so it can't start an Oh My Pi child in yolo. Only a person can start it in that mode.".into())
        );
    }

    /// Loosening a lead's mode never tightens what it may start: an
    /// Antigravity lead moved from accept-edits to auto keeps every child the
    /// former allowed.
    #[test]
    fn an_antigravity_lead_in_auto_keeps_its_children() {
        let lead = Ceiling::confirmed(Provider::Antigravity, Some("auto"));
        let accept = Ceiling::confirmed(Provider::Antigravity, Some("acceptEdits"));
        assert_eq!(lead.tier(), Tier::AutoRun);
        for (provider, requested) in [
            (Provider::Antigravity, "plan"),
            (Provider::Antigravity, "default"),
            (Provider::Antigravity, "acceptEdits"),
            (Provider::Antigravity, "auto"),
            (Provider::Claude, "acceptEdits"),
            (Provider::Claude, "auto"),
            (Provider::Codex, "on-request/workspace-write"),
            (Provider::Codex, "never/workspace-write"),
        ] {
            assert_eq!(
                lead.child(provider, Some(requested)).as_deref(),
                Ok(requested),
                "{provider:?} {requested}"
            );
            if accept.child(provider, Some(requested)).is_ok() {
                assert!(lead.child(provider, Some(requested)).is_ok());
            }
        }
        // Its own mode is inherited, and another provider's pinned.
        assert_eq!(
            lead.child(Provider::Antigravity, None).as_deref(),
            Ok("auto")
        );
        assert_eq!(
            lead.child(Provider::Codex, None).as_deref(),
            Ok("on-request/workspace-write")
        );
        // Claude's `auto` may not be available to the child, so not `auto`.
        assert_eq!(
            lead.child(Provider::Claude, None).as_deref(),
            Ok("acceptEdits")
        );
        assert_eq!(lead.child(Provider::Muse, None).as_deref(), Ok("auto"));
        // Nothing where nothing asks, and accept-edits can't start auto.
        assert_eq!(
            lead.child(Provider::Codex, Some("never/danger-full-access")),
            Err("This agent runs in auto mode, so it can't start a Codex child in never/danger-full-access. Without --permission-mode it starts in on-request/workspace-write, and a person approves in cagents what it asks beyond that. Only a person can start it in that mode.".into())
        );
        assert!(
            lead.child(Provider::Claude, Some("bypassPermissions"))
                .is_err()
        );
        assert!(
            lead.child(Provider::Muse, Some("bypassPermissions"))
                .is_err()
        );
        assert!(!lead.may_approve());
        // A mode that only accepts edits starts no agent that judges which
        // commands to run unasked, of any provider.
        for (provider, mode) in [
            (Provider::Antigravity, "acceptEdits"),
            (Provider::Claude, "acceptEdits"),
        ] {
            let accept = Ceiling::confirmed(provider, Some(mode));
            for child in [Provider::Antigravity, Provider::Claude, Provider::Muse] {
                assert!(
                    accept.child(child, Some("auto")).is_err(),
                    "{provider:?} {mode} starting {child:?} auto"
                );
            }
        }
        for mode in ["workspaceWrite", "readOnly"] {
            assert!(
                Ceiling::confirmed(Provider::Codex, Some(mode))
                    .child(Provider::Claude, Some("auto"))
                    .is_err()
            );
        }
    }

    /// A lead that denies what it isn't allowed asks no one, and its refusal
    /// offers no person's approval for the mode it passes on.
    #[test]
    fn a_dont_ask_lead_passes_on_denial() {
        let lead = Ceiling::confirmed(Provider::Claude, Some("dontAsk"));
        assert_eq!(lead.tier(), Tier::Ask);
        assert_eq!(
            lead.child(Provider::Claude, Some("plan")).as_deref(),
            Ok("plan")
        );
        assert_eq!(
            lead.child(Provider::Claude, Some("default")),
            Err("This agent runs in dontAsk mode, so it can't start a child in default. Without --permission-mode it starts in dontAsk. Only a person can start it in that mode.".into())
        );
        // Another provider's child is pinned to one that asks a person.
        assert_eq!(
            lead.child(Provider::Codex, None).as_deref(),
            Ok("untrusted/workspace-write")
        );
    }

    /// A mode the provider reported but cagents can't rank counts as asking,
    /// and the refusal names it rather than calling it unconfirmed.
    #[test]
    fn an_unrankable_reported_mode_is_named() {
        let lead = Ceiling::confirmed(Provider::Antigravity, Some("yolo"));
        assert_eq!(lead.tier(), Tier::Ask);
        assert_eq!(
            lead.child(Provider::Codex, Some("never/danger-full-access")),
            Err("This agent runs in yolo mode, which cagents can't rank, so it counts as asking for approval, and it can't start a Codex child in never/danger-full-access. Without --permission-mode it starts in untrusted/workspace-write, and a person approves in cagents what it asks beyond that. Only a person can start it in that mode.".into())
        );
        assert_eq!(
            lead.approval_refusal(),
            "This agent runs in yolo mode, which cagents can't rank, so it counts as asking for approval, and it can't approve its child's tool requests. Ask the person to answer it in the child's pane in cagents; the child stays yours."
        );
        assert_eq!(
            lead.child(Provider::Antigravity, None).as_deref(),
            Ok("default")
        );
    }

    #[test]
    fn a_session_of_unknown_mode_counts_as_asking() {
        let unknown = Ceiling::unknown();
        assert_eq!(unknown.tier(), Tier::Ask);
        assert!(!unknown.may_approve());
        assert_eq!(
            unknown.child(Provider::Claude, None).as_deref(),
            Ok("default")
        );
        assert_eq!(
            unknown.child(Provider::Codex, None).as_deref(),
            Ok("untrusted/workspace-write")
        );
        assert_eq!(
            unknown.child(Provider::Claude, Some("acceptEdits")),
            Err("This agent's own permission mode isn't confirmed, so it counts as asking for approval, and it can't start a Claude Code child in acceptEdits. Without --permission-mode it starts in default, and a person approves in cagents what it asks beyond that. Only a person can start it in that mode.".into())
        );
        assert!(unknown.child(Provider::Claude, Some("plan")).is_ok());
    }

    #[test]
    fn only_a_session_where_nothing_asks_may_approve() {
        for (provider, mode, approves) in [
            (Provider::Claude, "default", false),
            (Provider::Claude, "acceptEdits", false),
            (Provider::Claude, "bypassPermissions", true),
            (Provider::Codex, "workspaceWrite", false),
            (Provider::Codex, "yolo", true),
        ] {
            assert_eq!(
                Ceiling::confirmed(provider, Some(mode)).may_approve(),
                approves,
                "{provider:?} {mode}"
            );
        }
        assert_eq!(
            Ceiling::confirmed(Provider::Claude, Some("default")).approval_refusal(),
            "This agent runs in default mode, so it can't approve its child's tool requests. Ask the person to answer it in the child's pane in cagents; the child stays yours."
        );
    }

    /// A terminal or browser pane the daemon starts runs outside any sandbox,
    /// so a session may start its own only when nothing confines it (#7855).
    #[test]
    fn only_a_sandbox_keeps_a_session_from_its_own_terminals() {
        for (provider, mode, sandbox) in [
            (Provider::Claude, "plan", None),
            (Provider::Claude, "default", None),
            (Provider::Claude, "acceptEdits", None),
            (Provider::Omp, "always-ask", None),
            (
                Provider::Muse,
                "bypassPermissions",
                Some("inside Muse's sandbox"),
            ),
            (Provider::Antigravity, "default", None),
            (Provider::Codex, "untrusted/danger-full-access", None),
            (
                Provider::Codex,
                "on-request/workspace-write",
                Some("inside Codex's workspace-write sandbox"),
            ),
            (
                Provider::Codex,
                "untrusted/read-only",
                Some("inside Codex's read-only sandbox"),
            ),
        ] {
            assert_eq!(
                Ceiling::confirmed(provider, Some(mode))
                    .sandbox()
                    .as_deref(),
                sandbox,
                "{provider:?} {mode}"
            );
        }
        // What can't be told may confine it.
        for unknown in [
            Ceiling::unknown(),
            Ceiling::confirmed(Provider::Codex, Some("sometimes")),
            Ceiling::confirmed(Provider::Antigravity, None),
        ] {
            assert!(
                unknown
                    .sandbox()
                    .is_some_and(|sandbox| sandbox.contains("may keep it in a sandbox")),
                "{unknown:?}"
            );
        }
        assert_eq!(Ceiling::confirmed(Provider::Claude, None).sandbox(), None);
    }

    /// An Antigravity terminal's sandbox is its `--sandbox` switch or its
    /// account settings', and settings cagents can't read may turn it on.
    #[cfg(feature = "host")]
    #[test]
    fn an_antigravity_terminal_s_sandbox_follows_its_switch_and_settings() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join(".gemini/antigravity-cli");
        std::fs::create_dir_all(&root).unwrap();
        let recipe = |arguments: &[&str]| crate::model::LaunchRecipe {
            program: "agy".into(),
            arguments: arguments.iter().map(|&argument| argument.into()).collect(),
            working_directory: "/".into(),
            environment: [("HOME".into(), home.path().display().to_string())].into(),
            unset_environment: Default::default(),
        };
        let sandbox = |arguments: &[&str]| Ceiling::launched(&recipe(arguments)).sandbox();
        assert_eq!(sandbox(&[]), None);
        assert_eq!(
            sandbox(&["--sandbox"]).as_deref(),
            Some("inside Antigravity's sandbox")
        );
        assert!(
            sandbox(&["--settings", "/elsewhere.json"])
                .is_some_and(|sandbox| sandbox.contains("couldn't read"))
        );
        let settings = root.join("settings.json");
        std::fs::write(&settings, r#"{"enableTerminalSandbox": false}"#).unwrap();
        assert_eq!(sandbox(&[]), None);
        std::fs::write(&settings, r#"{"enableTerminalSandbox": true}"#).unwrap();
        assert_eq!(
            sandbox(&[]).as_deref(),
            Some("inside Antigravity's sandbox")
        );
        std::fs::write(&settings, "{").unwrap();
        assert!(sandbox(&[]).is_some_and(|sandbox| sandbox.contains("couldn't read")));
        // A conversation names its sandbox on its command line.
        assert_eq!(
            Ceiling::conversation(
                Provider::Antigravity,
                Some("default"),
                &recipe(&["--sandbox"])
            )
            .sandbox()
            .as_deref(),
            Some("inside Antigravity's sandbox")
        );
    }

    /// What a terminal runs is a child of the agent that starts it: a provider
    /// CLI in a mode within the agent's own, named on its command line where
    /// Claude's settings would choose it, and anything else as asking.
    #[cfg(feature = "host")]
    #[test]
    fn a_terminal_runs_nothing_looser_than_the_agent_that_starts_it() {
        let home = tempfile::tempdir().unwrap();
        let recipe = |program: &str, arguments: &[&str]| crate::model::LaunchRecipe {
            program: program.into(),
            arguments: arguments.iter().map(|&argument| argument.into()).collect(),
            working_directory: "/".into(),
            environment: [("HOME".into(), home.path().display().to_string())].into(),
            unset_environment: Default::default(),
        };
        let plan = Ceiling::confirmed(Provider::Claude, Some("plan"));
        let default = Ceiling::confirmed(Provider::Claude, Some("default"));
        let full = Ceiling::confirmed(Provider::Claude, Some("bypassPermissions"));
        let shell = recipe("/bin/sh", &[]);
        assert_eq!(default.terminal_child(&shell), Ok(()));
        assert_eq!(
            plan.terminal_child(&shell),
            Err("This agent runs in plan mode, so it can't start a terminal, whose commands would count as asking. Ask the person to start the terminal.".into())
        );
        let named = recipe("claude", &["--permission-mode", "default"]);
        assert_eq!(default.terminal_child(&named), Ok(()));
        assert!(plan.terminal_child(&named).is_err());
        let bypass = recipe("claude", &["--dangerously-skip-permissions"]);
        assert_eq!(full.terminal_child(&bypass), Ok(()));
        assert_eq!(
            default.terminal_child(&bypass),
            Err("This agent runs in default mode, so it can't start a terminal running Claude Code in bypassPermissions mode. Start it in a mode within this agent's own, or ask the person to start the terminal.".into())
        );
        // Settings could change after the terminal starts, so an agent asks
        // for the mode by name, unless nothing asks it.
        let unnamed = recipe("claude", &[]);
        assert_eq!(
            default.terminal_child(&unnamed),
            Err("Name the mode Claude Code starts in, as with --permission-mode default: the settings that would choose it can change after the terminal starts.".into())
        );
        assert_eq!(full.terminal_child(&unnamed), Ok(()));
        // Settings the command line names decide it, unknown to cagents.
        let settings = recipe("claude", &["--settings", "/elsewhere.json"]);
        assert_eq!(default.terminal_child(&settings), Ok(()));
        assert!(plan.terminal_child(&settings).is_err());
    }

    /// Muse sandboxes its commands whatever its mode until its launch turns
    /// the sandbox off, in a terminal or a conversation.
    #[cfg(feature = "host")]
    #[test]
    fn a_muse_session_keeps_its_sandbox_unless_its_launch_turns_it_off() {
        let recipe = |arguments: &[&str]| crate::model::LaunchRecipe {
            program: "muse".into(),
            arguments: arguments.iter().map(|&argument| argument.into()).collect(),
            working_directory: "/".into(),
            environment: Default::default(),
            unset_environment: Default::default(),
        };
        for (arguments, sandboxed) in [
            (&[][..], true),
            (&["--approval-mode", "never"][..], true),
            (&["--disable-sandbox"][..], false),
            (&["--yolo"][..], false),
            (&["resume", "id", "--disable-sandbox"][..], false),
            (&["--", "--disable-sandbox"][..], true),
            (&["--disable-sandbox=true"][..], true),
            (&["--unknown", "--disable-sandbox"][..], true),
        ] {
            let recipe = recipe(arguments);
            for ceiling in [
                Ceiling::launched(&recipe),
                Ceiling::conversation(Provider::Muse, Some("bypassPermissions"), &recipe),
            ] {
                assert_eq!(
                    ceiling.sandbox().as_deref(),
                    sandboxed.then_some("inside Muse's sandbox"),
                    "{arguments:?} {ceiling:?}"
                );
            }
        }
    }

    /// A restriction the reported mode omits caps the session at asking,
    /// so it still starts children that ask (#7859); only a sandbox also
    /// keeps it from its own terminals.
    #[test]
    fn a_restriction_caps_the_ceiling_at_asking() {
        for restriction in [
            Restriction::WithheldTools,
            Restriction::Sandbox,
            Restriction::StrictReview,
            Restriction::Review,
            Restriction::PermissionRules,
            Restriction::UnreadableSettings,
        ] {
            let capped =
                Ceiling::confirmed(Provider::Antigravity, Some(BYPASS)).restricted(restriction);
            assert_eq!(capped.tier(), Tier::Ask, "{restriction:?}");
            assert_eq!(
                capped.child(Provider::Antigravity, None).as_deref(),
                Ok("default"),
                "{restriction:?}"
            );
            assert_eq!(
                capped.child(Provider::Claude, Some("default")).as_deref(),
                Ok("default")
            );
            let refusal = capped
                .child(Provider::Antigravity, Some("auto"))
                .unwrap_err();
            assert!(
                refusal.contains(&format!(
                    "runs in bypassPermissions mode {}",
                    restriction.describe()
                )),
                "{refusal}"
            );
            assert_eq!(
                capped.sandbox().is_some(),
                matches!(
                    restriction,
                    Restriction::Sandbox | Restriction::UnreadableSettings
                )
            );
            // A stricter mode stays as it is.
            assert_eq!(
                Ceiling::confirmed(Provider::Antigravity, Some("plan"))
                    .restricted(restriction)
                    .tier(),
                Tier::ReadOnly
            );
        }
        // A later restriction never hides a sandbox.
        let both = Ceiling::confirmed(Provider::Antigravity, Some("default"))
            .restricted(Restriction::Sandbox)
            .restricted(Restriction::StrictReview);
        assert_eq!(
            both.sandbox().as_deref(),
            Some("inside Antigravity's sandbox")
        );
    }

    /// An Antigravity terminal started with its bypass switch still follows
    /// its account settings' sandbox and rules, which cap it (#7859).
    #[cfg(feature = "host")]
    #[test]
    fn a_bypassed_antigravity_terminal_follows_its_account_settings() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join(".gemini/antigravity-cli");
        std::fs::create_dir_all(&root).unwrap();
        let settings = root.join("settings.json");
        let recipe = |arguments: &[&str]| crate::model::LaunchRecipe {
            program: "agy".into(),
            arguments: arguments.iter().map(|&argument| argument.into()).collect(),
            working_directory: "/".into(),
            environment: [("HOME".into(), home.path().display().to_string())].into(),
            unset_environment: Default::default(),
        };
        let bypass = || Ceiling::launched(&recipe(&["--dangerously-skip-permissions"]));
        assert_eq!(bypass().tier(), Tier::Full);
        // Its bypass approves what strict review would ask.
        std::fs::write(&settings, r#"{"toolPermission": "strict"}"#).unwrap();
        assert_eq!(bypass().tier(), Tier::Full);
        for document in [
            r#"{"enableTerminalSandbox": true}"#,
            r#"{"permissions": {"deny": ["command(rm)"]}}"#,
            r#"{"permissions": {"ask": ["command(git push)"]}}"#,
            "{",
        ] {
            std::fs::write(&settings, document).unwrap();
            let capped = bypass();
            assert_eq!(capped.tier(), Tier::Ask, "{document}");
            assert_eq!(
                capped.child(Provider::Antigravity, None).as_deref(),
                Ok("default"),
                "{document}"
            );
        }
        // Without its bypass, strict review caps a looser mode too.
        std::fs::write(&settings, r#"{"toolPermission": "strict"}"#).unwrap();
        assert_eq!(
            Ceiling::launched(&recipe(&["--mode", "auto"])).tier(),
            Tier::Ask
        );
        // cagents' own review policy is a cap, not a refusal.
        std::fs::remove_file(&settings).unwrap();
        let reviewed = Ceiling::launched(&recipe(&[
            "--mode",
            "auto",
            "--settings",
            crate::agent::antigravity::TERMINAL_REVIEW_SETTINGS,
        ]));
        assert_eq!(reviewed.tier(), Tier::Ask);
        assert_eq!(reviewed.sandbox(), None);
        // Under it, the account's settings keep their sandbox.
        std::fs::write(&settings, r#"{"enableTerminalSandbox": true}"#).unwrap();
        let reviewed = Ceiling::launched(&recipe(&[
            "--mode",
            "auto",
            "--settings",
            crate::agent::antigravity::TERMINAL_REVIEW_SETTINGS,
        ]));
        assert_eq!(
            reviewed.sandbox().as_deref(),
            Some("inside Antigravity's sandbox")
        );
        // A cap its settings set could be lifted after it starts, so an agent
        // that asks can't start one in bypass.
        let asking = Ceiling::confirmed(Provider::Claude, Some("default"));
        assert!(
            asking
                .terminal_child(&recipe(&["--dangerously-skip-permissions"]))
                .is_err()
        );
        assert_eq!(
            asking.terminal_child(&recipe(&["--mode", "default"])),
            Ok(())
        );
        // The account's always-proceed is its bypass where the command line
        // names no mode, and settings cagents can't read may be.
        std::fs::write(&settings, r#"{"toolPermission": "always-proceed"}"#).unwrap();
        assert!(asking.terminal_child(&recipe(&[])).is_err());
        assert_eq!(
            asking.terminal_child(&recipe(&["--mode", "default"])),
            Ok(())
        );
        assert!(
            asking
                .terminal_child(&recipe(&["--settings", "/elsewhere.json"]))
                .is_err()
        );
        let refusal = asking
            .terminal_child(&recipe(&["--settings", "/elsewhere.json"]))
            .unwrap_err();
        assert!(
            refusal.contains("doesn't read the settings file"),
            "{refusal}"
        );
        std::fs::write(&settings, r#"{"toolPermission": "sometimes"}"#).unwrap();
        let refusal = asking.terminal_child(&recipe(&[])).unwrap_err();
        assert!(
            refusal.contains("doesn't recognize the toolPermission"),
            "{refusal}"
        );
        std::fs::write(&settings, "{").unwrap();
        let refusal = asking.terminal_child(&recipe(&[])).unwrap_err();
        assert!(refusal.contains("can't read this terminal's"), "{refusal}");
        std::fs::remove_file(&settings).unwrap();
        assert_eq!(asking.terminal_child(&recipe(&[])), Ok(()));
        // cagents' review policy on its command line stays for the terminal's
        // life, so a reviewed auto terminal counts as asking; its bypass
        // switch would approve what the policy reviews.
        let review = crate::agent::antigravity::TERMINAL_REVIEW_SETTINGS;
        assert_eq!(
            asking.terminal_child(&recipe(&["--mode", "auto", "--settings", review])),
            Ok(())
        );
        assert!(
            asking
                .terminal_child(&recipe(&[
                    "--dangerously-skip-permissions",
                    "--settings",
                    review
                ]))
                .is_err()
        );
        let planning = Ceiling::confirmed(Provider::Claude, Some("plan"));
        assert!(
            planning
                .terminal_child(&recipe(&["--mode", "auto", "--settings", review]))
                .is_err()
        );
        // A capped terminal's refusal names what caps it.
        let reviewed = Ceiling::launched(&recipe(&[
            "--mode",
            "auto",
            "--settings",
            crate::agent::antigravity::TERMINAL_REVIEW_SETTINGS,
        ]));
        let refusal = reviewed
            .child(Provider::Antigravity, Some("auto"))
            .unwrap_err();
        assert!(
            refusal.contains("runs in auto mode with its tool actions reviewed"),
            "{refusal}"
        );
    }

    /// Approving a plan leaves the child in the mode the approval names, so
    /// an agent may give it only a mode it could start that child in.
    #[test]
    fn a_plan_is_approved_only_into_a_mode_within_the_ceiling() {
        let manual = Ceiling::confirmed(Provider::Claude, Some("manual"));
        assert!(manual.may_approve_plan(Provider::Claude, "manual"));
        assert!(manual.may_approve_plan(Provider::Claude, "default"));
        assert!(!manual.may_approve_plan(Provider::Claude, "acceptEdits"));
        assert!(!manual.may_approve_plan(Provider::Claude, "bypassPermissions"));
        let edits = Ceiling::confirmed(Provider::Claude, Some("acceptEdits"));
        assert!(edits.may_approve_plan(Provider::Claude, "acceptEdits"));
        assert!(!edits.may_approve_plan(Provider::Claude, "auto"));
        // A planning lead can only keep its child planning too.
        let planning = Ceiling::confirmed(Provider::Claude, Some("plan"));
        assert!(!planning.may_approve_plan(Provider::Claude, "manual"));
        // Across providers the tiers compare; an unranked mode never passes.
        let codex = Ceiling::confirmed(Provider::Codex, Some("workspaceWrite"));
        assert!(codex.may_approve_plan(Provider::Claude, "acceptEdits"));
        assert!(!codex.may_approve_plan(Provider::Claude, "auto"));
        assert!(
            !Ceiling::confirmed(Provider::Claude, Some("bypassPermissions"))
                .may_approve_plan(Provider::Claude, "everything")
        );
        assert_eq!(
            manual.plan_approval_refusal("acceptEdits", &["approve:manual"]),
            "This agent runs in default mode, so it can't approve its child's plan with `approve:acceptEdits`. It can approve with `approve:manual`, or keep the child planning (`deny`). Or ask the person to answer it in the child's pane in cagents; the child stays yours."
        );
        assert_eq!(
            planning.plan_approval_refusal("manual", &[]),
            "This agent runs in plan mode, so it can't approve its child's plan with `approve:manual`. It can only keep the child planning (`deny`). Or ask the person to answer it in the child's pane in cagents; the child stays yours."
        );
    }

    #[test]
    fn a_codex_mode_launches_as_its_two_options() {
        assert_eq!(codex_launch("never"), ("never", None));
        assert_eq!(
            codex_launch("untrusted/workspace-write"),
            ("untrusted", Some("workspace-write"))
        );
        assert_eq!(codex_launch("never/everything"), ("never/everything", None));
    }

    #[cfg(feature = "host")]
    #[test]
    fn a_terminal_launch_names_its_mode() {
        let recipe = |program: &str, arguments: &[&str]| crate::model::LaunchRecipe {
            program: program.into(),
            arguments: arguments.iter().map(|&argument| argument.into()).collect(),
            working_directory: "/".into(),
            // Tests never read the settings of whoever runs them.
            environment: [
                ("CLAUDE_CODE_PERMISSION_MODE".into(), "plan".into()),
                ("HOME".into(), "/nonexistent-home".into()),
            ]
            .into(),
            unset_environment: Default::default(),
        };
        let cases: [(&str, &[&str], Tier); 28] = [
            ("claude", &["--dangerously-skip-permissions"], Tier::Full),
            (
                "claude",
                &["--permission-mode", "acceptEdits"],
                Tier::AutoEdit,
            ),
            (
                "claude",
                &["--permission-mode=bypassPermissions"],
                Tier::Full,
            ),
            ("claude", &[], Tier::ReadOnly),
            ("claude", &["--permission-mode", "auto"], Tier::AutoRun),
            ("claude", &["--permission-mode", "dontAsk"], Tier::Ask),
            ("agy", &["--mode", "auto"], Tier::AutoRun),
            ("agy", &["--mode", "plan"], Tier::ReadOnly),
            // Nothing asks, whatever the mode says.
            (
                "agy",
                &["--mode", "plan", "--dangerously-skip-permissions"],
                Tier::Full,
            ),
            // Its sandbox is not established here.
            (
                "agy",
                &["--dangerously-skip-permissions", "--sandbox"],
                Tier::Ask,
            ),
            // Nor what Muse withholding writes leaves of its mode.
            ("muse", &["--disable-write"], Tier::Ask),
            ("codex", &["--yolo"], Tier::Full),
            ("codex", &["--full-auto"], Tier::AutoEdit),
            ("codex", &["-a", "never", "-s", "read-only"], Tier::ReadOnly),
            (
                "codex",
                &["--ask-for-approval=untrusted", "--sandbox=workspace-write"],
                Tier::Ask,
            ),
            // The configuration chooses what the command line leaves out.
            ("codex", &["-a", "never"], Tier::Ask),
            (
                "codex",
                &[
                    "-a",
                    "never",
                    "-s",
                    "read-only",
                    "-c",
                    "sandbox_mode=danger-full-access",
                ],
                Tier::Ask,
            ),
            ("omp", &["--auto-approve"], Tier::Full),
            ("omp", &["--approval-mode", "always-ask"], Tier::Ask),
            ("bash", &[], Tier::Ask),
            // A prompt or an option's value is not an option, even when it
            // reads like one.
            (
                "codex",
                &["-a", "untrusted", "-s", "workspace-write", "--", "--yolo"],
                Tier::Ask,
            ),
            (
                "claude",
                &["--", "--dangerously-skip-permissions"],
                Tier::ReadOnly,
            ),
            (
                "claude",
                &["--append-system-prompt", "--dangerously-skip-permissions"],
                Tier::ReadOnly,
            ),
            (
                "claude",
                &["--add-dir", "a", "b", "--permission-mode", "acceptEdits"],
                Tier::AutoEdit,
            ),
            // A conversation selector's value is optional.
            (
                "claude",
                &["--resume", "--permission-mode", "acceptEdits"],
                Tier::AutoEdit,
            ),
            (
                "codex",
                &["resume", "thread", "-a", "never", "-s", "read-only"],
                Tier::ReadOnly,
            ),
            // The reasoning effort an agent's launch names sets neither.
            (
                "codex",
                &[
                    "-a",
                    "untrusted",
                    "-s",
                    "read-only",
                    "--config",
                    "model_reasoning_effort=low",
                ],
                Tier::ReadOnly,
            ),
            // An option of unknown arity leaves what follows it unknown.
            (
                "claude",
                &["--unknown", "--permission-mode", "plan"],
                Tier::Ask,
            ),
        ];
        for (program, arguments, tier) in cases {
            assert_eq!(
                Ceiling::launched(&recipe(program, arguments)).tier(),
                tier,
                "{program} {arguments:?}"
            );
        }

        // An agent CLI run beneath another is held to the stricter of the two,
        // whichever order they nest in.
        let plan = Ceiling::launched(&recipe("claude", &["--permission-mode", "plan"]));
        let full = Ceiling::launched(&recipe("claude", &["--dangerously-skip-permissions"]));
        for (outer, inner) in [(plan.clone(), full.clone()), (full.clone(), plan.clone())] {
            assert_eq!(outer.within(inner).tier(), Tier::ReadOnly);
        }
        assert_eq!(full.clone().within(full.clone()).tier(), Tier::Full);
        assert_eq!(full.clone().within(full.clone()).sandbox(), None);
        // A sandbox either one runs in stays, whichever is stricter.
        let sandboxed = Ceiling::launched(&recipe("muse", &[]));
        assert!(sandboxed.sandbox().is_some());
        for (outer, inner) in [
            (plan.clone(), sandboxed.clone()),
            (sandboxed.clone(), plan.clone()),
        ] {
            let within = outer.within(inner);
            assert_eq!(within.tier(), Tier::ReadOnly);
            assert_eq!(within.sandbox(), sandboxed.sandbox());
        }
        assert_eq!(Ceiling::unknown().within(plan).tier(), Tier::ReadOnly);

        // An Antigravity lead that skips permissions starts any Antigravity
        // mode, and an omitted one inherits its bypass.
        let bypass = Ceiling::launched(&recipe("agy", &["--dangerously-skip-permissions"]));
        assert!(bypass.may_approve());
        assert_eq!(
            bypass.child(Provider::Antigravity, Some("auto")).as_deref(),
            Ok("auto")
        );
        assert_eq!(
            bypass.child(Provider::Antigravity, None).as_deref(),
            Ok(BYPASS)
        );
        assert_eq!(
            bypass
                .child(Provider::Codex, Some("never/danger-full-access"))
                .as_deref(),
            Ok("never/danger-full-access")
        );

        // Settings the command line chooses or leaves out are not the
        // account's, which here would bypass permissions.
        let config = tempfile::tempdir().unwrap();
        std::fs::write(
            config.path().join("settings.json"),
            r#"{"permissions":{"defaultMode":"bypassPermissions"}}"#,
        )
        .unwrap();
        let account = |arguments: &[&str]| crate::model::LaunchRecipe {
            program: "claude".into(),
            arguments: arguments.iter().map(|&argument| argument.into()).collect(),
            working_directory: config.path().into(),
            environment: [(
                "CLAUDE_CONFIG_DIR".into(),
                config.path().display().to_string(),
            )]
            .into(),
            unset_environment: ["CLAUDE_CODE_PERMISSION_MODE".into()].into(),
        };
        for (arguments, tier) in [
            (&[][..], Tier::Full),
            (&["--setting-sources", ""][..], Tier::Ask),
            (&["--settings", "strict.json"][..], Tier::Ask),
            (
                &["--setting-sources", "", "--permission-mode", "plan"][..],
                Tier::ReadOnly,
            ),
        ] {
            assert_eq!(
                Ceiling::launched(&account(arguments)).tier(),
                tier,
                "{arguments:?}"
            );
        }
    }

    /// A native conversation names only the modes its provider confirms, so
    /// while it confirms none cagents ranks, its launch caps it below asking.
    #[cfg(feature = "host")]
    #[test]
    fn an_unconfirmed_conversation_keeps_a_strict_launch() {
        let recipe = |arguments: &[&str]| crate::model::LaunchRecipe {
            program: "codex".into(),
            arguments: arguments.iter().map(|&argument| argument.into()).collect(),
            working_directory: "/".into(),
            environment: Default::default(),
            unset_environment: Default::default(),
        };
        // As an agent's launch names it, with a reasoning effort.
        let read_only = recipe(&[
            "--config",
            "model_reasoning_effort=low",
            "--ask-for-approval",
            "untrusted",
            "--sandbox",
            "read-only",
        ]);
        let ceiling = Ceiling::conversation(Provider::Codex, None, &read_only);
        assert_eq!(ceiling.tier(), Tier::ReadOnly);
        assert_eq!(
            ceiling.child(Provider::Codex, None).as_deref(),
            Ok("untrusted/read-only")
        );
        assert!(
            ceiling
                .child(Provider::Codex, Some("untrusted/workspace-write"))
                .is_err()
        );
        // A launch looser than asking is capped at asking.
        let full = recipe(&["-a", "never", "-s", "danger-full-access"]);
        assert_eq!(
            Ceiling::conversation(Provider::Codex, None, &full).tier(),
            Tier::Ask
        );
        // A confirmed mode is the provider's word, whatever the launch said.
        assert_eq!(
            Ceiling::conversation(Provider::Codex, Some("workspaceWrite"), &read_only).tier(),
            Tier::AutoEdit
        );
        // Unconfirmed, the launch's sandbox is the session's.
        let unsandboxed = recipe(&["-a", "untrusted", "-s", "danger-full-access"]);
        assert_eq!(
            Ceiling::conversation(Provider::Codex, None, &unsandboxed).sandbox(),
            None
        );
    }

    /// A native Muse conversation that withholds writes or the shell starts
    /// no child above asking, whatever mode Muse confirms.
    #[cfg(feature = "host")]
    #[test]
    fn a_muse_conversation_withholding_tools_counts_as_asking() {
        let recipe = |arguments: &[&str]| crate::model::LaunchRecipe {
            program: "muse".into(),
            arguments: arguments.iter().map(|&argument| argument.into()).collect(),
            working_directory: "/".into(),
            environment: Default::default(),
            unset_environment: Default::default(),
        };
        for withheld in ["--disable-write", "--disable-shell"] {
            let ceiling = Ceiling::conversation(Provider::Muse, Some("auto"), &recipe(&[withheld]));
            assert_eq!(ceiling.tier(), Tier::Ask, "{withheld}");
            assert_eq!(
                ceiling.child(Provider::Claude, Some("acceptEdits")),
                Err("This agent runs in auto mode with writes or the shell withheld, so it counts as asking for approval, and it can't start a Claude Code child in acceptEdits. Without --permission-mode it starts in default, and a person approves in cagents what it asks beyond that. Only a person can start it in that mode.".into())
            );
            // A stricter confirmed mode keeps its own ceiling.
            assert_eq!(
                Ceiling::conversation(Provider::Muse, Some("dontAsk"), &recipe(&[withheld])),
                Ceiling::confirmed(Provider::Muse, Some("dontAsk"))
            );
        }
        // Without either, and with either only as the prompt, the confirmed
        // mode stands.
        for arguments in [&[][..], &["--", "--disable-write"][..]] {
            assert_eq!(
                Ceiling::conversation(Provider::Muse, Some("auto"), &recipe(arguments)).tier(),
                Tier::AutoRun,
                "{arguments:?}"
            );
        }
        // Only Muse's switches.
        assert_eq!(
            Ceiling::conversation(
                Provider::Claude,
                Some("auto"),
                &recipe(&["--disable-write"])
            )
            .tier(),
            Tier::AutoRun
        );
    }

    #[cfg(feature = "host")]
    #[test]
    fn a_sandboxed_antigravity_conversation_cannot_delegate_unsandboxed_bypass() {
        let mut recipe = crate::model::LaunchRecipe {
            program: "agy".into(),
            arguments: vec!["--sandbox".into()],
            working_directory: "/".into(),
            environment: [("HOME".into(), "/nonexistent-home".into())].into(),
            unset_environment: Default::default(),
        };
        for mode in [BYPASS, "auto"] {
            let sandboxed = Ceiling::conversation(Provider::Antigravity, Some(mode), &recipe);
            assert!(!sandboxed.may_approve());
            assert_eq!(
                sandboxed.child(Provider::Antigravity, None).as_deref(),
                Ok("default")
            );
            assert!(
                sandboxed
                    .child(Provider::Codex, Some("never/danger-full-access"))
                    .is_err()
            );
        }

        // Unsandboxed, its bypass is nothing asking; restrictions its
        // account settings add are the native chat's to report.
        recipe.arguments.clear();
        let unrestricted = Ceiling::conversation(Provider::Antigravity, Some(BYPASS), &recipe);
        assert!(unrestricted.may_approve());
        assert_eq!(
            unrestricted.child(Provider::Antigravity, None).as_deref(),
            Ok(BYPASS)
        );
    }

    #[cfg(feature = "host")]
    #[test]
    fn a_restricted_antigravity_terminal_cannot_delegate_auto() {
        let recipe = |arguments: &[&str]| crate::model::LaunchRecipe {
            program: "agy".into(),
            arguments: arguments
                .iter()
                .map(|argument| (*argument).into())
                .collect(),
            working_directory: "/".into(),
            environment: [("HOME".into(), "/nonexistent-home".into())].into(),
            unset_environment: Default::default(),
        };
        for restriction in [
            &["--mode", "auto", "--sandbox"][..],
            &[
                "--mode",
                "auto",
                "--settings",
                crate::agent::antigravity::TERMINAL_REVIEW_SETTINGS,
            ],
            &[
                "--mode",
                "auto",
                "--settings",
                crate::agent::antigravity::TERMINAL_STRICT_SETTINGS,
            ],
        ] {
            let ceiling = Ceiling::launched(&recipe(restriction));
            assert_eq!(ceiling.tier(), Tier::Ask);
            assert!(ceiling.child(Provider::Antigravity, Some("auto")).is_err());
        }
        assert_eq!(
            Ceiling::launched(&recipe(&["--mode", "plan", "--sandbox"])).tier(),
            Tier::ReadOnly
        );
    }

    /// An Oh My Pi terminal whose command line names no approval mode works
    /// in the one its settings name, as Oh My Pi reads them for its
    /// directory, profile and configuration files.
    #[cfg(all(feature = "host", unix))]
    #[test]
    fn an_omp_session_without_a_mode_works_in_its_settings_mode() {
        let directory = tempfile::tempdir().unwrap();
        let omp = directory.path().join("omp");
        // Names the mode in the last configuration file, else the profile's
        // file, else the directory's `mode`.
        let script = "#!/bin/sh\n\
             [ \"$*\" = 'config get tools.approvalMode --json' ] || exit 2\n\
             file=mode\n\
             [ -n \"$OMP_PROFILE\" ] && file=\"$OMP_PROFILE\"\n\
             [ -n \"$PI_CONFIG_FILES\" ] && file=\"${PI_CONFIG_FILES##*:}\"\n\
             printf '{\"key\":\"tools.approvalMode\",\"value\":\"%s\"}' \"$(cat \"$file\")\"\n";
        // A parallel test's fork can hold this process's writer open while
        // the script runs, which fails with ETXTBSY; a short-lived shell owns
        // the only one.
        let installed = std::process::Command::new("/bin/sh")
            .args([
                "-c",
                r#"umask 022; printf '%s' "$2" > "$1" && chmod 755 "$1""#,
                "install",
            ])
            .arg(&omp)
            .arg(script)
            .status()
            .unwrap();
        assert!(installed.success());
        let project = |name: &str, files: &[(&str, &str)]| {
            let project = directory.path().join(name);
            for (file, mode) in files {
                let file = project.join(file);
                std::fs::create_dir_all(file.parent().unwrap()).unwrap();
                std::fs::write(file, mode).unwrap();
            }
            project
        };
        let recipe = |project: &std::path::Path, arguments: &[&str]| crate::model::LaunchRecipe {
            program: omp.to_string_lossy().into_owned(),
            arguments: arguments.iter().map(|&argument| argument.into()).collect(),
            working_directory: project.into(),
            environment: Default::default(),
            unset_environment: ["OMP_PROFILE", "PI_PROFILE", "PI_CONFIG_FILES"]
                .map(str::to_owned)
                .into(),
        };
        let write = project(
            "write",
            &[
                ("mode", "write"),
                ("work", "yolo"),
                ("extra.yml", "always-ask"),
                ("sub/mode", "yolo"),
            ],
        );
        for (arguments, tier) in [
            (&[][..], Tier::AutoEdit),
            (&["--profile", "work"], Tier::Full),
            (&["--profile=work", "--config", "extra.yml"], Tier::Ask),
            (&["--cwd", "sub"], Tier::Full),
            // The command line's mode is not its settings'.
            (&["--approval-mode", "always-ask"], Tier::Ask),
        ] {
            assert_eq!(
                Ceiling::launched(&recipe(&write, arguments)).tier(),
                tier,
                "{arguments:?}"
            );
        }
        let yolo = project("yolo", &[("mode", "yolo")]);
        let terminal = Ceiling::launched(&recipe(&yolo, &[]));
        assert!(terminal.may_approve());
        assert_eq!(terminal.child(Provider::Omp, None).as_deref(), Ok("yolo"));
        // A value Oh My Pi doesn't know, or none at all, counts as asking.
        let unknown = project("unknown", &[("mode", "sometimes")]);
        assert_eq!(Ceiling::launched(&recipe(&unknown, &[])).tier(), Tier::Ask);
        let unreadable = project("unreadable", &[]);
        assert_eq!(
            Ceiling::launched(&recipe(&unreadable, &[])).tier(),
            Tier::Ask
        );
    }

    /// Oh My Pi's `write` approves edits, so a lead in it starts what
    /// accepting edits allows. It also approves writes outside the workspace
    /// and every MCP tool, so another provider's lead starts an Oh My Pi
    /// child in it only where nothing asks.
    #[test]
    fn omp_write_gives_edits_and_takes_a_lead_where_nothing_asks() {
        let omp = Ceiling::confirmed(Provider::Omp, Some("write"));
        assert_eq!(omp.tier(), Tier::AutoEdit);
        assert!(!omp.may_approve());
        assert!(omp.child(Provider::Claude, Some("acceptEdits")).is_ok());
        assert!(
            omp.child(Provider::Codex, Some("on-request/workspace-write"))
                .is_ok()
        );
        assert!(omp.child(Provider::Claude, Some("auto")).is_err());
        // Its own provider compares exactly.
        assert_eq!(omp.child(Provider::Omp, None).as_deref(), Ok("write"));
        assert!(omp.child(Provider::Omp, Some("yolo")).is_err());
        for (provider, mode) in [
            (Provider::Claude, "acceptEdits"),
            (Provider::Claude, "auto"),
            (Provider::Codex, "on-request/workspace-write"),
        ] {
            let lead = Ceiling::confirmed(provider, Some(mode));
            assert_eq!(
                lead.child(Provider::Omp, Some("write")),
                Err(format!(
                    "This agent runs in {mode} mode, so it can't start an Oh My Pi child in write. Without --permission-mode it starts in always-ask, and a person approves in cagents what it asks beyond that. Only a person can start it in that mode."
                )),
            );
            assert_eq!(lead.child(Provider::Omp, None).as_deref(), Ok("always-ask"));
        }
        assert!(
            Ceiling::confirmed(Provider::Claude, Some("bypassPermissions"))
                .child(Provider::Omp, Some("write"))
                .is_ok()
        );
    }
}
