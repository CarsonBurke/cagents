//! Bounded terminal diagnostics and current, descriptor-authorized folder actions.
use super::*;
use crate::{control::ControlClient, model::TranscriptMetadata, transcript_location};
use cosmic::iced::futures::StreamExt;
use std::borrow::Cow;
use std::ops::Deref;

#[derive(Debug, Clone)]
pub(super) enum Failure {
    Generic(String),
    ChatStart {
        source: Box<crate::chat::Session>,
        message: String,
    },
    Creation {
        incident: uuid::Uuid,
        code: &'static str,
        message: String,
        guidance: Option<&'static str>,
    },
    Terminal(Box<Details>),
    /// The browser never served this window, and why, as its pane says it.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Browser(String),
}
impl Failure {
    pub(super) fn enrich_assigned_failure(&mut self, residency: Option<&Residency>) {
        let Self::Terminal(details) = self else {
            return;
        };
        // The first hydration failure has no typed record until lifecycle
        // bookkeeping assigns one. Fill only that fallback, preserving a
        // captured specific failure or the sign-in recovery classification.
        if details.code == "terminal_unavailable"
            && let Some(Residency::Failed { typed_error, .. }) = residency
        {
            (details.code, details.message) = known_failure(&typed_error.code);
        }
    }
    pub(super) fn creation_guidance(&self) -> Option<&'static str> {
        match self {
            Self::Creation { guidance, .. } => *guidance,
            _ => None,
        }
    }
    pub(super) fn message(&self) -> &str {
        match self {
            Self::Generic(message)
            | Self::Browser(message)
            | Self::Creation { message, .. }
            | Self::ChatStart { message, .. } => message,
            Self::Terminal(details) => details.message,
        }
    }
}
impl Deref for Failure {
    type Target = str;
    fn deref(&self) -> &str {
        self.message()
    }
}
impl From<String> for Failure {
    fn from(value: String) -> Self {
        Self::Generic(value)
    }
}
impl From<&str> for Failure {
    fn from(value: &str) -> Self {
        Self::Generic(value.into())
    }
}

#[derive(Debug, Clone)]
pub(super) struct Details {
    incident: Option<uuid::Uuid>,
    code: &'static str,
    message: &'static str,
    terminal: TerminalId,
    cwd: String,
    worktree: Option<crate::model::WorktreeId>,
    exit: Option<crate::model::TerminalExit>,
    consequence: Cow<'static, str>,
    /// Why the last start, by Retry or by the window itself, started nothing,
    /// in place of what Retry would do.
    retry_refusal: Option<String>,
}
/// The daemon answered and does not host this terminal, as after a restart.
/// Reattaching cannot work, so the failure must not promise it.
pub(super) const TERMINAL_NOT_HOSTED: &str = "the daemon no longer hosts this shared terminal";
/// The daemon that started this terminal is still running and has no record of
/// it. Recovery treats that as unsafe to replace while that daemon runs.
pub(super) const TERMINAL_RETIRED: &str = "the daemon that started this shared terminal retired it";
/// Another daemon replaced the one that started this terminal on the same boot,
/// so its process can have survived. Retry replaces it only if it has not.
pub(super) const TERMINAL_DAEMON_RESTARTED: &str =
    "the daemon that started this shared terminal restarted";
/// A proven lineage names a live terminal that carries on this work under
/// another identity. Retry attaches to it rather than starting anything.
pub(super) const TERMINAL_MOVED: &str = "this shared terminal continues under another identity";
/// A live terminal has a conflicting claim on this terminal's lineage or
/// conversation. Recovery preserves that terminal, so Retry cannot help.
pub(super) const TERMINAL_SUPERSEDED: &str =
    "another live terminal holds this shared terminal's work";
pub(super) use crate::terminal::recovery::TERMINALS_RESTORING;
/// What applies to a terminal the daemon does not list. This asks the questions
/// Retry's reconciliation asks, so what the pane says is what Retry will do.
pub(super) fn missing_terminal_message(
    session: &TerminalSession,
    daemon: &crate::model::HostSessionProof,
    terminals: &[crate::terminal::ipc::TerminalDescriptor],
) -> &'static str {
    // Without a live proof Retry only checks that no live terminal holds the
    // saved conversation, then launches again.
    let Some(saved) = session.continuity.live_proof() else {
        return if daemon_recovery::conversation_hosted_elsewhere(session, daemon, terminals) {
            TERMINAL_SUPERSEDED
        } else {
            TERMINAL_NOT_HOSTED
        };
    };
    match daemon_recovery::adoptable_lineage(session, &saved, daemon, terminals) {
        Ok(Some(_)) => TERMINAL_MOVED,
        Err(_) => TERMINAL_SUPERSEDED,
        Ok(None) if saved == *daemon => TERMINAL_RETIRED,
        Ok(None) if daemon_recovery::conversation_hosted_elsewhere(session, daemon, terminals) => {
            TERMINAL_SUPERSEDED
        }
        Ok(None) if saved.boot_id == daemon.boot_id => TERMINAL_DAEMON_RESTARTED,
        Ok(None) => TERMINAL_NOT_HOSTED,
    }
}
fn missing_terminal_code(message: &str) -> Option<&'static str> {
    match message {
        TERMINALS_RESTORING => Some("terminals_restoring"),
        TERMINAL_NOT_HOSTED => Some("terminal_not_hosted"),
        TERMINAL_RETIRED => Some("terminal_retired"),
        TERMINAL_DAEMON_RESTARTED => Some("terminal_daemon_restarted"),
        TERMINAL_MOVED => Some("terminal_moved"),
        TERMINAL_SUPERSEDED => Some("terminal_superseded"),
        _ => missing_folder(message).map(|_| "terminal_directory_missing"),
    }
}
/// The folder a terminal was to start in, when `reason` is the daemon's for
/// not starting it because that folder is gone.
fn missing_folder(reason: &str) -> Option<&str> {
    reason
        .strip_prefix("terminal worker failed to start: pin terminal launch directory ")?
        .strip_suffix(": No such file or directory (os error 2)")
}
pub(super) fn runtime_error_code(message: &str, default: &'static str) -> &'static str {
    missing_terminal_code(message).unwrap_or(default)
}
const RESTORE_FOLDER: &str = "Restore the folder and choose Try again, or close this pane and open a terminal in another folder.";
const RECONNECT: &str = "Reconnect to the existing terminal.";
/// The daemon holds this terminal's agent, which runs on without its console.
/// Whatever else the pane would say of the terminal is about a process that no
/// longer matters.
const CONSOLE_DISCONNECTED: (&str, &str) = (
    crate::chat::unfinished::CONSOLE_DISCONNECTED,
    "This agent is still running. Only its console is disconnected.",
);
const RETRY_CONSOLE: &str = "Try again reconnects the console. Nothing the agent did is run again.";
const RETRY_AFTER_RESTORING: &str = "Once restoring has finished, Try again reconnects this terminal, or starts it again if it wasn't restored.";
const RETRY_AFTER_RESTORING_RESUME: &str = "Once restoring has finished, Try again resumes the saved chat in this pane, unless a restored terminal already holds it.";
const RETRY_AFTER_RESTORING_SHELL: &str =
    "Once restoring has finished, Try again starts a new shell in this pane.";
const RETRY_AFTER_RESTORING_FRESH: &str = "Once restoring has finished, Try again runs the saved command again from the beginning in this pane.";
const RETRY_REFUSED_RESTORING: &str =
    "Nothing was started, because restoring hasn't finished. Press Try again once it has.";
const RETRY_REFUSED: &str = "Nothing was started. Open a new terminal to keep working.";
// A failure isn't re-evaluated, and either obstacle can go away, so these keep
// the Retry button and say when it can work.
const RETRY_BLOCKED_RETIRED: &str = "It can't be restored while this background service is running. Open a new terminal to keep working.";
const RETRY_BLOCKED_RESUME: &str = "That terminal keeps its work. Once it has stopped, Try again resumes the saved chat in this pane.";
const RETRY_BLOCKED_REFUSED: &str = "That terminal keeps its work. Even once it has stopped, cagents can't restart this agent: its saved command may reopen a chat the agent has since left. Open a new terminal to keep working.";
const RETRY_BLOCKED_SHELL: &str =
    "That terminal keeps its work. Once it has stopped, Try again starts a new shell in this pane.";
const RETRY_BLOCKED_FRESH: &str = "That terminal keeps its work. Once it has stopped, Try again runs the saved command again from the beginning in this pane.";
const RETRY_REFUSED_AFTER_CHECK: &str = "Nothing was started. If its process is still running, stop it and press Try again, or open a new terminal.";
const RETRY_PENDING: &str = "Try again to reconnect or restart it.";
pub(super) const NATIVE_OWNER: &str = "Open the existing chat in the chat view.";
const RETRY_FRESH: &str = "Try again runs the saved command again from the beginning in this pane.";
const RETRY_RESUME: &str = "Try again resumes the saved chat in this pane.";
/// Retry opens the provider's picker, as recovery does for an agent whose
/// exact conversation cagents couldn't confirm.
fn retry_picker(provider: &str) -> String {
    format!(
        "Try again opens {provider}'s chat picker. cagents couldn't confirm which chat this terminal was last in, so it can't resume it directly."
    )
}
fn retry_after_restoring_picker(provider: &str) -> String {
    format!(
        "Once restoring has finished, Try again opens {provider}'s chat picker in this pane. cagents couldn't confirm which chat this terminal was last in, so it can't resume it directly."
    )
}
fn retry_after_check_picker(provider: &str) -> String {
    format!(
        "Try again checks that it has stopped, then opens {provider}'s chat picker in this pane. cagents couldn't confirm which chat this terminal was last in, so it can't resume it directly."
    )
}
fn retry_blocked_picker(provider: &str) -> String {
    format!(
        "That terminal keeps its work. Once it has stopped, Try again opens {provider}'s chat picker in this pane. cagents couldn't confirm which chat this terminal was last in, so it can't resume it directly."
    )
}
const RETRY_SHELL: &str = "Try again starts a new shell in this pane.";
/// Retry would refuse to start anything, so the pane disables it. The disabled
/// Retry's accessible description repeats this.
pub(super) use crate::terminal::recovery::RETRY_UNAVAILABLE;
/// The same, for the terminal of a worktree's setup commands.
pub(super) const SETUP_RUNS_ONCE: &str = "cagents starts a worktree's setup commands only once. To run them again, open a new terminal and enter `cagents work setup run .`";
/// What to do about setup commands whose terminal didn't open.
const SETUP_NOT_STARTED_GUIDANCE: &str =
    "To run them, open a new terminal and enter `cagents work setup run .`";
const SETUP_NOT_STARTED: &str = "setup_start_failed";
/// The title of a new terminal's pane when the terminal didn't open, naming
/// the device it was to run on.
pub(super) fn creation_title(pane: Option<&str>) -> Cow<'static, str> {
    match (pane, crate::device::selected()) {
        (Some(pane), Some(device)) => format!("Couldn't open {pane} on {}", device.name).into(),
        (Some(pane), None) => format!("Couldn't open {pane}").into(),
        (None, Some(device)) => format!("Couldn't open a terminal on {}", device.name).into(),
        (None, None) => "Couldn't open this terminal".into(),
    }
}

