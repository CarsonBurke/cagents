//! Shared exact-session recovery authority and durable daemon upgrade handoff.
pub mod floor;
mod left_running;
pub(crate) use left_running::InstallerAsks;
mod old_service;
pub(crate) use old_service::{OldService, after_ending};
pub mod recovery;
#[cfg(all(target_os = "macos", any(feature = "host", feature = "ui")))]
mod surviving_darwin;
#[cfg(any(feature = "host", feature = "ui"))]
use crate::lineage_birth::LineageBirth;
use crate::model::HostSessionProof;
use crate::model::{BootId, LaunchRecipe, TerminalSession};
#[cfg(any(feature = "host", feature = "ui", test, target_os = "linux"))]
use std::fs;
use std::io;
use std::{os::unix::fs::MetadataExt, path::Path};

/// Whether an upgrade relaunches agents it cannot resume exactly into their
/// resume picker, when the command names neither choice: the Settings preference
/// `relaunch_agents_on_upgrade` in `settings`, which is on by default.
///
/// Only that key is read, so the CLI needs none of the UI's settings model.
/// A file that exists but cannot be read is an error rather than the default,
/// because it may be the one saying no.
pub fn relaunch_agents_by_default(settings: &Path) -> Result<bool, String> {
    crate::settings::boolean_preference(settings, "relaunch_agents_on_upgrade", true)
}

/// How a terminal comes back after its daemon is gone, and why.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryKind {
    /// The exact saved conversation resumes.
    Exact,
    /// A recognised agent without an exact conversation reopens its provider's
    /// resume picker, so the conversation stays one choice away.
    Picker,
    /// A plain login shell relaunches.
    Shell,
}

#[cfg(any(feature = "host", feature = "ui"))]
impl RecoveryKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Exact => "exact resume",
            Self::Picker => "resume picker",
            Self::Shell => "shell",
        }
    }
}

/// Automatic recovery never replays arbitrary command recipes.
pub fn recovery_recipe(session: &TerminalSession) -> Result<LaunchRecipe, String> {
    recovery_plan(session).map(|(recipe, _)| recipe)
}

/// The recipe `recovery_recipe` chooses, with the kind of recovery it is.
///
/// An agent the terminal was known to run is never downgraded to the shell it
/// ran in: a shell would leave its conversation findable only by someone who
/// knows where the provider keeps it.
pub fn recovery_plan(session: &TerminalSession) -> Result<(LaunchRecipe, RecoveryKind), String> {
    use crate::model::agent_recovery;
    if let Some(recipe) = session.agent_resume_recipe() {
        return Ok((recipe, RecoveryKind::Exact));
    }
    // A recognised agent without exact identity: the hint's observed launch
    // when it ran inside a shell, otherwise the terminal's own agent command.
    if let Some(recipe) = session
        .resume_hint
        .as_deref()
        .and_then(agent_recovery::observed_launch_from_hint)
        .and_then(|launch| agent_recovery::picker_recipe(&launch))
        .or_else(|| agent_recovery::picker_recipe(&session.launch))
    {
        return Ok((recipe, RecoveryKind::Picker));
    }
    if recoverable_shell(&session.launch) {
        return Ok((session.launch.clone(), RecoveryKind::Shell));
    }
    Err("This command cannot restart automatically; after you confirm, its pane reopens stopped with the saved screen".into())
}

/// A shell cagents made can carry the selected provider homes. Other
/// environment overrides can change what the shell executes and are not
/// enough evidence to replay a command during an upgrade. The login shell can
/// have changed since the terminal started its own.
fn recoverable_shell(recipe: &LaunchRecipe) -> bool {
    recipe.arguments.is_empty()
        && ((recipe.is_interactive_shell() && crate::model::is_valid_shell(&recipe.program))
            || crate::model::login_shell().is_ok_and(|shell| shell == recipe.program))
        && recipe.environment.iter().all(|(name, home)| {
            matches!(name.as_str(), "CODEX_HOME" | "CLAUDE_CONFIG_DIR")
                && std::path::Path::new(home).is_absolute()
        })
}

/// Setup recipes are retained for an explicit reviewed run, never automatic
/// upgrade replay. The marker is classification, not execution authority.
pub fn is_worktree_setup_recipe(recipe: &LaunchRecipe) -> bool {
    recipe
        .environment
        .get("CAGENTS_WORKTREE_SETUP")
        .is_some_and(|value| value == "1")
}

pub fn checkpoint_recipe(
    session: &TerminalSession,
    relaunches: &[crate::terminal_ipc::UpgradeRelaunch],
) -> Result<LaunchRecipe, String> {
    if let Some(accepted) = relaunches
        .iter()
        .find(|accepted| accepted.source == *session)
    {
        use crate::model::agent_recovery;
        if !agent_recovery::is_picker_recipe(&accepted.recipe)
            && agent_recovery::fresh_recipe(&accepted.recipe).as_ref() != Some(&accepted.recipe)
        {
            return Err(
                "Accepted relaunch must be a resume picker or fresh interactive agent recipe"
                    .into(),
            );
        }
        return Ok(accepted.recipe.clone());
    }
    recovery_recipe(session)
}

/// Recipes passed here have already been normalized by agent_resume_recipe.
/// Only the provider's resume selector identifies the writer, never UUID-shaped
/// values of unrelated model, profile, or configuration flags.
pub fn exact_conversation(recipe: &LaunchRecipe) -> Option<(crate::agent::Provider, uuid::Uuid)> {
    let provider = crate::agent::Provider::from_program(&recipe.program)?;
    let id = provider.resume_id(&recipe.arguments)?;
    Some((provider, uuid::Uuid::parse_str(id).ok()?))
}

/// The lease proves the previous daemon no longer owns this runtime. Its PTY
/// descendants can nevertheless survive SIGHUP, so inspect before recreating a
/// shell or opening an exact conversation for writing. Unknown evidence blocks.
#[cfg(any(feature = "host", feature = "ui"))]
pub fn ensure_no_surviving_process(
    session: &TerminalSession,
    owner: u32,
    proc_root: &Path,
) -> Result<(), String> {
    match surviving_process(session, owner, proc_root, &[]) {
        Ok(Some(survivor)) => Err(survivor.reason),
        Ok(None) => Ok(()),
        Err(error) => Err(error.to_string()),
    }
}

/// A process that ties a saved terminal to something still running.
#[cfg(any(feature = "host", feature = "ui"))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SurvivingProcess {
    pub pid: u32,
    /// The kernel's short name for it, unless it exited during the scan.
    pub name: Option<String>,
    pub link: SurvivorLink,
    reason: String,
}

/// What ties the process to the terminal, which decides how sure a person can be
/// that stopping it is theirs to do.
#[cfg(any(feature = "host", feature = "ui"))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SurvivorLink {
    Conversation,
    /// The saved launch named this unit. Another launch can reuse a unit name.
    Unit(String),
    Lineage,
}

/// A process of this user whose lineage markers could not be read. No known
/// conversation argument or other process evidence ties it to the terminal.
///
/// Ungated, because a device window sends the ones its person chose to leave
/// running to the device's daemon, and the daemon names the ones in the way.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct UnreadableProcess {
    pub pid: u32,
    /// Kernel start ticks in the observed boot.
    start: Option<u64>,
    /// The device's kernel boot ID. A PID and start time can recur after reboot.
    boot: BootId,
    /// The kernel's short name for it, unless it exited during the scan.
    pub name: Option<String>,
    /// Its unified-hierarchy cgroup, which anyone can read.
    cgroup: Option<String>,
}

#[cfg(any(feature = "host", feature = "ui"))]
impl UnreadableProcess {
    #[cfg(all(any(test, feature = "test-support"), feature = "ui"))]
    #[doc(hidden)]
    pub fn fixture(pid: u32, start: u64, name: &str) -> Self {
        Self {
            pid,
            start: Some(start),
            boot: BootId::new("fixture-boot"),
            name: Some(name.into()),
            cgroup: None,
        }
    }

    /// Whether the lineage's records rule this process out of it. See
    /// [`crate::lineage_birth`] for why each fact does.
    fn outside_lineage(
        &self,
        birth: &LineageBirth,
        namespace: Option<&str>,
        audit_session: Option<u32>,
    ) -> bool {
        match birth {
            LineageBirth::Unborn => true,
            LineageBirth::Born {
                since,
                contained_in,
                audit_sessions,
            } => {
                self.start.is_some_and(|start| start < *since)
                    || audit_sessions.as_ref().zip(audit_session).is_some_and(
                        |(sessions, session)| {
                            sessions.last().is_some_and(|&last| last != u32::MAX)
                                && !sessions.contains(&session)
                        },
                    )
                    || (contained_in.is_some()
                        && contained_in.as_deref() == namespace
                        && self.cgroup.as_deref().is_some_and(|cgroup| {
                            crate::lineage_birth::placement(cgroup, crate::daemon::current_uid())
                                == crate::lineage_birth::Placement::Outside
                        }))
            }
        }
    }

    /// Whether it can be told apart from a later process given its PID.
    pub fn identified(&self) -> bool {
        self.start.is_some() && !self.boot.as_str().is_empty()
    }

    fn same_process(&self, other: &Self) -> bool {
        self.identified()
            && self.boot == other.boot
            && self.pid == other.pid
            && self.start == other.start
    }
}

/// Why a scan found no survivor but can't say there is none.
#[cfg(any(feature = "host", feature = "ui"))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScanError {
    /// Every other process was ruled out; these couldn't be, and nothing
    /// short of their exit or a person's decision will change that.
    Unreadable(Vec<UnreadableProcess>),
    /// The scan couldn't finish: a process kept changing as it was read, or
    /// the process list itself couldn't be read.
    Incomplete(String),
}

#[cfg(any(feature = "host", feature = "ui"))]
impl std::fmt::Display for ScanError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unreadable(processes) => {
                let processes = processes
                    .iter()
                    .map(|process| match &process.name {
                        Some(name) => format!("{name} ({})", process.pid),
                        None => format!("process {}", process.pid),
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                write!(
                    formatter,
                    "cannot rule out surviving terminal processes; the environment of {processes} cannot be read"
                )
            }
            Self::Incomplete(detail) => formatter.write_str(detail),
        }
    }
}

/// `Err` means the scan could not rule everything out, not that anything is
/// running. `leave` names unreadable processes a person chose to leave
/// running; they are passed over, never signaled.
#[cfg(any(feature = "host", feature = "ui"))]
pub fn surviving_process(
    session: &TerminalSession,
    owner: u32,
    proc_root: &Path,
    leave: &[UnreadableProcess],
) -> Result<Option<SurvivingProcess>, ScanError> {
    scan_with(
        SurvivorEvidence::new(session),
        session,
        owner,
        proc_root,
        leave,
    )
}

/// [`surviving_process`] for a Close, which starts nothing: a process running
/// this terminal's conversation whose environment names one of `hosted`, the
/// terminals the daemon lists, belongs to that terminal, which the daemon
/// still hosts, so it doesn't keep this pane. It is still a second writer, so
/// Retry, which would start one, asks [`surviving_process`] and still
/// refuses. A writer opened from this pane in a multiplexer another terminal
/// started names that terminal too; closing this pane leaves it running
/// there. An exact native provider the daemon still owns has the same effect
/// when the provider runs outside the daemon's process tree.
#[cfg(any(feature = "host", feature = "ui"))]
pub fn surviving_process_of_terminal(
    session: &TerminalSession,
    hosted: impl IntoIterator<Item = crate::model::TerminalId>,
    hosted_native: Option<&dyn Fn(u32, u64) -> bool>,
    owner: u32,
    proc_root: &Path,
    leave: &[UnreadableProcess],
) -> Result<Option<SurvivingProcess>, ScanError> {
    let evidence = SurvivorEvidence {
        hosted_elsewhere: hosted
            .into_iter()
            .filter(|id| *id != session.id)
            .map(|id| format!("CAGENTS_TERMINAL_ID={id}").into_bytes())
            .collect(),
        hosted_native,
        ..SurvivorEvidence::new(session)
    };
    scan_with(evidence, session, owner, proc_root, leave)
}

#[cfg(any(feature = "host", feature = "ui"))]
fn scan_with(
    evidence: SurvivorEvidence<'_>,
    session: &TerminalSession,
    owner: u32,
    proc_root: &Path,
    leave: &[UnreadableProcess],
) -> Result<Option<SurvivingProcess>, ScanError> {
    // Only the real process table goes with this instance's records.
    let real = proc_root == Path::new("/proc");
    #[cfg(target_os = "macos")]
    if real {
        return surviving_darwin::scan(evidence, session, owner, leave);
    }
    scan_for_survivor(
        evidence,
        session,
        owner,
        proc_root,
        leave,
        || {
            real.then(|| crate::lineage_birth::instance_birth(session))
                .flatten()
        },
        real.then(crate::lineage_birth::cgroup_namespace).flatten(),
    )
}

#[cfg(any(feature = "host", feature = "ui"))]
struct SurvivorEvidence<'a> {
    exact_identity: Option<(crate::agent::Provider, uuid::Uuid)>,
    markers: [String; 2],
    /// The marker of each other terminal the daemon hosts, whose conversation
    /// writers are that terminal's rather than this one's survivors. Only a
    /// Close fills it.
    hosted_elsewhere: Vec<Vec<u8>>,
    hosted_native: Option<&'a dyn Fn(u32, u64) -> bool>,
}

#[cfg(any(feature = "host", feature = "ui"))]
impl SurvivorEvidence<'_> {
    fn new(session: &TerminalSession) -> Self {
        Self {
            exact_identity: session
                .agent_resume_recipe()
                .as_ref()
                .and_then(exact_conversation),
            markers: [
                format!("CAGENTS_TERMINAL_ID={}", session.id),
                format!(
                    "CAGENTS_RECOVERY_ORIGIN={}",
                    session.recovery_origin.unwrap_or(session.id)
                ),
            ],
            hosted_elsewhere: Vec::new(),
            hosted_native: None,
        }
    }

    fn hosted_native_process(&self, pid: u32, start: u64) -> bool {
        self.hosted_native.is_some_and(|hosted| hosted(pid, start))
    }

    /// Whether a conversation writer with this environment was started in
    /// another terminal the daemon still hosts, and so is that terminal's: it
    /// names that terminal and carries none of this one's lineage. A
    /// replacement of this terminal carries its recovery origin, so it is
    /// never another's.
    fn launched_in_another_terminal<'a>(
        &self,
        entries: impl Iterator<Item = &'a [u8]> + Clone,
    ) -> bool {
        !self.hosted_elsewhere.is_empty()
            && !self.carries_marker(entries.clone())
            && entries.into_iter().any(|entry| {
                self.hosted_elsewhere
                    .iter()
                    .any(|marker| entry == marker.as_slice())
            })
    }

    /// Check the observed image and its own selector before treating an
    /// external process as the conversation's provider.
    fn owns_conversation<'a>(
        &self,
        executable: &Path,
        mut arguments: impl Iterator<Item = &'a [u8]>,
    ) -> bool {
        self.exact_identity.is_some_and(|(provider, _)| {
            provider_running(executable, &mut arguments) == Some(provider)
                && self.has_conversation_selector(arguments)
        })
    }

    fn may_own_conversation<'a>(
        &self,
        mut arguments: impl Iterator<Item = &'a [u8]> + Clone,
    ) -> bool {
        use crate::agent::Provider;

        let Some((provider, _)) = self.exact_identity else {
            return false;
        };
        arguments.next();
        self.has_conversation_selector(arguments.clone())
            || (provider == Provider::Codex
                && arguments
                    .next()
                    .and_then(|script| std::str::from_utf8(script).ok())
                    .and_then(|script| Provider::from_script(Path::new(script)))
                    == Some(provider)
                && self.has_conversation_selector(arguments))
    }

    fn has_conversation_selector<'a>(&self, arguments: impl Iterator<Item = &'a [u8]>) -> bool {
        self.exact_identity
            .is_some_and(|(provider, id)| selects_conversation(provider, id, arguments))
    }

    fn carries_marker<'a>(&self, mut entries: impl Iterator<Item = &'a [u8]>) -> bool {
        entries.any(|entry| self.markers.iter().any(|marker| entry == marker.as_bytes()))
    }
}

/// Whether `arguments`, those `provider` itself was given, open conversation
/// `id`.
#[cfg(any(feature = "host", feature = "ui"))]
fn selects_conversation<'a>(
    provider: crate::agent::Provider,
    id: uuid::Uuid,
    arguments: impl Iterator<Item = &'a [u8]>,
) -> bool {
    use crate::agent::Provider;

    if provider == Provider::Codex {
        return codex_resume_matches(arguments, id);
    }
    let mut arguments = arguments.peekable();
    while let Some(argument) = arguments.next() {
        let Ok(argument) = std::str::from_utf8(argument) else {
            continue;
        };
        if argument == "--" {
            break;
        }
        let (flag, inline) = argument
            .split_once('=')
            .map_or((argument, None), |(flag, value)| (flag, Some(value)));
        if provider.is_value_option(flag) || provider.is_cwd_option(flag) {
            if inline.is_none() {
                arguments.next_if(|value| *value != b"--");
            }
            continue;
        }
        let omp_file = provider == Provider::Omp && flag == "--session";
        if provider.is_identity_option(flag) || omp_file {
            let value = inline.or_else(|| {
                arguments
                    .next_if(|value| !value.starts_with(b"-"))
                    .and_then(|value| std::str::from_utf8(value).ok())
            });
            if value.is_some_and(|value| {
                uuid::Uuid::parse_str(value).ok() == Some(id)
                    || (omp_file
                        && provider
                            .session_file_id(Path::new(value))
                            .and_then(|locator| uuid::Uuid::parse_str(&locator).ok())
                            == Some(id))
            }) {
                return true;
            }
        }
    }
    false
}

/// Whether a process of `executable` with `arguments`, its own name first, runs
/// `provider`.
#[cfg(feature = "host")]
pub(crate) fn runs_provider(
    provider: crate::agent::Provider,
    executable: &Path,
    arguments: &[&[u8]],
) -> bool {
    provider_running(executable, &mut arguments.iter().copied()) == Some(provider)
}

/// Whether an interpreter runs what calls itself `provider` in place of the
/// arguments it was given; see [`left_running::titled_agent`].
#[cfg(feature = "host")]
pub(crate) fn titled_provider(
    provider: crate::agent::Provider,
    executable: &Path,
    arguments: &[&[u8]],
) -> bool {
    left_running::titled_agent(executable, arguments.first().copied())
        .and_then(crate::agent::Provider::from_program)
        == Some(provider)
}

/// Whether `arguments`, a process's own name first, open conversation `id` of
/// `provider`, run by itself or by an interpreter whose own arguments come first.
#[cfg(feature = "host")]
pub(crate) fn opens_conversation(
    provider: crate::agent::Provider,
    id: uuid::Uuid,
    arguments: &[&[u8]],
) -> bool {
    (1..=3).any(|own| {
        arguments
            .get(own..)
            .is_some_and(|arguments| selects_conversation(provider, id, arguments.iter().copied()))
    })
}

/// The provider whose program a process runs, judged by the image the kernel
/// names. Leaves `arguments` at those the program itself was given.
fn provider_running<'a>(
    executable: &Path,
    arguments: &mut impl Iterator<Item = &'a [u8]>,
) -> Option<crate::agent::Provider> {
    use crate::agent::Provider;

    let name = executable.file_name()?.to_str()?;
    let name = name.strip_suffix(" (deleted)").unwrap_or(name);
    let name = name_before_update(name);
    arguments.next(); // argv[0] is supplied by the caller, not the kernel.
    match name {
        name if Provider::is_interpreter(name) => match (name, arguments.next()) {
            ("bun", Some(b"run")) => arguments
                .next()
                .filter(|script| is_omp_package_cli(script))
                .map(|_| Provider::Omp),
            ("bun", Some(script)) if is_omp_package_cli(script) => Some(Provider::Omp),
            (_, script) => script
                .and_then(|script| std::str::from_utf8(script).ok())
                .and_then(|script| Provider::from_script(Path::new(script))),
        },
        "codex-aarch64-apple-darwin"
        | "codex-x86_64-apple-darwin"
        | "codex-aarch64-unknown-linux-musl"
        | "codex-x86_64-unknown-linux-musl" => Some(Provider::Codex),
        // Meta's launcher, a script, execs this and is gone.
        name if name.starts_with("muse-bin-") => Some(Provider::Muse),
        // A Python package installs its programs as scripts.
        name if is_python(name) => arguments
            .next()
            .and_then(|script| std::str::from_utf8(script).ok())
            .and_then(|script| Path::new(script).file_name()?.to_str())
            .and_then(Provider::from_acp_program),
        ".claude-wrapped" if is_nix_wrapped_image(executable, "claude-code-") => {
            Some(Provider::Claude)
        }
        ".omp-wrapped" if is_nix_wrapped_image(executable, "omp-") => Some(Provider::Omp),
        name if executable
            .parent()
            .is_some_and(|directory| directory.ends_with("claude/versions"))
            && name
                .bytes()
                .next()
                .is_some_and(|byte| byte.is_ascii_digit()) =>
        {
            Some(Provider::Claude)
        }
        name => Provider::from_executable(&executable.with_file_name(name))
            .or_else(|| Provider::from_acp_program(name)),
    }
}

