//! Older daemons prune the shared `.json` ledger using open panes alone.

use super::*;
use std::collections::{BTreeSet, HashMap};

/// Preserve captured pages before a downgrade, while the daemon is stopped
/// and store maintenance has exclusive access to this installation's state.
pub fn preserve_for_downgrade() -> Result<(), String> {
    preserve_at(&directory()?)
}

fn preserve_at(directory: &Path) -> Result<(), String> {
    let Some(root) = open_directory(directory)? else {
        return Ok(());
    };
    let backup_directory = directory.join(ROLLBACK_DIRECTORY);
    crate::secure_file::prepare_private_directory(&backup_directory).map_err(|e| e.to_string())?;
    crate::fs_safety::sync_directory(&root).map_err(|e| e.to_string())?;
    let backup_root =
        open_directory(&backup_directory)?.ok_or("Missing rollback history directory")?;
    for path in record_paths(directory)? {
        let mut history = read_record(&root, &path?, true)?;
        // Keep open captures too: the user can close them while downgraded.
        // Service-wide and standalone terminal stops and presentation
        // acknowledgments stay in the ledger.
        history.presentations.clear();
        history.terminals.clear();
        history
            .snapshots
            .retain(|saved| history.chats.contains(&saved.source));
        let captured = history
            .snapshots
            .iter()
            .map(|saved| saved.source.id)
            .collect();
        history.prune_allocations(&captured);
        if history.chats.is_empty() {
            continue;
        }
        let name = history.file_name()?;
        if let Some(mut backup) = read_matching(&backup_root, Path::new(&name), &history.source)? {
            // A retry after the old collector ran must keep the first copy.
            if !add_missing_history(&mut backup, history) {
                continue;
            }
            history = backup;
        }
        write_history(&history, &backup_root)?;
    }
    Ok(())
}

/// Restore protected history only for allocations the current saved state
/// still claims. Restoring expired stops could otherwise block holder adoption.
pub fn restore_after_downgrade(
    referenced: impl FnOnce() -> Result<BTreeSet<TerminalId>, String>,
) -> Result<(), String> {
    restore_at(&directory()?, referenced)
}

fn restore_at(
    directory: &Path,
    referenced: impl FnOnce() -> Result<BTreeSet<TerminalId>, String>,
) -> Result<(), String> {
    let backup_directory = directory.join(ROLLBACK_DIRECTORY);
    let Some(backup_root) = open_directory(&backup_directory)? else {
        return Ok(());
    };
    let mut backups = record_paths(&backup_directory)?.peekable();
    if backups.peek().is_none() {
        return Ok(());
    }
    let root = open_directory(directory)?.ok_or("Missing stopped update pane directory")?;
    let referenced = referenced()?;
    let mut result = Ok(());
    for path in backups {
        let attempt = path.and_then(|path| restore_record(&root, &backup_root, &path, &referenced));
        // One failed merge must not prevent unrelated histories from returning.
        result = result.and(attempt);
    }
    let sync = crate::fs_safety::sync_directory(&backup_root).map_err(|e| e.to_string());
    result.and(sync)
}

fn restore_record(
    root: &crate::fs_safety::Root,
    backup_root: &crate::fs_safety::Root,
    path: &Path,
    referenced: &BTreeSet<TerminalId>,
) -> Result<(), String> {
    let mut history = read_record(backup_root, path, true)?;
    let name = history.file_name()?;
    if path.file_name() != Some(OsStr::new(&name)) {
        return Err("Stopped update rollback history has an invalid file name".into());
    }
    history.prune_allocations(referenced);
    if !history.chats.is_empty() {
        let mut current = read_matching(root, Path::new(&name), &history.source)?
            .unwrap_or_else(|| Record::new(history.source.clone(), Vec::new(), Vec::new()));
        for saved in std::mem::take(&mut history.exited_queues) {
            if current
                .read_queue_companion(root, &saved.current)?
                .is_none()
                && history
                    .read_queue_companion(root, &saved.current)?
                    .is_none()
            {
                history.exited_queues.push(saved);
            }
        }
        if add_missing_history(&mut current, history) {
            current.write_with(root, |record| encode_history(record))?;
        }
    }
    // Publish and sync the restored ledger before releasing its backup.
    crate::fs_safety::unlink_within(backup_root, OsStr::new(&name)).map_err(|e| e.to_string())
}

fn write_history(record: &Record, root: &crate::fs_safety::Root) -> Result<(), String> {
    record.write_encoded_to(root, &encode_history(record)?)
}

