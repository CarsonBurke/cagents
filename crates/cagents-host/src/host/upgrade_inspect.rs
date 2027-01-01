//! Bounded source qualification after source windows flush, before close.
//! Stores remain read-only. Exact retained providers missing from startup
//! discovery may be authenticated through Resolve; no launch recipe is run.
mod console;
mod current;
#[cfg(test)]
pub(super) use current::Client as InspectionClient;

use crate::install_guard::SourceInspectionRequest as Request;
#[cfg(target_os = "macos")]
use crate::process::ending::{PATIENCE, Patience};
use crate::update::source_inspection::{
    ConsoleCapability, InspectedPane, SavedOutcome, SourceInspection, StoppedKind, StoppedWindow,
};
use crate::{
    chat::Session,
    model::{CardKind, HostSessionProof},
    terminal::ipc::TerminalDescriptor,
    update::source,
    upgrade::handoff,
};
use std::{
    collections::HashSet,
    io::{self, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

pub(super) const ARGUMENT: &str = "--inspect-upgrade-source";

pub(super) fn entry() -> Option<Result<(), String>> {
    if let Some(result) = retain_floor_entry() {
        return Some(result);
    }
    let arguments = std::env::args_os().skip(1).collect::<Vec<_>>();
    if arguments
        .first()
        .is_none_or(|argument| argument != ARGUMENT)
    {
        return None;
    }
    Some((|| -> Result<(), String> {
        crate::instance::validate_stage_guard()
            .map_err(|_| "Source inspection requires the active authenticated update fence")?;
        if arguments.len() != 2 {
            return Err("Invalid source inspection arguments".into());
        }
        let argument = arguments[1]
            .to_str()
            .filter(|argument| argument.len() <= 4096)
            .ok_or("Source inspection request exceeds its limit")?;
        let request =
            serde_json::from_str(argument).map_err(|_| "Invalid source inspection request")?;
        let result = inspect(request);
        // Outcomes include only saved display labels and fixed recovery text,
        // never argv, account environment, listener credentials or transcript text.
        let mut stdout = io::stdout().lock();
        serde_json::to_writer(&mut stdout, &result)
            .map_err(|_| "Cannot write source inspection receipt")?;
        stdout
            .write_all(b"\n")
            .map_err(|_| "Cannot flush source inspection receipt".to_string())?;
        stdout
            .flush()
            .map_err(|_| "Cannot flush source inspection receipt".to_string())
    })())
}

fn connect(request: &Request, deadline: Instant) -> Result<current::Client, InspectionFailure> {
    if !source::is_qualified_source(request.protocol) {
        return Err(InspectionFailure::UnsupportedProtocol);
    }
    let proof = request
        .proof
        .as_ref()
        .filter(|proof| proof.is_complete())
        .ok_or(InspectionFailure::UnverifiedService)?;
    let socket = crate::terminal::ipc::daemon_socket_path()
        .map_err(|_| InspectionFailure::ServiceUnavailable)?;
    current::Client::connect(&socket, proof, deadline, request.protocol)
        .map_err(InspectionFailure::Unchecked)
}

const UNCHECKED: &str = "could not be checked before the update";
/// The tab stays open through the update, and Resume conversation in the
/// new tab (+) menu only returns to an open tab, so the tab is where its
/// conversation reopens or says why it can't.
const CHAT_RECOVERY: &str =
    "Open its tab; if the conversation doesn't reopen, the tab says what to do";
const TERMINAL_RECOVERY: &str = "Press Reconnect in the pane to check the saved terminal";
const CONSOLE_REFUSAL: &str = "This update cannot keep a running agent console connected. Finish or close the console, then retry.";
const CONSOLE_UNSAFE: &str = "its console cannot reconnect safely after the update";

fn stop_unchecked(
    inspection: &mut SourceInspection,
    saved: &[(crate::model::CardId, CardKind)],
    checked: &HashSet<crate::model::TerminalId>,
    current_boot: &crate::model::BootId,
) {
    for (_, kind) in saved {
        let id = match kind {
            CardKind::Chat(source) => source.id,
            CardKind::Terminal(source) => source.id,
            _ => continue,
        };
        if checked.contains(&id)
            || inspection
                .details
                .panes
                .get(&id)
                .is_some_and(|pane| pane.outcome == SavedOutcome::Unchanged)
        {
            continue;
        }
        match kind {
            CardKind::Chat(source) if !source.is_unstarted() => {
                inspection.stop(source.id, StoppedKind::Chat, UNCHECKED, CHAT_RECOVERY)
            }
            CardKind::Terminal(source) if terminal_requires_migration(source, current_boot) => {
                inspection.stop(
                    source.id,
                    StoppedKind::Terminal,
                    UNCHECKED,
                    TERMINAL_RECOVERY,
                )
            }
            _ => {}
        }
    }
}

fn inspect(request: Request) -> Result<SourceInspection, String> {
    let deadline = Instant::now() + Duration::from_secs(30);
    let current_boot =
        crate::daemon::read_boot_id().map_err(|_| "Cannot verify the current kernel boot")?;
    let paths = crate::instance::window_database_paths()
        .map_err(|_| "Cannot enumerate saved source windows")?;
    let mut inspection = SourceInspection::default();
    let mut budget = crate::persistence::MigrationInspectionBudget::new(deadline);
    let mut saved = Vec::new();
    for (window, path) in paths.into_iter().enumerate() {
        match std::fs::symlink_metadata(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            _ => {}
        }
        match crate::persistence::read_labeled_migration_sessions_with_budget(&path, &mut budget) {
            Ok(panes) => {
                for crate::persistence::MigrationPane {
                    card,
                    kind,
                    label,
                    inert,
                } in panes
                {
                    let pane = match &kind {
                        CardKind::Chat(source) => source.id,
                        CardKind::Terminal(source) => source.id,
                        _ => continue,
                    };
                    inspection.labels.entry(pane).or_insert(label);
                    record_saved_pane(
                        &mut inspection,
                        &kind,
                        inert,
                        &current_boot,
                        request.require_resumable,
                    );
                    if !inert {
                        saved.push((card, kind));
                    }
                }
            }
            Err(_) => inspection.stopped_windows.push(StoppedWindow {
                window: window + 1,
                reason: format!("Window {} could not be read; it may not reopen", window + 1),
                recovery: "Its saved file stays as it is".into(),
            }),
        }
    }
    let evidence = ExecutionEvidence::load(&current_boot, deadline);
    record_ended_panes(&mut inspection, &saved, &evidence);
    if check_deadline(deadline).is_err() {
        inspection_failure(&mut inspection, InspectionFailure::TimedOut);
        stop_unchecked(&mut inspection, &saved, &HashSet::new(), &current_boot);
        return Ok(inspection);
    }
    // With no running source service there is still useful per-pane evidence.
    // A saved pane is never a reason to refuse replacing the application.
    if request.proof.is_none() {
        let mut checked = HashSet::new();
        for (_, kind) in &saved {
            if check_deadline(deadline).is_err() {
                inspection_failure(&mut inspection, InspectionFailure::TimedOut);
                stop_unchecked(&mut inspection, &saved, &checked, &current_boot);
                break;
            }
            match kind {
                CardKind::Chat(source) => {
                    checked.insert(source.id);
                }
                CardKind::Terminal(source) => {
                    checked.insert(source.id);
                }
                _ => {}
            }
            match kind {
                CardKind::Chat(source) if !source.is_unstarted() => {
                    if let Some((reason, recovery)) =
                        saved_chat_problem(source, &[], &evidence, || {
                            Err("No running service".into())
                        })
                    {
                        inspection.stop(source.id, StoppedKind::Chat, &reason, recovery);
                    }
                }
                CardKind::Terminal(source)
                    if terminal_requires_migration(source, &current_boot) =>
                {
                    inspection.stop(
                        source.id,
                        StoppedKind::Terminal,
                        "its terminal could not be matched",
                        TERMINAL_RECOVERY,
                    )
                }
                _ => {}
            }
        }
        return Ok(inspection);
    }
    let mut reader = match connect(&request, deadline) {
        Ok(reader) => reader,
        Err(reason) => {
            inspection_failure(&mut inspection, reason);
            stop_unchecked(&mut inspection, &saved, &HashSet::new(), &current_boot);
            return Ok(inspection);
        }
    };
    let mut checked_saved = HashSet::new();
    let inspect_live = (|| -> Result<(), InspectionFailure> {
        let initial_inventory = reader.list().map_err(InspectionFailure::Unchecked)?;
        let mut resolutions: Vec<(Session, Result<Session, String>)> = Vec::new();
        let mut cold_history = Vec::new();
        for (_, kind) in &saved {
            check_deadline(deadline).map_err(|_| InspectionFailure::TimedOut)?;
            if let CardKind::Chat(source) = kind
                && !source.is_unstarted()
                && (source.proof.as_ref() != request.proof.as_ref()
                    || !initial_inventory.iter().any(|live| live.id == source.id))
                && !resolutions.iter().any(|(issued, _)| issued == source)
                && !request.proof.as_ref().is_some_and(|proof| {
                    relisted_codex_conversation(
                        source,
                        &initial_inventory,
                        proof,
                        request.require_resumable,
                    )
                })
            {
                let missing = !initial_inventory.iter().any(|live| live.id == source.id);
                if missing
                    && matches!(
                        evidence.classify_for_resume(source),
                        SavedExecution::Ended
                            | SavedExecution::Unrecorded
                            | SavedExecution::ConflictingRetirements
                    )
                {
                    continue;
                }
                let result = if missing && request.reconcile_retained {
                    reader.resolve(source)
                } else if missing {
                    Err("Saved owner changed after preview".into())
                } else {
                    reader.resolve(source)
                };
                if missing
                    && source.is_saved_claude_history()
                    && !result
                        .as_ref()
                        .is_ok_and(|resolved| resolved.native_continuity.retains_provider())
                {
                    match reader.inspect_saved_history(source) {
                        Ok(()) => cold_history.push(source.clone()),
                        Err(reason) => {
                            tracing::warn!(chat = %source.id, %reason, "saved history inspection failed");
                        }
                    }
                }
                resolutions.push((source.clone(), result));
            }
        }
        let inventory = reader.list().map_err(InspectionFailure::Unchecked)?;
        let mut terminals = reader.terminals().map_err(InspectionFailure::Unchecked)?;
        if inventory.len() > handoff::MAX_CHATS || terminals.len() > handoff::MAX_TERMINALS {
            return Err(InspectionFailure::InventoryLimit);
        }
        let proof = request
            .proof
            .as_ref()
            .ok_or(InspectionFailure::ServiceUnavailable)?;
        let saved_sources = saved.iter().filter_map(|(_, kind)| match kind {
            CardKind::Terminal(source) => Some(source),
            CardKind::Chat(source) => source.terminal.as_deref(),
            _ => None,
        });
        reader
            .read_terminal_lineage(
                &mut terminals,
                saved_sources
                    .filter(|source| source.continuity.live_proof().as_ref() != Some(proof)),
            )
            .map_err(InspectionFailure::Unchecked)?;
        record_live_panes(
            &mut inspection,
            &inventory,
            &terminals,
            proof,
            request.require_resumable,
        );
        record_live_console_outcomes(
            &mut inspection,
            &terminals,
            proof,
            request.require_resumable,
        );
        let matched_cli = crate::companion::Product::Cli
            .beside_current()
            .map_err(|_| InspectionFailure::ConsoleHelper)?;
        let mut ids = HashSet::new();
        for session in &inventory {
            check_deadline(deadline).map_err(|_| InspectionFailure::TimedOut)?;
            if !ids.insert(session.id) || session.proof.as_ref() != Some(proof) {
                inspection.stop(
                    session.id,
                    StoppedKind::Chat,
                    "its conversation could not be confirmed",
                    CHAT_RECOVERY,
                );
                continue;
            }
            if request.require_resumable
                && session.terminal.as_ref().is_some_and(|terminal| {
                    crate::agent_execution::console_agent(&terminal.launch).is_some()
                })
            {
                let qualified =
                    qualify_terminal(session.terminal.as_ref().unwrap(), &terminals, proof).is_ok()
                        && validate_live_chat(session, true).is_ok()
                        && console::qualify(session, &matched_cli, proof).is_ok();
                record_console_outcome(&mut inspection, session.id, qualified);
            } else if validate_live_chat(session, request.require_resumable).is_err() {
                inspection.stop(
                    session.id,
                    StoppedKind::Chat,
                    "its conversation could not be confirmed",
                    CHAT_RECOVERY,
                );
            }
        }
        for terminal in &terminals {
            check_deadline(deadline).map_err(|_| InspectionFailure::TimedOut)?;
            if request.require_resumable
                && !inventory.iter().any(|chat| chat.id == terminal.session.id)
                && terminal_requires_migration(&terminal.session, &proof.boot_id)
                && crate::agent_execution::console_agent(&terminal.session.launch).is_some()
            {
                inspection.stop(
                    terminal.session.id,
                    StoppedKind::Terminal,
                    CONSOLE_UNSAFE,
                    "Reopen the agent after the update",
                );
            }
        }

        for (_, kind) in &saved {
            check_deadline(deadline).map_err(|_| InspectionFailure::TimedOut)?;
            match kind {
                CardKind::Chat(source) => {
                    checked_saved.insert(source.id);
                }
                CardKind::Terminal(source) => {
                    checked_saved.insert(source.id);
                }
                _ => {}
            }
            match kind {
                CardKind::Terminal(source)
                    if terminal_requires_migration(source, &current_boot) =>
                {
                    if qualify_terminal(source, &terminals, proof).is_err() {
                        inspection.stop(
                            source.id,
                            StoppedKind::Terminal,
                            "its terminal could not be matched",
                            TERMINAL_RECOVERY,
                        );
                    }
                }
                CardKind::Chat(source) if !source.is_unstarted() => {
                    if inspection
                        .details
                        .panes
                        .get(&source.id)
                        .is_some_and(|pane| !pane.detail.is_empty())
                    {
                        continue;
                    }
                    if cold_history.iter().any(|issued| issued == source)
                        || relisted_codex_conversation(
                            source,
                            &inventory,
                            proof,
                            request.require_resumable,
                        )
                    {
                        if cold_history.iter().any(|issued| issued == source) {
                            inspection
                                .details
                                .panes
                                .get_mut(&source.id)
                                .unwrap()
                                .outcome = SavedOutcome::Unchanged;
                        }
                        continue;
                    }
                    if let Some((reason, recovery)) =
                        saved_chat_problem(source, &inventory, &evidence, || {
                            qualify_with_mode(
                                source,
                                &inventory,
                                proof,
                                request.require_resumable,
                                |source| {
                                    resolutions
                                        .iter()
                                        .find(|(issued, _)| issued == source)
                                        .map(|(_, result)| result.clone())
                                        .unwrap_or_else(|| {
                                            Err("No authenticated source resolution".into())
                                        })
                                },
                            )
                        })
                    {
                        inspection.stop(source.id, StoppedKind::Chat, &reason, recovery);
                    }
                }
                _ => {}
            }
        }
        Ok(())
    })();
    finish_live_inspection(
        inspection,
        inspect_live,
        &saved,
        &checked_saved,
        &current_boot,
    )
}

fn finish_live_inspection(
    mut inspection: SourceInspection,
    result: Result<(), InspectionFailure>,
    saved: &[(crate::model::CardId, CardKind)],
    checked_saved: &HashSet<crate::model::TerminalId>,
    current_boot: &crate::model::BootId,
) -> Result<SourceInspection, String> {
    // Refusal is derived from the exact reviewed capability, never another
    // argv, provider, path or protocol eligibility check. A future qualified
    // reconnect producer changes review and preflight together.
    if inspection
        .details
        .console_capabilities
        .values()
        .any(|review| review.capability == ConsoleCapability::Blocked)
    {
        return Err(CONSOLE_REFUSAL.into());
    }
    if let Err(reason) = result {
        inspection_failure(&mut inspection, reason);
        stop_unchecked(&mut inspection, saved, checked_saved, current_boot);
    }
    Ok(inspection)
}

fn record_saved_pane(
    inspection: &mut SourceInspection,
    kind: &CardKind,
    inert: bool,
    boot: &crate::model::BootId,
    replaces_service: bool,
) {
    use crate::update::impact::SessionKind;
    let (id, kind, outcome) = match kind {
        CardKind::Chat(source) => (
            source.id,
            SessionKind::NativeChat,
            if inert || source.is_unstarted() {
                SavedOutcome::Unchanged
            } else if replaces_service && !source.native_continuity.retains_provider() {
                SavedOutcome::Resumes
            } else {
                SavedOutcome::KeepsRunning
            },
        ),
        CardKind::Terminal(source) => (
            source.id,
            SessionKind::Terminal,
            if terminal_requires_migration(source, boot) {
                SavedOutcome::KeepsRunning
            } else {
                SavedOutcome::Unchanged
            },
        ),
        _ => return,
    };
    inspection.details.panes.entry(id).or_insert(InspectedPane {
        kind,
        outcome,
        detail: String::new(),
    });
}

fn record_ended_panes(
    inspection: &mut SourceInspection,
    saved: &[(crate::model::CardId, CardKind)],
    evidence: &ExecutionEvidence,
) {
    for (_, kind) in saved {
        if let CardKind::Chat(source) = kind
            && !source.is_unstarted()
            && evidence.classify_for_resume(source) == SavedExecution::Ended
            && let Some(pane) = inspection.details.panes.get_mut(&source.id)
        {
            pane.outcome = SavedOutcome::Unchanged;
        }
    }
}

fn record_live_panes(
    inspection: &mut SourceInspection,
    chats: &[Session],
    terminals: &[TerminalDescriptor],
    proof: &HostSessionProof,
    replaces_service: bool,
) {
    for session in chats {
        inspection.details.panes.remove(&session.id);
        record_saved_pane(
            inspection,
            &CardKind::Chat(session.clone()),
            false,
            &proof.boot_id,
            replaces_service,
        );
    }
    for terminal in terminals {
        if chats.iter().any(|chat| chat.id == terminal.session.id) {
            continue;
        }
        inspection.details.panes.remove(&terminal.session.id);
        record_saved_pane(
            inspection,
            &CardKind::Terminal(terminal.session.clone()),
            false,
            &proof.boot_id,
            replaces_service,
        );
    }
}

/// The operation that failed owns its user-facing classification. Compatibility
/// clients still return diagnostic strings; those are logged, never classified
/// by their contents or included in the review.
#[derive(Debug)]
enum InspectionFailure {
    TimedOut,
    ServiceUnavailable,
    UnverifiedService,
    UnsupportedProtocol,
    InventoryLimit,
    ConsoleHelper,
    Unchecked(String),
}

fn inspection_failure(inspection: &mut SourceInspection, failure: InspectionFailure) {
    let readable = match failure {
        InspectionFailure::TimedOut => "checking panes took too long",
        InspectionFailure::ServiceUnavailable => {
            "the running terminal service could not be reached"
        }
        InspectionFailure::UnverifiedService => {
            "the running terminal service's identity could not be verified"
        }
        InspectionFailure::UnsupportedProtocol => {
            "this build cannot check panes from the running version"
        }
        InspectionFailure::InventoryLimit => "there were more panes than could be checked",
        InspectionFailure::ConsoleHelper => {
            "the console helper installed with this build could not be checked"
        }
        InspectionFailure::Unchecked(reason) => {
            tracing::warn!(%reason, "live pane inspection failed");
            "some running panes could not be checked"
        }
    };
    inspection.details.notices.push(format!(
        "Live panes could not all be checked: {readable}. Review the recovery instructions for the affected panes before updating."
    ));
}

// Cold terminal presentation is retained unchanged. An actual previous boot
// proves its old process cannot survive; a missing cwd or absent inventory in
// the same boot does not. Never replay a provider hint or synthesize an exit.
fn terminal_requires_migration(
    session: &crate::model::TerminalSession,
    current_boot: &crate::model::BootId,
) -> bool {
    match &session.continuity {
        crate::model::TerminalContinuity::Exited { .. }
        | crate::model::TerminalContinuity::RelaunchAvailable { .. } => false,
        _ => !session
            .continuity
            .live_proof()
            .is_some_and(|proof| proof.is_complete() && &proof.boot_id != current_boot),
    }
}

/// What read-only evidence proves about the old owner of a saved chat pane
/// the source service does not list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SavedExecution {
    /// No process of any owner it ever had can remain. Replacing the source
    /// service cannot lose or strand work it no longer has; the destination
    /// decides separately, through its own resume proof, whether to reopen it.
    Ended,
    /// A registered helper, its provider, or a process in their group or
    /// session still exists outside the source inventory.
    Running,
    /// The pane has execution this evidence does not cover, or the evidence
    /// is absent, foreign or unreadable.
    Unproved,
    /// The bounded census or process inspection could not be completed.
    Unchecked,
    /// A pane that never learned its conversation, every actor of which has
    /// ended, but at least one without the retirement that records what it
    /// confirmed. Nothing still runs, yet nothing durable names a
    /// conversation to reopen: the destination keeps the pane and refuses to
    /// resume or replace it. The update keeps it stopped for explicit recovery.
    Unrecorded,
    /// Every actor ended, but its installed retirements name more than one
    /// confirmed conversation for the same unnamed pane.
    ConflictingRetirements,
}

/// The source daemon's own ownership evidence, read without its lease and
/// without changing it. Retirement receipts stay lease-gated in the
/// destination's resume path: this proves only an absence of execution.
struct ExecutionEvidence {
    boot: crate::model::BootId,
    native_holders: Result<std::path::PathBuf, String>,
    census: Result<Census, String>,
    /// The census owners whose retirement is recorded.
    retired: Result<Vec<RetirementEvidence>, String>,
    /// Where process and socket tables are read; `/proc` outside tests.
    processes: std::path::PathBuf,
    /// How long a process that may still run can show no arguments before
    /// it proves nothing.
    exec_settle: Duration,
    /// How long a Codex proof that found a process still starting looks
    /// again before it reports that.
    starting_patience: Duration,
    /// What is left of the time this evidence may wait for processes that are
    /// exiting, shared by every pane it judges.
    #[cfg(target_os = "macos")]
    exit_patience: Patience,
    deadline: Option<Instant>,
}

/// Every retained helper the durable census registered, by its issued source pane.
type Census = Vec<(
    crate::model::TerminalId,
    crate::daemon::holder_registry::Record,
)>;

#[derive(Debug, Eq, PartialEq)]
struct RetirementEvidence {
    owner: crate::daemon::holder_registry::Record,
    installed: bool,
    confirmed_session: Option<String>,
}

impl RetirementEvidence {
    fn allows_resume(&self, owner: &crate::daemon::holder_registry::Record) -> bool {
        self.installed && self.owner == *owner
    }
}

/// The census is a bounded roster, not a log; a larger one is not inspected.
const MAX_CENSUS_ROWS: usize = 16 * 1024;

impl ExecutionEvidence {
    fn running_pid(&self, source: &Session) -> Option<i32> {
        let owners = self
            .census
            .as_ref()
            .ok()
            .into_iter()
            .flatten()
            .filter(|(pane, owner)| {
                (*pane == source.id || owner.terminal == source.id) && owner.boot == self.boot
            })
            .map(|(_, owner)| owner)
            .collect::<Vec<_>>();
        #[cfg(target_os = "macos")]
        if self.processes == Path::new("/proc") {
            return self.running_darwin_pid(source, &owners);
        }
        for owner in &owners {
            for expected in [&owner.root, &owner.holder] {
                let stat = self.processes.join(expected.pid.to_string()).join("stat");
                if std::fs::read(stat)
                    .ok()
                    .and_then(|stat| crate::model::agent_recovery::process_identity(&stat))
                    .is_some_and(|(_, start)| start == expected.start)
                {
                    return Some(expected.pid);
                }
            }
        }
        let marker = format!("cagents-codex-{}", source.id);
        for entry in std::fs::read_dir(&self.processes).ok()? {
            if self
                .deadline
                .is_some_and(|deadline| check_deadline(deadline).is_err())
            {
                return None;
            }
            let Ok(entry) = entry else {
                continue;
            };
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<i32>().ok())
            else {
                continue;
            };
            if !owners.is_empty() {
                let Some(stat) = std::fs::read(entry.path().join("stat")).ok() else {
                    continue;
                };
                let Some(close) = stat.iter().rposition(|byte| *byte == b')') else {
                    continue;
                };
                let fields = String::from_utf8_lossy(&stat[close + 1..]);
                let mut fields = fields.split_ascii_whitespace().skip(2);
                let identities = [fields.next(), fields.next()]
                    .map(|field| field.and_then(|field| field.parse::<i32>().ok()));
                if owners.iter().any(|owner| {
                    identities
                        .iter()
                        .flatten()
                        .any(|id| *id == owner.root.pid || *id == owner.holder.pid)
                }) {
                    return Some(pid);
                }
            }
            if source.launch.provider == crate::agent::Provider::Codex
                && let Ok(Threads::Arguments(arguments)) = process_arguments(&entry.path())
                && arguments
                    .windows(marker.len())
                    .any(|window| window == marker.as_bytes())
            {
                return Some(pid);
            }
        }
        None
    }

    #[cfg(target_os = "macos")]
    fn running_darwin_pid(
        &self,
        source: &Session,
        owners: &[&crate::daemon::holder_registry::Record],
    ) -> Option<i32> {
        if source.launch.provider == crate::agent::Provider::Codex {
            return match self.codex_execution(source) {
                CodexExecution::Running { pid: Some(pid), .. } => i32::try_from(pid).ok(),
                _ => None,
            };
        }
        let check = || self.deadline.map_or(Ok(()), check_deadline).ok();
        let live_pid = |expected: &crate::daemon::holder_registry::Process| {
            let pid = u32::try_from(expected.pid).ok()?;
            let pin = crate::daemon::PinnedProcess::open(pid).ok()?;
            (expected.is_current() && matches!(pin.exited(), Ok(false))).then_some(expected.pid)
        };
        let discovered = self.native_holders.as_ref().ok().and_then(|directory| {
            use crate::daemon::holder_registry::{self, Kind};
            holder_registry::recovery_candidate(
                &holder_registry::socket(directory, source.id),
                Kind::Native,
            )
            .ok()
            .flatten()
        });
        let owners = owners.iter().copied().chain(discovered.as_ref());
        for owner in owners.filter(|owner| owner.boot == self.boot) {
            check()?;
            if let Some(pid) = live_pid(&owner.root).or_else(|| live_pid(&owner.holder)) {
                return Some(pid);
            }
            let Ok(members) = crate::daemon::lost_processes::census(&owner.holder, &owner.root)
            else {
                continue;
            };
            check()?;
            if let Some(pid) = members
                .iter()
                .filter(|member| !member.zombie && member.proved)
                .find_map(|member| {
                    live_pid(&crate::daemon::holder_registry::Process {
                        pid: member.pid,
                        start: member.start,
                    })
                })
            {
                return Some(pid);
            }
        }
        None
    }

    fn load(boot: &crate::model::BootId, deadline: Instant) -> Self {
        let store = crate::instance::project_dirs()
            .ok_or_else(|| "The data directory is unavailable".to_owned())
            .map(|dirs| dirs.data_dir().join("workspace-model.sqlite3"));
        Self {
            boot: boot.clone(),
            native_holders: crate::daemon::holder_registry::directory(
                crate::daemon::holder_registry::Kind::Native,
            ),
            census: store.clone().and_then(|path| read_census(&path)),
            retired: store.and_then(|path| read_retired_owners(&path)),
            processes: "/proc".into(),
            exec_settle: EXEC_SETTLE,
            // Inspection proves every pane within one shared deadline; a
            // pane still starting is reported unchecked at once rather than
            // spending that deadline on it.
            starting_patience: Duration::ZERO,
            // An ordinary exit takes a moment and must not leave a pane
            // unchecked, but all panes wait for exits only this long together.
            #[cfg(target_os = "macos")]
            exit_patience: Patience::new(PATIENCE).until(deadline),
            deadline: Some(deadline),
        }
    }

    /// This daemon's own evidence about a Codex pane of its boot, which
    /// [`Self::classify_codex`] reads without the source census.
    fn codex(boot: &crate::model::BootId) -> Self {
        Self {
            boot: boot.clone(),
            native_holders: crate::daemon::holder_registry::directory(
                crate::daemon::holder_registry::Kind::Native,
            ),
            census: Err("A Codex pane has no census".into()),
            retired: Err("A Codex pane has no census".into()),
            processes: "/proc".into(),
            exec_settle: EXEC_SETTLE,
            starting_patience: starting_patience(),
            #[cfg(target_os = "macos")]
            exit_patience: Patience::new(starting_patience()),
            deadline: None,
        }
    }

    /// A kernel boot change ends every process of the saved boot. Within this
    /// boot a Codex pane is judged by its own listener (`classify_codex`).
    /// Among Claude panes only a retained actor has an owner roster: each helper
    /// registers in the durable census once it answers, and its discovery
    /// record is published shortly before that. Every owner either names must
    /// be gone with its provider and nothing left in their process group or
    /// session: the process proof the destination requires before it resumes
    /// an abandoned actor, which a verified retirement also satisfies. A
    /// restart still before its record is invisible here; `inspect` looks
    /// twice, before resolution and against the final roster, to narrow it.
    fn classify(&self, source: &Session) -> SavedExecution {
        if source.launch.provider == crate::agent::Provider::Codex {
            return self.classify_codex(source);
        }
        if source.proof.is_none() {
            return self.classify_proofless(source);
        }
        let Some(proof) = source.proof.as_ref().filter(|proof| proof.is_complete()) else {
            return SavedExecution::Unproved;
        };
        if proof.boot_id != self.boot {
            return SavedExecution::Ended;
        }
        self.classify_current_owners(source, false)
    }

    fn classify_current_owners(&self, source: &Session, reviewing_resume: bool) -> SavedExecution {
        use crate::daemon::holder_registry::{self, Kind};

        // A paired console runs outside the actor; this roster cannot see it.
        if !source.native_continuity.is_supported_retained_actor()
            || !source.has_valid_native_continuity()
            || source.terminal.is_some()
        {
            return SavedExecution::Unproved;
        }
        let (Ok(census), Ok(native_holders)) = (&self.census, &self.native_holders) else {
            return SavedExecution::Unchecked;
        };
        let mut owners = census
            .iter()
            .filter(|(pane, owner)| *pane == source.id || owner.terminal == source.id)
            .map(|(_, owner)| owner)
            .collect::<Vec<_>>();
        let previous_boot = source
            .proof
            .as_ref()
            .is_some_and(|proof| proof.boot_id != self.boot);
        // A same-boot pane needs a census owner to prove its old work ended.
        if owners.is_empty() && !previous_boot {
            return SavedExecution::Unproved;
        }
        let socket = holder_registry::socket(native_holders, source.id);
        let discovered = match holder_registry::recovery_candidate(&socket, Kind::Native) {
            Ok(discovered) => discovered,
            // A private endpoint record from before the reboot cannot
            // identify a current process, even when the kernel reused its PID.
            Err(_)
                if previous_boot
                    && holder_registry::execution_record(&socket).is_ok_and(|record| {
                        record.is_some_and(|record| {
                            let boot = record.boot.as_str();
                            record.kind == Kind::Native
                                && record.boot != self.boot
                                && !boot.is_empty()
                                && boot.len() <= 128
                                && boot == boot.trim()
                        })
                    }) =>
            {
                None
            }
            Err(_) => return SavedExecution::Unchecked,
        };
        owners.extend(&discovered);
        let mut execution = SavedExecution::Ended;
        for owner in owners.into_iter().filter(|owner| owner.boot == self.boot) {
            if self
                .deadline
                .is_some_and(|deadline| check_deadline(deadline).is_err())
            {
                return SavedExecution::Unchecked;
            }
            match crate::chat::runtime::retained_actor_abandoned(&owner.holder, &owner.root) {
                Ok(true) => {}
                Ok(false) => execution = SavedExecution::Running,
                #[cfg(target_os = "linux")]
                Err(_) => return SavedExecution::Unchecked,
                #[cfg(target_os = "macos")]
                Err(_) => {
                    if execution != SavedExecution::Running {
                        execution = SavedExecution::Unchecked;
                    }
                }
            }
        }
        // Discovery can publish before the registry census sees the actor.
        if execution == SavedExecution::Ended
            && reviewing_resume
            && let Some(owner) = discovered.as_ref().filter(|owner| owner.boot == self.boot)
        {
            return self.classify_retirements(std::iter::once(owner));
        }
        execution
    }

    /// Reboot ends old execution. Reopening an unnamed pane still requires
    /// retirement records for its exact issued actors, including earlier boots.
    fn classify_for_resume(&self, source: &Session) -> SavedExecution {
        let Some(proof) = source.proof.as_ref().filter(|proof| proof.is_complete()) else {
            return self.classify(source);
        };
        if !source.has_unnamed_retained_actor() {
            return self.classify(source);
        }
        let Ok(census) = &self.census else {
            return SavedExecution::Unchecked;
        };
        let previous_boot = proof.boot_id != self.boot;
        let mut owners = census
            .iter()
            .filter(|(pane, _)| *pane == source.id)
            .map(|(_, owner)| owner)
            .peekable();
        let execution = self.classify_current_owners(source, true);
        if execution != SavedExecution::Ended {
            return execution;
        }
        if owners.peek().is_none() {
            return if previous_boot {
                SavedExecution::Ended
            } else {
                SavedExecution::Unproved
            };
        }
        self.classify_retirements(owners)
    }

    fn classify_retirements<'a>(
        &self,
        owners: impl Iterator<Item = &'a crate::daemon::holder_registry::Record>,
    ) -> SavedExecution {
        let Ok(retired) = &self.retired else {
            return SavedExecution::Unchecked;
        };
        let mut conversation = None;
        for owner in owners {
            let Some(retirement) = retired.iter().find(|item| item.allows_resume(owner)) else {
                return SavedExecution::Unrecorded;
            };
            if let Some(confirmed) = retirement.confirmed_session.as_deref()
                && conversation
                    .replace(confirmed)
                    .is_some_and(|earlier| earlier != confirmed)
            {
                return SavedExecution::ConflictingRetirements;
            }
        }
        SavedExecution::Ended
    }

    /// A pane with no issued proof names no daemon that owns it. If it once
    /// ran as a retained Claude actor, the census still names every owner it
    /// had under its pane. It has ended only when each of those owners,
    /// including one a discovery record names, has a recorded retirement and
    /// none of this boot's remains with its provider or anything in their
    /// process group or session. Without any census owner nothing proves
    /// what ran it. Its continuity need not still say retained: any later
    /// hosted provider would have issued the pane a proof, so a proofless
    /// pane's only execution is the actors the census registered for it.
    fn classify_proofless(&self, source: &Session) -> SavedExecution {
        use crate::daemon::holder_registry::{self, Kind};
        if !crate::chat::runtime::supports_retained_json_lines(source.launch.provider)
            || source.terminal.is_some()
            || source.owned_codex_listener.is_some()
        {
            return SavedExecution::Unproved;
        }
        let (Ok(census), Ok(native_holders), Ok(retired)) =
            (&self.census, &self.native_holders, &self.retired)
        else {
            return SavedExecution::Unchecked;
        };
        let mut owners = census
            .iter()
            .filter(|(pane, owner)| *pane == source.id || owner.terminal == source.id)
            .map(|(_, owner)| owner)
            .collect::<Vec<_>>();
        if owners.is_empty() {
            return SavedExecution::Unproved;
        }
        let discovered = match holder_registry::recovery_candidate(
            &holder_registry::socket(native_holders, source.id),
            Kind::Native,
        ) {
            Ok(discovered) => discovered,
            Err(_) => return SavedExecution::Unchecked,
        };
        owners.extend(&discovered);
        let mut execution = SavedExecution::Ended;
        #[cfg(target_os = "macos")]
        let mut missing_retirement = false;
        for owner in owners {
            if self
                .deadline
                .is_some_and(|deadline| check_deadline(deadline).is_err())
            {
                return SavedExecution::Unchecked;
            }
            if !retired.iter().any(|item| item.owner == *owner) {
                #[cfg(target_os = "linux")]
                return SavedExecution::Unproved;
                #[cfg(target_os = "macos")]
                {
                    missing_retirement = true;
                }
            }
            if owner.boot != self.boot {
                continue;
            }
            match crate::chat::runtime::retained_actor_abandoned(&owner.holder, &owner.root) {
                Ok(true) => {}
                Ok(false) => execution = SavedExecution::Running,
                #[cfg(target_os = "linux")]
                Err(_) => return SavedExecution::Unchecked,
                #[cfg(target_os = "macos")]
                Err(_) => {
                    if execution != SavedExecution::Running {
                        execution = SavedExecution::Unchecked;
                    }
                }
            }
        }
        #[cfg(target_os = "macos")]
        if execution != SavedExecution::Running && missing_retirement {
            return SavedExecution::Unproved;
        }
        execution
    }

    /// Classify execution independently of adoption capabilities. Missing
    /// listener ownership or continuity is not evidence of a surviving writer.
    fn classify_codex(&self, source: &Session) -> SavedExecution {
        saved_codex_execution(self.codex_retirement(source, None))
    }

    fn codex_execution(&self, source: &Session) -> CodexExecution {
        self.inspect_codex_execution(source, CodexInspection::Writers)
            .unwrap_or_else(|reason| CodexExecution::Unproved { reason })
    }

    // Saved-source inspection and lost Close can retire authority. They
    // require the old source's exact proof when Darwin observes no writer.
    fn codex_retirement(
        &self,
        source: &Session,
        owned_startup: Option<&Session>,
    ) -> CodexExecution {
        let (source, inspection) = match owned_startup {
            Some(issued) => (issued, CodexInspection::StartupTeardown),
            None => (source, CodexInspection::Retirement),
        };
        self.inspect_codex_execution(source, inspection)
            .unwrap_or_else(|reason| CodexExecution::Unproved { reason })
    }

    fn inspect_codex_execution(
        &self,
        source: &Session,
        inspection: CodexInspection,
    ) -> Result<CodexExecution, String> {
        use crate::daemon::holder_registry::{self, Kind};
        let native_holders = self.native_holders.as_ref().map_err(Clone::clone)?;
        let mut controls = vec![holder_registry::socket(native_holders, source.id)];
        if let Some(terminal) = &source.terminal {
            let directory = holder_registry::directory(Kind::Terminal)?;
            controls.push(holder_registry::socket(&directory, terminal.id));
        }
        let holders = controls
            .iter()
            .map(|control| {
                holder_registry::execution_record(control)
                    .map_err(|error| format!("Cannot read holder record: {error}"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        // Session.proof records the native execution's boot, including legacy
        // panes. The console, allocator and holder each retain their own boot.
        // Even unanimous earlier-boot descriptors can be stale after a daemon
        // restart. Scan this boot too; the old boots only settle unreadable scans.
        let terminal_proof = source
            .terminal
            .as_ref()
            .and_then(|terminal| terminal.continuity.live_proof());
        let boots = source
            .proof
            .iter()
            .map(|proof| &proof.boot_id)
            .chain(terminal_proof.iter().map(|proof| &proof.boot_id))
            .chain(
                source
                    .owned_codex_listener
                    .iter()
                    .map(|listener| &listener.allocator.boot_id),
            )
            .chain(
                source
                    .terminal
                    .iter()
                    .filter_map(|terminal| terminal.owned_codex_listener.as_ref())
                    .map(|listener| &listener.allocator.boot_id),
            )
            .chain(holders.iter().flatten().map(|holder| &holder.boot))
            .collect::<Vec<_>>();
        let earlier_boot = !boots.is_empty()
            && boots
                .iter()
                .all(|boot| !boot.as_str().is_empty() && **boot != self.boot);
        let mut retained_processes = false;
        for holder in holders
            .iter()
            .flatten()
            .filter(|holder| holder.boot == self.boot)
        {
            if !crate::chat::runtime::codex_execution_abandoned(&holder.holder, &holder.root)? {
                // Surviving registry identities fence replacement, but prove
                // neither an identifiable Codex PID nor a bound server socket.
                retained_processes = true;
            }
        }
        let mut unreadable_listener = None;
        // Legacy panes still record their endpoint in argv. Inspect it even
        // without allocator or continuity evidence, including Codex's published
        // symlink target and sockets unlinked while a server remains bound.
        let mut endpoints = source
            .recorded_codex_socket()
            .into_iter()
            .collect::<Vec<_>>();
        endpoints.extend(
            source
                .owned_codex_listener
                .iter()
                .map(|listener| listener.socket.clone()),
        );
        if let Some(terminal) = &source.terminal {
            endpoints.extend(crate::chat::recorded_codex_socket(&terminal.launch));
            endpoints.extend(
                terminal
                    .owned_codex_listener
                    .iter()
                    .map(|listener| listener.socket.clone()),
            );
        }
        endpoints.sort();
        endpoints.dedup();
        let mut sockets = controls;
        for endpoint in endpoints {
            match std::fs::read_link(&endpoint) {
                Ok(target) => sockets.push(endpoint.with_file_name(target)),
                Err(error)
                    if error.kind() == io::ErrorKind::NotFound
                        || error.raw_os_error() == Some(libc::EINVAL) => {}
                Err(error) => {
                    unreadable_listener =
                        Some(format!("Cannot read Codex listener target: {error}"));
                }
            }
            sockets.push(endpoint);
        }
        let sockets = sockets
            .iter()
            .map(|socket| socket.as_path())
            .collect::<Vec<_>>();
        let table_scan = || {
            codex_listener_survives(
                &self.processes,
                source.id,
                source.launch.session_id.as_deref(),
                &sockets,
                self.exec_settle,
                // A process that has not published its arguments yet is usually
                // one in `execve`, which a loaded host can stretch past one
                // process's settle.
                self.starting_patience,
                self.deadline,
            )
        };
        #[cfg(not(target_os = "macos"))]
        let scan = table_scan();
        #[cfg(target_os = "macos")]
        let scan = if self.processes == Path::new("/proc") {
            darwin_codex_execution(
                source.id,
                source.launch.session_id.as_deref(),
                &sockets,
                self.deadline,
                &self.exit_patience,
            )
        } else {
            table_scan()
        };
        #[cfg(target_os = "linux")]
        let _ = inspection;
        #[cfg(target_os = "macos")]
        let scan = if inspection != CodexInspection::Writers
            && self.processes == Path::new("/proc")
            && !earlier_boot
            && matches!(scan, Ok(CodexExecution::Ended))
            && (source.proof.is_some()
                || source.terminal.is_some()
                || source.owned_codex_listener.is_some()
                || source.recorded_codex_socket().is_some()
                || holders.iter().any(Option::is_some))
            && !(holders.iter().all(Option::is_none)
                && (inspection == CodexInspection::StartupTeardown
                    || crate::chat::native_holder::inspect_closed_source(source, &self.boot)?))
        {
            Ok(CodexExecution::Unproved {
                reason: "No exact retirement proves the prior Darwin Codex writer is gone".into(),
            })
        } else {
            scan
        };
        if let Some(deadline) = self.deadline {
            check_deadline(deadline)?;
        }
        // An older source boot cannot settle a possibly current Darwin writer.
        // Callers with the exact issued source can separately inspect its close
        // receipt. The census also accepts successor and fresh descriptors.
        #[cfg(target_os = "macos")]
        let earlier_boot = earlier_boot && self.processes != Path::new("/proc");
        match (scan, retained_processes, unreadable_listener) {
            (Ok(running @ CodexExecution::Running { .. }), _, _) => Ok(running),
            (_, true, _) => Ok(CodexExecution::RetainedProcesses),
            (Err(reason), _, _) if reason == CODEX_PROCESS_STARTING => Err(reason),
            (Err(_), _, _) | (_, _, Some(_)) if earlier_boot => Ok(CodexExecution::Ended),
            (_, _, Some(reason)) => Err(reason),
            (result, _, _) => result,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CodexInspection {
    Writers,
    Retirement,
    StartupTeardown,
}

pub(super) const CODEX_PROCESS_STARTING: &str = "A process has not published its arguments yet";

/// How long a Codex proof looks again at processes still starting.
const CODEX_STARTING_PATIENCE: Duration = Duration::from_millis(1500);
/// The pause between those looks.
const STARTING_RETRY: Duration = Duration::from_millis(20);

#[cfg(test)]
static STARTING_PATIENCE_FOR_TEST: std::sync::OnceLock<Duration> = std::sync::OnceLock::new();

fn starting_patience() -> Duration {
    #[cfg(test)]
    if let Some(&patience) = STARTING_PATIENCE_FOR_TEST.get() {
        return patience;
    }
    CODEX_STARTING_PATIENCE
}

/// Let this test process's Codex proofs wait out processes still starting
/// for far longer than a correct host needs. The proof reads every process
/// of the user on the host, so a test that shares the host with others would
/// otherwise depend on how quickly their processes finish `execve`. Only for
/// an isolated rerun of one test; it stays within that rerun's own limit, so
/// a process that never settles still reports its refusal.
#[cfg(test)]
pub(super) fn wait_out_starting_processes_for_test() {
    let _ = STARTING_PATIENCE_FOR_TEST.set(Duration::from_secs(15));
}

fn saved_codex_execution(execution: CodexExecution) -> SavedExecution {
    match execution {
        CodexExecution::Ended => SavedExecution::Ended,
        CodexExecution::Running { .. } | CodexExecution::RetainedProcesses => {
            SavedExecution::Running
        }
        CodexExecution::Unproved { .. } => SavedExecution::Unchecked,
    }
}

/// The same execution proof used by source inspection, close and resume.
/// A socket or surviving process group need not identify a live process ID.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum CodexExecution {
    Ended,
    Running {
        pid: Option<u32>,
        socket: PathBuf,
    },
    /// Holder/group identities survive, without a verified writer or listener.
    RetainedProcesses,
    Unproved {
        reason: String,
    },
}

pub(super) fn codex_execution(source: &Session, boot: &crate::model::BootId) -> CodexExecution {
    if source.launch.provider != crate::agent::Provider::Codex {
        return CodexExecution::Unproved {
            reason: "The pane is not a Codex conversation".into(),
        };
    }
    ExecutionEvidence::codex(boot).codex_execution(source)
}

/// Whether the Codex writer, holder, and listener observations are clear.
/// A caller requiring exact retirement also verifies its issued receipt.
pub(super) fn codex_execution_ended(source: &Session, boot: &crate::model::BootId) -> bool {
    codex_execution(source, boot) == CodexExecution::Ended
}

/// What the evidence an upgrade requires before it replaces a service says
/// of what `source`'s execution left behind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ExecutionEnd {
    /// Nothing of it can still run: its proof names another kernel boot, or
    /// every owner of this boot is gone (see [`ExecutionEvidence::classify`]).
    Ended,
    /// A process or bound socket of it survives.
    Running,
    /// A process that could be its provider is still starting, so nothing
    /// can be told yet; asking again in a moment can.
    Starting,
    /// The evidence cannot tell, or does not cover this shape of pane.
    Unproved,
}

/// What remains of `source`'s execution. `owners` is the census of this
/// pane, each owner with whether its retirement is recorded, read from the
/// daemon's own store. An actor that ended without recording what it
/// confirmed has still ended: nothing of it remains to close, only nothing to
/// reopen.
pub(super) fn execution_end(
    source: &Session,
    boot: &crate::model::BootId,
    owners: Result<Vec<(crate::daemon::holder_registry::Record, bool)>, String>,
    owned_startup: Option<&Session>,
) -> ExecutionEnd {
    let census = owners.as_ref().map_err(Clone::clone).map(|owners| {
        owners
            .iter()
            .map(|(owner, _)| (source.id, owner.clone()))
            .collect()
    });
    let retired = owners.map(|owners| {
        owners
            .into_iter()
            .filter_map(|(owner, retired)| {
                retired.then_some(RetirementEvidence {
                    owner,
                    installed: false,
                    confirmed_session: None,
                })
            })
            .collect()
    });
    let evidence = ExecutionEvidence {
        census,
        retired,
        ..ExecutionEvidence::codex(boot)
    };
    let saved = if source.launch.provider == crate::agent::Provider::Codex {
        match evidence.codex_retirement(source, owned_startup) {
            CodexExecution::Unproved { reason } if reason == CODEX_PROCESS_STARTING => {
                return ExecutionEnd::Starting;
            }
            execution => saved_codex_execution(execution),
        }
    } else {
        evidence.classify(source)
    };
    match saved {
        SavedExecution::Ended
        | SavedExecution::Unrecorded
        | SavedExecution::ConflictingRetirements => ExecutionEnd::Ended,
        SavedExecution::Running => ExecutionEnd::Running,
        SavedExecution::Unproved | SavedExecution::Unchecked => ExecutionEnd::Unproved,
    }
}

/// Whether a Codex/cagents process of this user names the pane or conversation
/// in its arguments, or a socket is still bound at one of `sockets`. A
/// process shows no arguments once its group leader has released its memory,
/// and between `execve` and publishing its new ones. It is evidence of
/// absence only when none of its threads can run again, and a live thread
/// shows the arguments its leader no longer does (see [`threads`]). One that
/// still shows none is read again for up to `settle`; a published executable
/// keeps it unproved, while no executable or argv excludes a kernel thread.
///
/// Like any read of `/proc`, this judges the processes that exist as it
/// reads them, so it proves an absence only while nothing can launch a
/// writer. A Close holds that while it reads (see
/// [`crate::host::chat`]'s `settle_lost_execution`); a Start or Resume is
/// itself the one launch its admission lets through.
///
/// Processes still unproved after the whole table has been read are looked
/// at again, alone, for up to `patience`. One that has exited, or whose ID
/// now names a later process, is settled: it could write nothing. The table
/// is not read again, so processes that keep starting elsewhere on the host
/// cannot keep the answer from settling, and each look costs only the
/// processes it waits on.
fn codex_listener_survives(
    processes: &Path,
    pane: crate::model::TerminalId,
    conversation: Option<&str>,
    sockets: &[&Path],
    settle: Duration,
    patience: Duration,
    inspection_deadline: Option<Instant>,
) -> Result<CodexExecution, String> {
    let patience = Instant::now() + patience;
    let marker = format!("cagents-codex-{pane}");
    let process = CodexProcessJudge {
        marker: marker.as_bytes(),
        conversation,
        uid: crate::daemon::current_uid().to_string(),
    };
    let running = |pid: u32| {
        Ok(CodexExecution::Running {
            pid: Some(pid),
            socket: sockets
                .first()
                .map_or_else(PathBuf::new, |socket| socket.to_path_buf()),
        })
    };
    // Kernel threads never publish argv or an executable. Retry empty argv
    // within the same settle bound as exec, then exclude only processes with
    // neither argv nor an executable. A readable exe with unpublished argv
    // can still be a starting writer and must remain explicit uncertainty.
    let arguments = |path: &Path| {
        let remaining = inspection_deadline.map_or(settle, |deadline| {
            deadline
                .saturating_duration_since(Instant::now())
                .min(settle)
        });
        settled_arguments(path, remaining)
    };
    // The first reason the table could not be read whole, apart from
    // processes still starting, which `starting` holds instead.
    let mut unreadable = None;
    let mut starting = Vec::new();
    let entries = std::fs::read_dir(processes)
        .map_err(|error| format!("Cannot enumerate processes: {error}"))?;
    for entry in entries {
        if let Some(deadline) = inspection_deadline {
            check_deadline(deadline)?;
        }
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                unreadable.get_or_insert_with(|| format!("Cannot enumerate processes: {error}"));
                continue;
            }
        };
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        let path = entry.path();
        match process.judge(&path, arguments) {
            Ok(Judgement::Unrelated) => {}
            Ok(Judgement::Writer) => return running(pid),
            Ok(Judgement::Starting) => {
                // An identity it cannot read only stops it settling by
                // being replaced.
                let start = match process_start(&path) {
                    Started::At(start) => Some(start),
                    Started::Gone => continue,
                    Started::Unknown => None,
                };
                starting.push(StartingProcess { pid, path, start });
            }
            Err(reason) => {
                unreadable.get_or_insert(reason);
            }
        }
    }
    let bound = || {
        bound_socket(processes, sockets)
            .map(|socket| socket.map(|socket| CodexExecution::Running { pid: None, socket }))
            .map_err(|error| format!("Cannot inspect bound sockets: {error}"))
    };
    if starting.is_empty() {
        return match bound() {
            Ok(Some(running)) => Ok(running),
            Ok(None) => unreadable.map_or(Ok(CodexExecution::Ended), Err),
            Err(reason) => Err(unreadable.unwrap_or(reason)),
        };
    }
    // A process still starting outranks a socket table that cannot be read,
    // which is read again below.
    if let Ok(Some(running)) = bound() {
        return Ok(running);
    }
    let settled = match process.look_again(starting, patience, inspection_deadline, &mut unreadable)
    {
        LookedAgain::Writer(pid) => return running(pid),
        LookedAgain::Settled => true,
        LookedAgain::Starting => false,
    };
    // A process that finished starting may have bound a listener since the
    // table was read.
    match bound() {
        Ok(Some(running)) => Ok(running),
        _ if !settled => Err(CODEX_PROCESS_STARTING.into()),
        Ok(None) => unreadable.map_or(Ok(CodexExecution::Ended), Err),
        Err(reason) => Err(unreadable.unwrap_or(reason)),
    }
}

/// Inspect only pinned processes belonging to this account. A socket node
/// can outlive its listener, so a remaining node without a verified writer
/// is uncertainty. A writer that unlinked its listener is still detectable
/// through its exact issued arguments.
#[cfg(target_os = "macos")]
fn darwin_codex_execution(
    pane: crate::model::TerminalId,
    conversation: Option<&str>,
    sockets: &[&Path],
    deadline: Option<Instant>,
    patience: &Patience,
) -> Result<CodexExecution, String> {
    let marker = format!("cagents-codex-{pane}");
    let (writer, uncertainty) =
        darwin_codex_writer(deadline, patience, marker.as_bytes(), conversation)?;
    if let Some(writer) = writer {
        return Ok(CodexExecution::Running {
            pid: Some(writer.pid as u32),
            socket: sockets
                .first()
                .map_or_else(PathBuf::new, |path| path.to_path_buf()),
        });
    }
    for socket in sockets {
        match std::fs::symlink_metadata(socket) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("Cannot verify the prior Codex listener: {error}")),
            Ok(_) => return Ok(CodexExecution::RetainedProcesses),
        }
    }
    if let Some(reason) = uncertainty {
        return Err(reason);
    }
    Ok(CodexExecution::Ended)
}

