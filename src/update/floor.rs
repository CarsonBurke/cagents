//! Candidate-owned fallback for source daemons that cannot checkpoint work.
use super::floor_display::{StopList, chat_item_with_state, terminal_item};
#[cfg(target_os = "linux")]
use super::in_flight::InFlight;
#[cfg(any(test, target_os = "linux", feature = "update-worker"))]
use super::in_flight::{Fate, Outcome, ResumePoint};
use super::*;
use crate::model::TerminalId;
use crate::terminal_ipc::TerminalDescriptor;
#[cfg(any(test, target_os = "linux", feature = "update-worker"))]
use crate::upgrade::handoff::{UnattachedDisposition, UnattachedSummary};
use std::collections::{BTreeMap, BTreeSet};

#[cfg(any(test, feature = "update-worker"))]
mod quiescence;
#[cfg(any(test, feature = "update-worker"))]
pub(super) use quiescence::{Survivors, quiesce};

/// The command that runs this job's update from a terminal, where stopping
/// live work can be confirmed.
#[cfg(any(test, feature = "update-worker"))]
pub(super) fn terminal_command(state: &Path, job: &UpdateJob) -> Result<String, UpdateError> {
    let request: UpdateRequest = serde_json::from_slice(&read_private(
        &state.join(format!("{}.request", job.id)),
        SMALL_ASSET_LIMIT,
    )?)?;
    Ok(match request {
        UpdateRequest::Release(release) | UpdateRequest::ReleaseFromTerminal(release) => {
            format!("cagents daemon upgrade --version {}", release.version)
        }
        _ => "cagents daemon upgrade".to_owned(),
    })
}

#[cfg(any(test, feature = "update-worker"))]
pub(super) fn terminal_confirmation(state: &Path, job: &UpdateJob) -> Result<String, UpdateError> {
    let command = terminal_command(state, job)?;
    Ok(format!(
        "Stopping live work needs confirmation in a terminal. Run `{command}` from a system terminal outside cagents."
    ))
}

pub(super) fn preview_stop_list(
    preview: &impact::Preview,
) -> Result<Option<StopList>, UpdateError> {
    let Some(daemon) = preview.daemon.as_ref().filter(|daemon| daemon.blocked()) else {
        return Ok(None);
    };
    let mut client = source_client_for(daemon)?;
    let terminals = client.list()?;
    let inventory = Inventory {
        chats: client.list_chats()?,
        processes: super::floor_display::TerminalProcesses::observe(&terminals),
        terminals,
        chat_states: BTreeMap::new(),
    };
    let service = needs_service_stop(daemon)
        || super::floor_prediction::needs_service_stop(
            preview,
            &inventory.chats,
            &inventory.terminals,
        )?;
    Ok(Some(stop_list(preview, &inventory, service)?))
}

pub(super) fn needs_service_stop(daemon: &impact::DaemonImpact) -> bool {
    !daemon.blockers.is_empty()
        || daemon.sessions.iter().any(|item| {
            item.kind == impact::SessionKind::Terminal
                && item.disposition == impact::Disposition::Blocked
        })
}

#[derive(Clone, Default)]
struct Inventory {
    chats: Vec<crate::chat::Session>,
    chat_states: BTreeMap<TerminalId, String>,
    terminals: Vec<TerminalDescriptor>,
    /// The terminals' processes, observed with them, so their foreground
    /// commands can label the stop list.
    processes: super::floor_display::TerminalProcesses,
}