/// Why a new terminal didn't open and what the user can do next. `login_busy`
/// is what a browser sign-in that another one keeps from starting says. Retry
/// may no longer start the commands of a `setup` terminal, so it names the way
/// that does.
pub(super) fn creation_failure(
    reason: &str,
    login_busy: Option<&'static str>,
    setup: bool,
) -> Failure {
    if let Some(message) = login_busy {
        return Failure::Creation {
            incident: uuid::Uuid::new_v4(),
            code: LOGIN_BUSY,
            message: message.into(),
            guidance: None,
        };
    }
    let reason = reason.trim();
    if let Some(path) = missing_folder(reason) {
        return Failure::Creation {
            incident: uuid::Uuid::new_v4(),
            code: "terminal_directory_missing",
            message: format!(
                "The terminal’s folder is missing: {}.",
                bounded_path(Path::new(path))
            ),
            guidance: Some(RESTORE_FOLDER),
        };
    }
    let mut chars = reason.chars();
    let mut sentence = chars
        .next()
        .map(|first| first.to_uppercase().chain(chars).collect::<String>())
        .unwrap_or_else(|| "The background service didn't accept it".into());
    if !sentence.ends_with(['.', '!', '?']) {
        sentence.push('.');
    }
    Failure::Creation {
        incident: uuid::Uuid::new_v4(),
        code: if setup {
            SETUP_NOT_STARTED
        } else {
            "start_failed"
        },
        guidance: if !setup {
            Some("Fix the problem above, then choose Try again.")
        } else if sentence.contains("cagents work setup run") {
            None
        } else {
            Some(SETUP_NOT_STARTED_GUIDANCE)
        },
        message: sentence,
    }
}
/// What Retry launches in place of a terminal.
enum NewTerminal {
    Resume,
    /// The provider's picker, named by its label.
    Picker(&'static str),
    Shell,
    Fresh,
    /// Retry follows a recovery plan that refuses to replay this launch, so it
    /// would start nothing.
    Refused,
}
/// What recovery launches once a terminal's daemon is gone.
fn recovered_terminal(session: &TerminalSession) -> NewTerminal {
    match crate::upgrade::recovery_plan(session) {
        Ok((_, crate::upgrade::RecoveryKind::Exact)) => NewTerminal::Resume,
        Ok((recipe, crate::upgrade::RecoveryKind::Picker)) => NewTerminal::Picker(
            crate::agent::Provider::recognize_launch(&recipe).map_or("the agent", |p| p.label()),
        ),
        Ok((_, crate::upgrade::RecoveryKind::Shell)) => NewTerminal::Shell,
        // Retry reruns the saved command, unless the conversation it names
        // may be one the agent has since left.
        Err(_) if super::terminal_relaunch_plan(session).is_err() => NewTerminal::Refused,
        Err(_) => NewTerminal::Fresh,
    }
}
/// What Retry launches in place of a terminal with no live process.
fn new_terminal(session: &TerminalSession) -> NewTerminal {
    match super::terminal_relaunch_plan(session) {
        Ok(super::Relaunch::Resume) => NewTerminal::Resume,
        Ok(super::Relaunch::Picker(provider)) => NewTerminal::Picker(provider.label()),
        Ok(super::Relaunch::Rerun) if matches!(recovered_terminal(session), NewTerminal::Shell) => {
            NewTerminal::Shell
        }
        Ok(super::Relaunch::Rerun) => NewTerminal::Fresh,
        Err(_) => NewTerminal::Refused,
    }
}
/// Why Retry can't start `session` again.
fn retry_unavailable(session: &TerminalSession) -> &'static str {
    if crate::upgrade::is_worktree_setup_recipe(&session.launch) {
        SETUP_RUNS_ONCE
    } else {
        RETRY_UNAVAILABLE
    }
}
fn new_terminal_consequence(session: &TerminalSession) -> Cow<'static, str> {
    match new_terminal(session) {
        NewTerminal::Resume => RETRY_RESUME.into(),
        NewTerminal::Picker(provider) => retry_picker(provider).into(),
        NewTerminal::Shell => RETRY_SHELL.into(),
        NewTerminal::Fresh => RETRY_FRESH.into(),
        NewTerminal::Refused => retry_unavailable(session).into(),
    }
}
/// What Retry will do once the daemon has restored its terminals. A pane with a
/// live proof can find its terminal among them; one without starts a new one.
fn restoring_consequence(session: &TerminalSession) -> Cow<'static, str> {
    if session.continuity.live_proof().is_some() {
        return RETRY_AFTER_RESTORING.into();
    }
    match new_terminal(session) {
        NewTerminal::Resume => RETRY_AFTER_RESTORING_RESUME.into(),
        NewTerminal::Picker(provider) => retry_after_restoring_picker(provider).into(),
        NewTerminal::Shell => RETRY_AFTER_RESTORING_SHELL.into(),
        NewTerminal::Fresh => RETRY_AFTER_RESTORING_FRESH.into(),
        NewTerminal::Refused => retry_unavailable(session).into(),
    }
}
/// What Retry does for a terminal whose daemon is gone: the plan recovery will
/// actually follow, which is not always the saved command.
fn replacement_consequence(session: &TerminalSession) -> Cow<'static, str> {
    match recovered_terminal(session) {
        NewTerminal::Resume => RETRY_RESUME.into(),
        NewTerminal::Picker(provider) => retry_picker(provider).into(),
        NewTerminal::Shell => RETRY_SHELL.into(),
        NewTerminal::Fresh => RETRY_FRESH.into(),
        NewTerminal::Refused => retry_unavailable(session).into(),
    }
}
/// The same plan, once Retry has established that the process is gone.
fn after_check_consequence(session: &TerminalSession) -> Cow<'static, str> {
    match recovered_terminal(session) {
        NewTerminal::Resume => {
            "Try again checks that it has stopped, then resumes the saved chat in this pane.".into()
        }
        NewTerminal::Picker(provider) => retry_after_check_picker(provider).into(),
        NewTerminal::Shell => {
            "Try again checks that it has stopped, then starts a new shell in this pane.".into()
        }
        NewTerminal::Fresh => {
            "Try again checks that it has stopped, then runs the saved command again from the beginning in this pane.".into()
        }
        NewTerminal::Refused => retry_unavailable(session).into(),
    }
}
/// What Retry will do once the terminal holding this work has stopped.
fn blocked_consequence(session: &TerminalSession) -> Cow<'static, str> {
    match recovered_terminal(session) {
        NewTerminal::Resume => RETRY_BLOCKED_RESUME.into(),
        NewTerminal::Picker(provider) => retry_blocked_picker(provider).into(),
        NewTerminal::Shell => RETRY_BLOCKED_SHELL.into(),
        NewTerminal::Fresh => RETRY_BLOCKED_FRESH.into(),
        NewTerminal::Refused => RETRY_BLOCKED_REFUSED.into(),
    }
}
/// What a pane says once Retry was refused for this missing terminal, when
/// recovery gave no sentence of its own. The state it explained still applies.
fn refused_text(code: &str, consequence: &str) -> String {
    match code {
        "terminal_retired" | "terminal_superseded" | "terminal_directory_missing" => {
            format!("Nothing was started. {consequence}")
        }
        "terminal_daemon_restarted" => RETRY_REFUSED_AFTER_CHECK.to_owned(),
        "terminals_restoring" => RETRY_REFUSED_RESTORING.to_owned(),
        _ => RETRY_REFUSED.to_owned(),
    }
}
fn terminal_notice(pane: Option<&str>, text: &str) -> String {
    match pane {
        Some(pane) => format!("{pane}: {text}"),
        None => text.to_owned(),
    }
}
/// Whether the pane's own sentence explains this failure, so a notice about it
/// can say the same rather than relay the daemon's wording.
fn pane_explains(code: &str) -> bool {
    is_missing_terminal(code)
        || matches!(
            code,
            "terminals_restoring" | "terminal_directory_missing" | PROJECT_CLOSED
        )
}
fn is_missing_terminal(code: &str) -> bool {
    matches!(
        code,
        "terminal_not_hosted"
            | "terminal_retired"
            | "terminal_daemon_restarted"
            | "terminal_moved"
            | "terminal_superseded"
    )
}
fn missing_terminal_consequence(code: &str, session: &TerminalSession) -> Cow<'static, str> {
    match code {
        "terminals_restoring" => restoring_consequence(session),
        "terminal_directory_missing" => RESTORE_FOLDER.into(),
        "terminal_moved" => RECONNECT.into(),
        "terminal_retired" => RETRY_BLOCKED_RETIRED.into(),
        "terminal_superseded" => blocked_consequence(session),
        "terminal_daemon_restarted" => after_check_consequence(session),
        _ if session.continuity.live_proof().is_none() => new_terminal_consequence(session),
        _ => replacement_consequence(session),
    }
}
/// The code of a Codex browser sign-in that another one keeps from starting.
const LOGIN_BUSY: &str = "login_callback_busy";
/// The code of an agent terminal whose working project was closed.
pub(super) const PROJECT_CLOSED: &str = "project_closed";
pub(super) const PROJECT_CLOSED_CONSEQUENCE: &str =
    "Reopen the project to continue this terminal here.";