/// `python`, `python3` or `python3.13`.
fn is_python(name: &str) -> bool {
    name.strip_prefix("python").is_some_and(|version| {
        version
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'.')
    })
}

/// What a program was called before its own update moved it aside, which it goes
/// on running as: `agy` for `agy.1796805072752607272.old`, `omp` for
/// `omp.<process>.<id>.bak`.
fn name_before_update(name: &str) -> &str {
    if name.ends_with(".old") || name.ends_with(".bak") {
        name.split_once('.').map_or(name, |(program, _)| program)
    } else {
        name
    }
}

/// The published npm package gives Bun this script via its `omp` bin entry.
fn is_omp_package_cli(script: &[u8]) -> bool {
    use std::os::unix::ffi::OsStrExt;

    Path::new(std::ffi::OsStr::from_bytes(script))
        .ends_with("node_modules/@oh-my-pi/pi-coding-agent/dist/cli.js")
}

/// Nix's wrapProgram execs the hidden binary while preserving the wrapper's argv[0].
fn is_nix_wrapped_image(executable: &Path, package_prefix: &str) -> bool {
    let Some(bin) = executable.parent() else {
        return false;
    };
    let Some(output) = bin.parent() else {
        return false;
    };
    bin.ends_with("bin")
        && output.parent() == Some(Path::new("/nix/store"))
        && output
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.split_once('-'))
            .is_some_and(|(hash, package)| {
                hash.len() == 32
                    && hash
                        .bytes()
                        .all(|byte| b"0123456789abcdfghijklmnpqrsvwxyz".contains(&byte))
                    && package
                        .strip_prefix(package_prefix)
                        .is_some_and(|version| version.starts_with(|c: char| c.is_ascii_digit()))
            })
}

#[cfg(any(feature = "host", feature = "ui"))]
fn codex_resume_matches<'a>(arguments: impl Iterator<Item = &'a [u8]>, id: uuid::Uuid) -> bool {
    use crate::agent::Provider::Codex;

    let is_option = |argument: &[u8]| argument.len() > 1 && argument.starts_with(b"-");
    let matches_id = |argument: &[u8]| {
        std::str::from_utf8(argument)
            .ok()
            .and_then(|value| uuid::Uuid::parse_str(value).ok())
            == Some(id)
    };
    let mut arguments = arguments.peekable();
    let mut exec = false;
    let mut resuming = false;
    let mut matched_id = false;
    while let Some(argument) = arguments.next() {
        if argument == b"--" {
            // Clap treats tokens after the separator as positionals. They
            // cannot introduce a subcommand or change how resume selects it.
            return resuming && (matched_id || arguments.next().is_some_and(matches_id));
        }
        if is_option(argument) {
            let flag = argument
                .split(|byte| *byte == b'=')
                .next()
                .unwrap_or(argument);
            if let Ok(flag) = std::str::from_utf8(flag) {
                if resuming && Codex.is_latest_selector(flag) {
                    return false;
                }
                // These observed CLI options are distinct from the subset
                // supported in a replayable cagents launch recipe.
                let image = matches!(flag, "--image" | "-i");
                let takes_value = Codex.is_value_option(flag)
                    || Codex.is_cwd_option(flag)
                    || image
                    || matches!(flag, "--local-provider" | "--enable" | "--disable")
                    || (exec
                        && matches!(
                            flag,
                            "--output-schema"
                                | "--output-last-message"
                                | "-o"
                                | "--color"
                                | "--thread-source"
                                | "--cyber-access-program"
                        ));
                if takes_value && !argument.contains(&b'=') {
                    arguments.next_if(|value| !is_option(value));
                    // Only exec's resume subcommand uses a single image operand.
                    if image && !(exec && resuming) {
                        while arguments.next_if(|value| !is_option(value)).is_some() {}
                    }
                }
            }
            continue;
        }
        if resuming {
            if !matched_id {
                if !matches_id(argument) {
                    return false;
                }
                matched_id = true;
            }
        } else if argument == Codex.resume_flag().as_bytes() {
            resuming = true;
        } else if !exec && matches!(argument, b"exec" | b"e") {
            exec = true;
        } else {
            return false;
        }
    }
    matched_id
}

/// A process shows no arguments for a moment while it execs or exits, which on a
/// machine that's building happens often enough that one read alone would turn
/// people away. Only the read that failed is repeated: repeating the whole scan
/// let several processes that keep re-execing each fail a different attempt.
/// A process that stays unreadable still fails: unknown is not absent.
pub(crate) fn settle<T, E>(mut read: impl FnMut() -> Result<T, E>) -> Result<T, E> {
    const ATTEMPTS: usize = 4;
    const WAIT: std::time::Duration = if cfg!(any(test, feature = "test-support")) {
        std::time::Duration::from_millis(1)
    } else {
        std::time::Duration::from_millis(100)
    };
    for _ in 1..ATTEMPTS {
        match read() {
            Err(_) => std::thread::sleep(WAIT),
            finished => return finished,
        }
    }
    read()
}

/// This user's processes, as one read of the process list saw them.
#[cfg(any(feature = "host", feature = "ui", target_os = "linux"))]
#[derive(Default)]
struct ProcessTable {
    parents: std::collections::HashMap<u32, u32>,
    sessions: std::collections::HashMap<u32, u32>,
    starts: std::collections::HashMap<u32, u64>,
}

/// The fields of `/proc/<pid>/stat` after the parenthesized name.
#[cfg(any(feature = "host", feature = "ui", target_os = "linux"))]
fn stat_fields(stat: &[u8]) -> Option<Vec<&str>> {
    crate::process::stat::process_stat_fields(stat).map(Iterator::collect)
}

/// Indices into [`stat_fields`]: the stat field number less three.
#[cfg(any(feature = "host", feature = "ui", target_os = "linux"))]
mod stat_field {
    pub(super) const STATE: usize = 0;
    pub(super) const PARENT: usize = 1;
    pub(super) const SESSION: usize = 3;
    pub(super) const START: usize = 19;
}

#[cfg(any(feature = "host", feature = "ui", target_os = "linux"))]
impl ProcessTable {
    fn read(proc_root: &Path) -> Result<Self, String> {
        let mut table = Self::default();
        for entry in fs::read_dir(proc_root).map_err(process_error)? {
            let entry = entry.map_err(process_error)?;
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<u32>().ok())
            else {
                continue;
            };
            let metadata = match entry.metadata() {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(process_error(error)),
            };
            if metadata.uid() != crate::daemon::current_uid() {
                continue;
            }
            let stat = match fs::read(entry.path().join("stat")) {
                Ok(stat) => stat,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(process_error(error)),
            };
            let fields = stat_fields(&stat).ok_or("cannot inspect process ancestry")?;
            let state = *fields
                .get(stat_field::STATE)
                .ok_or("cannot inspect process state")?;
            let parent = fields
                .get(stat_field::PARENT)
                .and_then(|value| value.parse::<u32>().ok())
                .ok_or("cannot inspect process parent")?;
            if state != "Z" && state != "X" {
                table.parents.insert(pid, parent);
                let session = fields
                    .get(stat_field::SESSION)
                    .and_then(|value| value.parse::<u32>().ok());
                let start = fields
                    .get(stat_field::START)
                    .and_then(|value| value.parse::<u64>().ok());
                if let Some(session) = session {
                    table.sessions.insert(pid, session);
                }
                if let Some(start) = start {
                    table.starts.insert(pid, start);
                }
            }
        }
        Ok(table)
    }
}

/// What one process's evidence says about the terminal.
#[cfg(any(feature = "host", feature = "ui"))]
enum Inspected {
    Unrelated,
    Survivor(SurvivingProcess),
    Unreadable {
        process: UnreadableProcess,
        /// Local to this scan. A leave-running decision needs process identity
        /// only, so the device protocol does not carry the audit session.
        audit_session: Option<u32>,
    },
}

#[cfg(any(feature = "host", feature = "ui"))]
fn scan_for_survivor(
    evidence: SurvivorEvidence<'_>,
    session: &TerminalSession,
    owner: u32,
    proc_root: &Path,
    leave: &[UnreadableProcess],
    lineage: impl FnOnce() -> Option<LineageBirth>,
    namespace: Option<String>,
) -> Result<Option<SurvivingProcess>, ScanError> {
    let table = settle(|| ProcessTable::read(proc_root)).map_err(ScanError::Incomplete)?;
    let boot = crate::daemon::read_boot_id()
        .map_err(|error| ScanError::Incomplete(process_error(error)))?;
    let scan = Scan::new(evidence, session, proc_root, &table, boot);
    let mut incomplete = None;
    let mut unreadable = Vec::new();
    let mut pids: Vec<_> = table.parents.keys().copied().collect();
    pids.sort_unstable();
    for pid in pids {
        if pid == std::process::id() || belongs_to_owner(pid, owner, &table.parents) {
            continue;
        }
        // A survivor anywhere is the answer even when another process
        // couldn't be read, so the scan goes on past an unknown.
        match settle(|| scan.inspect(pid)) {
            Ok(Inspected::Unrelated) => {}
            Ok(Inspected::Survivor(survivor)) => return Ok(Some(survivor)),
            Ok(Inspected::Unreadable {
                process,
                audit_session,
            }) => {
                if !leave.iter().any(|left| left.same_process(&process)) {
                    unreadable.push((process, audit_session));
                }
            }
            Err(error) => {
                incomplete.get_or_insert(error);
            }
        }
    }
    if let Some(error) = incomplete {
        return Err(ScanError::Incomplete(error));
    }
    // Read after the processes, so it covers every launch that could have
    // started one of them.
    if !unreadable.is_empty()
        && let Some(birth) = lineage()
    {
        unreadable.retain(|(process, audit_session)| {
            !process.outside_lineage(&birth, namespace.as_deref(), *audit_session)
        });
    }
    if unreadable.is_empty() {
        Ok(None)
    } else {
        Err(ScanError::Unreadable(
            unreadable.into_iter().map(|(process, _)| process).collect(),
        ))
    }
}

/// The evidence one scan compares every process against.
#[cfg(any(feature = "host", feature = "ui"))]
struct Scan<'a> {
    session: &'a TerminalSession,
    proc_root: &'a Path,
    table: &'a ProcessTable,
    boot: BootId,
    #[cfg(target_os = "linux")]
    manager: Option<UserManagerSession>,
    evidence: SurvivorEvidence<'a>,
    unit: Option<&'a str>,
}

#[cfg(any(feature = "host", feature = "ui"))]
impl<'a> Scan<'a> {
    fn new(
        evidence: SurvivorEvidence<'a>,
        session: &'a TerminalSession,
        proc_root: &'a Path,
        table: &'a ProcessTable,
        boot: BootId,
    ) -> Self {
        Self {
            session,
            proc_root,
            table,
            boot,
            #[cfg(target_os = "linux")]
            manager: UserManagerSession::connect(),
            evidence,
            unit: systemd_unit(&session.launch),
        }
    }

    /// Whether `pid` belongs to the systemd user manager's own session.
    #[cfg(target_os = "linux")]
    fn in_user_manager(&self, pid: u32) -> bool {
        self.manager
            .as_ref()
            .is_some_and(|manager| manager.contains(pid))
    }

    /// Darwin runs no systemd user manager; launchd's sessions are not one.
    #[cfg(target_os = "macos")]
    fn in_user_manager(&self, _pid: u32) -> bool {
        false
    }

    fn carries_marker(&self, environment: &[u8]) -> bool {
        self.evidence
            .carries_marker(environment.split(|byte| *byte == 0))
    }

    /// [`SurvivorEvidence::launched_in_another_terminal`], read from the
    /// process's environment. One that can't be read stays this terminal's.
    fn launched_in_another_terminal(&self, path: &Path) -> bool {
        !self.evidence.hosted_elsewhere.is_empty()
            && fs::read(path.join("environ")).is_ok_and(|environment| {
                self.evidence
                    .launched_in_another_terminal(environment.split(|byte| *byte == 0))
            })
    }

    /// A current daemon can own an adopted native provider outside its own
    /// process tree. Check the same kernel lifetime before discounting only
    /// its conversation match. The terminal's marker and unit still count.
    fn hosted_native_process(&self, pid: u32, path: &Path) -> bool {
        let Some(start) = self.table.starts.get(&pid).copied() else {
            return false;
        };
        self.evidence.hosted_native_process(pid, start)
            && fs::read(path.join("stat")).is_ok_and(|stat| {
                stat_fields(&stat)
                    .and_then(|fields| fields.get(stat_field::START)?.parse::<u64>().ok())
                    == Some(start)
            })
    }

    fn inspect(&self, pid: u32) -> Result<Inspected, String> {
        let session = self.session;
        let path = self.proc_root.join(pid.to_string());
        let argv = match fs::read(path.join("cmdline")) {
            Ok(argv) => argv,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Inspected::Unrelated);
            }
            Err(error) => return Err(process_error(error)),
        };
        // exec can temporarily expose an empty proc file before publishing the
        // new arguments/environment. Absence of evidence cannot permit replay.
        if argv.is_empty() {
            // A PID-namespace init can remain sleeping inside do_exit while
            // waiting for its children, after losing its address space and
            // proc invocation. PF_EXITING is kernel-owned and irreversible:
            // a single-thread process cannot return to userspace or write the
            // conversation. An exiting leader can still have live threads.
            // Keep its ancestry above; descendants are inspected separately.
            let stat = match fs::read(path.join("stat")) {
                Ok(stat) => stat,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    return Ok(Inspected::Unrelated);
                }
                Err(error) => return Err(process_error(error)),
            };
            if stat_fields(&stat).is_some_and(|fields| {
                fields.get(17) == Some(&"1")
                    && fields
                        .get(19)
                        .and_then(|start| start.parse::<u64>().ok())
                        .is_some_and(|start| self.table.starts.get(&pid) == Some(&start))
                    && fields
                        .get(6)
                        .and_then(|flags| flags.parse::<u64>().ok())
                        .is_some_and(|flags| flags & 0x4 != 0)
            }) {
                return Ok(Inspected::Unrelated);
            }
            return Err(format!("cannot inspect process invocation ({pid})"));
        }
        let arguments = argv.split(|byte| *byte == 0);
        // Only selector candidates need an image lookup. Keep lookup failure
        // separate so a known unit or lineage marker can still prove ownership.
        let executable_error = if self.evidence.may_own_conversation(arguments.clone()) {
            match fs::read_link(path.join("exe")) {
                Ok(executable)
                    if self.evidence.owns_conversation(&executable, arguments)
                        && !self.launched_in_another_terminal(&path)
                        && !self.hosted_native_process(pid, &path) =>
                {
                    return Ok(Inspected::Survivor(survivor(
                        &path,
                        pid,
                        SurvivorLink::Conversation,
                        format!(
                            "agent session still has a live process ({pid}); automatic recovery would duplicate its writer"
                        ),
                    )));
                }
                Ok(_) => None,
                Err(error) => Some(error),
            }
        } else {
            None
        };
        if let Some(unit) = self.unit {
            let cgroup = match fs::read_to_string(path.join("cgroup")) {
                Ok(cgroup) => cgroup,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    return Ok(Inspected::Unrelated);
                }
                Err(error) => return Err(process_error(error)),
            };
            if in_systemd_unit(&cgroup, unit) && !detached_browser_helper(&path) {
                let marked = fs::read(path.join("environ"))
                    .is_ok_and(|environment| self.carries_marker(&environment));
                return Ok(Inspected::Survivor(survivor(
                    &path,
                    pid,
                    if marked {
                        SurvivorLink::Lineage
                    } else {
                        SurvivorLink::Unit(unit.to_owned())
                    },
                    if marked {
                        format!(
                            "terminal {} still has a live process ({pid}); preserving it",
                            session.id
                        )
                    } else {
                        format!(
                            "terminal {} may still have a live process ({pid}) in {unit}, the systemd unit it was launched in; preserving it",
                            session.id
                        )
                    },
                )));
            }
        }
        let environment = match fs::read(path.join("environ")) {
            Ok(environment) => environment,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // A leader may have exited while its threads still own the
                // conversation. A vanished process entry is stronger evidence.
                if let Some(error) = executable_error
                    && !path.join("stat").try_exists().is_ok_and(|exists| !exists)
                {
                    return Err(process_error(error));
                }
                return Ok(Inspected::Unrelated);
            }
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                if let Some(error) = executable_error {
                    return Err(process_error(error));
                }
                return self.inspect_unreadable(pid, &path);
            }
            Err(error) => return Err(process_error(error)),
        };
        if environment.is_empty() {
            // Sandboxes can intentionally launch with no environment. Only an
            // initialized zero-length range proves this is not an exec-time gap.
            let stat = match fs::read(path.join("stat")) {
                Ok(stat) => stat,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    return Ok(Inspected::Unrelated);
                }
                Err(error) => return Err(process_error(error)),
            };
            let published_empty = stat_fields(&stat).is_some_and(|fields| {
                // Fields after comm begin at 3; env_start/env_end are 50/51.
                let mut fields = fields.into_iter().skip(47);
                let start = fields.next().and_then(|value| value.parse::<u64>().ok());
                let end = fields.next().and_then(|value| value.parse::<u64>().ok());
                matches!((start, end), (Some(start), Some(end)) if start != 0 && start == end)
            });
            if !published_empty {
                return Err(format!("cannot inspect process environment ({pid})"));
            }
        }
        if self.carries_marker(&environment) && !detached_browser_helper(&path) {
            return Ok(Inspected::Survivor(survivor(
                &path,
                pid,
                SurvivorLink::Lineage,
                format!(
                    "terminal {} still has a live process ({pid}); preserving it",
                    session.id
                ),
            )));
        }
        if let Some(error) = executable_error {
            return Err(process_error(error));
        }
        // Terminal branding and another terminal's marker can be inherited by
        // detached browsers and services. Neither proves ownership of this
        // session. Recovery lineage and exact agent identities do.
        Ok(Inspected::Unrelated)
    }

    fn inspect_unreadable(&self, pid: u32, path: &Path) -> Result<Inspected, String> {
        let start = self.table.starts.get(&pid).copied();
        let mut observation = if start.is_some()
            && (self.in_user_manager(pid) || self.in_unmarked_session(pid))
        {
            Inspected::Unrelated
        } else {
            let name = process_name(path);
            let audit_session = start
                .and_then(|start| self.ssh_login_audit_session(pid, path, name.as_deref(), start));
            Inspected::Unreadable {
                process: UnreadableProcess {
                    pid,
                    start,
                    boot: self.boot.clone(),
                    name,
                    cgroup: start.and_then(|_| {
                        let listing = fs::read_to_string(path.join("cgroup")).ok()?;
                        crate::lineage_birth::unified_cgroup(&listing).map(str::to_owned)
                    }),
                },
                audit_session,
            }
        };
        // Check after reading the sessions and cgroup. If the PID was recycled
        // since the table snapshot, neither old consent nor those exclusions
        // can establish that this process is unrelated.
        let stat = match fs::read(path.join("stat")) {
            Ok(stat) => stat,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Inspected::Unrelated);
            }
            Err(error) => return Err(process_error(error)),
        };
        let Some(fields) = stat_fields(&stat) else {
            return Err(format!("cannot inspect process identity ({pid})"));
        };
        let observed_start = fields
            .get(stat_field::START)
            .and_then(|value| value.parse::<u64>().ok());
        if observed_start != start {
            return Err(format!("process identity changed during recovery ({pid})"));
        }
        if let Inspected::Unreadable { audit_session, .. } = &mut observation
            && audit_session.is_some()
        {
            for (field, snapshot) in [
                (stat_field::PARENT, self.table.parents.get(&pid)),
                (stat_field::SESSION, self.table.sessions.get(&pid)),
            ] {
                if fields
                    .get(field)
                    .and_then(|value| value.parse::<u32>().ok())
                    != snapshot.copied()
                {
                    *audit_session = None;
                }
            }
        }
        Ok(observation)
    }

    /// OpenSSH's post-authentication worker is a direct child in the root
    /// monitor's POSIX and audit sessions. Login commands start their own
    /// POSIX session, so a name alone cannot exempt work run through SSH.
    fn ssh_login_audit_session(
        &self,
        pid: u32,
        path: &Path,
        name: Option<&str>,
        start: u64,
    ) -> Option<u32> {
        use crate::lineage_birth::audit_session;

        let ssh = |name: Option<&str>| matches!(name, Some("sshd" | "sshd-session"));
        if !ssh(name) || crate::daemon::current_uid() == 0 {
            return None;
        }
        let parent = *self.table.parents.get(&pid)?;
        if parent <= 1 || parent == pid || self.table.sessions.get(&pid) != Some(&parent) {
            return None;
        }
        let monitor = self.proc_root.join(parent.to_string());
        let monitor_start = || {
            let stat = fs::read(monitor.join("stat")).ok()?;
            let fields = stat_fields(&stat)?;
            let live = !matches!(*fields.get(stat_field::STATE)?, "Z" | "X");
            let session = fields.get(stat_field::SESSION)?.parse::<u32>().ok()?;
            (live && parent == session).then_some(())?;
            fields.get(stat_field::START)?.parse::<u64>().ok()
        };
        let before = monitor_start()?;
        if before > start || !ssh(process_name(&monitor).as_deref()) {
            return None;
        }
        // The process directory's owner can be root for an undumpable
        // process. The kernel's real, effective, saved and filesystem UIDs
        // must all identify a root monitor.
        let status = crate::process::stat::read_lossy(monitor.join("status")).ok()?;
        let uids = status.lines().find_map(|line| line.strip_prefix("Uid:"))?;
        if !uids.split_whitespace().eq(["0"; 4]) {
            return None;
        }
        let session = audit_session(path)?;
        (audit_session(&monitor) == Some(session) && monitor_start() == Some(before))
            .then_some(session)
    }

    /// Whether `pid` sits in another process's POSIX session whose leader is
    /// readable and unmarked, which rules it out as well as reading its own
    /// environment would. A session is joined only by forking inside it, and a
    /// terminal's shell starts a new one with `setsid`, so nothing the terminal
    /// started can be in a session it didn't create. Any member of a session
    /// the terminal's lineage created descends from that session's leader,
    /// which would then be the terminal's own. A leader can't leave its
    /// session, and Linux doesn't reuse a PID that still names a session with a
    /// live member, so a live process at the session's PID is its leader. The
    /// start times confirm the order in case every member left between reads.
    fn in_unmarked_session(&self, pid: u32) -> bool {
        let Some(&leader) = self.table.sessions.get(&pid) else {
            return false;
        };
        if leader == pid || leader == 0 {
            return false;
        }
        let path = self.proc_root.join(leader.to_string());
        let Ok(stat) = fs::read(path.join("stat")) else {
            return false;
        };
        let Some(fields) = stat_fields(&stat) else {
            return false;
        };
        let field = |index: usize| {
            fields
                .get(index)
                .and_then(|value| value.parse::<u64>().ok())
        };
        let alive = fields
            .get(stat_field::STATE)
            .is_some_and(|state| *state != "Z" && *state != "X");
        let leads = field(stat_field::SESSION) == Some(u64::from(leader));
        let earlier = matches!(
            (field(stat_field::START), self.table.starts.get(&pid)),
            (Some(leader), Some(&member)) if leader <= member
        );
        if !alive || !leads || !earlier {
            return false;
        }
        // An empty read can be a moment of exec, so it rules nothing out.
        fs::read(path.join("environ"))
            .is_ok_and(|environment| !environment.is_empty() && !self.carries_marker(&environment))
    }
}