#[cfg(target_os = "macos")]
fn darwin_codex_writer(
    deadline: Option<Instant>,
    patience: &Patience,
    marker: &[u8],
    conversation: Option<&str>,
) -> Result<
    (
        Option<crate::daemon::holder_registry::Process>,
        Option<String>,
    ),
    String,
> {
    let uid = crate::daemon::current_uid();
    let pids = crate::process::table::list(uid)
        .map_err(|error| format!("Cannot enumerate processes: {error}"))?;
    let mut uncertainty = None;
    for pid in pids
        .into_iter()
        .filter(|&pid| pid > 1 && pid != std::process::id())
    {
        if let Some(deadline) = deadline {
            check_deadline(deadline)?;
        }
        let observation = observe_darwin_codex_process(deadline, || {
            let Some(program) =
                crate::process::inspect_account_program(pid, uid, patience, |executable| {
                    let name = executable.file_name().unwrap_or_default();
                    named_codex_writer(name) || codex_interpreter(name)
                })?
            else {
                return Ok(None);
            };
            darwin_writer_matches(
                program.executable,
                &program.arguments,
                program.rewritten,
                marker,
                conversation,
            )
            .map(|matches| {
                matches.then_some(crate::daemon::holder_registry::Process {
                    pid: program.pid,
                    start: program.start,
                })
            })
        });
        match observation {
            Ok(Some(owner)) => return Ok((Some(owner), None)),
            Ok(None) => {}
            Err(error) => {
                uncertainty.get_or_insert_with(|| {
                    let reason = error.to_string();
                    if reason == CODEX_PROCESS_STARTING {
                        reason
                    } else {
                        format!("Cannot inspect possible Codex writer {pid}: {reason}")
                    }
                });
            }
        }
    }
    Ok((None, uncertainty))
}