pub(super) fn project_closed_creation_failure() -> Failure {
    Failure::Creation {
        incident: uuid::Uuid::new_v4(),
        code: PROJECT_CLOSED,
        message: known_failure(PROJECT_CLOSED).1.into(),
        guidance: Some(PROJECT_CLOSED_CONSEQUENCE),
    }
}
fn known_failure(code: &str) -> (&'static str, &'static str) {
    match code {
        "terminal_not_hosted" => ("terminal_not_hosted", "This terminal is no longer running."),
        "terminal_retired" => ("terminal_retired", "This terminal is no longer running."),
        "terminal_daemon_restarted" => (
            "terminal_daemon_restarted",
            "This terminal's background service restarted. Its process may still be running.",
        ),
        "terminal_moved" => ("terminal_moved", "This terminal needs to reconnect."),
        "terminals_restoring" => (
            "terminals_restoring",
            "Terminals are still being restored after Cagents restarted.",
        ),
        "terminal_superseded" => (
            "terminal_superseded",
            "Another running terminal already holds this terminal's work.",
        ),
        "start_failed" => ("start_failed", "The terminal could not be started."),
        SETUP_NOT_STARTED => (
            SETUP_NOT_STARTED,
            "The worktree's setup commands didn't start.",
        ),
        "terminal_directory_missing" => (
            "terminal_directory_missing",
            "This terminal's folder is missing.",
        ),
        PROJECT_CLOSED => (PROJECT_CLOSED, "This agent's project is closed."),
        LOGIN_BUSY => (LOGIN_BUSY, account::login::PORT_BUSY),
        "runtime_hydration_failed" => (
            "runtime_hydration_failed",
            "The terminal could not be restored.",
        ),
        "runtime_failed" => ("runtime_failed", "The terminal connection is unavailable."),
        _ => (
            "terminal_unavailable",
            "The terminal is unavailable. Try again to reconnect or restart it.",
        ),
    }
}
/// Copy only structured fields. Never include backend error text or the launch
/// command, environment, resume token, input, output, or saved transcript path.
/// `~` is the home of the computer the terminal runs on, the device's in a
/// device window, so the directory names Retry's target unambiguously.
fn bounded_path(path: &Path) -> String {
    bounded_path_text(&display_path(path))
}

fn bounded_path_text(text: &str) -> String {
    text.chars().filter(|c| !c.is_control() && !matches!(*c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}')).take(240).collect()
}
impl Details {
    /// Whether another terminal or the daemon stands in Retry's way for now.
    fn retry_is_blocked(&self) -> bool {
        matches!(self.code, "terminal_retired" | "terminal_superseded")
    }
    /// Whether what the pane said rules out a launch from this press, or only
    /// explained the last attempt.
    fn expects_no_launch(&self) -> bool {
        self.retry_refusal.is_some()
            || matches!(
                self.consequence.as_ref(),
                RETRY_REFUSED | RETRY_UNAVAILABLE | SETUP_RUNS_ONCE
            )
            || self.retry_is_blocked()
    }
    fn attempt_title(&self) -> &'static str {
        if self.code == CONSOLE_DISCONNECTED.0 {
            "Reconnecting console…"
        } else if self.expects_no_launch() || self.code == "terminals_restoring" {
            "Checking terminal…"
        } else {
            "Launching terminal…"
        }
    }
    fn attempt_caption(&self) -> &str {
        if self.code == CONSOLE_DISCONNECTED.0 {
            "The agent keeps running meanwhile."
        } else if self.code == "terminals_restoring" {
            // What it will do once restoring has finished isn't known yet.
            "Checking whether restoring has finished."
        } else if self.expects_no_launch() {
            "Trying again."
        } else {
            &self.consequence
        }
    }
    fn capture(session: &TerminalSession, residency: Option<&Residency>) -> Self {
        Self::capture_context(session, residency, false)
    }
    fn capture_failure(session: &TerminalSession, residency: Option<&Residency>) -> Self {
        Self::capture_context(session, residency, true)
    }
    fn capture_context(
        session: &TerminalSession,
        residency: Option<&Residency>,
        failed: bool,
    ) -> Self {
        let typed = match &session.continuity {
            TerminalContinuity::Failed { typed_error, .. } => Some(typed_error.code.as_str()),
            _ => match residency {
                Some(Residency::Failed { typed_error, .. }) => Some(typed_error.code.as_str()),
                _ => None,
            },
        };
        let exit = match &session.continuity {
            TerminalContinuity::Exited { last_exit } => Some(last_exit.clone()),
            // RelaunchAvailable retains the previous process's exit for
            // continuity. A failed new launch must not attribute it to the
            // new terminal identity.
            TerminalContinuity::RelaunchAvailable { last_exit, .. } if !failed => last_exit.clone(),
            _ => None,
        };
        let (code, message) = if let Some(typed) = typed {
            known_failure(typed)
        } else if exit.is_some() {
            ("process_ended", "The terminal process has ended.")
        } else {
            known_failure(typed.unwrap_or(""))
        };
        let consequence = if pane_explains(code) {
            missing_terminal_consequence(code, session)
        } else if session.continuity.live_proof().is_some() {
            RECONNECT.into()
        } else {
            new_terminal_consequence(session)
        };
        Self {
            incident: None,
            code,
            message,
            terminal: session.id,
            cwd: bounded_path(&session.launch.working_directory),
            worktree: None,
            exit,
            consequence,
            retry_refusal: None,
        }
    }
    fn copy_text(&self) -> String {
        let mut text = format!(
            "Code: {}\nMessage: {}\nTerminal: {}\nDirectory: {}\nNext: {}",
            self.code,
            self.message,
            self.terminal,
            self.cwd,
            self.retry_refusal.as_deref().unwrap_or(&self.consequence)
        );
        if let Some(worktree) = self.worktree {
            text.push_str(&format!("\nWorktree: {worktree}"));
        }
        if let Some(exit) = &self.exit {
            if let Some(code) = exit.code {
                text.push_str(&format!("\nExit status: {code}"));
            }
            if let Some(signal) = exit.signal.as_deref() {
                let signal = match signal {
                    "SIGTERM"
                    | "SIGKILL"
                    | "SIGINT"
                    | "SIGHUP"
                    | "SIGQUIT"
                    | "SIGABRT"
                    | "SIGSEGV"
                    | "SIGPIPE"
                    | "Killed"
                    | "Terminated"
                    | "Hangup"
                    | "Interrupt"
                    | "Quit"
                    | "Aborted"
                    | "Segmentation fault"
                    | "Broken pipe"
                    | "Stopped"
                    | "Bus error"
                    | "Floating point exception" => signal,
                    _ => "Unspecified signal",
                };
                text.push_str(&format!("\nSignal: {signal}"));
            }
            if exit.occurred_at_unix_ms > 0 {
                text.push_str(&format!(
                    "\nEnded at (Unix milliseconds): {}",
                    exit.occurred_at_unix_ms
                ));
            }
        }
        text
    }
}

