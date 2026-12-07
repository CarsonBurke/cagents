use std::{fs, io, os::unix::fs::MetadataExt, path::Path};

use crate::{
    daemon::holder_registry::{self as holders, Kind},
    fs_safety::{Root, any_entry_within},
    model::TerminalId,
};

/// `allocations` is sorted and deduplicated by the pane admission guard.
pub(super) fn any_retained(
    directory: &Path,
    kind: Kind,
    allocations: &[TerminalId],
) -> Result<bool, String> {
    // Direct lookups are cheaper for the common short history. On older
    // panes, a small roster avoids opening a missing record for each resume.
    let listed = if allocations.len() >= 16 {
        matching_records(directory, allocations)
    } else {
        None
    };
    for &allocation in listed.as_deref().unwrap_or(allocations) {
        if holders::recovery_candidate(&holders::socket(directory, allocation), kind)?.is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Scan names only. An incomplete scan gives no evidence of absence and the
/// caller checks every exact path. Count sockets and receipts toward the scan
/// budget so a busy directory cannot make a short history edit expensive.
fn matching_records(directory: &Path, allocations: &[TerminalId]) -> Option<Vec<TerminalId>> {
    let held = match Root::open(directory) {
        Ok(held) => held,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Some(Vec::new()),
        Err(_) => return None,
    };
    let before = held.metadata().ok()?;
    if before.uid() != crate::daemon::current_uid() || before.mode() & 0o077 != 0 {
        return None;
    }
    let mut budget = allocations.len().saturating_mul(2);
    let mut matches = Vec::new();
    let incomplete = any_entry_within(&held, |name| {
        let Some(remaining) = budget.checked_sub(1) else {
            return true;
        };
        budget = remaining;
        let Some(name) = name.to_str().filter(|name| name.is_ascii()) else {
            // An unfamiliar filename can alias an exact path on a
            // case-insensitive filesystem. Use the kernel's path lookup.
            return true;
        };
        if let Some((id, extension)) = name.rsplit_once('.')
            && extension.eq_ignore_ascii_case("json")
            && let Ok(allocation) = id.parse()
            && allocations.binary_search(&allocation).is_ok()
        {
            matches.push(allocation);
        }
        false
    })
    .ok()?;
    if incomplete {
        return None;
    }
    // Looking up `.` checks search permission in the directory itself. Check
    // the public path still names the enumerated directory and fall back if
    // its timestamps show a change during the scan.
    let after = fs::metadata(directory.join(".")).ok()?;
    if (
        before.dev(),
        before.ino(),
        before.ctime(),
        before.ctime_nsec(),
    ) != (after.dev(), after.ino(), after.ctime(), after.ctime_nsec())
    {
        return None;
    }
    matches.sort_unstable();
    matches.dedup();
    Some(matches)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_histories_probe_matching_records_even_when_they_are_invalid() {
        let directory = crate::fixture_tempdir().unwrap();
        let directory = directory.path();
        crate::secure_file::prepare_private_directory(directory).unwrap();
        let allocations: Vec<_> = (1..=64)
            .map(|id| TerminalId::from_uuid(uuid::Uuid::from_u128(id)))
            .collect();
        let old = allocations[0];
        let unrelated = TerminalId::new();
        fs::write(
            holders::socket(directory, unrelated).with_extension("json"),
            b"{",
        )
        .unwrap();
        assert_eq!(matching_records(directory, &allocations), Some(vec![]));
        assert!(!any_retained(directory, Kind::Native, &allocations).unwrap());

        let process = holders::Process::read(std::process::id() as i32).unwrap();
        for kind in [Kind::Native, Kind::Terminal] {
            let record = holders::Record {
                version: 4,
                build: None,
                kind,
                application: crate::instance::APPLICATION_ID.into(),
                boot: crate::daemon::read_boot_id().unwrap(),
                terminal: old,
                holder: process.clone(),
                root: process.clone(),
            };
            record.create(directory).unwrap();
            assert_eq!(matching_records(directory, &allocations), Some(vec![old]));
            assert!(any_retained(directory, kind, &allocations).unwrap());
            record.remove_record(directory).unwrap();
        }

        let path = holders::socket(directory, old).with_extension("json");
        std::os::unix::fs::symlink("missing", &path).unwrap();
        assert_eq!(matching_records(directory, &allocations), Some(vec![old]));
        assert!(any_retained(directory, Kind::Native, &allocations).is_err());
    }

    #[test]
    fn roster_matches_a_case_folded_allocation_before_exact_lookup() {
        use std::os::unix::fs::PermissionsExt;

        let directory = crate::fixture_tempdir().unwrap();
        let directory = directory.path();
        crate::secure_file::prepare_private_directory(directory).unwrap();
        let allocations: Vec<_> = (0..16)
            .map(|offset| TerminalId::from_uuid(uuid::Uuid::from_u128(0xabcdef00 + offset)))
            .collect();
        let old = allocations[0];
        let canonical = holders::socket(directory, old).with_extension("json");
        let uppercase = directory.join(
            canonical
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap()
                .to_ascii_uppercase(),
        );
        assert_ne!(uppercase, canonical);
        fs::write(&uppercase, b"{").unwrap();
        fs::set_permissions(&uppercase, fs::Permissions::from_mode(0o600)).unwrap();

        assert_eq!(matching_records(directory, &allocations), Some(vec![old]));
        let retained = any_retained(directory, Kind::Native, &allocations);
        if canonical.try_exists().unwrap() {
            assert!(retained.is_err(), "the aliased record is malformed");
        } else {
            assert!(!retained.unwrap(), "the exact path has no entry");
        }
    }

    #[test]
    fn a_crowded_roster_falls_back_to_the_exact_paths() {
        let directory = crate::fixture_tempdir().unwrap();
        let directory = directory.path();
        crate::secure_file::prepare_private_directory(directory).unwrap();
        let allocations: Vec<_> = (0..16)
            .map(|id| TerminalId::from_uuid(uuid::Uuid::from_u128(id)))
            .collect();
        for index in 0..(2 * allocations.len() + 1) {
            fs::write(directory.join(format!("receipt-{index}")), []).unwrap();
        }
        assert_eq!(matching_records(directory, &allocations), None);
        assert!(!any_retained(directory, Kind::Terminal, &allocations).unwrap());

        let record = holders::socket(directory, allocations[0]).with_extension("json");
        fs::write(record, b"{").unwrap();
        assert!(any_retained(directory, Kind::Terminal, &allocations).is_err());
    }
}