#[cfg(target_os = "macos")]
fn observe_darwin_codex_process(
    deadline: Option<Instant>,
    mut observe: impl FnMut() -> io::Result<Option<crate::daemon::holder_registry::Process>>,
) -> io::Result<Option<crate::daemon::holder_registry::Process>> {
    let result = observe();
    if result
        .as_ref()
        .is_err_and(|error| matches!(error.raw_os_error(), Some(libc::EIO | libc::EINVAL)))
        && deadline.is_none_or(|deadline| {
            deadline.saturating_duration_since(Instant::now()) > STARTING_RETRY
        })
    {
        // XNU can fail to copy the argument stack while a process changes, and
        // answers EINVAL for one whose new task it hasn't opened to others yet.
        // Only another observation can establish unrelatedness or exit.
        std::thread::sleep(STARTING_RETRY);
        if deadline.is_none_or(|deadline| Instant::now() < deadline) {
            return observe();
        }
    }
    result
}

#[cfg(target_os = "macos")]
fn darwin_writer_matches(
    executable: io::Result<PathBuf>,
    argv: &[u8],
    rewritten: bool,
    marker: &[u8],
    conversation: Option<&str>,
) -> io::Result<bool> {
    if argv.iter().all(|&byte| byte == 0) {
        return Err(io::Error::other(CODEX_PROCESS_STARTING));
    }
    // Arguments can exclude this conversation even if proc_pidpath failed.
    // Arguments that do name it still need a verified Codex executable, and
    // arguments the process wrote over exclude nothing. An interpreter that
    // did so is not Codex: its launcher script keeps its arguments, and npm
    // and many development servers don't.
    match executable {
        Ok(path) if codex_writer_arguments(&path, argv, marker, conversation) => Ok(true),
        Ok(path) if rewritten && named_codex_writer(path.file_name().unwrap_or_default()) => {
            Err(io::Error::other("it wrote over its arguments"))
        }
        Ok(_) => Ok(false),
        Err(error) if rewritten || codex_writer_target(argv, marker, conversation) => Err(error),
        Err(_) => Ok(false),
    }
}

