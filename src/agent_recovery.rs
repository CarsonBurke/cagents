//! Exact, opt-in agent recovery evidence. Never searches a session directory or
//! selects a recent conversation; unknown launches retain their shell fallback.
#[cfg(any(feature = "host", feature = "ui"))]
use std::path::Path;
#[cfg(feature = "host")]
use std::{fs, io::Read};

use serde::{Deserialize, Serialize};

use super::LaunchRecipe;
use crate::agent::Provider;
pub use crate::process::stat::{process_identity, process_stat_fields};

#[cfg(feature = "host")]
#[path = "agent_recovery/reports.rs"]
pub mod reports;

const MAX_HINT_BYTES: usize = 16 * 1024;
const MAX_ARGV_BYTES: usize = 8 * 1024;
#[cfg(feature = "host")]
const MAX_OBSERVED_ARGV_BYTES: usize = MAX_ARGV_BYTES
    + crate::agent::claude::attribution::MAX_INLINE_ATTRIBUTION
    + crate::agent_execution::terminal_hook::launch::MAX_OPTION_BYTES
    + 16;

/// Host-only activity evidence, separate from normalized recovery authority.
#[cfg(feature = "host")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentProcess {
    pub pid: i32,
    pub start: u64,
    pub provider: Provider,
    pub launch: LaunchRecipe,
    pub recovery: LaunchRecipe,
}
/// The kernel identity of an observed provider within the current boot.
#[cfg(feature = "host")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AgentProcessIdentity {
    pub pid: i32,
    pub start: u64,
}

#[cfg(feature = "host")]
impl AgentProcess {
    pub fn identity(&self) -> AgentProcessIdentity {
        AgentProcessIdentity {
            pid: self.pid,
            start: self.start,
        }
    }
}

#[cfg(feature = "host")]
impl AgentProcessIdentity {
    /// Foreground departure alone says nothing about this provider's life.
    /// Only a kernel-confirmed exit or PID reuse can settle its request.
    pub fn has_exited(self) -> bool {
        let Ok(pid) = u32::try_from(self.pid) else {
            return false;
        };
        if pid <= 1 {
            return false;
        }
        #[cfg(target_os = "linux")]
        {
            use crate::{daemon::holder_registry::Process, pinned_process::PinnedProcess};
            let pin = match PinnedProcess::open_unreaped(pid) {
                Ok(pin) => pin,
                Err(error) => return error.kind() == std::io::ErrorKind::NotFound,
            };
            match Process::read(self.pid) {
                Ok(current) => current.start != self.start || pin.exited().unwrap_or(false),
                // The proc mount may hide a live PID. Only the kernel
                // descriptor can distinguish that from a process that exited.
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    pin.exited().unwrap_or(false)
                }
                Err(_) => false,
            }
        }
        #[cfg(target_os = "macos")]
        {
            crate::pinned_process::exited_since(pid, self.start).unwrap_or(false)
        }
    }
}

/// The `provider` process that ran hook process `pid`: the nearest of `pid`
/// and its ancestors that runs a provider, within the few generations a
/// shell between them adds, when that is `provider` and still runs.
#[cfg(feature = "host")]
fn hook_provider(
    pid: i32,
    provider: Provider,
) -> Option<(i32, crate::pinned_process::PinnedProcess, ForegroundLaunch)> {
    let mut pid = pid;
    for _ in 0..8 {
        if pid <= 1 {
            break;
        }
        let pin = crate::pinned_process::PinnedProcess::open(pid.try_into().ok()?).ok()?;
        let launch =
            read_process_launch(&ProcessView::native(pid), ForegroundRequest::process_only())?;
        if let Some(recognized) = launch.recognized {
            return (recognized == provider && !pin.exited().ok()?).then_some((pid, pin, launch));
        }
        pid = pin.parent_pid().ok()?.try_into().ok()?;
    }
    None
}

/// The `provider` process that ran the hook process `pid`, as
/// [`hook_provider`] finds it.
#[cfg(feature = "host")]
pub fn hook_provider_process(pid: u32, provider: Provider) -> Option<AgentProcessIdentity> {
    let (pid, _, launch) = hook_provider(pid.try_into().ok()?, provider)?;
    Some(AgentProcessIdentity {
        pid,
        start: launch.start,
    })
}

/// A hint version: the exact conversation, ready to resume.
const EXACT: u8 = 1;
/// A hint version: the agent was recognized, but nothing confirmed which
/// conversation it is in, so any conversation its launch names may be stale.
const RECOGNIZED: u8 = 2;
/// A hint version: observation confirmed the agent is still in the only
/// conversation its launch names, if any, but the launch carries options exact
/// recovery won't replay.
const CONFIRMED: u8 = 3;
/// A provider report withheld exact identity, and the observed launch could
/// not fit in a saved hint. The original launch is not recovery authority.
const UNCONFIRMED_REPORT_HINT: &str = r#"{"version":4}"#;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AgentResumeHint {
    version: u8,
    recipe: LaunchRecipe,
}

/// Accept only complete UUIDs, never the CLI's prefix/name/picker shortcuts.
fn exact_id(value: &str) -> bool {
    value.len() == 36 && uuid::Uuid::parse_str(value).is_ok()
}

/// Rebuild an interactive resume invocation without replaying an initial prompt,
/// forking a conversation, or carrying an implicit latest-session selector.
pub fn resume_recipe(launch: &LaunchRecipe) -> Option<LaunchRecipe> {
    interactive_recipe(launch, Selector::Exact)
}

/// Start an independent conversation with the same supported configuration,
/// never a second writer to the source conversation or a replayed prompt.
pub fn fresh_recipe(launch: &LaunchRecipe) -> Option<LaunchRecipe> {
    let mut recipe = interactive_recipe(launch, Selector::Fresh)?;
    if Provider::from_program(&recipe.program)? == Provider::Omp
        && !recipe.arguments.iter().any(|arg| arg == "--session-dir")
    {
        let root = Provider::Omp.session_root(&recipe)?;
        recipe.arguments.extend([
            "--session-dir".into(),
            root.join("sessions")
                .join("native")
                .to_string_lossy()
                .into_owned(),
        ]);
    }
    Some(recipe)
}

/// Reopen the provider's own conversation picker with the same supported
/// configuration. This recovers a recognised agent whose exact conversation
/// was never established: nothing is guessed, resumed or replayed, and the
/// user chooses the conversation - or a new one - themselves.
///
/// Every selector the launch carried is dropped, whether an exact ID, a picker
/// search term or a latest-session shortcut, since the picker supersedes it.
pub fn picker_recipe(launch: &LaunchRecipe) -> Option<LaunchRecipe> {
    interactive_recipe(launch, Selector::Picker)
}

/// The conversations a launch names through its provider's selectors, each
/// with the value it gives the selector. Options cagents doesn't know can't be
/// parsed, so any argument that reads as a selector counts, wherever it falls.
/// A selector without a value opens a picker or the latest conversation, which
/// names none.
fn named_conversations(launch: &LaunchRecipe) -> Vec<&str> {
    let Some((provider, arguments)) = Provider::launched(launch) else {
        return Vec::new();
    };
    let mut named = Vec::new();
    let mut args = arguments.iter().peekable();
    while let Some(argument) = args.next() {
        let (flag, inline) = argument
            .split_once('=')
            .map_or((argument.as_str(), None), |(flag, value)| {
                (flag, Some(value))
            });
        if !provider.is_identity_option(flag) {
            continue;
        }
        if let Some(value) = inline.or_else(|| {
            args.next_if(|value| !value.starts_with('-'))
                .map(String::as_str)
        }) {
            named.push(value);
        }
    }
    named
}

/// Whether rerunning a launch reopens a particular conversation.
pub fn names_conversation(launch: &LaunchRecipe) -> bool {
    !named_conversations(launch).is_empty()
}

/// Whether rerunning `launch` could reopen a conversation the agent has since
/// left: the hint is recognition-only, observation never confirmed the
/// conversation the launch, or the agent's observed launch, names.
pub fn reopens_unconfirmed_conversation(hint: &str, launch: &LaunchRecipe) -> bool {
    if hint == UNCONFIRMED_REPORT_HINT {
        return true;
    }
    if hint.len() > MAX_HINT_BYTES {
        return false;
    }
    serde_json::from_str::<AgentResumeHint>(hint).is_ok_and(|hint| {
        hint.version == RECOGNIZED
            && (names_conversation(launch) || names_conversation(&hint.recipe))
    })
}

/// Whether `recipe` is exactly the picker `picker_recipe` builds for it.
pub fn is_picker_recipe(recipe: &LaunchRecipe) -> bool {
    picker_recipe(recipe).as_ref() == Some(recipe)
}

/// Which conversation an interactive recipe rebuilt from a launch selects.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Selector {
    /// None: the provider starts a new conversation.
    Fresh,
    /// The exact conversation the launch names, which it must name.
    Exact,
    /// The provider's picker, superseding any selector the launch carried.
    Picker,
}

fn interactive_recipe(launch: &LaunchRecipe, selector: Selector) -> Option<LaunchRecipe> {
    let provider = Provider::from_program(&launch.program)?;
    if launch.arguments.len() > 128
        || launch.arguments.iter().map(String::len).sum::<usize>() > MAX_ARGV_BYTES
    {
        return None;
    }
    let mut id = None;
    let mut arguments = Vec::new();
    let mut working_directory = launch.working_directory.clone();
    let mut args = launch.arguments.iter().peekable();
    while let Some(argument) = args.next() {
        let (flag, inline) = argument
            .split_once('=')
            .map_or((argument.as_str(), None), |(flag, value)| {
                (flag, Some(value))
            });
        if selector == Selector::Picker {
            if provider.is_latest_selector(flag) && inline.is_none() {
                continue;
            }
            if provider.is_identity_option(flag) {
                // Claude's and OMP's selectors take an optional value, Codex's
                // subcommand an optional positional ID or name: whichever it
                // is, the picker supersedes it.
                if inline.is_none() {
                    args.next_if(|value| !value.starts_with('-'));
                }
                continue;
            }
        }
        if provider.is_cwd_option(flag) {
            let value = inline.or_else(|| args.next().map(String::as_str))?;
            if value.is_empty() || value.starts_with('-') || value.contains('\0') {
                return None;
            }
            working_directory = launch.working_directory.join(value);
            continue;
        }
        if provider.is_identity_option(flag) {
            let value = inline.or_else(|| args.next().map(String::as_str))?;
            if id.is_some() || !exact_id(value) {
                return None;
            }
            id = Some(value.to_owned());
            continue;
        }
        if provider.is_value_option(flag) {
            let value = inline.or_else(|| args.next().map(String::as_str))?;
            // Claude explicitly uses an empty source list to disable settings.
            // Dropping it would re-enable configuration on native/CLI resume.
            if (value.is_empty() && !(provider == Provider::Claude && flag == "--setting-sources"))
                || value.starts_with('-')
                || value.contains('\0')
            {
                return None;
            }
            arguments.extend([flag.to_owned(), value.to_owned()]);
        } else if provider.is_switch(flag) && inline.is_none() {
            arguments.push(flag.to_owned());
        } else {
            // Unknown flags or positional prompts may change session identity.
            return None;
        }
    }
    if provider == Provider::Antigravity
        && let Some(home) = crate::agent::antigravity::selected_home(&arguments)
            .ok()?
            .map(std::path::Path::to_path_buf)
    {
        crate::agent::antigravity::bind_home(&mut arguments, Some(&home)).ok()?;
    }
    match selector {
        Selector::Fresh => {}
        Selector::Exact => provider.append_resume(&mut arguments, id?),
        Selector::Picker if provider.has_resume_picker() => {
            provider.append_resume_picker(&mut arguments)
        }
        Selector::Picker => return None,
    }
    Some(LaunchRecipe {
        arguments,
        working_directory,
        ..launch.clone()
    })
}

#[cfg(feature = "host")]
pub const CLAUDE_ATTRIBUTION_OVERLAY: &str = "CAGENTS_CLAUDE_ATTRIBUTION_OVERLAY";

#[cfg(feature = "host")]
#[derive(Debug, Serialize, Deserialize)]
pub struct ClaudeAttributionOverlay {
    pub position: usize,
    pub argument: String,
    pub original: Vec<String>,
}

/// Resolve the managed preference at the spawn boundary and keep it out of
/// the recipe used for the next restore. Explicit attribution wins.
#[cfg(feature = "host")]
pub fn claude_attribution_overlay(launch: &LaunchRecipe) -> Option<ClaudeAttributionOverlay> {
    claude_attribution_overlay_with(
        launch,
        crate::agent::claude::attribution::managed_attribution,
    )
}

#[cfg(feature = "host")]
pub fn claude_attribution_overlay_with(
    launch: &LaunchRecipe,
    attribution: impl FnOnce(&LaunchRecipe, &str) -> Option<serde_json::Value>,
) -> Option<ClaudeAttributionOverlay> {
    let provider = Provider::Claude;
    if Provider::from_program(&launch.program) != Some(provider) {
        return None;
    }
    let recipe = interactive_recipe(launch, Selector::Fresh)
        .or_else(|| interactive_recipe(launch, Selector::Picker))?;
    let mut sources = "user,project,local";
    let mut explicit = None;
    let mut arguments = launch.arguments.iter().enumerate().peekable();
    while let Some((position, argument)) = arguments.next() {
        let (flag, inline) = argument
            .split_once('=')
            .map_or((argument.as_str(), None), |(key, value)| (key, Some(value)));
        if provider.is_identity_option(flag) {
            if inline.is_none() {
                arguments.next_if(|(_, value)| !value.starts_with('-'));
            }
        } else if provider.is_value_option(flag) || provider.is_cwd_option(flag) {
            let (value, length) = match inline {
                Some(value) => (value, 1),
                None => (arguments.next()?.1.as_str(), 2),
            };
            match flag {
                "--settings" => explicit = Some((position, length, value)),
                "--setting-sources" => sources = value,
                _ => {}
            }
        }
    }
    let (position, original) = explicit.map_or((0, Vec::new()), |(position, length, _)| {
        (
            position,
            launch.arguments[position..position + length].to_vec(),
        )
    });
    if launch_argv_bytes(launch) > MAX_ARGV_BYTES {
        return None;
    }
    let value = crate::agent::claude::attribution::launch_attribution_argument(
        explicit.map(|(_, _, value)| value),
        || attribution(&recipe, sources),
        crate::agent::claude::attribution::prepare_terminal_attribution_directory,
    )?;
    Some(ClaudeAttributionOverlay {
        position,
        argument: format!("--settings={value}"),
        original,
    })
}

#[cfg(feature = "host")]
fn launch_argv_bytes(launch: &LaunchRecipe) -> usize {
    std::iter::once(&launch.program)
        .chain(&launch.arguments)
        .map(|argument| argument.len() + 1)
        .sum()
}

#[cfg(feature = "host")]
fn restore_claude_attribution(launch: &mut LaunchRecipe, environment: &[u8]) {
    let Some((Provider::Claude, arguments)) = Provider::launched(launch) else {
        return;
    };
    let Some(overlay) = environment.split(|byte| *byte == 0).find_map(|entry| {
        let json = entry
            .strip_prefix(CLAUDE_ATTRIBUTION_OVERLAY.as_bytes())?
            .strip_prefix(b"=")?;
        serde_json::from_slice::<ClaudeAttributionOverlay>(json).ok()
    }) else {
        return;
    };
    if arguments.get(overlay.position) != Some(&overlay.argument) {
        return;
    }
    let inline = match overlay.original.as_slice() {
        [] => None,
        [joined] => match joined.strip_prefix("--settings=") {
            Some(value) => Some(value),
            None => return,
        },
        [flag, value] if flag == "--settings" => Some(value.as_str()),
        _ => return,
    };
    let Some(value) =
        crate::agent::claude::attribution::decode_attribution_argument(&overlay.argument)
    else {
        return;
    };
    let Some(generated) = serde_json::from_str::<serde_json::Value>(&value)
        .ok()
        .and_then(|settings| settings.get("attribution").cloned())
    else {
        return;
    };
    let expected =
        crate::agent::claude::attribution::attribution_settings(inline, || Some(generated));
    if expected.as_deref() == Some(value.as_str()) {
        // An interpreter, when present, owns argv[1]. The recorded
        // position is relative to the provider's own arguments.
        let index = launch.arguments.len() - arguments.len() + overlay.position;
        launch.arguments.splice(index..=index, overlay.original);
    }
}

/// Bind provider-confirmed identity while discarding already-consumed prompts.
/// Unknown options remain a hard refusal, especially permission/account flags.
pub fn bind_session(launch: &LaunchRecipe, id: &str) -> Option<LaunchRecipe> {
    if !exact_id(id) {
        return None;
    }
    let provider = Provider::from_program(&launch.program)?;
    let mut recipe = launch.clone();
    let mut arguments = Vec::new();
    let mut args = launch.arguments.iter().peekable();
    while let Some(argument) = args.next() {
        let (flag, inline) = argument
            .split_once('=')
            .map_or((argument.as_str(), None), |(flag, value)| {
                (flag, Some(value))
            });
        if provider.is_latest_selector(flag) && inline.is_none() {
            continue;
        }
        if provider.is_identity_option(flag) {
            if inline.is_none() && args.peek().is_some_and(|value| !value.starts_with('-')) {
                args.next();
            }
        } else if provider.is_cwd_option(flag) || provider.is_value_option(flag) {
            arguments.push(argument.clone());
            if inline.is_none() {
                arguments.push(args.next()?.clone());
            }
        } else if provider.is_switch(flag) && inline.is_none() {
            arguments.push(argument.clone());
        } else if flag.starts_with('-') {
            return None;
        }
        // Positional text/images were consumed by the live CLI, not replayed.
    }
    provider.append_resume(&mut arguments, id.to_owned());
    recipe.arguments = arguments;
    resume_recipe(&recipe)
}

pub fn hint_from_launch(launch: &LaunchRecipe) -> Option<String> {
    let recipe = resume_recipe(launch)?;
    let hint = serde_json::to_string(&AgentResumeHint {
        version: EXACT,
        recipe,
    })
    .ok()?;
    (hint.len() <= MAX_HINT_BYTES).then_some(hint)
}

pub fn recipe_from_hint(hint: &str) -> Option<LaunchRecipe> {
    if hint.len() > MAX_HINT_BYTES {
        return None;
    }
    let hint: AgentResumeHint = serde_json::from_str(hint).ok()?;
    (hint.version == EXACT).then_some(())?;
    resume_recipe(&hint.recipe)
}

/// Recognition is not recovery authority. Fresh foreground agents expose a
/// native-chat action while exact process-bound evidence is resolved separately.
pub fn observed_hint_from_launch(launch: &LaunchRecipe) -> Option<String> {
    if let Some(hint) = hint_from_launch(launch) {
        return Some(hint);
    }
    Provider::from_program(&launch.program)?;
    if launch.arguments.len() > 128
        || launch.arguments.iter().map(String::len).sum::<usize>() > MAX_ARGV_BYTES
    {
        return None;
    }
    let hint = serde_json::to_string(&AgentResumeHint {
        version: RECOGNIZED,
        recipe: launch.clone(),
    })
    .ok()?;
    (hint.len() <= MAX_HINT_BYTES).then_some(hint)
}

/// Whether a saved hint prevents using the terminal's original resume arguments.
pub fn withholds_original_resume(hint: &str) -> bool {
    hint == UNCONFIRMED_REPORT_HINT || observed_launch_from_hint(hint).is_some()
}

pub fn observed_launch_from_hint(hint: &str) -> Option<LaunchRecipe> {
    if hint.len() > MAX_HINT_BYTES {
        return None;
    }
    let hint: AgentResumeHint = serde_json::from_str(hint).ok()?;
    match hint.version {
        EXACT => resume_recipe(&hint.recipe),
        RECOGNIZED | CONFIRMED => (Provider::from_program(&hint.recipe.program).is_some()
            && hint.recipe.arguments.len() <= 128
            && hint.recipe.arguments.iter().map(String::len).sum::<usize>() <= MAX_ARGV_BYTES)
            .then_some(hint.recipe),
        _ => None,
    }
}

#[cfg(feature = "host")]
fn bounded_read(path: impl AsRef<Path>, limit: usize) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    fs::File::open(path)
        .ok()?
        .take((limit + 1) as u64)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() <= limit).then_some(bytes)
}

/// Cheap liveness check for a previously discovered process. This is not launch
/// or conversation evidence: exec can retain PID/start/group, so changed facts
/// and recovery still require the full foreground observation.
#[cfg(feature = "host")]
pub fn process_in_foreground(process: &AgentProcess, group: i32) -> bool {
    process.pid > 0
        && group > 0
        && ProcessView::native(process.pid).identity() == Some((group, process.start))
}

#[cfg(feature = "host")]
enum ProcessView {
    #[cfg(any(target_os = "linux", test))]
    Proc(std::path::PathBuf),
    #[cfg(target_os = "macos")]
    Darwin(u32),
}