#[cfg(any(feature = "host", feature = "ui", target_os = "linux"))]
fn process_name(process: &Path) -> Option<String> {
    crate::process::stat::read_lossy(process.join("comm"))
        .ok()
        .map(|name| name.trim_end().to_owned())
        .filter(|name| !name.is_empty())
}

#[cfg(any(feature = "host", feature = "ui"))]
fn survivor(process: &Path, pid: u32, link: SurvivorLink, reason: String) -> SurvivingProcess {
    SurvivingProcess {
        pid,
        name: process_name(process),
        link,
        reason,
    }
}

/// The unit a `systemd-run` launch names for itself. Its cgroup still finds a
/// process that cleared the inherited markers. A spelling this misses (a bundled
/// `-qu`, an abbreviated `--un=`, a wrapper before `systemd-run`) leaves only the
/// marker check. Arguments after the command can look like this option too. Both
/// outcomes can only change whether a refusal happens on top of the marker check,
/// never remove a check.
#[cfg(any(feature = "host", feature = "ui"))]
fn systemd_unit(launch: &LaunchRecipe) -> Option<&str> {
    if Path::new(&launch.program).file_name()? != "systemd-run" {
        return None;
    }
    let mut arguments = launch
        .arguments
        .iter()
        .map(String::as_str)
        .take_while(|argument| *argument != "--");
    while let Some(argument) = arguments.next() {
        if let Some(unit) = argument.strip_prefix("--unit=").or_else(|| {
            argument
                .strip_prefix("-u")
                .filter(|attached| !attached.is_empty())
        }) {
            return Some(unit);
        }
        if argument == "--unit" || argument == "-u" {
            return arguments.next();
        }
    }
    None
}

#[cfg(any(feature = "host", feature = "ui"))]
fn in_systemd_unit(cgroup: &str, unit: &str) -> bool {
    let stem = unit
        .strip_suffix(".scope")
        .or_else(|| unit.strip_suffix(".service"))
        .unwrap_or(unit);
    cgroup
        .lines()
        .filter_map(|line| line.strip_prefix("0::"))
        .flat_map(|path| path.split('/'))
        .any(|part| {
            part.strip_suffix(".scope")
                .or_else(|| part.strip_suffix(".service"))
                == Some(stem)
        })
}

/// Browser tooling starts long-lived services which inherit the launching
/// terminal's environment. Those markers alone do not make a detached browser
/// service a surviving terminal. Keep this exception positive and narrow:
/// arbitrary detached commands (including agents) can still own a conversation.
/// The exact conversation check above always takes precedence.
#[cfg(any(feature = "host", feature = "ui"))]
fn detached_browser_helper(process: &Path) -> bool {
    use std::os::unix::fs::FileTypeExt;

    let Ok(executable) = fs::read_link(process.join("exe")) else {
        return false;
    };
    let Some(name) = executable.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    if !matches!(
        name.strip_suffix(" (deleted)").unwrap_or(name),
        "agent-browser-linux-x64"
            | "agent-browser-linux-arm64"
            | "agent-browser-linux-musl-x64"
            | "agent-browser-linux-musl-arm64"
            | "chrome_crashpad_handler"
    ) {
        return false;
    }
    let Ok(stat) = fs::read(process.join("stat")) else {
        return false;
    };
    let detached = stat_fields(&stat).is_some_and(|fields| {
        // Fields after comm start at 3; tty_nr is field 7.
        fields.get(4) == Some(&"0")
    });
    if !detached {
        return false;
    }
    let Ok(null) = fs::metadata("/dev/null") else {
        return false;
    };
    let is_null = |metadata: &fs::Metadata| {
        metadata.file_type().is_char_device() && metadata.rdev() == null.rdev()
    };
    // Crashpad can keep a diagnostic pipe on stderr after double-forking.
    // Require null input/output and reject any retained terminal descriptor,
    // including descriptors beyond stdio. Unreadable evidence still blocks.
    for fd in ["0", "1"] {
        if !fs::metadata(process.join("fd").join(fd)).is_ok_and(|metadata| is_null(&metadata)) {
            return false;
        }
    }
    let Ok(descriptors) = fs::read_dir(process.join("fd")) else {
        return false;
    };
    descriptors.into_iter().all(|entry| {
        entry.is_ok_and(|entry| {
            fs::metadata(entry.path())
                .is_ok_and(|metadata| !metadata.file_type().is_char_device() || is_null(&metadata))
        })
    })
}

/// The user manager and PAM helper can deny environ reads even to their owner.
/// A hosted PTY always starts a new POSIX session; its descendants cannot join
/// this pre-existing service session. Authenticate it, never trust process names.
#[cfg(all(any(feature = "host", feature = "ui"), target_os = "linux"))]
struct UserManagerSession {
    id: i32,
    process: fs::File,
}

#[cfg(all(any(feature = "host", feature = "ui"), target_os = "linux"))]
impl UserManagerSession {
    fn connect() -> Option<Self> {
        use std::os::{
            fd::{AsRawFd, FromRawFd},
            unix::net::UnixStream,
        };
        let uid = crate::daemon::current_uid();
        let stream = UnixStream::connect(format!("/run/user/{uid}/systemd/private")).ok()?;
        let mut credentials: libc::ucred = unsafe { std::mem::zeroed() };
        let mut length = std::mem::size_of_val(&credentials) as libc::socklen_t;
        // SAFETY: both output buffers are valid for the supplied lengths.
        if unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut credentials as *mut libc::ucred).cast(),
                &mut length,
            )
        } != 0
            || length as usize != std::mem::size_of_val(&credentials)
            || credentials.uid != uid
            || credentials.pid <= 1
        {
            return None;
        }
        let mut descriptor: libc::c_int = -1;
        length = std::mem::size_of_val(&descriptor) as libc::socklen_t;
        // SO_PEERPIDFD binds the descriptor to the actual socket peer, unlike
        // opening a numeric PID after obtaining credentials (a PID reuse race).
        // SAFETY: descriptor/length are valid writable buffers.
        if unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERPIDFD,
                (&mut descriptor as *mut libc::c_int).cast(),
                &mut length,
            )
        } != 0
        {
            return None;
        }
        // SAFETY: successful SO_PEERPIDFD transfers one owned descriptor.
        let process = unsafe { fs::File::from_raw_fd(descriptor) };
        let manager = Self {
            id: credentials.pid,
            process,
        };
        manager.contains(credentials.pid as u32).then_some(manager)
    }

    fn contains(&self, pid: u32) -> bool {
        use std::os::fd::AsRawFd;
        let Ok(pid) = i32::try_from(pid) else {
            return false;
        };
        let mut poll = libc::pollfd {
            fd: self.process.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: getsid takes scalar PIDs; poll borrows one initialized entry.
        // The manager must still be a live session leader after the SID reads.
        unsafe {
            libc::getsid(self.id) == self.id
                && libc::getsid(pid) == self.id
                && libc::poll(&mut poll, 1, 0) == 0
        }
    }
}

pub(crate) fn belongs_to_owner(
    pid: u32,
    owner: u32,
    processes: &std::collections::HashMap<u32, u32>,
) -> bool {
    let mut current = pid;
    for _ in 0..processes.len() {
        if current == owner {
            return true;
        }
        let Some(parent) = processes.get(&current).copied() else {
            break;
        };
        if parent == current {
            break;
        }
        current = parent;
    }
    false
}

pub(crate) fn process_error(error: io::Error) -> String {
    format!("cannot rule out surviving terminal processes; automatic recovery is unsafe: {error}")
}

pub mod handoff {
    use super::*;
    use crate::chat;
    use crate::digest::sha256_hex;
    use crate::fs_safety;
    #[cfg(any(feature = "host", test))]
    use crate::instance::state_claim::BootComputer;
    use crate::terminal_ipc::TerminalSpawnOptions;
    use serde::{Deserialize, Serialize};
    use std::io::{self, Write};
    use std::{ffi::OsStr, path::PathBuf};

    /// Legacy relaunches use 1, carried terminals 2, retained native owners 3,
    /// consent that forbids carried recipe fallback 4, and retained Claude actors 5.
    const VERSION: u16 = 5;
    const VERSIONS: std::ops::RangeInclusive<u16> = 1..=VERSION;
    const MAX_BYTES: u64 = 8 * 1024 * 1024;
    pub const MAX_TERMINALS: usize = 1024;
    pub const MAX_CHATS: usize = crate::native_chat_capacity::MAX_LIMIT as usize;
    pub const MAX_SESSIONS: usize = MAX_TERMINALS + MAX_CHATS;
    const FILE: &str = "daemon-upgrade.json";
    const ABANDONED_FILE: &str = "daemon-upgrade.abandoned.json";
    /// Before the ID of a later archive, or of the update job it came from.
    const ABANDONED_PREFIX: &str = "daemon-upgrade.abandoned.";
    #[cfg(any(feature = "host", test))]
    const LOST_TERMINAL_PREFIX: &str = "daemon-upgrade.lost-terminal.";

    #[cfg(any(target_os = "macos", feature = "host", test))]
    fn canonical_id(id: &str) -> bool {
        uuid::Uuid::parse_str(id).is_ok_and(|parsed| parsed.to_string() == id)
    }