#[derive(Debug, Clone)]
struct Probe {
    activation: Option<DiagnosticIntent>,
    operation: uuid::Uuid,
    session: TerminalSession,
    saved_context: Option<(uuid::Uuid, PathBuf)>,
    available: bool,
    /// Whether the last probe to end couldn't reach the device the transcript
    /// is on.
    unreachable: bool,
    /// Whether the last probe to end reached the device, which didn't answer in
    /// time.
    /// The transcript may well be there, so the person may try to open it.
    unanswered: bool,
    pending: bool,
    retry_at: Instant,
    /// Consecutive probes that found the transcript unavailable.
    failures: u32,
}
/// The wait before probing an unavailable transcript again. It doubles with
/// each consecutive failure, up to [`PROBE_RETRY_MAX`].
const PROBE_RETRY_BASE: Duration = Duration::from_secs(10);
const PROBE_RETRY_MAX: Duration = Duration::from_secs(5 * 60);
/// Consecutive failures that arm a timer of their own. Later retries wait for
/// another full update, so an idle app with a lost transcript goes quiet.
const PROBE_RETRY_TIMERS: u32 = 5;
/// How long a device has to say whether it has a transcript, from connecting
/// to its answer. The pane has no button for the folder meanwhile, and a link
/// that hangs would keep it without one for as long as any other request takes.
const DEVICE_CHECK_LIMIT: Duration = Duration::from_secs(10);
impl Probe {
    /// Records what `result` says about the device the transcript is on.
    fn note_device(&mut self, result: &Result<(), transcript_location::Unavailable>) {
        use transcript_location::Unavailable;
        self.unreachable = *result == Err(Unavailable::DeviceUnreachable);
        self.unanswered = *result == Err(Unavailable::DeviceSilent);
    }

    /// Whether the person waits for this probe. One that asks again on its own
    /// after a device was too slow leaves the folder theirs to try meanwhile.
    fn checking(&self) -> bool {
        self.pending && (self.activation.is_some() || !self.unanswered)
    }

    /// Records that the transcript is unavailable and schedules the next
    /// probe. Answers when to wake for it, if it warrants its own timer.
    fn unavailable(&mut self, now: Instant) -> Option<Instant> {
        self.available = false;
        self.pending = false;
        self.failures = self.failures.saturating_add(1);
        let doublings = (self.failures - 1).min(16);
        self.retry_at = now
            + PROBE_RETRY_BASE
                .saturating_mul(1 << doublings)
                .min(PROBE_RETRY_MAX);
        (self.failures <= PROBE_RETRY_TIMERS).then_some(self.retry_at)
    }
}
#[derive(Debug, Clone)]
struct Attempt {
    operation: uuid::Uuid,
    details: Details,
}
#[derive(Default)]
pub(super) struct State {
    probes: HashMap<CardId, Probe>,
    attempts: HashMap<CardId, Attempt>,
    outstanding: HashMap<uuid::Uuid, CardId>,
}

impl State {
    /// The terminals' transcript probes, for the projection check.
    #[cfg(any(test, feature = "development"))]
    pub(super) fn projection_view(&self) -> String {
        super::projection_oracle::sorted_entries(&self.probes)
    }
}
#[derive(Clone)]
pub struct Permit(Arc<Mutex<Option<Located>>>);
/// Where a terminal's transcript was found, fresh for one activation.
pub enum Located {
    /// On this computer, validated and opened in its file manager.
    Here(transcript_location::ValidatedTranscript),
    /// This file in this folder on a device window's device, which Device
    /// files shows.
    Device { folder: PathBuf, name: String },
}
impl std::fmt::Debug for Permit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ValidatedTranscriptPermit")
    }
}
/// The terminal and incident whose diagnostics were on screen.
#[derive(Debug, Clone)]
pub struct DiagnosticIntent {
    source: super::terminal_end_ui::TerminalSource,
    incident: Option<uuid::Uuid>,
    code: &'static str,
    exit: Option<crate::model::TerminalExit>,
}

impl PartialEq for DiagnosticIntent {
    fn eq(&self, other: &Self) -> bool {
        self.source == other.source
            && self.incident == other.incident
            && (self.incident.is_some() || (self.code == other.code && self.exit == other.exit))
    }
}
impl Eq for DiagnosticIntent {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptIntent {
    diagnostic: DiagnosticIntent,
    operation: uuid::Uuid,
}

impl TranscriptIntent {
    pub(super) fn card(&self) -> CardId {
        self.diagnostic.source.card
    }
}

#[derive(Debug, Clone)]
pub enum Action {
    Copy(Box<DiagnosticIntent>),
    /// A new shell beside a pane that can't restart.
    NewTerminal(CardId),
    /// Reopen the closed working project of a failed agent terminal, then retry.
    ReopenProject(CardId),
    Reveal(Box<TranscriptIntent>),
    Probed {
        card: CardId,
        operation: uuid::Uuid,
        result: Result<(), transcript_location::Unavailable>,
    },
    Prepared {
        card: CardId,
        operation: uuid::Uuid,
        result: Result<Permit, transcript_location::Unavailable>,
    },
    Revealed {
        card: CardId,
        operation: uuid::Uuid,
        result: Result<(), transcript_location::Unavailable>,
    },
    /// The desktop took a transcript's folder and then failed to show it,
    /// maybe long after, since it can ask which application to use.
    RevealFailed(CardId, transcript_location::Unavailable),
    RetryFinished {
        card: CardId,
        operation: uuid::Uuid,
        terminal: TerminalId,
        result: Result<Box<StartedTerminal>, String>,
    },
    /// An unavailable probe's retry time has come. Handling it runs the
    /// update's transcript probe stage, which probes again.
    ProbeRetryDue,
}
impl Action {
    /// Whether handling the action changes nothing but a transcript probe,
    /// so the update projects only the probe stage
    /// (`Projection::TranscriptProbes`).
    pub(super) fn only_touches_probes(&self) -> bool {
        matches!(self, Self::Probed { .. } | Self::ProbeRetryDue)
    }

