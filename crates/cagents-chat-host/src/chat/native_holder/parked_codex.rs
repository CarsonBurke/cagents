use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    account::scope::LaunchAccountScope,
    agent::Provider,
    chat::{
        protocol::{
            ProcessSpec,
            codex::{IdleResumePolicy, OPENS_DIFFERENTLY},
        },
        runtime::Handle,
    },
};

#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) struct CodexParkedLaunch {
    account: [u8; 32],
    environment: [u8; 32],
}

impl CodexParkedLaunch {
    pub(in crate::chat) fn capture(
        scope: &LaunchAccountScope,
        environment: &BTreeMap<String, String>,
    ) -> Self {
        Self {
            account: scope.queue_fingerprint(),
            environment: environment_fingerprint(environment),
        }
    }

    pub(in crate::chat) fn park(
        &self,
        thread: String,
        model: Option<String>,
        reasoning: Option<String>,
        policy: IdleResumePolicy,
    ) -> CodexParkedProof {
        CodexParkedProof {
            launch: self.clone(),
            thread,
            model,
            reasoning,
            policy,
        }
    }
}

/// The settings of the exact provider whose timed idle release settled.
#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct CodexParkedProof {
    launch: CodexParkedLaunch,
    thread: String,
    model: Option<String>,
    reasoning: Option<String>,
    policy: IdleResumePolicy,
}

impl CodexParkedProof {
    pub(super) fn names_thread(&self, thread: Option<&str>) -> bool {
        thread == Some(self.thread.as_str())
    }

    pub fn model_settings(&self) -> (Option<&str>, Option<&str>) {
        (self.model.as_deref(), self.reasoning.as_deref())
    }

    pub fn validate_launch(
        &self,
        spec: &ProcessSpec,
        recovery_environment: &BTreeMap<String, String>,
    ) -> Result<(), String> {
        let scope = LaunchAccountScope::resolve(
            Provider::Codex,
            &spec.working_directory,
            &spec.arguments,
            |name| spec.environment.get(name).map(std::ffi::OsString::from),
        )?;
        self.validate_execution(&scope, recovery_environment)
    }

    pub fn validate_successor(&self, successor: &Handle) -> Result<(), String> {
        if !successor.is_ready()
            || successor.is_completed()
            || successor.failure().is_some()
            || !self.names_thread(successor.confirmed_session_id().as_deref())
        {
            return Err("Codex did not confirm the parked conversation".into());
        }
        let scope = successor.launch_account_scope().map_err(str::to_owned)?;
        self.validate_execution(scope, &successor.recovery_environment())?;
        if !successor
            .local_model_settings()
            .is_some_and(|(model, reasoning)| {
                self.model_settings() == (model.as_deref(), reasoning.as_deref())
            })
            || !successor
                .codex_idle_policy()
                .is_some_and(|reopened| self.policy.is_kept_by(&reopened))
        {
            return Err(OPENS_DIFFERENTLY.into());
        }
        Ok(())
    }

    fn validate_execution(
        &self,
        scope: &LaunchAccountScope,
        environment: &BTreeMap<String, String>,
    ) -> Result<(), String> {
        if self.launch.account != scope.queue_fingerprint() {
            return Err("The original Codex account home changed".into());
        }
        if self.launch.environment != environment_fingerprint(environment)
            && self.launch.environment != legacy_environment_fingerprint(environment)
        {
            return Err("The original Codex launch settings cannot be restored".into());
        }
        Ok(())
    }
}

fn environment_fingerprint(environment: &BTreeMap<String, String>) -> [u8; 32] {
    fingerprint_excluding(environment, crate::instance::is_session_runtime_variable)
}

