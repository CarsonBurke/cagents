use super::super::*;
use cagents::{
    account::{
        AccountId,
        remote::{Archived, Operation as Lifecycle, RemovalPlan},
    },
    device_service::{Operation, Reply},
};
use serde::Deserialize;

use super::reference::Resolved;

#[derive(Deserialize)]
struct Revision {
    revision: u64,
}

pub(super) fn execute(account: Resolved, confirmed: bool) -> Result<CommandOutput, AppError> {
    confirm(&account, confirmed)?;
    let mut client = control_daemon_client()?;
    execute_with(&mut client, account)
}

fn confirm(account: &Resolved, confirmed: bool) -> Result<(), AppError> {
    if !confirmed {
        return Err(AppError::new(
            "confirmation",
            format!(
                "Pass --yes to remove {} from the selected device. Linked files are kept; managed file deletion is unavailable.",
                account.shown
            ),
        ));
    }
    Ok(())
}

fn execute_with(client: &mut ControlClient, account: Resolved) -> Result<CommandOutput, AppError> {
    let value = request(
        client,
        Lifecycle::Remove {
            id: account.id.clone(),
        },
        "account_remove",
    )?;
    let (registry, error): (Revision, Option<String>) = serde_json::from_value(value)
        .map_err(|error| AppError::new("account_remove", format!("Invalid account removal response: {error}; inspect account list before retrying")))?;
    if let Some(error) = error {
        return Err(AppError::new(
            "account_remove",
            format!(
                "The background service reported incomplete removal: {error}; inspect account list before retrying"
            ),
        ));
    }
    Ok(CommandOutput {
        command: "account.remove",
        human: format!("Removed account registration: {}", account.shown),
        data: json!({"account": account.id, "registration_removed": true, "revision": registry.revision}),
    })
}

pub(super) fn plan(account: Resolved) -> Result<CommandOutput, AppError> {
    let mut client = control_daemon_client()?;
    let RemovalPlan { conversations } = read_plan(&mut client, &account.id)?;
    Ok(CommandOutput {
        command: "account.removal-plan",
        human: format!("{} has {conversations} saved chats.", account.shown),
        data: json!({"account": account.id, "conversations": conversations}),
    })
}

fn read_plan(client: &mut ControlClient, account: &AccountId) -> Result<RemovalPlan, AppError> {
    let value = request(
        client,
        Lifecycle::RemovalPlan {
            id: account.clone(),
        },
        "account_removal_plan",
    )?;
    serde_json::from_value(value).map_err(|error| {
        AppError::new(
            "account_removal_plan",
            format!("Invalid removal plan response: {error}"),
        )
    })
}

pub(super) fn archive(
    account: Resolved,
    move_to: Option<Resolved>,
    confirmed: bool,
) -> Result<CommandOutput, AppError> {
    if !confirmed {
        return Err(AppError::new(
            "confirmation",
            "Pass --yes to confirm signing out and archiving the account",
        ));
    }
    let mut client = control_daemon_client()?;
    client
        .authenticate(effective_authority())
        .map_err(protocol_error)?;
    let value = match client.device_operation(Operation::AccountLifecycle {
        operation: Lifecycle::Archive {
            id: account.id.clone(),
            move_to: move_to.as_ref().map(|target| target.id.clone()),
        },
    }) {
        Ok(Reply::AccountLifecycle(value)) => value,
        Ok(_) => {
            return Err(AppError::new(
                "account_archive",
                "Unexpected account lifecycle response. Inspect account list before retrying.",
            ));
        }
        Err(error) => return Err(archive_error(error, &account.shown)),
    };
    let archived: Archived = serde_json::from_value(value).map_err(|error| {
        AppError::new(
            "account_archive",
            format!("Invalid archive response: {error}. Inspect account list before retrying."),
        )
    })?;
    let mut human = match &move_to {
        Some(target) => format!(
            "Copied {} chats to {} and archived {}.",
            archived.moved, target.shown, account.shown
        ),
        None => format!("Archived {} and kept its chat history.", account.shown),
    };
    if let Some(left_out) = archived.left_out_summary() {
        human.push(' ');
        human.push_str(&left_out);
    }
    let mut data = json!({
        "account": account.id,
        "archived": true,
        "moved": archived.moved,
        "move_to": move_to.map(|target| target.id),
        "revision": archived.revision,
    });
    if !archived.left_out.is_empty() || archived.left_out_more > 0 {
        let object = data
            .as_object_mut()
            .expect("archive output is a JSON object");
        object.insert("left_out".into(), json!(archived.left_out));
        if archived.left_out_more > 0 {
            object.insert("left_out_more".into(), json!(archived.left_out_more));
        }
    }
    Ok(CommandOutput {
        command: "account.archive",
        human,
        data,
    })
}