#[derive(Debug)]
enum StopListError {
    InventoryChanged(&'static str),
    Update(UpdateError),
}

impl From<UpdateError> for StopListError {
    fn from(error: UpdateError) -> Self {
        Self::Update(error)
    }
}

impl From<StopListError> for UpdateError {
    fn from(error: StopListError) -> Self {
        match error {
            StopListError::InventoryChanged(message) => invalid(message),
            StopListError::Update(error) => error,
        }
    }
}

fn stop_list(
    preview: &impact::Preview,
    inventory: &Inventory,
    service: bool,
) -> Result<StopList, StopListError> {
    let daemon = preview
        .daemon
        .as_ref()
        .ok_or_else(|| invalid("The source service is no longer running"))?;
    let mut items = Vec::new();
    for item in &daemon.sessions {
        let label = preview.labels.names.get(&item.id).unwrap_or(&item.title);
        match item.kind {
            impact::SessionKind::NativeChat
                if service || item.disposition == impact::Disposition::Blocked =>
            {
                let chat = inventory
                    .chats
                    .iter()
                    .find(|chat| chat.id == item.id)
                    .ok_or(StopListError::InventoryChanged(
                        "The source conversations changed during stop review",
                    ))?;
                items.push(chat_item_with_state(
                    chat,
                    item,
                    label,
                    inventory
                        .chat_states
                        .get(&chat.id)
                        .map(String::as_str)
                        .unwrap_or("state unavailable"),
                ));
            }
            impact::SessionKind::Terminal if service => {
                // A paired console belongs to the chat's pane and is covered by
                // that single chat entry, exactly as the source impact reports it.
                if inventory.chats.iter().any(|chat| chat.id == item.id) {
                    continue;
                }
                let terminal = inventory
                    .terminals
                    .iter()
                    .find(|terminal| terminal.session.id == item.id)
                    .ok_or(StopListError::InventoryChanged(
                        "The source terminals changed during stop review",
                    ))?;
                if terminal
                    .session
                    .continuity
                    .can_resume_live(&daemon.capability.proof)
                {
                    items.push(terminal_item(terminal, item, label, &inventory.processes));
                }
            }
            _ => (),
        }
    }
    if service {
        // Older sources expose pending launches in List/ChatList before their
        // UpgradeImpact acquires an entry. They are still owners the confirmed
        // service stop ends, so bind them to their exact issued descriptors.
        for chat in &inventory.chats {
            if items
                .iter()
                .any(|item| item.id == chat.id && item.kind == impact::SessionKind::NativeChat)
            {
                continue;
            }
            let fallback = format!("{} chat", chat.launch.provider.label());
            let label = preview.labels.names.get(&chat.id).unwrap_or(&fallback);
            let item = descriptor_impact(chat.id, impact::SessionKind::NativeChat, label, chat)?;
            items.push(chat_item_with_state(
                chat,
                &item,
                label,
                inventory
                    .chat_states
                    .get(&chat.id)
                    .map(String::as_str)
                    .unwrap_or("state unavailable"),
            ));
        }
        for terminal in &inventory.terminals {
            let id = terminal.session.id;
            if !terminal
                .session
                .continuity
                .can_resume_live(&daemon.capability.proof)
                || inventory.chats.iter().any(|chat| chat.id == id)
                || items
                    .iter()
                    .any(|item| item.id == id && item.kind == impact::SessionKind::Terminal)
            {
                continue;
            }
            let label = preview
                .labels
                .names
                .get(&id)
                .map(String::as_str)
                .or(terminal.title.as_deref())
                .unwrap_or("Terminal");
            let item =
                descriptor_impact(id, impact::SessionKind::Terminal, label, &terminal.session)?;
            items.push(terminal_item(terminal, &item, label, &inventory.processes));
        }
    }
    items.sort_by_key(|item| (item.kind, item.id));
    let (background_tasks, background_identity) = if service {
        (
            daemon.capability.background_subagents,
            daemon.capability.background_identity.clone(),
        )
    } else {
        let tasks: BTreeSet<_> = daemon
            .sessions
            .iter()
            .filter(|session| items.iter().any(|item| item.id == session.id))
            .flat_map(|session| {
                session
                    .interrupted_subagents
                    .iter()
                    .map(move |task| (session.id, task))
            })
            .collect();
        let identity = if tasks.is_empty() {
            String::new()
        } else {
            let encoded = serde_json::to_vec(&tasks).map_err(UpdateError::from)?;
            format!("{:x}", Sha256::digest(encoded))
        };
        (tasks.len() as u64, identity)
    };
    // A service stop lists these conversations among what it ends.
    let interrupted_turns = if service {
        Vec::new()
    } else {
        daemon
            .sessions
            .iter()
            .filter(|item| {
                item.kind == impact::SessionKind::NativeChat
                    && item.disposition == impact::Disposition::Interrupted
            })
            .map(|item| {
                preview
                    .labels
                    .names
                    .get(&item.id)
                    .unwrap_or(&item.title)
                    .clone()
            })
            .collect()
    };
    Ok(StopList {
        from_version: preview.from_version.clone(),
        background_tasks,
        background_identity,
        items,
        interrupted_turns,
    })
}

fn descriptor_impact<T: Serialize>(
    id: TerminalId,
    kind: impact::SessionKind,
    title: &str,
    descriptor: &T,
) -> Result<impact::SessionImpact, UpdateError> {
    Ok(impact::SessionImpact {
        id,
        kind,
        title: title.into(),
        identity: format!("{:x}", Sha256::digest(serde_json::to_vec(descriptor)?)),
        disposition: impact::Disposition::Blocked,
        reason: "".into(),
        interrupted_subagents: Vec::new(),
    })
}

#[cfg(any(test, target_os = "linux", feature = "update-worker"))]
pub(super) fn interrupted_turns_report<'a>(labels: impl Iterator<Item = &'a str>) -> String {
    let mut labels = labels.peekable();
    if labels.peek().is_none() {
        return String::new();
    }
    let mut report = String::from("\nCurrent turns interrupted:\n");
    for label in labels {
        report.push_str("  ");
        report.push_str(label);
        report.push('\n');
    }
    report
}