    pub(super) fn is_user_action(&self) -> bool {
        matches!(
            self,
            Self::Copy(_) | Self::Reveal(_) | Self::NewTerminal(_) | Self::ReopenProject(_)
        )
    }
}
/// Reveals `transcript`, reporting it handed over as soon as the desktop takes
/// it and a failure to show it whenever that comes.
fn reveal(
    card: CardId,
    operation: uuid::Uuid,
    transcript: transcript_location::ValidatedTranscript,
) -> impl cosmic::iced::futures::Stream<Item = Action> {
    use cosmic::iced::futures::SinkExt;
    cosmic::iced::stream::channel(1, async move |mut output| {
        let (result, handoff) = match crate::file_manager::reveal_transcript(transcript).await {
            Ok(handoff) => (Ok(()), Some(handoff)),
            Err(error) => (Err(error), None),
        };
        let revealed = Action::Revealed {
            card,
            operation,
            result,
        };
        if output.send(revealed).await.is_err() {
            return;
        }
        if let Some(handoff) = handoff
            && let Err(error) = handoff.settled().await
        {
            let _ = output.send(Action::RevealFailed(card, error)).await;
        }
    })
}
/// Probes are retried by the update tail, which runs only for messages that
/// may change what it reads; this message brings it at the retry time.
fn probe_retry_timer(at: Instant) -> Task<Message> {
    #[cfg(test)]
    tests::ARMED.with(|armed| armed.borrow_mut().push(at));
    cosmic::task::future(async move {
        tokio::time::sleep_until(at.into()).await;
        Message::TerminalFailure(Action::ProbeRetryDue)
    })
}
/// The receipt to open a terminal's transcript with. `None` means the daemon
/// answered and lists no such identity, whether it restarted or the work moved
/// to a new one, so the only transcript left is that identity's own file. A
/// listed identity keeps its receipt requirement.
fn listed_transcript(
    session: &TerminalSession,
    descriptors: Vec<crate::terminal::ipc::TerminalDescriptor>,
) -> Result<Option<TranscriptMetadata>, transcript_location::Unavailable> {
    if !descriptors
        .iter()
        .any(|descriptor| descriptor.session.id == session.id)
    {
        return Ok(None);
    }
    descriptors
        .into_iter()
        .find(|descriptor| {
            descriptor.session.id == session.id && descriptor.session.launch == session.launch
        })
        .and_then(|descriptor| descriptor.transcript)
        .map(Some)
        .ok_or(transcript_location::Unavailable::MetadataMissing)
}
/// Where `session`'s transcript is now, on the computer it ran on.
fn fresh_location(
    endpoint: super::device_keys::PaneEndpoint,
    session: &TerminalSession,
    saved_socket: Option<&Path>,
) -> Result<Located, transcript_location::Unavailable> {
    let endpoint = endpoint.map_err(|_| transcript_location::Unavailable::MetadataMissing)?;
    if endpoint.is_remote() {
        // Device files browses the window's primary device alone, so another
        // device's folder would open on the wrong computer.
        if endpoint != crate::device::registry().primary() {
            return Err(transcript_location::Unavailable::OnAnotherComputer);
        }
        let deadline = Instant::now() + DEVICE_CHECK_LIMIT;
        device_transcript_folder(endpoint, session, saved_socket, deadline)
            .map(|(folder, name)| Located::Device { folder, name })
    } else {
        fresh_transcript(endpoint, session, saved_socket).map(Located::Here)
    }
}

/// The folder and name of `session`'s transcript on a device window's device,
/// where its saved path names them. The device lists that folder, which is
/// what Device files shows, and the transcript must be a plain file there.
/// This computer can't check the device's file modes as it checks its own,
/// and needn't: Device files shows the device user only what they can read.
/// A device that hasn't answered by `deadline` is given up on.
fn device_transcript_folder(
    endpoint: crate::device::DeviceEndpoint,
    session: &TerminalSession,
    saved_socket: Option<&Path>,
    deadline: Instant,
) -> Result<(PathBuf, String), transcript_location::Unavailable> {
    use crate::control::ControlError;
    use transcript_location::Unavailable;
    let (folder, name) = device_transcript(session)?;
    // The bridge that never starts the device's daemon, as for every check.
    let socket = match saved_socket {
        Some(socket) => socket.to_path_buf(),
        None => endpoint.existing_socket_path().map_err(|error| {
            // A device that answers with another version, or whose
            // background service is stopped, isn't away.
            if crate::device::incompatible(&error).is_some() || endpoint.existing_daemon_missing() {
                Unavailable::MetadataMissing
            } else {
                Unavailable::DeviceUnreachable
            }
        })?,
    };
    let listed = ControlClient::connect_before(&socket, deadline).and_then(|mut client| {
        let paged = client.protocol() >= crate::terminal_ipc::DIRECTORY_PAGE_PROTOCOL;
        client.device_operation_until(transcript_listing(folder.clone(), &name, paged), deadline)
    });
    match &listed {
        Ok(_)
        | Err(
            ControlError::Remote { .. }
            | ControlError::ConnectionRejected { .. }
            | ControlError::UnsupportedVersion { .. },
        ) => {}
        Err(_) if endpoint.existing_daemon_missing() => {}
        Err(error) if crate::control::is_timeout_error(error) => {
            return Err(Unavailable::DeviceSilent);
        }
        Err(_) => return Err(Unavailable::DeviceUnreachable),
    }
    if lists_transcript(listed, &name) {
        Ok((folder, name))
    } else {
        Err(Unavailable::MetadataMissing)
    }
}

/// The folder and file name of `session`'s saved transcript, which its
/// identity names.
fn device_transcript(
    session: &TerminalSession,
) -> Result<(PathBuf, String), transcript_location::Unavailable> {
    use transcript_location::Unavailable;
    let path = session
        .transcript_path
        .as_deref()
        .ok_or(Unavailable::NothingSaved)?;
    let name = format!("{}.log", session.id);
    match path.parent() {
        Some(folder) if path.is_absolute() && path.file_name() == Some(name.as_ref()) => {
            Ok((folder.to_owned(), name))
        }
        _ => Err(Unavailable::UnsafeStorage),
    }
}

/// The listing that shows whether `folder` has `name`. A device that lists a
/// page at a time is asked for the page that starts at `name`, since a folder
/// of saved transcripts outgrows the one listing an older device answers with.
fn transcript_listing(
    folder: PathBuf,
    name: &str,
    paged: bool,
) -> crate::device_service::Operation {
    use crate::device_service::Operation;
    if !paged {
        return Operation::List { path: folder };
    }
    // `name` without its last letter sorts just ahead of it.
    let mut before = name.to_owned();
    before.pop();
    Operation::ListPage {
        path: folder,
        after: Some(before),
    }
}

/// Whether the device listed the transcript `name` as a plain file.
fn lists_transcript(
    listed: Result<crate::device_service::Reply, crate::control::ControlError>,
    name: &str,
) -> bool {
    use crate::device_service::Reply;
    matches!(listed, Ok(Reply::Directory { entries, .. } | Reply::DirectoryPage { entries, .. })
        if entries.iter().any(|entry| entry.name == name && !entry.directory && !entry.symlink))
}

fn fresh_transcript(
    endpoint: crate::device::DeviceEndpoint,
    session: &TerminalSession,
    saved_socket: Option<&Path>,
) -> Result<transcript_location::ValidatedTranscript, transcript_location::Unavailable> {
    use transcript_location::Unavailable;
    // Connecting to the existing control socket never starts or repairs a host.
    let socket = match saved_socket {
        Some(socket) => socket.to_path_buf(),
        None => endpoint
            .socket_path()
            .map_err(|_| Unavailable::MetadataMissing)?,
    };
    // With no daemon answering, nothing can vouch for another location, and a
    // file named for this identity is what its terminal left behind.
    let descriptors = ControlClient::connect(&socket).and_then(|mut client| client.list());
    let Ok(descriptors) = descriptors else {
        return transcript_location::open_without_host(session.id);
    };
    match listed_transcript(session, descriptors)? {
        Some(metadata) => transcript_location::open(session.id, &metadata),
        None => transcript_location::open_without_host(session.id),
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct TerminalDiagnosticsProps {
    pub(super) diagnostic: Option<DiagnosticIntent>,
    pub(super) unanswered: bool,
    /// What keeps the device that has the transcript from saying more of it.
    pub(super) device: Option<String>,
    pub(super) transcript: Option<TranscriptIntent>,
}

/// What opens the transcript folder once its device was too slow to say
/// whether it has the transcript.
const TRY_UNANSWERED: &str = "No answer in time. Try again";

/// Opens the folder of `card`'s transcript. A pane without one to open draws
/// no button for it.
fn transcript_folder(
    card: CardId,
    intent: Option<Box<TranscriptIntent>>,
    unanswered: bool,
    message: impl FnOnce(Box<TranscriptIntent>) -> Message,
) -> Option<Element<'static, Message>> {
    let intent = intent?;
    let label = if unanswered {
        TRY_UNANSWERED
    } else {
        "Open transcript folder"
    };
    Some(crate::ui_controls::owned(
        intent.clone(),
        crate::ui_controls::icon_button(Icon::Folder, label)
            .id(card_control_id(card, "failure.folder"))
            .on_press(message(intent)),
    ))
}

/// What a card says of a device that is away, or that `unanswered` when asked
/// for the transcript.
fn device_without_transcript(unanswered: bool) -> String {
    let name = crate::device::selected().map(|device| device.name.as_str());
    if unanswered {
        let name = name.unwrap_or("The device");
        format!("{name} took too long to look for the transcript.")
    } else {
        let name = name.unwrap_or("the device");
        format!("Can't reach {name} to find the transcript.")
    }
}

/// Which end of its row a pane's diagnostics are held at.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum DiagnosticsEnd {
    Leading,
    Trailing,
}

/// What a pane offers about how its terminal ended. The folder stands at the
/// end that moves, so finding a transcript shifts no button.
pub(super) fn terminal_diagnostic_controls_view(
    card: CardId,
    props: &TerminalDiagnosticsProps,
    held: DiagnosticsEnd,
) -> Element<'static, Message> {
    let intent = props.diagnostic.clone().map(Box::new);
    let copy = crate::ui_controls::icon_button(Icon::Copy, "Copy details")
        .id(card_control_id(card, "failure.copy"))
        .on_press_maybe(
            intent
                .clone()
                .map(|intent| Message::TerminalFailure(Action::Copy(intent))),
        );
    let copy = crate::ui_controls::owned(intent, copy);
    let folder = transcript_folder(
        card,
        props.transcript.clone().map(Box::new),
        props.unanswered,
        |intent| Message::TerminalFailure(Action::Reveal(intent)),
    );
    let row = widget::row::with_capacity(2);
    match held {
        DiagnosticsEnd::Leading => row.push(copy).push_maybe(folder),
        DiagnosticsEnd::Trailing => row.push_maybe(folder).push(copy),
    }
    .spacing(space::XXS)
    .align_y(Alignment::Center)
    .into()
}