/// What one process of the table says of a Codex pane's execution.
enum Judgement {
    /// Another user's, a kernel thread, ended, or not a writer of the pane.
    Unrelated,
    /// A writer of the pane: its executable and arguments name it.
    Writer,
    /// Runnable with an executable, but no arguments yet, as in `execve`.
    Starting,
}

/// A process found starting.
struct StartingProcess {
    pid: u32,
    /// Its `/proc` entry.
    path: PathBuf,
    /// When it started, unless that could not be read.
    start: Option<u64>,
}

/// What looking again at the processes found starting told.
#[derive(Debug, PartialEq, Eq)]
enum LookedAgain {
    /// This one of them is a writer of the pane.
    Writer(u32),
    /// None of them is; each published other arguments, exited or was
    /// replaced by a later process.
    Settled,
    /// One was still starting when patience ran out.
    Starting,
}

/// Judges processes for [`codex_listener_survives`].
struct CodexProcessJudge<'a> {
    marker: &'a [u8],
    conversation: Option<&'a str>,
    uid: String,
}

impl CodexProcessJudge<'_> {
    fn judge(
        &self,
        path: &Path,
        arguments: impl FnOnce(&Path) -> Result<Option<Vec<u8>>, String>,
    ) -> Result<Judgement, String> {
        // The effective user, not the owner of `/proc/<pid>`, which becomes
        // root for a process that made itself non-dumpable.
        let status = match crate::process::stat::read_lossy(path.join("status")) {
            Ok(status) => status,
            Err(error) if inaccessible_process(&error) => return Ok(Judgement::Unrelated),
            Err(error) => return Err(format!("Cannot inspect process status: {error}")),
        };
        let effective = status
            .lines()
            .find_map(|line| line.strip_prefix("Uid:"))
            .and_then(|ids| ids.split_whitespace().nth(1))
            .ok_or("Cannot read a process's user")?;
        if effective != self.uid {
            return Ok(Judgement::Unrelated);
        }
        let argv = match arguments(path) {
            Ok(Some(argv)) => argv,
            Ok(None) => return Ok(Judgement::Unrelated),
            Err(reason) if reason == CODEX_PROCESS_STARTING => return Ok(Judgement::Starting),
            Err(reason) => return Err(reason),
        };
        // Identify the executable as well as its arguments: argv[0] can be
        // rewritten, and a command merely mentioning a path is no writer.
        let Some(executable) = process_executable(path)? else {
            return Ok(Judgement::Unrelated);
        };
        Ok(
            if codex_writer_arguments(&executable, &argv, self.marker, self.conversation) {
                Judgement::Writer
            } else {
                Judgement::Unrelated
            },
        )
    }

    /// Looks again at only the processes found `starting` until each has
    /// settled, for up to `patience`. One that has exited, or whose ID now
    /// names a later process, is settled. A reason one could not be read
    /// goes to `unreadable`, and settles it as a full read of the table would.
    fn look_again(
        &self,
        mut starting: Vec<StartingProcess>,
        patience: Instant,
        inspection_deadline: Option<Instant>,
        unreadable: &mut Option<String>,
    ) -> LookedAgain {
        while !starting.is_empty() {
            let now = Instant::now();
            if now >= patience || inspection_deadline.is_some_and(|deadline| now >= deadline) {
                return LookedAgain::Starting;
            }
            std::thread::sleep(STARTING_RETRY);
            let mut still = Vec::with_capacity(starting.len());
            for process in starting {
                // One look each: the table's read already waited out a settle.
                match self.judge(&process.path, |path| {
                    settled_arguments(path, Duration::ZERO)
                }) {
                    Ok(Judgement::Writer) => return LookedAgain::Writer(process.pid),
                    Ok(Judgement::Unrelated) => {}
                    Ok(Judgement::Starting) => {
                        // Read after the judgement: what was judged under a
                        // changed identity was a later process, which did not
                        // exist when the table was read.
                        let replaced = match process_start(&process.path) {
                            Started::At(now) => process.start.is_some_and(|start| start != now),
                            Started::Gone => true,
                            Started::Unknown => false,
                        };
                        if !replaced {
                            still.push(process);
                        }
                    }
                    Err(reason) => {
                        unreadable.get_or_insert(reason);
                    }
                }
            }
            starting = still;
        }
        LookedAgain::Settled
    }
}

