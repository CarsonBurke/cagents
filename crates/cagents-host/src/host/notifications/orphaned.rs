//! Reclaim exact attention left by an already-closed background session.
use crate::{
    daemon::holder_registry::{self, Kind},
    model::TerminalId,
    terminal_ipc::StartupState,
    upgrade::handoff::AbandonedArchive,
};
use std::{collections::BTreeSet, sync::Mutex};

use super::{super::model::Registry, SharedHost, journal::Journal};

#[derive(Default)]
pub(in crate::host) struct Scan {
    after: i64,
    through: i64,
}

pub(in crate::host) fn collect(
    host: &SharedHost,
    model: &Registry,
    scan: &mut Scan,
) -> Result<usize, String> {
    if host.startup_state() != StartupState::Ready || host.lifecycle().shutting_down() {
        return Ok(0);
    }
    let (notifications, generation, evidence) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        if state.startup_state() != StartupState::Ready || state.shutting_down() {
            return Ok(0);
        }
        let (Some(notifications), Some(evidence)) =
            (state.services.notifications(), state.upgrade_evidence.get())
        else {
            return Ok(0);
        };
        (notifications, state.inventory_generation, evidence)
    };
    // Choose exact IDs before the slower inventory reads. A replacement
    // notice that arrives during the pass has separate acknowledgement.
    let Some(path) = super::journal_path() else {
        return Ok(0);
    };
    let sequence = model.saved_session_inventory_sequence()?;
    let mut journal = Journal::open_reader(&path)?;
    // A fixed upper bound lets each sweep finish and revisit older sessions
    // that closed after their last pass, even during continuous admissions.
    let through = if scan.after == 0 {
        journal
            .latest_ordinal()
            .map_err(|error| error.to_string())?
    } else {
        scan.through
    };
    let page = journal.unread_session_page(scan.after, through)?;
    let next = match page.last() {
        Some(&(ordinal, _, _))
            if page.len() == super::journal::MAX_SESSIONS as usize && ordinal < through =>
        {
            Scan {
                after: ordinal,
                through,
            }
        }
        _ => Scan::default(),
    };
    let mut candidates = Vec::new();
    for (_, session, id) in page {
        if model.has_closed_session_for_attention(session)? {
            candidates.push((session, id));
        }
    }
    if candidates.is_empty() {
        *scan = next;
        return Ok(0);
    }

    if evidence.load()?.is_some() {
        return Ok(0);
    }
    let mut saved = model.saved_session_inventory()?;
    // What goes is an unread mark about a session that is closed. No
    // conversation, input or work is found through it, so an archive that
    // can't be decoded doesn't hold it.
    include_update_records(&evidence, &mut saved)?;

    let terminals = holder_registry::directory(Kind::Terminal)?;
    let native = holder_registry::directory(Kind::Native)?;
    let released = without_recovery(candidates, &saved, &terminals, &native);

    // A shared pane may be saved without changing resident inventory. Keep
    // the workspace writer held from its final sequence check through enqueue.
    let writer = super::super::workspace::writer(host).map_err(|error| error.message)?;
    let writer = writer.lock().unwrap_or_else(|p| p.into_inner());
    if writer.saved_session_inventory_sequence()? != sequence {
        return Ok(0);
    }
    let state = host.lock().unwrap_or_else(|p| p.into_inner());
    if state.inventory_generation != generation
        || state.startup_state() != StartupState::Ready
        || state.shutting_down()
    {
        return Ok(0);
    }
    let mut acknowledged = 0;
    for (session, id) in released {
        if !state.may_restore_session_notice(session) {
            notifications.acknowledge(id);
            acknowledged += 1;
        }
    }
    *scan = next;
    Ok(acknowledged)
}