impl Cagents {
    pub(super) fn terminal_details(&self, card: CardId) -> Option<Details> {
        let mut details = self.recorded_terminal_details(card)?;
        if self.disconnected_console(card).is_some() {
            (details.code, details.message) = CONSOLE_DISCONNECTED;
            details.consequence = RETRY_CONSOLE.into();
            details.retry_refusal = None;
        }
        Some(details)
    }
    fn recorded_terminal_details(&self, card: CardId) -> Option<Details> {
        let state = self
            .card_state(card)
            .filter(|state| state.existence.is_open())?;
        let CardKind::Terminal(session) = &state.kind else {
            return None;
        };
        if let Some(CardRuntime::Failed(Failure::Terminal(details))) = self.cards.get(&card)
            && details.terminal == session.id
            && details.cwd == bounded_path(&session.launch.working_directory)
        {
            return Some((**details).clone());
        }
        if let Some(CardRuntime::Failed(Failure::Creation {
            incident,
            code,
            guidance,
            ..
        })) = self.cards.get(&card)
        {
            let mut details = self.capture_terminal_details(card, true)?;
            (details.code, details.message) = known_failure(code);
            if details.code == LOGIN_BUSY {
                details.message = self.browser_sign_in_busy(card);
            }
            details.incident = Some(*incident);
            if let Some(guidance) = guidance {
                details.consequence = Cow::Borrowed(guidance);
            } else if *code == SETUP_NOT_STARTED {
                details.consequence = SETUP_NOT_STARTED_GUIDANCE.into();
            }
            return Some(details);
        }
        self.capture_terminal_details(card, false)
    }
    fn capture_terminal_details(&self, card: CardId, failed: bool) -> Option<Details> {
        let state = self
            .card_state(card)
            .filter(|state| state.existence.is_open())?;
        let CardKind::Terminal(session) = &state.kind else {
            return None;
        };
        let mut details = if failed {
            Details::capture_failure(session, Some(self.residency(card)))
        } else {
            Details::capture(session, Some(self.residency(card)))
        };
        if self.pending_terminal_reservation(card).is_some() {
            // Retry completes the accepted start, reusing its worker when it
            // exists. A pending recipe is not a fresh relaunch instruction.
            details.consequence = RETRY_PENDING.into();
        } else if self.completed_terminal_has_native_owner(card) {
            details.consequence = NATIVE_OWNER.into();
        }
        // An explicitly filed card can name its known worktree. A launch
        // directory alone does not invent ownership or a diagnostic identity.
        if let Some(scope) = self.durable.card_scopes.get(&card) {
            details.worktree = self.worktree_at(scope).map(|key| key.worktree_id);
        }
        Some(details)
    }
    pub(super) fn terminal_failure_payload(&self, card: CardId, generic: String) -> Failure {
        // A new failure captures current state before the generic residency
        // transition. The view can subsequently reuse that bounded record.
        let Some(mut details) = self.capture_terminal_details(card, true) else {
            return generic.into();
        };
        // Captured before the residency records this failure, so the capture
        // above cannot have seen the code and promises a reconnect.
        if let Some(code) = missing_terminal_code(&generic) {
            (details.code, details.message) = known_failure(code);
            if let Some(CardKind::Terminal(session)) =
                self.card_state(card).map(|state| &state.kind)
                && !self.completed_terminal_has_native_owner(card)
            {
                details.consequence = missing_terminal_consequence(code, session);
            }
        }
        if self.card_state(card).is_some_and(|state| matches!(&state.kind, CardKind::Terminal(session) if account::login::is_codex_browser(&session.launch)))
            && account::login::callback_failed(&generic)
        {
            // This fixed explanation is also the existing sign-in recovery
            // classifier's contract. Keep that behavior without keeping the
            // backend string that happened to report the known port failure.
            details.code = LOGIN_BUSY;
            details.message = self.browser_sign_in_busy(card);
        }
        if crate::workspace_model::refused_for_closed_project(&generic)
            && self.closed_terminal_agent_project(card).is_some()
        {
            (details.code, details.message) = known_failure(PROJECT_CLOSED);
            details.consequence = PROJECT_CLOSED_CONSEQUENCE.into();
        }
        // Recovery's own sentence is written for the reader and can name the
        // process in the way, whether they pressed Retry or the window started
        // the terminal by itself. Any other error stays out of the pane.
        details.retry_refusal =
            super::daemon_recovery::is_retry_refusal(&generic).then_some(generic);
        details.incident = Some(uuid::Uuid::new_v4());
        Failure::Terminal(Box::new(details))
    }
    fn diagnostic_intent(&self, card: CardId) -> Option<DiagnosticIntent> {
        let source = super::terminal_end_ui::TerminalSource::current(self, card)?;
        let details = self.terminal_details(card)?;
        Some(DiagnosticIntent {
            source,
            incident: details.incident,
            code: details.code,
            exit: details.exit,
        })
    }

    fn diagnostic_is_current(&self, intent: &DiagnosticIntent) -> bool {
        self.diagnostic_intent(intent.source.card).as_ref() == Some(intent)
    }

    fn transcript_intent(&self, card: CardId) -> Option<TranscriptIntent> {
        let probe = self.terminal_failure.probes.get(&card)?;
        if probe.checking()
            || !(probe.available || probe.unanswered)
            || !self.probe_current(card, probe.operation)
        {
            return None;
        }
        Some(TranscriptIntent {
            diagnostic: self.diagnostic_intent(card)?,
            operation: probe.operation,
        })
    }

    fn probe_current(&self, card: CardId, operation: uuid::Uuid) -> bool {
        self.terminal_failure.probes.get(&card).is_some_and(|probe| {
                probe.operation == operation
                    && probe.activation.as_ref().is_none_or(|intent| self.diagnostic_is_current(intent))
                    && (self.saved_terminal_current(card).is_none() || probe.saved_context.is_some())
                    && probe.saved_context == self.saved_terminal_transcript_context(card)
                    && self.card_state(card).is_some_and(|state| {
                        state.existence.is_open()
                            && matches!(&state.kind, CardKind::Terminal(session)
                                if if probe.saved_context.is_some() {
                                    session == &probe.session
                                } else {
                                    session.id == probe.session.id && session.launch == probe.session.launch
                                })
                    })
            })
    }
    fn terminal_creation_without_transcript(&self, card: CardId) -> bool {
        // A worker might have started before a generic attachment error
        // reached this window. Only these refusals prove no launch ran.
        self.shared_views.refused_creations.contains_key(&card)
            || matches!(
                self.cards.get(&card),
                Some(CardRuntime::Failed(Failure::Creation {
                    code: "terminal_directory_missing" | PROJECT_CLOSED,
                    ..
                }))
            )
    }

    /// The closed working project `(repository, directory)` of an open agent
    /// running in terminal `card`, if any.
    pub(super) fn closed_terminal_agent_project(&self, card: CardId) -> Option<(PathBuf, PathBuf)> {
        let CardKind::Terminal(session) = &self.card_state(card)?.kind else {
            return None;
        };
        let agent = self.open_terminal_agent(card, session)?;
        let repository = &agent.spec.target.repository;
        self.workspace_model
            .closed_projects
            .contains(repository)
            .then(|| (repository.clone(), agent.spec.target.directory.clone()))
    }

    /// Whether `card` is a failed agent terminal refused because its working
    /// project is closed (so its primary recovery action is **Reopen project**).
    pub(super) fn terminal_closed_project(&self, card: CardId) -> bool {
        let is_closed_failure = match self.cards.get(&card) {
            Some(CardRuntime::Failed(Failure::Terminal(details))) => details.code == PROJECT_CLOSED,
            Some(CardRuntime::Failed(Failure::Creation { code, .. })) => *code == PROJECT_CLOSED,
            _ => false,
        };
        is_closed_failure && self.closed_terminal_agent_project(card).is_some()
    }

    /// Looks again at once for the transcripts a device was too far away to
    /// say anything about, now that it answers.
    pub(super) fn device_transcripts_returned(&mut self) {
        self.terminal_failure
            .probes
            .retain(|_, probe| probe.checking() || !(probe.unreachable || probe.unanswered));
    }

