//! Shared exact-session recovery authority and durable daemon upgrade handoff.
pub mod floor;
pub mod recovery;
#[cfg(all(target_os = "macos", any(feature = "host", feature = "ui")))]
mod surviving_darwin;
#[cfg(any(feature = "host", feature = "ui"))]
use crate::lineage_birth::LineageBirth;
use crate::model::HostSessionProof;
use crate::model::{BootId, LaunchRecipe, TerminalSession};
#[cfg(any(feature = "host", feature = "ui", test))]
use std::fs;
#[cfg(any(feature = "host", feature = "ui"))]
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
/// enough evidence to replay a command during an upgrade.
fn recoverable_shell(recipe: &LaunchRecipe) -> bool {
    let Ok(shell) = LaunchRecipe::shell(recipe.working_directory.clone()) else {
        return false;
    };
    shell.program == recipe.program
        && shell.arguments == recipe.arguments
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
        use crate::agent::Provider;

        let Some((provider, _)) = self.exact_identity else {
            return false;
        };
        let Some(name) = executable.file_name().and_then(|name| name.to_str()) else {
            return false;
        };
        let name = name.strip_suffix(" (deleted)").unwrap_or(name);
        arguments.next(); // argv[0] is supplied by the caller, not the kernel.
        let observed = match name {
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
            name => Provider::from_program(name),
        };
        observed == Some(provider) && self.has_conversation_selector(arguments)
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
        use crate::agent::Provider;

        let Some((provider, id)) = self.exact_identity else {
            return false;
        };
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

    fn carries_marker<'a>(&self, mut entries: impl Iterator<Item = &'a [u8]>) -> bool {
        entries.any(|entry| self.markers.iter().any(|marker| entry == marker.as_bytes()))
    }
}

/// The published npm package gives Bun this script via its `omp` bin entry.
#[cfg(any(feature = "host", feature = "ui"))]
fn is_omp_package_cli(script: &[u8]) -> bool {
    use std::os::unix::ffi::OsStrExt;

    Path::new(std::ffi::OsStr::from_bytes(script))
        .ends_with("node_modules/@oh-my-pi/pi-coding-agent/dist/cli.js")
}