/// When a process started, which names it across `execve` and tells it
/// from a later process given the same ID.
enum Started {
    At(u64),
    Gone,
    Unknown,
}

fn process_start(path: &Path) -> Started {
    match std::fs::read(path.join("stat")) {
        Ok(stat) => crate::model::agent_recovery::process_identity(&stat)
            .map_or(Started::Unknown, |(_, start)| Started::At(start)),
        Err(error) if gone(&error) => Started::Gone,
        Err(_) => Started::Unknown,
    }
}

/// The first of `sockets` still bound, by `/proc/net/unix`.
fn bound_socket(processes: &Path, sockets: &[&Path]) -> io::Result<Option<PathBuf>> {
    use std::os::unix::ffi::OsStrExt;
    let bound = std::fs::read(processes.join("net/unix"))?;
    // Paths may contain spaces: match the complete suffix after the columns.
    for line in bound.split(|byte| *byte == b'\n').skip(1) {
        for socket in sockets {
            let direct = socket.as_os_str().as_bytes();
            let matches = line.len() > direct.len()
                && line.ends_with(direct)
                && line[line.len() - direct.len() - 1] == b' ';
            // Long holder paths bind via a directory FD which closes after
            // bind. /proc/net/unix retains that alias, so resolving it later
            // would be wrong. The exact UUID basename still names this pane.
            let alias = !crate::daemon::holder_registry::socket_fits(socket)
                && line
                    .split(|byte| *byte == b' ')
                    .next_back()
                    .is_some_and(|path| {
                        path.strip_prefix(b"/proc/self/fd/")
                            .and_then(|rest| {
                                let slash = rest.iter().position(|byte| *byte == b'/')?;
                                let (fd, name) = rest.split_at(slash);
                                Some(
                                    !fd.is_empty()
                                        && fd.iter().all(u8::is_ascii_digit)
                                        && socket.file_name().is_some_and(|expected| {
                                            expected.as_bytes() == &name[1..]
                                        }),
                                )
                            })
                            .unwrap_or(false)
                    });
            if matches || alias {
                return Ok(Some(socket.to_path_buf()));
            }
        }
    }
    Ok(None)
}