#[cfg(any(test, target_os = "linux", feature = "update-worker"))]
fn update_resume_point(
    launch: &crate::chat::Launch,
    snapshot: &crate::chat::Snapshot,
) -> Option<ResumePoint> {
    let point = ResumePoint::capture(launch.provider, snapshot)?;
    if cfg!(target_os = "linux")
        && (snapshot
            .session_id
            .as_ref()
            .is_none_or(|id| id.trim().is_empty() || id.len() > 1024)
            || launch.session_id.is_some() && !point.matches_launch(launch))
    {
        return None;
    }
    Some(point)
}

/// The worker's observations and completed actions, before the successor
/// restores any conversations. This has no startup or provider authority.
#[cfg(any(test, target_os = "linux", feature = "update-worker"))]
#[derive(Serialize, Deserialize)]
pub(super) struct RecordedWork {
    pub(super) outcome: Outcome,
    disposition: Option<impact::Disposition>,
}

#[cfg(any(test, target_os = "linux", feature = "update-worker"))]
pub(super) enum WorkRestore<'a> {
    #[cfg(any(test, feature = "update-worker"))]
    Original,
    #[cfg(any(test, feature = "update-worker"))]
    Unverified,
    Successor {
        inventory_verified: bool,
        unattached: &'a [UnattachedSummary],
        paused: &'a [TerminalId],
        adopted: &'a [TerminalId],
    },
}

#[cfg(any(test, target_os = "linux", feature = "update-worker"))]
impl RecordedWork {
    #[cfg(target_os = "linux")]
    pub(super) fn from_capture(
        work: &InFlight,
        saved: &crate::upgrade::floor::StoppedSnapshot,
    ) -> Self {
        let resume_point = update_resume_point(&saved.source.launch, &saved.snapshot);
        Self {
            outcome: Outcome {
                work: work.clone(),
                resume: Default::default(),
                resume_unverified: resume_point.is_none(),
                resume_point,
                label: String::new(),
                fate: Fate::Unknown,
            },
            disposition: None,
        }
    }

    pub(super) fn settle(&self, restore: &WorkRestore<'_>) -> Outcome {
        let mut outcome = self.outcome.clone();
        if outcome.fate != Fate::Unknown {
            return outcome;
        }
        let id = outcome.work.id;
        outcome.fate = match restore {
            #[cfg(any(test, feature = "update-worker"))]
            WorkRestore::Original => Fate::Continued,
            #[cfg(any(test, feature = "update-worker"))]
            WorkRestore::Unverified => {
                if cfg!(target_os = "linux") {
                    outcome.resume_unverified = true;
                }
                match self.disposition {
                    Some(impact::Disposition::Resumes | impact::Disposition::ResumePicker) => {
                        Fate::Stopped
                    }
                    _ => Fate::Unknown,
                }
            }
            WorkRestore::Successor {
                inventory_verified,
                unattached,
                paused,
                adopted,
            } => {
                if let Some(conversation) =
                    unattached.iter().find(|conversation| conversation.id == id)
                {
                    match conversation.disposition {
                        UnattachedDisposition::Stopped => Fate::Stopped,
                        UnattachedDisposition::Retained => Fate::Detached,
                    }
                } else if paused.contains(&id) {
                    Fate::Stopped
                } else if adopted.contains(&id) {
                    Fate::Continued
                } else if *inventory_verified {
                    match self.disposition {
                        Some(impact::Disposition::Continues) => Fate::Continued,
                        Some(impact::Disposition::Resumes) => Fate::Restarted,
                        Some(impact::Disposition::ResumePicker) => Fate::Stopped,
                        _ => Fate::Unknown,
                    }
                } else {
                    Fate::Unknown
                }
            }
        };
        outcome
    }
}
