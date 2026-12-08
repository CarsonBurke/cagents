use super::super::*;
use cagents::{
    account::{AccountId, remote::Restored},
    agent::Provider,
    device_service::{Operation, Reply},
};

#[derive(serde::Deserialize)]
struct Receipt {
    restored: Restored,
}

pub(super) fn execute(provider: Provider, key: uuid::Uuid) -> Result<CommandOutput, AppError> {
    let mut client = control_daemon_client()?;
    execute_with(&mut client, provider, key)
}

fn execute_with(
    client: &mut ControlClient,
    provider: Provider,
    key: uuid::Uuid,
) -> Result<CommandOutput, AppError> {
    let id: AccountId = format!("{}/{key}", provider.executable())
        .parse()
        .map_err(|error| AppError::new("account_restore", error))?;
    client
        .authenticate(Authority::from_environment())
        .map_err(protocol_error)?;
    let reply = client
        .device_operation(Operation::AccountLifecycle {
            operation: cagents::account::remote::Operation::Restore { provider, key },
        })
        .map_err(protocol_error)?;
    let Reply::AccountLifecycle(value) = reply else {
        return Err(AppError::new(
            "account_restore",
            "Unexpected account restore response. Check the account list before retrying.",
        ));
    };
    let Receipt { restored } = serde_json::from_value(value).map_err(|_| {
        AppError::new(
            "account_restore",
            "Invalid account restore response. Check the account list before retrying.",
        )
    })?;
    let (human, status, account, duplicate_of) = match restored {
        Restored::Listed => (format!("Restored {id}"), "restored", Some(id), None),
        Restored::Archived { duplicate_of } => (
            format!("Restored {id} and archived it because {duplicate_of} uses the same sign-in."),
            "archived",
            Some(id),
            Some(duplicate_of),
        ),
        // The registry may know this home under a linked account's ID,
        // or as a pending sign-in with no account yet.
        Restored::AlreadyRegistered => (
            "This home is already listed or has a sign-in in progress.".into(),
            "already_known",
            None,
            None,
        ),
    };
    Ok(CommandOutput {
        command: "account.restore",
        human,
        data: json!({"home": key, "account": account, "status": status, "duplicate_of": duplicate_of}),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use cagents::{
        model::{BootId, HostIncarnation, HostSessionId, HostSessionProof},
        terminal_ipc::{
            ClientEnvelope, ClientRequest, PROTOCOL_VERSION, ProtocolError, ProtocolErrorCode,
            ServerEnvelope, ServerMessage, ServerResponse, read_frame, write_frame,
        },
    };
    use clap::Parser;
    use std::{os::unix::net::UnixStream, thread};

    const KEY: &str = "e5302f95-86a0-4ee5-8eca-fb38bb7d8e33";

    #[test]
    fn restore_requires_a_supported_provider_and_managed_home_uuid() {
        let cli = Cli::try_parse_from([
            "cagents", "--device", "fw16", "account", "restore", "codex", KEY,
        ])
        .unwrap();
        assert_eq!(cli.global.device.as_deref(), Some("fw16"));
        assert!(matches!(
            cli.command,
            TopCommand::Account {
                command: AccountCommand::Restore { provider: Provider::Codex, key },
            } if key.to_string() == KEY
        ));
        for (provider, key) in [("omp", KEY), ("codex", "system"), ("agy", "/private/home")] {
            assert!(Cli::try_parse_from(["cagents", "account", "restore", provider, key]).is_err());
        }
    }

    #[test]
    fn restore_sends_only_the_named_home_with_the_callers_authority() {
        let duplicate_of = "codex/system".parse().unwrap();
        let key = KEY.parse().unwrap();
        for (restored, expected) in [
            (Some(Restored::Listed), Some("restored")),
            (Some(Restored::Archived { duplicate_of }), Some("archived")),
            (Some(Restored::AlreadyRegistered), Some("already_known")),
            (None, None),
        ] {
            let (stream, mut peer) = UnixStream::pair().unwrap();
            peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            peer.set_write_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let worker = thread::spawn(move || {
                let proof = HostSessionProof {
                    host_session_id: HostSessionId::new("restore-peer"),
                    boot_id: BootId::new("private-boot"),
                    host_incarnation: HostIncarnation::new("private-incarnation"),
                };
                let mut restored = restored;
                for step in 0..3 {
                    let envelope: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
                    if step > 0 {
                        assert_eq!(envelope.proof.as_ref(), Some(&proof));
                    }
                    let response = match (step, envelope.request) {
                        (0, ClientRequest::Connect { .. }) => ServerMessage::Response {
                            response: ServerResponse::Connected {
                                proof: proof.clone(),
                                resumed: vec![],
                            },
                        },
                        (1, ClientRequest::Authenticate { authority }) => {
                            assert!(authority == Authority::from_environment());
                            ServerMessage::Response {
                                response: ServerResponse::Accepted,
                            }
                        }
                        (
                            2,
                            ClientRequest::DeviceOperation {
                                operation:
                                    Operation::AccountLifecycle {
                                        operation:
                                            cagents::account::remote::Operation::Restore {
                                                provider: Provider::Codex,
                                                key: sent_key,
                                            },
                                    },
                            },
                        ) if sent_key == key => match restored.take() {
                            Some(restored) => ServerMessage::Response {
                                response: ServerResponse::DeviceOperation {
                                    reply: Reply::AccountLifecycle(json!({
                                        "restored": restored,
                                        "registry": {"accounts": [{"linked_home": "/private/example"}]},
                                    })),
                                },
                            },
                            None => ServerMessage::Error(ProtocolError::new(
                                ProtocolErrorCode::PermissionDenied,
                                "account restore requires user authority",
                                false,
                            )),
                        },
                        _ => panic!("unexpected account restore request"),
                    };
                    write_frame(
                        &mut peer,
                        &ServerEnvelope {
                            version: PROTOCOL_VERSION,
                            request_id: Some(envelope.request_id),
                            proof: proof.clone(),
                            message: response,
                        },
                    )
                    .unwrap();
                }
                assert!(read_frame::<ClientEnvelope>(&mut peer).unwrap().is_none());
            });
            let mut client = ControlClient::from_stream(stream).unwrap();
            let result = execute_with(&mut client, Provider::Codex, key);
            drop(client);
            worker.join().unwrap();

            if let Some(status) = expected {
                let output = result.unwrap();
                assert_eq!(output.command, "account.restore");
                assert_eq!(output.data["status"], status);
                assert_eq!(output.data["home"], KEY);
                if status == "already_known" {
                    assert!(output.data["account"].is_null());
                    assert!(output.human.contains("sign-in in progress"));
                } else {
                    assert_eq!(output.data["account"], format!("codex/{KEY}"));
                }
                assert!(!output.data.to_string().contains("/private/example"));
            } else {
                let Err(error) = result else {
                    panic!("refused restore was accepted");
                };
                assert!(error.message.contains("requires user authority"));
            }
        }
    }
}