/// This user's processes started to serve a Codex pane's listener, by the
/// `--listen unix://<socket>` its provider is given: the conversation's
/// provider, which a person closing it can end once its helper has gone (see
/// [`crate::daemon::lost_processes`]). A process that merely names the
/// listener, such as one listing its directory, is not one. A process still
/// starting is not judged: the next look sees it.
#[cfg(target_os = "linux")]
pub(super) fn codex_listener_providers(
    pane: crate::model::TerminalId,
    socket: &Path,
) -> Result<Vec<crate::daemon::holder_registry::Process>, String> {
    processes_serving_listener(Path::new("/proc"), pane, socket, EXEC_SETTLE)
}

#[cfg(target_os = "linux")]
fn processes_serving_listener(
    processes: &Path,
    pane: crate::model::TerminalId,
    socket: &Path,
    settle: Duration,
) -> Result<Vec<crate::daemon::holder_registry::Process>, String> {
    let marker = format!("cagents-codex-{pane}");
    let uid = crate::daemon::current_uid().to_string();
    let mut serving = Vec::new();
    let entries = std::fs::read_dir(processes)
        .map_err(|error| format!("Cannot enumerate processes: {error}"))?;
    for entry in entries {
        let entry = entry.map_err(|error| format!("Cannot enumerate processes: {error}"))?;
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<i32>().ok())
        else {
            continue;
        };
        let path = entry.path();
        let status = match crate::process::stat::read_lossy(path.join("status")) {
            Ok(status) => status,
            Err(error) if inaccessible_process(&error) => continue,
            Err(error) => return Err(format!("Cannot inspect process status: {error}")),
        };
        // The effective user, as in [`codex_listener_survives`].
        if status
            .lines()
            .find_map(|line| line.strip_prefix("Uid:"))
            .and_then(|ids| ids.split_whitespace().nth(1))
            != Some(uid.as_str())
        {
            continue;
        }
        let argv = match settled_arguments(&path, settle) {
            Ok(Some(argv)) => argv,
            Ok(None) => continue,
            Err(reason) if reason == CODEX_PROCESS_STARTING => continue,
            Err(reason) => return Err(reason),
        };
        if !argv
            .windows(marker.len())
            .any(|window| window == marker.as_bytes())
            || !serves_listener(socket, &argv)
        {
            continue;
        }
        // Read after the arguments: an identity that changed meanwhile names
        // a later process, which the next scan judges afresh.
        let start = match std::fs::read(path.join("stat")) {
            Ok(stat) => crate::model::agent_recovery::process_identity(&stat)
                .map(|(_, start)| start)
                .ok_or("A process has an unreadable identity")?,
            Err(error) if gone(&error) => continue,
            Err(error) => return Err(format!("Cannot inspect a process: {error}")),
        };
        serving.push(crate::daemon::holder_registry::Process { pid, start });
    }
    Ok(serving)
}

/// Whether `argv` gives exactly `socket` to listen on, as `--listen
/// unix://<socket>` or `--listen=unix://<socket>`.
#[cfg(any(target_os = "linux", test))]
fn serves_listener(socket: &Path, argv: &[u8]) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let mut endpoint = b"unix://".to_vec();
    endpoint.extend_from_slice(socket.as_os_str().as_bytes());
    let mut joined = b"--listen=".to_vec();
    joined.extend_from_slice(&endpoint);
    let arguments: Vec<&[u8]> = argv.split(|byte| *byte == 0).collect();
    arguments.contains(&joined.as_slice())
        || arguments
            .windows(2)
            .any(|pair| pair[0] == b"--listen" && pair[1] == endpoint.as_slice())
}

/// A process's arguments, read again for up to `settle` while it shows none
/// (see [`codex_listener_survives`]). `Ok(None)` is a kernel thread or a
/// process that has ended.
fn settled_arguments(path: &Path, settle: Duration) -> Result<Option<Vec<u8>>, String> {
    let deadline = Instant::now() + settle;
    settled_process_arguments(
        || {
            let observation = process_arguments(path)?;
            if matches!(observation, Threads::Unsettled)
                && Instant::now() >= deadline
                && process_executable(path)?.is_none()
            {
                // Recheck every thread after exe: publication between
                // the reads must not look like a kernel thread.
                return process_arguments_after_settle(path);
            }
            Ok(observation)
        },
        || {
            if Instant::now() >= deadline {
                return Err(CODEX_PROCESS_STARTING.into());
            }
            std::thread::sleep(Duration::from_millis(2));
            Ok(())
        },
    )
}

fn codex_writer_arguments(
    executable: &Path,
    argv: &[u8],
    marker: &[u8],
    conversation: Option<&str>,
) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let name = executable.file_name().unwrap_or_default();
    // Interpreter installations publish the script as argv[1]. Verify the
    // interpreter too, so `ls /path/codex` or `exec -a codex ls` cannot acquire
    // writer identity. Native Codex is identified even with a rewritten argv[0].
    let script = codex_interpreter(name)
        && argv.split(|byte| *byte == 0).nth(1).is_some_and(|script| {
            Path::new(std::ffi::OsStr::from_bytes(script))
                .file_name()
                .is_some_and(|name| named_codex_writer(name) || name == "codex.js")
        });
    (named_codex_writer(name) || script) && codex_writer_target(argv, marker, conversation)
}

fn codex_writer_target(argv: &[u8], marker: &[u8], conversation: Option<&str>) -> bool {
    argv.split(|byte| *byte == 0).any(|arg| {
        arg.windows(marker.len()).any(|window| window == marker)
            || conversation
                .filter(|id| !id.is_empty())
                .is_some_and(|id| arg.windows(id.len()).any(|window| window == id.as_bytes()))
    })
}

fn named_codex_writer(name: &std::ffi::OsStr) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let name = name.as_bytes();
    let name = name.strip_suffix(b" (deleted)").unwrap_or(name);
    matches!(name, b"codex" | b"cagents" | b"cagentsd") || name.starts_with(b"cagents-")
}

fn codex_interpreter(name: &std::ffi::OsStr) -> bool {
    use std::os::unix::ffi::OsStrExt;
    name.to_str()
        .is_some_and(crate::agent::Provider::is_interpreter)
        || matches!(
            name.as_bytes(),
            b"sh" | b"bash" | b"dash" | b"python" | b"python3"
        )
}

/// A leader that called pthread_exit no longer exposes /proc/PID/exe even
/// while a sibling still runs the shared executable. Its thread path does.
fn process_executable(process: &Path) -> Result<Option<PathBuf>, String> {
    let unreadable = |error: io::Error| format!("Cannot inspect process executable: {error}");
    match std::fs::read_link(process.join("exe")) {
        Ok(executable) => return Ok(Some(executable)),
        Err(error) if inaccessible_process(&error) => {}
        Err(error) => return Err(unreadable(error)),
    }
    let threads = match std::fs::read_dir(process.join("task")) {
        Ok(threads) => threads,
        Err(error) if inaccessible_process(&error) => return Ok(None),
        Err(error) => return Err(unreadable(error)),
    };
    for thread in threads {
        let thread = match thread {
            Ok(thread) => thread,
            Err(error) if inaccessible_process(&error) => continue,
            Err(error) => return Err(unreadable(error)),
        };
        match std::fs::read_link(thread.path().join("exe")) {
            Ok(executable) => return Ok(Some(executable)),
            Err(error) if inaccessible_process(&error) => {}
            Err(error) => return Err(unreadable(error)),
        }
    }
    Ok(None)
}

fn process_arguments_after_settle(path: &Path) -> Result<Threads, String> {
    // A leader may show no argv while a live sibling publishes them. Repeat
    // the complete thread-aware observation before excluding this process.
    match process_arguments(path)? {
        Threads::Unsettled => Ok(Threads::Ended),
        observation => Ok(observation),
    }
}

fn inaccessible_process(error: &io::Error) -> bool {
    gone(error) || matches!(error.raw_os_error(), Some(libc::EACCES | libc::EPERM))
}

/// A process or thread no longer found, or a thread whose id an `execve`
/// from another of its threads took.
fn gone(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound || error.raw_os_error() == Some(libc::ESRCH)
}