#[cfg(feature = "host")]
impl ProcessView {
    fn native(pid: i32) -> Self {
        #[cfg(target_os = "linux")]
        return Self::Proc(Path::new("/proc").join(pid.to_string()));
        #[cfg(target_os = "macos")]
        return Self::Darwin(pid as u32);
    }

    fn is_darwin(&self) -> bool {
        match self {
            #[cfg(any(target_os = "linux", test))]
            Self::Proc(_) => false,
            #[cfg(target_os = "macos")]
            Self::Darwin(_) => true,
        }
    }

    fn identity(&self) -> Option<(i32, u64)> {
        match self {
            #[cfg(any(target_os = "linux", test))]
            Self::Proc(root) => process_identity(&bounded_read(root.join("stat"), 4096)?),
            #[cfg(target_os = "macos")]
            &Self::Darwin(pid) => {
                let record = crate::process::table::record(pid as i32).ok()?;
                (record.bsd.pbsi_status != libc::SZOMB)
                    .then_some((record.bsd.pbsi_pgid as i32, record.start?))
            }
        }
    }

    fn launch(&self) -> Option<ProcessLaunch> {
        match self {
            #[cfg(any(target_os = "linux", test))]
            Self::Proc(root) => Some(ProcessLaunch {
                arguments: bounded_read(root.join("cmdline"), MAX_OBSERVED_ARGV_BYTES)?,
                directory: fs::read_link(root.join("cwd")).ok()?,
                environment: self.environment(),
            }),
            #[cfg(target_os = "macos")]
            &Self::Darwin(pid) => {
                let observed = crate::process::inspect::arguments(pid).ok()?;
                let arguments = observed.command_line();
                let environment = process_environment(observed);
                (arguments.len() <= MAX_OBSERVED_ARGV_BYTES).then_some(())?;
                Some(ProcessLaunch {
                    arguments,
                    directory: crate::process::inspect::working_directory(pid).ok()?,
                    environment,
                })
            }
        }
    }

    fn environment(&self) -> Option<Vec<u8>> {
        match self {
            #[cfg(any(target_os = "linux", test))]
            Self::Proc(root) => bounded_read(
                root.join("environ"),
                MAX_PROCESS_ENVIRONMENT + MAX_ATTRIBUTION_MARKER_BYTES,
            )
            .and_then(bounded_process_environment),
            #[cfg(target_os = "macos")]
            &Self::Darwin(pid) => {
                process_environment(crate::process::inspect::arguments(pid).ok()?)
            }
        }
    }

    fn children(&self, pid: i32) -> Option<Vec<i32>> {
        match self {
            #[cfg(any(target_os = "linux", test))]
            Self::Proc(root) => {
                let bytes = bounded_read(root.join(format!("task/{pid}/children")), 4096)?;
                std::str::from_utf8(&bytes)
                    .ok()?
                    .split_whitespace()
                    .map(|child| child.parse().ok())
                    .collect()
            }
            #[cfg(target_os = "macos")]
            &Self::Darwin(_) => crate::pinned_process::children_of(pid as u32)
                .ok()?
                .into_iter()
                .map(|pid| i32::try_from(pid).ok())
                .collect(),
        }
    }

    fn executable(&self, _start: u64) -> Option<std::path::PathBuf> {
        match self {
            #[cfg(any(target_os = "linux", test))]
            Self::Proc(root) => fs::read_link(root.join("exe")).ok(),
            #[cfg(target_os = "macos")]
            &Self::Darwin(pid) => crate::pinned_process::PinnedProcess::open_started(pid, _start)
                .ok()?
                .executable()
                .ok(),
        }
    }
}

#[cfg(all(feature = "host", target_os = "macos"))]
fn process_environment(observed: crate::process::inspect::Arguments) -> Option<Vec<u8>> {
    // XNU can return valid argv and withhold the entire environment for
    // restricted executables. Empty bytes cannot establish account settings.
    if observed.environment.is_empty() {
        return None;
    }
    bounded_process_environment(observed.environ())
}

#[cfg(feature = "host")]
const MAX_PROCESS_ENVIRONMENT: usize = 128 * 1024;

#[cfg(feature = "host")]
const MAX_ATTRIBUTION_MARKER_BYTES: usize = 96 * 1024;

#[cfg(feature = "host")]
fn bounded_process_environment(environment: Vec<u8>) -> Option<Vec<u8>> {
    if environment.len() <= MAX_PROCESS_ENVIRONMENT {
        return Some(environment);
    }
    if environment.len() > MAX_PROCESS_ENVIRONMENT + MAX_ATTRIBUTION_MARKER_BYTES {
        return None;
    }
    // Preserve the existing budget for the process's own environment. The
    // exact generated setting is verified separately before argv is restored.
    let mut entries = environment
        .split_inclusive(|byte| *byte == 0)
        .filter(|entry| {
            entry
                .strip_prefix(CLAUDE_ATTRIBUTION_OVERLAY.as_bytes())
                .and_then(|value| value.strip_prefix(b"="))
                .is_some_and(|json| {
                    serde_json::from_slice::<ClaudeAttributionOverlay>(
                        json.strip_suffix(&[0]).unwrap_or(json),
                    )
                    .is_ok()
                })
        });
    let marker = entries.next()?;
    if entries.next().is_some() || environment.len() - marker.len() > MAX_PROCESS_ENVIRONMENT {
        return None;
    }
    Some(environment)
}

#[cfg(feature = "host")]
struct ProcessLaunch {
    arguments: Vec<u8>,
    directory: std::path::PathBuf,
    environment: Option<Vec<u8>>,
}

#[cfg(feature = "host")]
#[derive(Debug, PartialEq, Eq)]
enum SessionIdentity {
    Exact(String),
    /// The provider explicitly published a never-materialized session boundary.
    #[cfg(any(target_os = "linux", test))]
    Fresh(std::path::PathBuf),
    Ambiguous,
}

#[cfg(feature = "host")]
fn process_runtime_identity(
    process: &ProcessView,
    pid: i32,
    launch: &LaunchRecipe,
    start: u64,
) -> Option<SessionIdentity> {
    let provider = Provider::from_program(&launch.program)?;
    let Some(session_root) = provider.session_root(launch) else {
        return process.is_darwin().then_some(SessionIdentity::Ambiguous);
    };
    match process {
        #[cfg(any(target_os = "linux", test))]
        ProcessView::Proc(root) if provider == Provider::Omp => {
            if let Some(identity) = omp_terminal_identity(root, pid, launch, start) {
                return Some(identity);
            }
        }
        #[cfg(any(target_os = "linux", test))]
        ProcessView::Proc(root) if provider == Provider::Antigravity => {
            // Its open databases name no conversation, so without a held
            // lock the command line decides.
            return antigravity_presence_identity(root, &session_root);
        }
        _ => {}
    }
    if provider == Provider::Claude
        && let Some(identity) = claude_process_identity(&session_root, pid, launch, start)
    {
        return Some(identity);
    }
    // The kernel reports open files by their resolved path, and a session root
    // is often a symbolic link, such as a dotfiles checkout linked into HOME.
    let expected = session_root.join(provider.session_directory());
    let expected = fs::canonicalize(&expected).unwrap_or(expected);
    match process {
        #[cfg(any(target_os = "linux", test))]
        ProcessView::Proc(root) => linux_session_file(root, provider, &expected),
        #[cfg(target_os = "macos")]
        &ProcessView::Darwin(pid) => darwin_session_file(pid, provider, &expected),
    }
}

#[cfg(all(feature = "host", test))]
fn runtime_identity(
    root: &Path,
    pid: i32,
    launch: &LaunchRecipe,
    start: u64,
) -> Option<SessionIdentity> {
    process_runtime_identity(&ProcessView::Proc(root.to_owned()), pid, launch, start)
}

#[cfg(all(feature = "host", target_os = "macos"))]
fn darwin_session_file(pid: u32, provider: Provider, expected: &Path) -> Option<SessionIdentity> {
    // OMP's Linux controlling-terminal marker has no equivalent here. A
    // resume argument may refer to an earlier session, so a missing writable
    // transcript allows recognition but never confirms that argument.
    let Ok(files) = crate::process::inspect::observed_open_files(pid, 256) else {
        return Some(SessionIdentity::Ambiguous);
    };
    let mut identity = None;
    for file in files
        .into_iter()
        .filter(|file| file.writable && file.regular)
    {
        if !file.path.is_absolute() {
            return Some(SessionIdentity::Ambiguous);
        }
        if file.path.starts_with(expected)
            && let Some(id) = provider.session_file_id(&file.path)
        {
            use std::os::unix::fs::MetadataExt;
            if !fs::metadata(&file.path)
                .is_ok_and(|metadata| metadata.dev() == file.device && metadata.ino() == file.inode)
                || identity.as_ref().is_some_and(|previous| previous != &id)
            {
                return Some(SessionIdentity::Ambiguous);
            }
            identity = Some(id);
        }
    }
    Some(identity.map_or(SessionIdentity::Ambiguous, SessionIdentity::Exact))
}

#[cfg(all(feature = "host", any(target_os = "linux", test)))]
fn linux_session_file(root: &Path, provider: Provider, expected: &Path) -> Option<SessionIdentity> {
    let entries = match fs::read_dir(root.join("fd")) {
        Ok(entries) => entries,
        Err(_) => return Some(SessionIdentity::Ambiguous),
    };
    let mut identity = None;
    for (index, entry) in entries.enumerate() {
        if index == 256 {
            return Some(SessionIdentity::Ambiguous);
        }
        let Ok(entry) = entry else {
            return Some(SessionIdentity::Ambiguous);
        };
        let Ok(path) = fs::read_link(entry.path()) else {
            return Some(SessionIdentity::Ambiguous);
        };
        if !path.starts_with(expected) {
            continue;
        }
        let Some(info) = bounded_read(root.join("fdinfo").join(entry.file_name()), 4096) else {
            return Some(SessionIdentity::Ambiguous);
        };
        let Some(flags) = std::str::from_utf8(&info).ok().and_then(|info| {
            info.lines()
                .find_map(|line| line.strip_prefix("flags:"))
                .and_then(|flags| u32::from_str_radix(flags.trim(), 8).ok())
        }) else {
            return Some(SessionIdentity::Ambiguous);
        };
        if flags & libc::O_ACCMODE as u32 == libc::O_RDONLY as u32 {
            continue;
        }
        if let Some(id) = provider.session_file_id(&path) {
            if identity.as_ref().is_some_and(|previous| previous != &id) {
                return Some(SessionIdentity::Ambiguous);
            }
            identity = Some(id);
        }
    }
    identity.map(SessionIdentity::Exact)
}

/// The conversation a live Antigravity CLI is in, by the lock it holds on it.
///
/// `agy` keeps every conversation it has opened in this run as an open
/// database: those its startup listing loaded, and each subagent's, of which
/// an orchestrating agent can have hundreds. None of them names the one the
/// terminal shows. It takes an exclusive lock on `presence/<id>.lock` for the
/// conversation it is in, from its first message or `/clear` until it moves to
/// another, and a subagent's conversation never takes one; its argv keeps
/// naming the conversation it started in, or none. One held lock is that
/// conversation; more than one says nothing. A process holding none, as one
/// that has not yet had a message, leaves its argv to say.
#[cfg(all(feature = "host", any(target_os = "linux", test)))]
fn antigravity_presence_identity(root: &Path, cli_home: &Path) -> Option<SessionIdentity> {
    match antigravity_presence(root, cli_home) {
        Ok(id) => id.map(SessionIdentity::Exact),
        Err(_) => Some(SessionIdentity::Ambiguous),
    }
}

/// Why what an Antigravity CLI holds names no single conversation.
#[cfg(all(feature = "host", any(target_os = "linux", test)))]
#[derive(Debug, PartialEq, Eq)]
enum PresenceRefusal {
    /// Its descriptors could not all be read.
    Unreadable,
    /// It holds locks on more than one conversation, or on one it never saved.
    Unsettled,
}

/// Far more descriptors than any CLI keeps; past it the scan stops.
#[cfg(all(feature = "host", any(target_os = "linux", test)))]
const MAX_ANTIGRAVITY_DESCRIPTORS: usize = 1 << 16;

/// The held lock, read in one pass over every descriptor that reads `fdinfo`
/// only for the lock files.
#[cfg(all(feature = "host", any(target_os = "linux", test)))]
fn antigravity_presence(root: &Path, cli_home: &Path) -> Result<Option<String>, PresenceRefusal> {
    // The kernel reports open files by their resolved path, and the CLI's
    // directory is often linked from a dotfiles checkout.
    let canonical = |directory: &str| {
        let path = cli_home.join(directory);
        fs::canonicalize(&path).unwrap_or(path)
    };
    let presence = canonical("presence");
    // Descriptors that cannot be listed hide whatever lock they hold.
    let entries = fs::read_dir(root.join("fd")).map_err(|_| PresenceRefusal::Unreadable)?;
    let mut identity: Option<String> = None;
    for (index, entry) in entries.enumerate() {
        if index == MAX_ANTIGRAVITY_DESCRIPTORS {
            return Err(PresenceRefusal::Unreadable);
        }
        let entry = entry.map_err(|_| PresenceRefusal::Unreadable)?;
        // A descriptor closed while the directory is read held nothing.
        let Ok(path) = fs::read_link(entry.path()) else {
            continue;
        };
        if path.parent() != Some(presence.as_path()) {
            continue;
        }
        let Some(id) = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_suffix(".lock"))
            .filter(|id| exact_id(id))
        else {
            continue;
        };
        // Only a held lock marks the conversation; the file outlives it.
        let info = bounded_read(root.join("fdinfo").join(entry.file_name()), 4096)
            .ok_or(PresenceRefusal::Unreadable)?;
        if !std::str::from_utf8(&info)
            .is_ok_and(|info| info.lines().any(|line| line.starts_with("lock:")))
        {
            continue;
        }
        if identity.as_deref().is_some_and(|previous| previous != id) {
            return Err(PresenceRefusal::Unsettled);
        }
        identity = Some(id.to_owned());
    }
    let Some(id) = identity else {
        return Ok(None);
    };
    if canonical("conversations")
        .join(format!("{id}.db"))
        .is_file()
    {
        Ok(Some(id))
    } else {
        Err(PresenceRefusal::Unsettled)
    }
}

/// The conversation the live Antigravity CLI `process` is in, when it holds
/// one, or why what it holds names no single one.
#[cfg(feature = "host")]
pub fn antigravity_live_conversation(
    process: &AgentProcess,
) -> Result<Option<String>, &'static str> {
    #[cfg(target_os = "linux")]
    return antigravity_conversation_at(Path::new("/proc"), process);
    #[cfg(not(target_os = "linux"))]
    {
        let _ = process;
        Ok(None)
    }
}

#[cfg(all(feature = "host", any(target_os = "linux", test)))]
fn antigravity_conversation_at(
    proc_root: &Path,
    process: &AgentProcess,
) -> Result<Option<String>, &'static str> {
    // A pid reused since it was observed settles on the next look.
    const CHANGED: &str =
        "The terminal's Antigravity process changed while it was read. Retry in a moment.";
    const UNREADABLE: &str = "Cagents couldn't read which conversation this Antigravity \
         terminal is in. Retry in a moment.";
    // Held locks that name no single conversation stay that way until the CLI
    // is restarted on one.
    const UNSETTLED: &str = "Cagents can't tell which conversation this Antigravity terminal \
         is in. Once agy is idle, quit it, reopen the conversation you want with \
         `agy --conversation ID`, then switch again.";
    let root = proc_root.join(process.pid.to_string());
    let Some(cli_home) = Provider::Antigravity.session_root(&process.launch) else {
        return Ok(None);
    };
    let presence = antigravity_presence(&root, &cli_home);
    // What a reused pid holds is another process's.
    if ProcessView::Proc(root).identity().map(|(_, start)| start) != Some(process.start) {
        return Err(CHANGED);
    }
    presence.map_err(|refusal| match refusal {
        PresenceRefusal::Unreadable => UNREADABLE,
        PresenceRefusal::Unsettled => UNSETTLED,
    })
}

#[cfg(feature = "host")]
fn claude_process_record(session_root: &Path, pid: i32) -> std::path::PathBuf {
    session_root.join("sessions").join(format!("{pid}.json"))
}

/// The conversation Claude Code says process `pid` holds.
///
/// Claude does not keep its transcript open between writes, so the open-file
/// scan cannot find it. It instead publishes each interactive process's live
/// conversation in `sessions/<pid>.json`, which follows `/resume` and `/clear`
/// where the process's argv does not. The record counts only for the process
/// that wrote it, told apart from a later one with the same pid by its start
/// time. Once it does, it outranks the argv: a conversation with no transcript
/// yet, or one a parked background job now owns, cannot be resumed here.
#[cfg(feature = "host")]
fn claude_process_identity(
    session_root: &Path,
    pid: i32,
    launch: &LaunchRecipe,
    start: u64,
) -> Option<SessionIdentity> {
    let record = read_claude_process_record(session_root, pid, start)?;
    Some(record.identity(session_root, launch))
}

#[cfg(feature = "host")]
struct ClaudeProcessRecord {
    id: Option<String>,
    interactive: bool,
}

#[cfg(feature = "host")]
impl ClaudeProcessRecord {
    fn identity(self, session_root: &Path, launch: &LaunchRecipe) -> SessionIdentity {
        let session = (|| {
            if !self.interactive {
                return None;
            }
            let id = self.id?;
            let cwd = fs::canonicalize(&launch.working_directory).ok()?;
            crate::agent::claude_transcript(session_root, &cwd, &id)
                .ok()
                .filter(|transcript| transcript.is_file())
                .map(|_| SessionIdentity::Exact(id))
        })();
        session.unwrap_or(SessionIdentity::Ambiguous)
    }
}

#[cfg(feature = "host")]
fn read_claude_process_record(
    session_root: &Path,
    pid: i32,
    start: u64,
) -> Option<ClaudeProcessRecord> {
    if !session_root.is_absolute() {
        return None;
    }
    let record = bounded_read(claude_process_record(session_root, pid), MAX_HINT_BYTES)?;
    let record: serde_json::Value = serde_json::from_slice(&record).ok()?;
    let started = record["procStart"]
        .as_str()
        .and_then(|start| start.parse().ok());
    if record["pid"].as_i64() != Some(i64::from(pid)) || started != Some(start) {
        return None;
    }
    Some(ClaudeProcessRecord {
        id: record["sessionId"]
            .as_str()
            .filter(|id| exact_id(id))
            .map(str::to_owned),
        interactive: record["kind"] == "interactive" && record["parkedJobId"].is_null(),
    })
}

#[cfg(all(feature = "host", any(target_os = "linux", test)))]
fn omp_terminal_identity(
    root: &Path,
    pid: i32,
    launch: &LaunchRecipe,
    start: u64,
) -> Option<SessionIdentity> {
    let provider = Provider::Omp;
    let session_root = provider.session_root(launch)?;
    // OMP publishes the exact active session by controlling terminal, including
    // fresh launches whose argv has no --resume. Never enumerate saved sessions.
    let tty = fs::read_link(root.join("fd/0")).ok()?;
    let tty = tty.strip_prefix("/dev/pts").ok()?.file_name()?.to_str()?;
    let marker = provider
        .session_state_root(launch)?
        .join("terminal-sessions")
        .join(format!("pts-{tty}"));
    let modified = fs::metadata(&marker).ok()?.modified().ok()?;
    if modified < crate::process::clock::started_at(u32::try_from(pid).ok()?, start)? {
        return None;
    }
    let identity = (|| {
        let bytes = bounded_read(&marker, MAX_HINT_BYTES)?;
        let text = std::str::from_utf8(&bytes).ok()?;
        let mut lines = text.lines();
        if Path::new(lines.next()?) != launch.working_directory {
            return None;
        }
        let session = Path::new(lines.next()?);
        let session_directory = crate::agent::omp_explicit_session_directory(launch)
            .unwrap_or_else(|| session_root.join("sessions"));
        // Whether OMP records the directory as named or resolved is its own
        // choice, so a linked session root is accepted either way.
        let resolved = fs::canonicalize(&session_directory).ok();
        (session.starts_with(&session_directory)
            || resolved.is_some_and(|resolved| session.starts_with(resolved)))
        .then_some(())?;
        if session
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir))
        {
            return None;
        }
        let id = provider.session_file_id(session)?;
        match fs::metadata(session) {
            Ok(metadata) if metadata.is_file() && metadata.len() > 0 => {
                Some(SessionIdentity::Exact(id))
            }
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    && lines.next() == Some("fresh")
                    && lines.next().is_none() =>
            {
                Some(SessionIdentity::Fresh(session.to_owned()))
            }
            _ => None,
        }
    })();
    // A current but unusable marker must block stale resume argv and open files.
    Some(identity.unwrap_or(SessionIdentity::Ambiguous))
}