/// Why no answer to an archive came back. One that is only slow, as while many
/// chats are copied, goes on in the background and is a timeout like any other.
fn archive_error(error: ControlError, account: &str) -> AppError {
    if !matches!(error, ControlError::ReplyTimeout { .. }) {
        return protocol_error(error);
    }
    AppError::new(
        "timeout",
        format!(
            "Timed out waiting for {account} to finish archiving; the background service may still be running it. Check `{} account list` before retrying. ({error})",
            super::super::format::program()
        ),
    )
}

fn request(
    client: &mut ControlClient,
    operation: Lifecycle,
    error_kind: &'static str,
) -> Result<serde_json::Value, AppError> {
    client
        .authenticate(effective_authority())
        .map_err(protocol_error)?;
    match client
        .device_operation(Operation::AccountLifecycle { operation })
        .map_err(protocol_error)?
    {
        Reply::AccountLifecycle(value) => Ok(value),
        _ => Err(AppError::new(
            error_kind,
            "Unexpected account lifecycle response. Inspect account list before retrying.",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn wait_ran_out() -> AppError {
        archive_error(
            ControlError::ReplyTimeout {
                timeout: std::time::Duration::from_secs(30),
                error: cagents::terminal_ipc::FrameError::Io(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "timed out",
                )),
            },
            "Work",
        )
    }

    /// Scripts tell a wait that ran out from a refusal by its kind and exit
    /// code.
    #[test]
    fn an_archive_that_outlasts_the_wait_is_a_timeout() {
        let error = wait_ran_out();
        assert_eq!(error.kind, "timeout");
        assert_eq!(error_exit_code(&error), std::process::ExitCode::from(3));
        assert!(error.message.contains("may still be running it"));
    }

    #[test]
    fn a_wait_that_ran_out_names_the_device_to_check() {
        crate::control::tests::on_a_named_device(|| {
            let message = wait_ran_out().message;
            assert!(
                message.contains("`cagents --device local account list`"),
                "{message}"
            );
        });
    }

    #[test]
    fn account_remove_requires_a_stable_id_and_explicit_confirmation() {
        let id: AccountId = "claude/00000000-0000-4000-8000-000000000001"
            .parse()
            .unwrap();
        assert!(
            Cli::try_parse_from(["cagents", "account", "remove", id.as_str(), "--yes"]).is_ok()
        );
        assert!(Cli::try_parse_from(["cagents", "account", "remove", id.as_str()]).is_err());
        assert!(Cli::try_parse_from(["cagents", "account", "remove", "/a/home", "--yes"]).is_err());
        let Err(error) = execute(id.into(), false) else {
            panic!("unconfirmed removal was accepted");
        };
        assert_eq!(error.kind, "confirmation");
        assert!(error.message.contains("--yes"));
    }

    #[test]
    fn archive_requires_confirmation_and_stable_account_ids() {
        let id = "codex/00000000-0000-4000-8000-000000000001";
        assert!(Cli::try_parse_from(["cagents", "account", "removal-plan", id]).is_ok());
        assert!(Cli::try_parse_from(["cagents", "account", "archive", id]).is_err());
        assert!(
            Cli::try_parse_from([
                "cagents",
                "account",
                "archive",
                id,
                "--move-to",
                "codex/system",
                "--yes"
            ])
            .is_ok()
        );
        assert!(
            Cli::try_parse_from([
                "cagents",
                "account",
                "archive",
                id,
                "--move-to",
                "/home",
                "--yes"
            ])
            .is_err()
        );
    }

    #[test]
    fn account_remove_uses_authenticated_lifecycle_without_retry_or_registry_replacement() {
        use cagents::{
            model::{BootId, HostIncarnation, HostSessionId, HostSessionProof},
            terminal_ipc::{
                ClientEnvelope, ClientRequest, PROTOCOL_VERSION, ProtocolError, ProtocolErrorCode,
                ServerEnvelope, ServerMessage, ServerResponse, read_frame, write_frame,
            },
        };
        use std::{os::unix::net::UnixStream, thread};
        // Success is the existing linked-account unregister response. Every
        // refusal/ambiguous reply stays an error rather than a local fallback.
        for outcome in 0..5 {
            let id: AccountId = "claude/00000000-0000-4000-8000-000000000001"
                .parse()
                .unwrap();
            let original = id.clone();
            let (stream, mut peer) = UnixStream::pair().unwrap();
            peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            peer.set_write_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let worker = thread::spawn(move || {
                let proof = HostSessionProof {
                    host_session_id: HostSessionId::new("remove-peer"),
                    boot_id: BootId::new("private-boot"),
                    host_incarnation: HostIncarnation::new("private-incarnation"),
                };
                for step in 0..3 {
                    let request: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
                    if step > 0 {
                        assert_eq!(request.proof.as_ref(), Some(&proof));
                    }
                    let response = match (step, request.request) {
                        (0, ClientRequest::Connect { .. }) => ServerResponse::Connected {
                            proof: proof.clone(),
                            resumed: vec![],
                        },
                        (1, ClientRequest::Authenticate { .. }) => ServerResponse::Accepted,
                        (
                            2,
                            ClientRequest::DeviceOperation {
                                operation:
                                    Operation::AccountLifecycle {
                                        operation:
                                            cagents::account::remote::Operation::Remove { id },
                                    },
                            },
                        ) if id == original => ServerResponse::DeviceOperation {
                            reply: Reply::AccountLifecycle(match outcome {
                                3 => json!([{"revision": 8}, "incomplete cleanup"]),
                                4 => json!({"unexpected": true}),
                                _ => {
                                    json!([{"revision": 8, "account": [{"linked_home": "/metadata-only"}]}, null])
                                }
                            }),
                        },
                        _ => panic!("unexpected lifecycle request"),
                    };
                    let message = if step == 2 && (outcome == 1 || outcome == 2) {
                        ServerMessage::Error(ProtocolError::new(
                            if outcome == 1 {
                                ProtocolErrorCode::PermissionDenied
                            } else {
                                ProtocolErrorCode::InvalidRequest
                            },
                            if outcome == 1 {
                                "agent tokens cannot remove accounts"
                            } else {
                                "File deletion is not available in this build. Your account and its files were kept."
                            },
                            false,
                        ))
                    } else {
                        ServerMessage::Response { response }
                    };
                    write_frame(
                        &mut peer,
                        &ServerEnvelope {
                            version: PROTOCOL_VERSION,
                            request_id: Some(request.request_id),
                            proof: proof.clone(),
                            message,
                        },
                    )
                    .unwrap();
                }
                assert!(
                    read_frame::<ClientEnvelope>(&mut peer).unwrap().is_none(),
                    "removal must not automatically retry"
                );
            });
            let mut client = ControlClient::from_stream(stream);
            let result = match &mut client {
                Ok(client) => execute_with(client, id.clone().into()),
                Err(_) => Err(AppError::new("fixture", "handshake failed")),
            };
            drop(client);
            worker.join().unwrap();
            if outcome == 0 {
                let output = result.unwrap();
                assert_eq!(
                    output.data,
                    json!({"account": id, "registration_removed": true, "revision": 8})
                );
                assert_eq!(output.human, format!("Removed account registration: {id}"));
                assert!(!output.data.to_string().contains("linked_home"));
            } else {
                let Err(error) = result else {
                    panic!("refused or invalid removal was accepted");
                };
                assert!(
                    error.message.contains(match outcome {
                        1 => "agent tokens",
                        2 => "files were kept",
                        3 => "incomplete removal",
                        _ => "Invalid account removal response",
                    }),
                    "{}",
                    error.message
                );
            }
        }
    }
}
