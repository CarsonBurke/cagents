//! Reads and changes the settings this computer's background service goes by,
//! for a window on another computer. The service reads the same file.

use super::*;
use crate::{
    device_service::daemon_settings::{Change, Reply, Request, Settings},
    host::{
        agent_execution::terminals::{Guardrail, admit_person_only},
        work::merged_notices,
    },
    settings::{self, AppSettings, FileRead},
    work::MAX_STALE_AFTER_DAYS,
};
use std::path::Path;

/// As `settings.toml` names them.
const NAMES: [&str; 6] = [
    "notify_merged_worktrees",
    "managed_worktree_directory",
    "work_stale_after_days",
    "credit_cagents_in_commits",
    "send_problems_back",
    "resume_sessions_after_reboot",
];

pub(super) fn answer(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let request = payload::<Request>(frame)?;
    let mut reply = carry_out(host, client_id, request)?;
    if let Reply::Settings(settings) = &mut reply {
        // This asks Git, so it waits until nothing here is held.
        settings.outdated_git = crate::agent::coauthor::outdated_git();
    }
    super::reply::<Request>(frame, proof, reply, Vec::new())
}

fn carry_out(
    host: &SharedHost,
    client_id: ClientId,
    request: Request,
) -> Result<Reply, ProtocolError> {
    // Before the baseline, which admits an agent with Full approvals.
    admit_person_only(host, client_id, Guardrail::DaemonSettings)?;
    let gate = control_gate(host);
    let _shared = gate.shared();
    admit_shared_request(
        host,
        client_id,
        &ClientRequest::DeviceTrust {
            request: crate::device_trust::Request::Links,
        },
    )?;
    let refused =
        |message: String| ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false);
    let changes = request != Request::Read;
    let reply = crate::instance::settings_path()
        .ok_or_else(|| "This account has no configuration directory.".to_owned())
        .and_then(|path| apply(&path, request))
        .map_err(refused)?;
    if changes && matches!(reply, Reply::Settings(_)) {
        // The rest is read whenever it's needed.
        merged_notices::settings_changed(host);
        if let Some(work) = host.services().work() {
            work.settings_changed();
        }
        // It looks for finished worktrees in the folder chosen here.
        host.wake_finished_worktrees();
    }
    Ok(reply)
}

/// The settings, unless what the file says of one of these is unknown.
fn readable(read: FileRead) -> Option<AppSettings> {
    let unknown = read
        .problem
        .as_ref()
        .is_some_and(|problem| NAMES.iter().any(|name| problem.hides(name)));
    (!unknown).then(|| read.settings.unwrap_or_default())
}

/// The settings as the file has them, which says nothing of Git.
fn apply(path: &Path, request: Request) -> Result<Reply, String> {
    let settings = match request {
        Request::Read => readable(settings::read_file(path)),
        Request::Change(change) => {
            check(&change)?;
            settings::change_file(path, readable, |settings| match change {
                Change::NotifyMergedWorktrees(on) => settings.notify_merged_worktrees = on,
                Change::ManagedWorktreeDirectory(directory) => {
                    directory
                        .trim()
                        .clone_into(&mut settings.managed_worktree_directory);
                }
                Change::WorkStaleAfterDays(days) => settings.work_stale_after_days = days,
                Change::CreditCagentsInCommits(on) => settings.credit_cagents_in_commits = on,
                Change::SendProblemsBack(on) => settings.send_problems_back = on,
                Change::ResumeSessionsAfterReboot(on) => {
                    settings.resume_sessions_after_reboot = on;
                }
            })
            .map_err(|error| error.to_string())?
        }
    };
    Ok(settings.map_or(Reply::Unusable, |settings| {
        Reply::Settings(Settings {
            notify_merged_worktrees: settings.notify_merged_worktrees,
            managed_worktree_directory: settings.managed_worktree_directory,
            work_stale_after_days: settings.work_stale_after_days,
            credit_cagents_in_commits: settings.credit_cagents_in_commits,
            send_problems_back: settings.send_problems_back,
            resume_sessions_after_reboot: settings.resume_sessions_after_reboot,
            outdated_git: None,
        })
    }))
}