/// Absence of a saved file alone is never evidence of a fresh conversation.
/// Only the exact, current controlling-terminal marker can authorize this path.
#[cfg(all(feature = "host", target_os = "linux"))]
pub fn fresh_omp_session(process: &AgentProcess) -> Option<std::path::PathBuf> {
    if process.provider != Provider::Omp {
        return None;
    }
    let root = std::path::PathBuf::from(format!("/proc/{}", process.pid));
    if process_identity(&bounded_read(root.join("stat"), 4096)?)?.1 != process.start {
        return None;
    }
    match omp_terminal_identity(&root, process.pid, &process.recovery, process.start)? {
        SessionIdentity::Fresh(path) => Some(path),
        _ => None,
    }
}

/// Darwin exposes no matching Linux OMP controlling-terminal receipt.
#[cfg(all(feature = "host", target_os = "macos"))]
pub fn fresh_omp_session(_process: &AgentProcess) -> Option<std::path::PathBuf> {
    None
}

#[cfg(any(feature = "host", feature = "ui"))]
fn observation_environment_key(name: &str) -> bool {
    matches!(
        name,
        "HOME"
            | "PATH"
            | "CODEX_HOME"
            | "CLAUDE_CONFIG_DIR"
            | "PI_CODING_AGENT_DIR"
            | "OMP_PROFILE"
            | "PI_PROFILE"
            | "PI_CONFIG_DIR"
            | "XDG_CONFIG_HOME"
            | "XDG_DATA_HOME"
            | "XDG_STATE_HOME"
            | "XDG_CACHE_HOME"
    )
}

#[cfg(any(feature = "host", feature = "ui"))]
pub(crate) fn native_runtime_environment_key(name: &str) -> bool {
    observation_environment_key(name)
        || crate::instance::GRAPHICAL_SESSION_VARIABLES.contains(&name)
        || matches!(
            name,
            "LANG"
                | "LANGUAGE"
                | "USER"
                | "LOGNAME"
                | "SHELL"
                | "TMPDIR"
                | "TMP"
                | "TEMP"
                | "LC_ALL"
                | "LC_CTYPE"
                | "LC_MESSAGES"
                | "LC_COLLATE"
                | "LC_MONETARY"
                | "LC_NUMERIC"
                | "LC_TIME"
                | "LC_PAPER"
                | "LC_NAME"
                | "LC_ADDRESS"
                | "LC_TELEPHONE"
                | "LC_MEASUREMENT"
                | "LC_IDENTIFICATION"
                | "XDG_CONFIG_HOME"
                | "XDG_RUNTIME_DIR"
                | "BUN_INSTALL"
                | "SSL_CERT_FILE"
                | "SSL_CERT_DIR"
                | "NODE_EXTRA_CA_CERTS"
                | "LD_LIBRARY_PATH"
                | "DBUS_SESSION_BUS_ADDRESS"
                | "SSH_AGENT_PID"
        )
}

#[cfg(any(feature = "host", feature = "ui"))]
fn provider_setting_environment_key(provider: Provider, name: &str) -> bool {
    let starts_with = |prefix: &str| {
        name.get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
    };
    // CLI-specific tuning from a different agent is not this provider's policy.
    // Shared model backends (ANTHROPIC, OPENAI, AWS, ...) remain relevant to OMP.
    if [
        ("CLAUDE_", Provider::Claude),
        ("CODEX_", Provider::Codex),
        ("OMP_", Provider::Omp),
        ("PI_", Provider::Omp),
    ]
    .iter()
    .any(|(prefix, owner)| *owner != provider && starts_with(prefix))
    {
        return false;
    }
    const PREFIXES: &[&str] = &[
        "ANTHROPIC",
        "CLAUDE",
        "CODEX",
        "OMP_",
        "PI_",
        "OPENAI",
        "AZURE",
        "AWS_",
        "GOOGLE_",
        "GCLOUD",
        "GEMINI",
        "VERTEX",
        "BEDROCK",
        "FOUNDRY",
        "COPILOT",
        "GROQ",
        "CEREBRAS",
        "XAI_",
        "OPENROUTER",
        "KILO_",
        "MISTRAL",
        "ZAI_",
        "UMANS",
        "MINIMAX",
        "OPENCODE",
        "CURSOR_",
        "CLINE",
        "COMMAND_CODE",
        "AI_GATEWAY",
        "WAFER",
        "YOLO_",
        "NODE_",
        "BUN_",
        "SSL_",
        "CURL_",
        "GIT_CONFIG",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "NO_PROXY",
    ];
    let prefixes: &[&str] = match provider {
        Provider::Omp => PREFIXES,
        Provider::Claude => &[
            "ANTHROPIC",
            "CLAUDE",
            "AWS_",
            "GOOGLE_",
            "GCLOUD",
            "VERTEX",
            "BEDROCK",
            "FOUNDRY",
            "AZURE",
        ],
        Provider::Codex => &["CODEX", "OPENAI"],
        Provider::Antigravity => &["ANTIGRAVITY", "GEMINI", "GOOGLE_", "GCLOUD"],
        Provider::Muse => &["MUSE"],
    };
    if prefixes.iter().any(|prefix| starts_with(prefix)) {
        return true;
    }
    if [
        "NODE_",
        "BUN_",
        "SSL_",
        "CURL_",
        "GIT_CONFIG",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "NO_PROXY",
        "LD_PRELOAD",
    ]
    .iter()
    .any(|prefix| starts_with(prefix))
    {
        return true;
    }
    // An arbitrary credential-shaped name is not proof that this provider uses
    // it. Never copy unrelated application secrets into a newly launched agent.
    false
}

#[cfg(any(feature = "host", feature = "ui"))]
fn credential_environment_key(name: &str) -> bool {
    [
        "SECRET",
        "PASSWORD",
        "API_KEY",
        "PRIVATE_KEY",
        "CREDENTIAL",
        "AUTHENTICATION",
        "AUTHORIZATION",
    ]
    .iter()
    .any(|part| {
        name.as_bytes()
            .windows(part.len())
            .any(|window| window.eq_ignore_ascii_case(part.as_bytes()))
    }) || name
        .split('_')
        .any(|part| part.eq_ignore_ascii_case("AUTH") || part.eq_ignore_ascii_case("TOKEN"))
}

#[cfg(any(feature = "host", feature = "ui"))]
fn indirect_environment_key(name: &str) -> bool {
    // Git's opaque config payloads may contain extraHeader credentials, helpers,
    // or URL rewrites. Classify the namespace, never the payload's spelling.
    name.get(..10)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("GIT_CONFIG"))
}

#[cfg(feature = "host")]
fn sensitive_environment_key(name: &str) -> bool {
    credential_environment_key(name)
        || indirect_environment_key(name)
        || [
            "BASE_URL",
            "ENDPOINT",
            "PERMISSION",
            "APPROVAL",
            "SANDBOX",
            "BYPASS",
            "AUTO_APPROVE",
            "YOLO",
        ]
        .iter()
        .any(|part| {
            name.as_bytes()
                .windows(part.len())
                .any(|window| window.eq_ignore_ascii_case(part.as_bytes()))
        })
}

#[cfg(any(feature = "host", feature = "ui"))]
fn persistable_environment_entry(name: &str, value: &str) -> bool {
    if credential_environment_key(name) || indirect_environment_key(name) {
        return false;
    }
    // A proxy/base URL can contain credentials even when its variable name does
    // not. Keep those values only in the host's ephemeral execution environment.
    !url::Url::parse(value).is_ok_and(|url| {
        !url.username().is_empty() || url.password().is_some() || url.query().is_some()
    })
}

/// A fresh native process uses the selected provider's configuration, never the
/// launching harness's tool bridge, artifact scope, or terminal/session identity.
#[cfg(any(feature = "host", feature = "ui"))]
pub fn fresh_environment_key(
    provider: Provider,
    name: &str,
    value: &str,
    persistable: bool,
) -> bool {
    if crate::agent::is_session_variable(name)
        || ["CAGENTS_", "ORCA_"]
            .iter()
            .any(|prefix| name.starts_with(prefix))
    {
        return false;
    }
    if !native_runtime_environment_key(name) && !provider_setting_environment_key(provider, name) {
        return false;
    }
    // The login's display, desktop and agent are the process's, never the
    // saved conversation's: a resumed one takes the login current then, and
    // a saved value would outlive its socket and keep a terminal from
    // following the user manager.
    !persistable
        || (!crate::instance::GRAPHICAL_SESSION_VARIABLES.contains(&name)
            && persistable_environment_entry(name, value))
}

#[cfg(any(feature = "host", feature = "ui"))]
pub fn fresh_native_environment(
    provider: Provider,
    persistable: bool,
) -> std::collections::BTreeMap<String, String> {
    let mut environment = if crate::device::is_remote() {
        crate::device::environment(provider, persistable)
    } else {
        std::env::vars()
            .filter(|(name, value)| fresh_environment_key(provider, name, value, persistable))
            .collect()
    };
    normalize_temporary_environment(&mut environment);
    environment
}

#[cfg(any(feature = "host", feature = "ui"))]
fn normalize_temporary_environment(environment: &mut std::collections::BTreeMap<String, String>) {
    use crate::daemon::codex_temp::{TEMP_ENV_KEYS, managed_base};

    // The captured environment must outlive the Codex process that owns its
    // private directory. The chosen base remains valid even after cleanup.
    for name in TEMP_ENV_KEYS {
        if let Some(value) = environment.get_mut(name)
            && let Some(base) = managed_base(Path::new(value)).and_then(Path::to_str)
        {
            *value = base.to_owned();
        }
    }
}

#[cfg(feature = "host")]
fn return_environment_key(provider: Provider, name: &str) -> bool {
    if [
        "HOME",
        "PATH",
        "NODE_OPTIONS",
        "NODE_EXTRA_CA_CERTS",
        "NODE_TLS_REJECT_UNAUTHORIZED",
        "SSL_CERT_FILE",
        "SSL_CERT_DIR",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "NO_PROXY",
        "LD_PRELOAD",
        "LD_LIBRARY_PATH",
    ]
    .iter()
    .any(|key| name.eq_ignore_ascii_case(key))
    {
        return true;
    }
    let prefixes: &[&str] = match provider {
        Provider::Claude => &[
            "ANTHROPIC",
            "CLAUDE",
            "AWS_",
            "GOOGLE_",
            "GCLOUD",
            "FOUNDRY",
            "AZURE",
        ],
        Provider::Codex => &["CODEX", "OPENAI"],
        Provider::Antigravity => &["ANTIGRAVITY", "GEMINI", "GOOGLE_", "GCLOUD"],
        Provider::Muse => &["MUSE"],
        Provider::Omp => {
            return (provider_setting_environment_key(provider, name)
                && !native_runtime_environment_key(name))
                || matches!(
                    name,
                    "OMP_PROFILE"
                        | "PI_PROFILE"
                        | "PI_CONFIG_DIR"
                        | "PI_CODING_AGENT_DIR"
                        | "XDG_CONFIG_HOME"
                        | "XDG_DATA_HOME"
                        | "XDG_STATE_HOME"
                        | "XDG_CACHE_HOME"
                );
        }
    };
    prefixes.iter().any(|prefix| {
        name.get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
    })
}

#[cfg(feature = "host")]
fn check_return_environment_variable(
    provider: Provider,
    environment: &std::collections::BTreeMap<String, String>,
    name: &str,
    inherited: &str,
) -> Result<(), String> {
    if return_environment_key(provider, name)
        && !environment.contains_key(name)
        && (!inherited.is_empty() || name == "PATH")
    {
        return Err(format!(
            "The source leaves {name} unset, but the daemon configures it. A later return to the CLI could change accounts or execution settings. Align the source and daemon configuration before converting; the source has not been stopped."
        ));
    }
    Ok(())
}

/// Construct exact native execution configuration without restoring stale launch
/// values. New credential/account settings require explicit authority before the
/// source may be stopped; persistence is filtered separately for every source.
#[cfg(feature = "host")]
fn preserved_native_environment(
    bytes: &[u8],
    provider: Provider,
    explicit: &std::collections::BTreeMap<String, String>,
) -> Result<std::collections::BTreeMap<String, String>, String> {
    use std::{borrow::Cow, ffi::OsStr, os::unix::ffi::OsStrExt};

    let report_plugin = bytes.split(|byte| *byte == 0).find_map(|entry| {
        entry
            .strip_prefix(crate::agent::claude::REPORT_PLUGIN_ENV.as_bytes())?
            .strip_prefix(b"=")
            .map(OsStr::from_bytes)
    });
    let mut environment = std::collections::BTreeMap::new();
    for entry in bytes
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
    {
        let index = entry
            .iter()
            .position(|byte| *byte == b'=')
            .ok_or("The source environment contains an invalid entry")?;
        let name = std::str::from_utf8(&entry[..index])
            .map_err(|_| "The source environment contains an unsupported variable name")?;
        let value = std::str::from_utf8(&entry[index + 1..])
            .map_err(|_| "The source environment contains a non-UTF-8 value")?;
        // The commit credit is not the source's configuration: the chat's
        // start registers it again from the setting.
        let value = if name == crate::agent::coauthor::ENVIRONMENT {
            match crate::agent::coauthor::without_hook(value) {
                Some(value) => value,
                None => continue,
            }
        } else if name == crate::agent::claude::PLUGIN_DIRS_ENV
            && let Some(plugin) = report_plugin
        {
            match crate::agent::claude::without_report_plugin(OsStr::new(value), plugin) {
                Some(Cow::Borrowed(_)) => Cow::Borrowed(value),
                Some(Cow::Owned(original)) => Cow::Owned(
                    original
                        .into_string()
                        .map_err(|_| "The source plugin directory list is not UTF-8")?,
                ),
                None => continue,
            }
        } else {
            value.into()
        };
        let value = value.as_ref();
        if environment
            .get(name)
            .is_some_and(|previous| previous != value)
        {
            return Err("The source environment contains conflicting duplicate variables".into());
        }
        if name == crate::agent_execution::AUTHORITY_ENV || crate::agent::is_session_variable(name)
        {
            // Each replacement receives its capability from the daemon.
            // Provider session variables also belong to the old process.
            continue;
        }
        if native_runtime_environment_key(name) {
            environment.insert(name.to_owned(), value.to_owned());
        } else if let Some(original) = explicit.get(name).and_then(|original| {
            // A chat handed to this terminal launched it with the credit too.
            if name == crate::agent::coauthor::ENVIRONMENT {
                crate::agent::coauthor::without_hook(original).map(|rest| rest.into_owned())
            } else {
                Some(original.clone())
            }
        }) {
            if original != value {
                return Err(format!(
                    "Source environment variable {name} changed after its explicit launch. Update the explicit launch configuration before converting; the source has not been stopped."
                ));
            }
            environment.insert(name.to_owned(), original);
        } else if provider_setting_environment_key(provider, name) {
            if sensitive_environment_key(name)
                || matches!(name, "NODE_OPTIONS" | "BUN_OPTIONS" | "LD_PRELOAD")
            {
                return Err(format!(
                    "The source uses credential, account, or permission setting {name}, which requires explicit launch configuration before native handoff; the source has not been stopped."
                ));
            }
            // Ordinary provider configuration can retain its exact execution
            // value; this does not authorize persisting any embedded credentials.
            environment.insert(name.to_owned(), value.to_owned());
        }
    }
    normalize_temporary_environment(&mut environment);
    // Absent explicit variables stay absent; never restore stale launch values.
    Ok(environment)
}

/// Validate transient host authority against the actual process, then split
/// execution from durable recovery. A returned PTY may reuse its selected
/// credentials, but observing that PTY must never promote them into a recipe.
#[cfg(feature = "host")]
fn native_environment_parts(
    bytes: &[u8],
    provider: Provider,
    explicit: &std::collections::BTreeMap<String, String>,
    transient: Option<&std::collections::BTreeMap<String, String>>,
) -> Result<
    (
        std::collections::BTreeMap<String, String>,
        std::collections::BTreeMap<String, String>,
    ),
    String,
> {
    let authority;
    let selected = if let Some(transient) = transient {
        authority = transient
            .iter()
            .chain(explicit)
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect();
        &authority
    } else {
        explicit
    };
    let execution = preserved_native_environment(bytes, provider, selected)?;
    // What a recipe keeps: what its launch named, and otherwise only what a
    // fresh conversation would save, never the login's session.
    let durable = execution
        .iter()
        .filter(|(name, value)| {
            (explicit.get(*name) == Some(*value) && persistable_environment_entry(name, value))
                || fresh_environment_key(provider, name, value, true)
        })
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    Ok((durable, execution))
}

#[cfg(feature = "host")]
fn check_environment_removals(bytes: &[u8], recipe: &LaunchRecipe) -> Result<(), String> {
    for name in crate::account::launch_credential_overrides(recipe) {
        if bytes.split(|byte| *byte == 0).any(|entry| {
            entry
                .strip_prefix(name.as_bytes())
                .is_some_and(|rest| rest.starts_with(b"="))
        }) {
            return Err(format!(
                "The source reintroduced {name}, which overrides its selected account. Remove that override or choose the system account before switching to chat; the source has not been stopped."
            ));
        }
    }
    Ok(())
}

#[cfg(feature = "host")]
pub fn native_environment(
    process: &AgentProcess,
    explicit: &std::collections::BTreeMap<String, String>,
    transient: Option<&std::collections::BTreeMap<String, String>>,
) -> Result<
    (
        std::collections::BTreeMap<String, String>,
        std::collections::BTreeMap<String, String>,
    ),
    String,
> {
    let view = ProcessView::native(process.pid);
    let before = view
        .identity()
        .filter(|(_, start)| *start == process.start)
        .ok_or("The source process changed before reading its execution environment")?;
    let bytes = view
        .environment()
        .ok_or("Cannot read the exact source execution environment; no source was stopped")?;
    check_environment_removals(&bytes, &process.recovery)?;
    let unset_environment = crate::account::launch_credential_overrides(&process.recovery);
    let (durable, environment) =
        native_environment_parts(&bytes, process.provider, explicit, transient)?;
    // A host-owned return clears daemon inheritance and carries its proven
    // transient context. Other sources keep the existing conservative fence.
    for (name, value) in std::env::vars_os() {
        let Some(name) = name.to_str() else {
            continue;
        };
        if transient.is_some()
            || unset_environment.contains(name)
            || !return_environment_key(process.provider, name)
        {
            continue;
        }
        let value = value
            .to_str()
            .ok_or("Daemon execution configuration is not UTF-8; no source was stopped")?;
        check_return_environment_variable(process.provider, &environment, name, value)?;
    }
    if view.identity() != Some(before) {
        return Err("The source process changed while reading its execution environment".into());
    }
    Ok((durable, environment))
}

#[cfg(feature = "host")]
struct ForegroundLaunch {
    /// Recovery view: the launcher's environment stays as a fallback for keys
    /// the observed process does not expose. `None` when unrequested.
    inherited: Option<LaunchRecipe>,
    /// Activity view: only the process's own allowlisted environment. `None`
    /// when unrequested, or when that environment could not be observed
    /// exactly - which must never be completed from the launcher's.
    exact: Option<LaunchRecipe>,
    recognized: Option<Provider>,
    native_agent: bool,
    forwarding_launcher: bool,
    runtime_environment: bool,
    start: u64,
    group: i32,
}