/// Nix's wrapProgram execs the hidden binary while preserving the wrapper's argv[0].
#[cfg(any(feature = "host", feature = "ui"))]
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
#[cfg(any(feature = "host", feature = "ui"))]
fn settle<T, E>(mut read: impl FnMut() -> Result<T, E>) -> Result<T, E> {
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
#[cfg(any(feature = "host", feature = "ui"))]
#[derive(Default)]
struct ProcessTable {
    parents: std::collections::HashMap<u32, u32>,
    sessions: std::collections::HashMap<u32, u32>,
    starts: std::collections::HashMap<u32, u64>,
}

/// The fields of `/proc/<pid>/stat` after the parenthesized name, which can
/// itself contain spaces and parentheses.
#[cfg(any(feature = "host", feature = "ui"))]
fn stat_fields(stat: &str) -> Option<Vec<&str>> {
    Some(stat.rsplit_once(')')?.1.split_whitespace().collect())
}

/// Indices into [`stat_fields`]: the stat field number less three.
#[cfg(any(feature = "host", feature = "ui"))]
mod stat_field {
    pub(super) const STATE: usize = 0;
    pub(super) const PARENT: usize = 1;
    pub(super) const SESSION: usize = 3;
    pub(super) const START: usize = 19;
}

#[cfg(any(feature = "host", feature = "ui"))]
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
            let stat = match fs::read_to_string(entry.path().join("stat")) {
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
            && fs::read_to_string(path.join("stat")).is_ok_and(|stat| {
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
            let stat = match fs::read_to_string(path.join("stat")) {
                Ok(stat) => stat,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    return Ok(Inspected::Unrelated);
                }
                Err(error) => return Err(process_error(error)),
            };
            if stat.rsplit_once(')').is_some_and(|(_, fields)| {
                let fields: Vec<_> = fields.split_whitespace().collect();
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
            let stat = match fs::read_to_string(path.join("stat")) {
                Ok(stat) => stat,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    return Ok(Inspected::Unrelated);
                }
                Err(error) => return Err(process_error(error)),
            };
            let published_empty = stat.rsplit_once(')').is_some_and(|(_, fields)| {
                // Fields after comm begin at 3; env_start/env_end are 50/51.
                let mut fields = fields.split_whitespace().skip(47);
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
        let stat = match fs::read_to_string(path.join("stat")) {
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
            let stat = fs::read_to_string(monitor.join("stat")).ok()?;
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
        let status = fs::read_to_string(monitor.join("status")).ok()?;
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
        let Ok(stat) = fs::read_to_string(path.join("stat")) else {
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

#[cfg(any(feature = "host", feature = "ui"))]
fn process_name(process: &Path) -> Option<String> {
    fs::read_to_string(process.join("comm"))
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
    let Ok(stat) = fs::read_to_string(process.join("stat")) else {
        return false;
    };
    let detached = stat.rsplit_once(')').is_some_and(|(_, fields)| {
        // Fields after comm start at 3; tty_nr is field 7.
        fields.split_whitespace().nth(4) == Some("0")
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

#[cfg(any(feature = "host", feature = "ui"))]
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

#[cfg(any(feature = "host", feature = "ui"))]
pub(crate) fn process_error(error: io::Error) -> String {
    format!("cannot rule out surviving terminal processes; automatic recovery is unsafe: {error}")
}

pub mod handoff {
    use super::*;
    use crate::chat;
    use crate::fs_safety;
    use crate::terminal_ipc::TerminalSpawnOptions;
    use serde::{Deserialize, Serialize};
    use sha2::{Digest, Sha256};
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
    #[cfg(target_os = "macos")]
    const ABANDONED_JOB_PREFIX: &str = "daemon-upgrade.abandoned.";

    #[cfg(target_os = "macos")]
    fn canonical_job(job: &str) -> bool {
        uuid::Uuid::parse_str(job).is_ok_and(|id| id.to_string() == job)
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
            }
        }

        /// The oldest version that can hold this checkpoint.
        fn format(&self) -> u16 {
            if self.chats.iter().any(|chat| {
                matches!(
                    chat.source.native_continuity,
                    chat::NativeContinuity::RetainedClaudeActor { .. }
                )
            }) {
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
            for carried in &self.carried {
                if !ids.insert(carried.source.id) {
                    return Err("Upgrade terminal source is inconsistent".into());
                }
                lineage(
                    &carried.source,
                    &carried.previous_sources,
                    &carried.relaunches,
                )?;
                // A carried agent is still the writer of its conversation,
                // whether it was launched into it or was last seen in it.
                let observed = carried
                    .source
                    .resume_hint
                    .as_deref()
                    .and_then(crate::model::agent_recovery::recipe_from_hint);
                let mut writes = [Some(&carried.source.launch), observed.as_ref()]
                    .into_iter()
                    .flatten()
                    .filter_map(exact_conversation)
                    .map(|(provider, id)| (provider.executable(), id))
                    .collect::<Vec<_>>();
                writes.dedup();
                if writes.into_iter().any(|conversation| {
                    conversations
                        .insert(conversation, carried.source.id)
                        .is_some()
                }) {
                    return Err("Upgrade checkpoint contains duplicate conversation writers".into());
                }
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
                            && chat.launch.terminal_recipe().as_ref() == Some(&terminal.recipe)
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
                if chat.source.has_unnamed_retained_claude_actor()
                    && chat.launch.session_id.is_none()
                {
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
            Ok(Some(format!("{:x}", Sha256::digest(&bytes))))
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
            || chat.launch.terminal_recipe().as_ref() != Some(&terminal.recipe)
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
        if matches!(
            source.native_continuity,
            chat::NativeContinuity::RetainedClaudeActor { .. }
        ) && source
            .launch
            .session_id
            .as_ref()
            .is_some_and(|id| Some(id) != launch.session_id.as_ref())
        {
            return Err("Upgrade native confirmed identity is inconsistent".into());
        }
        if source.has_unnamed_retained_claude_actor() && launch.session_id.is_none() {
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
        (!matches!(
            saved.native_continuity,
            chat::NativeContinuity::RetainedClaudeActor { .. }
        ) || (saved.has_valid_native_continuity()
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

        pub(super) fn read_bytes(&self) -> Result<Option<Vec<u8>>, String> {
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
                digest: format!("{:x}", Sha256::digest(&bytes)),
            }))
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
            let digest = format!("{:x}", Sha256::digest(&bytes));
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
            if format!("{:x}", Sha256::digest(&bytes)) != expected_digest {
                return Err(
                    "Upgrade checkpoint changed before its restore phase transition".into(),
                );
            }
            let bytes = checkpoint_phase_bytes(&bytes, to)?;
            self.write_named(FILE, &bytes)?;
            Ok(format!("{:x}", Sha256::digest(&bytes)))
        }

        #[cfg(all(target_os = "macos", feature = "host"))]
        pub(crate) fn load_with_digest(
            &self,
        ) -> Result<Option<(Checkpoint, String, Option<String>)>, String> {
            self.read_bytes()?
                .map(|bytes| {
                    let checkpoint = decode_checkpoint(&bytes)?;
                    let ready_digest = checkpoint.adoption_ready_digest(&bytes)?;
                    Ok((
                        checkpoint,
                        format!("{:x}", Sha256::digest(&bytes)),
                        ready_digest,
                    ))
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
            self.publish_named(INSTALLED_ACTIVATION, bytes, fs_safety::rename_new_within)
        }

        #[cfg(target_os = "macos")]
        pub(crate) fn retire_installed_activation(&self) -> Result<(), String> {
            fs_safety::unlink_within(&self.root, OsStr::new(INSTALLED_ACTIVATION))
                .map_err(|error| error.to_string())?;
            fs_safety::sync_directory(&self.root).map_err(|error| error.to_string())
        }

        /// Atomically and durably replaces `name` with `bytes`.
        #[cfg(any(feature = "host", test))]
        pub(super) fn write_named(&self, name: &str, bytes: &[u8]) -> Result<(), String> {
            self.publish_named(name, bytes, fs_safety::rename_within)
        }

        /// Atomically and durably creates `name`, preserving any prior evidence.
        pub(super) fn create_named(&self, name: &str, bytes: &[u8]) -> Result<(), String> {
            self.publish_named(name, bytes, fs_safety::rename_new_within)
        }

        fn publish_named(
            &self,
            name: &str,
            bytes: &[u8],
            rename: impl FnOnce(&fs_safety::Root, &OsStr, &OsStr) -> Result<(), fs_safety::ResolveError>,
        ) -> Result<(), String> {
            let (mut file, temporary) = fs_safety::create_temporary_in(&self.root, 0o600)
                .map_err(|error| error.to_string())?;
            let result = (|| {
                file.write_all(bytes).map_err(|error| error.to_string())?;
                file.sync_all().map_err(|error| error.to_string())?;
                rename(&self.root, &temporary, OsStr::new(name))
                    .map_err(|error| error.to_string())?;
                fs_safety::sync_directory(&self.root).map_err(|error| error.to_string())
            })();
            if result.is_err() {
                let _ = fs_safety::unlink_within(&self.root, &temporary);
            }
            result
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

        pub fn archive(&self) -> Result<PathBuf, String> {
            self.archive_as(ABANDONED_FILE)
        }

        /// Keep the exact failed job separate from any earlier abandonment.
        /// A retry can finish releasing its reservation after the archive moved.
        #[cfg(target_os = "macos")]
        pub(crate) fn archive_claimed_update(
            &self,
            job: &str,
            source: &HostSessionProof,
        ) -> Result<PathBuf, String> {
            if !canonical_job(job) {
                return Err("Invalid abandoned update job".into());
            }
            let name = format!("{ABANDONED_JOB_PREFIX}{job}.json");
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

        /// An abandoned checkpoint supplies only saved conversation IDs. One
        /// unreadable archive leaves the other archives available to the caller.
        #[cfg(any(feature = "host", test))]
        pub fn abandoned_checkpoints(
            &self,
        ) -> Result<impl Iterator<Item = Result<Checkpoint, String>> + '_, String> {
            #[cfg(target_os = "macos")]
            let jobs = {
                let entries =
                    fs_safety::directory_entries_beneath(&self.root, Path::new(""), 65_536)
                        .map_err(|error| error.to_string())?;
                let mut jobs: Vec<_> = entries
                    .into_iter()
                    .filter_map(|entry| entry.into_string().ok())
                    .filter(|name| {
                        name.strip_prefix(ABANDONED_JOB_PREFIX)
                            .and_then(|job| job.strip_suffix(".json"))
                            .is_some_and(canonical_job)
                    })
                    .collect();
                jobs.sort_unstable();
                jobs.into_iter()
            };
            #[cfg(not(target_os = "macos"))]
            let jobs = std::iter::empty();
            Ok(std::iter::once(ABANDONED_FILE.to_owned())
                .chain(jobs)
                .filter_map(|name| match self.read_named(&name) {
                    Ok(Some(bytes)) => Some(
                        decode_checkpoint(&bytes)
                            .and_then(|saved| self.expand_terminal_history(saved)),
                    ),
                    Ok(None) => None,
                    Err(error) => Some(Err(error)),
                }))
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
                .publish_named(claim, evidence, |root, temporary, destination| {
                    assert!(store.read_named(claim).unwrap().is_none());
                    assert_eq!(
                        std::fs::read(directory.path().join(temporary)).unwrap(),
                        evidence
                    );
                    fs_safety::rename_new_within(root, temporary, destination)
                })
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

        #[cfg(all(target_os = "macos", feature = "host"))]
        #[test]
        fn selected_codex_reconnect_requires_the_exact_claimants_owned_thread() {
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

/// Explicitly abandon automatic replay while retaining every source descriptor.
/// Requires a stopped daemon and never replaces a previous abandoned archive.
pub fn abandon() -> Result<Abandoned, String> {
    #[cfg(target_os = "macos")]
    let _publication =
        crate::install_guard::reserve_darwin_publication().map_err(|error| error.to_string())?;
    #[cfg(target_os = "macos")]
    let reserved =
        crate::update::abandon_claimed_darwin_update().map_err(|error| error.to_string())?;
    let paths = crate::daemon::RuntimePaths::discover().map_err(|error| error.to_string())?;
    let _lease = crate::daemon::HostLease::acquire_for_maintenance(&paths)
        .map_err(|error| error.to_string())?;
    let store = handoff::Store::discover()?;
    // Read first: an unreadable checkpoint is still archived, as abandoning is
    // how an operator gets past one.
    let checkpoint_only = store.checkpoint_only_identities();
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
mod tests {
    use super::*;
    use crate::model::{HostIncarnation, HostSessionId, TerminalContinuity, TerminalId};
    use handoff::{Carried, Checkpoint, Phase, Store, Terminal};

    #[test]
    fn unreadable_process_has_one_wire_layout_on_all_platforms() {
        let process = UnreadableProcess {
            pid: 7,
            start: Some(70),
            boot: BootId::new("boot"),
            name: Some("agent".into()),
            cgroup: Some("/scope".into()),
        };
        let wire = b"\x07\x01\x46\x04boot\x01\x05agent\x01\x06/scope";
        assert_eq!(postcard::to_allocvec(&process).unwrap(), wire);
        assert_eq!(
            postcard::from_bytes::<UnreadableProcess>(wire).unwrap(),
            process
        );
    }

    #[cfg(all(target_os = "macos", feature = "ui"))]
    #[test]
    fn a_macos_device_window_can_read_the_local_update_reservation() {
        const CHILD: &str = "CAGENTS_TEST_REMOTE_WINDOW_RESERVATION";
        if std::env::var_os(CHILD).is_none() {
            let root = crate::test_fixture::tempdir().unwrap();
            let result = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "upgrade::tests::a_macos_device_window_can_read_the_local_update_reservation",
                ])
                .env(CHILD, "1")
                .env("HOME", root.path())
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}{}",
                String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr)
            );
            return;
        }

        let dirs = crate::instance::project_dirs().unwrap();
        let directory = dirs.data_local_dir().join("daemon-upgrade");
        let store = Store::open(&directory).unwrap();
        store
            .create_installed_activation(b"local reservation")
            .unwrap();
        let config = crate::device::configuration_path().unwrap();
        fs::create_dir_all(config.parent().unwrap()).unwrap();
        fs::write(
            &config,
            br#"{"devices":[{"name":"fixture","host":"fixture.invalid"}]}"#,
        )
        .unwrap();
        crate::device::select(Some("fixture")).unwrap();
        assert_eq!(
            crate::fs_safety::Root::open(&directory).unwrap_err().kind(),
            std::io::ErrorKind::Unsupported
        );
        let observed = Store::observe_existing().unwrap().unwrap();
        assert_eq!(
            observed.installed_activation().unwrap().as_deref(),
            Some(b"local reservation".as_slice())
        );
    }

    fn retained_claude_checkpoint(directory: &Path) -> Checkpoint {
        let mut checkpoint = checkpoint(directory);
        checkpoint.terminals.clear();
        let source = crate::chat::Session {
            id: TerminalId::new(),
            launch: crate::chat::Launch {
                provider: crate::agent::Provider::Claude,
                recipe: LaunchRecipe {
                    program: "claude".into(),
                    arguments: vec!["--model".into(), "fixture-haiku".into()],
                    working_directory: directory.into(),
                    environment: [(
                        "CLAUDE_CONFIG_DIR".into(),
                        directory.join("account").to_string_lossy().into_owned(),
                    )]
                    .into(),
                    unset_environment: ["ANTHROPIC_API_KEY".into()].into(),
                },
                session_id: None,
                draft_model: None,
            },
            proof: Some(checkpoint.proof.clone()),
            terminal: None,
            owned_codex_listener: None,
            native_continuity: crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 },
        };
        checkpoint.chats.push(handoff::Chat {
            launch: source.launch.clone(),
            source,
            previous_sources: Vec::new(),
        });
        checkpoint
    }

    /// #3095: abandoning says which conversations only the checkpoint
    /// identifies, and the next daemon reads them from the archive.
    #[test]
    fn abandoning_names_conversations_only_the_checkpoint_identifies() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(&directory.path().join("upgrade")).unwrap();
        let mut checkpoint = retained_claude_checkpoint(directory.path());
        let thread = uuid::Uuid::new_v4().to_string();
        checkpoint.chats[0].launch.session_id = Some(thread.clone());
        let unnamed = checkpoint.chats[0].source.clone();
        // Its descriptor already carries its ID.
        let mut named = checkpoint.chats[0].clone();
        named.source.id = TerminalId::new();
        named.source.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        named.launch.session_id = named.source.launch.session_id.clone();
        // Its provider never named it.
        let mut nameless = checkpoint.chats[0].clone();
        nameless.source.id = TerminalId::new();
        nameless.launch.session_id = None;
        checkpoint.chats.extend([named, nameless]);
        store.save(&checkpoint).unwrap();
        assert_eq!(
            store.checkpoint_only_identities(),
            Some(vec![handoff::CheckpointIdentity {
                id: unnamed.id,
                provider: crate::agent::Provider::Claude,
                conversation: thread,
                working_directory: directory.path().into(),
            }])
        );
        store.archive().unwrap();
        assert_eq!(store.checkpoint_only_identities(), None);
        assert_eq!(
            store
                .abandoned_checkpoints()
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .chats
                .len(),
            3,
            "the daemon reads the archive it saves identities from"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn claimed_update_abandonment_keeps_prior_archives_and_retries_only_its_job() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        let checkpoint = |session| {
            handoff::Checkpoint::new(
                HostSessionProof {
                    host_session_id: HostSessionId::new(session),
                    boot_id: BootId::new("same-boot"),
                    host_incarnation: HostIncarnation::new(session),
                },
                Vec::new(),
                Vec::new(),
                Vec::new(),
            )
        };
        let prior = checkpoint("prior-source");
        store.save(&prior).unwrap();
        let prior_path = store.archive().unwrap();
        let prior_bytes = fs::read(&prior_path).unwrap();

        let mut current = checkpoint("current-source");
        current.phase = Phase::Restoring;
        store.save(&current).unwrap();
        let current_bytes = fs::read(&store.path).unwrap();
        let job = uuid::Uuid::new_v4().to_string();
        let archive = store.archive_claimed_update(&job, &current.proof).unwrap();
        assert_ne!(archive, prior_path);
        assert_eq!(fs::read(&archive).unwrap(), current_bytes);
        assert_eq!(fs::read(&prior_path).unwrap(), prior_bytes);
        assert!(store.load().unwrap().is_none());
        assert_eq!(
            store.archive_claimed_update(&job, &current.proof).unwrap(),
            archive
        );
        assert!(store.archive_claimed_update(&job, &prior.proof).is_err());
        assert!(
            store
                .archive_claimed_update(&uuid::Uuid::new_v4().to_string(), &current.proof)
                .is_err()
        );
        assert_eq!(
            store
                .abandoned_checkpoints()
                .unwrap()
                .map(|checkpoint| checkpoint.unwrap().proof)
                .collect::<Vec<_>>(),
            vec![prior.proof, current.proof],
        );
    }

    #[cfg(feature = "host")]
    #[test]
    fn issued_retained_source_matches_only_recorded_raw_or_confirmed_alias() {
        let directory = tempfile::tempdir().unwrap();
        let checkpoint = retained_claude_checkpoint(directory.path());
        let mut saved = handoff::ChatSource {
            source: checkpoint.chats[0].source.clone(),
            launch: checkpoint.chats[0].launch.clone(),
        };
        saved.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        let raw = saved.source.clone();
        let mut confirmed = raw.clone();
        confirmed.launch.session_id = saved.launch.session_id.clone();
        assert!(handoff::issued_chat_source_matches(&saved, &raw));
        assert!(handoff::issued_chat_source_matches(&saved, &confirmed));
        let known_only = handoff::ChatSource {
            source: confirmed.clone(),
            launch: saved.launch.clone(),
        };
        assert!(
            !handoff::issued_chat_source_matches(&known_only, &raw),
            "a known issued identity cannot manufacture a pre-ID alias"
        );
        for mutation in 0..8 {
            let mut claimed = confirmed.clone();
            match mutation {
                0 => claimed.launch.session_id = Some(uuid::Uuid::new_v4().to_string()),
                1 => claimed.native_continuity = crate::chat::NativeContinuity::ReconnectOnly,
                2 => {
                    claimed
                        .launch
                        .recipe
                        .environment
                        .insert("CLAUDE_CONFIG_DIR".into(), "/other-account".into());
                }
                3 => claimed.launch.recipe.working_directory = "/other-project".into(),
                4 => claimed.launch.recipe.arguments.push("--other-model".into()),
                5 => claimed.proof.as_mut().unwrap().host_incarnation = "other-daemon".into(),
                6 => claimed.id = TerminalId::new(),
                _ => {
                    claimed.owned_codex_listener = Some(crate::chat::OwnedCodexListener {
                        socket: "/other-listener".into(),
                        allocator: claimed.proof.clone().unwrap(),
                    })
                }
            }
            assert!(
                !handoff::issued_chat_source_matches(&saved, &claimed),
                "mutation {mutation}"
            );
        }
    }

    #[cfg(feature = "host")]
    #[test]
    fn issued_generic_source_preserves_only_actual_pre_id_and_confirmed_aliases() {
        let directory = tempfile::tempdir().unwrap();
        for provider in [crate::agent::Provider::Codex, crate::agent::Provider::Omp] {
            let checkpoint = retained_claude_checkpoint(directory.path());
            let mut source = checkpoint.chats[0].source.clone();
            source.launch.provider = provider;
            source.launch.recipe.program = provider.executable().into();
            source.native_continuity = crate::chat::NativeContinuity::ReconnectOnly;
            let mut effective = source.launch.clone();
            effective.session_id = Some(uuid::Uuid::new_v4().to_string());
            let saved = handoff::ChatSource {
                source: source.clone(),
                launch: effective.clone(),
            };
            let mut confirmed = source.clone();
            confirmed.launch.session_id = effective.session_id.clone();
            assert!(handoff::issued_chat_source_matches(&saved, &source));
            assert!(handoff::issued_chat_source_matches(&saved, &confirmed));
            let known_only = handoff::ChatSource {
                source: confirmed.clone(),
                launch: effective,
            };
            assert!(handoff::issued_chat_source_matches(&known_only, &confirmed));
            assert!(
                !handoff::issued_chat_source_matches(&known_only, &source),
                "{provider:?}: a known source cannot manufacture a pre-ID alias"
            );
            confirmed.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
            assert!(
                !handoff::issued_chat_source_matches(&saved, &confirmed),
                "{provider:?}: neither recorded alias authorizes another conversation"
            );
        }
    }

    #[test]
    fn retained_claude_pre_id_checkpoint_requires_actor_aware_reader_and_exact_launch() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        let checkpoint = retained_claude_checkpoint(directory.path());
        checkpoint.validate().unwrap();
        store.save(&checkpoint).unwrap();
        let restored = store.load().unwrap().unwrap();
        restored.validate().unwrap();
        assert_eq!(restored.chats[0].source, checkpoint.chats[0].source);
        assert_eq!(restored.chats[0].launch, checkpoint.chats[0].launch);
        assert!(restored.chats[0].launch.terminal_recipe().is_none());
        let mut saved: serde_json::Value =
            serde_json::from_slice(&fs::read(&store.path).unwrap()).unwrap();
        assert_eq!(saved["version"], 5);
        saved["version"] = 4.into();
        fs::write(&store.path, serde_json::to_vec(&saved).unwrap()).unwrap();
        assert!(
            store.load().is_err(),
            "old readers must not relaunch an unnamed retained actor"
        );

        for mutation in 0..6 {
            let mut changed = checkpoint.clone();
            let launch = &mut changed.chats[0].launch;
            match mutation {
                0 => launch.recipe.program = "another-claude".into(),
                1 => launch.recipe.arguments.push("--different-option".into()),
                2 => launch.recipe.working_directory = "/another-project".into(),
                3 => {
                    launch
                        .recipe
                        .environment
                        .insert("CLAUDE_CONFIG_DIR".into(), "/other-account".into());
                }
                4 => launch.recipe.unset_environment.clear(),
                _ => launch.provider = crate::agent::Provider::Codex,
            }
            assert!(
                changed.validate().is_err(),
                "effective launch mutation {mutation}"
            );
        }
    }

    #[test]
    fn retained_claude_pre_id_checkpoint_rejects_invalid_owner_and_recipe_evidence() {
        let directory = tempfile::tempdir().unwrap();
        let checkpoint = retained_claude_checkpoint(directory.path());
        for mutation in 0..8 {
            let mut changed = checkpoint.clone();
            let chat = &mut changed.chats[0];
            match mutation {
                0 => {
                    chat.source.native_continuity =
                        crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 1 }
                }
                1 => {
                    chat.source.native_continuity =
                        crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 3 }
                }
                2 => chat.source.native_continuity = crate::chat::NativeContinuity::ReconnectOnly,
                3 => chat.source.proof = None,
                4 => {
                    chat.source.proof.as_mut().unwrap().host_incarnation =
                        crate::model::HostIncarnation::new("")
                }
                5 => chat.source.launch.provider = crate::agent::Provider::Codex,
                6 => chat.source.launch.recipe.program = "bash".into(),
                _ => chat.source.proof.as_mut().unwrap().boot_id = "wrong-boot".into(),
            }
            chat.launch = chat.source.launch.clone();
            assert!(
                changed.validate().is_err(),
                "owner/recipe mutation {mutation}"
            );
        }
        let mut duplicate = checkpoint.clone();
        duplicate.chats.push(duplicate.chats[0].clone());
        assert!(
            duplicate.validate().is_err(),
            "one pane cannot describe two retained owners"
        );
    }

    #[test]
    fn upgrades_relaunch_agents_unless_settings_say_otherwise() {
        let directory = tempfile::tempdir().unwrap();
        let settings = directory.path().join("settings.toml");
        assert_eq!(relaunch_agents_by_default(&settings), Ok(true));
        // Other preferences, including tables, are none of the CLI's business.
        std::fs::write(
            &settings,
            "schema_version = 3\nshow_status_bar = false\n\n[keyboard_shortcuts]\nnew_terminal = \"Ctrl+T\"\n",
        )
        .unwrap();
        assert_eq!(relaunch_agents_by_default(&settings), Ok(true));
        std::fs::write(&settings, "relaunch_agents_on_upgrade = false\n").unwrap();
        assert_eq!(relaunch_agents_by_default(&settings), Ok(false));
        // A file that may be saying no is never read as yes.
        std::fs::write(&settings, "relaunch_agents_on_upgrade = \"no\"\n").unwrap();
        assert!(relaunch_agents_by_default(&settings).is_err());
        std::fs::write(&settings, "relaunch_agents_on_upgrade = false\n[").unwrap();
        assert!(relaunch_agents_by_default(&settings).is_err());
        assert!(relaunch_agents_by_default(directory.path()).is_err());
    }

    fn checkpoint(directory: &Path) -> Checkpoint {
        let proof = HostSessionProof {
            host_session_id: HostSessionId::new("upgrade-source"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("incarnation"),
        };
        let recipe = LaunchRecipe::shell(directory.to_owned()).unwrap();
        let source = TerminalSession {
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            id: TerminalId::new(),
            launch: recipe.clone(),
            transcript_path: Some(directory.join("terminal.log")),
            resume_hint: None,
            continuity: TerminalContinuity::DetachedSameBoot {
                host_session_id: proof.host_session_id.clone(),
                boot_id: proof.boot_id.clone(),
                host_incarnation: proof.host_incarnation.clone(),
            },
        };
        Checkpoint::new(
            proof,
            vec![Terminal {
                source,
                previous_sources: Vec::new(),
                relaunches: Vec::new(),
                recipe,
                options: crate::terminal_ipc::TerminalSpawnOptions::default(),
            }],
            Vec::new(),
            Vec::new(),
        )
    }

    #[test]
    fn full_checkpoint_byte_validation_requires_recipes_options_and_valid_ownership() {
        let directory = tempfile::tempdir().unwrap();
        let checkpoint = checkpoint(directory.path());
        let mut full = serde_json::to_value(&checkpoint).unwrap();
        full["version"] = serde_json::json!(5);
        let validate = |value: &serde_json::Value| {
            handoff::validate_checkpoint_bytes(&serde_json::to_vec(value).unwrap())
        };
        validate(&full).unwrap();
        for field in ["recipe", "options"] {
            let mut incomplete = full.clone();
            incomplete["terminals"][0]
                .as_object_mut()
                .unwrap()
                .remove(field);
            assert!(
                validate(&incomplete).is_err(),
                "missing {field} must refuse a receipt"
            );
        }
        let mut carried = full.clone();
        carried["terminals"] = serde_json::json!([]);
        carried["carried"] = serde_json::json!([{
            "source": full["terminals"][0]["source"],
            "options": full["terminals"][0]["options"],
        }]);
        validate(&carried).unwrap();
        carried["carried"][0]
            .as_object_mut()
            .unwrap()
            .remove("options");
        assert!(validate(&carried).is_err());
        let mut foreign = full.clone();
        foreign["proof"]["host_incarnation"] = serde_json::json!("foreign");
        assert!(validate(&foreign).is_err());
        let mut future = full.clone();
        future["version"] = serde_json::json!(6);
        assert!(validate(&future).is_err());
        let mut unsafe_recipe = full;
        unsafe_recipe["terminals"][0]["recipe"]["arguments"] = serde_json::json!(["-c", "replay"]);
        assert!(validate(&unsafe_recipe).is_err());
    }

    #[test]
    fn full_checkpoint_byte_validation_rejects_status_only_payload_and_byte_overflow() {
        let status = br#"{"version":5,"proof":{"host_session_id":"host","boot_id":"boot","host_incarnation":"daemon"},"phase":"Prepared","payload":{"unknown":"read only"}}"#;
        assert!(handoff::validate_checkpoint_bytes(status).is_err());
        assert!(
            handoff::validate_checkpoint_bytes(&vec![b' '; 8 * 1024 * 1024 + 1])
                .unwrap_err()
                .contains("8 MiB")
        );
    }

    #[test]
    fn safe_recovery_accepts_shell_and_exact_agent_but_never_arbitrary_commands() {
        let directory = tempfile::tempdir().unwrap();
        let mut checkpoint = checkpoint(directory.path());
        checkpoint.validate().unwrap();
        let source = &mut checkpoint.terminals[0].source;
        source.launch.arguments = vec!["-c".into(), "touch already-ran".into()];
        assert!(recovery_recipe(source).is_err());
        source.launch.program = "claude".into();
        source.launch.arguments = vec![
            "--resume".into(),
            "12345678-1234-4234-8234-123456789abc".into(),
        ];
        assert_eq!(
            exact_conversation(&recovery_recipe(source).unwrap())
                .unwrap()
                .1,
            uuid::Uuid::parse_str("12345678-1234-4234-8234-123456789abc").unwrap()
        );
        // A recognised agent without exact identity reopens its picker, never
        // the newest conversation its latest-session shortcut would pick.
        source.launch.arguments = vec!["--continue".into()];
        assert_eq!(
            recovery_plan(source).unwrap(),
            (
                LaunchRecipe {
                    arguments: vec!["--resume".into()],
                    ..source.launch.clone()
                },
                RecoveryKind::Picker
            )
        );
        source.launch.arguments = vec!["repeat this prompt".into()];
        assert!(recovery_recipe(source).is_err());
    }

    #[test]
    fn shell_recovery_keeps_selected_provider_homes_without_accepting_other_overrides() {
        let directory = tempfile::tempdir().unwrap();
        let mut checkpoint = checkpoint(directory.path());
        let source = &mut checkpoint.terminals[0].source;
        source.launch.environment.insert(
            "CODEX_HOME".into(),
            directory.path().join("codex").display().to_string(),
        );
        source.launch.environment.insert(
            "CLAUDE_CONFIG_DIR".into(),
            directory.path().join("claude").display().to_string(),
        );
        assert_eq!(recovery_plan(source).unwrap().1, RecoveryKind::Shell);
        source
            .launch
            .environment
            .insert("PATH".into(), "/another/bin".into());
        assert!(recovery_plan(source).is_err());
    }

    #[test]
    fn agent_without_exact_identity_reopens_its_picker_from_the_best_evidence() {
        let directory = tempfile::tempdir().unwrap();
        let mut checkpoint = checkpoint(directory.path());
        let source = &mut checkpoint.terminals[0].source;
        let shell = source.launch.clone();
        let claude = |arguments: &[&str]| LaunchRecipe {
            program: "claude".into(),
            arguments: arguments
                .iter()
                .map(|argument| (*argument).into())
                .collect(),
            ..shell.clone()
        };
        // An agent observed inside the shell reopens as that agent.
        source.resume_hint = crate::model::agent_recovery::observed_hint_from_launch(&claude(&[
            "--model", "sonnet",
        ]));
        let (recipe, kind) = recovery_plan(source).unwrap();
        assert_eq!(kind, RecoveryKind::Picker);
        assert_eq!(recipe, claude(&["--model", "sonnet", "--resume"]));
        // An observation the picker cannot carry falls back to the terminal's
        // own agent command, and to its shell when that is all it ran.
        source.resume_hint =
            crate::model::agent_recovery::observed_hint_from_launch(&claude(&["--unknown"]));
        assert_eq!(
            recovery_plan(source).unwrap(),
            (shell.clone(), RecoveryKind::Shell)
        );
        source.launch = claude(&["--bare"]);
        assert_eq!(
            recovery_plan(source).unwrap(),
            (claude(&["--bare", "--resume"]), RecoveryKind::Picker)
        );
        // Recognition-only evidence still withholds a stale exact selector
        // from the terminal's original launch.
        source.launch = claude(&["--resume", "12345678-1234-4234-8234-123456789abc"]);
        assert_eq!(
            recovery_plan(source).unwrap(),
            (claude(&["--resume"]), RecoveryKind::Picker)
        );
        // An authoritative exact hint wins over the picker.
        source.resume_hint = crate::model::agent_recovery::hint_from_launch(&source.launch);
        assert_eq!(
            recovery_plan(source).unwrap(),
            (source.launch.clone(), RecoveryKind::Exact)
        );
    }

    #[test]
    fn relaunch_acceptance_is_explicit_source_bound_and_never_replays_a_prompt() {
        let directory = tempfile::tempdir().unwrap();
        let mut checkpoint = checkpoint(directory.path());
        let terminal = &mut checkpoint.terminals[0];
        terminal.source.launch.program = "claude".into();
        terminal.source.launch.arguments = Vec::new();
        terminal.recipe = terminal.source.launch.clone();
        assert!(checkpoint.validate().is_err());
        let terminal = &mut checkpoint.terminals[0];
        terminal
            .relaunches
            .push(crate::terminal_ipc::UpgradeRelaunch {
                source: terminal.source.clone(),
                recipe: terminal.recipe.clone(),
            });
        checkpoint.validate().unwrap();
        let mut forged = checkpoint.clone();
        forged.terminals[0].relaunches[0].source.id = TerminalId::new();
        assert!(forged.validate().is_err());
        let mut prompt = checkpoint.clone();
        prompt.terminals[0].relaunches[0].recipe.arguments = vec!["run this again".into()];
        assert!(prompt.validate().is_err());
        let mut duplicate = checkpoint.clone();
        let accepted = duplicate.terminals[0].relaunches[0].clone();
        duplicate.terminals[0].relaunches.push(accepted);
        assert!(duplicate.validate().is_err());
        let mut picker = checkpoint.clone();
        picker.terminals[0].relaunches[0].recipe.arguments = vec!["--resume".into()];
        picker.terminals[0].recipe = picker.terminals[0].relaunches[0].recipe.clone();
        picker.validate().unwrap();
        let mut exact = picker.clone();
        exact.terminals[0].relaunches[0]
            .recipe
            .arguments
            .push("12345678-1234-4234-8234-123456789abc".into());
        exact.terminals[0].recipe = exact.terminals[0].relaunches[0].recipe.clone();
        assert!(exact.validate().is_err());
    }

    #[cfg(any(feature = "host", feature = "ui"))]
    #[test]
    fn detached_browser_helpers_do_not_own_inherited_terminal_markers() {
        use std::os::unix::fs::{FileTypeExt, symlink};

        let directory = tempfile::tempdir().unwrap();
        let source = checkpoint(directory.path()).terminals.remove(0).source;
        let process = directory.path().join("42");
        fs::create_dir_all(process.join("fd")).unwrap();
        // A double-forked crash handler need not be its own session leader.
        fs::write(process.join("stat"), "42 (helper) S 1 41 41 0").unwrap();
        fs::write(process.join("cmdline"), b"browser-helper\0").unwrap();
        for fd in ["0", "1", "2"] {
            symlink("/dev/null", process.join("fd").join(fd)).unwrap();
        }
        for marker in ["CAGENTS_TERMINAL_ID", "CAGENTS_RECOVERY_ORIGIN"] {
            fs::write(process.join("environ"), format!("{marker}={}\0", source.id)).unwrap();
            for executable in [
                "agent-browser-linux-x64",
                "agent-browser-linux-arm64",
                "agent-browser-linux-musl-x64",
                "agent-browser-linux-musl-arm64",
                "chrome_crashpad_handler",
                "chrome_crashpad_handler (deleted)",
            ] {
                symlink(Path::new("/tools").join(executable), process.join("exe")).unwrap();
                assert!(ensure_no_surviving_process(&source, u32::MAX, directory.path()).is_ok());
                fs::remove_file(process.join("exe")).unwrap();
            }
        }

        // Unknown detached writers, including providers and custom wrappers,
        // retain protection. argv alone must not grant the helper exception.
        fs::write(process.join("cmdline"), b"agent-browser-linux-x64\0").unwrap();
        for executable in ["codex", "claude", "omp", "custom-agent"] {
            symlink(Path::new("/tools").join(executable), process.join("exe")).unwrap();
            assert!(ensure_no_surviving_process(&source, u32::MAX, directory.path()).is_err());
            fs::remove_file(process.join("exe")).unwrap();
        }
        assert!(ensure_no_surviving_process(&source, u32::MAX, directory.path()).is_err());
        symlink("/tools/chrome_crashpad_handler", process.join("exe")).unwrap();

        // A diagnostic pipe is normal for detached crash handlers.
        let stderr = process.join("fd/2");
        fs::remove_file(&stderr).unwrap();
        let path = std::ffi::CString::new(stderr.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: path is a live, NUL-terminated name inside the fixture.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        assert!(ensure_no_surviving_process(&source, u32::MAX, directory.path()).is_ok());

        fs::write(process.join("stat"), "42 (helper) S 1 41 41 34816").unwrap();
        assert!(ensure_no_surviving_process(&source, u32::MAX, directory.path()).is_err());
        fs::write(process.join("stat"), "42 (helper) S 1 41 41 0").unwrap();
        // A non-null character device on any descriptor prevents the exemption.
        let device = process.join("fd/7");
        symlink("/dev/zero", &device).unwrap();
        assert!(fs::metadata(&device).unwrap().file_type().is_char_device());
        assert!(ensure_no_surviving_process(&source, u32::MAX, directory.path()).is_err());
        fs::remove_file(device).unwrap();
        fs::remove_file(process.join("fd/0")).unwrap();
        assert!(ensure_no_surviving_process(&source, u32::MAX, directory.path()).is_err());
        symlink("/dev/null", process.join("fd/0")).unwrap();
    }

    /// A synthetic `/proc/<pid>/stat`. PIDs above `i32::MAX` keep the real
    /// user-manager session check, which asks the kernel, from matching one.
    #[cfg(any(feature = "host", feature = "ui"))]
    fn process_stat(pid: u32, state: &str, parent: u32, session: u32, start: u64) -> String {
        let mut fields = vec!["0".to_owned(); 20];
        fields[stat_field::STATE] = state.into();
        fields[stat_field::PARENT] = parent.to_string();
        fields[stat_field::SESSION] = session.to_string();
        fields[stat_field::START] = start.to_string();
        format!("{pid} (process) {}", fields.join(" "))
    }

    /// A process whose environment the kernel won't show this user, as it
    /// won't for ssh-agent or an SSH login's sshd-session.
    #[cfg(any(feature = "host", feature = "ui"))]
    fn protected_process(root: &Path, pid: u32, name: &str, session: u32, start: u64) {
        use std::os::unix::fs::PermissionsExt;
        let process = root.join(pid.to_string());
        // A PID that named another process names this one now.
        if process.exists() {
            fs::remove_dir_all(&process).unwrap();
        }
        fs::create_dir_all(&process).unwrap();
        fs::write(
            process.join("stat"),
            process_stat(pid, "S", 1, session, start),
        )
        .unwrap();
        fs::write(process.join("comm"), format!("{name}\n")).unwrap();
        fs::write(process.join("cmdline"), format!("{name}\0")).unwrap();
        fs::write(process.join("environ"), b"PATH=/bin\0").unwrap();
        fs::set_permissions(process.join("environ"), fs::Permissions::from_mode(0o000)).unwrap();
        assert_eq!(
            fs::read(process.join("environ")).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied,
            "the test must exercise an unreadable environment"
        );
    }

    #[cfg(any(feature = "host", feature = "ui"))]
    fn readable_process(root: &Path, pid: u32, state: &str, environment: &str, start: u64) {
        let process = root.join(pid.to_string());
        fs::create_dir_all(&process).unwrap();
        fs::write(
            process.join("stat"),
            process_stat(pid, state, 1, pid, start),
        )
        .unwrap();
        fs::write(process.join("comm"), "fish\n").unwrap();
        fs::write(process.join("cmdline"), b"fish\0").unwrap();
        fs::write(process.join("environ"), environment).unwrap();
    }

    #[cfg(any(feature = "host", feature = "ui"))]
    #[test]
    fn transcript_readers_are_not_conversation_survivors() {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir().unwrap();
        let mut source = checkpoint(directory.path()).terminals.remove(0).source;
        let id = "12345678-1234-4234-8234-123456789abc";
        source.launch.program = "claude".into();
        source.launch.arguments = vec!["--resume".into(), id.into()];
        let pid = u32::MAX - 1;
        readable_process(directory.path(), pid, "S", "PATH=/bin\0", 100);
        let process = directory.path().join(pid.to_string());
        let scan = || {
            surviving_process(&source, u32::MAX, directory.path(), &[])
                .unwrap()
                .map(|found| found.link)
        };

        for (executable, argv, expected) in [
            (
                "/usr/bin/tail",
                format!("tail\0-f\0/tmp/{id}.jsonl\0"),
                None,
            ),
            (
                "/usr/bin/watch",
                format!("watch\0--exec\0cat\0/tmp/{id}.jsonl\0"),
                None,
            ),
            ("/usr/bin/cat", format!("claude\0--resume\0{id}\0"), None),
            ("/usr/bin/claude", format!("claude\0--model\0{id}\0"), None),
            (
                "/usr/bin/claude",
                format!("claude\0--resume\0--\0--resume\0{id}\0"),
                None,
            ),
            (
                "/usr/bin/claude",
                format!("claude\0--print\0--resume={id}\0"),
                Some(SurvivorLink::Conversation),
            ),
            (
                "/home/user/.local/share/claude/versions/2.1.317 (deleted)",
                format!("claude\0--session-id\0{id}\0"),
                Some(SurvivorLink::Conversation),
            ),
            (
                "/usr/bin/node",
                format!("node\0/pkg/@anthropic-ai/claude-code/cli.js\0-r\0{id}\0"),
                Some(SurvivorLink::Conversation),
            ),
        ] {
            symlink(executable, process.join("exe")).unwrap();
            fs::write(process.join("cmdline"), &argv).unwrap();
            assert_eq!(scan(), expected, "{executable} {argv:?}");
            fs::remove_file(process.join("exe")).unwrap();
        }

        fs::write(process.join("cmdline"), format!("claude\0--resume\0{id}\0")).unwrap();
        assert!(matches!(
            surviving_process(&source, u32::MAX, directory.path(), &[]),
            Err(ScanError::Incomplete(_))
        ));
        fs::write(
            process.join("environ"),
            format!("CAGENTS_RECOVERY_ORIGIN={}\0", source.id),
        )
        .unwrap();
        assert_eq!(scan(), Some(SurvivorLink::Lineage));
        fs::write(
            process.join("cmdline"),
            format!("tail\0-f\0/tmp/{id}.jsonl\0"),
        )
        .unwrap();
        assert_eq!(scan(), Some(SurvivorLink::Lineage));
    }

    #[cfg(any(feature = "host", feature = "ui"))]
    #[test]
    fn packaged_providers_are_conversation_survivors_only_with_their_own_selector() {
        use std::os::unix::fs::symlink;

        const CLAUDE_IMAGE: &str =
            "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-claude-code-2.1.317/bin/.claude-wrapped";
        const OMP_IMAGE: &str =
            "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-omp-19.3.0/bin/.omp-wrapped (deleted)";
        const OMP_SCRIPT: &str =
            "/home/user/.bun/install/global/node_modules/@oh-my-pi/pi-coding-agent/dist/cli.js";

        let directory = tempfile::tempdir().unwrap();
        let mut source = checkpoint(directory.path()).terminals.remove(0).source;
        let id = "12345678-1234-4234-8234-123456789abc";
        let other = "12345678-1234-4234-8234-123456789def";
        let session = format!("/home/user/.omp/sessions/project/2026-11-28_{id}.jsonl");
        let pid = u32::MAX - 1;
        readable_process(directory.path(), pid, "S", "PATH=/bin\0", 100);
        let process = directory.path().join(pid.to_string());
        for (program, executable, argv, owns) in [
            (
                "claude",
                CLAUDE_IMAGE,
                vec!["/run/current-system/sw/bin/claude", "--resume", id],
                true,
            ),
            (
                "claude",
                CLAUDE_IMAGE,
                vec!["claude", "--resume", other],
                false,
            ),
            (
                "claude",
                "/tmp/bin/.claude-wrapped",
                vec!["claude", "--resume", id],
                false,
            ),
            (
                "claude",
                "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-transcript-reader-1.0/bin/.claude-wrapped",
                vec!["claude", "--resume", id],
                false,
            ),
            (
                "omp",
                OMP_IMAGE,
                vec!["/run/current-system/sw/bin/omp", "--session", &session],
                true,
            ),
            ("omp", OMP_IMAGE, vec!["omp", "--model", id], false),
            ("omp", "/tmp/bin/.omp-wrapped", vec!["omp", "-r", id], false),
            (
                "omp",
                "/usr/bin/bun",
                vec!["bun", OMP_SCRIPT, "--session", &session],
                true,
            ),
            (
                "omp",
                "/usr/bin/bun",
                vec!["bun", "run", OMP_SCRIPT, "-r", id],
                true,
            ),
            (
                "omp",
                "/usr/bin/bun",
                vec!["bun", OMP_SCRIPT, "--resume", other],
                false,
            ),
            (
                "omp",
                "/usr/bin/bun",
                vec!["bun", OMP_SCRIPT, "--", "--resume", id],
                false,
            ),
            (
                "omp",
                "/usr/bin/bun",
                vec!["bun", "run", "/tmp/dist/cli.js", "--session", &session],
                false,
            ),
            (
                "omp",
                "/usr/bin/bun",
                vec![
                    "bun",
                    "/tmp/node_modules/@oh-my-pi/pi-coding-agent-reader/dist/cli.js",
                    "--session",
                    &session,
                ],
                false,
            ),
            (
                "omp",
                "/usr/bin/bun",
                vec!["bun", "/tmp/reader.js", OMP_SCRIPT, "--resume", id],
                false,
            ),
            (
                "omp",
                "/usr/bin/node",
                vec!["bun", OMP_SCRIPT, "--resume", id],
                false,
            ),
            ("omp", "/usr/bin/tail", vec!["tail", "-f", &session], false),
        ] {
            source.launch.program = program.into();
            source.launch.arguments = vec!["--resume".into(), id.into()];
            symlink(executable, process.join("exe")).unwrap();
            fs::write(process.join("cmdline"), argv.join("\0") + "\0").unwrap();
            let found = surviving_process(&source, u32::MAX, directory.path(), &[]).unwrap();
            assert_eq!(
                found.map(|survivor| (survivor.pid, survivor.link)),
                owns.then_some((pid, SurvivorLink::Conversation)),
                "{executable} {argv:?}"
            );
            fs::remove_file(process.join("exe")).unwrap();
        }
    }

    #[cfg(any(feature = "host", feature = "ui"))]
    #[test]
    fn codex_survivors_require_an_exact_resume_positional() {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir().unwrap();
        let mut source = checkpoint(directory.path()).terminals.remove(0).source;
        let id = "12345678-1234-4234-8234-123456789abc";
        let other = "12345678-1234-4234-8234-123456789def";
        source.launch.program = "codex".into();
        source.launch.arguments = vec!["resume".into(), id.into()];
        let pid = u32::MAX - 1;
        readable_process(directory.path(), pid, "S", "PATH=/bin\0", 100);
        let process = directory.path().join(pid.to_string());
        for (executable, arguments, owns) in [
            ("/usr/bin/codex", vec!["resume", id], true),
            (
                "/usr/bin/codex",
                vec![
                    "--config",
                    "key=value",
                    "resume",
                    "--model",
                    "MODEL",
                    id,
                    "continue",
                ],
                true,
            ),
            (
                "/usr/bin/codex-x86_64-unknown-linux-musl",
                vec!["resume", "--model=MODEL", id],
                true,
            ),
            (
                "/usr/bin/codex",
                vec![
                    "resume", "--image", "one.png", "two.png", "--model", "MODEL", id,
                ],
                true,
            ),
            (
                "/usr/bin/codex",
                vec!["resume", "--image=one.png", id],
                true,
            ),
            ("/usr/bin/codex", vec!["resume", "--", id], true),
            ("/usr/bin/codex", vec!["resume", id, "--", "--last"], true),
            (
                "/usr/bin/codex",
                vec![
                    "e",
                    "resume",
                    "--model",
                    "MODEL",
                    "--image",
                    "prompt.png",
                    id,
                ],
                true,
            ),
            (
                "/usr/bin/node",
                vec!["/pkg/codex.js", "resume", "-m", "MODEL", id],
                true,
            ),
            ("/usr/bin/cat", vec!["resume", id], false),
            ("/usr/bin/codex-app-server", vec!["resume", id], false),
            ("/usr/bin/codex", vec!["app-server", "resume", id], false),
            ("/usr/bin/codex", vec!["--", "resume", id], false),
            ("/usr/bin/codex", vec!["exec", "--", "resume", id], false),
            ("/usr/bin/codex", vec!["--model", "resume", id], false),
            ("/usr/bin/codex", vec!["resume", "--model", id], false),
            (
                "/usr/bin/codex",
                vec!["resume", "--image", "one.png", id, "--model", "MODEL"],
                false,
            ),
            ("/usr/bin/codex", vec!["resume", other, id], false),
            ("/usr/bin/codex", vec!["resume", "--last", id], false),
            ("/usr/bin/codex", vec!["resume", id, "--last"], false),
            (
                "/usr/bin/codex",
                vec!["exec", "resume", "--last", id],
                false,
            ),
        ] {
            symlink(executable, process.join("exe")).unwrap();
            let mut argv = String::from("codex\0");
            for argument in arguments {
                argv.push_str(argument);
                argv.push('\0');
            }
            fs::write(process.join("cmdline"), &argv).unwrap();
            assert_eq!(
                surviving_process(&source, u32::MAX, directory.path(), &[])
                    .unwrap()
                    .map(|found| found.link),
                owns.then_some(SurvivorLink::Conversation),
                "{executable} {argv:?}"
            );
            fs::remove_file(process.join("exe")).unwrap();
        }
    }

    /// A saved agent terminal whose conversation another pane resumed: that
    /// pane's writer keeps Retry from starting a second one, but is not this
    /// terminal's survivor, so it doesn't keep this pane from closing. Only a
    /// writer carrying this terminal's own lineage, or no terminal at all, does.
    #[cfg(any(feature = "host", feature = "ui"))]
    #[test]
    fn a_writer_another_terminal_started_keeps_retry_but_not_close() {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir().unwrap();
        let mut source = checkpoint(directory.path()).terminals.remove(0).source;
        let id = "12345678-1234-4234-8234-123456789abc";
        source.launch.program = "claude".into();
        source.launch.arguments = vec!["--resume".into(), id.into()];
        let pid = u32::MAX - 1;
        readable_process(directory.path(), pid, "S", "PATH=/bin\0", 100);
        let process = directory.path().join(pid.to_string());
        symlink("/usr/bin/claude", process.join("exe")).unwrap();
        fs::write(process.join("cmdline"), format!("claude\0--resume\0{id}\0")).unwrap();
        let another = crate::model::TerminalId::new();
        let links = |environment: String| {
            fs::write(process.join("environ"), environment).unwrap();
            let link = |found: Result<Option<SurvivingProcess>, ScanError>| {
                found.unwrap().map(|survivor| survivor.link)
            };
            (
                link(surviving_process(&source, u32::MAX, directory.path(), &[])),
                link(surviving_process_of_terminal(
                    &source,
                    [another, source.id],
                    None,
                    u32::MAX,
                    directory.path(),
                    &[],
                )),
            )
        };
        // The pane that resumed the conversation started this writer.
        assert_eq!(
            links(format!(
                "PATH=/bin\0CAGENTS_TERMINAL_ID={another}\0CAGENTS_RECOVERY_ORIGIN={another}\0"
            )),
            (Some(SurvivorLink::Conversation), None)
        );
        // A terminal the daemon no longer hosts keeps no pane that could
        // claim the writer, and neither does a terminal ID nothing lists.
        let gone = crate::model::TerminalId::new();
        assert_eq!(
            links(format!("PATH=/bin\0CAGENTS_TERMINAL_ID={gone}\0")).1,
            Some(SurvivorLink::Conversation)
        );
        // An older writer of this terminal carries only its terminal ID.
        assert_eq!(
            links(format!(
                "CAGENTS_TERMINAL_ID={}\0CAGENTS_TERMINAL_ID={another}\0",
                source.id
            ))
            .1,
            Some(SurvivorLink::Conversation)
        );
        // Started outside Cagents, it may be what this terminal left behind.
        assert_eq!(
            links("PATH=/bin\0".into()),
            (
                Some(SurvivorLink::Conversation),
                Some(SurvivorLink::Conversation)
            )
        );
        // An empty marker names no terminal.
        assert_eq!(
            links("PATH=/bin\0CAGENTS_TERMINAL_ID=\0".into()).1,
            Some(SurvivorLink::Conversation)
        );
        // Another terminal's recovery origin without its ID names no
        // terminal the daemon lists.
        assert_eq!(
            links(format!("PATH=/bin\0CAGENTS_RECOVERY_ORIGIN={another}\0")).1,
            Some(SurvivorLink::Conversation)
        );
        // A replacement of this terminal carries its recovery origin.
        assert_eq!(
            links(format!(
                "CAGENTS_TERMINAL_ID={another}\0CAGENTS_RECOVERY_ORIGIN={}\0",
                source.id
            )),
            (
                Some(SurvivorLink::Conversation),
                Some(SurvivorLink::Conversation)
            )
        );
        // An unreadable environment can't show where it was started.
        fs::remove_file(process.join("environ")).unwrap();
        fs::create_dir(process.join("environ")).unwrap();
        assert_eq!(
            surviving_process_of_terminal(
                &source,
                [another],
                None,
                u32::MAX,
                directory.path(),
                &[]
            )
            .unwrap()
            .map(|survivor| survivor.link),
            Some(SurvivorLink::Conversation)
        );
    }

    #[cfg(any(feature = "host", feature = "ui"))]
    #[test]
    fn an_adopted_native_provider_keeps_retry_but_not_close() {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir().unwrap();
        let mut source = checkpoint(directory.path()).terminals.remove(0).source;
        let id = "12345678-1234-4234-8234-123456789abc";
        source.launch.program = "claude".into();
        source.launch.arguments = vec!["--resume".into(), id.into()];
        let pid = 4242;
        readable_process(directory.path(), pid, "S", "PATH=/bin\0", 100);
        let process = directory.path().join(pid.to_string());
        symlink("/usr/bin/claude", process.join("exe")).unwrap();
        fs::write(process.join("cmdline"), format!("claude\0--resume={id}\0")).unwrap();

        let hosted = |actual, start| actual == pid && start == 100;
        let close = |hosted| {
            surviving_process_of_terminal(&source, [], hosted, u32::MAX, directory.path(), &[])
                .unwrap()
                .map(|survivor| survivor.link)
        };
        assert_eq!(close(Some(&hosted)), None);
        assert_eq!(close(None), Some(SurvivorLink::Conversation));
        assert_eq!(
            surviving_process(&source, u32::MAX, directory.path(), &[])
                .unwrap()
                .map(|survivor| survivor.link),
            Some(SurvivorLink::Conversation)
        );
        fs::write(
            process.join("environ"),
            format!("CAGENTS_RECOVERY_ORIGIN={}\0", source.id),
        )
        .unwrap();
        assert_eq!(close(Some(&hosted)), Some(SurvivorLink::Lineage));
        readable_process(directory.path(), pid, "S", "PATH=/bin\0", 101);
        fs::write(process.join("cmdline"), format!("claude\0--resume={id}\0")).unwrap();
        assert_eq!(close(Some(&hosted)), Some(SurvivorLink::Conversation));
    }

    /// #2365: an unreadable process can't be ruled out, but the refusal names
    /// every one of them so a person knows what is in the way.
    #[cfg(any(feature = "host", feature = "ui"))]
    #[test]
    fn unreadable_processes_are_named_rather_than_left_unknown() {
        let directory = tempfile::tempdir().unwrap();
        let source = checkpoint(directory.path()).terminals.remove(0).source;
        let agent = u32::MAX - 2;
        let sftp = u32::MAX - 1;
        protected_process(directory.path(), agent, "ssh-agent", agent, 100);
        protected_process(directory.path(), sftp, "sshd-session", sftp, 200);

        let error = surviving_process(&source, u32::MAX, directory.path(), &[]).unwrap_err();
        let ScanError::Unreadable(processes) = &error else {
            panic!("{error:?}");
        };
        let named: Vec<_> = processes
            .iter()
            .map(|process| (process.pid, process.name.as_deref()))
            .collect();
        assert_eq!(
            named,
            [(agent, Some("ssh-agent")), (sftp, Some("sshd-session"))]
        );
        let message = ensure_no_surviving_process(&source, u32::MAX, directory.path()).unwrap_err();
        for expected in [
            format!("ssh-agent ({agent})"),
            format!("sshd-session ({sftp})"),
        ] {
            assert!(message.contains(&expected), "{message}");
        }

        // A live survivor is the answer even beside a process that can't be read.
        readable_process(
            directory.path(),
            u32::MAX - 3,
            "S",
            &format!("CAGENTS_TERMINAL_ID={}\0", source.id),
            300,
        );
        let survivor = surviving_process(&source, u32::MAX, directory.path(), &[])
            .unwrap()
            .unwrap();
        assert_eq!(survivor.pid, u32::MAX - 3);
        fs::remove_dir_all(directory.path().join((u32::MAX - 3).to_string())).unwrap();

        // An unfinished read is not narrowed to the unreadable processes it saw.
        let blank = directory.path().join((u32::MAX - 4).to_string());
        fs::create_dir(&blank).unwrap();
        fs::write(blank.join("stat"), process_stat(u32::MAX - 4, "R", 1, 1, 1)).unwrap();
        fs::write(blank.join("cmdline"), b"").unwrap();
        assert!(matches!(
            surviving_process(&source, u32::MAX, directory.path(), &[]),
            Err(ScanError::Incomplete(_))
        ));
    }

    /// Leaving a process running covers that one process: not another one that
    /// takes its PID later, and not one whose start couldn't be read.
    #[cfg(any(feature = "host", feature = "ui"))]
    #[test]
    fn a_process_left_running_is_passed_over_only_while_it_is_the_same_process() {
        let directory = tempfile::tempdir().unwrap();
        let source = checkpoint(directory.path()).terminals.remove(0).source;
        let pid = u32::MAX - 1;
        protected_process(directory.path(), pid, "ssh-agent", pid, 100);
        let Err(ScanError::Unreadable(seen)) =
            surviving_process(&source, u32::MAX, directory.path(), &[])
        else {
            panic!("the process must be unreadable");
        };
        assert_eq!(
            surviving_process(&source, u32::MAX, directory.path(), &seen),
            Ok(None)
        );

        // PID and start ticks can recur across reboots.
        assert_eq!(seen[0].boot, crate::daemon::read_boot_id().unwrap());
        let mut previous_boot = seen.clone();
        previous_boot[0].boot = BootId::new("previous-boot");
        assert_eq!(
            surviving_process(&source, u32::MAX, directory.path(), &previous_boot),
            Err(ScanError::Unreadable(seen.clone()))
        );

        // The PID now names a later process.
        protected_process(directory.path(), pid, "ssh-agent", pid, 101);
        assert!(matches!(
            surviving_process(&source, u32::MAX, directory.path(), &seen),
            Err(ScanError::Unreadable(processes)) if processes.len() == 1
        ));

        // Another unreadable process is still named.
        protected_process(directory.path(), pid, "ssh-agent", pid, 100);
        protected_process(directory.path(), pid - 1, "gpg-agent", pid - 1, 50);
        assert!(matches!(
            surviving_process(&source, u32::MAX, directory.path(), &seen),
            Err(ScanError::Unreadable(processes))
                if processes.len() == 1 && processes[0].pid == pid - 1
        ));
        fs::remove_dir_all(directory.path().join((pid - 1).to_string())).unwrap();

        // Without a start time a PID alone identifies nothing.
        fs::write(
            directory.path().join(pid.to_string()).join("stat"),
            format!("{pid} (ssh-agent) S 1 {pid} {pid} 0"),
        )
        .unwrap();
        let Err(ScanError::Unreadable(unstarted)) =
            surviving_process(&source, u32::MAX, directory.path(), &[])
        else {
            panic!("the process must be unreadable");
        };
        assert!(surviving_process(&source, u32::MAX, directory.path(), &unstarted).is_err());
    }

    #[cfg(any(feature = "host", feature = "ui"))]
    #[test]
    fn an_unreadable_process_reusing_a_snapshotted_pid_cannot_inherit_its_identity() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let source = checkpoint(root).terminals.remove(0).source;
        let pid = u32::MAX - 1;
        protected_process(root, pid, "ssh-agent", pid, 100);
        let table = ProcessTable::read(root).unwrap();
        let scan = Scan::new(
            SurvivorEvidence::new(&source),
            &source,
            root,
            &table,
            BootId::new("current-boot"),
        );
        assert!(matches!(
            scan.inspect(pid),
            Ok(Inspected::Unreadable { process, .. }) if process.start == Some(100)
        ));

        protected_process(root, pid, "ssh-agent", pid, 200);
        assert!(matches!(scan.inspect(pid), Err(error) if error.contains("identity changed")));
    }

    #[cfg(any(feature = "host", feature = "ui"))]
    #[test]
    fn an_unreadable_process_reusing_a_snapshotted_pid_cannot_inherit_its_session_exclusion() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let source = checkpoint(root).terminals.remove(0).source;
        let pid = u32::MAX - 1;
        let leader = pid - 1;
        readable_process(root, leader, "S", "PATH=/bin\0", 50);
        protected_process(root, pid, "ssh-agent", leader, 100);
        let table = ProcessTable::read(root).unwrap();
        let scan = Scan::new(
            SurvivorEvidence::new(&source),
            &source,
            root,
            &table,
            BootId::new("current-boot"),
        );
        assert!(matches!(scan.inspect(pid), Ok(Inspected::Unrelated)));

        protected_process(root, pid, "ssh-agent", pid, 200);
        assert!(matches!(scan.inspect(pid), Err(error) if error.contains("identity changed")));
    }

    /// #2365: what the lineage's records prove rules an unreadable process out,
    /// and nothing short of that does.
    #[cfg(any(feature = "host", feature = "ui"))]
    #[test]
    fn a_lineage_record_rules_out_only_what_it_proves() {
        let directory = tempfile::tempdir().unwrap();
        let source = checkpoint(directory.path()).terminals.remove(0).source;
        let pid = u32::MAX - 1;
        protected_process(directory.path(), pid, "sshd-session", pid, 100);
        let uid = crate::daemon::current_uid();
        let set_cgroup = |cgroup: &str| {
            fs::write(
                directory.path().join(pid.to_string()).join("cgroup"),
                format!("0::{cgroup}\n"),
            )
            .unwrap();
        };
        let login = format!("/user.slice/user-{uid}.slice/session-4.scope");
        set_cgroup(&login);
        let ruled_out =
            |birth: Option<LineageBirth>, namespace: Option<&str>| match scan_for_survivor(
                SurvivorEvidence::new(&source),
                &source,
                u32::MAX,
                directory.path(),
                &[],
                || birth,
                namespace.map(str::to_owned),
            ) {
                Ok(None) => true,
                Err(ScanError::Unreadable(processes)) if processes.len() == 1 => false,
                other => panic!("{other:?}"),
            };
        let born = |since, contained_in: Option<&str>| {
            Some(LineageBirth::Born {
                since,
                contained_in: contained_in.map(str::to_owned),
                audit_sessions: None,
            })
        };
        assert!(!ruled_out(None, Some("ns")), "no records to go by");
        assert!(ruled_out(Some(LineageBirth::Unborn), None));
        assert!(
            ruled_out(born(101, None), None),
            "started before the lineage"
        );
        assert!(
            !ruled_out(born(100, None), None),
            "the same tick isn't before"
        );
        assert!(
            ruled_out(born(50, Some("ns")), Some("ns")),
            "outside the user manager"
        );
        assert!(
            !ruled_out(born(50, Some("ns")), Some("other")),
            "another view"
        );
        assert!(!ruled_out(born(50, Some("ns")), None));
        assert!(
            !ruled_out(born(50, None), Some("ns")),
            "a launch was outside"
        );
        set_cgroup(&format!(
            "/user.slice/user-{uid}.slice/user@{uid}.service/app.slice/ssh-agent.service"
        ));
        assert!(
            !ruled_out(born(50, Some("ns")), Some("ns")),
            "reachable from the lineage"
        );
        set_cgroup("ssh-agent.service");
        assert!(
            !ruled_out(born(50, Some("ns")), Some("ns")),
            "not a path from the root"
        );
        fs::remove_file(directory.path().join(pid.to_string()).join("cgroup")).unwrap();
        assert!(
            !ruled_out(born(50, Some("ns")), Some("ns")),
            "no cgroup to read"
        );
        assert!(ruled_out(born(101, Some("ns")), Some("ns")));
    }

    /// #7017: an unrelated SSH login can start after the terminal on a
    /// system with no user manager. Its worker keeps the root monitor's
    /// POSIX and audit sessions even when its environment is unreadable.
    #[cfg(any(feature = "host", feature = "ui"))]
    #[test]
    fn an_unreadable_ssh_login_is_ruled_out_without_a_user_manager() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let source = checkpoint(root).terminals.remove(0).source;
        let monitor = u32::MAX - 2;
        let worker = u32::MAX - 1;
        let monitor_path = root.join(monitor.to_string());
        let worker_path = root.join(worker.to_string());
        fs::create_dir(&monitor_path).unwrap();
        fs::write(
            monitor_path.join("stat"),
            process_stat(monitor, "S", 1, monitor, 80),
        )
        .unwrap();
        fs::write(monitor_path.join("comm"), "sshd-session\n").unwrap();
        protected_process(root, worker, "sshd-session", monitor, 100);
        let set_worker = |parent, session| {
            fs::write(
                worker_path.join("stat"),
                process_stat(worker, "S", parent, session, 100),
            )
            .unwrap();
        };
        set_worker(monitor, monitor);
        let root_status = "Uid:\t0\t0\t0\t0\n";
        fs::write(monitor_path.join("status"), root_status).unwrap();
        fs::write(monitor_path.join("sessionid"), "12").unwrap();
        fs::write(worker_path.join("sessionid"), "12").unwrap();
        let ruled_out = |audit_sessions: Option<&[u32]>| match scan_for_survivor(
            SurvivorEvidence::new(&source),
            &source,
            u32::MAX,
            root,
            &[],
            || {
                Some(LineageBirth::Born {
                    since: 50,
                    contained_in: None,
                    audit_sessions: audit_sessions
                        .map(|sessions| sessions.iter().copied().collect()),
                })
            },
            None,
        ) {
            Ok(None) => true,
            Err(ScanError::Unreadable(processes)) if processes.len() == 1 => {
                assert_eq!(processes[0].pid, worker);
                false
            }
            other => panic!("{other:?}"),
        };
        assert!(ruled_out(Some(&[3, 7])), "another SSH login");
        assert!(
            !ruled_out(Some(&[3, 12])),
            "a login the lineage launched in"
        );
        assert!(!ruled_out(None), "a launch had no audit session");
        assert!(!ruled_out(Some(&[])), "an empty audit record");
        assert!(
            !ruled_out(Some(&[3, u32::MAX])),
            "an unknown recorded audit session"
        );

        set_worker(monitor, worker);
        assert!(!ruled_out(Some(&[3])), "a command in its own POSIX session");
        set_worker(1, monitor);
        assert!(!ruled_out(Some(&[3])), "a reparented descendant");
        set_worker(monitor, monitor);
        fs::write(monitor_path.join("status"), "Uid:\t1000\t0\t0\t0\n").unwrap();
        assert!(!ruled_out(Some(&[3])), "a parent with a non-root UID");
        fs::write(monitor_path.join("status"), root_status).unwrap();
        fs::write(worker_path.join("comm"), "ssh-agent\n").unwrap();
        assert!(!ruled_out(Some(&[3])), "another process in that login");
        fs::write(worker_path.join("comm"), "sshd-session\n").unwrap();
        fs::write(worker_path.join("sessionid"), "13").unwrap();
        assert!(
            !ruled_out(Some(&[3])),
            "a different audit session from the monitor"
        );
        fs::write(worker_path.join("sessionid"), u32::MAX.to_string()).unwrap();
        assert!(!ruled_out(Some(&[3])), "no audit session");
        fs::remove_file(worker_path.join("sessionid")).unwrap();
        assert!(!ruled_out(Some(&[3])), "a kernel without audit sessions");
    }

    /// An `ssh-agent -D` started in another shell is in that shell's session.
    /// Nothing this terminal started can be, so a readable, unmarked leader rules
    /// it out. Every way that inference could be wrong keeps it unreadable.
    #[cfg(any(feature = "host", feature = "ui"))]
    #[test]
    fn an_unreadable_process_in_an_unmarked_session_is_ruled_out() {
        let directory = tempfile::tempdir().unwrap();
        let source = checkpoint(directory.path()).terminals.remove(0).source;
        let leader = u32::MAX - 2;
        let agent = u32::MAX - 1;
        let other = "CAGENTS_TERMINAL_ID=other-terminal\0";
        let unreadable = |directory: &Path| {
            matches!(
                surviving_process(&source, u32::MAX, directory, &[]),
                Err(ScanError::Unreadable(processes))
                    if processes.iter().map(|process| process.pid).eq([agent])
            )
        };
        protected_process(directory.path(), agent, "ssh-agent", leader, 200);
        assert!(unreadable(directory.path()), "no leader to read");

        readable_process(directory.path(), leader, "S", other, 100);
        assert_eq!(
            surviving_process(&source, u32::MAX, directory.path(), &[]),
            Ok(None)
        );

        // The leader is this terminal's (and is itself a survivor), or its
        // evidence is a moment of exec, or a zombie, or a later process.
        readable_process(
            directory.path(),
            leader,
            "S",
            &format!("CAGENTS_RECOVERY_ORIGIN={}\0", source.id),
            100,
        );
        assert_eq!(
            surviving_process(&source, u32::MAX, directory.path(), &[])
                .unwrap()
                .map(|survivor| survivor.pid),
            Some(leader)
        );
        for (state, start) in [("Z", 100), ("S", 300)] {
            readable_process(directory.path(), leader, state, other, start);
            assert!(unreadable(directory.path()), "{state} {start}");
        }
        // The blank leader can't be ruled out itself either.
        readable_process(directory.path(), leader, "S", "", 100);
        assert!(matches!(
            surviving_process(&source, u32::MAX, directory.path(), &[]),
            Err(ScanError::Incomplete(_))
        ));

        // A process at the session's PID that doesn't lead it isn't its leader.
        readable_process(directory.path(), leader, "S", other, 100);
        fs::write(
            directory.path().join(leader.to_string()).join("stat"),
            process_stat(leader, "S", 1, 1, 100),
        )
        .unwrap();
        assert!(unreadable(directory.path()));

        // A leader whose own environment can't be read rules nothing out, as
        // for an SSH login's sshd-session under its root-owned monitor.
        protected_process(directory.path(), leader, "sshd-session", leader, 100);
        assert!(matches!(
            surviving_process(&source, u32::MAX, directory.path(), &[]),
            Err(ScanError::Unreadable(processes))
                if processes.iter().any(|process| process.pid == agent)
        ));
    }

    /// A zombie shows no arguments for as long as its parent leaves it, and it
    /// has stopped running, so it mustn't block every Close and Retry.
    #[cfg(any(feature = "host", feature = "ui"))]
    #[test]
    fn a_zombie_does_not_fail_a_process_scan_but_a_lasting_blank_process_does() {
        let directory = tempfile::tempdir().unwrap();
        let source = checkpoint(directory.path()).terminals.remove(0).source;
        let process = directory.path().join("42");
        fs::create_dir(&process).unwrap();
        fs::write(process.join("cmdline"), b"").unwrap();

        fs::write(process.join("stat"), "42 (sleep) Z 1 41 41 0").unwrap();
        assert_eq!(
            ensure_no_surviving_process(&source, u32::MAX, directory.path()),
            Ok(())
        );

        fs::write(process.join("stat"), "42 (sleep) R 1 41 41 0").unwrap();
        let error = ensure_no_surviving_process(&source, u32::MAX, directory.path()).unwrap_err();
        assert!(
            error.contains("cannot inspect process invocation (42)"),
            "{error}"
        );
    }

    #[cfg(any(feature = "host", feature = "ui"))]
    #[test]
    fn a_process_scan_gets_past_a_moment_of_exec_but_not_a_lasting_unknown() {
        let mut scans = 0;
        let finished = settle(|| {
            scans += 1;
            if scans < 3 {
                Err("cannot inspect process invocation (42)".to_owned())
            } else {
                Ok(None::<u32>)
            }
        });
        assert_eq!(finished, Ok(None));
        assert_eq!(scans, 3);

        let mut scans = 0;
        let unknown = settle::<(), _>(|| {
            scans += 1;
            Err("cannot inspect process invocation (42)".to_owned())
        });
        assert!(unknown.is_err(), "unknown is not absent");
        assert_eq!(scans, 4);

        let mut scans = 0;
        let found = settle(|| {
            scans += 1;
            Ok::<_, String>(Some(42))
        });
        assert_eq!(found, Ok(Some(42)));
        assert_eq!(scans, 1, "a finished scan isn't repeated");
    }

    #[cfg(any(feature = "host", feature = "ui"))]
    #[test]
    fn systemd_unit_finds_each_spelling_of_the_named_unit() {
        let launch = |arguments: &[&str]| {
            let mut launch = LaunchRecipe::shell("/tmp".into()).unwrap();
            launch.program = "/usr/bin/systemd-run".into();
            launch.arguments = arguments
                .iter()
                .map(|argument| (*argument).into())
                .collect();
            launch
        };
        for arguments in [
            &["--user", "--scope", "--unit=named", "claude"][..],
            &["--user", "--scope", "--unit", "named", "claude"],
            &["--user", "--scope", "-u", "named", "claude"],
            &["--user", "--scope", "-unamed", "claude"],
        ] {
            assert_eq!(
                systemd_unit(&launch(arguments)),
                Some("named"),
                "{arguments:?}"
            );
        }
        // `--user` is not `-u`, and nothing after `--` is an option.
        assert_eq!(
            systemd_unit(&launch(&["--user", "--scope", "claude"])),
            None
        );
        assert_eq!(
            systemd_unit(&launch(&["--user", "--", "-u", "named"])),
            None
        );
        let mut other = launch(&["--unit=named"]);
        other.program = "env".into();
        assert_eq!(systemd_unit(&other), None);
    }

    #[cfg(any(feature = "host", feature = "ui"))]
    #[test]
    fn in_systemd_unit_matches_a_whole_unit_at_any_depth() {
        let base = "0::/user.slice/user-1000.slice/user@1000.service/app.slice";
        for (cgroup, unit, expected) in [
            (format!("{base}/named.scope\n"), "named", true),
            (format!("{base}/named.scope\n"), "named.scope", true),
            (format!("{base}/named.service\n"), "named.service", true),
            (format!("{base}/named.scope/inner\n"), "named", true),
            (format!("{base}/named-2.scope\n"), "named", false),
            (format!("{base}/other.scope\n"), "named", false),
            // A slice is not the unit the launch named.
            (format!("{base}\n"), "app", false),
            // Only the unified hierarchy is read.
            ("1:name=systemd:/named.scope\n".to_owned(), "named", false),
        ] {
            assert_eq!(in_systemd_unit(&cgroup, unit), expected, "{cgroup} {unit}");
        }
    }

    #[cfg(any(feature = "host", feature = "ui"))]
    #[test]
    fn recovery_distinguishes_exec_evidence_from_published_empty_environments() {
        let directory = tempfile::tempdir().unwrap();
        let source = checkpoint(directory.path()).terminals.remove(0).source;
        let process = directory.path().join("42");
        fs::create_dir(&process).unwrap();
        fs::write(process.join("stat"), b"42 (exec) D 1").unwrap();
        fs::write(process.join("cmdline"), b"").unwrap();
        fs::write(process.join("environ"), b"TERM_PROGRAM=cagents\0").unwrap();
        assert!(ensure_no_surviving_process(&source, u32::MAX, directory.path()).is_err());

        fs::write(process.join("cmdline"), b"/bin/sleep\0").unwrap();
        fs::write(process.join("environ"), b"").unwrap();
        assert!(ensure_no_surviving_process(&source, u32::MAX, directory.path()).is_err());

        let mut fields = ["0"; 49];
        fields[0] = "S";
        fields[1] = "1";
        fields[47] = "4096"; // stat fields 50/51: env_start and env_end.
        fields[48] = "4096";
        fs::write(
            process.join("stat"),
            format!("42 (empty environment) {}", fields.join(" ")),
        )
        .unwrap();
        assert!(ensure_no_surviving_process(&source, u32::MAX, directory.path()).is_ok());

        fields[48] = "8192";
        fs::write(
            process.join("stat"),
            format!("42 (unread environment) {}", fields.join(" ")),
        )
        .unwrap();
        assert!(ensure_no_surviving_process(&source, u32::MAX, directory.path()).is_err());

        fields[47] = "0";
        fields[48] = "0";
        fs::write(
            process.join("stat"),
            format!("42 (unpublished environment) {}", fields.join(" ")),
        )
        .unwrap();
        assert!(ensure_no_surviving_process(&source, u32::MAX, directory.path()).is_err());

        fs::write(process.join("environ"), b"PATH=/bin\0").unwrap();
        assert!(ensure_no_surviving_process(&source, u32::MAX, directory.path()).is_ok());
    }

    #[cfg(any(feature = "host", feature = "ui"))]
    #[test]
    fn exiting_namespace_init_does_not_hide_a_surviving_descendant() {
        let directory = tempfile::tempdir().unwrap();
        let source = checkpoint(directory.path()).terminals.remove(0).source;
        let parent = directory.path().join("42");
        fs::create_dir(&parent).unwrap();
        let mut fields = ["0"; 20];
        fields[0] = "S";
        fields[1] = "1";
        fields[6] = "4";
        fields[17] = "1";
        fields[19] = "123";
        let stat = |fields: &[&str]| format!("42 (namespace init) {}", fields.join(" "));
        fs::write(parent.join("stat"), stat(&fields)).unwrap();
        fs::write(parent.join("cmdline"), b"").unwrap();
        assert!(ensure_no_surviving_process(&source, u32::MAX, directory.path()).is_ok());

        let child = directory.path().join("43");
        fs::create_dir(&child).unwrap();
        fs::write(child.join("stat"), "43 (writer) S 42").unwrap();
        fs::write(child.join("cmdline"), b"/bin/fish\0").unwrap();
        fs::write(
            child.join("environ"),
            format!("CAGENTS_TERMINAL_ID={}\0", source.id),
        )
        .unwrap();
        assert!(
            ensure_no_surviving_process(&source, u32::MAX, directory.path())
                .unwrap_err()
                .contains("live process (43)")
        );
        fs::remove_dir_all(child).unwrap();
        fields[17] = "2";
        fs::write(parent.join("stat"), stat(&fields)).unwrap();
        assert!(ensure_no_surviving_process(&source, u32::MAX, directory.path()).is_err());
        fields[17] = "1";
        fields[6] = "0";
        fs::write(parent.join("stat"), stat(&fields)).unwrap();
        assert!(ensure_no_surviving_process(&source, u32::MAX, directory.path()).is_err());
    }

    #[cfg(any(feature = "host", feature = "ui"))]
    #[test]
    fn recovery_ignores_unrelated_terminals_even_after_their_daemon_disappears() {
        use std::os::unix::fs::symlink;
        let directory = tempfile::tempdir().unwrap();
        let source = checkpoint(directory.path()).terminals.remove(0).source;
        let shell = directory.path().join("42");
        let daemon = directory.path().join("43");
        fs::create_dir(&shell).unwrap();
        fs::create_dir_all(daemon.join("fd")).unwrap();
        fs::write(shell.join("stat"), "42 (fish) S 43").unwrap();
        fs::write(shell.join("cmdline"), b"fish\0").unwrap();
        fs::write(
            shell.join("environ"),
            b"TERM_PROGRAM=cagents\0CAGENTS_TERMINAL_ID=other-terminal\0",
        )
        .unwrap();
        fs::write(daemon.join("stat"), "43 (cagentsd) S 1").unwrap();
        fs::write(daemon.join("cmdline"), b"cagentsd\0").unwrap();
        fs::write(daemon.join("environ"), b"PATH=/bin\0").unwrap();
        symlink(
            directory.path().join("other-instance/cagentsd.lock"),
            daemon.join("fd/7"),
        )
        .unwrap();
        for name in ["cagentsd", "cagentsd (deleted)"] {
            symlink(Path::new("/build/bin").join(name), daemon.join("exe")).unwrap();
            assert!(ensure_no_surviving_process(&source, u32::MAX, directory.path()).is_ok());
            fs::remove_file(daemon.join("exe")).unwrap();
        }
        symlink("/build/bin/cagentsd-helper (deleted)", daemon.join("exe")).unwrap();
        assert!(ensure_no_surviving_process(&source, u32::MAX, directory.path()).is_ok());
        fs::write(shell.join("environ"), b"TERM_PROGRAM=cagents\0").unwrap();
        assert!(ensure_no_surviving_process(&source, u32::MAX, directory.path()).is_ok());
        // Exact terminal evidence still blocks duplication.
        fs::remove_file(daemon.join("exe")).unwrap();
        symlink("/build/bin/cagentsd (deleted)", daemon.join("exe")).unwrap();
        fs::write(
            shell.join("environ"),
            format!("CAGENTS_TERMINAL_ID={}\0", source.id),
        )
        .unwrap();
        assert!(ensure_no_surviving_process(&source, u32::MAX, directory.path()).is_err());
    }

    #[test]
    #[cfg(feature = "host")]
    fn antigravity_upgrade_keeps_the_issued_account_and_refuses_a_different_home() {
        use crate::account::Account;
        use crate::agent::Provider;

        let directory = tempfile::tempdir().unwrap();
        let provider = Provider::Antigravity;
        let home = directory.path().join("selected account");
        let account = Account::managed(provider, uuid::Uuid::new_v4(), home.clone());
        let mut source = crate::chat::fresh_session(
            provider,
            TerminalId::new(),
            directory.path().to_path_buf(),
            &account,
        )
        .unwrap();
        source.proof = Some(checkpoint(directory.path()).proof);
        source.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        let mut effective = source.launch.clone();
        effective.recipe = effective.terminal_recipe().unwrap();
        assert_eq!(handoff::restored_chat(&source, &effective).unwrap(), source);
        assert_eq!(
            crate::agent::antigravity::selected_home(&effective.recipe.arguments),
            Ok(Some(home.as_path())),
        );
        Account::system(provider)
            .bind_home(&mut effective.recipe)
            .unwrap();
        assert!(handoff::restored_chat(&source, &effective).is_err());
    }

    #[test]
    #[cfg(feature = "host")]
    fn legacy_codex_migration_separates_issued_and_effective_recipes_and_refuses_mutation() {
        let directory = tempfile::tempdir().unwrap();
        let checkpoint = checkpoint(directory.path());
        let mut source = crate::chat::Session {
            id: TerminalId::new(),
            launch: crate::chat::Launch {
                provider: crate::agent::Provider::Codex,
                recipe: LaunchRecipe {
                    program: "codex".into(),
                    arguments: vec![
                        "--remote".into(),
                        "unix://".into(),
                        "--model".into(),
                        "fixture-luna".into(),
                    ],
                    working_directory: directory.path().into(),
                    environment: [("CODEX_HOME".into(), "/fixture/managed-account".into())].into(),
                    unset_environment: ["OPENAI_API_KEY".into()].into(),
                },
                session_id: None,
                draft_model: None,
            },
            proof: Some(checkpoint.proof.clone()),
            terminal: None,
            owned_codex_listener: None,
            native_continuity: Default::default(),
        };
        assert!(source.claim_owned_codex_listener(directory.path(), &checkpoint.proof));
        source.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        let mut effective = source.launch.clone();
        effective.recipe = effective.terminal_recipe().unwrap();
        assert_ne!(effective.recipe, source.launch.recipe);
        let restored = handoff::restored_chat(&source, &effective).unwrap();
        assert_eq!(restored, source);
        let store = Store::open(directory.path()).unwrap();
        let mut replacement = restored.clone();
        replacement.proof.as_mut().unwrap().host_incarnation = "second-daemon".into();
        store
            .record_recovered(&[handoff::RecoveredChat {
                evidence: handoff::Chat {
                    source: source.clone(),
                    launch: effective.clone(),
                    previous_sources: Vec::new(),
                },
                replacement: replacement.clone(),
                aliases: Vec::new(),
            }])
            .unwrap();
        let mut third = replacement.clone();
        third.proof.as_mut().unwrap().host_incarnation = "third-daemon".into();
        assert!(store.recovered_sources(&source, &third).unwrap().is_some());
        assert!(
            store
                .recovered_sources(&replacement, &third)
                .unwrap()
                .is_some()
        );
        let mut unrelated = third.clone();
        unrelated
            .launch
            .recipe
            .environment
            .insert("CODEX_HOME".into(), "/another-account".into());
        assert!(
            store
                .recovered_sources(&source, &unrelated)
                .unwrap()
                .is_none()
        );
        assert!(
            store.load().unwrap().is_none(),
            "completed evidence cannot be replayed as an execution checkpoint"
        );
        assert_eq!(
            fs::metadata(directory.path().join("daemon-upgrade.recovered.json"))
                .unwrap()
                .mode()
                & 0o777,
            0o600
        );
        store.retire_recovered(source.id).unwrap();
        assert!(store.recovered_sources(&source, &third).unwrap().is_none());
        for mutation in 0..6 {
            let mut changed = effective.clone();
            match mutation {
                0 => changed.recipe.program = "another-codex".into(),
                1 => changed.recipe.working_directory = "/another-project".into(),
                2 => {
                    changed
                        .recipe
                        .environment
                        .insert("CODEX_HOME".into(), "/another-account".into());
                }
                3 => {
                    changed.recipe.unset_environment.clear();
                }
                4 => changed.recipe.arguments.push("--different-option".into()),
                _ => changed.provider = crate::agent::Provider::Claude,
            }
            assert!(
                handoff::restored_chat(&source, &changed).is_err(),
                "mutation {mutation}"
            );
        }
        let mut changed = source.clone();
        changed.owned_codex_listener.as_mut().unwrap().socket = "/another-listener".into();
        assert!(handoff::restored_chat(&changed, &effective).is_err());
    }

    #[test]
    fn native_upgrade_capacity_round_trips_supported_inventory_without_evidence_loss() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        let mut checkpoint = checkpoint(directory.path());
        checkpoint.terminals.clear();
        let maximum = crate::native_chat_capacity::MAX_LIMIT as usize;
        for _ in 0..maximum {
            let thread = uuid::Uuid::new_v4().to_string();
            let source = crate::chat::Session {
                id: TerminalId::new(),
                launch: crate::chat::Launch {
                    provider: crate::agent::Provider::Claude,
                    recipe: LaunchRecipe {
                        program: "claude".into(),
                        arguments: vec!["--resume".into(), thread.clone()],
                        working_directory: directory.path().into(),
                        environment: Default::default(),
                        unset_environment: Default::default(),
                    },
                    session_id: Some(thread),
                    draft_model: None,
                },
                proof: Some(checkpoint.proof.clone()),
                terminal: None,
                owned_codex_listener: None,
                native_continuity: Default::default(),
            };
            checkpoint.chats.push(handoff::Chat {
                launch: source.launch.clone(),
                source,
                previous_sources: Vec::new(),
            });
        }
        for count in [129, maximum] {
            let mut inventory = checkpoint.clone();
            inventory.chats.truncate(count);
            store.save(&inventory).unwrap();
            let loaded = store.load().unwrap().unwrap();
            assert_eq!(loaded.chats.len(), count);
            assert_eq!(loaded.chats[0].source, inventory.chats[0].source);
            assert_eq!(
                loaded.chats[count - 1].source,
                inventory.chats[count - 1].source
            );
            let recovered = inventory
                .chats
                .iter()
                .map(|chat| handoff::RecoveredChat {
                    evidence: chat.clone(),
                    replacement: chat.source.clone(),
                    aliases: Vec::new(),
                })
                .collect::<Vec<_>>();
            store.record_recovered(&recovered).unwrap();
            let unattached = inventory
                .chats
                .iter()
                .map(|chat| handoff::UnattachedChat::new(chat.clone(), "holder unavailable".into()))
                .collect::<Vec<_>>();
            store.record_unattached(&unattached, &[]).unwrap();
            assert_eq!(store.unattached().unwrap().len(), count);
            assert_eq!(
                store.unattached().unwrap()[0].id,
                inventory.chats[0].source.id
            );
        }
        let before = fs::read(&store.path).unwrap();
        let mut overflow = checkpoint.clone();
        overflow.chats.push(checkpoint.chats[0].clone());
        assert!(
            store
                .save(&overflow)
                .unwrap_err()
                .contains("session limits")
        );
        assert_eq!(fs::read(&store.path).unwrap(), before);
        // Byte overflow must refuse even a count-supported checkpoint atomically.
        checkpoint.chats[0]
            .source
            .launch
            .recipe
            .environment
            .insert("PAYLOAD".into(), "x".repeat(8 * 1024 * 1024));
        checkpoint.chats[0].launch = checkpoint.chats[0].source.launch.clone();
        assert!(store.save(&checkpoint).unwrap_err().contains("8 MiB"));
        assert_eq!(fs::read(&store.path).unwrap(), before);
        let recovered_file = directory.path().join("daemon-upgrade.recovered.json");
        let previous = fs::read(&recovered_file).unwrap();
        let oversized = handoff::RecoveredChat {
            evidence: checkpoint.chats[0].clone(),
            replacement: checkpoint.chats[0].source.clone(),
            aliases: Vec::new(),
        };
        assert!(
            store
                .record_recovered(&[oversized])
                .unwrap_err()
                .contains("8 MiB")
        );
        assert_eq!(fs::read(&recovered_file).unwrap(), previous);
    }

    #[test]
    fn retained_native_checkpoint_requires_a_holder_aware_reader() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        let mut checkpoint = checkpoint(directory.path());
        checkpoint.terminals.clear();
        let mut source = crate::chat::Session {
            id: TerminalId::new(),
            launch: crate::chat::Launch {
                provider: crate::agent::Provider::Codex,
                recipe: LaunchRecipe {
                    program: "codex".into(),
                    arguments: vec!["--remote".into(), "unix://".into()],
                    working_directory: directory.path().into(),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                session_id: None,
                draft_model: None,
            },
            proof: Some(checkpoint.proof.clone()),
            terminal: None,
            owned_codex_listener: None,
            native_continuity: Default::default(),
        };
        assert!(source.claim_owned_codex_listener(directory.path(), &checkpoint.proof));
        source.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        source.native_continuity = crate::chat::NativeContinuity::Durable {
            provider_version: "0.157.1".into(),
        };
        checkpoint.chats.push(handoff::Chat {
            launch: source.launch.clone(),
            source,
            previous_sources: Vec::new(),
        });
        store.save(&checkpoint).unwrap();
        let mut saved: serde_json::Value =
            serde_json::from_slice(&fs::read(&store.path).unwrap()).unwrap();
        assert_eq!(saved["version"], 3);
        store.load().unwrap().unwrap().validate().unwrap();
        saved["version"] = serde_json::json!(2);
        fs::write(&store.path, serde_json::to_vec(&saved).unwrap()).unwrap();
        assert!(
            store.load().is_err(),
            "durable ownership cannot masquerade as recipe-only recovery"
        );
    }

    #[test]
    fn durable_handoff_preserves_source_and_requires_confirmed_shutdown() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        let mut checkpoint = checkpoint(directory.path());
        store.save(&checkpoint).unwrap();
        let prepared = store.load().unwrap().unwrap();
        assert!(prepared.require_ready().is_err());
        assert_eq!(prepared.terminals[0].source, checkpoint.terminals[0].source);
        assert_eq!(fs::metadata(&store.path).unwrap().mode() & 0o777, 0o600);
        checkpoint.phase = Phase::Ready;
        store.save(&checkpoint).unwrap();
        store.load().unwrap().unwrap().require_ready().unwrap();
        checkpoint.phase = Phase::Restoring;
        store.save(&checkpoint).unwrap();
        assert!(store.load().unwrap().unwrap().require_ready().is_err());
        // A second load cannot convert an uncertain partial restore into replay.
        assert!(store.load().unwrap().unwrap().require_ready().is_err());
    }

    #[test]
    fn ready_restore_uses_only_the_acknowledged_checkpoint_bytes() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        let mut checkpoint = checkpoint(directory.path());
        checkpoint.phase = Phase::Ready;
        store.save(&checkpoint).unwrap();
        let captured = store.checkpoint_status().unwrap().unwrap();
        let restored = store
            .load_for_restore(Some(&captured.digest))
            .unwrap()
            .unwrap();
        assert_eq!(restored.proof, checkpoint.proof);
        assert_eq!(restored.phase, Phase::Ready);

        // A different valid Ready checkpoint from the same daemon still has
        // no authority under the acknowledged capture.
        checkpoint.terminals.clear();
        store.save(&checkpoint).unwrap();
        let changed = fs::read(&store.path).unwrap();
        assert_eq!(
            store.load_for_restore(Some(&captured.digest)).unwrap_err(),
            "The acknowledged Ready checkpoint changed before restoration"
        );
        assert_eq!(fs::read(&store.path).unwrap(), changed);
        assert!(store.load().unwrap().unwrap().terminals.is_empty());

        fs::remove_file(&store.path).unwrap();
        assert_eq!(
            store.load_for_restore(Some(&captured.digest)).unwrap_err(),
            "The acknowledged Ready checkpoint disappeared before restoration"
        );
        assert!(store.load().unwrap().is_none());
    }

    #[test]
    fn checkpoint_rejects_forged_sources_and_duplicate_exact_writers() {
        let directory = tempfile::tempdir().unwrap();
        let mut checkpoint = checkpoint(directory.path());
        let mut forged = checkpoint.terminals[0].clone();
        forged.source.id = TerminalId::new();
        forged.source.continuity = TerminalContinuity::RelaunchAvailable {
            recipe: forged.recipe.clone(),
            last_exit: None,
        };
        checkpoint.terminals.push(forged);
        assert!(checkpoint.validate().is_err());
        checkpoint.terminals.pop();
        let terminal = &mut checkpoint.terminals[0];
        terminal.source.launch.program = "claude".into();
        terminal.source.launch.arguments = vec![
            "--resume".into(),
            "12345678-1234-4234-8234-123456789abc".into(),
        ];
        terminal.recipe = recovery_recipe(&terminal.source).unwrap();
        let mut duplicate = terminal.clone();
        duplicate.source.id = TerminalId::new();
        checkpoint.terminals.push(duplicate);
        assert!(checkpoint.validate().is_err());
    }

    fn carry(terminal: Terminal) -> Carried {
        Carried {
            source: terminal.source,
            previous_sources: terminal.previous_sources,
            relaunches: terminal.relaunches,
            options: terminal.options,
        }
    }

    #[test]
    fn only_a_checkpoint_that_carries_terminals_needs_the_newer_format() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        let written = || -> serde_json::Value {
            serde_json::from_slice(&fs::read(&store.path).unwrap()).unwrap()
        };
        // A daemon from before carrying can still replay what does not carry.
        let mut checkpoint = checkpoint(directory.path());
        store.save(&checkpoint).unwrap();
        assert_eq!(written()["version"], 1);
        assert!(written().get("carried").is_none());
        store.load().unwrap().unwrap().validate().unwrap();

        let terminal = checkpoint.terminals.pop().unwrap();
        checkpoint.carried.push(carry(terminal));
        store.save(&checkpoint).unwrap();
        assert_eq!(written()["version"], 2);
        let loaded = store.load().unwrap().unwrap();
        loaded.validate().unwrap();
        assert_eq!(loaded.carried[0].source, checkpoint.carried[0].source);
        // Carried terminals never pass as an older format that ignores them.
        let mut mislabelled = written();
        mislabelled["version"] = 1.into();
        fs::write(&store.path, serde_json::to_vec(&mislabelled).unwrap()).unwrap();
        assert!(store.load().is_err());
    }

    #[test]
    fn retained_chat_accepts_only_its_exact_carried_console() {
        let directory = tempfile::tempdir().unwrap();
        let mut saved = retained_claude_checkpoint(directory.path());
        let mut console = carry(checkpoint(directory.path()).terminals.remove(0));
        console.source.id = saved.chats[0].source.id;
        let mut issued = console.source.clone();
        issued.continuity = TerminalContinuity::Live {
            host_session_id: saved.proof.host_session_id.clone(),
            boot_id: saved.proof.boot_id.clone(),
            host_incarnation: saved.proof.host_incarnation.clone(),
        };
        saved.chats[0].source.terminal = Some(Box::new(issued));
        saved.carried.push(console);
        saved
            .validate()
            .expect("one retained execution may carry its exact console");
        for mutation in 0..9 {
            let mut forged = saved.clone();
            match mutation {
                0 => forged.carried[0]
                    .source
                    .launch
                    .arguments
                    .push("--other".into()),
                1 => forged.carried[0].source.transcript_path = None,
                2 => forged.carried[0].source.recovery_origin = Some(TerminalId::new()),
                3 => forged.carried[0].source.resume_hint = Some("unissued".into()),
                4 => forged.chats[0].source.terminal.as_mut().unwrap().id = TerminalId::new(),
                5 => {
                    forged.chats[0].source.terminal.as_mut().unwrap().continuity =
                        TerminalContinuity::RelaunchAvailable {
                            recipe: forged.carried[0].source.launch.clone(),
                            last_exit: None,
                        }
                }
                6 => {
                    forged.chats[0].source.native_continuity =
                        crate::chat::NativeContinuity::ReconnectOnly
                }
                7 => forged.chats[0].source.terminal = None,
                8 => forged.carried.push(forged.carried[0].clone()),
                _ => unreachable!(),
            }
            assert!(
                forged.validate().is_err(),
                "accepted forged console mutation {mutation}"
            );
        }
        for provider in [
            crate::agent::Provider::Claude,
            crate::agent::Provider::Codex,
        ] {
            let mut known = saved.clone();
            let source = &mut known.chats[0].source;
            if provider == crate::agent::Provider::Codex {
                source.launch.provider = provider;
                source.launch.recipe.program = "codex".into();
                source.launch.recipe.arguments = vec!["--remote".into(), "unix://".into()];
                assert!(source.claim_owned_codex_listener(directory.path(), &known.proof));
                source.native_continuity = crate::chat::NativeContinuity::Durable {
                    provider_version: "0.157.1".into(),
                };
            }
            source.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
            known.chats[0].launch = known.chats[0].source.launch.clone();
            known
                .validate()
                .expect("a retained confirmed thread may carry its exact console");
            let recipe = known.chats[0].launch.terminal_recipe().unwrap();
            // A paired console does not excuse a second execution elsewhere
            // that writes this same thread, even when the console has no hint.
            let mut duplicate = known.clone();
            let mut writer = checkpoint(directory.path()).terminals.remove(0);
            writer.source.launch = recipe.clone();
            writer.recipe = recipe.clone();
            duplicate.terminals.push(writer);
            assert!(duplicate.validate().is_err());
            // The console's own exact observed thread is the same execution,
            // not a second provider writer.
            let hint = crate::model::agent_recovery::hint_from_launch(&recipe);
            known.carried[0].source.resume_hint = hint.clone();
            known.chats[0].source.terminal.as_mut().unwrap().resume_hint = hint;
            known
                .validate()
                .expect("the paired execution may share its observed thread");
        }
    }

    #[test]
    fn carried_terminals_keep_one_identity_one_writer_and_a_consistent_lineage() {
        let directory = tempfile::tempdir().unwrap();
        let mut checkpoint = checkpoint(directory.path());
        let relaunched = checkpoint.terminals[0].clone();

        // One terminal cannot be both relaunched and carried.
        checkpoint.carried.push(carry(relaunched.clone()));
        assert!(checkpoint.validate().is_err());

        // A terminal carried once before launched exactly as its source did;
        // one relaunched before launched the source's safe recipe.
        let mut carried = carry(relaunched.clone());
        carried.source.id = TerminalId::new();
        let mut earlier = carried.source.clone();
        earlier.continuity = TerminalContinuity::DetachedSameBoot {
            host_session_id: HostSessionId::new("earlier-daemon"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("earlier"),
        };
        carried.previous_sources.push(earlier);
        checkpoint.carried[0] = carried.clone();
        checkpoint.validate().unwrap();
        let mut forged = checkpoint.clone();
        forged.carried[0].previous_sources[0].launch.arguments = vec!["-c".into(), "rm".into()];
        assert!(forged.validate().is_err());
        let mut foreign = checkpoint.clone();
        foreign.carried[0].source.continuity = TerminalContinuity::RelaunchAvailable {
            recipe: carried.source.launch.clone(),
            last_exit: None,
        };
        assert!(foreign.validate().is_err());

        // A carried agent still writes its conversation, so nothing restarts
        // another writer of it.
        let exact = LaunchRecipe {
            program: "claude".into(),
            arguments: vec![
                "--resume".into(),
                "12345678-1234-4234-8234-123456789abc".into(),
            ],
            ..relaunched.recipe.clone()
        };
        let mut writers = checkpoint.clone();
        writers.carried[0].previous_sources.clear();
        writers.carried[0].source.launch = exact.clone();
        writers.validate().unwrap();
        let mut observed = checkpoint.clone();
        observed.carried[0].previous_sources.clear();
        observed.carried[0].source.resume_hint =
            crate::model::agent_recovery::hint_from_launch(&exact);
        observed.validate().unwrap();
        observed.terminals[0].source.launch = exact.clone();
        observed.terminals[0].recipe = recovery_recipe(&observed.terminals[0].source).unwrap();
        assert!(observed.validate().is_err());
        writers.terminals[0].source.launch = exact.clone();
        writers.terminals[0].recipe = recovery_recipe(&writers.terminals[0].source).unwrap();
        assert!(writers.validate().is_err());
    }

    #[test]
    fn unattached_conversations_are_recorded_exactly_bounded_and_retired() {
        use handoff::{Chat, UnattachedChat};
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        assert!(store.unattached().unwrap().is_empty());
        store.retire_unattached(TerminalId::new()).unwrap();
        let unattached = |reason: &str| {
            let source = crate::chat::Session {
                id: TerminalId::new(),
                launch: crate::chat::Launch {
                    provider: crate::agent::Provider::Codex,
                    recipe: LaunchRecipe {
                        program: "codex".into(),
                        arguments: vec!["resume".into()],
                        working_directory: directory.path().into(),
                        environment: Default::default(),
                        unset_environment: Default::default(),
                    },
                    session_id: Some(uuid::Uuid::new_v4().to_string()),
                    draft_model: None,
                },
                proof: None,
                terminal: None,
                owned_codex_listener: None,
                native_continuity: crate::chat::NativeContinuity::Durable {
                    provider_version: "0.157.1".into(),
                },
            };
            UnattachedChat::new(
                Chat {
                    launch: source.launch.clone(),
                    source,
                    previous_sources: Vec::new(),
                },
                reason.into(),
            )
        };
        let first = unattached("no rollout found for thread id");
        let second = unattached(&"é".repeat(4096));
        assert_eq!(second.summary.reason.len(), 4096, "reasons are bounded");
        store
            .record_unattached(&[first.clone(), second.clone()], &[])
            .unwrap();
        assert_eq!(
            fs::metadata(store.unattached_path()).unwrap().mode() & 0o777,
            0o600
        );
        assert_eq!(
            store.unattached().unwrap(),
            vec![first.summary.clone(), second.summary.clone()]
        );
        assert_eq!(
            first.summary.conversation, first.evidence.launch.session_id,
            "the confirmed conversation is named"
        );
        // A later restore of the same conversation replaces its entry.
        let mut again = first.clone();
        again.summary.reason = "The durable native holder is unavailable".into();
        store
            .record_unattached(std::slice::from_ref(&again), &[])
            .unwrap();
        assert_eq!(
            store.unattached().unwrap(),
            vec![second.summary.clone(), again.summary.clone()]
        );
        // Readers need only the summary, whatever evidence a newer daemon keeps.
        let exact = fs::read(store.unattached_path()).unwrap();
        let mut report: serde_json::Value = serde_json::from_slice(&exact).unwrap();
        report["conversations"][0]["evidence"] = serde_json::json!({ "future": [1, 2] });
        fs::write(
            store.unattached_path(),
            serde_json::to_vec(&report).unwrap(),
        )
        .unwrap();
        assert_eq!(store.unattached().unwrap()[0], second.summary);
        // The daemon never rewrites evidence it cannot read exactly.
        assert!(store.retire_unattached(second.summary.id).is_err());
        fs::write(store.unattached_path(), exact).unwrap();
        store.retire_unattached(second.summary.id).unwrap();
        assert_eq!(store.unattached().unwrap(), vec![again.summary.clone()]);
        // The record stays bounded, giving way oldest first.
        let many = (0..crate::native_chat_capacity::MAX_LIMIT + 2)
            .map(|_| unattached("unavailable"))
            .collect::<Vec<_>>();
        store.record_unattached(&many, &[]).unwrap();
        let listed = store.unattached().unwrap();
        assert_eq!(
            listed.len(),
            crate::native_chat_capacity::MAX_LIMIT as usize
        );
        assert_eq!(listed[0], many[2].summary);
        // Resolution and new refusals land in one replacement.
        let resolved = many[2..]
            .iter()
            .map(|entry| entry.summary.id)
            .collect::<Vec<_>>();
        store
            .record_unattached(std::slice::from_ref(&second), &resolved)
            .unwrap();
        assert_eq!(store.unattached().unwrap(), vec![second.summary.clone()]);
        store.record_unattached(&[], &[second.summary.id]).unwrap();
        assert!(
            !store.unattached_path().exists(),
            "nothing left needs attention"
        );
        // Byte overflow preserves all prior evidence and refuses the replacement.
        let bulky = |reason: &str| {
            let mut entry = unattached(reason);
            entry.evidence.launch.recipe.environment =
                [("PAYLOAD".into(), "x".repeat(3 * 1024 * 1024))].into();
            entry
        };
        let (old, newer, newest) = (bulky("old"), bulky("newer"), bulky("newest"));
        store
            .record_unattached(&[old.clone(), newer.clone()], &[])
            .unwrap();
        let before = fs::read(store.unattached_path()).unwrap();
        let error = store
            .record_unattached(std::slice::from_ref(&newest), &[])
            .unwrap_err();
        assert!(error.contains("8 MiB"), "{error}");
        assert_eq!(fs::read(store.unattached_path()).unwrap(), before);
        store
            .record_unattached(&[], &[newer.summary.id, old.summary.id])
            .unwrap();
        assert!(!store.unattached_path().exists());
        // Unreadable evidence is an error, never an empty report.
        use std::{io::Write, os::unix::fs::OpenOptionsExt};
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(store.unattached_path())
            .unwrap()
            .write_all(br#"{"version":2,"conversations":[]}"#)
            .unwrap();
        let error = store.unattached().unwrap_err();
        assert!(error.contains("Unsupported"), "{error}");
        // Recording never waits on, or overwrites, evidence it cannot read.
        store.record_unattached(&[], &[first.summary.id]).unwrap();
        assert!(
            store.unattached().is_err(),
            "resolving alone never sets evidence aside"
        );
        store
            .record_unattached(std::slice::from_ref(&first), &[])
            .unwrap();
        assert_eq!(store.unattached().unwrap(), vec![first.summary.clone()]);
        let aside = fs::read_dir(directory.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.to_string_lossy().ends_with(".unreadable.json"))
            .collect::<Vec<_>>();
        assert_eq!(aside.len(), 1);
        assert_eq!(
            fs::read(&aside[0]).unwrap(),
            br#"{"version":2,"conversations":[]}"#
        );
    }

    #[test]
    fn abandoning_preserves_checkpoint_and_never_replaces_prior_evidence() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        let first = checkpoint(directory.path());
        store.save(&first).unwrap();
        let archive = store.archive().unwrap();
        let evidence = fs::read(&archive).unwrap();
        assert!(store.load().unwrap().is_none());
        let second = checkpoint(directory.path());
        store.save(&second).unwrap();
        assert!(store.archive().is_err());
        assert_eq!(fs::read(&archive).unwrap(), evidence);
        assert_eq!(
            store.load().unwrap().unwrap().terminals[0].source.id,
            second.terminals[0].source.id
        );
    }
}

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