/// Refuses a value that reading the file would refuse afterwards.
fn check(change: &Change) -> Result<(), String> {
    match change {
        Change::ManagedWorktreeDirectory(directory)
            if !settings::valid_managed_worktree_directory(directory) =>
        {
            Err("Enter a folder for worktrees.".into())
        }
        Change::WorkStaleAfterDays(days) if !(1..=MAX_STALE_AFTER_DAYS).contains(days) => Err(
            format!("Work is stale after 1 to {MAX_STALE_AFTER_DAYS} days."),
        ),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::PathBuf};

    fn file(text: &str) -> (tempfile::TempDir, PathBuf) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.toml");
        let version = settings::SETTINGS_SCHEMA_VERSION;
        fs::write(&path, format!("schema_version = {version}\n{text}")).unwrap();
        (directory, path)
    }

    fn defaults() -> Settings {
        Settings {
            notify_merged_worktrees: false,
            managed_worktree_directory: ".worktrees/".into(),
            work_stale_after_days: crate::work::DEFAULT_STALE_AFTER_DAYS,
            credit_cagents_in_commits: false,
            send_problems_back: true,
            resume_sessions_after_reboot: false,
            outdated_git: None,
        }
    }

    #[test]
    fn each_change_sets_its_own_setting_and_keeps_the_rest_of_the_file() {
        let (_directory, path) = file(
            "terminal_font_size = 15.0\n\
             future_preference = \"kept\"\n",
        );
        let mut expected = defaults();
        assert_eq!(
            apply(&path, Request::Read),
            Ok(Reply::Settings(expected.clone()))
        );
        let mut change = |change, set: &dyn Fn(&mut Settings)| {
            set(&mut expected);
            assert_eq!(
                apply(&path, Request::Change(change)),
                Ok(Reply::Settings(expected.clone()))
            );
        };
        change(Change::NotifyMergedWorktrees(true), &|settings| {
            settings.notify_merged_worktrees = true;
        });
        change(
            Change::ManagedWorktreeDirectory(" ../trees ".into()),
            &|settings| settings.managed_worktree_directory = "../trees".into(),
        );
        change(Change::WorkStaleAfterDays(30), &|settings| {
            settings.work_stale_after_days = 30;
        });
        change(Change::CreditCagentsInCommits(true), &|settings| {
            settings.credit_cagents_in_commits = true;
        });
        change(Change::SendProblemsBack(false), &|settings| {
            settings.send_problems_back = false;
        });
        change(Change::ResumeSessionsAfterReboot(true), &|settings| {
            settings.resume_sessions_after_reboot = true;
        });
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("future_preference = \"kept\""), "{text}");
        assert_eq!(settings::load(&path).unwrap().terminal_font_size, 15.0);
        // What the service itself reads of them.
        assert_eq!(settings::send_problems_back(&path), Ok(false));
        assert_eq!(settings::resume_sessions_after_reboot(&path), Ok(true));
        assert_eq!(
            settings::boolean_preference(&path, crate::agent::coauthor::SETTING, false),
            Ok(true)
        );
        assert_eq!(
            settings::boolean_preference(&path, "notify_merged_worktrees", false),
            Ok(true)
        );
        assert_eq!(crate::work::stale_after_days(&path).unwrap(), 30);
    }

    #[test]
    fn a_value_the_file_could_not_hold_is_refused_and_changes_nothing() {
        let (_directory, path) = file("work_stale_after_days = 9\n");
        let before = fs::read(&path).unwrap();
        for change in [
            Change::WorkStaleAfterDays(0),
            Change::WorkStaleAfterDays(366),
            Change::ManagedWorktreeDirectory("  ".into()),
            Change::ManagedWorktreeDirectory("trees\n".into()),
        ] {
            assert!(
                apply(&path, Request::Change(change.clone())).is_err(),
                "{change:?}"
            );
        }
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[test]
    fn a_file_that_cannot_be_used_is_neither_guessed_at_nor_written() {
        for bad in [
            "send_problems_back = \"yes\"\n",
            "work_stale_after_days = 1000\n",
            "managed_worktree_directory = \"\"\n",
            "not toml\n",
        ] {
            let (_directory, path) = file(bad);
            let before = fs::read(&path).unwrap();
            assert_eq!(apply(&path, Request::Read), Ok(Reply::Unusable), "{bad}");
            assert_eq!(
                apply(&path, Request::Change(Change::CreditCagentsInCommits(true))),
                Ok(Reply::Unusable),
                "{bad}"
            );
            assert_eq!(fs::read(&path).unwrap(), before);
        }
        // Another setting's fault is none of these settings' business.
        let (_directory, path) = file("terminal_font_size = \"big\"\n");
        assert_eq!(apply(&path, Request::Read), Ok(Reply::Settings(defaults())));
    }
}