/// Read one process's argv, working directory and allowlisted environment
/// once, then build every requested view from it. The views differ only in
/// their environment, so resolving them from separate reads doubled the
/// largest read in a descent - `environ`, up to 128 KiB - for no new fact.
#[cfg(feature = "host")]
fn read_process_launch(
    view: &ProcessView,
    request: ForegroundRequest<'_>,
) -> Option<ForegroundLaunch> {
    let before = view.identity()?;
    let ProcessLaunch {
        arguments: bytes,
        directory: working_directory,
        environment: environ,
    } = view.launch()?;
    let bytes = bytes.strip_suffix(&[0]).unwrap_or(&bytes);
    let mut argv = bytes
        .split(|byte| *byte == 0)
        .map(|arg| std::str::from_utf8(arg).map(str::to_owned));
    let program = argv.next()?.ok()?;
    let arguments = argv.collect::<Result<Vec<_>, _>>().ok()?;
    // A recipe saved before parent sessions were withheld may still name one.
    let mut inherited = request.hint.map(|base| {
        let mut environment = base.environment.clone();
        environment.retain(|name, _| !crate::agent::is_session_variable(name));
        if view.is_darwin() && environ.is_some() {
            // Preserve the explicit account policy below, but the observed
            // environment must also own the absence of runtime settings.
            environment.retain(|name, _| !observation_environment_key(name));
        }
        environment
    });
    // Recovery retains its existing fallback. Activity requires the actual
    // allowlisted environment: missing keys must not inherit terminal
    // overrides, and an argv that long is not an agent invocation.
    let mut exact = (request.agent && environ.is_some()).then(std::collections::BTreeMap::new);
    let mut runtime_environment = !view.is_darwin() || environ.is_some();
    if let Some(bytes) = &environ {
        for entry in bytes.split(|byte| *byte == 0) {
            let Some(index) = entry.iter().position(|byte| *byte == b'=') else {
                continue;
            };
            let Ok(name) = std::str::from_utf8(&entry[..index]) else {
                continue;
            };
            if !observation_environment_key(name) {
                continue;
            }
            match std::str::from_utf8(&entry[index + 1..]) {
                Ok(value) => {
                    if let Some(environment) = &mut inherited {
                        environment.insert(name.into(), value.into());
                    }
                    if let Some(environment) = &mut exact {
                        environment.insert(name.into(), value.into());
                    }
                }
                // A key the process holds but we cannot decode is a gap in
                // exact evidence, not a value to fall back on.
                Err(_) => {
                    exact = None;
                    runtime_environment &= !view.is_darwin();
                }
            }
        }
    }
    // A terminal export cannot implicitly change its recorded account policy.
    // Native handoff checks that the actual process still respects this policy;
    // recovery keeps it even when /proc is temporarily unreadable.
    let unset_environment = request
        .hint
        .map(|base| base.unset_environment.clone())
        .unwrap_or_default();
    let mut raw = LaunchRecipe {
        unset_environment,
        program,
        arguments,
        working_directory,
        environment: Default::default(),
    };
    if let Some(environ) = &environ {
        crate::agent_execution::terminal_hook::launch::restore(&mut raw, environ);
        restore_claude_attribution(&mut raw, environ);
    }
    if launch_argv_bytes(&raw) > MAX_ARGV_BYTES {
        return None;
    }
    if raw.arguments.len() > 128 {
        exact = None;
    }
    let recognized = Provider::recognize_launch(&raw);
    let native_agent = Provider::from_program(&raw.program).is_some();
    let forwarding_launcher = Provider::is_interpreter(&raw.program)
        && recognized.is_some_and(Provider::forwards_to_native_child);
    let inherited = inherited.map(|environment| LaunchRecipe {
        environment,
        ..raw.clone()
    });
    let exact = exact.map(|environment| LaunchRecipe { environment, ..raw });
    (before == view.identity()?).then_some(ForegroundLaunch {
        inherited,
        exact,
        recognized,
        native_agent,
        forwarding_launcher,
        runtime_environment,
        start: before.1,
        group: before.0,
    })
}

/// Which halves of a foreground observation a descent must resolve. A half
/// that is not requested costs neither its per-node reads nor its observation.
#[cfg(feature = "host")]
#[derive(Clone, Copy)]
struct ForegroundRequest<'a> {
    /// Recovery authority, resolved against this launcher recipe's environment
    /// as the fallback for keys the observed process does not expose. `None`
    /// skips the recovery half entirely.
    hint: Option<&'a LaunchRecipe>,
    /// Exact, process-bound activity evidence.
    agent: bool,
    reports: &'a [reports::Report],
}

#[cfg(feature = "host")]
impl ForegroundRequest<'_> {
    fn process_only() -> Self {
        Self {
            hint: None,
            agent: true,
            reports: &[],
        }
    }
}

/// Outcome of one half of a descent. `Failed` is what the single-purpose
/// walkers returned as `Err(())`: inspection was incomplete or conflicting,
/// never "no agent", so a forwarding ancestor must not upgrade it to exact
/// evidence from stale argv. The halves fail independently, because a process
/// whose `environ` cannot be decoded defeats exact activity evidence while
/// recovery can still complete from the launcher's environment.
#[cfg(feature = "host")]
enum Half<T> {
    Missing,
    Found(T),
    Failed,
}

#[cfg(feature = "host")]
impl<T: PartialEq> Half<T> {
    fn failed(&self) -> bool {
        matches!(self, Self::Failed)
    }

    /// Fold in a child's outcome. Two children that disagree are a conflict,
    /// exactly as when each child's evidence was compared in turn, and a
    /// failure anywhere under this node stays a failure.
    fn merge(&mut self, child: Self) {
        *self = match (std::mem::replace(self, Self::Failed), child) {
            (Self::Failed, _) | (_, Self::Failed) => Self::Failed,
            (Self::Missing, other) => other,
            (found, Self::Missing) => found,
            (Self::Found(previous), Self::Found(next)) if previous == next => Self::Found(previous),
            (Self::Found(_), Self::Found(_)) => Self::Failed,
        };
    }

    fn resolve(self) -> Result<Option<T>, ()> {
        match self {
            Self::Missing => Ok(None),
            Self::Found(value) => Ok(Some(value)),
            Self::Failed => Err(()),
        }
    }
}

#[cfg(feature = "host")]
fn observed_half<T>(result: Result<Option<T>, ()>) -> Half<T> {
    match result {
        Ok(Some(value)) => Half::Found(value),
        Ok(None) => Half::Missing,
        Err(()) => Half::Failed,
    }
}

#[cfg(feature = "host")]
struct ForegroundEvidence {
    hint: Half<(Option<String>, Option<reports::ReportedSession>)>,
    agent: Half<AgentProcess>,
}

#[cfg(feature = "host")]
impl ForegroundEvidence {
    fn missing() -> Self {
        Self {
            hint: Half::Missing,
            agent: Half::Missing,
        }
    }

    fn failed() -> Self {
        Self {
            hint: Half::Failed,
            agent: Half::Failed,
        }
    }

    /// Nothing deeper in the subtree can change a requested half that already
    /// failed, so the descent stops instead of spending its node budget.
    fn settled(&self, request: ForegroundRequest<'_>) -> bool {
        (request.hint.is_none() || self.hint.failed()) && (!request.agent || self.agent.failed())
    }

    fn merge(&mut self, child: Self) {
        self.hint.merge(child.hint);
        self.agent.merge(child.agent);
    }
}

#[cfg(feature = "host")]
fn foreground_group(pid: libc::pid_t) -> Option<i32> {
    if pid <= 0 {
        return None;
    }
    let (group, _) = ProcessView::native(pid).identity()?;
    Some(group)
}

/// Both kinds of foreground evidence, resolved from a single descent.
#[cfg(feature = "host")]
#[derive(Debug, Default)]
pub struct ForegroundObservation {
    /// Recovery authority for the foreground conversation, if it has any.
    pub hint: Option<String>,
    /// Raw executable/script/account identity of the foreground agent.
    pub agent: Option<AgentProcess>,
    pub reported_session: Option<reports::ReportedSession>,
}

/// Follow the actual PTY foreground group's launcher children once, answering
/// both questions from the same walk.
///
/// Recovery authority and activity identity used to descend independently.
/// Every node stats, reads `cmdline`, resolves `cwd`, reads up to 128 KiB of
/// `environ` and lists its children, so the second descent doubled the cost of
/// an observation without being able to see anything the first could not.
#[cfg(feature = "host")]
pub fn foreground_observation(
    pid: libc::pid_t,
    base: &LaunchRecipe,
    reports: &[reports::Report],
) -> ForegroundObservation {
    let Some(group) = foreground_group(pid) else {
        return ForegroundObservation::default();
    };
    let evidence = walk_foreground(
        &ProcessView::native,
        pid,
        group,
        &mut 64,
        ForegroundRequest {
            hint: Some(base),
            agent: true,
            reports,
        },
    );
    let (hint, reported_session) = evidence.hint.resolve().ok().flatten().unwrap_or_default();
    ForegroundObservation {
        hint,
        agent: evidence.agent.resolve().ok().flatten(),
        reported_session,
    }
}

/// The environment that decides which permission mode an agent CLI runs in,
/// as [`crate::agent_execution::permission`] reads it from a launch.
#[cfg(feature = "host")]
const PERMISSION_ENVIRONMENT: [&str; 6] = [
    "HOME",
    "CLAUDE_CONFIG_DIR",
    "CLAUDE_CODE_PERMISSION_MODE",
    "CODEX_HOME",
    "OMP_APPROVAL_MODE",
    "XDG_CONFIG_HOME",
];

/// What a process runs, as [`observed_program`] reads it.
#[cfg(feature = "host")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ObservedProgram {
    /// An agent CLI, in any capacity, launched so: its command line, working
    /// directory and the environment that decides its permission mode, each
    /// variable it lacks named unset, so that nothing is filled in from the
    /// daemon's own environment.
    Agent(LaunchRecipe),
    /// Any other program.
    Other,
}