/// What the threads of a process showing no arguments say about it.
enum Threads {
    /// None can run again, so the process can write nothing.
    Ended,
    /// A live thread shows the arguments of the memory the threads share,
    /// which a group leader that exited early no longer shows.
    Arguments(Vec<u8>),
    /// One may still run but shows no arguments yet, as during `execve`.
    Unsettled,
}

/// One observation of a process that may be publishing or releasing its memory.
/// Absence of arguments alone does not establish that it has ended.
fn process_arguments(process: &Path) -> Result<Threads, String> {
    match std::fs::read(process.join("cmdline")) {
        Ok(argv) if argv.is_empty() => threads(process),
        Ok(argv) => Ok(Threads::Arguments(argv)),
        Err(error) if inaccessible_process(&error) => Ok(Threads::Ended),
        Err(error) => Err(format!("Cannot inspect process arguments: {error}")),
    }
}

/// Read again only when a runnable process has not published its arguments.
/// The caller owns the wait budget; exhausting it cannot establish absence.
fn settled_process_arguments(
    mut observe: impl FnMut() -> Result<Threads, String>,
    mut wait: impl FnMut() -> Result<(), String>,
) -> Result<Option<Vec<u8>>, String> {
    loop {
        match observe()? {
            Threads::Ended => return Ok(None),
            Threads::Arguments(argv) => return Ok(Some(argv)),
            Threads::Unsettled => wait()?,
        }
    }
}

/// Reads every thread of a process. It has ended once none can run again:
/// each is a zombie, exiting (`PF_EXITING`) or has `SIGKILL` pending, which a
/// group exit sends every other thread before they run again. The last one
/// out tears down the shared memory, which takes a while for a large process
/// under load. A thread that cannot run cannot create another, so the
/// threads listed again afterwards must all be ones already read. The leader
/// is read last: a thread that runs `execve` takes the leader's id, and stops
/// being found under its own, only once the old leader has gone.
fn threads(process: &Path) -> Result<Threads, String> {
    let unreadable = |error: io::Error| format!("Cannot inspect process threads: {error}");
    let list = || -> Result<Option<Vec<std::ffi::OsString>>, String> {
        let threads = match std::fs::read_dir(process.join("task")) {
            Ok(threads) => threads,
            Err(error) if inaccessible_process(&error) => return Ok(None),
            Err(error) => return Err(unreadable(error)),
        };
        threads
            .map(|thread| thread.map(|thread| thread.file_name()).map_err(unreadable))
            .collect::<Result<_, _>>()
            .map(Some)
    };
    let Some(mut read) = list()? else {
        return Ok(Threads::Ended);
    };
    let leader = process.file_name();
    read.sort_by_key(|thread| Some(thread.as_os_str()) == leader);
    let mut unsettled = false;
    for thread in &read {
        let thread = process.join("task").join(thread);
        if thread_ended(&thread)? {
            continue;
        }
        match std::fs::read(thread.join("cmdline")) {
            Ok(argv) if !argv.is_empty() => return Ok(Threads::Arguments(argv)),
            Ok(_) => unsettled = true,
            Err(error) if inaccessible_process(&error) => unsettled = true,
            Err(error) => return Err(unreadable(error)),
        }
    }
    if unsettled {
        return Ok(Threads::Unsettled);
    }
    match list()? {
        None => return Ok(Threads::Ended),
        Some(listed) if listed.iter().any(|thread| !read.contains(thread)) => {
            return Ok(Threads::Unsettled);
        }
        Some(_) => {}
    }
    // A thread created after the first listing can still have taken the
    // leader's id by `execve` before the second; only the leader's id can
    // change hands, so reading it once more settles that.
    let leader = match leader {
        Some(leader) => process.join("task").join(leader),
        None => return Ok(Threads::Unsettled),
    };
    Ok(if thread_ended(&leader)? {
        Threads::Ended
    } else {
        Threads::Unsettled
    })
}

/// Whether one thread can never run again: reaped, a zombie, exiting
/// (`PF_EXITING`), or with `SIGKILL` pending. A status it cannot read
/// whole says it can.
fn thread_ended(thread: &Path) -> Result<bool, String> {
    let unreadable = |error: io::Error| format!("Cannot inspect process exit state: {error}");
    let stat = match std::fs::read(thread.join("stat")) {
        Ok(stat) => stat,
        Err(error) if inaccessible_process(&error) => return Ok(true),
        Err(error) => return Err(unreadable(error)),
    };
    // Fields after the command name begin at state (3); flags is field 9.
    let fields = crate::model::agent_recovery::process_stat_fields(&stat)
        .map(Iterator::collect::<Vec<_>>)
        .unwrap_or_default();
    let Some(flags) = fields.get(6).and_then(|flags| flags.parse::<u64>().ok()) else {
        return Ok(false);
    };
    if matches!(fields[0], "Z" | "X") || flags & PF_EXITING != 0 {
        return Ok(true);
    }
    let status = match crate::process::stat::read_lossy(thread.join("status")) {
        Ok(status) => status,
        Err(error) if inaccessible_process(&error) => return Ok(true),
        Err(error) => return Err(unreadable(error)),
    };
    Ok(status
        .lines()
        .filter_map(|line| {
            line.strip_prefix("SigPnd:")
                .or_else(|| line.strip_prefix("ShdPnd:"))
        })
        .any(|mask| {
            u64::from_str_radix(mask.trim(), 16)
                .is_ok_and(|mask| mask & 1 << (libc::SIGKILL - 1) != 0)
        }))
}

/// How long one process may take to publish its arguments after `execve`.
const EXEC_SETTLE: Duration = Duration::from_millis(100);

/// `PF_EXITING`, set once a thread enters `do_exit`.
const PF_EXITING: u64 = 0x4;

/// The census owners whose retirement the store records, read like the census.
fn read_retired_owners(path: &Path) -> Result<Vec<RetirementEvidence>, String> {
    use rusqlite::{Connection, OpenFlags, config::DbConfig};
    let db = Connection::open_with_flags(
        crate::secure_file::sqlite_path(path),
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|error| error.to_string())?;
    db.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
        .map_err(|error| error.to_string())?;
    db.busy_timeout(Duration::from_secs(2))
        .map_err(|error| error.to_string())?;
    let mut statement = db
        .prepare(
            "SELECT o.actor, o.ownership, r.receipt FROM native_actor_ownerships o \
             JOIN native_actor_retirements r ON r.actor = o.actor ORDER BY o.actor LIMIT ?1",
        )
        .map_err(|error| error.to_string())?;
    let mut rows = statement
        .query([MAX_CENSUS_ROWS as i64 + 1])
        .map_err(|error| error.to_string())?;
    let mut retired = Vec::new();
    while let Some(row) = rows.next().map_err(|error| error.to_string())? {
        if retired.len() >= MAX_CENSUS_ROWS {
            return Err("The retained actor census exceeds its inspection bound".into());
        }
        let actor: String = row.get(0).map_err(|error| error.to_string())?;
        let ownership: String = row.get(1).map_err(|error| error.to_string())?;
        let ownership: crate::host::model::NativeActorOwnership =
            match serde_json::from_str(&ownership) {
                Ok(ownership) => ownership,
                Err(error) => {
                    let (_, owner) = crate::host::model::unknown_providers_owner(&ownership)
                        .ok_or_else(|| error.to_string())?;
                    retired.push(RetirementEvidence {
                        owner,
                        installed: false,
                        confirmed_session: None,
                    });
                    continue;
                }
            };
        let receipt = row
            .get_ref(2)
            .ok()
            .filter(|_| !ownership.is_pending() && actor == ownership.actor().to_string())
            .and_then(|receipt| receipt.as_str().ok())
            .and_then(|receipt| {
                crate::host::model::NativeActorRetirement::decode(ownership.actor(), receipt).ok()
            })
            .filter(|receipt| !receipt.is_pending() && receipt.owner() == ownership.owner());
        retired.push(RetirementEvidence {
            owner: ownership.owner().clone(),
            installed: receipt.is_some(),
            confirmed_session: receipt
                .and_then(|receipt| receipt.confirmed_session().map(str::to_owned)),
        });
    }
    Ok(retired)
}

/// One read transaction over the census, opened read-only: no schema
/// admission, migration, checkpoint or lock beyond SQLite's shared read.
fn read_census(path: &Path) -> Result<Census, String> {
    use rusqlite::{Connection, OpenFlags, config::DbConfig};
    let db = Connection::open_with_flags(
        crate::secure_file::sqlite_path(path),
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|error| error.to_string())?;
    db.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
        .map_err(|error| error.to_string())?;
    db.busy_timeout(Duration::from_secs(2))
        .map_err(|error| error.to_string())?;
    let mut statement = db
        .prepare("SELECT ownership FROM native_actor_ownerships ORDER BY actor LIMIT ?1")
        .map_err(|error| error.to_string())?;
    let rows = statement
        .query_map([MAX_CENSUS_ROWS as i64 + 1], |row| row.get::<_, String>(0))
        .map_err(|error| error.to_string())?;
    let mut census = Vec::new();
    for (index, row) in rows.enumerate() {
        if index >= MAX_CENSUS_ROWS {
            return Err("The retained actor census exceeds its inspection bound".into());
        }
        let encoded = row.map_err(|error| error.to_string())?;
        census.push(
            match serde_json::from_str::<crate::host::model::NativeActorOwnership>(&encoded) {
                Ok(ownership) => (ownership.source().id, ownership.owner().clone()),
                Err(error) => crate::host::model::unknown_providers_owner(&encoded)
                    .ok_or_else(|| error.to_string())?,
            },
        );
    }
    Ok(census)
}

/// A live Codex conversation can outlast more daemon generations than its
/// source keeps upgrade aliases for, so a pane its window never reattached
/// still holds an older issued proof that the source no longer resolves. When
/// the source lists that conversation under its current proof and every other
/// issued field is identical, including the listener its original allocator
/// issued, the pane names exactly that conversation. The conversation migrates
/// as the source's live work and is qualified as such above; the update does
/// not change whether this pane can reattach, which the source already refuses.
fn relisted_codex_conversation(
    saved: &Session,
    inventory: &[Session],
    proof: &HostSessionProof,
    require_resumable: bool,
) -> bool {
    if !saved.owns_codex_listener()
        || !saved.has_valid_native_continuity()
        || saved
            .proof
            .as_ref()
            .is_none_or(|issued| !issued.is_complete() || issued == proof)
    {
        return false;
    }
    let mut current = saved.clone();
    current.proof = Some(proof.clone());
    let mut listed = inventory.iter().filter(|live| live.id == saved.id);
    match (listed.next(), listed.next()) {
        (Some(live), None) => {
            handoff::issued_chat_matches(live, &current)
                && validate_live_chat(live, require_resumable).is_ok()
        }
        _ => false,
    }
}

/// Classify again against the final roster: a pane adopted since the first
/// look is held and qualifies like any live chat, and an owner that started
/// since then is no longer Ended. Only a pane the source does not list and
/// whose execution has ended is exempt from exact qualification.
fn provider_name(provider: crate::agent::Provider) -> &'static str {
    match provider {
        crate::agent::Provider::Claude => "Claude",
        crate::agent::Provider::Codex => "Codex",
        crate::agent::Provider::Omp => "OMP",
        crate::agent::Provider::Antigravity => "Antigravity",
        crate::agent::Provider::Muse => "Muse",
        crate::agent::Provider::OpenCode => "OpenCode",
        crate::agent::Provider::Vibe => "Mistral Vibe",
    }
}

fn saved_chat_problem(
    source: &Session,
    inventory: &[Session],
    evidence: &ExecutionEvidence,
    qualify: impl FnOnce() -> Result<(), String>,
) -> Option<(String, &'static str)> {
    let execution = (!inventory.iter().any(|live| live.id == source.id))
        .then(|| evidence.classify_for_resume(source));
    if execution == Some(SavedExecution::Ended) {
        return None;
    }
    let stopped_reason = match execution {
        Some(SavedExecution::Unrecorded) => Some("ended before it recorded its conversation"),
        Some(SavedExecution::ConflictingRetirements) => {
            Some("its retired Claude actors confirmed different conversations")
        }
        _ => None,
    };
    if let Some(reason) = stopped_reason {
        return Some((
            reason.into(),
            "Choose Resume conversation in the new tab (+) menu to find a saved conversation, or start a new conversation",
        ));
    }
    qualify().err().map(|_| {
        if execution == Some(SavedExecution::Running) {
            let pid = evidence.running_pid(source);
            (
                match pid {
                    Some(pid) => format!(
                        "{} is still running outside cagents (pid {pid})",
                        provider_name(source.launch.provider)
                    ),
                    None => format!(
                        "{} is still running outside cagents",
                        provider_name(source.launch.provider)
                    ),
                },
                "Stop that process, then open its tab; if the conversation doesn't reopen, the tab says what to do",
            )
        } else if execution == Some(SavedExecution::Unchecked) {
            (UNCHECKED.into(), CHAT_RECOVERY)
        } else {
            (
                "its conversation could not be confirmed".into(),
                CHAT_RECOVERY,
            )
        }
    })
}