/// Fingerprint format used by v0.2.25–v0.2.26 before `DBUS_SESSION_BUS_ADDRESS`
/// and `SSH_AGENT_PID` were excluded alongside `GRAPHICAL_SESSION_VARIABLES`.
fn legacy_environment_fingerprint(environment: &BTreeMap<String, String>) -> [u8; 32] {
    fingerprint_excluding(environment, |name| {
        crate::instance::GRAPHICAL_SESSION_VARIABLES.contains(&name)
    })
}

fn fingerprint_excluding(
    environment: &BTreeMap<String, String>,
    skip_session: impl Fn(&str) -> bool,
) -> [u8; 32] {
    // These keys have the same normalized value in both environments in
    // account::same_execution_settings. Only the remaining entries vary.
    let pinned: BTreeSet<_> = crate::account::all_credential_storage()
        .map(|(name, _)| name)
        .collect();
    let mut digest = Sha256::new();
    digest.update(b"cagents:parked-codex-environment:v1");
    for (name, value) in environment {
        if skip_session(name.as_str()) || pinned.contains(name.as_str()) {
            continue;
        }
        for part in [name, value] {
            digest.update((part.len() as u64).to_be_bytes());
            digest.update(part.as_bytes());
        }
    }
    digest.finalize().into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_tracks_execution_settings_without_trusting_display_or_storage_overrides() {
        let baseline: BTreeMap<String, String> = BTreeMap::from([
            ("OPENAI_API_KEY".into(), "test credential".into()),
            ("OPENAI_BASE_URL".into(), "http://example.invalid".into()),
        ]);
        let mut changed = baseline.clone();
        for (name, _) in crate::account::all_credential_storage() {
            changed.insert(name.into(), "different storage".into());
        }
        for &name in crate::instance::GRAPHICAL_SESSION_VARIABLES {
            changed.insert(name.into(), "different login".into());
        }
        changed.insert(
            "DBUS_SESSION_BUS_ADDRESS".into(),
            "unix:path=/run/user/1000/bus-new".into(),
        );
        changed.insert("SSH_AGENT_PID".into(), "424242".into());
        assert!(crate::account::same_execution_settings(&baseline, &changed));
        assert_eq!(
            environment_fingerprint(&baseline),
            environment_fingerprint(&changed)
        );
        // A legacy proof captured in the same desktop session (hashing
        // DBUS_SESSION_BUS_ADDRESS) and a boot-daemon proof without it both
        // validate cleanly against a desktop successor.
        let scope = LaunchAccountScope {
            provider: Provider::Codex,
            canonical_home: std::path::PathBuf::from("/tmp/codex-home"),
            device: 1,
            inode: 2,
            registered_id: None,
            purge_ids: vec![],
        };
        let policy: IdleResumePolicy = serde_json::from_value(serde_json::json!({
            "approval": "on-request",
            "sandbox": {"type": "workspaceWrite"},
            "service_tier": null
        }))
        .unwrap();
        let boot_proof = CodexParkedLaunch::capture(&scope, &baseline).park(
            "t".into(),
            None,
            None,
            policy.clone(),
        );
        assert!(boot_proof.validate_execution(&scope, &changed).is_ok());
        let legacy_desktop = CodexParkedProof {
            launch: CodexParkedLaunch {
                account: scope.queue_fingerprint(),
                environment: legacy_environment_fingerprint(&changed),
            },
            thread: "t".into(),
            model: None,
            reasoning: None,
            policy,
        };
        assert!(legacy_desktop.validate_execution(&scope, &changed).is_ok());
        changed.insert("OPENAI_API_KEY".into(), "different credential".into());
        assert!(!crate::account::same_execution_settings(
            &baseline, &changed
        ));
        assert_ne!(
            environment_fingerprint(&baseline),
            environment_fingerprint(&changed)
        );
        assert!(boot_proof.validate_execution(&scope, &changed).is_err());
        assert!(legacy_desktop.validate_execution(&scope, &changed).is_err());
        changed.remove("OPENAI_API_KEY");
        assert_ne!(
            environment_fingerprint(&baseline),
            environment_fingerprint(&changed)
        );
    }
}
