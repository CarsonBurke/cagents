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
            format!(
                "Only the person can bring back a removed worktree. Ask them to run `{} work restore {}`",
                super::super::format::program(),
                super::super::format::shell_word(name),
            ),
        ));
    }
    let mut daemon = Daemon::connect(context, false)?;
    // The name says which project it is in, wherever this runs.
    let scope = match project {
        Some(project) => daemon.scope(Some(project))?,
        None => Scope::All,
    };
    let every = scope == Scope::All;
    let listed = daemon.send_with(Request::Snapshots { scope }, BOARD_TIMEOUT, |error| {
        // One project that can't be read fails the list of all of them.
        let one = every && matches!(error, ControlError::Remote { .. });
        let mut error = protocol_error(error);
        if one {
            error.message.push_str(
                ". Name the project of the snapshot with --project to leave out the others",
            );
        }
        error
    })?;
    let Response::Snapshots(snapshots) = listed else {
        return Err(AppError::new("work", "Unexpected Work board response"));
    };
    let program = super::super::format::program();
    let snapshot = named(&snapshots, name).map_err(|several| {
        let name = super::super::format::plain(name);
        if several {
            AppError::new(
                "work_snapshot_ambiguous",
                format!("Several projects have a snapshot named {name}. Say which with --project"),
            )
        } else {
            AppError::new(
                "work_snapshot_unknown",
                format!("No snapshot is named {name}. `{program} work snapshots` lists them"),
            )
        }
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
        Err(error) => return Err(unanswered(error)),
    };
    let copying = cagents::worktree_setup::copies_files(
        &restored.path,
        &cagents::process::CancellationToken::new(),
    )
    .then(|| {
        let path = restored.path.display().to_string();
        format!(
            "{program} work setup prepare {}",
            super::super::format::shell_word(&path)
        )
    });
    Ok(CommandOutput {
        command: "work.restore",
        human: human(&restored, copying.as_deref()),
        data: json!({ "snapshot": snapshot, "restored": restored }),
    })
}

/// A restore's failed request. Without an answer it may still be running.
fn unanswered(error: ControlError) -> AppError {
    if matches!(error, ControlError::ReplyTimeout { .. }) || error.is_connection_closed() {
        AppError::new(
            "work_restore_unanswered",
            format!(
                "{error}. The worktree may still come back. Look in its folder before you try again; the snapshot stays"
            ),
        )
    } else {
        protocol_error(error)
    }
}

/// The snapshot with this ref name, or with this last part of one, or else
/// whether several have it.
fn named<'a>(snapshots: &'a [SavedSnapshot], name: &str) -> Result<&'a SavedSnapshot, bool> {
    let last = |refname: &'a str| refname.rsplit('/').next();
    let mut found = snapshots
        .iter()
        .filter(|snapshot| snapshot.refname == name || last(&snapshot.refname) == Some(name));
    // Two projects can hold snapshots of the same moment and commit.
    match (found.next(), found.next()) {
        (Some(snapshot), None) => Ok(snapshot),
        (first, _) => Err(first.is_some()),
    }
}

/// `copying` is the command that copies the files setup copies, if any.
fn human(restored: &Restored, copying: Option<&str>) -> String {
    let mut text = format!(
        "Restored {}",
        super::super::format::plain(&restored.path.display().to_string())
    );
    if let Some(branch) = &restored.branch {
        text.push_str(&format!(" on {}", super::super::format::plain(branch)));
    }
    text.push_str(" with what its snapshot kept. Ignored files such as .env were not kept.");
    if let Some(command) = copying {
        text.push_str(&format!(
            "\nFiles that setup copies aren't in it. `{command}` copies them."
        ));
    }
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
            snapshot("b", "refs/cagents/finished/3-abc"),
        ];
        for name in ["refs/cagents/snapshots/1-abc", "1-abc"] {
            assert_eq!(named(&snapshots, name), Ok(&snapshots[0]));
        }
        // One of a finished worktree is found alike.
        for name in ["refs/cagents/finished/3-abc", "3-abc"] {
            assert_eq!(named(&snapshots, name), Ok(&snapshots[3]));
        }
        assert_eq!(named(&snapshots, "2-abc"), Err(true));
        for name in ["abc", "1", ""] {
            assert_eq!(named(&snapshots, name), Err(false), "{name}");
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
            human(&restored, None),
            "Restored /project/wt on feature with what its snapshot kept. Ignored files such as .env were not kept."
        );
        restored.branch = None;
        restored.note = Some("feature has moved on".into());
        assert_eq!(
            human(&restored, Some("cagents work setup prepare /project/wt")),
            "Restored /project/wt with what its snapshot kept. Ignored files such as .env were not kept.\nFiles that setup copies aren't in it. `cagents work setup prepare /project/wt` copies them.\nfeature has moved on."
        );
    }
}