/// Adds the sessions that update records can still bring back: unattached
/// update work, abandoned checkpoints and stopped-update floors. The caller
/// first checks that no update checkpoint is pending. Returns whether that is
/// all of them: an abandoned checkpoint this version can't decode may name
/// more, so only what no conversation needs may go without looking further.
pub(in crate::host) fn include_update_records(
    evidence: &crate::upgrade::handoff::Store,
    saved: &mut std::collections::BTreeSet<TerminalId>,
) -> Result<bool, String> {
    saved.extend(evidence.unattached()?.into_iter().map(|entry| entry.id));
    let complete = include_abandoned(evidence, saved)?;
    let floor = crate::upgrade::floor::load()?;
    for record in &floor.records {
        saved.extend(record.terminals.iter().copied());
        for session in record.chats.iter().chain(&record.aliases).chain(
            record
                .presentations
                .iter()
                .filter(|pane| !pane.restored)
                .map(|pane| &pane.session),
        ) {
            saved.insert(session.id);
            saved.extend(session.terminal.iter().map(|terminal| terminal.id));
        }
    }
    Ok(complete)
}

fn include_abandoned(
    evidence: &crate::upgrade::handoff::Store,
    saved: &mut std::collections::BTreeSet<TerminalId>,
) -> Result<bool, String> {
    // Archives remain after identity reconciliation and never replay. Keep
    // attention for the exact sessions each archive names.
    let mut complete = true;
    for archive in evidence.abandoned_checkpoints()? {
        let checkpoint = match archive? {
            AbandonedArchive::Read(checkpoint) => checkpoint,
            AbandonedArchive::Undecodable { name, error } => {
                complete = false;
                warn_once_undecodable(name, &error);
                continue;
            }
        };
        for (current, previous) in checkpoint
            .terminals
            .iter()
            .map(|entry| (&entry.source, &entry.previous_sources))
            .chain(
                checkpoint
                    .carried
                    .iter()
                    .map(|entry| (&entry.source, &entry.previous_sources)),
            )
        {
            saved.insert(current.id);
            saved.extend(previous.iter().map(|entry| entry.id));
        }
        for entry in &checkpoint.chats {
            for source in std::iter::once(&entry.source)
                .chain(entry.previous_sources.iter().map(|entry| &entry.source))
            {
                saved.insert(source.id);
                saved.extend(source.terminal.iter().map(|terminal| terminal.id));
            }
        }
    }
    Ok(complete)
}

/// The passes repeat for as long as the daemon runs, and so would the warning.
fn warn_once_undecodable(name: String, error: &str) {
    static WARNED: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
    let mut warned = WARNED.lock().unwrap_or_else(|p| p.into_inner());
    if !warned.contains(&name) {
        tracing::warn!(archive = name, %error, "cleanup skips an abandoned update's checkpoint it cannot understand and keeps the records it may still need");
        warned.insert(name);
    }
}

fn without_recovery(
    candidates: Vec<(TerminalId, uuid::Uuid)>,
    saved: &std::collections::BTreeSet<TerminalId>,
    terminals: &std::path::Path,
    native: &std::path::Path,
) -> Vec<(TerminalId, uuid::Uuid)> {
    let mut released = Vec::new();
    for (session, id) in candidates {
        if saved.contains(&session) {
            continue;
        }
        let absent = (|| -> Result<bool, String> {
            Ok(no_holder(terminals, session)? && no_holder(native, session)?)
        })();
        match absent {
            Ok(true) => released.push((session, id)),
            Ok(false) => {}
            Err(error) => tracing::debug!(%error, %session, "cannot inspect this session's holder"),
        }
    }
    released
}