fn check_deadline(deadline: Instant) -> Result<(), String> {
    if Instant::now() >= deadline {
        return Err(
            "Source pane inspection exceeded its bounded budget; source windows remain usable"
                .into(),
        );
    }
    Ok(())
}

/// Record accepted live consoles before exact destination qualification.
/// A replacement begins Blocked; the same review producer promotes qualified
/// pairs to Reconnects. Keeping the source needs no migration capability.
fn record_live_console_outcomes(
    inspection: &mut SourceInspection,
    terminals: &[TerminalDescriptor],
    proof: &HostSessionProof,
    require_resumable: bool,
) {
    for terminal in terminals {
        if terminal.session.continuity.can_resume_live(proof)
            && crate::agent_execution::console_agent(&terminal.session.launch).is_some()
        {
            record_console_outcome(
                inspection,
                terminal.session.id,
                if require_resumable {
                    ConsoleCapability::Blocked
                } else {
                    ConsoleCapability::Continues
                },
            );
        }
    }
}

/// One review producer for both direct continuity and qualified reconnection.
/// The console-relaunch implementation's existing boolean qualifier can feed
/// this function directly: true records Reconnects, false records Blocked.
/// Preflight consumes the recorded capability without requalifying the pane.
fn record_console_outcome(
    inspection: &mut SourceInspection,
    id: crate::model::TerminalId,
    capability: impl Into<ConsoleCapability>,
) {
    let kind = inspection
        .details
        .panes
        .get(&id)
        .map(|pane| pane.kind)
        .or_else(|| {
            inspection
                .details
                .console_capabilities
                .get(&id)
                .map(|review| review.kind)
        })
        .unwrap_or(crate::update::impact::SessionKind::NativeChat);
    inspection.record_console_outcome(id, kind, capability);
}

// A foreground process hint is an observation of the retained PTY, not an
// issued launch or a choice of provider/thread to resume. Match the exact
// complete proof and all immutable fields across Live/Detached presentation.
fn issued_terminal_matches(
    authoritative: &crate::model::TerminalSession,
    saved: &crate::model::TerminalSession,
) -> bool {
    let Some(proof) = authoritative
        .continuity
        .live_proof()
        .filter(|proof| proof.is_complete())
    else {
        return false;
    };
    if saved.continuity.live_proof().as_ref() != Some(&proof) {
        return false;
    }
    let mut normalized = authoritative.clone();
    normalized.continuity = saved.continuity.clone();
    normalized.resume_hint = saved.resume_hint.clone();
    normalized == *saved
}

fn qualify_terminal(
    saved: &crate::model::TerminalSession,
    terminals: &[TerminalDescriptor],
    proof: &HostSessionProof,
) -> Result<(), String> {
    let old = saved
        .continuity
        .live_proof()
        .filter(|proof| proof.is_complete())
        .ok_or("Saved terminal has no complete source ownership")?;
    let matches = terminals
        .iter()
        .filter(|terminal| {
            if !terminal.session.continuity.can_resume_live(proof) {
                return false;
            }
            if &old == proof {
                issued_terminal_matches(&terminal.session, saved)
            } else {
                old.boot_id == proof.boot_id
                    && terminal
                        .upgrade_sources
                        .iter()
                        .any(|source| issued_terminal_matches(source, saved))
            }
        })
        .count();
    if matches != 1 {
        return Err("Saved terminal source is absent or ambiguous".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests;

#[cfg(test)]
fn qualify(
    saved: &Session,
    inventory: &[Session],
    proof: &HostSessionProof,
    resolve: impl FnMut(&Session) -> Result<Session, String>,
) -> Result<(), String> {
    qualify_with_mode(saved, inventory, proof, true, resolve)
}

fn qualify_with_mode(
    saved: &Session,
    inventory: &[Session],
    proof: &HostSessionProof,
    require_resumable: bool,
    mut resolve: impl FnMut(&Session) -> Result<Session, String>,
) -> Result<(), String> {
    let resolved;
    let source = if saved.proof.as_ref() == Some(proof)
        && inventory.iter().any(|live| live.id == saved.id)
    {
        saved
    } else {
        resolved = resolve(saved)?;
        if !crate::chat::is_upgrade_recovery(saved, &resolved)
            && !crate::chat::is_upgrade_identity_learning(saved, &resolved)
        {
            return Err("Saved conversation resolution changed its issued identity".into());
        }
        &resolved
    };
    let live = inventory
        .iter()
        .find(|live| {
            if handoff::issued_chat_matches(live, source) {
                return true;
            }
            // A current pane may not have observed the live actor's first
            // identity yet. Inspection can take that identity from exact,
            // authenticated current inventory. Recovery aliases remain exact
            // and cannot erase a previously issued known identity.
            if saved.proof.as_ref() == Some(proof) && source.launch.session_id.is_none() {
                let mut observed = source.clone();
                observed.launch.session_id = live.launch.session_id.clone();
                return handoff::issued_chat_matches(live, &observed);
            }
            false
        })
        .ok_or("Saved conversation has no exact current source owner")?;
    if require_resumable {
        handoff::validate_chat_source(source, &live.launch)
    } else {
        Ok(())
    }
}

fn validate_live_chat(session: &Session, require_resumable: bool) -> Result<(), String> {
    if !session.has_valid_native_continuity()
        || session.owned_codex_listener.is_some() && !session.owns_codex_listener()
        || session.terminal.as_ref().is_some_and(|terminal| {
            terminal.id != session.id
                || terminal.continuity.live_proof().as_ref() != session.proof.as_ref()
        })
    {
        return Err("Source conversation ownership evidence is inconsistent".into());
    }
    if require_resumable {
        handoff::validate_chat_source(session, &session.launch)
    } else {
        Ok(())
    }
}

/// The updater passes private source recipes through an inherited sealed fd,
/// never through process arguments. Capture precedes any old-daemon close.
fn retain_floor_entry() -> Option<Result<(), String>> {
    let arguments = std::env::args_os().skip(1).collect::<Vec<_>>();
    if arguments.first().is_none_or(|argument| {
        argument != "--retain-update-floor" && argument != "--capture-update-floor"
    }) {
        return None;
    }
    Some((|| {
        crate::instance::validate_stage_guard().map_err(
            |_| "Retaining stopped panes requires the active authenticated update fence",
        )?;
        if arguments.len() != 2 {
            return Err("Invalid stopped update pane arguments".into());
        }
        let file = std::fs::File::open(&arguments[1]).map_err(|e| e.to_string())?;
        use std::io::Read;
        let mut bytes = Vec::new();
        file.take(8 * 1024 * 1024 + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| e.to_string())?;
        if bytes.len() > 8 * 1024 * 1024 {
            return Err("Stopped update panes exceed their limit".into());
        }
        let mut record: crate::upgrade::floor::Record =
            serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        let capturing = arguments[0] == "--capture-update-floor";
        if !capturing {
            if record
                .snapshots
                .iter()
                .any(|saved| !record.chats.contains(&saved.source))
                || record
                    .presentations
                    .iter()
                    .any(|pane| !record.contains_capture_source(&pane.session))
                || record
                    .aliases
                    .iter()
                    .any(|alias| !record.contains_capture_source(alias))
            {
                return Err("Stopped pane evidence does not match its acknowledged source".into());
            }
            return record.save();
        }
        if !record.presentations.is_empty()
            || !record.snapshots.is_empty()
            || !record.aliases.is_empty()
        {
            return Err("Stopped pane capture cannot import caller evidence".into());
        }
        let mut budget = crate::persistence::MigrationInspectionBudget::new(
            Instant::now() + Duration::from_secs(30),
        );
        for path in crate::instance::window_database_paths().map_err(|error| error.to_string())? {
            if let Ok(panes) =
                crate::persistence::read_labeled_migration_sessions_with_budget(&path, &mut budget)
            {
                for pane in panes {
                    if let CardKind::Chat(saved) = pane.kind
                        && record
                            .chats
                            .iter()
                            .any(|source| crate::upgrade::floor::same_allocation(source, &saved))
                        && !record.aliases.contains(&saved)
                    {
                        record.aliases.push(saved);
                    }
                }
            }
        }
        super::model::floor::capture_presentations(&mut record)?;
        // ChatClose returns its final snapshot itself. A service shutdown has
        // no per-chat acknowledgement, so capture that page immediately before
        // stopping it. No capture is durable until an action is acknowledged.
        if record.service_stopped && !record.chats.is_empty() {
            let socket = crate::terminal_ipc::daemon_socket_path().map_err(|e| e.to_string())?;
            let mut client = crate::update::source::Client::connect(&socket).ok();
            if let Some(client) = &client
                && (client.proof() != &record.source || client.protocol() != record.protocol)
            {
                return Err("The source changed before its transcript capture".into());
            }
            for source in record.chats.clone() {
                let captured = client
                    .as_mut()
                    .ok_or_else(|| {
                        "The old service could not provide its transcript preview".to_owned()
                    })
                    .and_then(|client| {
                        client
                            .capture_chat_snapshot(source.clone())
                            .map_err(|error| error.to_string())
                    });
                match captured {
                    Ok(snapshot) => record.acknowledge_snapshot(&source, snapshot)?,
                    Err(error) => record.snapshots.push(stopped_snapshot(&source, Err(error))),
                }
            }
        }
        let bytes = record.encode_capture()?;
        io::stdout()
            .lock()
            .write_all(&bytes)
            .map_err(|error| error.to_string())
    })())
}

fn stopped_snapshot(
    source: &Session,
    captured: Result<crate::chat::Snapshot, String>,
) -> crate::upgrade::floor::StoppedSnapshot {
    match captured {
        Ok(snapshot) => crate::upgrade::floor::StoppedSnapshot {
            source: source.clone(), snapshot, limitation: None,
        },
        Err(_) => crate::upgrade::floor::StoppedSnapshot {
            source: source.clone(),
            snapshot: crate::chat::Snapshot {
                session_id: source.launch.session_id.clone(), exited: true, ..Default::default()
            },
            limitation: Some(if source.launch.session_id.is_some() {
                "The old service could not provide a transcript preview. The saved conversation is kept; Resume loads its full history."
            } else {
                "The old service could not provide a transcript preview, and no conversation was recorded. Start a new conversation to continue."
            }.into()),
        },
    }
}

#[cfg(test)]
mod floor_capture_tests {
    #[test]
    fn an_unattachable_source_still_gets_a_stopped_snapshot() {
        let source = crate::chat::Session {
            id: crate::model::TerminalId::new(),
            launch: crate::chat::Launch {
                provider: crate::agent::Provider::Claude,
                recipe: crate::model::LaunchRecipe {
                    program: "claude".into(),
                    arguments: vec![],
                    working_directory: "/work".into(),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                session_id: None,
                draft_model: None,
            },
            proof: None,
            terminal: None,
            owned_codex_listener: None,
            native_continuity: Default::default(),
        };
        let saved = super::stopped_snapshot(&source, Err("attachment refused".into()));
        assert_eq!(saved.source, source);
        assert!(saved.snapshot.exited);
        assert!(
            saved
                .limitation
                .as_ref()
                .unwrap()
                .contains("no conversation was recorded")
        );
        assert!(!saved.limitation.as_ref().unwrap().contains("Resume loads"));
        let mut recorded = source;
        recorded.launch.session_id = Some("recorded".into());
        let saved = super::stopped_snapshot(&recorded, Err("attachment refused".into()));
        assert!(
            saved
                .limitation
                .as_ref()
                .unwrap()
                .contains("Resume loads its full history")
        );
    }
}