    /// Enforce the durable limit while serializing, before allocating a full
    /// report. Launch environments and recovery lineages are client supplied.
    fn encode_bounded(value: &impl Serialize, overflow: &'static str) -> Result<Vec<u8>, String> {
        struct Bounded {
            bytes: Vec<u8>,
            overflow: &'static str,
        }
        impl Write for Bounded {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                if bytes.len() as u64 > MAX_BYTES - self.bytes.len() as u64 {
                    return Err(io::Error::other(self.overflow));
                }
                self.bytes.extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut output = Bounded {
            bytes: Vec::new(),
            overflow,
        };
        serde_json::to_writer(&mut output, value).map_err(|error| error.to_string())?;
        Ok(output.bytes)
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    pub enum Phase {
        /// Persisted before any irreversible stop. Provider closure is unproven.
        Prepared,
        /// All old writers were confirmed closed and latest identities saved.
        Ready,
        /// At least one new writer may have started. Never replay this blindly.
        Restoring,
    }

    /// A read-only observation of one exact private checkpoint. This grants
    /// no authority to promote, consume, archive or replay the host payload.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) struct CheckpointStatus {
        pub(crate) proof: HostSessionProof,
        pub(crate) phase: Phase,
        pub(crate) digest: String,
        /// It promised that terminals go on running. A daemon refuses to start
        /// without those, and no restart of the computer leaves them.
        pub(crate) promises_terminals: bool,
    }

    impl CheckpointStatus {
        pub(crate) fn is_from_another_boot(&self) -> Result<bool, String> {
            let boot = crate::daemon::read_boot_id().map_err(|error| error.to_string())?;
            Ok(self.proof.boot_id != boot)
        }
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct Terminal {
        pub source: TerminalSession,
        /// Oldest first; each source's safe restart is the next issued launch.
        #[serde(default)]
        pub previous_sources: Vec<TerminalSession>,
        #[serde(default)]
        pub relaunches: Vec<crate::terminal_ipc::UpgradeRelaunch>,
        pub recipe: LaunchRecipe,
        pub options: TerminalSpawnOptions,
    }

    /// A terminal left running under its holder for the next daemon to adopt,
    /// processes, screen and all. Its launch is unchanged, so its lineage
    /// records the carry as a source whose successor launched the same way.
    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct Carried {
        pub source: TerminalSession,
        /// Oldest first, as for [`Terminal`].
        #[serde(default)]
        pub previous_sources: Vec<TerminalSession>,
        #[serde(default)]
        pub relaunches: Vec<crate::terminal_ipc::UpgradeRelaunch>,
        pub options: TerminalSpawnOptions,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct Chat {
        /// Immutable issued launch and former daemon ownership, independent of
        /// any visible-only session identity cached by a client.
        pub source: chat::Session,
        #[serde(default)]
        pub previous_sources: Vec<ChatSource>,
        /// Final provider-confirmed identity and normalized exact restart argv.
        pub launch: chat::Launch,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct ChatSource {
        pub source: chat::Session,
        /// Provider-confirmed continuation. Durable native aliases all retain
        /// the same live thread; ordinary restarts use the next daemon's launch.
        pub launch: chat::Launch,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct Checkpoint {
        /// Read and checked here; the host writer derives it from what the
        /// checkpoint holds.
        #[serde(skip_serializing)]
        version: u16,
        pub proof: HostSessionProof,
        pub phase: Phase,
        pub terminals: Vec<Terminal>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub carried: Vec<Carried>,
        /// These carried processes were promised continuity, not permission to
        /// execute their recipes if authenticated adoption becomes unavailable.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        pub preserve_carried: bool,
        pub chats: Vec<Chat>,
        #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
        terminal_history: std::collections::BTreeMap<crate::model::TerminalId, TerminalHistory>,
        /// When the update saved this, in Unix milliseconds, to order archives
        /// by; see [`Store::next_saved_at_ms`]. Earlier versions left it out.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub saved_at_ms: Option<u64>,
    }

    /// One checkpoint set aside for good.
    #[cfg(any(feature = "host", test))]
    #[derive(Debug)]
    pub enum AbandonedArchive {
        /// Its terminals name only their latest earlier descriptor until
        /// [`Store::expand_terminal_history`] adds the rest.
        Read(Box<Checkpoint>),
        /// It was read, but says nothing this version understands.
        Undecodable { name: String, error: String },
    }

    /// What [`Store::archive_ended_by_reboot`] found.
    #[cfg(any(feature = "host", test))]
    #[derive(Debug, PartialEq, Eq)]
    pub enum EndedByReboot {
        /// No checkpoint of another boot than the current one.
        No,
        SetAside {
            source: HostSessionProof,
            archive: PathBuf,
        },
        /// An update that finished before the reboot. Cards have moved on since
        /// its checkpoint, so this archive is like any older one.
        Finished { archive: PathBuf },
        /// Left where it is for restore to replay, settle or refuse, as nothing
        /// shows whose boot saved it. Another computer's that is settled is
        /// left there, too.
        LeftForRestore,
        /// Another computer saved it, and its update may be at work.
        AnotherComputers,
    }

    impl Checkpoint {
        #[cfg(any(feature = "host", test, feature = "test-support"))]
        pub fn new(
            proof: HostSessionProof,
            terminals: Vec<Terminal>,
            carried: Vec<Carried>,
            chats: Vec<Chat>,
        ) -> Self {
            Self {
                version: VERSION,
                proof,
                phase: Phase::Prepared,
                terminals,
                carried,
                preserve_carried: false,
                chats,
                terminal_history: Default::default(),
                saved_at_ms: None,
            }
        }

        /// The conversations the next daemon starts again, each with the pane
        /// that opens it. The restore stops while any other process names one
        /// of them in its arguments.
        #[cfg(feature = "host")]
        pub fn restarted_conversations(
            &self,
        ) -> Vec<(crate::model::TerminalId, crate::agent::Provider, uuid::Uuid)> {
            let terminals = self.terminals.iter().filter_map(|terminal| {
                let (provider, id) = exact_conversation(&terminal.recipe)?;
                Some((terminal.source.id, provider, id))
            });
            let chats = self
                .chats
                .iter()
                .filter(|chat| !chat.source.native_continuity.retains_provider())
                .filter_map(|chat| {
                    let (provider, id) = exact_conversation(&chat.launch.terminal_recipe()?)?;
                    Some((chat.source.id, provider, id))
                });
            terminals.chain(chats).collect()
        }

        /// The oldest version that can hold this checkpoint.
        fn format(&self) -> u16 {
            if self
                .chats
                .iter()
                .any(|chat| chat.source.native_continuity.is_retained_actor())
            {
                // Older readers cannot authenticate the retained reducer and
                // must not relaunch its issued recipe, including before ID.
                5
            } else if self.preserve_carried {
                // Older readers may relaunch a missing carried holder.
                4
            } else if self
                .chats
                .iter()
                .any(|chat| chat.source.native_continuity.retains_provider())
            {
                // Older readers would ignore this metadata and relaunch a
                // recipe while its native holder still owns the server.
                3
            } else if self.carried.is_empty() {
                1
            } else {
                2
            }
        }

        pub fn validate(&self) -> Result<(), String> {
            if !VERSIONS.contains(&self.version)
                || self.format() > self.version
                || !self.proof.is_complete()
            {
                return Err(
                    "Unsupported or incomplete upgrade checkpoint; checkpoint retained".into(),
                );
            }
            if self.terminals.len() + self.carried.len() > MAX_TERMINALS
                || self.chats.len() > MAX_CHATS
            {
                return Err("Upgrade checkpoint exceeds session limits".into());
            }
            fn source_proof(
                proof: Option<HostSessionProof>,
                seen: &mut Vec<HostSessionProof>,
            ) -> Result<(), String> {
                let proof = proof
                    .filter(HostSessionProof::is_complete)
                    .ok_or("Upgrade lineage has incomplete ownership")?;
                if seen.contains(&proof) {
                    return Err("Upgrade lineage repeats daemon ownership".into());
                }
                seen.push(proof);
                Ok(())
            }
            let mut ids = std::collections::BTreeSet::new();
            let mut conversations = std::collections::BTreeMap::new();
            let mut chat_ids = std::collections::BTreeSet::new();
            // Each source daemon either relaunched its terminal from the
            // source's safe recipe, or carried it, launched as it was.
            let lineage = |source: &TerminalSession,
                           previous_sources: &[TerminalSession],
                           relaunches: &[crate::terminal_ipc::UpgradeRelaunch]|
             -> Result<(), String> {
                if source.continuity.live_proof().as_ref() != Some(&self.proof) {
                    return Err("Upgrade terminal source is inconsistent".into());
                }
                let mut proofs = Vec::new();
                for (previous, next) in previous_sources.iter().zip(
                    previous_sources
                        .iter()
                        .skip(1)
                        .chain(std::iter::once(source)),
                ) {
                    source_proof(previous.continuity.live_proof(), &mut proofs)?;
                    if previous.id != source.id
                        || (previous.launch != next.launch
                            && checkpoint_recipe(previous, relaunches)? != next.launch)
                    {
                        return Err("Upgrade terminal lineage is inconsistent".into());
                    }
                }
                source_proof(source.continuity.live_proof(), &mut proofs)?;
                for (index, accepted) in relaunches.iter().enumerate() {
                    if (accepted.source != *source && !previous_sources.contains(&accepted.source))
                        || relaunches[..index]
                            .iter()
                            .any(|old| old.source == accepted.source)
                    {
                        return Err(
                            "Relaunch acceptance does not identify a unique checkpoint source"
                                .into(),
                        );
                    }
                }
                Ok(())
            };
            for terminal in &self.terminals {
                // An interrupted setup may be present in legacy checkpoint
                // evidence even though its command is deliberately not safe
                // to replay. Accept only its unchanged recipe; restore retains
                // it for review without ever executing it.
                let pair = self.chats.iter().find(|chat| {
                    chat.launch.provider == crate::agent::Provider::Codex
                        && chat
                            .source
                            .terminal
                            .as_ref()
                            .is_some_and(|source| source.id == terminal.source.id)
                });
                let recipe_matches = if let Some(chat) = pair {
                    paired_terminal_source(chat, terminal).is_ok()
                } else if is_worktree_setup_recipe(&terminal.source.launch) {
                    terminal.source.launch == terminal.recipe
                } else {
                    checkpoint_recipe(&terminal.source, &terminal.relaunches)? == terminal.recipe
                };
                if !ids.insert(terminal.source.id) || !recipe_matches {
                    return Err("Upgrade terminal source or safe recipe is inconsistent".into());
                }
                lineage(
                    &terminal.source,
                    &terminal.previous_sources,
                    &terminal.relaunches,
                )?;
                if let Some((provider, id)) = exact_conversation(&terminal.recipe)
                    && conversations
                        .insert((provider.executable(), id), terminal.source.id)
                        .is_some()
                {
                    return Err("Upgrade checkpoint contains duplicate conversation writers".into());
                }
            }
            // What carried agents were launched into and have since left.
            // Their arguments still name it, so the restore's process check
            // would refuse to start another writer of it.
            let mut departed = Vec::new();
            for carried in &self.carried {
                if !ids.insert(carried.source.id) {
                    return Err("Upgrade terminal source is inconsistent".into());
                }
                lineage(
                    &carried.source,
                    &carried.previous_sources,
                    &carried.relaunches,
                )?;
                // A carried agent still writes the conversation it was last
                // seen in, or else the one it was launched into.
                let conversation = |recipe: &LaunchRecipe| {
                    exact_conversation(recipe).map(|(provider, id)| (provider.executable(), id))
                };
                let launched = conversation(&carried.source.launch);
                let current = carried
                    .source
                    .resume_hint
                    .as_deref()
                    .and_then(crate::model::agent_recovery::recipe_from_hint)
                    .as_ref()
                    .and_then(conversation)
                    .or(launched);
                if let Some(current) = current
                    && conversations.insert(current, carried.source.id).is_some()
                {
                    return Err("Upgrade checkpoint contains duplicate conversation writers".into());
                }
                if let Some(launched) = launched.filter(|_| launched != current) {
                    departed.push((launched, carried.source.id));
                }
            }
            // Another carried agent or a retained chat keeps its running
            // process; only one that would be started again conflicts.
            let starts_departed =
                |conversation: (&str, uuid::Uuid), writer: crate::model::TerminalId| {
                    departed
                        .iter()
                        .any(|(left, agent)| *left == conversation && *agent != writer)
                };
            if self.terminals.iter().any(|terminal| {
                exact_conversation(&terminal.recipe).is_some_and(|(provider, id)| {
                    starts_departed((provider.executable(), id), terminal.source.id)
                })
            }) {
                return Err("Upgrade checkpoint contains duplicate conversation writers".into());
            }
            if self
                .terminal_history
                .iter()
                .any(|(id, reference)| !ids.contains(id) || !reference.is_well_formed())
            {
                return Err(
                    "Upgrade checkpoint has inconsistent terminal history references".into(),
                );
            }
            for chat in &self.chats {
                let paired_carried = self
                    .carried
                    .iter()
                    .find(|carried| carried.source.id == chat.source.id);
                if let Some(carried) = paired_carried {
                    paired_carried_source(chat, carried, &self.proof)?;
                }
                let paired_codex = chat.launch.provider == crate::agent::Provider::Codex
                    && self.terminals.iter().any(|terminal| {
                        terminal.source.id == chat.source.id
                            && chat
                                .source
                                .terminal
                                .as_ref()
                                .is_some_and(|source| source.id == terminal.source.id)
                            && chat.launch.resumes_in_terminal(&terminal.recipe)
                    });
                if paired_codex {
                    let terminal = self
                        .terminals
                        .iter()
                        .find(|terminal| terminal.source.id == chat.source.id)
                        .expect("checked paired terminal");
                    paired_terminal_source(chat, terminal)?;
                }
                if !chat_ids.insert(chat.source.id)
                    || (!ids.insert(chat.source.id) && !paired_codex && paired_carried.is_none())
                    || chat.source.proof.as_ref() != Some(&self.proof)
                    || chat.source.launch.provider != chat.launch.provider
                {
                    return Err("Upgrade native source identity is inconsistent".into());
                }
                let mut proofs = Vec::new();
                let durable = chat.source.native_continuity.retains_provider();
                let mut aliases = Vec::new();
                for (previous, next) in chat.previous_sources.iter().zip(
                    chat.previous_sources
                        .iter()
                        .skip(1)
                        .map(|previous| &previous.source)
                        .chain(std::iter::once(&chat.source)),
                ) {
                    if durable {
                        // A retained native owner can issue several descriptors
                        // under one daemon proof (thread confirmation, paired
                        // view publication). These are exact aliases, not a
                        // sequence of provider relaunches.
                        if previous.source.proof.as_ref().is_none_or(|proof| {
                            !proof.is_complete() || proof.boot_id != self.proof.boot_id
                        }) || aliases.contains(&&previous.source)
                            || previous.source == chat.source
                            || previous
                                .source
                                .launch
                                .session_id
                                .as_ref()
                                .is_some_and(|id| Some(id) != chat.launch.session_id.as_ref())
                        {
                            return Err("Upgrade native alias ownership is inconsistent".into());
                        }
                        aliases.push(&previous.source);
                    } else {
                        source_proof(previous.source.proof.clone(), &mut proofs)?;
                    }
                    validate_chat_source(&previous.source, &previous.launch)?;
                    let follows = if durable {
                        previous.launch == chat.launch
                    } else {
                        // Restart argv is normalized, while the successor's
                        // issued descriptor retains the immutable source recipe.
                        // Bind both to the confirmed identity before comparing
                        // the complete executable, argv, cwd and environment.
                        previous.launch.provider == next.launch.provider
                            && previous.launch.session_id == next.launch.session_id
                            && previous
                                .launch
                                .terminal_recipe()
                                .is_some_and(|recipe| Some(recipe) == next.launch.terminal_recipe())
                    };
                    if previous.source.id != chat.source.id || !follows {
                        return Err("Upgrade native lineage is inconsistent".into());
                    }
                }
                source_proof(chat.source.proof.clone(), &mut proofs)?;
                validate_chat_source(&chat.source, &chat.launch)?;
                if chat.source.has_unnamed_retained_actor() && chat.launch.session_id.is_none() {
                    // Exact actor adoption, never recipe replay, resolves pre-ID panes.
                    continue;
                }
                let recipe = chat
                    .launch
                    .terminal_recipe()
                    .ok_or("Native chat has no exact resumable provider identity")?;
                let (provider, id) = exact_conversation(&recipe)
                    .ok_or("Native chat has no exact resumable provider identity")?;
                if conversations
                    .insert((provider.executable(), id), chat.source.id)
                    .is_some_and(|owner| {
                        owner != chat.source.id || (!paired_codex && paired_carried.is_none())
                    })
                    || (!durable && starts_departed((provider.executable(), id), chat.source.id))
                {
                    return Err("Upgrade checkpoint contains duplicate conversation writers".into());
                }
            }
            Ok(())
        }

        #[cfg(any(feature = "host", test))]
        pub fn require_ready(&self) -> Result<(), String> {
            self.validate()?;
            if self.phase != Phase::Ready {
                return Err(format!(
                    "Upgrade checkpoint is {:?}; previous writer shutdown or partial restore is unconfirmed. Checkpoint retained; do not remove it until all previous provider work is confirmed closed",
                    self.phase
                ));
            }
            Ok(())
        }
    }

    /// Validate the complete host payload without granting replay or mutation
    /// authority. The receipt binds the original bytes, including history heads.
    pub(crate) fn validate_checkpoint_at(path: &Path, bytes: &[u8]) -> Result<(), String> {
        let checkpoint = decode_checkpoint(bytes)?;
        if !checkpoint.terminal_history.is_empty() {
            let directory = path.parent().ok_or("Upgrade storage has no directory")?;
            let store = Store::observe_directory(directory)?
                .ok_or("The upgrade lineage store disappeared")?;
            store.expand_terminal_history(checkpoint)?;
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn validate_checkpoint_bytes(bytes: &[u8]) -> Result<(), String> {
        decode_checkpoint(bytes).map(|_| ())
    }

    #[cfg(any(feature = "host", test))]
    fn encode_checkpoint(checkpoint: &Checkpoint) -> Result<Vec<u8>, String> {
        checkpoint.validate()?;
        #[derive(Serialize)]
        struct Versioned<'a> {
            version: u16,
            #[serde(flatten)]
            checkpoint: &'a Checkpoint,
        }
        encode_bounded(
            &Versioned {
                version: checkpoint.format(),
                checkpoint,
            },
            "Upgrade checkpoint exceeds the 8 MiB durable byte limit; reduce the session inventory or launch environment before updating",
        )
    }

    impl Checkpoint {
        /// Normal restoration changes only the phase before beginning work.
        /// Reverse that change only if the payload authorizes holder adoption
        /// for every original owner.
        #[cfg(any(test, all(target_os = "macos", feature = "host")))]
        fn adoption_ready_digest(&self, saved: &[u8]) -> Result<Option<String>, String> {
            if self.phase != Phase::Restoring
                || !self.preserve_carried
                || !self.terminals.is_empty()
                || self
                    .chats
                    .iter()
                    .any(|chat| !chat.source.native_continuity.retains_provider())
            {
                return Ok(None);
            }
            let bytes = checkpoint_phase_bytes(saved, Phase::Ready)?;
            Ok(Some(sha256_hex(&bytes)))
        }
    }

    #[cfg(any(feature = "host", test))]
    fn checkpoint_phase_bytes(bytes: &[u8], to: Phase) -> Result<Vec<u8>, String> {
        #[derive(Deserialize)]
        struct RawPhase<'a> {
            #[serde(borrow)]
            phase: &'a serde_json::value::RawValue,
        }
        let observed: RawPhase<'_> =
            serde_json::from_slice(bytes).map_err(|error| error.to_string())?;
        // RawValue borrows this exact slice. Preserve every other byte,
        // including a legacy writer's version and original field ordering.
        let phase = observed.phase.get().as_bytes();
        let start = phase.as_ptr() as usize - bytes.as_ptr() as usize;
        let end = start + phase.len();
        let replacement = serde_json::to_vec(&to).map_err(|error| error.to_string())?;
        let updated = [&bytes[..start], &replacement, &bytes[end..]].concat();
        if updated.len() as u64 > MAX_BYTES {
            return Err("Upgrade checkpoint phase would exceed the durable byte limit".into());
        }
        Ok(updated)
    }

    fn decode_checkpoint(bytes: &[u8]) -> Result<Checkpoint, String> {
        if bytes.len() as u64 > MAX_BYTES {
            return Err("Upgrade checkpoint exceeds the 8 MiB durable byte limit".into());
        }
        let checkpoint: Checkpoint =
            serde_json::from_slice(bytes).map_err(|error| error.to_string())?;
        checkpoint.validate()?;
        Ok(checkpoint)
    }

    /// A retained execution carries its console without replaying its recipe.
    /// Only the live/detached presentation may differ from the issued pair;
    /// every ownership and execution field must remain exactly the same.
    fn paired_carried_source(
        chat: &Chat,
        carried: &Carried,
        proof: &HostSessionProof,
    ) -> Result<(), String> {
        validate_chat_source(&chat.source, &chat.launch)?;
        let issued = chat
            .source
            .terminal
            .as_deref()
            .ok_or("Carried native console has no issued pair")?;
        if !chat.source.native_continuity.retains_provider()
            || issued.id != chat.source.id
            || carried.source.id != chat.source.id
            || issued.continuity.live_proof().as_ref() != Some(proof)
            || carried.source.continuity.live_proof().as_ref() != Some(proof)
        {
            return Err("Carried native console has inconsistent ownership".into());
        }
        let mut owner = carried.source.clone();
        owner.continuity = issued.continuity.clone();
        if owner != *issued {
            return Err("Carried native console differs from its exact issued source".into());
        }
        Ok(())
    }

    /// Keep the descriptor already issued to the chat while validating the
    /// separate exact execution selected by its original daemon. Older writers
    /// stored the derived resume hint on the checkpoint's terminal copy.
    pub fn paired_terminal_source(
        chat: &Chat,
        terminal: &Terminal,
    ) -> Result<TerminalSession, String> {
        validate_chat_source(&chat.source, &chat.launch)?;
        let original = chat
            .source
            .terminal
            .as_deref()
            .ok_or("Upgrade pair is missing")?;
        if chat.launch.provider != crate::agent::Provider::Codex
            || !chat.launch.resumes_in_terminal(&terminal.recipe)
            || (terminal.source.resume_hint != original.resume_hint
                && terminal
                    .source
                    .resume_hint
                    .as_deref()
                    .and_then(crate::model::agent_recovery::recipe_from_hint)
                    .as_ref()
                    != Some(&terminal.recipe))
        {
            return Err("Paired Codex execution does not match its confirmed source".into());
        }
        let mut owner = terminal.source.clone();
        owner.continuity = original.continuity.clone();
        owner.resume_hint = original.resume_hint.clone();
        if owner != *original {
            return Err("Paired Codex terminal descriptor would change during restart".into());
        }
        let mut issued = original.clone();
        issued.continuity = terminal.source.continuity.clone();
        Ok(issued)
    }

    /// Check the immutable descriptor against the separate effective restart.
    /// Call while the old provider and windows are still usable, before handoff.
    pub fn validate_chat_source(
        source: &chat::Session,
        launch: &chat::Launch,
    ) -> Result<(), String> {
        if !source.has_valid_native_continuity()
            || (source.owned_codex_listener.is_some() && !source.owns_codex_listener())
        {
            return Err("Upgrade native continuity evidence is inconsistent".into());
        }
        if source.native_continuity.is_retained_actor()
            && source
                .launch
                .session_id
                .as_ref()
                .is_some_and(|id| Some(id) != launch.session_id.as_ref())
        {
            return Err("Upgrade native confirmed identity is inconsistent".into());
        }
        if source.has_unnamed_retained_actor() && launch.session_id.is_none() {
            if source.launch != *launch {
                return Err("Unnamed retained Claude source recipe is inconsistent".into());
            }
        } else {
            let mut confirmed = source.launch.clone();
            confirmed.session_id = launch.session_id.clone();
            let recipe = confirmed
                .terminal_recipe()
                .ok_or("Native chat has no exact resumable provider identity")?;
            if source.launch.provider != launch.provider || Some(recipe) != launch.terminal_recipe()
            {
                return Err("Upgrade native source recipe is inconsistent".into());
            }
        }
        if let Some(terminal) = &source.terminal
            && (terminal.id != source.id
                || terminal
                    .continuity
                    .live_proof()
                    .as_ref()
                    .is_some_and(|proof| Some(proof) != source.proof.as_ref()))
        {
            return Err("Upgrade native terminal ownership is inconsistent".into());
        }
        // Paired terminal execution is separate from its issued descriptor.
        // Checkpoint validation binds both recipes; live preparation also
        // rechecks the exact selected process, thread and account before stop.
        Ok(())
    }

    #[cfg(feature = "host")]
    pub fn issued_chat_matches(saved: &chat::Session, source: &chat::Session) -> bool {
        // Actor aliases are an explicit helper journal. A known issued source
        // cannot synthesize an earlier unnamed capability.
        (!saved.native_continuity.is_retained_actor()
            || (saved.has_valid_native_continuity()
                && source.has_valid_native_continuity()
                && saved.native_continuity == source.native_continuity
                && source
                    .proof
                    .as_ref()
                    .is_some_and(crate::model::HostSessionProof::is_complete)))
            && source.proof.is_some()
            && saved.proof == source.proof
            && saved.id == source.id
            && saved.launch.provider == source.launch.provider
            && saved.launch.recipe == source.launch.recipe
            && saved.launch.session_id == source.launch.session_id
            && saved.owned_codex_listener == source.owned_codex_listener
            && saved.terminal == source.terminal
    }

    /// An early pane may have learned the exact effective thread after its
    /// immutable descriptor was issued. Only identities recorded by this
    /// authenticated source or its effective restart qualify as that alias.
    #[cfg(feature = "host")]
    pub fn issued_chat_source_matches(saved: &ChatSource, source: &chat::Session) -> bool {
        issued_chat_source_parts_match(&saved.source, &saved.launch, source)
    }

    #[cfg(feature = "host")]
    fn issued_chat_source_parts_match(
        issued: &chat::Session,
        launch: &chat::Launch,
        source: &chat::Session,
    ) -> bool {
        if issued_chat_matches(issued, source) {
            return true;
        }
        if issued.proof != source.proof
            || issued.launch.session_id == source.launch.session_id
            || launch.session_id != source.launch.session_id
        {
            return false;
        }
        let mut confirmed = issued.clone();
        confirmed.launch.session_id.clone_from(&launch.session_id);
        issued_chat_matches(&confirmed, source)
    }

    /// Publish the descriptor windows were issued, with only its confirmed
    /// presentation identity advanced. Resume argv belongs to `launch` alone.
    #[cfg(feature = "host")]
    pub fn restored_chat(
        source: &chat::Session,
        launch: &chat::Launch,
    ) -> Result<chat::Session, String> {
        validate_chat_source(source, launch)?;
        let mut restored = source.clone();
        restored.launch.session_id = launch.session_id.clone();
        Ok(restored)
    }

    /// The durable record of retained native conversations that an upgrade
    /// restore could not reattach. The daemon started without them: each
    /// provider holder was left as it was, nothing was relaunched or resent,
    /// and the exact checkpoint entry is kept here as evidence for recovery.
    const UNATTACHED_FILE: &str = "daemon-upgrade.unattached.json";
    const UNATTACHED_VERSION: u16 = 1;

    /// Updates that ended with their checkpoints set aside, until what only
    /// those record is saved.
    const SET_ASIDE_FILE: &str = "daemon-upgrade.set-aside.json";
    const SET_ASIDE_VERSION: u16 = 1;
    const MAX_SET_ASIDE_BYTES: u64 = 64 * 1024;
    /// Only repeated failures to save leave more than one.
    const MAX_SET_ASIDE: usize = 64;

    /// The updates whose checkpoints were set aside and whose conversations no
    /// start has finished saving yet.
    #[derive(Debug, Default, Serialize, Deserialize)]
    pub struct SetAside {
        version: u16,
        /// Latest last.
        pub sources: Vec<HostSessionProof>,
        /// Those of `sources` that a person abandoned. A reboot ended the rest.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub abandoned: Vec<HostSessionProof>,
    }

    fn decode_set_aside(bytes: &[u8]) -> Result<SetAside, String> {
        if bytes.len() as u64 > MAX_SET_ASIDE_BYTES {
            return Err("it exceeds its limit".into());
        }
        let record: SetAside = serde_json::from_slice(bytes).map_err(|error| error.to_string())?;
        if record.version != SET_ASIDE_VERSION {
            return Err(format!("unsupported version {}", record.version));
        }
        Ok(record)
    }

    /// A conversation whose provider-confirmed ID only an update checkpoint
    /// records.
    #[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
    pub struct CheckpointIdentity {
        pub id: crate::model::TerminalId,
        pub provider: crate::agent::Provider,
        pub conversation: String,
        pub working_directory: PathBuf,
    }

    /// What any client may read about an unattached conversation. The host
    /// writes the exact evidence beside it; readers ignore that payload.
    #[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, Deserialize)]
    pub struct UnattachedSummary {
        pub id: crate::model::TerminalId,
        pub provider: crate::agent::Provider,
        /// The provider's confirmed conversation (Codex thread) identity.
        pub conversation: Option<String>,
        pub working_directory: PathBuf,
        /// Why reattachment was refused, as the daemon reported it.
        pub reason: String,
        /// Evidence written before this field existed always described a
        /// retained provider.
        #[serde(default)]
        pub disposition: UnattachedDisposition,
    }

    /// What became of an unattached conversation's provider.
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub enum UnattachedDisposition {
        /// It outlived the previous daemon and was left exactly as it was:
        /// nothing was restarted or resent for it.
        #[default]
        Retained,
        /// The previous daemon stopped it for the update. Its restart failed,
        /// and what that restart started was stopped again, so nothing of it
        /// runs; reopening the conversation starts it again.
        /// Also one a reboot ended during the update, whose ID could not be
        /// saved to its pane.
        Stopped,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct UnattachedChat {
        #[serde(flatten)]
        pub summary: UnattachedSummary,
        /// The checkpoint entry exactly as the previous daemon issued it.
        pub evidence: Chat,
        /// The conversation's paired terminal, when the checkpoint asked for it
        /// to be relaunched. Relaunching it would attach an unowned client to
        /// the retained server, so it is kept here instead.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub terminal: Option<Terminal>,
    }

    #[cfg(any(feature = "host", test))]
    impl UnattachedChat {
        pub fn new(evidence: Chat, reason: String) -> Self {
            const REASON_BYTES: usize = 4096;
            let reason = reason[..reason.floor_char_boundary(REASON_BYTES)].to_owned();
            Self {
                summary: UnattachedSummary {
                    id: evidence.source.id,
                    provider: evidence.launch.provider,
                    conversation: evidence.launch.session_id.clone(),
                    working_directory: evidence.launch.recipe.working_directory.clone(),
                    reason,
                    disposition: UnattachedDisposition::Retained,
                },
                evidence,
                terminal: None,
            }
        }

        /// A conversation whose restart this restore started, then stopped.
        #[cfg(feature = "host")]
        pub fn stopped(evidence: Chat, reason: String) -> Self {
            let mut chat = Self::new(evidence, reason);
            chat.summary.disposition = UnattachedDisposition::Stopped;
            chat
        }
    }

    #[derive(Deserialize)]
    #[cfg_attr(any(feature = "host", test), derive(Serialize))]
    struct UnattachedReport<T> {
        version: u16,
        conversations: T,
    }

    /// How long a file of the [`Store`] has to last.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Lasts {
        /// Until the computer restarts: only a running holder's records refer
        /// to it. They see it as soon as it is in place, also when whoever
        /// wrote it is killed, so nobody waits for the disk. A service that
        /// takes over many terminals and chats would, several times for each.
        ThisBoot,
        /// Past a power cut.
        Always,
    }

    mod recovered;
    mod terminal_lineage;
    #[cfg(test)]
    use recovered::RECOVERED_FILE;
    pub use recovered::{CloseReason, RecoveredChat, RecoveredChats};
    pub use terminal_lineage::Reference as TerminalHistory;
    pub(super) use terminal_lineage::TerminalHistories;

    /// A restoring provider can take its full attachment timeout even when
    /// there is no upgrade inventory (for example, after a daemon crash).
    pub(crate) const STARTUP_BASE: std::time::Duration = std::time::Duration::from_secs(30);

    /// Time to confirm the exact saved thread after opening its provider.
    #[doc(hidden)]
    pub const CODEX_RECONNECT_CONFIRMATION: std::time::Duration =
        std::time::Duration::from_secs(15);

    #[cfg(any(target_os = "macos", test))]
    pub(crate) fn selected_reconnect_allowance(chats: usize) -> std::time::Duration {
        // The spawn request and the holder's acknowledgement each get an
        // I/O deadline before the actor starts its thread confirmation.
        (2 * chat::NATIVE_HOLDER_START_IO_TIMEOUT + CODEX_RECONNECT_CONFIRMATION)
            * chats.min(MAX_CHATS) as u32
    }

    /// Budget sequential checkpoint restoration and any selected restart's
    /// Codex reconnects. Estimating readiness must not create upgrade storage.
    pub(crate) fn startup_timeout() -> Result<std::time::Duration, String> {
        let timeout = checkpoint_startup_timeout()?;
        #[cfg(target_os = "macos")]
        let timeout = timeout
            + crate::process::current_executable()
                .map(|executable| crate::update::selected_startup_allowance(&executable))
                .unwrap_or_default();
        Ok(timeout)
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn startup_timeout_for(executable: &Path) -> Result<std::time::Duration, String> {
        Ok(checkpoint_startup_timeout()? + crate::update::selected_startup_allowance(executable))
    }

    fn checkpoint_startup_timeout() -> Result<std::time::Duration, String> {
        Store::existing()?.map_or(Ok(STARTUP_BASE), |store| store.startup_timeout())
    }

    /// The daemon can consume the checkpoint before answering hello. Keep its
    /// file open so the client can still estimate the budget if hello stalls.
    pub(crate) struct StartupInventory(Option<std::fs::File>);

    impl StartupInventory {
        pub(crate) fn capture() -> Result<Self, String> {
            let directory = Store::directory()?;
            // A serving daemon usually has no checkpoint. In that case there
            // is no need to open or prepare the upgrade storage directory.
            match std::fs::symlink_metadata(directory.join(FILE)) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self(None)),
                Err(error) => Err(error.to_string()),
                Ok(_) => Store::open(&directory)?.startup_inventory(),
            }
        }

        pub(crate) fn timeout(self) -> Result<std::time::Duration, String> {
            let Some(file) = self.0 else {
                return Ok(STARTUP_BASE);
            };
            let bytes = Store::read_evidence(file)?;
            let inventory: Inventory =
                serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
            if !VERSIONS.contains(&inventory.version) {
                return Err("Unsupported upgrade checkpoint; checkpoint retained".into());
            }
            if inventory.terminals + inventory.carried > MAX_TERMINALS
                || inventory.chats > MAX_CHATS
            {
                return Err("Upgrade checkpoint exceeds session limits".into());
            }
            // Adopting a carried terminal is a local handshake with its holder.
            Ok(STARTUP_BASE
                + std::time::Duration::from_secs(
                    30 * (inventory.terminals + inventory.chats) as u64
                        + 5 * inventory.carried as u64,
                ))
        }
    }

    #[derive(Deserialize)]
    struct Inventory {
        version: u16,
        #[serde(deserialize_with = "count_items")]
        terminals: usize,
        #[serde(default, deserialize_with = "count_items")]
        carried: usize,
        #[serde(deserialize_with = "count_items")]
        chats: usize,
    }

    fn count_items<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<usize, D::Error> {
        struct Count;
        impl<'de> serde::de::Visitor<'de> for Count {
            type Value = usize;
            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a session inventory")
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut sequence: A,
            ) -> Result<usize, A::Error> {
                let mut count = 0;
                while sequence.next_element::<serde::de::IgnoredAny>()?.is_some() {
                    count += 1;
                }
                Ok(count)
            }
        }
        deserializer.deserialize_seq(Count)
    }

    #[cfg(target_os = "macos")]
    const INSTALLED_ACTIVATION: &str = "installed-activation.json";
    #[cfg(target_os = "macos")]
    pub(crate) const INSTALLED_ACTIVATION_LIMIT: u64 =
        crate::upgrade::recovery::STANDBY_RECEIPT_LIMIT as u64
            + crate::terminal_ipc::MAX_FRAME_BYTES as u64;

    pub struct Store {
        root: fs_safety::Root,
        pub path: PathBuf,
        /// Serializes this daemon's read-modify-write updates of the
        /// unattached record; only the lease-holding daemon writes it.
        #[cfg(any(feature = "host", test))]
        unattached: std::sync::Mutex<()>,
    }

    impl Store {
        fn directory() -> Result<PathBuf, String> {
            let dirs =
                crate::instance::project_dirs().ok_or("Cannot discover durable upgrade storage")?;
            Ok(dirs.data_local_dir().join("daemon-upgrade"))
        }

        pub fn discover() -> Result<Self, String> {
            Self::open(&Self::directory()?)
        }

        /// Opens the durable storage only if some daemon already created it,
        /// so read-only callers never create it.
        pub fn existing() -> Result<Option<Self>, String> {
            let directory = Self::directory()?;
            match std::fs::symlink_metadata(&directory) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(error.to_string()),
                Ok(_) => Self::open(&directory).map(Some),
            }
        }

        /// Whether an update may have left a checkpoint that no daemon settled
        /// yet. Only its absence is proof that there is none.
        #[cfg(any(feature = "host", test))]
        pub fn may_hold_checkpoint() -> bool {
            !Self::directory().is_ok_and(|directory| {
                std::fs::symlink_metadata(directory.join(FILE))
                    .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
            })
        }

        /// Observe existing authority without repairing its permissions.
        /// A holder making a release decision must not promote previously
        /// untrusted storage into private evidence.
        pub fn observe_existing() -> Result<Option<Self>, String> {
            Self::observe_directory(&Self::directory()?)
        }

        pub(super) fn observe_directory(directory: &Path) -> Result<Option<Self>, String> {
            crate::secure_file::reject_symlink_components(directory)
                .map_err(|error| error.to_string())?;
            // A remote window still needs the launch fence and reservation
            // for the Mac installation that owns its window state.
            let root = match fs_safety::Root::open_local(directory) {
                Ok(root) => root,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(error.to_string()),
            };
            Self::from_private_root(root).map(Some)
        }

        fn from_private_root(root: fs_safety::Root) -> Result<Self, String> {
            let metadata = root.metadata().map_err(|error| error.to_string())?;
            if metadata.uid() != crate::daemon::current_uid() || metadata.mode() & 0o077 != 0 {
                return Err("Upgrade evidence directory is not privately owned".into());
            }
            Ok(Self::from_root(root))
        }

        pub(crate) fn has_checkpoint(&self) -> Result<bool, String> {
            self.open_evidence(FILE).map(|file| file.is_some())
        }

        pub fn open(directory: &Path) -> Result<Self, String> {
            crate::secure_file::prepare_private_directory(directory)
                .map_err(|error| error.to_string())?;
            let root = fs_safety::Root::open(directory).map_err(|error| error.to_string())?;
            Ok(Self::from_root(root))
        }

        fn from_root(root: fs_safety::Root) -> Self {
            Self {
                path: root.path().join(FILE),
                root,
                #[cfg(any(feature = "host", test))]
                unattached: Default::default(),
            }
        }

        /// Predict the source prepare's refusal to overwrite another update.
        /// This reads the existing checkpoint without granting replay authority.
        pub(crate) fn conflicts_with_source(
            &self,
            proof: &crate::model::HostSessionProof,
        ) -> Result<bool, String> {
            #[derive(Deserialize)]
            struct Header {
                version: u16,
                proof: crate::model::HostSessionProof,
                phase: String,
            }
            let Some(bytes) = self.read_bytes()? else {
                return Ok(false);
            };
            let header: Header =
                serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
            Ok(!VERSIONS.contains(&header.version)
                || header.proof != *proof
                || header.phase != "Prepared")
        }

        pub(crate) fn read_bytes(&self) -> Result<Option<Vec<u8>>, String> {
            self.read_named(FILE)
        }

        fn read_named(&self, name: &str) -> Result<Option<Vec<u8>>, String> {
            self.open_evidence(name)?
                .map(Self::read_evidence)
                .transpose()
        }

        fn open_evidence(&self, name: &str) -> Result<Option<std::fs::File>, String> {
            let file = match fs_safety::open_beneath(&self.root, Path::new(name)) {
                Ok(file) => file,
                Err(error) if error.is_not_found() => return Ok(None),
                Err(error) => return Err(error.to_string()),
            };
            let metadata = file.metadata().map_err(|error| error.to_string())?;
            if !metadata.is_file()
                || metadata.uid() != crate::daemon::current_uid()
                || metadata.mode() & 0o077 != 0
                || metadata.nlink() != 1
            {
                return Err(format!(
                    "Unsafe upgrade evidence {}",
                    self.path.with_file_name(name).display()
                ));
            }
            Ok(Some(file))
        }

        fn read_evidence(file: std::fs::File) -> Result<Vec<u8>, String> {
            Self::read_evidence_up_to(file, MAX_BYTES)
        }

        fn read_evidence_up_to(mut file: std::fs::File, limit: u64) -> Result<Vec<u8>, String> {
            let bytes =
                fs_safety::read_bounded(&mut file, limit).map_err(|error| error.to_string())?;
            if bytes.len() as u64 > limit {
                return Err("Upgrade evidence exceeds durable byte limit".into());
            }
            Ok(bytes)
        }

        /// Inspect only the common envelope, retaining the exact private-byte
        /// identity. Readers in every feature lane share the same phase and
        /// version contract without deserializing any host session payload.
        pub(crate) fn checkpoint_status(&self) -> Result<Option<CheckpointStatus>, String> {
            let Some(bytes) = self.read_bytes()? else {
                return Ok(None);
            };
            #[derive(Deserialize)]
            struct Envelope {
                version: u16,
                proof: HostSessionProof,
                phase: Phase,
                #[serde(default)]
                preserve_carried: bool,
                #[serde(default)]
                carried: Vec<serde::de::IgnoredAny>,
            }
            let envelope: Envelope = serde_json::from_slice(&bytes)
                .map_err(|error| format!("Cannot read upgrade checkpoint status: {error}"))?;
            if !VERSIONS.contains(&envelope.version) {
                return Err("Unsupported upgrade checkpoint; checkpoint retained".into());
            }
            if !envelope.proof.is_complete() {
                return Err(
                    "Upgrade checkpoint has incomplete source ownership; checkpoint retained"
                        .into(),
                );
            }
            Ok(Some(CheckpointStatus {
                proof: envelope.proof,
                phase: envelope.phase,
                digest: sha256_hex(&bytes),
                promises_terminals: envelope.preserve_carried && !envelope.carried.is_empty(),
            }))
        }

        /// The chats that the checkpoint names, by the IDs a daemon restores
        /// them under.
        pub(crate) fn chat_ids(&self) -> Result<Vec<crate::model::TerminalId>, String> {
            #[derive(Deserialize)]
            struct Chats {
                chats: Vec<Named>,
            }
            #[derive(Deserialize)]
            struct Named {
                source: Source,
            }
            #[derive(Deserialize)]
            struct Source {
                id: crate::model::TerminalId,
            }
            let Some(bytes) = self.read_bytes()? else {
                return Ok(Vec::new());
            };
            let Chats { chats } = serde_json::from_slice(&bytes)
                .map_err(|error| format!("Cannot read the chats of an update: {error}"))?;
            Ok(chats.into_iter().map(|chat| chat.source.id).collect())
        }

        /// The checkpoint, if an update of this boot stopped partway and left it.
        /// No daemon can safely replay it. Only abandoning it lets the next one
        /// start.
        pub(crate) fn interrupted_update(&self) -> Result<Option<CheckpointStatus>, String> {
            let Some(checkpoint) = self.checkpoint_status()? else {
                return Ok(None);
            };
            let partway = checkpoint.phase != Phase::Ready && !checkpoint.is_from_another_boot()?;
            Ok(partway.then_some(checkpoint))
        }

        /// The checkpoint, if another boot than the current one saved it. A
        /// daemon refuses to start over one that another computer saved, that
        /// was left partway, or whose replay the reboot made impossible.
        pub(crate) fn update_from_another_boot(&self) -> Result<Option<CheckpointStatus>, String> {
            let Some(checkpoint) = self.checkpoint_status()? else {
                return Ok(None);
            };
            Ok(checkpoint.is_from_another_boot()?.then_some(checkpoint))
        }

        fn startup_inventory(&self) -> Result<StartupInventory, String> {
            self.open_evidence(FILE).map(StartupInventory)
        }

        fn startup_timeout(&self) -> Result<std::time::Duration, String> {
            self.startup_inventory()?.timeout()
        }

        #[cfg(any(feature = "host", test))]
        pub fn load(&self) -> Result<Option<Checkpoint>, String> {
            self.load_for_restore(None)
        }

        /// Restore the same bytes that were acknowledged, when an update
        /// supplied that identity. Decode from the read used for verification.
        #[cfg(any(feature = "host", test))]
        pub fn load_for_restore(
            &self,
            expected_digest: Option<&str>,
        ) -> Result<Option<Checkpoint>, String> {
            self.load_for_restore_with_digest(expected_digest)
                .map(|saved| saved.map(|(checkpoint, _)| checkpoint))
        }

        #[cfg(any(feature = "host", test))]
        pub fn load_for_restore_with_digest(
            &self,
            expected_digest: Option<&str>,
        ) -> Result<Option<(Checkpoint, String)>, String> {
            let Some(bytes) = self.read_bytes()? else {
                if expected_digest.is_some() {
                    return Err(
                        "The acknowledged Ready checkpoint disappeared before restoration".into(),
                    );
                }
                return Ok(None);
            };
            let digest = sha256_hex(&bytes);
            if expected_digest.is_some_and(|expected| digest != expected) {
                return Err("The acknowledged Ready checkpoint changed before restoration".into());
            }
            let checkpoint = self.expand_terminal_history(decode_checkpoint(&bytes)?)?;
            Ok(Some((checkpoint, digest)))
        }

        #[cfg(any(feature = "host", test))]
        pub fn save(&self, checkpoint: &Checkpoint) -> Result<(), String> {
            let compact = self.checkpoint_with_terminal_history(checkpoint.clone())?;
            self.write_named(FILE, &encode_checkpoint(&compact)?)
        }

        /// Claim or return the existing payload, preserving its version and
        /// inline representation for an installed source that may have to return.
        #[cfg(any(feature = "host", test))]
        pub fn transition_restore_phase(
            &self,
            expected_digest: &str,
            to: Phase,
        ) -> Result<String, String> {
            let bytes = self.read_bytes()?.ok_or("Upgrade checkpoint disappeared")?;
            if sha256_hex(&bytes) != expected_digest {
                return Err(
                    "Upgrade checkpoint changed before its restore phase transition".into(),
                );
            }
            let bytes = checkpoint_phase_bytes(&bytes, to)?;
            self.write_named(FILE, &bytes)?;
            Ok(sha256_hex(&bytes))
        }

        #[cfg(all(target_os = "macos", feature = "host"))]
        pub(crate) fn load_with_digest(
            &self,
        ) -> Result<Option<(Checkpoint, String, Option<String>)>, String> {
            self.read_bytes()?
                .map(|bytes| {
                    let checkpoint = decode_checkpoint(&bytes)?;
                    let ready_digest = checkpoint.adoption_ready_digest(&bytes)?;
                    Ok((checkpoint, sha256_hex(&bytes), ready_digest))
                })
                .transpose()
        }

        #[cfg(target_os = "macos")]
        pub(crate) fn installed_activation_path(&self) -> PathBuf {
            self.path.with_file_name(INSTALLED_ACTIVATION)
        }

        #[cfg(target_os = "macos")]
        pub(crate) fn installed_activation(&self) -> Result<Option<Vec<u8>>, String> {
            self.open_evidence(INSTALLED_ACTIVATION)?
                .map(|file| Self::read_evidence_up_to(file, INSTALLED_ACTIVATION_LIMIT))
                .transpose()
        }

        #[cfg(target_os = "macos")]
        pub(crate) fn create_installed_activation(&self, bytes: &[u8]) -> Result<(), String> {
            if bytes.len() as u64 > INSTALLED_ACTIVATION_LIMIT {
                return Err("Installed activation exceeds durable byte limit".into());
            }
            self.publish_named(
                INSTALLED_ACTIVATION,
                bytes,
                fs_safety::rename_new_within,
                Lasts::Always,
            )
        }

        #[cfg(target_os = "macos")]
        pub(crate) fn retire_installed_activation(&self) -> Result<(), String> {
            fs_safety::unlink_within(&self.root, OsStr::new(INSTALLED_ACTIVATION))
                .map_err(|error| error.to_string())?;
            fs_safety::sync_directory(&self.root).map_err(|error| error.to_string())
        }

        /// Atomically and durably replaces `name` with `bytes`.
        pub(super) fn write_named(&self, name: &str, bytes: &[u8]) -> Result<(), String> {
            self.publish_named(name, bytes, fs_safety::rename_within, Lasts::Always)
        }

        /// Atomically and durably creates `name`, preserving any prior evidence.
        #[cfg(any(feature = "host", test))]
        pub(super) fn create_named(&self, name: &str, bytes: &[u8]) -> Result<(), String> {
            self.publish_named(name, bytes, fs_safety::rename_new_within, Lasts::Always)
        }

        fn publish_named(
            &self,
            name: &str,
            bytes: &[u8],
            rename: impl FnOnce(&fs_safety::Root, &OsStr, &OsStr) -> Result<(), fs_safety::ResolveError>,
            lasts: Lasts,
        ) -> Result<(), String> {
            let (mut file, temporary) = fs_safety::create_temporary_in(&self.root, 0o600)
                .map_err(|error| error.to_string())?;
            let result = (|| {
                file.write_all(bytes).map_err(|error| error.to_string())?;
                if lasts == Lasts::Always {
                    file.sync_all().map_err(|error| error.to_string())?;
                }
                rename(&self.root, &temporary, OsStr::new(name))
                    .map_err(|error| error.to_string())?;
                self.sync_for(lasts)
            })();
            if result.is_err() {
                let _ = fs_safety::unlink_within(&self.root, &temporary);
            }
            result
        }

        fn sync(&self) -> Result<(), String> {
            fs_safety::sync_directory(&self.root).map_err(|error| error.to_string())
        }

        fn sync_for(&self, lasts: Lasts) -> Result<(), String> {
            match lasts {
                Lasts::ThisBoot => Ok(()),
                Lasts::Always => self.sync(),
            }
        }

        /// Where retained conversations that could not be reattached are
        /// recorded; see [`Store::unattached`].
        pub fn unattached_path(&self) -> PathBuf {
            self.path.with_file_name(UNATTACHED_FILE)
        }

        /// Retained native conversations an upgrade restore left unattached
        /// that have not since been reattached or explicitly closed.
        pub fn unattached(&self) -> Result<Vec<UnattachedSummary>, String> {
            Ok(self
                .read_unattached::<UnattachedSummary>()?
                .unwrap_or_default())
        }

        /// Only the immediate source of a restore can tell this update
        /// what it left unattached. Older entries and ancestry are history.
        #[cfg(target_os = "linux")]
        pub(crate) fn unattached_from(
            &self,
            source: &HostSessionProof,
        ) -> Result<Vec<UnattachedSummary>, String> {
            Ok(self
                .read_unattached::<UnattachedChat>()?
                .unwrap_or_default()
                .into_iter()
                .filter(|entry| {
                    let chat = &entry.evidence;
                    chat.source.proof.as_ref() == Some(source)
                        && chat.source.id == entry.summary.id
                        && chat.launch.provider == entry.summary.provider
                        && chat.launch.session_id == entry.summary.conversation
                        && chat.launch.recipe.working_directory == entry.summary.working_directory
                })
                .map(|entry| entry.summary)
                .collect())
        }

        fn read_unattached<T: serde::de::DeserializeOwned>(
            &self,
        ) -> Result<Option<Vec<T>>, String> {
            let Some(bytes) = self.read_named(UNATTACHED_FILE)? else {
                return Ok(None);
            };
            let report: UnattachedReport<Vec<T>> =
                serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
            if report.version != UNATTACHED_VERSION {
                return Err(format!(
                    "Unsupported unattached conversation evidence {}",
                    self.unattached_path().display()
                ));
            }
            Ok(Some(report.conversations))
        }

        /// Adds conversations to the unattached record, replacing any earlier
        /// entry for the same conversation, and forgets `resolved` ones, in one
        /// durable replacement. Entries beyond the supported inventory give
        /// way oldest first. Byte overflow refuses the replacement, preserving
        /// existing evidence and the replay checkpoint rather than losing entries.
        #[cfg(any(feature = "host", test))]
        pub fn record_unattached(
            &self,
            entries: &[UnattachedChat],
            resolved: &[crate::model::TerminalId],
        ) -> Result<(), String> {
            let _update = self.unattached.lock().unwrap_or_else(|p| p.into_inner());
            let mut conversations = match self.read_unattached::<UnattachedChat>() {
                Ok(None) if entries.is_empty() => return Ok(()),
                Ok(conversations) => conversations.unwrap_or_default(),
                // Evidence this release cannot read, such as a newer release's
                // before a rollback, must neither block the restore recording
                // its own nor be overwritten. Keep it intact beside the new one.
                Err(_) if entries.is_empty() => return Ok(()),
                Err(error) => {
                    let aside = format!(
                        "daemon-upgrade.unattached.{}.unreadable.json",
                        uuid::Uuid::new_v4()
                    );
                    fs_safety::rename_new_within(
                        &self.root,
                        OsStr::new(UNATTACHED_FILE),
                        OsStr::new(&aside),
                    )
                    .map_err(|rename| {
                        format!("Cannot set aside unreadable evidence ({error}): {rename}")
                    })?;
                    tracing::warn!(%error, aside, "set aside unattached-conversation evidence this release cannot read");
                    Vec::new()
                }
            };
            let before = conversations.len();
            conversations.retain(|old| {
                !resolved.contains(&old.summary.id)
                    && !entries
                        .iter()
                        .any(|entry| entry.summary.id == old.summary.id)
            });
            if entries.is_empty() && conversations.len() == before {
                return Ok(());
            }
            conversations.extend(entries.iter().cloned());
            let excess = conversations.len().saturating_sub(MAX_CHATS);
            conversations.drain(..excess);
            self.write_unattached(conversations)
        }

        /// Forgets a conversation that has since been reattached or closed,
        /// removing the record once nothing in it needs attention.
        #[cfg(any(feature = "host", test))]
        pub fn retire_unattached(&self, id: crate::model::TerminalId) -> Result<(), String> {
            self.retire_unattached_where(id, |_| true)
        }

        /// Why this restore stopped the conversation an exact descriptor it
        /// issued names, if it did. Only a complete issued source, or the
        /// confirmed alias a pane learned once its thread was named,
        /// retrieves the reason, as with a retained conversation's refusal.
        #[cfg(feature = "host")]
        pub fn stopped_reason(&self, source: &crate::chat::Session) -> Option<String> {
            let _update = self.unattached.lock().unwrap_or_else(|p| p.into_inner());
            self.read_unattached::<UnattachedChat>()
                .ok()
                .flatten()?
                .into_iter()
                .find(|entry| {
                    entry.summary.id == source.id
                        && entry.summary.disposition == UnattachedDisposition::Stopped
                        && (entry
                            .evidence
                            .previous_sources
                            .iter()
                            .chain(std::iter::once(&ChatSource {
                                source: entry.evidence.source.clone(),
                                launch: entry.evidence.launch.clone(),
                            }))
                            .any(|issued| issued_chat_source_matches(issued, source))
                            || restored_chat(&entry.evidence.source, &entry.evidence.launch)
                                .is_ok_and(|current| {
                                    self.recovered_sources(source, &current)
                                        .is_ok_and(|sources| sources.is_some())
                                }))
                })
                .map(|entry| entry.summary.reason)
        }

        /// Forgets a stopped conversation once it has been started again. A
        /// retained entry for the same id still names a provider of its own.
        #[cfg(feature = "host")]
        pub fn retire_stopped_unattached(
            &self,
            id: crate::model::TerminalId,
        ) -> Result<(), String> {
            self.retire_unattached_where(id, |entry| {
                entry.summary.disposition == UnattachedDisposition::Stopped
            })
        }

        #[cfg(any(feature = "host", test))]
        fn retire_unattached_where(
            &self,
            id: crate::model::TerminalId,
            retire: impl Fn(&UnattachedChat) -> bool,
        ) -> Result<(), String> {
            let _update = self.unattached.lock().unwrap_or_else(|p| p.into_inner());
            let Some(mut conversations) = self.read_unattached::<UnattachedChat>()? else {
                return Ok(());
            };
            let before = conversations.len();
            conversations.retain(|entry| entry.summary.id != id || !retire(entry));
            if conversations.len() == before {
                return Ok(());
            }
            self.write_unattached(conversations)
        }

        /// Durably replaces the record, or removes it when empty. Refuse byte
        /// overflow so even a large supported inventory retains every entry.
        #[cfg(any(feature = "host", test))]
        fn write_unattached(&self, conversations: Vec<UnattachedChat>) -> Result<(), String> {
            if conversations.is_empty() {
                return match fs_safety::unlink_within(&self.root, OsStr::new(UNATTACHED_FILE)) {
                    Err(error) if error.is_not_found() => Ok(()),
                    result => result.map_err(|error| error.to_string()).and_then(|()| {
                        fs_safety::sync_directory(&self.root).map_err(|error| error.to_string())
                    }),
                };
            }
            let bytes = encode_bounded(
                &UnattachedReport {
                    version: UNATTACHED_VERSION,
                    conversations: &conversations,
                },
                "Unattached conversation evidence exceeds the 8 MiB byte limit; existing evidence and the upgrade checkpoint were preserved",
            )?;
            self.write_named(UNATTACHED_FILE, &bytes)
        }

        /// The confirmed stop floor must never replay an earlier checkpoint.
        /// Preserve it under a unique name after the updater owns the lease.
        pub(crate) fn archive_floor(&self) -> Result<Option<PathBuf>, String> {
            if self.read_bytes()?.is_none() {
                return Ok(None);
            }
            self.archive_as(&format!(
                "daemon-upgrade.stopped.{}.json",
                uuid::Uuid::new_v4()
            ))
            .map(Some)
        }

        /// Set the checkpoint aside beside any archive abandoned before it.
        pub fn archive(&self) -> Result<PathBuf, String> {
            match fs_safety::metadata_beneath(&self.root, Path::new(ABANDONED_FILE)) {
                Err(error) if error.is_not_found() => self.archive_as(ABANDONED_FILE),
                _ => self.archive_as(&format!("{ABANDONED_PREFIX}{}.json", uuid::Uuid::new_v4())),
            }
        }

        /// Set aside, like an abandoned one, a checkpoint an earlier boot than
        /// `boot` saved. The reasons to replay or refuse a checkpoint, whatever
        /// its phase, are writers that can outlive a daemon. None outlives a
        /// reboot, so there is nothing to adopt, to run twice, or for a person
        /// to decide.
        ///
        /// Another computer that shares this data runs another boot too, and
        /// its update may be at work, so that holds only where `ran_on` shows
        /// that this computer ran the boot it is given. A checkpoint that can't
        /// say which boot saved it stays for restore to refuse. `settled` says
        /// whether the update of the Prepared checkpoint here is recorded as
        /// finished; it is asked before the file moves.
        #[cfg(any(feature = "host", test))]
        pub fn archive_ended_by_reboot(
            &self,
            boot: &crate::model::BootId,
            ran_on: impl FnOnce(&crate::model::BootId) -> BootComputer,
            settled: impl FnOnce() -> bool,
        ) -> Result<EndedByReboot, String> {
            let (source, phase) = match self.checkpoint_status() {
                Ok(Some(checkpoint)) => (checkpoint.proof, checkpoint.phase),
                Ok(None) => return Ok(EndedByReboot::No),
                Err(error) => {
                    tracing::warn!(%error, "cannot tell which boot saved the upgrade checkpoint");
                    return Ok(EndedByReboot::No);
                }
            };
            if source.boot_id == *boot {
                return Ok(EndedByReboot::No);
            }
            let ran_on = ran_on(&source.boot_id);
            let settled = ran_on != BootComputer::Unknown && phase == Phase::Prepared && settled();
            match (ran_on, settled) {
                (BootComputer::This, true) => {
                    return self
                        .archive()
                        .map(|archive| EndedByReboot::Finished { archive });
                }
                (BootComputer::This, false) => {}
                // Its record alone shows that the update finished, whichever
                // computer reads it.
                (BootComputer::Another, true) | (BootComputer::Unknown, _) => {
                    return Ok(EndedByReboot::LeftForRestore);
                }
                (BootComputer::Another, false) => return Ok(EndedByReboot::AnotherComputers),
            }
            // First, so that a start that ends right after the archive still
            // leaves a later one to save what only the archive records.
            if let Err(error) = self.add_set_aside(&source, false) {
                tracing::warn!(%error, "cannot note the update this computer's restart ended; only this start can finish saving what it recorded");
            }
            let archive = self.archive()?;
            Ok(EndedByReboot::SetAside { source, archive })
        }

        /// A record this version can't understand counts as none and is moved
        /// out of the way: it must never hold back a start.
        pub fn set_aside(&self) -> SetAside {
            let bytes = match self.read_set_aside() {
                Ok(Some(bytes)) => bytes,
                Ok(None) => return SetAside::default(),
                Err(error) => {
                    tracing::warn!(%error, "cannot read the record of updates set aside");
                    return SetAside::default();
                }
            };
            match decode_set_aside(&bytes) {
                Ok(record) => return record,
                Err(error) => {
                    if let Err(unmoved) = self.move_unusable_set_aside(&error) {
                        tracing::warn!(%error, %unmoved, "cannot understand or move the record of updates set aside");
                    }
                }
            }
            SetAside::default()
        }

        /// Keeps a record that can't be used as evidence under another name.
        fn move_unusable_set_aside(&self, error: &str) -> Result<(), String> {
            let kept = format!(
                "daemon-upgrade.set-aside.{}.unreadable.json",
                uuid::Uuid::new_v4()
            );
            fs_safety::rename_new_within(&self.root, OsStr::new(SET_ASIDE_FILE), OsStr::new(&kept))
                .map_err(|error| error.to_string())?;
            self.sync()?;
            tracing::warn!(%error, kept, "moved an unreadable record of updates set aside out of the way");
            Ok(())
        }

        fn read_set_aside(&self) -> Result<Option<Vec<u8>>, String> {
            self.open_evidence(SET_ASIDE_FILE)?
                .map(|mut file| fs_safety::read_bounded(&mut file, MAX_SET_ASIDE_BYTES))
                .transpose()
                .map_err(|error| error.to_string())
        }

        fn add_set_aside(&self, source: &HostSessionProof, abandoned: bool) -> Result<(), String> {
            let mut record = self.set_aside();
            for listed in [&mut record.sources, &mut record.abandoned] {
                listed.retain(|earlier| earlier != source);
            }
            record.sources.push(source.clone());
            if abandoned {
                record.abandoned.push(source.clone());
            }
            let excess = record.sources.len().saturating_sub(MAX_SET_ASIDE);
            for dropped in record.sources.drain(..excess) {
                record.abandoned.retain(|source| *source != dropped);
            }
            self.write_set_aside(record)
        }

        /// Lists the checkpoint about to be abandoned, so that the next start
        /// reports every conversation whose ID it can't save. One that can't be
        /// read names no update to list, and must not stay in the way.
        pub(super) fn note_abandonment(&self) -> Result<(), String> {
            match self.checkpoint_status() {
                Ok(Some(checkpoint)) => self.add_set_aside(&checkpoint.proof, true),
                Ok(None) => Ok(()),
                Err(error) => {
                    tracing::warn!(%error, "cannot read the abandoned update; the next start can't name the conversations whose IDs it can't save");
                    Ok(())
                }
            }
        }

        /// Forgets updates set aside once all they recorded is durable.
        #[cfg(any(feature = "host", test))]
        pub fn forget_set_aside(&self, saved: &[HostSessionProof]) -> Result<(), String> {
            let Some(bytes) = self.read_set_aside()? else {
                return Ok(());
            };
            let mut record = decode_set_aside(&bytes)?;
            let before = record.sources.len();
            for listed in [&mut record.sources, &mut record.abandoned] {
                listed.retain(|source| !saved.contains(source));
            }
            if record.sources.len() == before {
                return Ok(());
            }
            if !record.sources.is_empty() {
                return self.write_set_aside(record);
            }
            fs_safety::unlink_within(&self.root, OsStr::new(SET_ASIDE_FILE))
                .map_err(|error| error.to_string())?;
            self.sync()
        }

        fn write_set_aside(&self, mut record: SetAside) -> Result<(), String> {
            // One that can't be used is still evidence, and must not keep a
            // person from going on.
            let unusable = match self.read_set_aside() {
                Ok(Some(bytes)) => decode_set_aside(&bytes).err(),
                Ok(None) => None,
                Err(error) => Some(error),
            };
            if let Some(error) = unusable {
                self.move_unusable_set_aside(&error)?;
            }
            record.version = SET_ASIDE_VERSION;
            let bytes = serde_json::to_vec(&record).map_err(|error| error.to_string())?;
            if bytes.len() as u64 > MAX_SET_ASIDE_BYTES {
                return Err("The record of updates set aside exceeds its limit".into());
            }
            self.write_named(SET_ASIDE_FILE, &bytes)
        }

        /// The time to record in a checkpoint saved now: later than in any
        /// archive here, even after the clock was set back. At the largest
        /// value it repeats, and archives no longer order by it.
        #[cfg(any(feature = "host", test))]
        pub fn next_saved_at_ms(&self) -> u64 {
            #[derive(Deserialize)]
            struct Saved {
                #[serde(default)]
                saved_at_ms: Option<u64>,
            }
            let newest = self
                .abandoned_names()
                .unwrap_or_default()
                .into_iter()
                .filter_map(|name| {
                    let bytes = self.read_named(&name).ok()??;
                    serde_json::from_slice::<Saved>(&bytes).ok()?.saved_at_ms
                })
                .max();
            let now = crate::chat::now_ms().unwrap_or(0);
            newest.map_or(now, |newest| now.max(newest.saturating_add(1)))
        }

        /// Keep the exact failed job separate from any earlier abandonment.
        /// A retry can finish releasing its reservation after the archive moved.
        #[cfg(any(target_os = "macos", test))]
        pub(crate) fn archive_claimed_update(
            &self,
            job: &str,
            source: &HostSessionProof,
        ) -> Result<PathBuf, String> {
            if !canonical_id(job) {
                return Err("Invalid abandoned update job".into());
            }
            let name = format!("{ABANDONED_PREFIX}{job}.json");
            let identifies_claim = |proof: &HostSessionProof, phase| {
                proof == source && matches!(phase, Phase::Ready | Phase::Restoring)
            };
            match self.checkpoint_status()? {
                Some(checkpoint) if identifies_claim(&checkpoint.proof, checkpoint.phase) => {
                    self.archive_as(&name)
                }
                Some(_) => Err("The saved checkpoint belongs to a different update".into()),
                None if self
                    .read_named(&name)?
                    .map(|bytes| decode_checkpoint(&bytes))
                    .transpose()?
                    .is_some_and(|checkpoint| {
                        identifies_claim(&checkpoint.proof, checkpoint.phase)
                    }) =>
                {
                    Ok(self.path.with_file_name(name))
                }
                None => Err("The update's exact checkpoint could not be found".into()),
            }
        }

        /// Whether [`Self::archive_claimed_update`] set aside the checkpoint of
        /// update `job`. The archive's name says so by itself, also when
        /// releasing the update's reservation failed afterwards.
        #[cfg(any(target_os = "macos", test))]
        pub(crate) fn has_archived_claim(&self, job: &str) -> Result<bool, String> {
            if !canonical_id(job) {
                return Err("Invalid abandoned update job".into());
            }
            let name = format!("{ABANDONED_PREFIX}{job}.json");
            match fs_safety::metadata_beneath(&self.root, Path::new(&name)) {
                Ok(_) => Ok(true),
                Err(error) if error.is_not_found() => Ok(false),
                Err(error) => Err(error.to_string()),
            }
        }

        /// The Codex chats of `job`'s update that a start may connect to again.
        /// There are none once someone chose to start without that update:
        /// setting its checkpoint aside also releases the reservation that lets
        /// a start get here, but that can fail or be cut short after the
        /// archive.
        #[cfg(any(target_os = "macos", test))]
        pub(crate) fn reconnectable_codex(
            &self,
            job: &str,
            originals: &[chat::Session],
            claimant: &HostSessionProof,
        ) -> Result<Vec<Chat>, String> {
            if self.has_archived_claim(job)? {
                return Ok(Vec::new());
            }
            Ok(self
                .recovered_chats()?
                .reconnectable_codex(originals, claimant))
        }

        /// The conversation IDs a checkpoint holds that its chats' saved
        /// descriptors lack: providers named those threads after the update
        /// began, so the checkpoint is their only record. `None` when the
        /// checkpoint is missing or unreadable.
        pub fn checkpoint_only_identities(&self) -> Option<Vec<CheckpointIdentity>> {
            #[derive(Deserialize)]
            struct Chats {
                chats: Vec<Chat>,
            }
            let bytes = self.read_bytes().ok()??;
            let Chats { chats } = serde_json::from_slice(&bytes).ok()?;
            Some(
                chats
                    .into_iter()
                    .filter(|chat| chat.source.launch.session_id.is_none())
                    .filter_map(|chat| {
                        Some(CheckpointIdentity {
                            id: chat.source.id,
                            provider: chat.launch.provider,
                            conversation: chat.launch.session_id?,
                            working_directory: chat.launch.recipe.working_directory,
                        })
                    })
                    .collect(),
            )
        }

        /// An abandoned checkpoint supplies only saved conversation IDs, as does
        /// one kept because a terminal it carried was lost. One unreadable
        /// archive leaves the other archives available to the caller.
        /// An error is one that couldn't be read this time.
        #[cfg(any(feature = "host", test))]
        pub fn abandoned_checkpoints(
            &self,
        ) -> Result<impl Iterator<Item = Result<AbandonedArchive, String>> + '_, String> {
            Ok(self.abandoned_names()?.into_iter().filter_map(|name| {
                let bytes = match self.read_named(&name) {
                    Ok(bytes) => bytes?,
                    Err(error) => return Some(Err(error)),
                };
                Some(Ok(match decode_checkpoint(&bytes) {
                    Ok(saved) => AbandonedArchive::Read(Box::new(saved)),
                    Err(error) => AbandonedArchive::Undecodable { name, error },
                }))
            }))
        }

        #[cfg(any(feature = "host", test))]
        fn abandoned_names(&self) -> Result<Vec<String>, String> {
            let mut later: Vec<_> =
                fs_safety::directory_entries_beneath(&self.root, Path::new(""), 65_536)
                    .map_err(|error| error.to_string())?
                    .into_iter()
                    .filter_map(|entry| entry.into_string().ok())
                    .filter(|name| {
                        [ABANDONED_PREFIX, LOST_TERMINAL_PREFIX]
                            .iter()
                            .filter_map(|prefix| name.strip_prefix(prefix)?.strip_suffix(".json"))
                            .any(canonical_id)
                    })
                    .collect();
            later.sort_unstable();
            later.insert(0, ABANDONED_FILE.to_owned());
            Ok(later)
        }

        /// Preserve deferred setup evidence without leaving a replayable
        /// checkpoint in the daemon's boot path or replacing older evidence.
        #[cfg(feature = "host")]
        pub fn archive_interrupted_setup(&self) -> Result<PathBuf, String> {
            self.archive_as(&format!(
                "daemon-upgrade.interrupted-setup.{}.json",
                uuid::Uuid::new_v4()
            ))
        }

        /// Keep the checkpoint of an update that lost a carried terminal, also
        /// without leaving it replayable. [`Self::abandoned_checkpoints`] reads
        /// it back for the conversation IDs only it holds.
        #[cfg(feature = "host")]
        pub fn archive_lost_terminal(&self) -> Result<PathBuf, String> {
            self.archive_as(&format!(
                "{LOST_TERMINAL_PREFIX}{}.json",
                uuid::Uuid::new_v4()
            ))
        }

        fn archive_as(&self, archive: &str) -> Result<PathBuf, String> {
            let file = fs_safety::open_beneath(&self.root, Path::new(FILE))
                .map_err(|error| error.to_string())?;
            let metadata = file.metadata().map_err(|error| error.to_string())?;
            if !metadata.is_file()
                || metadata.uid() != crate::daemon::current_uid()
                || metadata.mode() & 0o077 != 0
                || metadata.nlink() != 1
                || metadata.len() > MAX_BYTES
            {
                return Err(format!(
                    "Unsafe upgrade checkpoint {}; evidence was not moved",
                    self.path.display()
                ));
            }
            fs_safety::rename_new_within(&self.root, OsStr::new(FILE), OsStr::new(archive))
                .map_err(|error| format!("Cannot archive checkpoint without replacing prior evidence: {error}. Preserve and explicitly move any existing {} first", self.path.with_file_name(archive).display()))?;
            fs_safety::sync_directory(&self.root).map_err(|error| error.to_string())?;
            Ok(self.path.with_file_name(archive))
        }

        /// Host-only: the daemon removes a checkpoint it has finished
        /// resuming from. No UI or CLI path removes one, so the method exists
        /// only where its caller does and no lane carries it as dead code.
        #[cfg(feature = "host")]
        pub fn remove(&self) -> Result<(), String> {
            fs_safety::unlink_within(&self.root, OsStr::new(FILE))
                .map_err(|error| error.to_string())?;
            fs_safety::sync_directory(&self.root).map_err(|error| error.to_string())
        }
    }

    #[cfg(test)]
    mod timeout_tests {
        use super::*;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

        #[test]
        fn a_claim_is_published_complete_and_preserves_an_existing_claim() {
            let directory = crate::test_fixture::tempdir().unwrap();
            let store = Store::open(directory.path()).unwrap();
            let claim = "recovery.json";
            let evidence = br#"{"settled":false}"#;
            store
                .publish_named(
                    claim,
                    evidence,
                    |root, temporary, destination| {
                        assert!(store.read_named(claim).unwrap().is_none());
                        assert_eq!(
                            std::fs::read(directory.path().join(temporary)).unwrap(),
                            evidence
                        );
                        fs_safety::rename_new_within(root, temporary, destination)
                    },
                    Lasts::Always,
                )
                .unwrap();
            assert!(store.create_named(claim, br#"{"settled":true}"#).is_err());
            assert_eq!(store.read_named(claim).unwrap().unwrap(), evidence);
            assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
        }

        #[test]
        fn evidence_encoding_stops_before_serializing_the_tail_of_an_oversized_report() {
            struct Oversized;
            impl Serialize for Oversized {
                fn serialize<S: serde::Serializer>(
                    &self,
                    serializer: S,
                ) -> Result<S::Ok, S::Error> {
                    use serde::ser::SerializeSeq;
                    let mut sequence = serializer.serialize_seq(Some(2))?;
                    sequence.serialize_element(&"x".repeat(MAX_BYTES as usize))?;
                    panic!("the tail of an oversized report must never be visited");
                }
            }
            let error = encode_bounded(&Oversized, "evidence byte budget exceeded").unwrap_err();
            assert!(error.contains("evidence byte budget exceeded"), "{error}");
        }

        const STATUS_CHECKPOINT: &[u8] = br#"{"version":5,"proof":{"host_session_id":"host","boot_id":"boot","host_incarnation":"daemon"},"phase":"Prepared","payload":{"unknown":"read only"}}"#;

        fn write_status_fixture(store: &Store, bytes: &[u8]) {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&store.path)
                .unwrap();
            file.write_all(bytes).unwrap();
        }

        #[test]
        fn checkpoint_status_observes_typed_phases_and_exact_bytes_without_changing_evidence() {
            let directory = tempfile::tempdir().unwrap();
            let store = Store::open(directory.path()).unwrap();
            assert_eq!(store.checkpoint_status().unwrap(), None);
            assert!(!store.path.exists());
            write_status_fixture(&store, STATUS_CHECKPOINT);
            let original = store.checkpoint_status().unwrap().unwrap();
            assert_eq!(original.phase, Phase::Prepared);
            assert!(original.proof.is_complete());
            assert_eq!(
                original.digest,
                "28832b59ca25b329709f14d502030bbac3292b883df6b68550e8779150148d97"
            );
            assert_eq!(std::fs::read(&store.path).unwrap(), STATUS_CHECKPOINT);
            // The digest names exact bytes, not a normalized JSON document.
            let mut spaced = STATUS_CHECKPOINT.to_vec();
            spaced.push(b'\n');
            write_status_fixture(&store, &spaced);
            let changed = store.checkpoint_status().unwrap().unwrap();
            assert_eq!(changed.proof, original.proof);
            assert_eq!(changed.phase, original.phase);
            assert_ne!(changed.digest, original.digest);
            assert_eq!(std::fs::read(&store.path).unwrap(), spaced);
            for phase in [Phase::Prepared, Phase::Ready, Phase::Restoring] {
                let bytes = serde_json::to_vec(&serde_json::json!({
                    "version": VERSION, "proof": original.proof, "phase": phase,
                    // Deliberately not a host Checkpoint payload: status must
                    // never turn inspection into host admission or replay.
                    "terminals": {"opaque":"ignored"}, "chats": 42,
                }))
                .unwrap();
                write_status_fixture(&store, &bytes);
                let status = store.checkpoint_status().unwrap().unwrap();
                assert_eq!(status.phase, phase);
                assert_eq!(std::fs::read(&store.path).unwrap(), bytes);
            }
            for version in VERSIONS {
                let mut envelope: serde_json::Value =
                    serde_json::from_slice(STATUS_CHECKPOINT).unwrap();
                envelope["version"] = version.into();
                write_status_fixture(&store, &serde_json::to_vec(&envelope).unwrap());
                assert!(store.checkpoint_status().unwrap().is_some());
            }
        }

        #[test]
        fn adoption_ready_digest_reverses_only_a_strict_restoring_phase() {
            let root = tempfile::tempdir().unwrap();
            let store = Store::open(root.path()).unwrap();
            let proof = HostSessionProof {
                host_session_id: "restore".into(),
                boot_id: "boot".into(),
                host_incarnation: "source".into(),
            };
            let mut checkpoint = Checkpoint::new(proof, vec![], vec![], vec![]);
            checkpoint.preserve_carried = true;
            checkpoint.phase = Phase::Ready;
            store.save(&checkpoint).unwrap();
            let acknowledged = store.checkpoint_status().unwrap().unwrap().digest;
            let ready = store.read_bytes().unwrap().unwrap();
            assert_eq!(checkpoint.adoption_ready_digest(&ready).unwrap(), None);
            checkpoint.phase = Phase::Restoring;
            store.save(&checkpoint).unwrap();
            let restored = store.load().unwrap().unwrap();
            assert_eq!(
                restored
                    .adoption_ready_digest(&store.read_bytes().unwrap().unwrap())
                    .unwrap()
                    .as_deref(),
                Some(acknowledged.as_str())
            );
            checkpoint.preserve_carried = false;
            assert_eq!(checkpoint.adoption_ready_digest(&ready).unwrap(), None);
            assert_eq!(
                store.checkpoint_status().unwrap().unwrap().phase,
                Phase::Restoring
            );
        }

        #[test]
        fn checkpoint_status_refuses_unknown_or_incomplete_envelopes_without_mutation() {
            let directory = tempfile::tempdir().unwrap();
            let store = Store::open(directory.path()).unwrap();
            let valid: serde_json::Value = serde_json::from_slice(STATUS_CHECKPOINT).unwrap();
            let mut cases = vec![b"not json".to_vec(), b"{}".to_vec()];
            for version in [0, VERSION + 1] {
                let mut envelope = valid.clone();
                envelope["version"] = version.into();
                cases.push(serde_json::to_vec(&envelope).unwrap());
            }
            for field in ["host_session_id", "boot_id", "host_incarnation"] {
                let mut envelope = valid.clone();
                envelope["proof"][field] = "".into();
                cases.push(serde_json::to_vec(&envelope).unwrap());
            }
            for field in ["proof", "phase"] {
                let mut envelope = valid.clone();
                envelope[field] = "malformed".into();
                cases.push(serde_json::to_vec(&envelope).unwrap());
            }
            for bytes in cases {
                write_status_fixture(&store, &bytes);
                assert!(store.checkpoint_status().is_err());
                assert_eq!(std::fs::read(&store.path).unwrap(), bytes);
            }
        }

        #[test]
        fn checkpoint_status_reuses_private_file_and_byte_limit_checks() {
            use std::os::unix::fs::{PermissionsExt, symlink};
            let directory = tempfile::tempdir().unwrap();
            let store = Store::open(directory.path()).unwrap();
            write_status_fixture(&store, STATUS_CHECKPOINT);
            // Exercise a foreign owner when this test user has CAP_CHOWN;
            // unprivileged runs still exercise every readable-file safeguard.
            let owned = std::fs::File::open(&store.path).unwrap();
            let uid = crate::daemon::current_uid();
            if unsafe { libc::fchown(std::os::fd::AsRawFd::as_raw_fd(&owned), uid + 1, u32::MAX) }
                == 0
            {
                assert!(store.checkpoint_status().is_err());
                assert_eq!(
                    unsafe { libc::fchown(std::os::fd::AsRawFd::as_raw_fd(&owned), uid, u32::MAX) },
                    0
                );
            }
            std::fs::set_permissions(&store.path, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(store.checkpoint_status().is_err());
            assert_eq!(std::fs::read(&store.path).unwrap(), STATUS_CHECKPOINT);
            std::fs::set_permissions(&store.path, std::fs::Permissions::from_mode(0o600)).unwrap();
            let alias = directory.path().join("alias.json");
            std::fs::hard_link(&store.path, &alias).unwrap();
            assert!(store.checkpoint_status().is_err());
            std::fs::remove_file(&alias).unwrap();
            std::fs::rename(&store.path, &alias).unwrap();
            symlink(&alias, &store.path).unwrap();
            assert!(store.checkpoint_status().is_err());
            assert_eq!(std::fs::read(&alias).unwrap(), STATUS_CHECKPOINT);
            std::fs::remove_file(&store.path).unwrap();
            std::fs::rename(&alias, &store.path).unwrap();
            let mut oversized = STATUS_CHECKPOINT.to_vec();
            oversized.resize(MAX_BYTES as usize + 1, b' ');
            write_status_fixture(&store, &oversized);
            assert!(store.checkpoint_status().is_err());
            assert_eq!(std::fs::metadata(&store.path).unwrap().len(), MAX_BYTES + 1);
            assert_eq!(std::fs::read(&store.path).unwrap(), oversized);
        }

        pub(super) fn recovered_fixture(provider: crate::agent::Provider) -> RecoveredChat {
            let source = chat::Session {
                id: crate::model::TerminalId::new(),
                launch: chat::Launch {
                    provider,
                    recipe: crate::model::LaunchRecipe {
                        program: provider.executable().into(),
                        arguments: vec![],
                        working_directory: "/fixture".into(),
                        environment: Default::default(),
                        unset_environment: Default::default(),
                    },
                    session_id: Some(uuid::Uuid::new_v4().to_string()),
                    draft_model: None,
                },
                proof: Some(HostSessionProof {
                    host_session_id: "host".into(),
                    boot_id: "boot".into(),
                    host_incarnation: "source".into(),
                }),
                terminal: None,
                owned_codex_listener: None,
                native_continuity: Default::default(),
            };
            let mut replacement = source.clone();
            replacement.proof.as_mut().unwrap().host_incarnation = "replacement".into();
            RecoveredChat {
                evidence: Chat {
                    launch: source.launch.clone(),
                    source,
                    previous_sources: vec![],
                },
                replacement,
                aliases: vec![],
            }
        }

        /// A Codex chat whose replacement kept the listener cagents owns.
        fn owned_codex_fixture() -> RecoveredChat {
            let mut entry = recovered_fixture(crate::agent::Provider::Codex);
            let socket = PathBuf::from(format!(
                "/private/var/tmp/cagents-codex-{}/control.sock",
                entry.replacement.id
            ));
            let owner = chat::OwnedCodexListener {
                socket: socket.clone(),
                allocator: entry.evidence.source.proof.clone().unwrap(),
            };
            entry.evidence.source.owned_codex_listener = Some(owner.clone());
            entry.replacement.owned_codex_listener = Some(owner);
            let args = vec!["--remote".into(), format!("unix://{}", socket.display())];
            entry.evidence.source.launch.recipe.arguments = args.clone();
            entry.replacement.launch.recipe.arguments = args.clone();
            entry.evidence.launch.recipe.arguments = args;
            entry
        }

        /// Darwin's start connects to what this returns, also when releasing
        /// the reservation failed after the archive.
        #[test]
        fn an_update_set_aside_reconnects_no_codex_chat() {
            let directory = tempfile::tempdir().unwrap();
            let store = Store::open(directory.path()).unwrap();
            let entry = owned_codex_fixture();
            let original = entry.evidence.source.clone();
            let source = original.proof.clone().unwrap();
            let claimant = entry.replacement.proof.clone().unwrap();
            store.record_recovered(&[entry]).unwrap();
            let mut checkpoint =
                Checkpoint::new(source.clone(), Vec::new(), Vec::new(), Vec::new());
            checkpoint.phase = Phase::Ready;
            store.save(&checkpoint).unwrap();

            let [job, another] = [(); 2].map(|()| uuid::Uuid::new_v4().to_string());
            let reconnected = |job: &str| {
                store
                    .reconnectable_codex(job, std::slice::from_ref(&original), &claimant)
                    .unwrap()
                    .len()
            };
            assert_eq!(reconnected(&job), 1);
            store.archive_claimed_update(&job, &source).unwrap();
            assert_eq!(reconnected(&job), 0);
            assert_eq!(reconnected(&another), 1, "only that update was set aside");
        }

        #[cfg(all(target_os = "macos", feature = "host"))]
        #[test]
        fn selected_codex_reconnect_requires_the_exact_claimants_owned_thread() {
            let mut entry = owned_codex_fixture();
            let original = entry.evidence.source.clone();
            let claimant = entry.replacement.proof.clone().unwrap();
            let lineage = RecoveredChats::fixture(entry.clone());
            let candidates =
                lineage.reconnectable_codex(std::slice::from_ref(&original), &claimant);
            assert_eq!(candidates.len(), 1);
            let candidate = &candidates[0];
            assert_eq!(candidate.source, entry.replacement);
            assert!(
                candidate
                    .previous_sources
                    .iter()
                    .any(|alias| alias.source == original)
            );
            assert!(
                lineage
                    .reconnectable_codex(&[original.clone()], original.proof.as_ref().unwrap())
                    .is_empty()
            );

            let mut lost = original.clone();
            lost.launch
                .recipe
                .arguments
                .push("--another-listener".into());
            assert!(lineage.reconnectable_codex(&[lost], &claimant).is_empty());

            entry.replacement.owned_codex_listener = None;
            let unowned = RecoveredChats::fixture(entry);
            assert!(
                unowned
                    .reconnectable_codex(&[original], &claimant)
                    .is_empty()
            );
        }

        #[test]
        fn recovered_chat_lineage_proves_claude_and_codex_only_for_exact_serving_replacement() {
            for provider in [
                crate::agent::Provider::Claude,
                crate::agent::Provider::Codex,
            ] {
                let directory = tempfile::tempdir().unwrap();
                let store = Store::open(directory.path()).unwrap();
                let entry = recovered_fixture(provider);
                let source = &entry.evidence.source;
                let current = &entry.replacement;
                let serving = current.proof.as_ref().unwrap();
                assert!(
                    !store
                        .recovered_chats()
                        .unwrap()
                        .proves(source, current, serving)
                );
                assert!(!store.path.with_file_name(RECOVERED_FILE).exists());
                store
                    .record_recovered(std::slice::from_ref(&entry))
                    .unwrap();
                let path = store.path.with_file_name(RECOVERED_FILE);
                let before = std::fs::read(&path).unwrap();
                let evidence = store.recovered_chats().unwrap();
                assert!(evidence.proves(source, current, serving), "{provider:?}");
                assert!(!evidence.proves(source, current, source.proof.as_ref().unwrap()));
                for mutation in 0..7 {
                    let mut changed = current.clone();
                    match mutation {
                        0 => changed.proof.as_mut().unwrap().host_incarnation = "foreign".into(),
                        1 => changed.launch.session_id = Some(uuid::Uuid::new_v4().to_string()),
                        2 => changed.launch.recipe.arguments.push("--different".into()),
                        3 => changed.id = crate::model::TerminalId::new(),
                        4 => changed.proof = None,
                        5 => {
                            changed.native_continuity =
                                chat::NativeContinuity::RetainedClaudeActor { protocol: 2 }
                        }
                        _ => {
                            changed
                                .launch
                                .recipe
                                .environment
                                .insert("ACCOUNT".into(), "other".into());
                        }
                    }
                    assert!(
                        !evidence.proves(source, &changed, serving),
                        "replacement mutation {mutation}"
                    );
                }
                let mut unissued_successor = current.clone();
                unissued_successor.proof.as_mut().unwrap().host_incarnation =
                    "unissued-successor".into();
                assert!(
                    !evidence.proves(
                        source,
                        &unissued_successor,
                        unissued_successor.proof.as_ref().unwrap()
                    ),
                    "matching a foreign serving proof is insufficient without its exact issued replacement"
                );
                let mut foreign_source = source.clone();
                foreign_source.proof.as_mut().unwrap().host_incarnation = "foreign".into();
                assert!(!evidence.proves(&foreign_source, current, serving));
                assert_eq!(std::fs::read(path).unwrap(), before);
                assert!(
                    store.load().unwrap().is_none(),
                    "reading lineage cannot mint a replay checkpoint"
                );
            }
        }

        #[test]
        fn recovered_journal_omits_duplicate_pairs_without_losing_old_panes() {
            let directory = tempfile::tempdir().unwrap();
            let store = Store::open(directory.path()).unwrap();
            let mut entry = recovered_fixture(crate::agent::Provider::Claude);
            let mut earlier = entry.evidence.source.clone();
            earlier.proof.as_mut().unwrap().host_incarnation = "earlier".into();
            let confirmed = earlier.clone();
            earlier.launch.session_id = None;
            let mut distinct = earlier.clone();
            distinct.proof.as_mut().unwrap().host_incarnation = "other-launch".into();
            let mut distinct_launch = entry.evidence.launch.clone();
            distinct_launch
                .recipe
                .arguments
                .push("--saved-resume".into());
            let mut distinct_confirmed = distinct.clone();
            distinct_confirmed.launch.session_id = distinct_launch.session_id.clone();
            entry.evidence.previous_sources = vec![
                ChatSource {
                    source: earlier.clone(),
                    launch: entry.evidence.launch.clone(),
                },
                ChatSource {
                    source: distinct.clone(),
                    launch: distinct_launch,
                },
            ];
            entry.aliases = vec![
                confirmed.clone(),
                distinct.clone(),
                distinct_confirmed.clone(),
            ];
            store
                .record_recovered(std::slice::from_ref(&entry))
                .unwrap();
            let path = store.path.with_file_name(RECOVERED_FILE);
            let first = std::fs::read(&path).unwrap();
            let written = store.read_recovered().unwrap();
            assert!(
                written[&entry.replacement.id]
                    .entry
                    .aliases
                    .contains(&distinct)
            );
            store
                .record_recovered(std::slice::from_ref(&entry))
                .unwrap();
            let repeated = std::fs::read(&path).unwrap();
            assert_eq!(repeated.len(), first.len());
            assert!(
                repeated == first,
                "repeating the recovered write must be byte-idempotent"
            );

            let mut next = entry.clone();
            next.evidence.source = entry.replacement.clone();
            next.evidence.previous_sources.clear();
            next.aliases.clear();
            next.replacement.proof.as_mut().unwrap().host_incarnation = "later".into();
            store.record_recovered(std::slice::from_ref(&next)).unwrap();
            let recovered = store.recovered_chats().unwrap();
            let serving = next.replacement.proof.as_ref().unwrap();
            for saved_pane in [
                &earlier,
                &confirmed,
                &distinct,
                &distinct_confirmed,
                &entry.evidence.source,
                &entry.replacement,
            ] {
                assert!(recovered.proves(saved_pane, &next.replacement, serving));
            }
        }

        #[test]
        fn recovered_chat_lineage_reads_exact_recorded_aliases_and_rejects_ambiguous_reports() {
            let directory = tempfile::tempdir().unwrap();
            let store = Store::open(directory.path()).unwrap();
            let mut entry = recovered_fixture(crate::agent::Provider::Claude);
            let mut earlier = entry.evidence.source.clone();
            earlier.proof.as_mut().unwrap().host_incarnation = "earlier".into();
            entry.aliases.push(earlier.clone());
            let mut early_unconfirmed = earlier.clone();
            early_unconfirmed.launch.session_id = None;
            entry.evidence.previous_sources.push(ChatSource {
                source: early_unconfirmed.clone(),
                launch: earlier.launch.clone(),
            });
            store.record_recovered(&[entry.clone()]).unwrap();
            let evidence = store.recovered_chats().unwrap();
            let serving = entry.replacement.proof.as_ref().unwrap();
            assert!(evidence.proves(&earlier, &entry.replacement, serving));
            assert!(evidence.proves(&early_unconfirmed, &entry.replacement, serving));
            let path = store.path.with_file_name(RECOVERED_FILE);
            for (version, conversations) in [
                (1, vec![entry.clone(), entry.clone()]),
                (2, vec![entry.clone()]),
            ] {
                let bytes = serde_json::to_vec(&UnattachedReport {
                    version,
                    conversations,
                })
                .unwrap();
                std::fs::write(&path, &bytes).unwrap();
                assert!(store.recovered_chats().is_err());
                assert_eq!(std::fs::read(&path).unwrap(), bytes);
            }
            std::fs::write(&path, b"malformed").unwrap();
            assert!(store.recovered_chats().is_err());
            assert_eq!(std::fs::read(path).unwrap(), b"malformed");
        }

        #[test]
        fn selected_reconnect_budget_includes_both_holder_frames_and_thread_confirmation() {
            use std::time::Duration;

            assert_eq!(selected_reconnect_allowance(0), Duration::ZERO);
            assert_eq!(selected_reconnect_allowance(5), Duration::from_secs(375));
            assert_eq!(
                selected_reconnect_allowance(MAX_CHATS + 1),
                selected_reconnect_allowance(MAX_CHATS)
            );
        }

        #[test]
        fn startup_budget_without_inventory_allows_provider_restoration() {
            let directory = tempfile::tempdir().unwrap();
            let store = Store::open(directory.path()).unwrap();
            assert_eq!(
                store.startup_timeout().unwrap(),
                std::time::Duration::from_secs(30)
            );
            let mut file = std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(&store.path)
                .unwrap();
            file.write_all(br#"{"version":3,"terminals":[],"chats":[]}"#)
                .unwrap();
            assert_eq!(
                store.startup_timeout().unwrap(),
                std::time::Duration::from_secs(30)
            );
        }

        #[test]
        fn startup_budget_counts_sequential_items_and_rejects_untrusted_inventory() {
            let directory = tempfile::tempdir().unwrap();
            let store = Store::open(directory.path()).unwrap();
            assert_eq!(store.startup_timeout().unwrap(), STARTUP_BASE);
            let save = |bytes: &[u8]| {
                let mut file = std::fs::OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .mode(0o600)
                    .open(&store.path)
                    .unwrap();
                file.write_all(bytes).unwrap();
            };
            save(br#"{"version":1,"terminals":[{"nested":["ignored"]},{}],"chats":[{}]}"#);
            assert_eq!(
                store.startup_timeout().unwrap(),
                std::time::Duration::from_secs(120)
            );
            save(br#"{"version":2,"terminals":[{}],"carried":[{},{}],"chats":[]}"#);
            assert_eq!(
                store.startup_timeout().unwrap(),
                std::time::Duration::from_secs(70)
            );
            save(br#"{"version":3,"terminals":[],"chats":[]}"#);
            assert!(store.startup_timeout().is_ok());
            save(
                &serde_json::to_vec(&serde_json::json!({
                    "version": VERSION + 1,
                    "terminals": [],
                    "chats": [],
                }))
                .unwrap(),
            );
            assert!(store.startup_timeout().is_err());
            save(br#"{"version":1,"terminals":[],"chats":["#);
            assert!(store.startup_timeout().is_err());
            for chats in [129, MAX_CHATS] {
                save(
                    &serde_json::to_vec(&serde_json::json!({
                        "version": VERSION, "terminals": [],
                        "chats": vec![serde_json::Value::Null; chats],
                    }))
                    .unwrap(),
                );
                assert_eq!(
                    store.startup_timeout().unwrap(),
                    STARTUP_BASE + std::time::Duration::from_secs(30 * chats as u64)
                );
            }
            for (terminals, chats) in [(MAX_TERMINALS + 1, 0), (0, MAX_CHATS + 1)] {
                save(
                    &serde_json::to_vec(&serde_json::json!({
                        "version": VERSION,
                        "terminals": vec![serde_json::Value::Null; terminals],
                        "chats": vec![serde_json::Value::Null; chats],
                    }))
                    .unwrap(),
                );
                assert!(store.startup_timeout().is_err());
            }
            save(br#"{"version":1,"terminals":[],"chats":[]}"#);
            std::fs::File::options()
                .write(true)
                .open(&store.path)
                .unwrap()
                .set_len(MAX_BYTES + 1)
                .unwrap();
            assert!(store.startup_timeout().is_err());
            save(br#"{"version":1,"terminals":[],"chats":[]}"#);
            std::fs::set_permissions(&store.path, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(store.startup_timeout().is_err());
        }
    }
}

/// The option of `cagents daemon abandon-upgrade` that answers for agents still
/// running. A refusal names it.
pub const IGNORE_RUNNING_AGENTS: &str = "--ignore-running-agents";

/// This installation's command as a person can type it in a terminal: `cagents`
/// where that runs it, and its path elsewhere. Until an update has finished,
/// `cagents` can still be the version it replaces, which would set the update
/// aside without looking for running agents.
pub fn this_command() -> String {
    crate::companion::Product::Cli.beside_current().map_or_else(
        |_| "cagents".into(),
        |cli| command_for(&cli, std::env::var_os("PATH").as_deref()),
    )
}

fn command_for(cli: &std::path::Path, search: Option<&std::ffi::OsStr>) -> String {
    let found = search
        .into_iter()
        .flat_map(std::env::split_paths)
        .find_map(|directory| directory.join("cagents").canonicalize().ok());
    match cli.canonicalize() {
        Ok(this) if found.as_ref() != Some(&this) => {
            crate::process::shell_quote(&cli.display().to_string())
        }
        _ => "cagents".into(),
    }
}

/// What [`abandon`] does about agent programs the interrupted update left
/// behind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunningAgents {
    /// Name them and change nothing.
    Refuse,
    /// The person said to go on. An agent still at work in a chat then shares
    /// it with the one that opens the chat next.
    Ignore,
}

/// Explicitly abandon automatic replay while retaining every source descriptor.
/// Requires a stopped daemon and never replaces a previous abandoned archive.
pub fn abandon(agents: RunningAgents) -> Result<Abandoned, String> {
    abandon_after(|| match agents {
        RunningAgents::Refuse => left_running::refuse(left_running::Asked::Command),
        RunningAgents::Ignore => Ok(()),
    })
}

/// The exact checkpoint that keeps the daemon from starting, for a window that
/// asks a person whether to go on without it. While they decide, another window
/// can set it aside, and another computer that shares the data can move it on.
#[cfg(any(feature = "host", feature = "ui"))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefusedUpdate {
    digest: String,
}

#[cfg(any(feature = "host", feature = "ui"))]
impl RefusedUpdate {
    /// An update that stopped partway in this boot.
    pub fn interrupted() -> Result<Option<Self>, String> {
        Self::observe(handoff::Store::interrupted_update)
    }

    /// An update of another boot, whatever its phase.
    pub fn from_another_boot() -> Result<Option<Self>, String> {
        Self::observe(handoff::Store::update_from_another_boot)
    }

    fn observe(
        refused: impl FnOnce(&handoff::Store) -> Result<Option<handoff::CheckpointStatus>, String>,
    ) -> Result<Option<Self>, String> {
        let Some(store) = handoff::Store::observe_existing()? else {
            return Ok(None);
        };
        Ok(refused(&store)?.map(|checkpoint| Self {
            digest: checkpoint.digest,
        }))
    }

    /// [`abandon`] for a person who asked only to open cagents. An agent program
    /// that could still work in a chat refuses this. Does nothing once the
    /// checkpoint differs or is gone: the next start then says what it finds.
    pub fn abandon(&self) -> Result<(), String> {
        self.abandon_unless(|| left_running::refuse(left_running::Asked::Window))
    }

    fn abandon_unless(&self, refuse: impl FnOnce() -> Result<(), String>) -> Result<(), String> {
        if !self.is_in_the_way()? {
            return Ok(());
        }
        let mut admitted = false;
        let abandoned = abandon_after(|| {
            refuse()?;
            // Looking for programs took a while.
            if !self.is_in_the_way()? {
                return Err("The interrupted update changed, so nothing was set aside.".into());
            }
            admitted = true;
            Ok(())
        });
        match abandoned {
            // Such as when another window did this first and its daemon runs.
            Err(_) if !admitted && matches!(self.is_in_the_way(), Ok(false)) => Ok(()),
            abandoned => abandoned.map(drop),
        }
    }

    fn is_in_the_way(&self) -> Result<bool, String> {
        is_retained(&self.digest)
    }
}

/// Whether the checkpoint is still the exact one a person was asked about.
fn is_retained(digest: &str) -> Result<bool, String> {
    let Some(store) = handoff::Store::observe_existing()? else {
        return Ok(false);
    };
    Ok(store
        .checkpoint_status()?
        .is_some_and(|checkpoint| checkpoint.digest == digest))
}

/// The one thing an installer asks of a person while the computer hasn't been
/// restarted since the update stopped.
pub(crate) const RESTART_AND_INSTALL: &str = "Restart this computer, then run the installer again.";

/// The installers' option that answers their question about an interrupted
/// update with yes.
pub(crate) const SET_ASIDE_INTERRUPTED_UPDATE: &str = "--set-aside-interrupted-update";

/// Refuse an installation while an agent program from before could still work
/// in a chat.
pub(crate) fn refuse_left_running(asks: InstallerAsks) -> Result<(), String> {
    left_running::refuse(left_running::Asked::Installer(asks))
}

/// [`abandon`] for a person who told an installer to go on without the
/// checkpoint `digest`. `program` is in the installation it replaces, as the
/// installer's own program isn't in one yet.
pub(crate) fn abandon_for_installer(
    digest: &str,
    program: &Path,
    asks: InstallerAsks,
) -> Result<Abandoned, String> {
    abandon_from(Some(program), || {
        refuse_left_running(asks)?;
        // The person took a while to answer.
        if is_retained(digest)? {
            Ok(())
        } else {
            Err("The interrupted update changed, so nothing was set aside. Run the installer again.".into())
        }
    })
}

/// `admit` runs while no daemon can start on this data or serves it, and while
/// no update on this computer can go on. Another computer that shares the data
/// shows its update only while a daemon runs there, not between two of them.
fn abandon_after(admit: impl FnOnce() -> Result<(), String>) -> Result<Abandoned, String> {
    // Without its path no installation can be told, and nothing else needs it.
    abandon_from(crate::process::current_executable().ok().as_deref(), admit)
}

/// A macOS update that still has the saved work can be at work, or can have
/// ended before anybody claimed it or while it returned to the old version. A
/// restart of the computer releases it in each case.
#[cfg(any(target_os = "macos", test))]
fn reservation_refusal(error: crate::update::UpdateError) -> String {
    match error {
        crate::update::UpdateError::Busy => "Another update of Cagents hasn't finished, so nothing was changed. Wait until it has finished. If it doesn't finish, restart this computer, then try again.".into(),
        error => error.to_string(),
    }
}

/// `executable` is in the installation whose update jobs count.
fn abandon_from(
    executable: Option<&Path>,
    admit: impl FnOnce() -> Result<(), String>,
) -> Result<Abandoned, String> {
    // An updater holds this also while its daemons change and nobody holds the
    // locks below.
    let _launch = crate::instance::try_shared_launch_fence().map_err(|error| {
        format!("The update can't be set aside while cagents is starting or updating, so nothing was changed. Try again when that has finished. ({error})")
    })?;
    #[cfg(target_os = "macos")]
    let _publication =
        crate::install_guard::reserve_darwin_publication().map_err(|error| error.to_string())?;
    #[cfg(target_os = "macos")]
    let reserved = crate::update::abandon_claimed_darwin_update().map_err(reservation_refusal)?;
    let paths = crate::daemon::RuntimePaths::discover().map_err(|error| error.to_string())?;
    let _lease = crate::daemon::HostLease::acquire_for_maintenance(&paths)
        .map_err(|error| error.to_string())?;
    // Declared after the lease, it is released first.
    let _state = crate::instance::state_claim::hold_daemon_state(&paths.lock)
        .map_err(|error| error.to_string())?;
    // An update in another runtime directory can be between two daemons, when
    // nobody holds the data. A macOS reservation above holds this same lease.
    #[cfg(target_os = "macos")]
    let job_runs = reserved.is_none() && executable.is_some_and(crate::update::job_runs);
    #[cfg(not(target_os = "macos"))]
    let job_runs = executable.is_some_and(crate::update::job_runs);
    if job_runs {
        return Err("The update can't be set aside while cagents is updating, so nothing was changed. Try again when that has finished.".into());
    }
    // A macOS reservation can outlast its checkpoint and still be in the way.
    #[cfg(target_os = "macos")]
    let reservation_left = reserved.is_some();
    #[cfg(not(target_os = "macos"))]
    let reservation_left = false;
    // One that can't be read is still archived below.
    let is_there = handoff::Store::existing()?
        .is_some_and(|store| !matches!(store.has_checkpoint(), Ok(false)));
    if !reservation_left && !is_there {
        return Err("There is no interrupted update to set aside, so nothing was changed.".into());
    }
    admit()?;
    let store = handoff::Store::discover()?;
    // Read first: an unreadable checkpoint is still archived, as abandoning is
    // how an operator gets past one.
    let checkpoint_only = store.checkpoint_only_identities();
    // Also first, as a reboot's: the note without the archive does no harm.
    store.note_abandonment().map_err(|error| {
        format!("The interrupted update could not be noted for the next start, so nothing was changed. ({error})")
    })?;
    #[cfg(target_os = "macos")]
    let archive = match reserved {
        Some(reserved) => reserved.archive(&store)?,
        None => store.archive()?,
    };
    #[cfg(not(target_os = "macos"))]
    let archive = store.archive()?;
    Ok(Abandoned {
        archive,
        checkpoint_only,
    })
}

/// An archived checkpoint and the conversation IDs only it recorded, which the
/// next daemon saves to the agents and panes still showing those chats.
#[derive(Debug)]
pub struct Abandoned {
    pub archive: std::path::PathBuf,
    /// `None` when the checkpoint could not be read.
    pub checkpoint_only: Option<Vec<handoff::CheckpointIdentity>>,
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod floor_archive_tests {
    use super::handoff::Store;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn floor_archives_stale_bytes_without_replaying_or_replacing_prior_evidence() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        assert!(store.archive_floor().unwrap().is_none());
        let write_checkpoint = |bytes: &[u8]| {
            std::fs::write(&store.path, bytes).unwrap();
            std::fs::set_permissions(&store.path, std::fs::Permissions::from_mode(0o600)).unwrap();
        };
        // Even an unreadable historical payload must be kept as evidence,
        // rather than deserialized by the destination's boot path.
        write_checkpoint(b"historical checkpoint bytes");
        let first = store.archive_floor().unwrap().unwrap();
        assert!(!store.path.exists());
        assert_eq!(
            std::fs::read(&first).unwrap(),
            b"historical checkpoint bytes"
        );
        write_checkpoint(b"another refused checkpoint");
        let second = store.archive_floor().unwrap().unwrap();
        assert_ne!(first, second);
        assert!(!store.path.exists());
        assert_eq!(
            std::fs::read(first).unwrap(),
            b"historical checkpoint bytes"
        );
        assert_eq!(
            std::fs::read(second).unwrap(),
            b"another refused checkpoint"
        );
    }
}