fn no_holder(directory: &std::path::Path, id: TerminalId) -> Result<bool, String> {
    let socket = holder_registry::socket(directory, id);
    if holder_registry::execution_record(&socket)
        .map_err(|e| e.to_string())?
        .is_some()
    {
        return Ok(false);
    }
    match std::fs::symlink_metadata(socket) {
        Ok(_) => Ok(false),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_abandoned_checkpoint_protects_only_the_sessions_it_names() {
        use crate::model::{
            BootId, HostIncarnation, HostSessionId, HostSessionProof, LaunchRecipe,
            TerminalContinuity, TerminalSession,
        };
        use crate::upgrade::handoff::{Checkpoint, Store, Terminal};

        let root = tempfile::tempdir().unwrap();
        let upgrade = Store::open(&root.path().join("upgrade")).unwrap();
        let proof = HostSessionProof {
            host_session_id: HostSessionId::new("upgrade-source"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("incarnation"),
        };
        let recipe = LaunchRecipe::shell(root.path().to_owned()).unwrap();
        let archived = TerminalId::new();
        let unrelated = TerminalId::new();
        upgrade
            .save(&Checkpoint::new(
                proof.clone(),
                vec![Terminal {
                    source: TerminalSession {
                        id: archived,
                        owned_codex_listener: None,
                        recovery_origin: None,
                        predecessor: None,
                        launch: recipe.clone(),
                        transcript_path: None,
                        resume_hint: None,
                        continuity: TerminalContinuity::DetachedSameBoot {
                            host_session_id: proof.host_session_id,
                            boot_id: proof.boot_id,
                            host_incarnation: proof.host_incarnation,
                        },
                    },
                    previous_sources: Vec::new(),
                    relaunches: Vec::new(),
                    recipe,
                    options: Default::default(),
                }],
                Vec::new(),
                Vec::new(),
            ))
            .unwrap();
        upgrade.archive().unwrap();

        let mut saved = std::collections::BTreeSet::new();
        assert!(include_abandoned(&upgrade, &mut saved).unwrap());
        let release = uuid::Uuid::new_v4();
        let candidates = vec![(archived, uuid::Uuid::new_v4()), (unrelated, release)];
        assert_eq!(
            without_recovery(candidates.clone(), &saved, root.path(), root.path()),
            [(unrelated, release)]
        );

        // One archive this version can't decode hides only what it names.
        let abandoned = |id: u128| {
            upgrade.path.with_file_name(format!(
                "daemon-upgrade.abandoned.{}.json",
                uuid::Uuid::from_u128(id)
            ))
        };
        let write = |id: u128, mode: u32| {
            use std::os::unix::fs::PermissionsExt;
            std::fs::write(abandoned(id), r#"{"version":65535}"#).unwrap();
            std::fs::set_permissions(abandoned(id), std::fs::Permissions::from_mode(mode)).unwrap();
        };
        write(1, 0o600);
        for _pass in 0..2 {
            let mut saved = std::collections::BTreeSet::new();
            assert!(!include_abandoned(&upgrade, &mut saved).unwrap());
            assert_eq!(
                without_recovery(candidates.clone(), &saved, root.path(), root.path()),
                [(unrelated, release)]
            );
        }
        // One that can't be read this time might decode the next.
        write(2, 0o644);
        assert!(include_abandoned(&upgrade, &mut Default::default()).is_err());
    }

    #[test]
    fn absent_holder_differs_from_an_unreadable_or_unsettled_holder() {
        let directory = tempfile::tempdir().unwrap();
        let id = TerminalId::new();
        assert!(no_holder(directory.path(), id).unwrap());
        let socket = holder_registry::socket(directory.path(), id);
        std::fs::write(&socket, b"present").unwrap();
        assert!(!no_holder(directory.path(), id).unwrap());
        std::fs::write(socket.with_extension("json"), b"{").unwrap();
        assert!(no_holder(directory.path(), id).is_err());
        let unrelated = TerminalId::new();
        let notice = uuid::Uuid::new_v4();
        assert_eq!(
            without_recovery(
                vec![(id, uuid::Uuid::new_v4()), (unrelated, notice)],
                &Default::default(),
                directory.path(),
                directory.path(),
            ),
            [(unrelated, notice)],
        );
    }
}
