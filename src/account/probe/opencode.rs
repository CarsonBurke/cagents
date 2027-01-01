//! Asking OpenCode how its sign-in stands and which models it offers,
//! through its Agent Client Protocol server (`opencode acp`).
//!
//! `opencode acp` reuses the shared ACP probe (`initialize` -> `session/new`
//! -> `session/close`), running with `OPENCODE_DISABLE_AUTOUPDATE=1` so probes
//! never trigger background self-updates. OpenCode's `session/close` deletes
//! unprompted empty sessions automatically, and `session/new` succeeds without
//! making any paid model calls (including when only free `opencode/*` models
//! are available).
use std::{ffi::OsStr, path::Path};

use super::{
    CatalogObservation, Identity, Observed, Probed, UsageSnapshot, UsageStatus,
    acp::{self, Opened},
};
use crate::{account::Account, agent::Provider};

async fn open_opencode(
    account: &Account,
    program: &Path,
    search_path: Option<&OsStr>,
) -> Result<Observed<Opened>, String> {
    let acp = Provider::OpenCode
        .acp()
        .ok_or_else(|| "OpenCode has no ACP adapter".to_owned())?;
    let workspace = tempfile::tempdir()
        .map_err(|_| "OpenCode's probe directory could not be prepared".to_owned())?;
    let mut command = super::command_with_path(account, program, search_path);
    command
        .env(crate::agent::opencode::DISABLE_AUTOUPDATE_ENV, "1")
        .args(acp.acp_args);
    acp::probe_session(command, workspace.path()).await
}

/// Probes the selected OpenCode account via `opencode acp`.
pub(super) async fn probe_opencode(
    account: &Account,
    program: &Path,
    search_path: Option<&OsStr>,
) -> Result<Probed, String> {
    let Observed {
        value: opened,
        observed_at,
    } = open_opencode(account, program, search_path).await?;
    Ok(probed(opened, observed_at))
}

/// Lists the models offered by OpenCode via `opencode acp`.
pub(super) async fn list_opencode(
    account: &Account,
    program: &Path,
    search_path: Option<&OsStr>,
) -> Result<Option<CatalogObservation>, String> {
    let opened = open_opencode(account, program, search_path).await?;
    Ok(opened.value.catalog)
}

fn probed(opened: Opened, observed_at: u64) -> Probed {
    if !opened.signed_in {
        return Probed::state(
            UsageStatus::NeedsLogin,
            &format!(
                "Signed out of OpenCode. {}",
                crate::agent::opencode::sign_in_advice()
            ),
            observed_at,
            opened.catalog,
        );
    }
    Probed {
        identity: Some(Identity {
            email: None,
            organization: None,
            plan: None,
            disputed_by: None,
        }),
        snapshot: UsageSnapshot::state(
            UsageStatus::Ok,
            "OpenCode does not report its limits",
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

    #[test]
    fn interprets_signed_in_and_signed_out_probe_replies() {
        let signed_out = probed(Opened::default(), 1_000);
        assert_eq!(signed_out.snapshot.status, UsageStatus::NeedsLogin);
        assert!(signed_out.identity.is_none());

        let signed_in = probed(
            Opened {
                signed_in: true,
                session: Some("ses_fixture123".into()),
                catalog: None,
                tier: None,
                version: Some("1.17.13".into()),
            },
            2_000,
        );
        assert_eq!(signed_in.snapshot.status, UsageStatus::Ok);
        assert!(signed_in.identity.is_some());
    }
}