fn encode_history(record: &Record) -> Result<Vec<u8>, String> {
    // These pages already fit when captured. If an older writer added enough
    // same-source evidence to overflow a merge, keep both copies intact.
    let bytes = serde_json::to_vec(record).map_err(|error| error.to_string())?;
    if bytes.len() as u64 > LIMIT {
        return Err("Protected stopped update history exceeds its durable limit".into());
    }
    Ok(bytes)
}

fn read_matching(
    root: &crate::fs_safety::Root,
    path: &Path,
    source: &HostSessionProof,
) -> Result<Option<Record>, String> {
    match crate::fs_safety::metadata_beneath(root, path) {
        Err(error) if error.is_not_found() => return Ok(None),
        Err(error) => return Err(error.to_string()),
        Ok(_) => (),
    }
    let record = read_record(root, path, true)?;
    if record.source != *source {
        return Err("Stopped update record changed its source".into());
    }
    Ok(Some(record))
}

fn add_missing_history(current: &mut Record, mut history: Record) -> bool {
    let present: HashMap<_, _> = current.chats.iter().map(|chat| (chat.id, chat)).collect();
    let pages: BTreeSet<_> = current
        .snapshots
        .iter()
        .map(|saved| saved.source.id)
        .collect();
    let current_queues: BTreeSet<_> = current
        .exited_queues
        .iter()
        .map(|saved| saved.current.id)
        .collect();
    let missing_queues: BTreeSet<_> = history
        .exited_queues
        .iter()
        .map(|saved| saved.current.id)
        .filter(|id| !current_queues.contains(id))
        .collect();
    let missing: BTreeSet<_> = history
        .chats
        .iter()
        .filter(|chat| {
            (!pages.contains(&chat.id)
                || missing_queues.contains(&chat.id)
                || history
                    .aliases
                    .iter()
                    .any(|alias| alias.id == chat.id && !current.aliases.contains(alias)))
                && present
                    .get(&chat.id)
                    .is_none_or(|current| *current == *chat)
        })
        .map(|chat| chat.id)
        .collect();
    if missing.is_empty() {
        return false;
    }
    history.prune_allocations(&missing);
    current.absorb(history, &[]);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::{Item, ItemContent, QueuedMessage, Role, Snapshot};
    use std::{os::unix::fs::PermissionsExt, sync::Arc};

    #[test]
    fn downgrade_preserves_closed_pages_across_pruning_and_retry() {
        let directory = tempfile::tempdir().unwrap();
        let directory = directory.path();
        fs::set_permissions(directory, fs::Permissions::from_mode(0o700)).unwrap();
        let root = crate::fs_safety::Root::open(directory).unwrap();
        let closed = crate::upgrade::floor::tests::chat();
        let open = crate::upgrade::floor::tests::chat();
        let unclaimed = crate::upgrade::floor::tests::chat();
        let mut closed_only = crate::upgrade::floor::tests::chat();
        closed_only.proof.as_mut().unwrap().host_incarnation = "closed-only".into();
        let terminal = TerminalId::new();
        let page = |source: &Session| StoppedSnapshot {
            source: source.clone(),
            snapshot: Snapshot {
                items: vec![Arc::new(Item {
                    id: "answer".into(),
                    role: Role::Assistant,
                    content: ItemContent::Text {
                        text: format!("Only retained copy for {}", source.id),
                        thinking: false,
                        phase: Default::default(),
                    },
                    at: None,
                    started_at: None,
                })],
                ..Default::default()
            },
            limitation: None,
        };
        let mut mixed = Record::new(
            closed.proof.clone().unwrap(),
            vec![closed.clone(), open.clone(), unclaimed.clone()],
            vec![terminal],
        );
        mixed.service_stopped = true;
        let mut alias = closed.clone();
        alias.launch.session_id = None;
        mixed.aliases.push(alias.clone());
        mixed.snapshots = vec![page(&closed), page(&open), page(&unclaimed)];
        let mut open_alias = open.clone();
        open_alias.launch.session_id = None;
        mixed.aliases.push(open_alias.clone());
        let held = ExitedQueue {
            messages: vec![QueuedMessage::new("held".into(), "Survive rollback".into())],
            account_scope: None,
            confirmed_session: open.launch.session_id.clone(),
        };
        assert!(mixed.retain_exited_queue(&open_alias, held.clone()));
        mixed.write_to(&root).unwrap();
        let mut single = Record::new(
            closed_only.proof.clone().unwrap(),
            vec![closed_only.clone()],
            vec![],
        );
        single.service_stopped = true;
        single.snapshots = vec![page(&closed_only)];
        single.write_to(&root).unwrap();

        preserve_at(directory).unwrap();
        let backup_directory = directory.join(ROLLBACK_DIRECTORY);
        let backup_root = open_directory(&backup_directory).unwrap().unwrap();
        let mut backup = read_source_record(&backup_root, &mixed.source)
            .unwrap()
            .unwrap();
        let mut older_queue = held.clone();
        older_queue.messages[0].id = "earlier".into();
        assert!(backup.retain_exited_queue(&open_alias, older_queue));
        write_history(&backup, &backup_root).unwrap();

        // The shipped collector only receives the open allocations. It can
        // rewrite a mixed record or unlink a whole record with closed chats.
        let open_claims = BTreeSet::from([open.id, terminal]);
        prune_at(directory, || Ok(open_claims.clone()), |_| false).unwrap();
        let mixed_path = directory.join(mixed.file_name().unwrap());
        let mut old_writer = read_record(&root, &mixed_path, true).unwrap();
        old_writer.aliases.clear();
        old_writer.write_to(&root).unwrap();
        let ledger = load_at(directory).unwrap();
        assert!(ledger.source(closed.id).is_none());
        assert!(ledger.source(closed_only.id).is_none());
        assert!(ledger.blocks_terminal(terminal));

        preserve_at(directory).unwrap();
        assert!(restore_at(directory, || Err("Unclear saved claims".into())).is_err());
        assert!(load_at(directory).unwrap().source(closed.id).is_none());
        let claims = || {
            Ok(BTreeSet::from([
                open.id,
                terminal,
                closed.id,
                closed_only.id,
            ]))
        };
        restore_at(directory, claims).unwrap();
        restore_at(directory, || panic!("No archive to restore")).unwrap();
        let ledger = load_at(directory).unwrap();
        assert_eq!(ledger.resume_source(&alias), Some(&closed));
        assert_eq!(ledger.resume_source(&closed_only), Some(&closed_only));
        assert!(ledger.blocks_terminal(terminal));
        assert!(!ledger.blocks_id(unclaimed.id));
        assert_eq!(
            read_record(&root, &mixed_path, true)
                .unwrap()
                .exited_queue(&root, &open_alias)
                .unwrap(),
            Some(held)
        );
        for (expected, record) in [(&closed, &mixed), (&closed_only, &single), (&open, &mixed)] {
            let path = directory.join(record.file_name().unwrap());
            let restored = read_record(&root, &path, true).unwrap();
            assert!(!restored.service_stopped);
            assert!(restored.snapshots.contains(&page(expected)));
        }
        assert_eq!(
            record_paths(&directory.join(ROLLBACK_DIRECTORY))
                .unwrap()
                .count(),
            0
        );

        prune_at(directory, || Ok(open_claims.clone()), |_| false).unwrap();
        restore_at(directory, claims).unwrap();
        let ledger = load_at(directory).unwrap();
        assert!(ledger.source(closed.id).is_none());
        assert!(ledger.source(closed_only.id).is_none());
    }

    #[test]
    fn oversized_reconciliation_leaves_both_copies_intact() {
        let directory = tempfile::tempdir().unwrap();
        let directory = directory.path();
        fs::set_permissions(directory, fs::Permissions::from_mode(0o700)).unwrap();
        let root = crate::fs_safety::Root::open(directory).unwrap();
        let closed = crate::upgrade::floor::tests::chat();
        let replacement = crate::upgrade::floor::tests::chat();
        let record = |chat: &Session, text: &str| {
            let mut record = Record::new(chat.proof.clone().unwrap(), vec![chat.clone()], vec![]);
            record.snapshots.push(StoppedSnapshot {
                source: chat.clone(),
                snapshot: Snapshot {
                    detail: text.repeat(LIMIT as usize / 2),
                    ..Default::default()
                },
                limitation: None,
            });
            record
        };
        let captured = record(&closed, "a");
        let name = captured.file_name().unwrap();
        write_history(&captured, &root).unwrap();
        preserve_at(directory).unwrap();
        let current = record(&replacement, "b");
        write_history(&current, &root).unwrap();

        let claims = BTreeSet::from([closed.id, replacement.id]);
        assert!(restore_at(directory, || Ok(claims)).is_err());
        let path = directory.join(&name);
        assert_eq!(
            read_record(&root, &path, true).unwrap().snapshots,
            current.snapshots
        );
        let backup_directory = directory.join(ROLLBACK_DIRECTORY);
        let backup_root = open_directory(&backup_directory).unwrap().unwrap();
        let backup = read_record(&backup_root, &backup_directory.join(name), true).unwrap();
        assert_eq!(backup.snapshots, captured.snapshots);
    }
}
