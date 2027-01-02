//! Asking a provider how its sign-in stands and which models it offers
//! through its Agent Client Protocol server alone, as for OpenCode and
//! Mistral Vibe: neither reports an identity or its limits there.
//! OpenCode's CLI lists the services it is signed in to (see
//! [`super::sign_in`]).
//!
//! The shared ACP probe opens a session without prompting a model, and
//! closes and deletes it again where the server can. Both providers have only
//! their system sign-in.
use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
};

use tokio::{process::Command, time::Instant};

use super::{
    CatalogObservation, Identity, Observed, Probed, UsageSnapshot, UsageStatus,
    acp::{self, Opened},
    sign_in,
};
use crate::{
    account::Account,
    agent::{Acp, Provider},
};

/// Probes the selected account, and asks what it is signed in to.
pub(super) async fn probe(
    account: &Account,
    program: &Path,
    search_path: Option<&OsStr>,
    deadline: Instant,
) -> Result<(Probed, sign_in::Reading), String> {
    let Observed {
        value: opened,
        observed_at,
    } = open(account, program, search_path).await?;
    let reading = if account.provider == Provider::OpenCode && opened.signed_in {
        sign_in::opencode(opencode_command(account, program, search_path), deadline).await
    } else {
        sign_in::Reading::Unknown
    };
    Ok((probed(account.provider, opened, observed_at), reading))
}

/// Lists the models the selected account offers.
pub(super) async fn list(
    account: &Account,
    program: &Path,
    search_path: Option<&OsStr>,
) -> Result<Option<CatalogObservation>, String> {
    let opened = open(account, program, search_path).await?;
    Ok(opened.value.catalog)
}

async fn open(
    account: &Account,
    program: &Path,
    search_path: Option<&OsStr>,
) -> Result<Observed<Opened>, String> {
    let provider = account.provider;
    let label = provider.label();
    let acp = provider
        .acp()
        .ok_or_else(|| format!("{label} has no ACP server"))?;
    let server = server(provider, acp, program, search_path)?;
    let workspace = tempfile::tempdir()
        .map_err(|_| format!("{label}'s probe directory could not be prepared"))?;
    let mut command = if provider == Provider::OpenCode {
        opencode_command(account, &server, search_path)
    } else {
        super::command_with_path(account, &server, search_path)
    };
    command.args(acp.acp_args);
    acp::probe_session(command, workspace.path()).await
}

/// OpenCode's CLI, which never starts an update for a probe.
fn opencode_command(account: &Account, program: &Path, search_path: Option<&OsStr>) -> Command {
    let mut command = super::command_with_path(account, program, search_path);
    command.env(crate::agent::opencode::DISABLE_AUTOUPDATE_ENV, "1");
    command
}

/// The program that serves ACP beside the installed `program`.
fn server(
    provider: Provider,
    acp: Acp,
    program: &Path,
    search_path: Option<&OsStr>,
) -> Result<PathBuf, String> {
    let Some(found) = program.to_str() else {
        return Ok(program.to_path_buf());
    };
    let path = search_path.and_then(OsStr::to_str).unwrap_or_default();
    let server = acp.resolve_program(provider, found, Path::new("/"), path);
    if server.contains('/') {
        return Ok(server.into());
    }
    super::find_executable(&server, search_path).ok_or_else(|| {
        format!(
            "{}'s ACP server (`{server}`) is not installed beside `{}` or on PATH.",
            provider.label(),
            provider.executable()
        )
    })
}

fn probed(provider: Provider, opened: Opened, observed_at: u64) -> Probed {
    let label = provider.label();
    if !opened.signed_in {
        let sign_in = provider
            .login_args(false)
            .map(|arguments| {
                let command = [&[provider.executable()], arguments].concat().join(" ");
                format!(" Run `{command}` to sign in to {label}.")
            })
            .unwrap_or_default();
        return Probed::state(
            UsageStatus::NeedsLogin,
            &format!("Signed out of {label}.{sign_in}"),
            observed_at,
            opened.catalog,
        );
    }
    Probed {
        identity: Some(Identity::default()),
        snapshot: UsageSnapshot::state(
            UsageStatus::Ok,
            format!("{label} does not report its limits"),
            observed_at,
        ),
        plan_metadata: Default::default(),
        antigravity: None,
        catalog: opened.catalog,
        unread_resets: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn install(directory: &Path, name: &str) -> PathBuf {
        let program = directory.join(name);
        std::fs::write(&program, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        program
    }

    fn served(provider: Provider, program: &Path, path: Option<&OsStr>) -> Result<PathBuf, String> {
        server(provider, provider.acp().unwrap(), program, path)
    }

    #[test]
    fn finds_the_server_beside_the_program_or_on_the_path() {
        let directory = tempfile::tempdir().unwrap();
        let opencode = install(directory.path(), "opencode");
        assert_eq!(
            served(Provider::OpenCode, &opencode, None).unwrap(),
            opencode
        );

        let vibe = install(directory.path(), "vibe");
        let elsewhere = tempfile::tempdir().unwrap();
        let on_path = install(elsewhere.path(), "vibe-acp");
        let path = Some(elsewhere.path().as_os_str());
        assert!(
            served(Provider::Vibe, &vibe, None)
                .unwrap_err()
                .contains("`vibe-acp`")
        );
        assert_eq!(served(Provider::Vibe, &vibe, path).unwrap(), on_path);
        let beside = install(directory.path(), "vibe-acp");
        assert_eq!(served(Provider::Vibe, &vibe, path).unwrap(), beside);
    }

    #[test]
    fn interprets_signed_in_and_signed_out_probe_replies() {
        for (provider, command) in [
            (Provider::OpenCode, "`opencode auth login`"),
            (Provider::Vibe, "`vibe --setup`"),
        ] {
            let signed_out = probed(provider, Opened::default(), 1_000);
            assert_eq!(signed_out.snapshot.status, UsageStatus::NeedsLogin);
            assert!(signed_out.identity.is_none());
            let said = format!("{:?}", signed_out.snapshot);
            assert!(said.contains(command), "{said}");

            let signed_in = probed(
                provider,
                Opened {
                    signed_in: true,
                    session: Some("session-1".into()),
                    catalog: None,
                    tier: None,
                    version: Some("1.0.0".into()),
                },
                2_000,
            );
            assert_eq!(signed_in.snapshot.status, UsageStatus::Ok);
            assert!(signed_in.identity.is_some());
        }
    }
}
