//! `cagents work restore`: brings back a removed worktree from the snapshot
//! its removal kept.
use super::*;
use cagents::work::{Restore, Restored};

pub(super) fn restore(
    name: &str,
    project: Option<PathBuf>,
    context: &ServiceRequestContext,
) -> Result<CommandOutput, AppError> {
    if context.hosted_agent() {
        return Err(AppError::new(
            "work_restore_user_only",
            "Only the person can bring back a removed worktree. Give them this command to run",
        ));
    }
    let mut daemon = Daemon::connect(context, false)?;
    let request = Request::Snapshots {
        scope: daemon.scope(project)?,
    };
    let Response::Snapshots(snapshots) = daemon.send(request, BOARD_TIMEOUT)? else {
        return Err(AppError::new("work", "Unexpected Work board response"));
    };
    let program = super::super::format::program();
    let snapshot = named(&snapshots, name).ok_or_else(|| {
        AppError::new(
            "work_snapshot_unknown",
            format!("No snapshot is named {name}. `{program} work snapshots` lists them"),
        )
    })?;
    let request = Restore {
        project: snapshot.project.clone(),
        snapshot: snapshot.refname.clone(),
    };
    let restored = match daemon.client.restore_worktree(request) {
        Ok(Some(restored)) => restored,
        Ok(None) => {
            return Err(AppError::new(
                "unsupported",
                "The running background service is older than this command. Restart cagents to update it",
            ));
        }
        Err(error) => return Err(protocol_error(error)),
    };
    Ok(CommandOutput {
        command: "work.restore",
        human: human(&restored),
        data: json!({ "snapshot": snapshot, "restored": restored }),
    })
}

/// The snapshot with this ref name, or with this last part of one.
fn named<'a>(snapshots: &'a [SavedSnapshot], name: &str) -> Option<&'a SavedSnapshot> {
    let last = |refname: &'a str| refname.rsplit('/').next();
    let mut found = snapshots
        .iter()
        .filter(|snapshot| snapshot.refname == name || last(&snapshot.refname) == Some(name));
    // Two projects can hold snapshots of the same moment and commit.
    found.next().filter(|_| found.next().is_none())
}

fn human(restored: &Restored) -> String {
    let mut text = format!("Restored {}", restored.path.display());
    if let Some(branch) = &restored.branch {
        text.push_str(&format!(" on {}", super::super::format::plain(branch)));
    }
    text.push_str(" with its unsaved work. Ignored files such as .env were not kept.");
    if let Some(note) = &restored.note {
        text.push_str(&format!("\n{}.", super::super::format::plain(note)));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_snapshot_is_named_in_full_or_by_its_last_part() {
        let snapshot = |project: &str, refname: &str| SavedSnapshot {
            project: project.into(),
            project_name: project.into(),
            refname: refname.into(),
            oid: "1".repeat(40),
            created_at_unix_ms: None,
            subject: String::new(),
            worktree: None,
        };
        let snapshots = [
            snapshot("a", "refs/cagents/snapshots/1-abc"),
            snapshot("a", "refs/cagents/snapshots/2-abc"),
            snapshot("b", "refs/cagents/snapshots/2-abc"),
        ];
        for name in ["refs/cagents/snapshots/1-abc", "1-abc"] {
            assert_eq!(named(&snapshots, name), Some(&snapshots[0]));
        }
        for name in ["2-abc", "abc", "1", ""] {
            assert_eq!(named(&snapshots, name), None, "{name}");
        }
    }

    #[test]
    fn the_receipt_says_what_came_back_and_why_the_branch_did_not() {
        let mut restored = Restored {
            path: "/project/wt".into(),
            branch: Some("feature".into()),
            note: None,
        };
        assert_eq!(
            human(&restored),
            "Restored /project/wt on feature with its unsaved work. Ignored files such as .env were not kept."
        );
        restored.branch = None;
        restored.note = Some("feature has moved on".into());
        assert_eq!(
            human(&restored),
            "Restored /project/wt with its unsaved work. Ignored files such as .env were not kept.\nfeature has moved on."
        );
    }
}