/// What the process `pid` started at `start` runs, or `None` when it could
/// not be read completely or is no longer the process that started then.
#[cfg(feature = "host")]
pub fn observed_program(pid: i32, start: u64) -> Option<ObservedProgram> {
    let view = ProcessView::native(pid);
    let current = || view.identity().is_some_and(|(_, started)| started == start);
    if !current() {
        return None;
    }
    let ProcessLaunch {
        arguments,
        directory,
        environment,
    } = view.launch()?;
    let arguments = arguments.strip_suffix(&[0]).unwrap_or(&arguments);
    let mut argv = arguments
        .split(|byte| *byte == 0)
        .map(|argument| std::str::from_utf8(argument).map(str::to_owned));
    let program = argv.next()?.ok()?;
    let mut launch = LaunchRecipe {
        program,
        arguments: argv.collect::<Result<_, _>>().ok()?,
        working_directory: directory,
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    if Provider::launched(&launch).is_none() {
        return current().then_some(ObservedProgram::Other);
    }
    let environment = environment?;
    for entry in environment.split(|byte| *byte == 0) {
        let Some(index) = entry.iter().position(|byte| *byte == b'=') else {
            continue;
        };
        let Some(name) = PERMISSION_ENVIRONMENT
            .into_iter()
            .find(|name| name.as_bytes() == &entry[..index])
        else {
            continue;
        };
        let value = std::str::from_utf8(&entry[index + 1..]).ok()?;
        launch.environment.insert(name.into(), value.into());
    }
    for name in PERMISSION_ENVIRONMENT {
        if !launch.environment.contains_key(name) {
            launch.unset_environment.insert(name.into());
        }
    }
    crate::agent_execution::terminal_hook::launch::restore(&mut launch, &environment);
    current().then_some(ObservedProgram::Agent(launch))
}

/// Observe raw executable/script/account identity through the same bounded
/// foreground walker as recovery, without resolving conversation authority.
#[cfg(feature = "host")]
pub fn foreground_agent(pid: libc::pid_t) -> Option<AgentProcess> {
    #[cfg(any(test, feature = "test-support"))]
    FOREGROUND_AGENT_OBSERVATIONS.with(|count| count.set(count.get() + 1));
    let group = foreground_group(pid)?;
    walk_foreground(
        &ProcessView::native,
        pid,
        group,
        &mut 64,
        ForegroundRequest::process_only(),
    )
    .agent
    .resolve()
    .ok()
    .flatten()
}

#[cfg(all(any(test, feature = "test-support"), feature = "host"))]
thread_local! {
    /// Owner-thread discovery count for the unchanged-observation regression.
    pub static FOREGROUND_AGENT_OBSERVATIONS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(all(test, feature = "host"))]
fn inspect_agent_process(
    proc_root: &Path,
    pid: i32,
    group: i32,
    remaining: &mut usize,
) -> Result<Option<AgentProcess>, ()> {
    walk_foreground(
        &|pid| ProcessView::Proc(proc_root.join(pid.to_string())),
        pid,
        group,
        remaining,
        ForegroundRequest::process_only(),
    )
    .agent
    .resolve()
}

/// The recovery half of the shared descent, for tests that pin its exact
/// conflict and incompleteness semantics against a planted `/proc` tree.
#[cfg(all(test, feature = "host"))]
fn inspect_process(
    proc_root: &Path,
    pid: i32,
    group: i32,
    base: &LaunchRecipe,
    remaining: &mut usize,
) -> Result<Option<String>, ()> {
    walk_foreground(
        &|pid| ProcessView::Proc(proc_root.join(pid.to_string())),
        pid,
        group,
        remaining,
        ForegroundRequest {
            hint: Some(base),
            agent: true,
            reports: &[],
        },
    )
    .hint
    .resolve()
    .map(|result| result.and_then(|(hint, _)| hint))
}

#[cfg(feature = "host")]
fn agent_observation(
    view: &ProcessView,
    pid: i32,
    mut launch: LaunchRecipe,
    start: u64,
) -> Result<Option<AgentProcess>, ()> {
    let provider = Provider::recognize_launch(&launch).ok_or(())?;
    let recovery = Provider::normalize_launch(launch.clone()).ok_or(())?;
    // Recognition uses argv, execution uses the actual installation. Native
    // Claude installations can have a version-only exe basename.
    launch.program = view
        .executable(start)
        .ok_or(())?
        .to_str()
        .ok_or(())?
        .to_owned();
    Ok(Some(AgentProcess {
        pid,
        start,
        provider,
        launch,
        recovery,
    }))
}

#[cfg(feature = "host")]
fn walk_foreground(
    view_process: &impl Fn(i32) -> ProcessView,
    pid: i32,
    group: i32,
    remaining: &mut usize,
    request: ForegroundRequest<'_>,
) -> ForegroundEvidence {
    let Some(left) = remaining.checked_sub(1) else {
        return ForegroundEvidence::failed();
    };
    *remaining = left;
    let view = view_process(pid);
    let Some(launch) = read_process_launch(&view, request) else {
        return ForegroundEvidence::failed();
    };
    let mut evidence = ForegroundEvidence::missing();
    if request.agent && launch.exact.is_none() && !view.is_darwin() {
        // Activity evidence is exact or it is nothing: an environment we
        // cannot read exactly is a gap in this subtree, never an absence.
        evidence.agent = Half::Failed;
    }
    if launch.group != group {
        return evidence;
    }
    // System launchers on Darwin may expose argv without their environment.
    // Inspect their children before requiring exact provider settings.
    if !view.is_darwin() && launch.inherited.is_none() && launch.exact.is_none() {
        return ForegroundEvidence::failed();
    }
    if launch.native_agent && launch.recognized.is_none() {
        return evidence;
    }
    // Claude and OMP run directly inside their JS interpreters and own their
    // tool children just like native agents. Only Codex's recognized JS
    // launcher forwards ownership to a native child.
    if launch.forwarding_launcher || launch.recognized.is_none() {
        let Some(children) = view.children(pid) else {
            return ForegroundEvidence::failed();
        };
        for child in children {
            evidence.merge(walk_foreground(
                view_process,
                child,
                group,
                remaining,
                request,
            ));
            if evidence.settled(request) {
                return evidence;
            }
        }
    }
    if launch.recognized.is_none() {
        return evidence;
    }
    // A half a child already answered is never re-observed here: the deepest
    // owner of the conversation still wins, exactly as before.
    let observe_hint = request.hint.is_some() && matches!(evidence.hint, Half::Missing);
    let observe_agent = request.agent && matches!(evidence.agent, Half::Missing);
    if !observe_hint && !observe_agent {
        return evidence;
    }
    let ForegroundLaunch {
        inherited,
        exact,
        start,
        runtime_environment,
        ..
    } = launch;
    if observe_hint {
        evidence.hint = match inherited {
            Some(launch) => {
                let reported = exact.as_ref().and_then(|exact| {
                    let provider = Provider::recognize_launch(exact)?;
                    let report = request
                        .reports
                        .iter()
                        .find(|report| report.process() == AgentProcessIdentity { pid, start })?;
                    let homes = crate::account::home::Homes::installation()?;
                    report.session(&homes, AgentProcessIdentity { pid, start }, provider, exact)
                });
                let hint = recovery_observation(
                    &view,
                    pid,
                    launch,
                    start,
                    runtime_environment,
                    reported.as_ref(),
                );
                recovery_evidence(hint, reported)
            }
            None => Half::Failed,
        };
    }
    if observe_agent {
        evidence.agent = match exact {
            Some(launch) => observed_half(agent_observation(&view, pid, launch, start)),
            None => Half::Failed,
        };
    }
    // An observation is only evidence while it still describes the same
    // process: a reused pid would otherwise donate someone else's identity.
    // Halves a child answered are already settled and stay untouched.
    if view.identity() != Some((group, start)) {
        if observe_hint {
            evidence.hint = Half::Failed;
        }
        if observe_agent {
            evidence.agent = Half::Failed;
        }
    }
    evidence
}

#[cfg(feature = "host")]
fn recovery_evidence(
    hint: Result<Option<String>, ()>,
    reported: Option<reports::ReportedSession>,
) -> Half<(Option<String>, Option<reports::ReportedSession>)> {
    // Even when the launch is too large to persist a hint, a live report can
    // revoke old resume authority before a native handoff uses other evidence.
    if reported.is_some() {
        let hint = hint
            .ok()
            .flatten()
            .unwrap_or_else(|| UNCONFIRMED_REPORT_HINT.into());
        Half::Found((Some(hint), reported))
    } else {
        observed_half(hint.map(|hint| hint.map(|hint| (Some(hint), None))))
    }
}

#[cfg(feature = "host")]
fn recovery_observation(
    view: &ProcessView,
    pid: i32,
    raw: LaunchRecipe,
    start: u64,
    runtime_environment: bool,
    reported: Option<&reports::ReportedSession>,
) -> Result<Option<String>, ()> {
    let launch = Provider::normalize_launch(raw).ok_or(())?;
    let identity = if let Some(reported) = reported {
        Some(if reported.saved {
            SessionIdentity::Exact(reported.id.clone())
        } else {
            SessionIdentity::Ambiguous
        })
    } else if runtime_environment {
        process_runtime_identity(view, pid, &launch, start)
    } else {
        Some(SessionIdentity::Ambiguous)
    };
    let Some(identity) = identity else {
        return observed_hint_from_launch(&launch).map(Some).ok_or(());
    };
    // An option the resume cannot carry is no reason to forget the agent.
    let bound = match &identity {
        SessionIdentity::Exact(id) => bind_session(&launch, id),
        #[cfg(any(target_os = "linux", test))]
        SessionIdentity::Fresh(_) => None,
        SessionIdentity::Ambiguous => None,
    };
    if let Some(bound) = bound {
        return observed_hint_from_launch(&bound).map(Some).ok_or(());
    }
    // Recognition still exposes activation, but never stale resume authority.
    // Rerunning the launch is still sound when the conversation it names, if
    // any, is the one the agent is in.
    let confirmed = matches!(&identity, SessionIdentity::Exact(id)
        if named_conversations(&launch).iter().all(|named| *named == id.as_str()));
    let hint = serde_json::to_string(&AgentResumeHint {
        version: if confirmed { CONFIRMED } else { RECOGNIZED },
        recipe: launch,
    })
    .map_err(|_| ())?;
    Ok((hint.len() <= MAX_HINT_BYTES).then_some(hint))
}

#[cfg(all(test, feature = "host"))]
#[path = "../tests/support/cleared_claude_recovery.rs"]
mod cleared_claude_recovery;

#[cfg(test)]
mod tests {
    #[cfg(feature = "host")]
    #[test]
    fn terminal_wait_process_requires_the_observed_start_and_kernel_exit() {
        use std::process::{Command, Stdio};

        let mut child = Command::new("/bin/sh")
            .args(["-c", "read line"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let pid = i32::try_from(child.id()).unwrap();
        let watched = crate::daemon::holder_registry::Process::read(pid).map(|process| {
            super::AgentProcessIdentity {
                pid,
                start: process.start,
            }
        });
        // The child is blocked on stdin until the test closes its pipe.
        let was_live = watched.as_ref().is_ok_and(|process| !process.has_exited());
        let recognized_prior_start = watched.as_ref().is_ok_and(|process| {
            super::AgentProcessIdentity {
                start: process.start - 1,
                ..*process
            }
            .has_exited()
        });
        drop(child.stdin.take());
        child.wait().unwrap();
        assert!(was_live);
        assert!(recognized_prior_start);
        assert!(watched.unwrap().has_exited());
    }

    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn cloned_agent_launch_drops_identity_without_dropping_configuration() {
        let id = "a1b2c3d4-1111-4111-8111-123456789abc";
        let original = launch("claude", &["--resume", id, "--model", "sonnet", "--bare"]);
        let fresh = fresh_recipe(&original).unwrap();
        assert_eq!(fresh.arguments, ["--model", "sonnet", "--bare"]);
        assert_eq!(resume_recipe(&original).unwrap().arguments[3], "--resume");
        assert!(fresh_recipe(&launch("claude", &["--continue"])).is_none());
        assert!(fresh_recipe(&launch("claude", &["send this prompt again"])).is_none());
        assert!(fresh_recipe(&launch("claude", &["--unknown-permission-mode"])).is_none());
        let mut omp_launch = launch("omp", &[]);
        omp_launch
            .environment
            .insert("HOME".into(), "/home/test".into());
        let omp = fresh_recipe(&omp_launch).unwrap();
        assert_eq!(omp.arguments[0], "--session-dir");
        assert!(omp.arguments[1].ends_with("/sessions/native"));
    }

    #[cfg(feature = "host")]
    #[test]
    fn native_handoff_preserves_the_omp_xdg_configuration_directory() {
        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("config");
        let data = directory.path().join("data");
        let state = directory.path().join("state");
        for root in [&config, &data, &state] {
            fs::create_dir_all(root.join("omp")).unwrap();
        }
        let source = format!(
            "HOME=/source\0XDG_CONFIG_HOME={}\0XDG_DATA_HOME={}\0XDG_STATE_HOME={}\0",
            config.display(),
            data.display(),
            state.display()
        );
        let environment =
            preserved_native_environment(source.as_bytes(), Provider::Omp, &BTreeMap::new())
                .unwrap();
        let mut recipe = launch("omp", &[]);
        recipe.environment = environment;
        assert_eq!(
            Provider::Omp.authored_content_root(&recipe),
            Some(config.join("omp"))
        );
        assert_eq!(Provider::Omp.session_root(&recipe), Some(data.join("omp")));
        assert_eq!(
            Provider::Omp.session_state_root(&recipe),
            Some(state.join("omp"))
        );
    }

    #[cfg(feature = "host")]
    #[test]
    fn credential_detection_distinguishes_authentication_from_author_metadata() {
        assert!(!sensitive_environment_key("CARGO_PKG_AUTHORS"));
        assert!(!sensitive_environment_key("GIT_AUTHOR_NAME"));
        for key in [
            "CUSTOM_AUTH",
            "CUSTOM_AUTHORIZATION",
            "CUSTOM_AUTHENTICATION",
        ] {
            assert!(sensitive_environment_key(key));
        }
    }

    #[cfg(feature = "host")]
    #[test]
    fn native_agents_receive_the_graphical_session_terminals_do() {
        // Chromium picks Wayland only from XDG_SESSION_TYPE; window tools
        // reach niri through NIRI_SOCKET.
        for name in crate::instance::GRAPHICAL_SESSION_VARIABLES {
            for provider in Provider::ALL {
                assert!(
                    fresh_environment_key(provider, name, "/run/user/1000/x", false),
                    "{provider:?} lacks {name}"
                );
                // Never saved: a resumed conversation takes the current login's.
                assert!(
                    !fresh_environment_key(provider, name, "/run/user/1000/x", true),
                    "{provider:?} saves {name}"
                );
            }
        }
        // A terminal switched to native chat runs with its session too, but
        // its recipe keeps none of it.
        let (durable, execution) = native_environment_parts(
            b"HOME=/h\0XDG_SESSION_TYPE=wayland\0NIRI_SOCKET=/run/user/1000/niri.sock\0XAUTHORITY=/run/user/1000/xauth\0",
            Provider::Claude,
            &BTreeMap::new(),
            None,
        )
        .unwrap();
        assert_eq!(
            execution.get("XDG_SESSION_TYPE").map(String::as_str),
            Some("wayland")
        );
        assert!(execution.contains_key("NIRI_SOCKET"));
        assert!(execution.contains_key("XAUTHORITY"));
        assert_eq!(
            durable,
            BTreeMap::from([("HOME".to_owned(), "/h".to_owned())])
        );
    }

    #[cfg(feature = "host")]
    #[test]
    fn a_parent_session_is_neither_recorded_nor_carried_into_a_native_conversation() {
        for provider in Provider::ALL {
            for name in [
                "CLAUDECODE",
                "CLAUDE_CODE_SESSION_ID",
                "CLAUDE_CODE_MESSAGING_SOCKET",
                "CLAUDE_CODE_MESSAGING_TOKEN",
                "CLAUDE_PID",
                "CODEX_THREAD_ID",
                "CODEX_ESCALATE_SOCKET",
                "OMP_SESSION_ID",
                reports::REPORTER_ENV,
                reports::SOCKET_ENV,
                reports::TOKEN_ENV,
            ] {
                for persistable in [false, true] {
                    assert!(
                        !fresh_environment_key(provider, name, "parent", persistable),
                        "{provider:?} takes {name}"
                    );
                }
            }
        }
        // The user's own Claude configuration still reaches Claude.
        for name in ["CLAUDE_CONFIG_DIR", "CLAUDE_CODE_MAX_SUBAGENTS_PER_SESSION"] {
            assert!(fresh_environment_key(
                Provider::Claude,
                name,
                "/home/a",
                true
            ));
        }
        // A source started inside another session, under a recipe saved before
        // sessions were withheld, converts without either of them.
        let explicit = BTreeMap::from([(
            "CLAUDE_CODE_MESSAGING_SOCKET".to_owned(),
            "/run/parent.sock".to_owned(),
        )]);
        let environment = preserved_native_environment(
            b"HOME=/source\0CLAUDECODE=1\0CLAUDE_CODE_MESSAGING_SOCKET=/run/parent.sock\0CLAUDE_CODE_MESSAGING_TOKEN=parent\0CLAUDE_CONFIG_DIR=/home/a/.claude\0",
            Provider::Claude,
            &explicit,
        )
        .unwrap();
        assert_eq!(
            environment,
            BTreeMap::from([
                ("CLAUDE_CONFIG_DIR".to_owned(), "/home/a/.claude".to_owned()),
                ("HOME".to_owned(), "/source".to_owned()),
            ])
        );
    }

    #[cfg(any(feature = "host", feature = "ui"))]
    #[test]
    fn fresh_native_environment_uses_the_base_of_an_inherited_codex_directory() {
        use crate::daemon::codex_temp::{PrivateDir, TEMP_ENV_KEYS};

        const BASE: &str = "CAGENTS_TEST_FRESH_TEMP_BASE";
        if let Ok(base) = std::env::var(BASE) {
            for persistable in [false, true] {
                let environment = fresh_native_environment(Provider::Claude, persistable);
                for name in TEMP_ENV_KEYS {
                    assert_eq!(environment[name], base);
                }
                assert_eq!(environment["HOME"], "/fixture");
            }
            return;
        }

        let fixture = tempfile::tempdir().unwrap();
        let base = fixture.path().canonicalize().unwrap();
        let private = PrivateDir::create(Some(base.as_os_str()), None).unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "model::agent_recovery::tests::fresh_native_environment_uses_the_base_of_an_inherited_codex_directory",
                "--nocapture",
            ])
            .env_clear()
            .env(BASE, base)
            .env("HOME", "/fixture")
            .env("TMPDIR", private.path())
            .env("TMP", private.path().join("nested"))
            .env("TEMP", private.path())
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[cfg(feature = "host")]
    #[test]
    fn persisted_native_environment_uses_the_base_of_a_removed_codex_directory() {
        use crate::daemon::codex_temp::PrivateDir;

        let fixture = tempfile::tempdir().unwrap();
        let base = fixture.path().canonicalize().unwrap();
        let private = PrivateDir::create(Some(base.as_os_str()), None).unwrap();
        let path = private.path().to_str().unwrap().to_owned();
        drop(private);
        let source = format!("TMPDIR={path}\0TMP={path}/nested\0TEMP=/other/temp\0");

        let (durable, execution) =
            native_environment_parts(source.as_bytes(), Provider::Claude, &BTreeMap::new(), None)
                .unwrap();
        for environment in [durable, execution] {
            assert_eq!(environment["TMPDIR"], base.to_str().unwrap());
            assert_eq!(environment["TMP"], base.to_str().unwrap());
            assert_eq!(environment["TEMP"], "/other/temp");
        }
    }

    /// A terminal that credits cagents in its commits still switches to
    /// chat; the chat's start registers the credit again from the setting.
    #[cfg(feature = "host")]
    #[test]
    fn native_environment_drops_the_commit_credit_and_keeps_what_else_is_there() {
        use crate::agent::coauthor;
        let mut credited = BTreeMap::new();
        coauthor::apply_to_map(true, &mut credited);
        let hook = &credited[coauthor::ENVIRONMENT];
        for provider in [Provider::Claude, Provider::Omp] {
            let observed = format!("HOME=/source\0{}={hook}\0", coauthor::ENVIRONMENT);
            let environment =
                preserved_native_environment(observed.as_bytes(), provider, &BTreeMap::new())
                    .unwrap();
            assert!(!environment.contains_key(coauthor::ENVIRONMENT));
        }
        // The person's own setting there still needs its explicit launch.
        let explicit = BTreeMap::from([(
            coauthor::ENVIRONMENT.to_owned(),
            "'commit.gpgsign=false'".to_owned(),
        )]);
        let observed = format!(
            "HOME=/source\0{}='commit.gpgsign=false' {hook}\0",
            coauthor::ENVIRONMENT
        );
        let environment =
            preserved_native_environment(observed.as_bytes(), Provider::Claude, &explicit).unwrap();
        assert_eq!(environment[coauthor::ENVIRONMENT], "'commit.gpgsign=false'");
        assert!(
            preserved_native_environment(observed.as_bytes(), Provider::Claude, &BTreeMap::new())
                .is_err()
        );
        // A chat handed to this terminal launched it with the credit too.
        let mut handed = explicit.clone();
        coauthor::apply_to_map(true, &mut handed);
        let environment =
            preserved_native_environment(observed.as_bytes(), Provider::Claude, &handed).unwrap();
        assert_eq!(environment[coauthor::ENVIRONMENT], "'commit.gpgsign=false'");
    }

    #[cfg(feature = "host")]
    #[test]
    fn native_environment_preserves_explicit_credentials_but_not_stale_or_new_secrets() {
        let explicit = BTreeMap::from([
            ("ANTHROPIC_API_KEY".into(), "explicit-key".into()),
            ("ANTHROPIC_BASE_URL".into(), "https://source.invalid".into()),
            ("CLAUDE_CONFIG_DIR".into(), "/old-account".into()),
            ("SSL_CERT_DIR".into(), "/old-ca".into()),
            ("REMOVED_SETTING".into(), "stale".into()),
        ]);
        let environment = preserved_native_environment(
            b"HOME=/source\0PATH=/source/bin\0ANTHROPIC_API_KEY=explicit-key\0ANTHROPIC_BASE_URL=https://source.invalid\0CLAUDE_CONFIG_DIR=/current-account\0SSL_CERT_DIR=/current-ca\0LD_LIBRARY_PATH=/source/lib\0",
            Provider::Claude,
            &explicit,
        ).unwrap();
        assert_eq!(environment["ANTHROPIC_API_KEY"], "explicit-key");
        assert_eq!(environment["ANTHROPIC_BASE_URL"], "https://source.invalid");
        assert_eq!(environment["CLAUDE_CONFIG_DIR"], "/current-account");
        assert_eq!(environment["SSL_CERT_DIR"], "/current-ca");
        assert_eq!(environment["LD_LIBRARY_PATH"], "/source/lib");
        assert!(!environment.contains_key("REMOVED_SETTING"));
        let unset =
            preserved_native_environment(b"HOME=/source\0", Provider::Claude, &explicit).unwrap();
        assert!(!unset.contains_key("ANTHROPIC_API_KEY"));
        assert!(!unset.contains_key("ANTHROPIC_BASE_URL"));
        assert!(!unset.contains_key("SSL_CERT_DIR"));
        let retired = BTreeMap::from([(
            crate::agent_execution::AUTHORITY_ENV.into(),
            "retired-chat-authority".into(),
        )]);
        let (durable, execution) = native_environment_parts(
            b"HOME=/source\0CAGENTS_AGENT_AUTHORITY=terminal-authority\0ANTHROPIC_API_KEY=explicit-key\0",
            Provider::Claude,
            &explicit,
            Some(&retired),
        )
        .unwrap();
        assert!(!durable.contains_key(crate::agent_execution::AUTHORITY_ENV));
        assert!(!execution.contains_key(crate::agent_execution::AUTHORITY_ENV));
        assert_eq!(execution["ANTHROPIC_API_KEY"], "explicit-key");
        let new_secret = preserved_native_environment(
            b"HOME=/source\0ANTHROPIC_API_KEY=new-shell-secret\0",
            Provider::Claude,
            &BTreeMap::new(),
        )
        .unwrap_err();
        assert!(!new_secret.contains("new-shell-secret"));
        let indirect = preserved_native_environment(
            b"HOME=/source\0GIT_CONFIG_COUNT=1\0GIT_CONFIG_KEY_0=http.extraHeader\0GIT_CONFIG_VALUE_0=Authorization: Bearer indirect-secret\0",
            Provider::Omp,
            &BTreeMap::new(),
        ).unwrap_err();
        assert!(!indirect.contains("indirect-secret"));
        assert!(
            preserved_native_environment(
                b"HOME=/source\0ANTHROPIC_API_KEY=changed-secret\0",
                Provider::Claude,
                &explicit
            )
            .is_err()
        );
        assert!(
            preserved_native_environment(
                b"HOME=/source\0CLAUDE_CODE_PERMISSION_MODE=bypassPermissions\0",
                Provider::Claude,
                &BTreeMap::new()
            )
            .is_err()
        );
        assert!(
            preserved_native_environment(
                b"HOME=/source\0HOME=/other\0",
                Provider::Claude,
                &BTreeMap::new()
            )
            .is_err()
        );
    }

    #[cfg(feature = "host")]
    #[test]
    fn fresh_native_configuration_keeps_credentials_transient_and_private_scopes_out() {
        for (name, value) in [
            ("ANTHROPIC_API_KEY", "private-key"),
            ("OPENAI_API_KEY", "other-backend-key"),
            ("HTTPS_PROXY", "http://user:password@proxy.invalid"),
            ("GIT_CONFIG_COUNT", "1"),
            ("GIT_CONFIG_KEY_0", "http.extraHeader"),
            ("GIT_CONFIG_VALUE_0", "Authorization: Bearer private-token"),
            (
                "GIT_CONFIG_PARAMETERS",
                "'http.extraHeader'='Authorization: Bearer private-token'",
            ),
        ] {
            assert!(fresh_environment_key(Provider::Omp, name, value, false));
            assert!(!fresh_environment_key(Provider::Omp, name, value, true));
        }
        for (name, value) in [
            ("PI_CACHE_RETENTION", "long"),
            ("OMP_APPROVAL_MODE", "manual"),
            ("ANTHROPIC_BASE_URL", "https://account.invalid"),
            ("HTTPS_PROXY", "http://proxy.invalid:8080"),
        ] {
            assert!(fresh_environment_key(Provider::Omp, name, value, true));
        }
        for name in [
            "PI_TOOL_BRIDGE_TOKEN",
            "PI_TOOL_BRIDGE_URL",
            "PI_ARTIFACTS_DIR",
            "OMP_SESSION_ID",
            "ORCA_API_TOKEN",
            "CAGENTS_TERMINAL_ID",
            "CLAUDE_CODE_MAX_SUBAGENTS_PER_SESSION",
            "UNRELATED_SERVICE_API_KEY",
        ] {
            assert!(!fresh_environment_key(
                Provider::Omp,
                name,
                "private",
                false
            ));
            assert!(!fresh_environment_key(Provider::Omp, name, "private", true));
        }
    }

    #[cfg(feature = "host")]
    #[test]
    fn ordinary_source_authenticated_proxy_is_execution_only() {
        let (durable, execution) = native_environment_parts(
            b"HOME=/source\0HTTPS_PROXY=http://user:password@proxy.invalid:8080\0OMP_MAX_TOKENS=8192\0",
            Provider::Omp,
            &BTreeMap::new(),
            None,
        )
        .unwrap();
        assert_eq!(
            durable,
            BTreeMap::from([
                ("HOME".into(), "/source".into()),
                ("OMP_MAX_TOKENS".into(), "8192".into()),
            ])
        );
        assert_eq!(
            execution["HTTPS_PROXY"],
            "http://user:password@proxy.invalid:8080"
        );
        assert_eq!(execution["OMP_MAX_TOKENS"], "8192");
    }

    #[cfg(feature = "host")]
    #[test]
    fn explicit_authority_never_makes_credentials_durable() {
        let explicit = BTreeMap::from([
            ("HOME".into(), "/source".into()),
            ("ANTHROPIC_API_KEY".into(), "explicit-key".into()),
            (
                "HTTPS_PROXY".into(),
                "http://user:password@proxy.invalid:8080".into(),
            ),
            (
                "CUSTOM_ENDPOINT".into(),
                "https://service.invalid/?token=private".into(),
            ),
            (
                "GIT_CONFIG_PARAMETERS".into(),
                "'http.extraHeader'='Authorization: Bearer git-token'".into(),
            ),
            ("OMP_APPROVAL_MODE".into(), "manual".into()),
            ("CUSTOM_SETTING".into(), "selected".into()),
        ]);
        let observed = b"HOME=/source\0ANTHROPIC_API_KEY=explicit-key\0HTTPS_PROXY=http://user:password@proxy.invalid:8080\0CUSTOM_ENDPOINT=https://service.invalid/?token=private\0GIT_CONFIG_PARAMETERS='http.extraHeader'='Authorization: Bearer git-token'\0OMP_APPROVAL_MODE=manual\0CUSTOM_SETTING=selected\0";
        // Explicit CLI launches and returned PTYs must use the same persistence
        // boundary, even when a secret was already in the old launch recipe.
        for transient in [None, Some(&explicit)] {
            let (durable, execution) =
                native_environment_parts(observed, Provider::Omp, &explicit, transient).unwrap();
            assert_eq!(execution, explicit);
            assert_eq!(
                durable,
                BTreeMap::from([
                    ("HOME".into(), "/source".into()),
                    ("OMP_APPROVAL_MODE".into(), "manual".into()),
                    ("CUSTOM_SETTING".into(), "selected".into()),
                ])
            );
        }
    }

    #[cfg(feature = "host")]
    #[test]
    fn source_proxy_must_match_selected_authority_without_restoring_stale_values() {
        let authority = BTreeMap::from([(
            "HTTPS_PROXY".into(),
            "http://user:password@proxy.invalid:8080".into(),
        )]);
        let empty = BTreeMap::new();
        for (explicit, transient) in [(&authority, None), (&empty, Some(&authority))] {
            let failure = native_environment_parts(
                b"HTTPS_PROXY=http://other:changed-secret@proxy.invalid:8080\0",
                Provider::Omp,
                explicit,
                transient,
            )
            .unwrap_err();
            assert!(!failure.contains("changed-secret"));
            let (durable, execution) =
                native_environment_parts(b"", Provider::Omp, explicit, transient).unwrap();
            assert!(!durable.contains_key("HTTPS_PROXY"));
            assert!(!execution.contains_key("HTTPS_PROXY"));
        }
    }

    #[cfg(feature = "host")]
    #[test]
    fn returned_terminal_credentials_are_authorized_only_for_execution() {
        let transient = BTreeMap::from([
            ("ANTHROPIC_API_KEY".into(), "gui-key".into()),
            (
                "HTTPS_PROXY".into(),
                "http://user:password@proxy.invalid".into(),
            ),
            ("GIT_CONFIG_COUNT".into(), "1".into()),
            ("GIT_CONFIG_KEY_0".into(), "http.extraHeader".into()),
            (
                "GIT_CONFIG_VALUE_0".into(),
                "Authorization: Bearer git-token".into(),
            ),
        ]);
        let observed = b"HOME=/selected\0ANTHROPIC_API_KEY=gui-key\0HTTPS_PROXY=http://user:password@proxy.invalid\0GIT_CONFIG_COUNT=1\0GIT_CONFIG_KEY_0=http.extraHeader\0GIT_CONFIG_VALUE_0=Authorization: Bearer git-token\0";
        let (durable, execution) =
            native_environment_parts(observed, Provider::Omp, &BTreeMap::new(), Some(&transient))
                .unwrap();
        assert_eq!(
            durable,
            BTreeMap::from([("HOME".into(), "/selected".into())])
        );
        for (name, value) in &transient {
            assert_eq!(execution.get(name), Some(value));
        }
        assert!(native_environment_parts(observed, Provider::Omp, &BTreeMap::new(), None).is_err());
        let changed = b"HOME=/selected\0ANTHROPIC_API_KEY=another-account\0";
        let failure =
            native_environment_parts(changed, Provider::Omp, &BTreeMap::new(), Some(&transient))
                .unwrap_err();
        assert!(!failure.contains("another-account"));
    }

    #[cfg(feature = "host")]
    #[test]
    fn native_handoff_preserves_only_the_users_claude_plugins() {
        use crate::agent::claude::{PLUGIN_DIRS_ENV, REPORT_PLUGIN_ENV};

        let report = "/run/cagents/terminal-conversation-reports";
        let user_plugins = "/user/first:/user/second";
        for (actual, original) in [
            (
                format!("/user/first:{report}:/user/second"),
                Some(user_plugins),
            ),
            (format!(":{report}"), Some("")),
            (report.to_owned(), None),
        ] {
            let explicit = original
                .into_iter()
                .map(|value| (PLUGIN_DIRS_ENV.into(), value.into()))
                .collect();
            let observed = format!("{PLUGIN_DIRS_ENV}={actual}\0{REPORT_PLUGIN_ENV}={report}\0");
            let (durable, execution) =
                native_environment_parts(observed.as_bytes(), Provider::Claude, &explicit, None)
                    .unwrap();
            assert_eq!(durable, explicit);
            assert_eq!(execution, explicit);
        }
    }

    #[cfg(feature = "host")]
    #[test]
    fn native_environment_scopes_agent_settings_and_preserves_benign_configuration() {
        let source = b"HOME=/source\0CLAUDE_CODE_MAX_SUBAGENTS_PER_SESSION=12\0CLAUDE_CODE_PERMISSION_MODE=bypassPermissions\0CODEX_SANDBOX_MODE=read-only\0PI_CACHE_RETENTION=long\0OMP_MAX_TOKENS=8192\0";
        let omp = preserved_native_environment(source, Provider::Omp, &BTreeMap::new()).unwrap();
        assert_eq!(omp["PI_CACHE_RETENTION"], "long");
        assert_eq!(omp["OMP_MAX_TOKENS"], "8192");
        assert!(!omp.contains_key("CLAUDE_CODE_MAX_SUBAGENTS_PER_SESSION"));
        assert!(!omp.contains_key("CLAUDE_CODE_PERMISSION_MODE"));
        assert!(!omp.contains_key("CODEX_SANDBOX_MODE"));
        for name in [
            "CLAUDE_CODE_MAX_SUBAGENTS_PER_SESSION",
            "CLAUDE_CODE_PERMISSION_MODE",
            "CODEX_SANDBOX_MODE",
        ] {
            assert!(
                check_return_environment_variable(Provider::Omp, &omp, name, "inherited").is_ok()
            );
        }
        let claude = preserved_native_environment(
            b"CLAUDE_CODE_MAX_SUBAGENTS_PER_SESSION=12\0OPENAI_API_KEY=unrelated-secret\0PI_CACHE_RETENTION=long\0",
            Provider::Claude,
            &BTreeMap::new(),
        ).unwrap();
        assert_eq!(claude["CLAUDE_CODE_MAX_SUBAGENTS_PER_SESSION"], "12");
        assert!(!claude.contains_key("OPENAI_API_KEY"));
        assert!(!claude.contains_key("PI_CACHE_RETENTION"));
        assert!(preserved_native_environment(source, Provider::Claude, &BTreeMap::new()).is_err());
        assert!(preserved_native_environment(source, Provider::Codex, &BTreeMap::new()).is_err());
        assert!(
            preserved_native_environment(
                b"OMP_APPROVAL_MODE=auto\0",
                Provider::Omp,
                &BTreeMap::new()
            )
            .is_err()
        );
        let explicit = BTreeMap::from([("OMP_APPROVAL_MODE".into(), "auto".into())]);
        let omp =
            preserved_native_environment(b"OMP_APPROVAL_MODE=auto\0", Provider::Omp, &explicit)
                .unwrap();
        assert_eq!(omp["OMP_APPROVAL_MODE"], "auto");
    }

    #[cfg(feature = "host")]
    #[test]
    fn return_to_cli_refuses_missing_account_overrides_but_not_unrelated_runtime_variables() {
        let mut source = BTreeMap::from([("HOME".into(), "/source".into())]);
        assert!(
            check_return_environment_variable(
                Provider::Claude,
                &source,
                "ANTHROPIC_API_KEY",
                "daemon-key"
            )
            .is_err()
        );
        assert!(
            check_return_environment_variable(
                Provider::Claude,
                &source,
                "ANTHROPIC_BASE_URL",
                "https://daemon.invalid"
            )
            .is_err()
        );
        assert!(
            check_return_environment_variable(
                Provider::Claude,
                &source,
                "CLAUDE_CODE_PERMISSION_MODE",
                "bypassPermissions"
            )
            .is_err()
        );
        assert!(
            check_return_environment_variable(
                Provider::Claude,
                &source,
                "BUN_INSTALL",
                "/daemon/bun"
            )
            .is_ok()
        );
        assert!(
            check_return_environment_variable(
                Provider::Claude,
                &source,
                "OPENAI_API_KEY",
                "other-provider-key"
            )
            .is_ok()
        );
        source.insert("ANTHROPIC_API_KEY".into(), "explicit-source-key".into());
        assert!(
            check_return_environment_variable(
                Provider::Claude,
                &source,
                "ANTHROPIC_API_KEY",
                "different-daemon-key"
            )
            .is_ok()
        );
        assert!(
            check_return_environment_variable(Provider::Omp, &source, "OMP_PROFILE", "other")
                .is_err()
        );
    }

    #[cfg(feature = "host")]
    fn process_fixture(proc_root: &Path, pid: i32, recipe: &LaunchRecipe, children: &[i32]) {
        use std::os::unix::fs::symlink;
        let root = proc_root.join(pid.to_string());
        fs::create_dir_all(root.join("fd")).unwrap();
        fs::create_dir_all(root.join("fdinfo")).unwrap();
        fs::create_dir_all(root.join(format!("task/{pid}"))).unwrap();
        let mut fields = ["0"; 20];
        fields[0] = "S";
        fields[2] = "100";
        fs::write(
            root.join("stat"),
            format!("{pid} (agent) {}", fields.join(" ")),
        )
        .unwrap();
        let argv = std::iter::once(recipe.program.as_str())
            .chain(recipe.arguments.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join("\0");
        fs::write(root.join("cmdline"), argv).unwrap();
        symlink(&recipe.working_directory, root.join("cwd")).unwrap();
        fs::write(
            root.join(format!("task/{pid}/children")),
            children
                .iter()
                .map(i32::to_string)
                .collect::<Vec<_>>()
                .join(" "),
        )
        .unwrap();
    }
    #[cfg(feature = "host")]
    fn activity_fixture(proc_root: &Path, recipe: &LaunchRecipe, executable: &Path) {
        process_fixture(proc_root, 100, recipe, &[]);
        std::os::unix::fs::symlink(executable, proc_root.join("100/exe")).unwrap();
        let environment = recipe
            .environment
            .iter()
            .map(|(key, value)| format!("{key}={value}\0"))
            .collect::<String>();
        fs::write(proc_root.join("100/environ"), environment).unwrap();
    }

    #[cfg(feature = "host")]
    #[test]
    fn observed_child_retains_selected_account_policy_even_when_environment_changes() {
        let directory = tempfile::tempdir().unwrap();
        let mut base = launch(
            "claude",
            &["--resume", "a1b2c3d4-1111-4111-8111-123456789abc"],
        );
        base.unset_environment =
            ["ANTHROPIC_API_KEY".into(), "CLAUDE_CODE_USE_BEDROCK".into()].into();
        assert!(check_environment_removals(b"HOME=/fixture\0", &base).is_ok());
        assert!(check_environment_removals(b"CLAUDE_CODE_USE_BEDROCK=1\0", &base).is_err());
        assert!(check_environment_removals(b"ANTHROPIC_API_KEY=fixture-only\0", &base).is_err());
        assert!(
            check_environment_removals(b"ANTHROPIC_API_KEY_SUFFIX=fixture-only\0", &base).is_ok()
        );
        process_fixture(directory.path(), 100, &base, &[]);
        let root = directory.path().join("100");
        for (bytes, expected) in [
            (
                b"HOME=/fixture\0".as_slice(),
                base.unset_environment.clone(),
            ),
            (
                b"HOME=/fixture\0CLAUDE_CODE_USE_BEDROCK=1\0".as_slice(),
                base.unset_environment.clone(),
            ),
        ] {
            fs::write(root.join("environ"), bytes).unwrap();
            let observed = read_process_launch(
                &ProcessView::Proc(root.clone()),
                ForegroundRequest {
                    hint: Some(&base),
                    agent: true,
                    reports: &[],
                },
            )
            .unwrap();
            assert_eq!(observed.inherited.unwrap().unset_environment, expected);
            assert_eq!(observed.exact.unwrap().unset_environment, expected);
        }
        fs::remove_file(root.join("environ")).unwrap();
        let observed = read_process_launch(
            &ProcessView::Proc(root),
            ForegroundRequest {
                hint: Some(&base),
                agent: true,
                reports: &[],
            },
        )
        .unwrap();
        assert_eq!(
            observed.inherited.unwrap().unset_environment,
            base.unset_environment
        );
        assert!(
            observed.exact.is_none(),
            "unreadable environment cannot authorize a native handoff"
        );
    }

    #[cfg(feature = "host")]
    #[test]
    fn recovery_discards_only_the_marked_claude_attribution_overlay() {
        let directory = tempfile::tempdir().unwrap();
        for original_settings in [
            vec![],
            vec![r#"--settings={"theme":"dark"}"#],
            vec!["--settings", r#"{"theme":"dark"}"#],
        ] {
            let mut base = launch(
                "claude",
                &["--resume", "a1b2c3d4-1111-4111-8111-123456789abc"],
            );
            base.arguments
                .extend(original_settings.into_iter().map(str::to_owned));
            let overlay =
                claude_attribution_overlay_with(&base, |_, _| Some(serde_json::Value::Bool(false)))
                    .unwrap();
            let mut running = base.clone();
            running.arguments.splice(
                overlay.position..overlay.position + overlay.original.len(),
                [overlay.argument.clone()],
            );
            let marker = |overlay: &ClaudeAttributionOverlay| {
                format!(
                    "{CLAUDE_ATTRIBUTION_OVERLAY}={}\0",
                    serde_json::to_string(overlay).unwrap()
                )
            };
            let exact = marker(&overlay);
            let different = marker(&ClaudeAttributionOverlay {
                argument: r#"--settings={"attribution":true}"#.into(),
                ..overlay
            });
            for (environment, expected) in [
                (exact, &base),
                (different, &running),
                (String::new(), &running),
            ] {
                let fixture = tempfile::tempdir_in(directory.path()).unwrap();
                process_fixture(fixture.path(), 100, &running, &[]);
                let root = fixture.path().join("100");
                fs::write(root.join("environ"), environment).unwrap();
                let observed = read_process_launch(
                    &ProcessView::Proc(root),
                    ForegroundRequest {
                        hint: Some(&base),
                        agent: true,
                        reports: &[],
                    },
                )
                .unwrap();
                assert_eq!(observed.inherited.unwrap().arguments, expected.arguments);
                assert_eq!(observed.exact.unwrap().arguments, expected.arguments);
            }
        }
    }

    #[cfg(feature = "host")]
    #[test]
    fn recovery_accepts_extra_argv_bytes_only_for_a_matching_attribution_overlay() {
        let fixture = tempfile::tempdir().unwrap();
        let mut base = launch("claude", &["--model", ""]);
        base.arguments[1] = "x".repeat(MAX_ARGV_BYTES - launch_argv_bytes(&base));
        assert_eq!(launch_argv_bytes(&base), MAX_ARGV_BYTES);
        let overlay =
            claude_attribution_overlay_with(&base, |_, _| Some(serde_json::json!(false))).unwrap();
        let mut running = base.clone();
        running
            .arguments
            .insert(overlay.position, overlay.argument.clone());
        assert!(launch_argv_bytes(&running) > MAX_ARGV_BYTES);
        process_fixture(fixture.path(), 100, &running, &[]);
        let root = fixture.path().join("100");
        let request = ForegroundRequest {
            hint: Some(&base),
            agent: true,
            reports: &[],
        };
        assert!(read_process_launch(&ProcessView::Proc(root.clone()), request).is_none());
        let mut environment = b"UNOBSERVED=".to_vec();
        environment.resize(MAX_PROCESS_ENVIRONMENT - 1, b'x');
        environment.push(0);
        environment.extend_from_slice(
            format!(
                "{CLAUDE_ATTRIBUTION_OVERLAY}={}\0",
                serde_json::to_string(&overlay).unwrap()
            )
            .as_bytes(),
        );
        fs::write(root.join("environ"), environment).unwrap();
        let request = ForegroundRequest {
            hint: Some(&base),
            agent: true,
            reports: &[],
        };
        let observed = read_process_launch(&ProcessView::Proc(root), request).unwrap();
        assert_eq!(observed.inherited.unwrap().arguments, base.arguments);
        assert_eq!(observed.exact.unwrap().arguments, base.arguments);
    }

    #[cfg(feature = "host")]
    #[test]
    fn native_handoff_represents_selected_account_absence_despite_daemon_credentials() {
        const CHILD: &str = "CAGENTS_ENV_REMOVAL_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            assert!(std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "model::agent_recovery::tests::native_handoff_represents_selected_account_absence_despite_daemon_credentials", "--nocapture"])
                .env_clear().env(CHILD, "1").env("HOME", "/fixture")
                .env("PATH", "/usr/bin:/bin").env("ANTHROPIC_API_KEY", "daemon-fixture")
                .status().unwrap().success());
            return;
        }
        let mut recipe = launch("claude", &[]);
        recipe.environment = [
            ("HOME".into(), "/fixture".into()),
            ("PATH".into(), "/usr/bin:/bin".into()),
            ("CLAUDE_CONFIG_DIR".into(), "/selected".into()),
        ]
        .into();
        recipe.unset_environment.insert("ANTHROPIC_API_KEY".into());
        #[cfg(target_os = "linux")]
        let sleep = Path::new("/bin/sleep");
        #[cfg(target_os = "macos")]
        let temporary = tempfile::tempdir().unwrap();
        #[cfg(target_os = "macos")]
        let sleep = locally_signed_fixture(temporary.path(), "sleep", "/bin/sleep");
        let mut child = std::process::Command::new(sleep)
            .arg("10")
            .env_clear()
            .envs(&recipe.environment)
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        let view = ProcessView::native(pid);
        let own = crate::process::current_executable().unwrap();
        let executed = || {
            view.identity()
                .and_then(|(_, start)| view.executable(start))
                .is_some_and(|image| image != own)
                && view
                    .environment()
                    .is_some_and(|environ| !environ.is_empty())
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !executed() {
            assert!(
                std::time::Instant::now() < deadline,
                "the fixture never finished exec"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let start = view.identity().unwrap().1;
        let process = AgentProcess {
            pid,
            start,
            provider: Provider::Claude,
            launch: recipe.clone(),
            recovery: recipe.clone(),
        };
        let result = native_environment(&process, &recipe.environment, None);
        child.kill().unwrap();
        child.wait().unwrap();
        let (durable, execution) = result.unwrap();
        assert_eq!(
            durable.get("CLAUDE_CONFIG_DIR").map(String::as_str),
            Some("/selected")
        );
        assert!(!execution.contains_key("ANTHROPIC_API_KEY"));
    }

    #[cfg(feature = "host")]
    #[test]
    fn activity_retains_actual_interpreter_and_only_the_process_account_environment() {
        let directory = tempfile::tempdir().unwrap();
        let script = "/opt/node_modules/@anthropic-ai/claude-code/cli.js";
        let mut raw = launch(
            "node",
            &[
                script,
                "--setting-sources",
                "",
                "--resume",
                "a1b2c3d4-1111-4111-8111-123456789abc",
            ],
        );
        raw.environment = BTreeMap::from([
            ("HOME".into(), "/home/actual".into()),
            ("PATH".into(), "/actual/bin".into()),
            ("UNRELATED_TOKEN".into(), "synthetic-test-value".into()),
        ]);
        activity_fixture(directory.path(), &raw, Path::new("/actual/bin/node"));
        let mut base = raw.clone();
        base.environment
            .insert("CLAUDE_CONFIG_DIR".into(), "/stale/claude".into());
        base.environment
            .insert("CODEX_HOME".into(), "/stale/codex".into());
        let recovery = inspect_process(directory.path(), 100, 100, &base, &mut 64)
            .unwrap()
            .unwrap();
        let recovered = observed_launch_from_hint(&recovery).unwrap();
        assert_eq!(recovered.program, "claude");
        assert_eq!(recovered.environment["CLAUDE_CONFIG_DIR"], "/stale/claude");
        assert_eq!(
            recovered.arguments,
            [
                "--setting-sources",
                "",
                "--resume",
                "a1b2c3d4-1111-4111-8111-123456789abc"
            ]
        );

        let process = inspect_agent_process(directory.path(), 100, 100, &mut 64)
            .unwrap()
            .unwrap();
        assert_eq!(process.provider, Provider::Claude);
        assert_eq!(process.launch.program, "/actual/bin/node");
        assert_eq!(process.launch.arguments, raw.arguments);
        assert_eq!(
            process.launch.environment,
            BTreeMap::from([
                ("HOME".into(), "/home/actual".into()),
                ("PATH".into(), "/actual/bin".into()),
            ])
        );
    }

    #[cfg(feature = "host")]
    #[test]
    fn activity_recognizes_native_argv_but_executes_the_versioned_binary() {
        let directory = tempfile::tempdir().unwrap();
        activity_fixture(
            directory.path(),
            &launch("claude", &[]),
            Path::new("/home/actual/.local/share/claude/versions/2.1.0"),
        );
        let process = inspect_agent_process(directory.path(), 100, 100, &mut 64)
            .unwrap()
            .unwrap();
        assert_eq!(process.provider, Provider::Claude);
        assert_eq!(
            process.launch.program,
            "/home/actual/.local/share/claude/versions/2.1.0"
        );
    }

    #[cfg(feature = "host")]
    #[test]
    fn activity_refuses_unreadable_or_non_utf8_account_evidence() {
        let directory = tempfile::tempdir().unwrap();
        activity_fixture(
            directory.path(),
            &launch("claude", &[]),
            Path::new("/opt/claude"),
        );
        let environ = directory.path().join("100/environ");
        fs::remove_file(&environ).unwrap();
        assert!(inspect_agent_process(directory.path(), 100, 100, &mut 64).is_err());
        fs::write(&environ, b"HOME=/home/actual\0CLAUDE_CONFIG_DIR=\xff\0").unwrap();
        assert!(inspect_agent_process(directory.path(), 100, 100, &mut 64).is_err());
        fs::write(&environ, b"HOME=/home/actual\0").unwrap();
        fs::remove_file(directory.path().join("100/exe")).unwrap();
        assert!(inspect_agent_process(directory.path(), 100, 100, &mut 64).is_err());
    }

    #[cfg(feature = "host")]
    #[test]
    fn interpreted_controlling_agents_keep_their_session_over_agent_tool_children() {
        let controlling_id = "a1b2c3d4-1111-4111-8111-123456789abc";
        let tool_id = "a1b2c3d4-2222-4111-8111-123456789abc";
        for (interpreter, entrypoint, provider) in [
            (
                "node",
                "/opt/node_modules/@anthropic-ai/claude-code/cli.js",
                "claude",
            ),
            ("bun", "/opt/omp/omp.js", "omp"),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let parent = launch(interpreter, &[entrypoint, "--resume", controlling_id]);
            process_fixture(directory.path(), 100, &parent, &[101]);
            process_fixture(
                directory.path(),
                101,
                &launch("codex", &["resume", tool_id]),
                &[],
            );
            let hint = inspect_process(directory.path(), 100, 100, &parent, &mut 64)
                .unwrap()
                .unwrap();
            let recovered = recipe_from_hint(&hint).unwrap();
            assert_eq!(recovered.program, provider);
            assert_eq!(recovered.arguments, ["--resume", controlling_id]);
        }
    }

    #[cfg(feature = "host")]
    #[test]
    fn ambiguous_or_incomplete_native_child_blocks_launcher_resume_fallback() {
        use std::os::unix::fs::symlink;
        let directory = tempfile::tempdir().unwrap();
        let ancestor_id = "a1b2c3d4-1111-4111-8111-123456789abc";
        let active_id = "a1b2c3d4-2222-4111-8111-123456789abc";
        let other_id = "a1b2c3d4-3333-4111-8111-123456789abc";
        let mut parent = launch(
            "node",
            &[
                "/opt/node_modules/@openai/codex/bin/codex.js",
                "resume",
                ancestor_id,
            ],
        );
        parent
            .environment
            .insert("HOME".into(), directory.path().to_str().unwrap().into());
        process_fixture(directory.path(), 100, &parent, &[101]);
        process_fixture(directory.path(), 101, &launch("codex", &[]), &[]);
        // A recognized child without an exact identity must not inherit the
        // launcher's stale resume argument.
        let hint = inspect_process(directory.path(), 100, 100, &parent, &mut 64)
            .unwrap()
            .unwrap();
        assert!(recipe_from_hint(&hint).is_none());
        assert_eq!(observed_launch_from_hint(&hint).unwrap().program, "codex");
        for (fd, id) in [(3, active_id), (4, other_id)] {
            symlink(
                directory
                    .path()
                    .join(format!(".codex/sessions/rollout-2026-09-09-{id}.jsonl")),
                directory.path().join(format!("101/fd/{fd}")),
            )
            .unwrap();
            fs::write(
                directory.path().join(format!("101/fdinfo/{fd}")),
                "flags:\t0100001\n",
            )
            .unwrap();
        }
        let ambiguous = inspect_process(directory.path(), 100, 100, &parent, &mut 64)
            .unwrap()
            .unwrap();
        assert!(recipe_from_hint(&ambiguous).is_none());
        assert_eq!(
            observed_launch_from_hint(&ambiguous).unwrap().program,
            "codex"
        );
        // An unreadable/exited child is incomplete inspection, not proof that
        // the launcher has no native child.
        fs::remove_file(directory.path().join("101/cmdline")).unwrap();
        assert_eq!(
            inspect_process(directory.path(), 100, 100, &parent, &mut 64),
            Err(())
        );
    }

    fn launch(program: &str, arguments: &[&str]) -> LaunchRecipe {
        LaunchRecipe {
            unset_environment: Default::default(),
            program: program.into(),
            arguments: arguments.iter().map(|arg| (*arg).into()).collect(),
            working_directory: "/tmp".into(),
            environment: BTreeMap::new(),
        }
    }

    /// An `agy` process, its CLI directory linked from elsewhere as a
    /// dotfiles checkout links it, holding `presence` with each `(fd, id,
    /// locked)` and keeping a database for each conversation in `saved`.
    #[cfg(feature = "host")]
    fn antigravity_fixture(
        proc_root: &Path,
        arguments: &[&str],
        presence: &[(u32, &str, bool)],
        saved: &[&str],
    ) -> LaunchRecipe {
        use std::os::unix::fs::symlink;
        let home = proc_root.join("home");
        let checkout = proc_root.join("dotfiles/antigravity-cli");
        fs::create_dir_all(checkout.join("presence")).unwrap();
        fs::create_dir_all(checkout.join("conversations")).unwrap();
        fs::create_dir_all(home.join(".gemini")).unwrap();
        symlink(&checkout, home.join(".gemini/antigravity-cli")).unwrap();
        let mut raw = launch("agy", arguments);
        raw.environment = BTreeMap::from([
            ("HOME".into(), home.to_str().unwrap().into()),
            ("PATH".into(), "/actual/bin".into()),
        ]);
        activity_fixture(proc_root, &raw, Path::new("/actual/bin/agy"));
        for id in saved {
            fs::write(checkout.join(format!("conversations/{id}.db")), b"").unwrap();
        }
        for (fd, id, locked) in presence {
            let lock = checkout.join(format!("presence/{id}.lock"));
            fs::write(&lock, b"").unwrap();
            symlink(&lock, proc_root.join(format!("100/fd/{fd}"))).unwrap();
            let held = if *locked {
                "lock:\t1: FLOCK  ADVISORY  WRITE 100 00:20:1 0 EOF\n"
            } else {
                ""
            };
            fs::write(
                proc_root.join(format!("100/fdinfo/{fd}")),
                format!("pos:\t0\nflags:\t02100002\n{held}"),
            )
            .unwrap();
        }
        raw
    }

    #[cfg(feature = "host")]
    fn antigravity_hint(proc_root: &Path, raw: &LaunchRecipe) -> Option<LaunchRecipe> {
        let hint = inspect_process(proc_root, 100, 100, raw, &mut 64)
            .unwrap()
            .unwrap();
        recipe_from_hint(&hint)
    }

    #[cfg(feature = "host")]
    #[test]
    fn antigravity_terminal_names_the_conversation_it_holds_open() {
        let id = "a1b2c3d4-1111-4111-8111-123456789abc";
        let earlier = "a1b2c3d4-2222-4111-8111-123456789abc";
        // Started bare, then given a message: only the lock names it.
        let directory = tempfile::tempdir().unwrap();
        let raw = antigravity_fixture(directory.path(), &[], &[(7, id, true)], &[id, earlier]);
        let recipe = antigravity_hint(directory.path(), &raw).unwrap();
        assert_eq!(recipe.arguments, ["--conversation", id]);
        // Started in one conversation and cleared to another: argv is stale.
        let directory = tempfile::tempdir().unwrap();
        let raw = antigravity_fixture(
            directory.path(),
            &["--mode", "auto", "--conversation", earlier],
            &[(7, id, true)],
            &[id, earlier],
        );
        let recipe = antigravity_hint(directory.path(), &raw).unwrap();
        assert_eq!(Provider::Antigravity.resume_id(&recipe.arguments), Some(id));
        // Started by an alias of `--conversation`, which resumes by the flag.
        let directory = tempfile::tempdir().unwrap();
        let raw = antigravity_fixture(directory.path(), &["--resume", id], &[(7, id, true)], &[id]);
        let recipe = antigravity_hint(directory.path(), &raw).unwrap();
        assert_eq!(Provider::Antigravity.resume_id(&recipe.arguments), Some(id));
    }

    #[cfg(feature = "host")]
    #[test]
    fn antigravity_terminal_without_one_held_conversation_claims_none() {
        let id = "a1b2c3d4-1111-4111-8111-123456789abc";
        let other = "a1b2c3d4-2222-4111-8111-123456789abc";
        // No message yet: nothing is held, and the bare argv names nothing.
        let directory = tempfile::tempdir().unwrap();
        let raw = antigravity_fixture(directory.path(), &[], &[], &[]);
        assert!(
            antigravity_hint(directory.path(), &raw).is_none_or(|recipe| {
                Provider::Antigravity.resume_id(&recipe.arguments).is_none()
            })
        );
        // A lock file still open but no longer held is not the conversation,
        // so the argv still says.
        let directory = tempfile::tempdir().unwrap();
        let raw = antigravity_fixture(
            directory.path(),
            &["--conversation", other],
            &[(7, id, false)],
            &[id, other],
        );
        let recipe = antigravity_hint(directory.path(), &raw).unwrap();
        assert_eq!(
            Provider::Antigravity.resume_id(&recipe.arguments),
            Some(other)
        );
        // Two held, or one held for a conversation it never saved, prove
        // nothing, and the stale argv must not stand in.
        for (presence, saved) in [
            (vec![(7, id, true), (8, other, true)], vec![id, other]),
            (vec![(7, id, true)], vec![]),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let raw = antigravity_fixture(
                directory.path(),
                &["--conversation", other],
                &presence,
                &saved,
            );
            assert!(antigravity_hint(directory.path(), &raw).is_none());
        }
    }

    /// Opens, as descriptors from `first` on, read-write databases for
    /// `count` subagent conversations, as an orchestrating agy keeps them,
    /// each with its write-ahead log and shared-memory index.
    #[cfg(feature = "host")]
    fn antigravity_subagent_databases(proc_root: &Path, first: u32, count: u32) {
        use std::os::unix::fs::symlink;
        let conversations = proc_root.join("dotfiles/antigravity-cli/conversations");
        for index in 0..count {
            let id = format!("5ab0{index:04x}-1111-4111-8111-123456789abc");
            for (offset, suffix) in ["", "-wal", "-shm"].into_iter().enumerate() {
                let database = conversations.join(format!("{id}.db{suffix}"));
                fs::write(&database, b"").unwrap();
                let fd = first + index * 3 + offset as u32;
                symlink(&database, proc_root.join(format!("100/fd/{fd}"))).unwrap();
                fs::write(
                    proc_root.join(format!("100/fdinfo/{fd}")),
                    "pos:\t0\nflags:\t02100002\n",
                )
                .unwrap();
            }
        }
    }

    #[cfg(feature = "host")]
    #[test]
    fn antigravity_subagent_databases_never_name_the_terminal_conversation() {
        let id = "a1b2c3d4-1111-4111-8111-123456789abc";
        // Hundreds of subagent conversations open beside the held one: the
        // lock still says.
        let directory = tempfile::tempdir().unwrap();
        let raw = antigravity_fixture(directory.path(), &[], &[(5, id, true)], &[id]);
        antigravity_subagent_databases(directory.path(), 10, 300);
        let recipe = antigravity_hint(directory.path(), &raw).unwrap();
        assert_eq!(recipe.arguments, ["--conversation", id]);
        // No lock held: however many databases are open, the argv decides,
        // naming the conversation it started in or none.
        for count in [1, 100] {
            for arguments in [&[][..], &["--conversation", id][..]] {
                let directory = tempfile::tempdir().unwrap();
                let raw = antigravity_fixture(directory.path(), arguments, &[], &[id]);
                antigravity_subagent_databases(directory.path(), 10, count);
                assert_eq!(
                    antigravity_hint(directory.path(), &raw)
                        .as_ref()
                        .and_then(|recipe| Provider::Antigravity.resume_id(&recipe.arguments)),
                    arguments.last().copied()
                );
            }
        }
    }

    #[cfg(feature = "host")]
    #[test]
    fn antigravity_live_conversation_answers_only_for_the_observed_process() {
        let id = "a1b2c3d4-1111-4111-8111-123456789abc";
        let other = "a1b2c3d4-2222-4111-8111-123456789abc";
        let process = |raw: &LaunchRecipe, start| AgentProcess {
            pid: 100,
            start,
            provider: Provider::Antigravity,
            launch: raw.clone(),
            recovery: raw.clone(),
        };
        let directory = tempfile::tempdir().unwrap();
        let raw = antigravity_fixture(directory.path(), &[], &[(7, id, true)], &[id]);
        antigravity_subagent_databases(directory.path(), 10, 100);
        assert_eq!(
            antigravity_conversation_at(directory.path(), &process(&raw, 0)),
            Ok(Some(id.to_owned()))
        );
        // The pid now belongs to a process started later: what it holds is
        // not the observed agent's, so nothing is claimed.
        let reused = antigravity_conversation_at(directory.path(), &process(&raw, 1));
        assert!(reused.is_err_and(|message| message.contains("changed")));
        // Nothing held yet.
        let directory = tempfile::tempdir().unwrap();
        let raw = antigravity_fixture(directory.path(), &[], &[], &[]);
        antigravity_subagent_databases(directory.path(), 10, 1);
        assert_eq!(
            antigravity_conversation_at(directory.path(), &process(&raw, 0)),
            Ok(None)
        );
        // Two held name neither.
        let directory = tempfile::tempdir().unwrap();
        let raw = antigravity_fixture(
            directory.path(),
            &[],
            &[(7, id, true), (8, other, true)],
            &[id, other],
        );
        let ambiguous = antigravity_conversation_at(directory.path(), &process(&raw, 0));
        assert!(ambiguous.is_err_and(|message| message.contains("agy --conversation ID")));
        // Descriptors that can't be listed may hide a lock: nothing is
        // claimed, and nothing advises reopening agy.
        let directory = tempfile::tempdir().unwrap();
        let raw = antigravity_fixture(directory.path(), &[], &[], &[]);
        fs::remove_dir(directory.path().join("100/fd")).unwrap();
        let unreadable = antigravity_conversation_at(directory.path(), &process(&raw, 0));
        assert!(unreadable.is_err_and(|message| message.contains("couldn't read")));
    }

    #[test]
    fn selected_account_removals_survive_all_resume_paths() {
        let mut original = launch(
            "claude",
            &["--resume", "a1b2c3d4-1111-4111-8111-123456789abc"],
        );
        original.unset_environment =
            ["ANTHROPIC_API_KEY".into(), "CLAUDE_CODE_OAUTH_TOKEN".into()].into();
        for recipe in [
            resume_recipe(&original).unwrap(),
            fresh_recipe(&original).unwrap(),
            picker_recipe(&original).unwrap(),
            bind_session(&original, "a1b2c3d4-1111-4111-8111-987654321abc").unwrap(),
            recipe_from_hint(&hint_from_launch(&original).unwrap()).unwrap(),
        ] {
            assert_eq!(recipe.unset_environment, original.unset_environment);
        }
    }

    #[test]
    fn picker_recipe_drops_every_selector_and_opens_the_provider_picker() {
        let id = "a1b2c3d4-1111-4111-8111-123456789abc";
        let claude = picker_recipe(&launch(
            "claude",
            &["--resume", id, "--model", "sonnet", "--bare"],
        ))
        .unwrap();
        assert_eq!(
            claude.arguments,
            ["--model", "sonnet", "--bare", "--resume"]
        );
        assert!(is_picker_recipe(&claude));
        // A picker search term, a latest-session shortcut and an assigned ID
        // are all selectors the picker supersedes.
        for arguments in [
            &["-r", "search term"][..],
            &["--continue"],
            &["-c"],
            &["--session-id", id],
            &[&format!("--resume={id}")],
            &["--resume"],
        ] {
            assert_eq!(
                picker_recipe(&launch("claude", arguments))
                    .unwrap()
                    .arguments,
                ["--resume"],
                "{arguments:?}"
            );
        }
        let codex = picker_recipe(&launch("codex", &["resume", id, "-c", "model=o3"])).unwrap();
        assert_eq!(codex.arguments, ["resume", "-c", "model=o3"]);
        assert!(is_picker_recipe(&codex));
        assert_eq!(
            picker_recipe(&launch("codex", &["-m", "o3", "resume", id]))
                .unwrap()
                .arguments,
            ["resume", "-m", "o3"]
        );
        // A value that happens to spell a selector is still that option's value.
        assert_eq!(
            picker_recipe(&launch("codex", &["-p", "resume", "resume", id]))
                .unwrap()
                .arguments,
            ["resume", "-p", "resume"]
        );
        assert_eq!(
            picker_recipe(&launch("codex", &["resume", "--last", "-m", "o3"]))
                .unwrap()
                .arguments,
            ["resume", "-m", "o3"]
        );
        let omp = picker_recipe(&launch(
            "omp",
            &["--session-dir", "/sessions", "--resume", id],
        ))
        .unwrap();
        assert_eq!(omp.arguments, ["--session-dir", "/sessions", "--resume"]);
        assert!(is_picker_recipe(&omp));
        let muse = picker_recipe(&launch("muse", &["resume", id, "--model", "m"])).unwrap();
        assert_eq!(muse.arguments, ["resume", "--model", "m"]);
        assert!(is_picker_recipe(&muse));
        // `--conversation` needs an ID, so Antigravity has no picker to open.
        assert!(picker_recipe(&launch("agy", &["--conversation", id])).is_none());
        // Prompts and unknown options stay refused: nothing is ever replayed.
        assert!(picker_recipe(&launch("claude", &["--model", "sonnet", "do it again"])).is_none());
        assert!(picker_recipe(&launch("claude", &["--unknown-permission-mode"])).is_none());
        assert!(picker_recipe(&launch("/bin/sh", &[])).is_none());
        // Neither a fresh nor an exact recipe passes for a picker.
        assert!(!is_picker_recipe(&launch("claude", &["--model", "sonnet"])));
        assert!(!is_picker_recipe(&launch("claude", &["--resume", id])));
    }

    #[test]
    fn npm_launchers_resolve_exact_sessions_without_selecting_server_processes() {
        let id = "a1b2c3d4-1111-4111-8111-123456789abc";
        let codex = Provider::normalize_launch(launch(
            "/usr/bin/node",
            &[
                "/opt/node_modules/@openai/codex/bin/codex.js",
                "--remote",
                "unix:///tmp/existing.sock",
                "resume",
                id,
            ],
        ))
        .unwrap();
        let recipe = resume_recipe(&codex).unwrap();
        assert_eq!(recipe.program, "codex");
        assert_eq!(
            recipe.arguments,
            ["resume", id, "--remote", "unix:///tmp/existing.sock"]
        );
        assert!(
            Provider::normalize_launch(launch("node", &["/tmp/tool.js", "codex", "resume", id]))
                .is_none()
        );
        assert!(
            Provider::normalize_launch(launch(
                "codex",
                &["app-server", "--listen", "unix:///tmp/s"]
            ))
            .is_none()
        );
        assert!(
            Provider::normalize_launch(launch("omp", &["__omp_worker_js_eval_process"])).is_none()
        );
        let claude = Provider::normalize_launch(launch(
            "node",
            &[
                "/opt/node_modules/@anthropic-ai/claude-code/cli.js",
                "--resume",
                id,
            ],
        ))
        .unwrap();
        assert_eq!(resume_recipe(&claude).unwrap().arguments, ["--resume", id]);
    }

    // The fixture stands in for /proc, which Darwin lacks; there started_at
    // asks the live kernel about the fixture's pid instead.
    #[cfg(all(feature = "host", target_os = "linux"))]
    #[test]
    fn runtime_identity_is_bound_to_this_terminal_not_a_recent_session() {
        use std::os::unix::fs::symlink;
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("proc/100");
        fs::create_dir_all(root.join("fd")).unwrap();
        symlink("/dev/pts/123", root.join("fd/0")).unwrap();
        let agent = directory.path().join(".omp/agent");
        fs::create_dir_all(agent.join("terminal-sessions")).unwrap();
        let id = "a1b2c3d4-1111-4111-8111-123456789abc";
        let session = agent.join(format!("sessions/work/2026-09-09_{id}.jsonl"));
        let marker = agent.join("terminal-sessions/pts-123");
        let mut recipe = launch("omp", &["--resume", "a1b2c3d4-2222-4111-8111-123456789abc"]);
        recipe
            .environment
            .insert("HOME".into(), directory.path().to_str().unwrap().into());
        let proc_root = root.parent().unwrap();
        process_fixture(proc_root, 100, &recipe, &[]);
        fs::write(&marker, format!("/tmp\n{}\nfresh\n", session.display())).unwrap();
        let fresh = inspect_process(proc_root, 100, 100, &recipe, &mut 64)
            .unwrap()
            .unwrap();
        assert!(recipe_from_hint(&fresh).is_none());
        assert_eq!(observed_launch_from_hint(&fresh).unwrap().program, "omp");
        assert_eq!(
            runtime_identity(&root, 100, &recipe, 0),
            Some(SessionIdentity::Fresh(session.clone()))
        );
        // A deleted established session must not be replaced with an empty chat.
        fs::write(&marker, format!("/tmp\n{}\n", session.display())).unwrap();
        assert_eq!(
            runtime_identity(&root, 100, &recipe, 0),
            Some(SessionIdentity::Ambiguous)
        );
        fs::write(&marker, format!("/tmp\n{}\nfresh\n", session.display())).unwrap();
        fs::create_dir_all(session.parent().unwrap()).unwrap();
        fs::write(&session, "").unwrap();
        let empty = inspect_process(proc_root, 100, 100, &recipe, &mut 64)
            .unwrap()
            .unwrap();
        assert!(recipe_from_hint(&empty).is_none());
        fs::write(
            &session,
            format!("{{\"type\":\"session\",\"id\":\"{id}\"}}\n"),
        )
        .unwrap();
        assert_eq!(
            runtime_identity(&root, 100, &recipe, 0),
            Some(SessionIdentity::Exact(id.into()))
        );
        let hint = inspect_process(proc_root, 100, 100, &recipe, &mut 64)
            .unwrap()
            .unwrap();
        assert_eq!(recipe_from_hint(&hint).unwrap().arguments, ["--resume", id]);
        // Through a linked home, the marker may name the resolved session.
        let linked = directory.path().join("linked-home");
        symlink(directory.path(), &linked).unwrap();
        let mut through_link = recipe.clone();
        through_link
            .environment
            .insert("HOME".into(), linked.to_str().unwrap().into());
        fs::write(
            &marker,
            format!("/tmp\n{}\n", fs::canonicalize(&session).unwrap().display()),
        )
        .unwrap();
        assert_eq!(
            runtime_identity(&root, 100, &through_link, 0),
            Some(SessionIdentity::Exact(id.into()))
        );
        fs::File::options()
            .write(true)
            .open(&marker)
            .unwrap()
            .set_modified(std::time::SystemTime::UNIX_EPOCH)
            .unwrap();
        assert!(runtime_identity(&root, 100, &recipe, 0).is_none());
        fs::write(
            &marker,
            format!("/another-worktree\n{}\n", session.display()),
        )
        .unwrap();
        assert_eq!(
            runtime_identity(&root, 100, &recipe, 0),
            Some(SessionIdentity::Ambiguous)
        );
        fs::remove_file(&marker).unwrap();
        // A different terminal's valid marker is not a fallback.
        fs::write(
            agent.join("terminal-sessions/pts-124"),
            format!("/tmp\n{}\n", session.display()),
        )
        .unwrap();
        assert!(runtime_identity(&root, 100, &recipe, 0).is_none());
    }

    #[cfg(feature = "host")]
    #[test]
    fn conflicting_open_conversations_never_choose_an_arbitrary_descriptor() {
        use std::os::unix::fs::symlink;
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("proc");
        fs::create_dir_all(root.join("fd")).unwrap();
        fs::create_dir_all(root.join("fdinfo")).unwrap();
        let first = "a1b2c3d4-1111-4111-8111-123456789abc";
        let second = "a1b2c3d4-2222-4111-8111-123456789abc";
        let mut recipe = launch("codex", &[]);
        recipe
            .environment
            .insert("HOME".into(), directory.path().to_str().unwrap().into());
        symlink(
            directory
                .path()
                .join(format!(".codex/sessions/rollout-2026-09-09-{first}.jsonl")),
            root.join("fd/3"),
        )
        .unwrap();
        fs::write(root.join("fdinfo/3"), "flags:\t0100000\n").unwrap();
        assert!(runtime_identity(&root, 100, &recipe, 0).is_none());
        fs::write(root.join("fdinfo/3"), "flags:\t0100001\n").unwrap();
        assert_eq!(
            runtime_identity(&root, 100, &recipe, 0),
            Some(SessionIdentity::Exact(first.into()))
        );
        symlink(
            directory
                .path()
                .join(format!(".codex/sessions/rollout-2026-09-09-{second}.jsonl")),
            root.join("fd/4"),
        )
        .unwrap();
        fs::write(root.join("fdinfo/4"), "flags:\t0100001\n").unwrap();
        assert_eq!(
            runtime_identity(&root, 100, &recipe, 0),
            Some(SessionIdentity::Ambiguous)
        );
    }

    /// The kernel names an open file by its resolved path, so a session root
    /// linked into HOME from elsewhere, such as a dotfiles checkout, must be
    /// compared resolved too.
    #[cfg(feature = "host")]
    #[test]
    fn a_linked_session_root_still_identifies_the_open_conversation() {
        use std::os::unix::fs::symlink;
        let directory = crate::test_fixture::tempdir().unwrap();
        let root = directory.path().join("proc");
        fs::create_dir_all(root.join("fd")).unwrap();
        fs::create_dir_all(root.join("fdinfo")).unwrap();
        let dotfiles = directory.path().join("dotfiles/codex");
        fs::create_dir_all(dotfiles.join("sessions/2026/09/23")).unwrap();
        symlink(&dotfiles, directory.path().join(".codex")).unwrap();
        let id = "a1b2c3d4-1111-4111-8111-123456789abc";
        let mut recipe = launch("codex", &[]);
        recipe
            .environment
            .insert("HOME".into(), directory.path().to_str().unwrap().into());
        symlink(
            dotfiles
                .canonicalize()
                .unwrap()
                .join(format!("sessions/2026/09/23/rollout-2026-09-23-{id}.jsonl")),
            root.join("fd/3"),
        )
        .unwrap();
        fs::write(root.join("fdinfo/3"), "flags:\t0100001\n").unwrap();
        assert_eq!(
            runtime_identity(&root, 100, &recipe, 0),
            Some(SessionIdentity::Exact(id.into()))
        );
    }

    /// Claude keeps no transcript open, so its conversation is the one its
    /// process record names: after `/resume`, not the one in its argv.
    #[cfg(feature = "host")]
    #[test]
    fn claude_is_identified_by_its_own_process_record() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().join("home");
        let work = directory.path().join("work");
        // A configuration directory linked in from elsewhere, as dotfiles are.
        let config = directory.path().join("dotfiles/claude");
        fs::create_dir_all(config.join("sessions")).unwrap();
        fs::create_dir_all(&home).unwrap();
        std::os::unix::fs::symlink(&config, home.join(".claude")).unwrap();
        fs::create_dir_all(&work).unwrap();
        let launched = "a1b2c3d4-1111-4111-8111-123456789abc";
        let current = "a1b2c3d4-2222-4111-8111-123456789abc";
        let mut recipe = launch("claude", &["--resume", launched]);
        recipe.working_directory = work.clone();
        recipe
            .environment
            .insert("HOME".into(), home.to_str().unwrap().into());
        let proc_root = directory.path().join("proc");
        process_fixture(&proc_root, 100, &recipe, &[]);
        let root = proc_root.join("100");
        let record = config.join("sessions/100.json");
        let write_record = |pid: i32, start: &str, extra: serde_json::Value| {
            let mut fields = serde_json::json!({
                "pid": pid,
                "procStart": start,
                "sessionId": current,
                "cwd": work,
                "kind": "interactive",
            });
            fields
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            fs::write(&record, fields.to_string()).unwrap()
        };
        let hint = |recipe: &LaunchRecipe| {
            inspect_process(&proc_root, 100, 100, recipe, &mut 64)
                .unwrap()
                .unwrap()
        };

        // A conversation with nothing said yet has no transcript to resume,
        // and the one the argv names is no longer this process's.
        write_record(100, "0", serde_json::json!({}));
        assert_eq!(
            runtime_identity(&root, 100, &recipe, 0),
            Some(SessionIdentity::Ambiguous)
        );
        assert_eq!(recipe_from_hint(&hint(&recipe)), None);
        assert_eq!(
            observed_launch_from_hint(&hint(&recipe)).map(|launch| launch.arguments),
            Some(recipe.arguments.clone())
        );

        let project: String = work
            .canonicalize()
            .unwrap()
            .to_str()
            .unwrap()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let history = config.join("projects").join(project);
        fs::create_dir_all(&history).unwrap();
        fs::write(history.join(format!("{current}.jsonl")), "{}\n").unwrap();
        assert_eq!(
            runtime_identity(&root, 100, &recipe, 0),
            Some(SessionIdentity::Exact(current.into()))
        );
        let resumed = recipe_from_hint(&hint(&recipe)).unwrap();
        assert_eq!(resumed.arguments, ["--resume", current]);
        assert_eq!(resumed.working_directory, work);

        // An option the resume cannot carry still leaves the agent recognised.
        fs::write(
            root.join("cmdline"),
            ["claude", "--unknown-option", "--resume", launched].join("\0"),
        )
        .unwrap();
        assert_eq!(recipe_from_hint(&hint(&recipe)), None);
        assert_eq!(
            observed_launch_from_hint(&hint(&recipe)).map(|launch| launch.arguments),
            Some(vec![
                "--unknown-option".into(),
                "--resume".into(),
                launched.into()
            ])
        );

        // A conversation a parked background job owns, or a process that is
        // not interactive, is not one to resume in this terminal.
        for extra in [
            serde_json::json!({"parkedJobId": "job"}),
            serde_json::json!({"kind": "print"}),
        ] {
            write_record(100, "0", extra);
            assert_eq!(
                runtime_identity(&root, 100, &recipe, 0),
                Some(SessionIdentity::Ambiguous)
            );
        }

        // A record left by an earlier process with the same pid, or by
        // another process, names someone else's conversation.
        write_record(100, "7", serde_json::json!({}));
        assert_eq!(runtime_identity(&root, 100, &recipe, 0), None);
        write_record(101, "0", serde_json::json!({}));
        assert_eq!(runtime_identity(&root, 100, &recipe, 0), None);
        // Claude writes its start time as a string; anything else is not its record.
        write_record(100, "0", serde_json::json!({"procStart": 0}));
        assert_eq!(runtime_identity(&root, 100, &recipe, 0), None);
    }

    #[test]
    fn a_launch_names_a_conversation_through_any_selector_that_takes_one() {
        let id = "a1b2c3d4-1111-4111-8111-123456789abc";
        let inline = format!("--resume={id}");
        for (program, arguments) in [
            ("claude", vec!["--unknown", "--resume", id]),
            ("claude", vec![inline.as_str(), "--unknown"]),
            ("claude", vec!["--session-id", id, "--unknown"]),
            ("claude", vec!["--resume", "search term"]),
            ("codex", vec!["--unknown", "resume", id]),
            ("agy", vec!["--conversation", id]),
            ("agy", vec!["--resume", id]),
            ("agy", vec!["-r", id]),
        ] {
            assert!(
                names_conversation(&launch(program, &arguments)),
                "{program} {arguments:?}"
            );
        }
        let mut node = launch(
            "node",
            &[
                "/usr/lib/node_modules/@anthropic-ai/claude-code/cli.js",
                "-r",
                id,
            ],
        );
        assert!(names_conversation(&node));
        node.arguments.truncate(2);
        // A picker or the latest conversation names none.
        assert!(!names_conversation(&node));
        for (program, arguments) in [
            ("claude", vec!["--resume", "--unknown"]),
            ("claude", vec!["--unknown", "--continue"]),
            ("codex", vec!["resume", "--last"]),
            ("agy", vec!["-c"]),
            ("claude", vec!["--unknown", "fix the build"]),
            // Another program's selector is not the agent's.
            ("bash", vec!["--resume", id]),
        ] {
            assert!(
                !names_conversation(&launch(program, &arguments)),
                "{program} {arguments:?}"
            );
        }
    }

    #[test]
    fn only_a_recognition_only_hint_leaves_a_named_conversation_unconfirmed() {
        let id = "a1b2c3d4-1111-4111-8111-123456789abc";
        let named = launch("claude", &["--resume", id, "--unknown"]);
        let plain = launch("claude", &["--unknown"]);
        let hint = |version: u8, recipe: &LaunchRecipe| {
            serde_json::to_string(&AgentResumeHint {
                version,
                recipe: recipe.clone(),
            })
            .unwrap()
        };
        assert!(reopens_unconfirmed_conversation(
            &hint(RECOGNIZED, &named),
            &named
        ));
        // An agent observed inside a wrapper whose launch names nothing.
        let shell = launch("bash", &[]);
        assert!(reopens_unconfirmed_conversation(
            &hint(RECOGNIZED, &named),
            &shell
        ));
        assert!(!reopens_unconfirmed_conversation(
            &hint(RECOGNIZED, &plain),
            &plain
        ));
        assert!(!reopens_unconfirmed_conversation(
            &hint(CONFIRMED, &named),
            &named
        ));
        assert!(!reopens_unconfirmed_conversation(
            &hint(EXACT, &named),
            &named
        ));
        assert!(!reopens_unconfirmed_conversation(
            "legacy-provider-session",
            &named
        ));
        assert_eq!(
            observed_launch_from_hint(&hint(CONFIRMED, &named)),
            Some(named.clone())
        );
        assert_eq!(recipe_from_hint(&hint(CONFIRMED, &named)), None);
    }

    #[cfg(feature = "host")]
    mod cleared_conversation {
        use super::*;

        /// The hint version observation records for a Claude process launched
        /// with `arguments` whose session record names `current`, which has
        /// a transcript only when `materialized`.
        fn observed_version(arguments: &[&str], current: &str, materialized: bool) -> u64 {
            let directory = tempfile::tempdir().unwrap();
            let config = directory.path().join("claude-config");
            let work = directory.path().join("work");
            fs::create_dir_all(config.join("sessions")).unwrap();
            fs::create_dir_all(&work).unwrap();
            let mut recipe = launch("claude", arguments);
            recipe.working_directory = work.clone();
            recipe
                .environment
                .insert("HOME".into(), directory.path().to_str().unwrap().into());
            recipe
                .environment
                .insert("CLAUDE_CONFIG_DIR".into(), config.to_str().unwrap().into());
            let proc_root = directory.path().join("proc");
            process_fixture(&proc_root, 100, &recipe, &[]);
            let project: String = work
                .canonicalize()
                .unwrap()
                .to_str()
                .unwrap()
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
                .collect();
            let history = config.join("projects").join(project);
            fs::create_dir_all(&history).unwrap();
            if materialized {
                fs::write(history.join(format!("{current}.jsonl")), "{}\n").unwrap();
            }
            fs::write(
                config.join("sessions/100.json"),
                serde_json::json!({
                    "pid": 100,
                    "procStart": "0",
                    "sessionId": current,
                    "cwd": work,
                    "kind": "interactive",
                })
                .to_string(),
            )
            .unwrap();
            let hint = inspect_process(&proc_root, 100, 100, &recipe, &mut 64)
                .unwrap()
                .unwrap();
            serde_json::from_str::<serde_json::Value>(&hint).unwrap()["version"]
                .as_u64()
                .unwrap()
        }

        #[test]
        fn observation_confirms_only_the_conversation_a_launch_names() {
            let named = "a1b2c3d4-1111-4111-8111-123456789abc";
            let other = "a1b2c3d4-2222-4111-8111-123456789abc";
            let unreplayable = ["--resume", named, "--fixture-unknown"];
            // Still in the conversation it names: its command can run again.
            assert_eq!(observed_version(&unreplayable, named, true), 3);
            assert_eq!(observed_version(&["--fixture-unknown"], named, true), 3);
            // In another conversation, or one /clear began, it can't.
            assert_eq!(observed_version(&unreplayable, other, true), 2);
            assert_eq!(observed_version(&unreplayable, other, false), 2);
            // Options recovery replays bind the exact conversation instead.
            assert_eq!(observed_version(&["--resume", named], other, true), 1);
        }

        #[test]
        fn observing_a_cleared_claude_conversation_drops_exact_resume_authority() {
            use cleared_claude_recovery::{LAUNCHED_SESSION, launch, recognized_hint};

            let directory = tempfile::tempdir().unwrap();
            let config = directory.path().join("claude-config");
            let recipe = launch(directory.path());
            fs::create_dir_all(config.join("sessions")).unwrap();
            let current = "a1b2c3d4-2222-4111-8111-123456789abc";
            let proc_root = directory.path().join("proc");
            process_fixture(&proc_root, 100, &recipe, &[]);
            let project: String = recipe
                .working_directory
                .canonicalize()
                .unwrap()
                .to_str()
                .unwrap()
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
                .collect();
            let history = config.join("projects").join(project);
            fs::create_dir_all(&history).unwrap();
            fs::write(history.join(format!("{LAUNCHED_SESSION}.jsonl")), "{}\n").unwrap();
            let write_record = |id: &str| {
                fs::write(
                    config.join("sessions/100.json"),
                    serde_json::json!({
                        "pid": 100,
                        "procStart": "0",
                        "sessionId": id,
                        "cwd": recipe.working_directory,
                        "kind": "interactive",
                    })
                    .to_string(),
                )
                .unwrap();
            };
            write_record(LAUNCHED_SESSION);
            let before = inspect_process(&proc_root, 100, 100, &recipe, &mut 64)
                .unwrap()
                .unwrap();
            assert_eq!(recipe_from_hint(&before), Some(recipe.clone()));

            // `/clear` changes the process record, but no message in B has
            // created its transcript. Observe the real recovery decision.
            write_record(current);
            assert!(!history.join(format!("{current}.jsonl")).exists());
            assert_eq!(
                runtime_identity(&proc_root.join("100"), 100, &recipe, 0),
                Some(SessionIdentity::Ambiguous)
            );
            let hint = inspect_process(&proc_root, 100, 100, &recipe, &mut 64)
                .unwrap()
                .unwrap();
            assert!(recipe_from_hint(&hint).is_none());
            assert_eq!(observed_launch_from_hint(&hint), Some(recipe.clone()));
            assert_eq!(hint, recognized_hint(&recipe));
        }
    }

    #[test]
    fn codex_recovery_retains_the_exact_remote_endpoint() {
        let id = "a1b2c3d4-1111-4111-8111-123456789abc";
        let recipe = launch(
            "codex",
            &["--remote", "unix:///tmp/account.sock", "resume", id],
        );
        let recovered = resume_recipe(&recipe).unwrap();
        assert_eq!(
            recovered.arguments,
            ["resume", id, "--remote", "unix:///tmp/account.sock"]
        );
    }

    #[test]
    fn recovery_keeps_exact_identity_without_replaying_or_forking() {
        let id = "a1b2c3d4-1111-4111-8111-123456789abc";
        for (agent, flag) in [
            ("omp", "--resume"),
            ("claude", "--session-id"),
            ("codex", "resume"),
        ] {
            let hint = hint_from_launch(&launch(agent, &[flag, id])).unwrap();
            let recipe = recipe_from_hint(&hint).unwrap();
            let expected = if agent == "codex" {
                "resume"
            } else {
                "--resume"
            };
            assert_eq!(recipe.arguments, [expected, id]);
            assert!(hint_from_launch(&launch(agent, &[flag, id, "send this again"])).is_none());
            assert!(hint_from_launch(&launch(agent, &[flag, "a1b2c3d4"])).is_none());
        }
        for args in [
            vec!["--continue"],
            vec!["--resume", id, "--fork-session"],
            vec!["--resume", id, "--resume", id],
        ] {
            assert!(hint_from_launch(&launch("claude", &args)).is_none());
        }
        assert!(hint_from_launch(&launch("codex", &["resume", "--last"])).is_none());
        assert!(recipe_from_hint("tmux:old-compatible-hint").is_none());
        assert!(hint_from_launch(&launch("sh", &["-c", "claude --continue"])).is_none());
    }

    #[test]
    fn live_binding_preserves_permissions_without_replaying_consumed_prompts() {
        let id = "a1b2c3d4-1111-4111-8111-123456789abc";
        let claude = bind_session(
            &launch(
                "claude",
                &[
                    "--permission-mode",
                    "plan",
                    "--setting-sources",
                    "",
                    "already sent",
                ],
            ),
            id,
        )
        .unwrap();
        assert_eq!(
            claude.arguments,
            [
                "--permission-mode",
                "plan",
                "--setting-sources",
                "",
                "--resume",
                id
            ]
        );
        let codex = bind_session(
            &launch(
                "codex",
                &[
                    "--remote",
                    "unix:///tmp/account.sock",
                    "--sandbox",
                    "read-only",
                    "already sent",
                ],
            ),
            id,
        )
        .unwrap();
        assert_eq!(
            codex.arguments,
            [
                "resume",
                id,
                "--remote",
                "unix:///tmp/account.sock",
                "--sandbox",
                "read-only"
            ]
        );
        let omp = bind_session(
            &launch(
                "omp",
                &[
                    "--approval-mode",
                    "always-ask",
                    "--model",
                    "model",
                    "@prompt.md",
                    "already sent",
                ],
            ),
            id,
        )
        .unwrap();
        assert_eq!(
            omp.arguments,
            [
                "--approval-mode",
                "always-ask",
                "--model",
                "model",
                "--resume",
                id
            ]
        );
        assert!(
            bind_session(
                &launch("claude", &["--unknown-permission-mode", "open"]),
                id
            )
            .is_none()
        );
        assert!(bind_session(&launch("claude", &["--fork-session"]), id).is_none());
        assert!(bind_session(&launch("omp", &[]), "a1b2c3d4").is_none());
        // A latest-session selector becomes the session it selected.
        assert_eq!(
            bind_session(&launch("codex", &["resume", "--last", "-m", "o3"]), id)
                .unwrap()
                .arguments,
            ["resume", id, "-m", "o3"]
        );
        let agy = bind_session(
            &launch(
                "agy",
                &[
                    "--continue",
                    "--mode",
                    "plan",
                    "--model",
                    "m",
                    "already sent",
                ],
            ),
            id,
        )
        .unwrap();
        assert_eq!(
            agy.arguments,
            ["--mode", "plan", "--model", "m", "--conversation", id]
        );
        // For Muse `-c` is configuration, not a latest-session selector.
        let muse = bind_session(
            &launch(
                "muse-upstream",
                &["resume", "--last", "-c", "k=v", "--approval-mode", "never"],
            ),
            id,
        )
        .unwrap();
        assert_eq!(
            muse.arguments,
            ["resume", id, "-c", "k=v", "--approval-mode", "never"]
        );
        assert!(bind_session(&launch("muse", &["--unknown"]), id).is_none());
    }

    #[cfg(all(feature = "host", target_os = "macos"))]
    fn locally_signed_fixture(directory: &Path, name: &str, original: &str) -> std::path::PathBuf {
        // Darwin can withhold the environment of restricted system binaries.
        let executable = directory.join(name);
        fs::copy(original, &executable).unwrap();
        let output = std::process::Command::new("/usr/bin/codesign")
            .args(["--force", "--sign", "-"])
            .arg(&executable)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        executable
    }

    #[cfg(feature = "host")]
    #[test]
    fn foreground_launcher_recovers_the_native_childs_exact_identity() {
        use std::{
            ffi::CString,
            os::unix::process::CommandExt,
            process::{Child, Command, Stdio},
            time::{Duration, Instant},
        };
        struct Reap(Child);
        impl Drop for Reap {
            fn drop(&mut self) {
                // SAFETY: the child owns a private process group created below.
                unsafe {
                    libc::kill(-(self.0.id() as i32), libc::SIGKILL);
                }
                let _ = self.0.wait();
            }
        }
        let directory = tempfile::tempdir().unwrap();
        let fifo = CString::new(directory.path().join("resume").to_str().unwrap()).unwrap();
        // SAFETY: fifo is a live NUL-terminated path in this test's private directory.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        let id = "a1b2c3d4-1111-4111-8111-123456789abc";
        let native = directory.path().join("codex");
        #[cfg(target_os = "linux")]
        std::os::unix::fs::symlink("/bin/cat", &native).unwrap();
        #[cfg(target_os = "macos")]
        {
            locally_signed_fixture(directory.path(), "codex", "/bin/cat");
        }
        let home = directory.path().join("codex-home");
        let sessions = home.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let transcript = sessions.join(format!("rollout-2026-09-09-{id}.jsonl"));
        // cat blocks opening the FIFO, keeping a controlled argv alive without
        // launching a real agent or reading any user session/conversation.
        let child = Reap(
            Command::new("/bin/sh")
                .args(["-c", "\"$1\" resume \"$2\" 3>>\"$3\" & wait", "launcher"])
                .arg(&native)
                .arg(id)
                .arg(transcript)
                .env("CODEX_HOME", home)
                .process_group(0)
                .current_dir(directory.path())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let base = launch("/bin/sh", &[]);
        let deadline = Instant::now() + Duration::from_secs(2);
        let recipe = loop {
            let pid = child.0.id() as libc::pid_t;
            let observation = foreground_observation(pid, &base, &[]);
            if let Some(recipe) = observation.hint.as_deref().and_then(recipe_from_hint) {
                let agent = foreground_agent(pid).expect("the foreground agent is inspectable");
                assert_eq!(agent.provider, Provider::Codex);
                assert!(process_in_foreground(&agent, pid));
                break recipe;
            }
            assert!(
                Instant::now() < deadline,
                "child argv never became available"
            );
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(Path::new(&recipe.program), native);
        assert_eq!(recipe.arguments, ["resume", id]);
        assert_eq!(
            recipe.working_directory,
            directory.path().canonicalize().unwrap()
        );
        drop(child);
        assert!(foreground_observation(0, &base, &[]).hint.is_none());
    }
}