    pub(super) fn terminal_transcript_probes(&mut self) -> Task<Message> {
        let sessions: HashMap<_, _> = self
            .durable
            .cards
            .iter()
            .filter(|state| state.existence.is_open())
            .filter(|state| {
                matches!(
                    self.cards.get(&state.id),
                    Some(CardRuntime::Failed(Failure::Terminal(_)) | CardRuntime::Completed)
                ) || (self.terminal_creation_failed(state.id)
                    && !self.terminal_creation_without_transcript(state.id))
                    || self.ended_terminal(state.id).is_some()
                    || self.saved_terminal_diagnostics_allowed(state.id)
            })
            .filter_map(|state| {
                if let CardKind::Terminal(session) = &state.kind {
                    Some((state.id, session))
                } else {
                    None
                }
            })
            .collect();
        self.terminal_failure.probes.retain(|card, probe| {
            sessions.get(card).is_some_and(|session| {
                session.id == probe.session.id && session.launch == probe.session.launch
            })
        });
        let mut tasks = Vec::new();
        for (card, session) in sessions {
            let saved_context = self.saved_terminal_transcript_context(card);
            if self
                .terminal_failure
                .probes
                .get(&card)
                .is_some_and(|probe| {
                    probe.saved_context != saved_context
                        || probe
                            .activation
                            .as_ref()
                            .is_some_and(|intent| !self.diagnostic_is_current(intent))
                        || (saved_context.is_some() && &probe.session != session)
                })
            {
                self.terminal_failure.probes.remove(&card);
            }
            if self.workspace.visibility(card) != Some(VisibilityClass::Visible) {
                continue;
            }
            if self
                .terminal_failure
                .probes
                .get(&card)
                .is_some_and(|probe| {
                    probe.pending || probe.available || Instant::now() < probe.retry_at
                })
            {
                continue;
            }
            let session = session.clone();
            let operation = uuid::Uuid::new_v4();
            // A retry keeps counting the failures before it. What is known of
            // the device stands until it ends, so its line on the card doesn't
            // come and go, and the folder of a slow one stays open to try.
            let (failures, unreachable, unanswered) = self
                .terminal_failure
                .probes
                .get(&card)
                .map_or((0, false, false), |probe| {
                    (probe.failures, probe.unreachable, probe.unanswered)
                });
            let probe = Probe {
                activation: None,
                operation,
                session: session.clone(),
                saved_context: saved_context.clone(),
                available: false,
                unreachable,
                unanswered,
                pending: true,
                retry_at: Instant::now(),
                failures,
            };
            self.terminal_failure.probes.insert(card, probe);
            let endpoint = self.card_endpoint(card);
            tasks.push(cosmic::task::future(async move {
                let result = tokio::task::spawn_blocking(move || {
                    fresh_location(
                        endpoint,
                        &session,
                        saved_context.as_ref().map(|(_, socket)| socket.as_path()),
                    )
                    .map(drop)
                })
                .await
                .unwrap_or(Err(transcript_location::Unavailable::MetadataMissing));
                Message::TerminalFailure(Action::Probed {
                    card,
                    operation,
                    result,
                })
            }));
        }
        Task::batch(tasks)
    }
    pub(super) fn terminal_diagnostic_summary(&self, card: CardId) -> Option<Element<'_, Message>> {
        let details = self.terminal_details(card)?;
        let next = details
            .retry_refusal
            .clone()
            .unwrap_or_else(|| details.consequence.to_string());
        // The failure's code and the terminal's and worktree's IDs are for a
        // report, so Copy details carries them; the pane shows where it ran.
        Some(
            widget::column![
                design::body(next),
                design::caption(format!("Directory: {}", details.cwd)),
            ]
            .spacing(space::XS)
            .into(),
        )
    }
    pub(super) fn terminal_diagnostics_props(&self, card: CardId) -> TerminalDiagnosticsProps {
        TerminalDiagnosticsProps {
            diagnostic: self.diagnostic_intent(card),
            unanswered: self
                .terminal_failure
                .probes
                .get(&card)
                .is_some_and(|probe| probe.unanswered),
            device: self.transcript_device_notice(card),
            transcript: self.located_transcript(card),
        }
    }

    /// Why `card` offers no transcript, or only to try for it: its device can't
    /// be reached, or didn't answer in time.
    pub(super) fn transcript_device_notice(&self, card: CardId) -> Option<String> {
        let probe = self.terminal_failure.probes.get(&card)?;
        ((probe.unreachable || probe.unanswered)
            && !self.terminal_creation_without_transcript(card))
        .then(|| device_without_transcript(probe.unanswered))
    }

    #[cfg(test)]
    pub(super) fn seed_pending_transcript_probe_for_test(
        &mut self,
        card: CardId,
        session: &TerminalSession,
    ) -> uuid::Uuid {
        let operation = uuid::Uuid::new_v4();
        let failures = self
            .terminal_failure
            .probes
            .get(&card)
            .map_or(0, |probe| probe.failures);
        self.terminal_failure.probes.insert(
            card,
            Probe {
                activation: None,
                operation,
                session: session.clone(),
                saved_context: None,
                available: false,
                unreachable: false,
                unanswered: false,
                pending: true,
                retry_at: Instant::now(),
                failures,
            },
        );
        operation
    }

    pub(super) fn terminal_diagnostic_controls(&self, card: CardId) -> Element<'static, Message> {
        terminal_diagnostic_controls_view(
            card,
            &self.terminal_diagnostics_props(card),
            DiagnosticsEnd::Leading,
        )
    }

    /// The transcript `card` can open, unless its terminal never ran.
    fn located_transcript(&self, card: CardId) -> Option<TranscriptIntent> {
        (!self.terminal_creation_without_transcript(card))
            .then(|| self.transcript_intent(card))
            .flatten()
    }

    pub(super) fn terminal_transcript_control(
        &self,
        card: CardId,
        message: impl FnOnce(Box<TranscriptIntent>) -> Message,
    ) -> Option<Element<'static, Message>> {
        transcript_folder(
            card,
            self.located_transcript(card).map(Box::new),
            self.terminal_failure
                .probes
                .get(&card)
                .is_some_and(|probe| probe.unanswered),
            message,
        )
    }

    pub(super) fn terminal_runtime_claims(&self, terminal: TerminalId) -> bool {
        self.durable.cards.iter().filter(|state| state.existence.is_open()).any(|state| match &state.kind {
            CardKind::Terminal(session) if session.id == terminal => {
                matches!(self.cards.get(&state.id), Some(CardRuntime::Terminal(_))) || self.terminal_retry_pending(state.id)
            }
            CardKind::Chat(session) if session.id == terminal => {
                matches!(self.cards.get(&state.id), Some(CardRuntime::Chat(runtime)) if runtime.session.id == terminal)
            }
            _ => false,
        })
    }
    /// A notice about a failure its pane explains reads as the pane does, not
    /// as the reason recovery recorded, and names the pane, because the notice
    /// log is shared by every pane.
    pub(super) fn missing_terminal_notice(&self, card: CardId) -> Option<String> {
        match self.cards.get(&card) {
            Some(CardRuntime::Failed(Failure::Terminal(_)))
                if self.disconnected_console(card).is_some() =>
            {
                Some(terminal_notice(
                    self.notice_pane_name(card).as_deref(),
                    CONSOLE_DISCONNECTED.1,
                ))
            }
            Some(CardRuntime::Failed(Failure::Terminal(details)))
                if pane_explains(details.code) =>
            {
                Some(terminal_notice(
                    self.notice_pane_name(card).as_deref(),
                    details.message,
                ))
            }
            _ => None,
        }
    }
    /// Retry can't help until something else changes, so it isn't the main action.
    pub(super) fn terminal_retry_is_blocked(&self, card: CardId) -> bool {
        matches!(
            self.cards.get(&card),
            Some(CardRuntime::Failed(Failure::Terminal(details)))
                if details.retry_is_blocked()
        ) || self.setup_not_started(card)
    }
    /// Retry can't help for now, and the pane says to open a new terminal, so
    /// it offers one beside Retry.
    pub(super) fn terminal_suggests_new_terminal(&self, card: CardId) -> bool {
        matches!(
            self.cards.get(&card),
            Some(CardRuntime::Failed(Failure::Terminal(details)))
                if matches!(
                    details.consequence.as_ref(),
                    RETRY_BLOCKED_RETIRED | RETRY_BLOCKED_REFUSED
                )
        ) || self.setup_not_started(card)
    }
    /// Whether `card` says that a worktree's setup commands didn't start.
    fn setup_not_started(&self, card: CardId) -> bool {
        matches!(
            self.cards.get(&card),
            Some(CardRuntime::Failed(Failure::Creation {
                code: SETUP_NOT_STARTED,
                ..
            }))
        )
    }
    /// Retry would start nothing whatever else changes, so the pane disables it.
    pub(super) fn terminal_retry_unavailable(&self, card: CardId) -> bool {
        self.terminal_retry_refusal(card).is_some()
    }
    /// Why the pane disables Retry, if it does.
    pub(super) fn terminal_retry_refusal(&self, card: CardId) -> Option<&'static str> {
        match self.cards.get(&card) {
            Some(CardRuntime::Failed(Failure::Terminal(details))) => {
                [RETRY_UNAVAILABLE, SETUP_RUNS_ONCE]
                    .into_iter()
                    .find(|refusal| details.consequence == *refusal)
            }
            _ => None,
        }
    }
    /// Retry opens the conversation that already finished in this terminal,
    /// rather than starting it again.
    pub(super) fn terminal_retry_opens_conversation(&self, card: CardId) -> bool {
        matches!(
            self.cards.get(&card),
            Some(CardRuntime::Failed(Failure::Terminal(details)))
                if details.consequence == NATIVE_OWNER
        )
    }
    /// The failed pane of an agent that runs on without its console: that it
    /// does, why, and the Retry that reconnects it.
    pub(super) fn disconnected_console_view(&self, card: CardId) -> Option<Element<'_, Message>> {
        let reason = self.disconnected_console(card)?.detail.as_deref();
        let wrapped = |text: String, focus_stop: bool| -> Element<'static, Message> {
            widget::selectable_text(text)
                .focus_stop(focus_stop)
                .wrapping(cosmic::iced::widget::text::Wrapping::Word)
                .width(Length::Fill)
                .into()
        };
        let mut rows: Vec<Element<'_, Message>> = vec![
            widget::row::with_children(vec![
                Icon::Warning
                    .handle()
                    .icon()
                    .size(design::STATUS_ICON_SIZE)
                    .into(),
                design::title("Console disconnected").into(),
            ])
            .align_y(Alignment::Center)
            .spacing(space::S)
            .into(),
            wrapped(format!("{} {RETRY_CONSOLE}", CONSOLE_DISCONNECTED.1), false),
        ];
        // Copy details leaves the reason out, so Tab stops on it.
        rows.extend(reason.map(|reason| wrapped(format!("Why it disconnected: {reason}"), true)));
        rows.extend(
            self.transcript_device_notice(card)
                .map(|reason| design::caption(reason).into()),
        );
        let takes_press = self.close_control_enabled(card);
        rows.push(
            widget::row::with_children(vec![
                crate::ui_controls::button::primary(CommonAction::TryAgain.label())
                    .id(card_control_id(card, "retry"))
                    // Retry does nothing once Close owns the pane.
                    .on_press_maybe(
                        (!self.terminal_close_in_progress(card))
                            .then_some(Message::RetryCard(card)),
                    )
                    .into(),
                crate::ui_controls::button::secondary("Close")
                    .instead("Checking…", !takes_press)
                    .id(card_control_id(card, "failed.close"))
                    .on_press_maybe(takes_press.then_some(Message::CloseCard(card)))
                    .into(),
                self.terminal_diagnostic_controls(card),
            ])
            .spacing(space::S)
            .align_y(Alignment::Center)
            .wrap()
            .into(),
        );
        Some(
            widget::container(super::notices::pane_card(
                widget::column::with_children(rows).spacing(space::L),
                super::notices::FAILED_SURFACE_MAX_WIDTH,
            ))
            .center(Length::Fill)
            .into(),
        )
    }
    pub(super) fn terminal_retry_pending(&self, card: CardId) -> bool {
        self.terminal_failure.attempts.contains_key(&card)
    }
    pub(super) fn terminal_retry_view(&self, card: CardId) -> Option<Element<'_, Message>> {
        let attempt = self.terminal_failure.attempts.get(&card)?;
        Some(
            widget::container(
                widget::column::with_children(vec![
                    crate::ui_controls::activity_spinner(24.0, design::accent_color),
                    design::title(attempt.details.attempt_title()).into(),
                    design::caption(attempt.details.attempt_caption()).into(),
                    widget::row::with_children(vec![
                        crate::ui_controls::button::primary("Retrying…").into(),
                        crate::ui_controls::button::secondary("Close")
                            .on_press(Message::CloseCard(card))
                            .into(),
                    ])
                    .spacing(space::S)
                    .into(),
                ])
                .spacing(space::M),
            )
            .padding(space::XL)
            .center(Length::Fill)
            .into(),
        )
    }
    pub(super) fn track_terminal_retry(
        &mut self,
        card: CardId,
        details: Details,
        task: Task<Message>,
    ) -> Task<Message> {
        if !self.terminal_start_in_flight(card) {
            return task;
        }
        let operation = uuid::Uuid::new_v4();
        self.terminal_failure
            .attempts
            .insert(card, Attempt { operation, details });
        self.terminal_failure.outstanding.insert(operation, card);
        self.terminal_failure.probes.remove(&card);
        task.map(move |action| match action {
            cosmic::Action::App(Message::TerminalStarted {
                card,
                terminal,
                result,
                ..
            }) => cosmic::Action::App(Message::TerminalFailure(Action::RetryFinished {
                card,
                operation,
                terminal,
                result,
            })),
            other => other,
        })
    }
    /// Where "New terminal" from failed pane `card` opens: the pane's own
    /// directory, as saved for it, on a device as here.
    pub(super) fn failed_pane_directory(&self, card: CardId) -> Option<PathBuf> {
        self.card_state(card)
            .and_then(super::worktree_ui::card_directory)
            .map(Path::to_path_buf)
            .or_else(|| self.terminal_directory())
    }

    pub(super) fn update_terminal_failure(&mut self, action: Action) -> Task<Message> {
        match action {
            Action::Copy(intent) => self
                .diagnostic_is_current(&intent)
                .then(|| self.terminal_details(intent.source.card))
                .flatten()
                .map_or_else(Task::none, |details| {
                    chat_ui::copy_saying(details.copy_text(), "Copied details")
                }),
            Action::NewTerminal(card) => self
                .failed_pane_directory(card)
                .map_or_else(Task::none, |directory| self.add_terminal(directory)),
            Action::ReopenProject(card) => {
                if let Some((repository, directory)) = self.closed_terminal_agent_project(card) {
                    self.reopen_closed_project_for_card(card, repository, &directory);
                    return Task::none();
                }
                self.retry_card(card)
            }
            Action::Probed {
                card,
                operation,
                result,
            } => {
                if self.probe_current(card, operation)
                    && let Some(probe) = self.terminal_failure.probes.get_mut(&card)
                {
                    probe.note_device(&result);
                    if result.is_ok() {
                        probe.available = true;
                        probe.pending = false;
                        probe.failures = 0;
                    } else if let Some(at) = probe.unavailable(Instant::now()) {
                        return probe_retry_timer(at);
                    }
                }
                Task::none()
            }
            Action::ProbeRetryDue => Task::none(),
            Action::Reveal(intent) => {
                let card = intent.diagnostic.source.card;
                if self.transcript_intent(card).as_ref() != Some(intent.as_ref()) {
                    return Task::none();
                }
                let probe = self
                    .terminal_failure
                    .probes
                    .get_mut(&card)
                    .expect("intent requires a probe");
                probe.pending = true;
                probe.operation = uuid::Uuid::new_v4();
                probe.activation = Some(intent.diagnostic);
                let operation = probe.operation;
                let session = probe.session.clone();
                let saved_context = probe.saved_context.clone();
                let endpoint = self.card_endpoint(card);
                cosmic::task::future(async move {
                    let result = tokio::task::spawn_blocking(move || {
                        fresh_location(
                            endpoint,
                            &session,
                            saved_context.as_ref().map(|(_, socket)| socket.as_path()),
                        )
                        .map(|located| Permit(Arc::new(Mutex::new(Some(located)))))
                    })
                    .await
                    .unwrap_or(Err(transcript_location::Unavailable::MetadataMissing));
                    Message::TerminalFailure(Action::Prepared {
                        card,
                        operation,
                        result,
                    })
                })
            }
            Action::Prepared {
                card,
                operation,
                result,
            } => {
                if !self.probe_current(card, operation) {
                    return Task::none();
                }
                match result {
                    Ok(permit) => {
                        let Some(located) = permit
                            .0
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .take()
                        else {
                            return Task::none();
                        };
                        let transcript = match located {
                            Located::Here(transcript) => transcript,
                            Located::Device { folder, name } => {
                                let revealed = self.update_terminal_failure(Action::Revealed {
                                    card,
                                    operation,
                                    result: Ok(()),
                                });
                                return Task::batch([
                                    revealed,
                                    self.browse_device_file(folder, name),
                                ]);
                            }
                        };
                        Task::stream(
                            reveal(card, operation, transcript).map(|action| {
                                cosmic::Action::App(Message::TerminalFailure(action))
                            }),
                        )
                    }
                    Err(error) => self.update_terminal_failure(Action::Revealed {
                        card,
                        operation,
                        result: Err(error),
                    }),
                }
            }
            Action::Revealed {
                card,
                operation,
                result,
            } => {
                let mut retry = Task::none();
                if self.probe_current(card, operation) {
                    if let Some(probe) = self.terminal_failure.probes.get_mut(&card) {
                        probe.activation = None;
                        probe.note_device(&result);
                        if result.is_err() {
                            if let Some(at) = probe.unavailable(Instant::now()) {
                                retry = probe_retry_timer(at);
                            }
                        } else {
                            // One tried without knowing that it was there is
                            // there after all.
                            probe.available = true;
                            probe.pending = false;
                            probe.failures = 0;
                        }
                    }
                    if let Err(error) = result {
                        self.status = Some(TransientNotice::warning(
                            Raised::Asked,
                            match error {
                                transcript_location::Unavailable::DeviceUnreachable
                                | transcript_location::Unavailable::DeviceSilent => {
                                    error.to_string()
                                }
                                _ => "The transcript folder is unavailable".to_owned(),
                            },
                        ));
                    }
                }
                retry
            }
            Action::RevealFailed(card, error) => {
                // The folder was handed over, so the action is already usable
                // again and the transcript still there.
                if self
                    .card_state(card)
                    .is_some_and(|state| state.existence.is_open())
                {
                    self.status = Some(TransientNotice::warning(Raised::Asked, error.to_string()));
                }
                Task::none()
            }
            Action::RetryFinished {
                card,
                operation,
                terminal,
                result,
            } => {
                if self.terminal_failure.outstanding.get(&operation) != Some(&card) {
                    // Duplicate delivery has no outstanding start to settle. A
                    // cloned completion must never terminate the winning PTY.
                    return Task::none();
                }
                self.terminal_failure.outstanding.remove(&operation);
                let current_operation = self
                    .terminal_failure
                    .attempts
                    .get(&card)
                    .is_some_and(|attempt| attempt.operation == operation);
                let prior = current_operation
                    .then(|| self.terminal_failure.attempts.remove(&card))
                    .flatten()
                    .map(|attempt| attempt.details);
                // Existing identity/close checks retire stale spawned handles
                // and decrement the actual start count even after presentation
                // was replaced or its card was closed.
                let refusal = result.as_ref().err().cloned();
                let task = self.terminal_started_for_operation(
                    card,
                    terminal,
                    result.map(|started| *started),
                    current_operation.then_some(TerminalStartIntent::Retry),
                );
                let (Some(prior), Some(refusal)) = (prior, refusal) else {
                    return task;
                };
                let pane = self.notice_pane_name(card);
                if prior.code == CONSOLE_DISCONNECTED.0 {
                    self.status = Some(
                        TransientNotice::error(
                            Raised::Asked,
                            terminal_notice(
                                pane.as_deref(),
                                "The console couldn't be reconnected.",
                            ),
                        )
                        .with_details(refusal)
                        .with_key(NoticeKey::TerminalStart(card)),
                    );
                    return task;
                }
                let Some(CardRuntime::Failed(Failure::Terminal(details))) =
                    self.cards.get_mut(&card)
                else {
                    return task;
                };
                // When the pane explains what this press found, such as a
                // daemon still restoring, that is what it now says, whatever it
                // said before. Otherwise a missing terminal it explained before
                // still applies. An earlier explanation of restoring never
                // outlives the press: by then the daemon answered something else.
                let explained = pane_explains(details.code);
                if explained || is_missing_terminal(prior.code) {
                    if !explained {
                        // The refusal doesn't change what the pane knew about
                        // this terminal, so it keeps saying so.
                        details.code = prior.code;
                        details.message = prior.message;
                        details.consequence = prior.consequence.clone();
                    }
                    let (code, message) = (details.code, details.message);
                    let consequence = details.consequence.clone();
                    details
                        .retry_refusal
                        .get_or_insert_with(|| refused_text(code, &consequence));
                    self.status = Some(
                        TransientNotice::error(
                            Raised::Asked,
                            terminal_notice(
                                pane.as_deref(),
                                &format!("Nothing was started. {message}"),
                            ),
                        )
                        .with_details(refusal)
                        .with_key(NoticeKey::TerminalStart(card)),
                    );
                } else if details.consequence == RECONNECT {
                    // Having just failed to reattach, it must not suggest doing so.
                    details.consequence = RETRY_REFUSED.into();
                }
                task
            }
        }
    }
}

#[cfg(test)]
mod completion_tests;
#[cfg(test)]
mod ownership_tests;
#[cfg(test)]
mod tests;
