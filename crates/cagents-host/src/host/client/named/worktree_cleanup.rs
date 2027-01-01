//! Reads and changes automatic finished-worktree deletion settings on this
//! computer, for a window on another computer. The finished-worktrees service
//! reads the same settings file by the same fail-closed rule.

use super::*;
use crate::{
    device_service::worktree_cleanup::{Policy, Reply, Request},
    host::agent_execution::terminals::{Guardrail, admit_person_only},
    settings::{
        self, AppSettings, FileProblem, FileRead, MAX_DELETE_FINISHED_WORKTREES_AFTER_HOURS,
        MIN_DELETE_FINISHED_WORKTREES_AFTER_HOURS,
    },
};
use std::path::Path;

pub(super) fn answer(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let request = payload::<Request>(frame)?;
    let reply = carry_out(host, client_id, request)?;
    super::reply::<Request>(frame, proof, reply, Vec::new())
}

fn carry_out(
    host: &SharedHost,
    client_id: ClientId,
    request: Request,
) -> Result<Reply, ProtocolError> {
    // Before the baseline, which admits an agent with Full approvals.
    admit_person_only(host, client_id, Guardrail::WorktreeCleanup)?;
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
    let is_write = request != Request::Read;
    let reply = crate::instance::settings_path()
        .ok_or_else(|| "This account has no configuration directory.".to_owned())
        .and_then(|path| apply(&path, cfg!(target_os = "linux"), request))
        .map_err(refused)?;
    if is_write && matches!(reply, Reply::Policy(_)) {
        host.wake_finished_worktrees();
    }
    Ok(reply)
}

fn readable(read: FileRead) -> Option<AppSettings> {
    if read
        .problem
        .as_ref()
        .is_some_and(FileProblem::hides_worktree_cleanup)
    {
        None
    } else {
        Some(read.settings.unwrap_or_default())
    }
}

fn validate_after_hours(after_hours: u16) -> Result<(), String> {
    if !(MIN_DELETE_FINISHED_WORKTREES_AFTER_HOURS..=MAX_DELETE_FINISHED_WORKTREES_AFTER_HOURS)
        .contains(&after_hours)
    {
        return Err(format!(
            "The wait before deleting must be between \
             {MIN_DELETE_FINISHED_WORKTREES_AFTER_HOURS} and \
             {MAX_DELETE_FINISHED_WORKTREES_AFTER_HOURS} hours."
        ));
    }
    Ok(())
}

fn apply(path: &Path, supported: bool, request: Request) -> Result<Reply, String> {
    if !supported {
        return match request {
            Request::Read => Ok(Reply::Policy(Policy {
                supported: false,
                enabled: false,
                after_hours: settings::DEFAULT_DELETE_FINISHED_WORKTREES_AFTER_HOURS,
            })),
            Request::SetEnabled(_) | Request::SetAfterHours(_) | Request::Apply { .. } => {
                Err("Only Linux computers can delete finished worktrees automatically.".into())
            }
        };
    }
    let updated = match request {
        Request::Read => readable(settings::read_file(path)),
        Request::SetEnabled(enabled) => change(path, |settings| {
            settings.delete_finished_worktrees = enabled;
        })?,
        Request::SetAfterHours(after_hours) => {
            validate_after_hours(after_hours)?;
            change(path, |settings| {
                settings.delete_finished_worktrees_after_hours = after_hours;
            })?
        }
        Request::Apply {
            enabled,
            after_hours,
        } => {
            validate_after_hours(after_hours)?;
            change(path, |settings| {
                settings.delete_finished_worktrees = enabled;
                settings.delete_finished_worktrees_after_hours = after_hours;
            })?
        }
    };
    Ok(match updated {
        Some(settings) => Reply::Policy(Policy {
            supported: true,
            enabled: settings.delete_finished_worktrees,
            after_hours: settings.delete_finished_worktrees_after_hours,
        }),
        None => Reply::Unusable,
    })
}

fn change(
    path: &Path,
    change: impl FnOnce(&mut AppSettings),
) -> Result<Option<AppSettings>, String> {
    settings::change_file(path, readable, change).map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    fn file(text: &str) -> (tempfile::TempDir, PathBuf) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.toml");
        let version = settings::SETTINGS_SCHEMA_VERSION;
        fs::write(&path, format!("schema_version = {version}\n{text}")).unwrap();
        (directory, path)
    }

    #[test]
    fn single_field_changes_keep_other_settings_and_unknown_keys() {
        let (_directory, path) = file(
            "terminal_font_size = 15.0\n\
             delete_finished_worktrees = false\n\
             future_preference = \"kept\"\n",
        );
        assert_eq!(
            apply(&path, true, Request::Read),
            Ok(Reply::Policy(Policy {
                supported: true,
                enabled: false,
                after_hours: 24,
            }))
        );
        assert_eq!(
            apply(&path, true, Request::SetAfterHours(6)),
            Ok(Reply::Policy(Policy {
                supported: true,
                enabled: false,
                after_hours: 6,
            }))
        );
        assert_eq!(
            apply(&path, true, Request::SetEnabled(true)),
            Ok(Reply::Policy(Policy {
                supported: true,
                enabled: true,
                after_hours: 6,
            }))
        );
        assert_eq!(
            apply(
                &path,
                true,
                Request::Apply {
                    enabled: false,
                    after_hours: 72,
                },
            ),
            Ok(Reply::Policy(Policy {
                supported: true,
                enabled: false,
                after_hours: 72,
            }))
        );
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("future_preference = \"kept\""), "{text}");
        let loaded = settings::load(&path).unwrap();
        assert_eq!(loaded.terminal_font_size, 15.0);
        assert!(!loaded.delete_finished_worktrees);
        assert_eq!(loaded.delete_finished_worktrees_after_hours, 72);
    }

    #[test]
    fn unsupported_platform_reads_unsupported_and_refuses_writes() {
        let (_directory, path) = file("delete_finished_worktrees = false\n");
        let before = fs::read(&path).unwrap();
        assert_eq!(
            apply(&path, false, Request::Read),
            Ok(Reply::Policy(Policy {
                supported: false,
                enabled: false,
                after_hours: 24,
            }))
        );
        for write in [
            Request::SetEnabled(true),
            Request::SetAfterHours(12),
            Request::Apply {
                enabled: true,
                after_hours: 12,
            },
        ] {
            assert!(apply(&path, false, write).is_err());
        }
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[test]
    fn invalid_after_hours_is_refused_without_touching_file() {
        let (_directory, path) = file("delete_finished_worktrees = true\n");
        let before = fs::read(&path).unwrap();
        for bad in [0, 1, 2, 721, u16::MAX] {
            assert!(apply(&path, true, Request::SetAfterHours(bad)).is_err());
            assert!(
                apply(
                    &path,
                    true,
                    Request::Apply {
                        enabled: true,
                        after_hours: bad,
                    },
                )
                .is_err()
            );
        }
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[test]
    fn unusable_settings_returns_unusable_and_does_not_overwrite() {
        for bad in [
            "delete_finished_worktrees = \"yes\"\n",
            "delete_finished_worktrees_after_hours = 1000\n",
            "managed_worktree_directory = \"\"\n",
        ] {
            let (_directory, path) = file(bad);
            let before = fs::read(&path).unwrap();
            assert_eq!(apply(&path, true, Request::Read), Ok(Reply::Unusable));
            assert_eq!(
                apply(&path, true, Request::SetEnabled(true)),
                Ok(Reply::Unusable)
            );
            assert_eq!(fs::read(&path).unwrap(), before);
        }
    }
}
