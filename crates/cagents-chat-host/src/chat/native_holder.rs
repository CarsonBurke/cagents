//! Durable ownership of a native provider server, independent of the daemon's
//! protocol actor. The holder never submits a prompt or answers an approval.

mod cleanup;
mod exit;
mod parked_codex;
mod transport;
#[cfg(feature = "test-support")]
pub use cleanup::fixture_initialize_close_receipts;
#[cfg(target_os = "macos")]
pub use cleanup::inspect_closed_source;
#[cfg(any(test, feature = "test-support"))]
pub use cleanup::publish_closed_source;
pub use cleanup::{
    Detached, closed_pair_holder, closed_source, closed_source_for_owner, closed_source_for_stop,
    confirm_pair_closed, export_close_receipts_for_downgrade, maintain_close_receipts,
    parked_codex_source, retire_abandoned, supersede_parked_codex_source,
};
pub(super) use exit::ProviderExit;
pub use exit::{exit_report, exit_status_report};
pub(super) use parked_codex::CodexParkedLaunch;
pub use parked_codex::CodexParkedProof;
pub use transport::{
    Holder, adopt, adopt_for_close, inspect, inspect_sources, inspect_sources_until, spawn,
};

use crate::{
    agent::Provider,
    model::{BootId, HostSessionProof},
    project_trust::{CodexTrust, KeptLimits},
};
use serde::{Deserialize, Serialize};

#[cfg(target_os = "linux")]
pub enum NativeExit {
    /// Nothing eligible for this observer, including owners without a known peer.
    Unobservable,
    /// Recheck the whole ownership proof when this exact live process exits.
    Waiting(crate::daemon::PinnedProcess),
    /// The provider's server ended. This holder of it has not, and stays until
    /// it is released.
    HolderLeft(crate::daemon::PinnedProcess),
    /// Cleanup is unproved and has no process descriptor to watch yet.
    Pending,
    /// The exact owner and its process groups have stopped executing.
    Exited,
}

/// What its project held a conversation to when its server started. The server
/// goes on without the daemon, and the next one that takes the conversation up
/// holds it to the same.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProjectLimits {
    /// What started the server didn't say.
    #[default]
    Unrecorded,
    /// To nothing, in a project that is trusted or left to the provider's own
    /// record.
    Nothing,
    Kept(Box<KeptLimits>),
}

impl ProjectLimits {
    pub fn of(trust: Option<&CodexTrust>) -> Self {
        match trust {
            Some(trust) if !trust.trusts() => Self::Kept(Box::new(KeptLimits::of(trust))),
            _ => Self::Nothing,
        }
    }
}

/// Kept only in the holder's memory. Discovery files contain process identity,
/// never the launch recipe or its environment.
#[derive(Clone, Serialize, Deserialize)]
pub struct Recovery {
    pub source: super::Session,
    pub execution_console: Option<crate::model::LaunchRecipe>,
    #[serde(default)]
    pub paired_holder: Option<crate::terminal::holder::Record>,
    pub previous_sources: Vec<super::Session>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    archive_head: Option<String>,
    #[serde(skip)]
    archive_enabled: bool,
    pub confirmed_thread: Option<String>,
    pub server_version: Option<String>,
    pub server_identity: Option<super::protocol::ServerIdentity>,
    pub server_process: Option<crate::daemon::holder_registry::Process>,
    pub execution_environment: crate::terminal_ipc::ChatExecutionEnvironment,
    #[serde(default)]
    pub project_limits: ProjectLimits,
}

impl Recovery {
    pub fn recognizes(&self, source: &super::Session) -> bool {
        issued_source_matches(&self.source, source)
            || self
                .previous_sources
                .iter()
                .any(|issued| issued_source_matches(issued, source))
            || self.archive_head.as_deref().is_some_and(|head| {
                let mut recognized = false;
                let result = crate::upgrade::handoff::Store::visit_native_sources(head, |issued| {
                    recognized = issued_source_matches(&issued, source);
                    !recognized
                });
                result.is_ok() && recognized
            })
    }

    fn select_sources(
        &self,
        sources: Option<&[super::Session]>,
        reference_supported: bool,
    ) -> Result<Self, String> {
        if sources.is_none() && reference_supported {
            return Ok(self.clone());
        }
        let matches = |issued: &super::Session| {
            sources.is_none_or(|sources| {
                sources
                    .iter()
                    .any(|source| issued_source_matches(issued, source))
            })
        };
        let mut previous_sources = Vec::new();
        if !sources.is_some_and(<[super::Session]>::is_empty)
            && let Some(head) = &self.archive_head
        {
            crate::upgrade::handoff::Store::visit_native_sources(head, |issued| {
                if matches(&issued) && !previous_sources.contains(&issued) {
                    previous_sources.push(issued);
                }
                sources.is_none_or(|sources| {
                    sources
                        .iter()
                        .any(|source| source != &self.source && !previous_sources.contains(source))
                })
            })?;
            previous_sources.reverse();
        }
        previous_sources.extend(
            self.previous_sources
                .iter()
                .filter(|issued| matches(issued))
                .cloned(),
        );
        Ok(Self {
            source: self.source.clone(),
            execution_console: self.execution_console.clone(),
            paired_holder: self.paired_holder.clone(),
            previous_sources,
            archive_head: None,
            archive_enabled: false,
            confirmed_thread: self.confirmed_thread.clone(),
            server_version: self.server_version.clone(),
            server_identity: self.server_identity.clone(),
            server_process: self.server_process.clone(),
            execution_environment: self.execution_environment.clone(),
            project_limits: self.project_limits.clone(),
        })
    }

    fn import_history(mut self) -> Result<Self, String> {
        if self.archive_head.is_some() {
            self = self.select_sources(None, false)?;
        }
        Ok(self)
    }

    fn validate(&self, boot: &BootId) -> Result<(), String> {
        self.validate_pair_role(boot, crate::instance::APPLICATION_ID, false)
    }

    /// An adopted holder keeps its original role/Record. Its paired terminal
    /// must belong to that role or the authenticated production successor.
    fn validate_original_role(&self, boot: &BootId, application: &str) -> Result<(), String> {
        self.validate_pair_role(boot, application, true)
    }

    fn validate_pair_role(
        &self,
        boot: &BootId,
        application: &str,
        adopted: bool,
    ) -> Result<(), String> {
        if self.paired_holder.as_ref().is_some_and(|record| {
            self.source
                .terminal
                .as_ref()
                .is_none_or(|terminal| terminal.id != record.terminal)
                || record.kind != crate::daemon::holder_registry::Kind::Terminal
                || (record.application != application
                    && !(adopted
                        && crate::daemon::holder_registry::production_role_pair(
                            &record.application,
                            application,
                        )))
                || &record.boot != boot
        }) {
            return Err("Native holder has inconsistent terminal holder identity".into());
        }
        let valid = |source: &super::Session| {
            source.id == self.source.id
                && source.launch.provider == Provider::Codex
                && source.owns_codex_listener()
                && source
                    .proof
                    .as_ref()
                    .is_some_and(|proof| proof.is_complete() && &proof.boot_id == boot)
        };
        if self.execution_console.as_ref().is_some_and(|recipe| {
            self.source.terminal.as_ref().is_none_or(|terminal| {
                terminal.id != self.source.id
                    || &terminal.launch != recipe
                    || terminal.owned_codex_listener.is_some()
            })
        }) {
            return Err("Native console has inconsistent private pairing evidence".into());
        }
        if !valid(&self.source) || self.previous_sources.iter().any(|source| !valid(source)) {
            return Err("Native holder has inconsistent ownership evidence".into());
        }
        if self.confirmed_thread.as_ref().is_some_and(|id| {
            id.is_empty() || id.len() > 1024 || Some(id) != self.source.launch.session_id.as_ref()
        }) || self
            .server_version
            .as_ref()
            .is_some_and(|version| !super::NativeContinuity::names_a_release(version))
        {
            return Err("Native holder has invalid provider confirmation".into());
        }
        let continuity_matches = match (
            &self.confirmed_thread,
            &self.server_version,
            &self.source.native_continuity,
        ) {
            (None, None, super::NativeContinuity::ReconnectOnly) => true,
            (Some(_), Some(expected), super::NativeContinuity::Durable { provider_version }) => {
                expected == provider_version
            }
            _ => false,
        };
        if !continuity_matches {
            return Err("Native continuity capability lacks its provider confirmation".into());
        }
        if self.is_durable() != (self.server_identity.is_some() && self.server_process.is_some()) {
            return Err("Native continuity lacks the exact server and account identity".into());
        }
        Ok(())
    }

    fn is_durable(&self) -> bool {
        self.confirmed_thread.is_some() && self.server_version.is_some()
    }

    fn confirm(
        &mut self,
        thread: String,
        identity: super::protocol::ServerIdentity,
        process: crate::daemon::holder_registry::Process,
    ) -> Result<(), String> {
        let version = codex_version(&identity.user_agent)
            .ok_or("This server doesn't say which version of Codex it is")?;
        if !identity.canonical_home.is_absolute()
            || identity.reported_home.is_empty()
            || identity.reported_home.len() > 4096
            || self
                .server_identity
                .as_ref()
                .is_some_and(|old| old != &identity)
            || self
                .server_process
                .as_ref()
                .is_some_and(|old| old != &process)
        {
            return Err("A durable native holder cannot change server or account identity".into());
        }
        if thread.is_empty() || thread.len() > 1024 {
            return Err("Invalid provider-confirmed thread identity".into());
        }
        if self
            .confirmed_thread
            .as_ref()
            .is_some_and(|previous| previous != &thread)
        {
            return Err("A durable native holder cannot change conversations".into());
        }
        let mut source = self.source.clone();
        source.launch.session_id = Some(thread.clone());
        source.native_continuity = super::NativeContinuity::Durable {
            provider_version: version.into(),
        };
        super::protocol::align_resume_identity(&mut source.launch)?;
        if source != self.source {
            self.remember_source()?;
            self.source = source;
        }
        self.confirmed_thread = Some(thread);
        self.server_version = Some(version.into());
        self.server_identity = Some(identity);
        self.server_process = Some(process);
        Ok(())
    }

    fn remember_source(&mut self) -> Result<(), String> {
        if self.archive_enabled {
            let store = crate::upgrade::handoff::Store::discover()?;
            let head = store.append_native_source(self.archive_head.clone(), &self.source)?;
            self.archive_head = Some(head);
        } else if !self.previous_sources.contains(&self.source) {
            self.previous_sources.push(self.source.clone());
        }
        Ok(())
    }

    #[cfg(test)]
    fn update_source(
        &mut self,
        source: super::Session,
        execution_console: Option<crate::model::LaunchRecipe>,
        paired_holder: Option<crate::terminal::holder::Record>,
    ) -> Result<(), String> {
        self.update_source_for_role(
            source,
            execution_console,
            paired_holder,
            crate::instance::APPLICATION_ID,
        )
    }

    fn update_source_for_role(
        &mut self,
        source: super::Session,
        execution_console: Option<crate::model::LaunchRecipe>,
        paired_holder: Option<crate::terminal::holder::Record>,
        owner_application: &str,
    ) -> Result<(), String> {
        if source.terminal.is_some() != paired_holder.is_some()
            || paired_holder.as_ref().is_some_and(|record| {
                record.terminal != source.id
                    || record.kind != crate::daemon::holder_registry::Kind::Terminal
                    || (record.application != crate::instance::APPLICATION_ID
                        && record.application != owner_application
                        && self.paired_holder.as_ref() != Some(record))
                    || source
                        .proof
                        .as_ref()
                        .is_none_or(|proof| proof.boot_id != record.boot)
                    || self.paired_holder.as_ref().is_some_and(|old| old != record)
            })
        {
            return Err("Paired view does not retain the exact original terminal holder".into());
        }
        let mut expected = self.source.clone();
        expected.terminal = source.terminal.clone();
        if (execution_console.is_some() && source.terminal.is_none())
            || source != expected
            || source.terminal.as_ref().is_some_and(|terminal| {
                terminal.id != source.id
                    || terminal.continuity.live_proof().as_ref() != source.proof.as_ref()
                    || match &execution_console {
                        Some(recipe) => {
                            &terminal.launch != recipe || terminal.owned_codex_listener.is_some()
                        }
                        None => terminal.owned_codex_listener != source.owned_codex_listener,
                    }
            })
        {
            return Err("Paired view update changed native conversation ownership".into());
        }
        if self.source != source {
            self.remember_source()?;
            self.source = source;
        }
        self.execution_console = execution_console;
        self.paired_holder = paired_holder;
        Ok(())
    }

    fn adopt(&mut self, source: &super::Session, proof: HostSessionProof) -> Result<(), String> {
        if !self.is_durable() || !self.recognizes(source) {
            return Err("Native holder does not recognize the exact source descriptor".into());
        }
        if !proof.is_complete()
            || self
                .source
                .proof
                .as_ref()
                .is_none_or(|old| old.boot_id != proof.boot_id)
        {
            return Err("Native holder cannot cross a boot boundary".into());
        }
        if self.source.proof.as_ref() != Some(&proof) {
            self.remember_source()?;
            self.source.proof = Some(proof);
        }
        Ok(())
    }
}

fn issued_source_matches(issued: &super::Session, source: &super::Session) -> bool {
    // Most historical aliases differ only in daemon proof. Check that before
    // comparing the (possibly large) launch and paired terminal recipes.
    issued.id == source.id && issued.proof == source.proof && issued == source
}

/// Codex's initialize response includes its own version in a user agent whose
/// prefix is the client name supplied by this application. Use that response
/// from the actual owned server, rather than a separate executable probe that
/// could race an installation update. Of a prerelease or a build of one, this
/// is the release it belongs to.
///
/// A server that says it outlives its daemon, whatever its version is. Never
/// compare it with versions this build knows: the holder may be one a later
/// release left behind, with a Codex that is newer than this build. Every
/// version tried so far goes on with its turn, see
/// `crates/cagents-host/tests/codex_continuity_qualification.rs`.
pub(crate) fn codex_version(user_agent: &str) -> Option<&str> {
    let version = user_agent
        .strip_prefix("cagents/")?
        .split_whitespace()
        .next()?;
    let release = version
        .split_once(['-', '+'])
        .map_or(version, |(release, _)| release);
    super::NativeContinuity::names_a_release(release).then_some(release)
}

#[cfg(test)]
pub(in crate::chat) use tests::recovery as fixture_recovery;

#[cfg(test)]
mod tests {
    use super::*;

    pub(in crate::chat) fn recovery() -> Recovery {
        let id = crate::model::TerminalId::new();
        let proof = HostSessionProof {
            host_session_id: crate::model::HostSessionId::new("fixture-host"),
            boot_id: BootId::new("fixture-boot"),
            host_incarnation: crate::model::HostIncarnation::new("fixture-incarnation"),
        };
        let socket = std::path::PathBuf::from(format!("/var/tmp/cagents-codex-{id}/control.sock"));
        Recovery {
            source: super::super::Session {
                id,
                launch: super::super::Launch {
                    provider: Provider::Codex,
                    recipe: crate::model::LaunchRecipe {
                        program: "codex".into(),
                        arguments: vec!["--remote".into(), format!("unix://{}", socket.display())],
                        working_directory: "/var/tmp".into(),
                        environment: Default::default(),
                        unset_environment: Default::default(),
                    },
                    session_id: None,
                    draft_model: None,
                },
                proof: Some(proof.clone()),
                terminal: None,
                native_continuity: Default::default(),
                owned_codex_listener: Some(super::super::OwnedCodexListener {
                    socket,
                    allocator: proof,
                }),
            },
            execution_console: None,
            paired_holder: None,
            previous_sources: Vec::new(),
            archive_head: None,
            archive_enabled: false,
            confirmed_thread: None,
            server_version: None,
            server_identity: None,
            server_process: None,
            execution_environment: Default::default(),
            project_limits: Default::default(),
        }
    }

    pub(super) fn server_identity() -> super::super::protocol::ServerIdentity {
        super::super::protocol::ServerIdentity {
            user_agent: "cagents/0.157.1 (Linux)".into(),
            canonical_home: "/var/tmp/confirmed-codex-home".into(),
            reported_home: "/var/tmp/confirmed-codex-home".into(),
        }
    }

    #[test]
    fn archived_native_adoption_keeps_unsaved_aliases_outside_the_transfer() {
        const FIXTURE: &str = "CAGENTS_NATIVE_HISTORY_TEST";
        if std::env::var_os(FIXTURE).is_none() {
            let directory = crate::test_fixture::tempdir().unwrap();
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "chat::native_holder::tests::archived_native_adoption_keeps_unsaved_aliases_outside_the_transfer"])
                .env("XDG_DATA_HOME", directory.path())
                .env("HOME", directory.path())
                .env(FIXTURE, directory.path())
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }

        {
            let mut oversized = recovery();
            oversized.archive_enabled = true;
            oversized
                .source
                .launch
                .recipe
                .environment
                .insert("FIXTURE_LARGE".into(), "x".repeat(8 * 1024 * 1024));
            let original = oversized.source.clone();
            let error = oversized
                .confirm(
                    "exact-thread".into(),
                    server_identity(),
                    crate::daemon::holder_registry::Process { pid: 42, start: 1 },
                )
                .unwrap_err();
            assert_eq!(error, "One upgrade lineage page exceeds its byte limit");
            assert!(
                oversized.source == original,
                "the rejected page must leave the native source untouched"
            );
            assert!(oversized.archive_head.is_none());
            assert!(oversized.previous_sources.is_empty());
            assert!(!oversized.is_durable());
        }

        let mut recovery = recovery();
        recovery.archive_enabled = true;
        recovery
            .source
            .launch
            .recipe
            .environment
            .insert("FIXTURE".into(), "x".repeat(512 * 1024));
        let oldest = recovery.source.clone();
        recovery
            .confirm(
                uuid::Uuid::new_v4().to_string(),
                server_identity(),
                crate::daemon::holder_registry::Process { pid: 42, start: 1 },
            )
            .unwrap();
        for generation in 0..10 {
            let current = recovery.source.clone();
            let mut proof = current.proof.clone().unwrap();
            proof.host_incarnation =
                crate::model::HostIncarnation::new(format!("generation-{generation}"));
            recovery.adopt(&current, proof).unwrap();
            let compact = recovery.select_sources(None, true).unwrap();
            assert!(compact.previous_sources.is_empty());
            assert!(serde_json::to_vec(&compact).unwrap().len() < 600 * 1024);
        }
        let projected = recovery
            .select_sources(Some(std::slice::from_ref(&oldest)), true)
            .unwrap();
        assert_eq!(projected.previous_sources, vec![oldest.clone()]);
        assert!(projected.archive_head.is_none());
        let imported = recovery
            .select_sources(None, true)
            .unwrap()
            .import_history()
            .unwrap();
        assert!(imported.previous_sources.contains(&oldest));
        assert!(serde_json::to_vec(&imported).unwrap().len() > 4 * 1024 * 1024);
        let mut forged = oldest;
        forged.launch.recipe.arguments.push("--forged".into());
        assert!(!recovery.recognizes(&forged));
    }

    #[test]
    fn confirmation_and_adoption_keep_exact_conversation_and_allocator_lineage() {
        let mut recovery = recovery();
        let original = recovery.source.clone();
        let mut successor = original.proof.clone().unwrap();
        successor.host_incarnation = crate::model::HostIncarnation::new("successor");
        assert!(recovery.adopt(&original, successor.clone()).is_err());
        let thread = uuid::Uuid::new_v4().to_string();
        recovery
            .confirm(
                thread.clone(),
                server_identity(),
                crate::daemon::holder_registry::Process { pid: 42, start: 1 },
            )
            .unwrap();
        assert!(recovery.is_durable());
        assert_eq!(recovery.confirmed_thread.as_ref(), Some(&thread));
        assert!(recovery.previous_sources.contains(&original));
        recovery.adopt(&original, successor.clone()).unwrap();
        assert_eq!(recovery.source.proof.as_ref(), Some(&successor));
        assert_eq!(
            recovery.source.owned_codex_listener,
            original.owned_codex_listener
        );
        recovery.validate(&successor.boot_id).unwrap();
        let mut forged = original.clone();
        forged
            .launch
            .recipe
            .environment
            .insert("FORGED".into(), "value".into());
        assert!(recovery.adopt(&forged, successor.clone()).is_err());
        assert!(
            recovery
                .confirm(
                    uuid::Uuid::new_v4().to_string(),
                    server_identity(),
                    crate::daemon::holder_registry::Process { pid: 42, start: 1 }
                )
                .is_err()
        );
        successor.boot_id = BootId::new("another-boot");
        assert!(recovery.adopt(&original, successor).is_err());
        assert_eq!(recovery.confirmed_thread.as_ref(), Some(&thread));
    }

    #[test]
    fn every_codex_that_names_its_version_outlives_the_daemon() {
        for (user_agent, version) in [
            (
                "cagents/0.157.1 (Linux; x86_64) terminal (cagents; 0.1.3)",
                Some("0.157.1"),
            ),
            ("cagents/0.153.0 (Linux)", Some("0.153.0")),
            ("cagents/1.0.0 (Linux)", Some("1.0.0")),
            ("cagents/0.180.0-alpha.3 (Linux)", Some("0.180.0")),
            ("cagents/0.180.0+build.7 (Linux)", Some("0.180.0")),
            ("another-client/0.157.1 (Linux)", None),
            ("cagents/ (Linux)", None),
            ("cagents/latest (Linux)", None),
            ("cagents/-alpha.3 (Linux)", None),
            ("cagents/0.157.1\u{202e} (Linux)", None),
            ("cagents/", None),
            ("", None),
        ] {
            assert_eq!(codex_version(user_agent), version, "{user_agent}");

            let mut held = recovery();
            let boot = held.source.proof.as_ref().unwrap().boot_id.clone();
            let mut identity = server_identity();
            identity.user_agent = user_agent.into();
            let confirmed = held.confirm(
                uuid::Uuid::new_v4().to_string(),
                identity,
                crate::daemon::holder_registry::Process { pid: 42, start: 1 },
            );
            assert_eq!(confirmed.is_ok(), version.is_some(), "{user_agent}");
            assert_eq!(held.is_durable(), version.is_some(), "{user_agent}");
            assert_eq!(held.server_version.as_deref(), version, "{user_agent}");
            held.validate(&boot).unwrap();
            // Whoever else reads the chat has to agree.
            assert!(held.source.has_valid_native_continuity(), "{user_agent}");
        }
    }

    #[test]
    fn a_server_is_known_whichever_version_of_cagents_asks() {
        let said = |user_agent: &str| super::super::protocol::ServerIdentity {
            user_agent: user_agent.into(),
            ..server_identity()
        };
        let held = said("cagents/0.179.0 (Linux 6.1; x86_64) unknown (cagents; 0.2.21)");
        for same in [
            "cagents/0.179.0 (Linux 6.1; x86_64) unknown (cagents; 0.2.22)",
            "cagents/0.179.0 (Linux 6.2; x86_64) unknown (cagents; 0.2.21)",
            "cagents/0.179.0",
        ] {
            assert!(said(same).is_same_server(&held), "{same}");
        }
        for other in [
            "cagents/0.180.0 (Linux 6.1; x86_64) unknown (cagents; 0.2.21)",
            "cagents/0.179.0-alpha.1 (Linux 6.1; x86_64) unknown (cagents; 0.2.21)",
            "another/0.179.0 (Linux 6.1; x86_64) unknown (cagents; 0.2.21)",
            "",
        ] {
            assert!(!said(other).is_same_server(&held), "{other}");
        }
        assert!(!said("").is_same_server(&said("")));
        let mut elsewhere = held.clone();
        elsewhere.canonical_home = "/var/tmp/another-codex-home".into();
        assert!(!elsewhere.is_same_server(&held));
        let mut renamed = held.clone();
        renamed.reported_home = "/var/tmp/another-codex-home".into();
        assert!(!renamed.is_same_server(&held));
    }

    #[test]
    fn a_holder_whose_server_version_is_no_version_is_refused() {
        let mut held = recovery();
        let boot = held.source.proof.as_ref().unwrap().boot_id.clone();
        held.confirm(
            uuid::Uuid::new_v4().to_string(),
            server_identity(),
            crate::daemon::holder_registry::Process { pid: 42, start: 1 },
        )
        .unwrap();
        held.validate(&boot).unwrap();
        for version in [String::new(), "latest".into(), "1".repeat(65)] {
            held.server_version = Some(version.clone());
            held.source.native_continuity = super::super::NativeContinuity::Durable {
                provider_version: version.clone(),
            };
            assert!(held.validate(&boot).is_err(), "{version}");
        }
    }

    fn terminal_holder(source: &super::super::Session) -> crate::terminal::holder::Record {
        crate::terminal::holder::Record {
            version: 4,
            build: Some(crate::daemon::holder_registry::BuildIdentity::current(
                crate::daemon::holder_registry::Kind::Terminal,
            )),
            kind: crate::daemon::holder_registry::Kind::Terminal,
            application: crate::instance::APPLICATION_ID.into(),
            boot: source.proof.as_ref().unwrap().boot_id.clone(),
            terminal: source.id,
            holder: crate::terminal::holder::Process { pid: 80, start: 20 },
            root: crate::terminal::holder::Process { pid: 81, start: 21 },
        }
    }

    #[test]
    fn console_pair_requires_exact_private_evidence_and_survives_adoption() {
        let mut recovery = recovery();
        recovery
            .confirm(
                "thread-console".into(),
                server_identity(),
                crate::daemon::holder_registry::Process { pid: 42, start: 1 },
            )
            .unwrap();
        let mut paired = recovery.source.clone();
        let recipe = crate::model::LaunchRecipe {
            program: "/owned/build/cagents".into(),
            arguments: vec![
                "agent".into(),
                "console".into(),
                uuid::Uuid::new_v4().to_string(),
            ],
            working_directory: "/var/tmp".into(),
            environment: Default::default(),
            unset_environment: Default::default(),
        };
        let live = |proof: &HostSessionProof| crate::model::TerminalContinuity::Live {
            host_session_id: proof.host_session_id.clone(),
            boot_id: proof.boot_id.clone(),
            host_incarnation: proof.host_incarnation.clone(),
        };
        paired.terminal = Some(Box::new(crate::model::TerminalSession {
            id: paired.id,
            launch: recipe.clone(),
            continuity: live(paired.proof.as_ref().unwrap()),
            transcript_path: None,
            resume_hint: None,
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
        }));
        let holder = terminal_holder(&paired);
        assert!(
            recovery
                .update_source(paired.clone(), None, Some(holder.clone()))
                .is_err()
        );
        let mut wrong = recipe.clone();
        wrong.program = "/unrelated/cagents".into();
        assert!(
            recovery
                .update_source(paired.clone(), Some(wrong), Some(holder.clone()))
                .is_err()
        );
        recovery
            .update_source(paired.clone(), Some(recipe.clone()), Some(holder.clone()))
            .unwrap();
        let mut successor = paired.proof.clone().unwrap();
        successor.host_incarnation = crate::model::HostIncarnation::new("console-successor");
        recovery.adopt(&paired, successor.clone()).unwrap();
        let mut updated = recovery.source.clone();
        updated.terminal.as_mut().unwrap().continuity = live(&successor);
        recovery
            .update_source(updated, Some(recipe.clone()), Some(holder.clone()))
            .unwrap();
        assert_eq!(recovery.execution_console, Some(recipe));
        recovery.validate(&successor.boot_id).unwrap();
        assert!(recovery.previous_sources.contains(&paired));
    }

    #[test]
    fn returning_owner_keeps_the_exact_pair_from_its_previous_role() {
        // Pure private-recovery state transition, not a production executable
        // or helper authentication claim. Actual roles require real artifacts.
        let mut recovery = recovery();
        recovery
            .confirm(
                "role-return".into(),
                server_identity(),
                crate::daemon::holder_registry::Process { pid: 42, start: 1 },
            )
            .unwrap();
        let mut paired = recovery.source.clone();
        let proof = paired.proof.clone().unwrap();
        paired.terminal = Some(Box::new(crate::model::TerminalSession {
            id: paired.id,
            launch: paired.launch.recipe.clone(),
            continuity: crate::model::TerminalContinuity::Live {
                host_session_id: proof.host_session_id.clone(),
                boot_id: proof.boot_id.clone(),
                host_incarnation: proof.host_incarnation.clone(),
            },
            owned_codex_listener: paired.owned_codex_listener.clone(),
            transcript_path: None,
            resume_hint: None,
            recovery_origin: None,
            predecessor: None,
        }));
        let mut holder = terminal_holder(&paired);
        holder.application = "dev.cagents.Cagents".into();
        recovery
            .update_source_for_role(
                paired.clone(),
                None,
                Some(holder.clone()),
                "dev.cagents.Cagents",
            )
            .unwrap();
        let mut successor = proof.clone();
        successor.host_incarnation = crate::model::HostIncarnation::new("returning-original-role");
        recovery.adopt(&paired, successor.clone()).unwrap();
        let mut updated = recovery.source.clone();
        updated.terminal.as_mut().unwrap().continuity = crate::model::TerminalContinuity::Live {
            host_session_id: successor.host_session_id.clone(),
            boot_id: successor.boot_id.clone(),
            host_incarnation: successor.host_incarnation.clone(),
        };
        recovery
            .update_source_for_role(
                updated.clone(),
                None,
                Some(holder.clone()),
                "dev.cagents.Cagents.Browserless",
            )
            .unwrap();
        let mut replaced = holder.clone();
        replaced.root.start += 1;
        assert!(
            recovery
                .update_source_for_role(
                    updated.clone(),
                    None,
                    Some(replaced),
                    "dev.cagents.Cagents.Browserless"
                )
                .is_err()
        );
        let mut relabelled = holder.clone();
        relabelled.application = "dev.cagents.Cagents.Browserless".into();
        assert!(
            recovery
                .update_source_for_role(
                    updated,
                    None,
                    Some(relabelled),
                    "dev.cagents.Cagents.Browserless"
                )
                .is_err()
        );
        assert_eq!(recovery.paired_holder, Some(holder));
        assert!(recovery.previous_sources.contains(&paired));
    }

    #[test]
    fn paired_adoption_ack_preserves_both_descriptors_without_changing_conversation() {
        use crate::model::{TerminalContinuity, TerminalSession};
        let mut recovery = recovery();
        recovery
            .confirm(
                "thread-owned".into(),
                server_identity(),
                crate::daemon::holder_registry::Process { pid: 42, start: 1 },
            )
            .unwrap();
        let live = |proof: &HostSessionProof| TerminalContinuity::Live {
            host_session_id: proof.host_session_id.clone(),
            boot_id: proof.boot_id.clone(),
            host_incarnation: proof.host_incarnation.clone(),
        };
        let mut paired = recovery.source.clone();
        paired.terminal = Some(Box::new(TerminalSession {
            id: paired.id,
            launch: paired.launch.recipe.clone(),
            continuity: live(paired.proof.as_ref().unwrap()),
            resume_hint: None,
            transcript_path: None,
            owned_codex_listener: paired.owned_codex_listener.clone(),
            recovery_origin: None,
            predecessor: None,
        }));
        let holder = terminal_holder(&paired);
        assert!(
            recovery.update_source(paired.clone(), None, None).is_err(),
            "legacy descriptor cannot invent original pair provenance"
        );
        recovery
            .update_source(paired.clone(), None, Some(holder.clone()))
            .unwrap();
        let mut proof = paired.proof.clone().unwrap();
        proof.host_incarnation = crate::model::HostIncarnation::new("next-daemon");
        recovery.adopt(&paired, proof.clone()).unwrap();
        let mut successor = recovery.source.clone();
        successor.terminal.as_mut().unwrap().continuity = live(&proof);
        recovery
            .update_source(successor.clone(), None, Some(holder.clone()))
            .unwrap();
        assert!(successor.retains_native_pair_from(&paired));
        assert!(recovery.previous_sources.contains(&paired));
        assert_eq!(recovery.source, successor);
        // If the ACK was lost, either issued descriptor still proves ownership.
        recovery.adopt(&paired, proof.clone()).unwrap();
        recovery.adopt(&successor, proof.clone()).unwrap();
        let mut forged = successor.clone();
        forged.launch.session_id = Some("different-thread".into());
        assert!(
            recovery
                .update_source(forged, None, Some(holder.clone()))
                .is_err()
        );
        let mut forged = successor.clone();
        forged.terminal.as_mut().unwrap().id = crate::model::TerminalId::new();
        assert!(
            recovery
                .update_source(forged, None, Some(holder.clone()))
                .is_err()
        );
        let mut replacement = holder.clone();
        replacement.holder.start += 1;
        assert!(
            recovery
                .update_source(successor.clone(), None, Some(replacement))
                .is_err(),
            "an identical public descriptor cannot transfer pair authority to another holder"
        );
        assert_eq!(recovery.paired_holder, Some(holder.clone()));
        assert_eq!(recovery.source, successor);

        // A completed CLI may be reopened only after its exact teardown has
        // been proved by the host and the holder acknowledges an unpaired
        // source. Identical public IDs cannot silently replace pair authority.
        let mut unpaired = successor.clone();
        unpaired.terminal = None;
        recovery
            .update_source(unpaired.clone(), None, None)
            .unwrap();
        assert!(recovery.paired_holder.is_none());
        assert!(recovery.previous_sources.contains(&successor));
        let mut reopened_holder = holder;
        reopened_holder.holder.start += 1;
        reopened_holder.root.start += 1;
        recovery
            .update_source(successor.clone(), None, Some(reopened_holder.clone()))
            .unwrap();
        assert_eq!(recovery.paired_holder, Some(reopened_holder));
        assert!(recovery.previous_sources.contains(&unpaired));
        assert_eq!(recovery.source, successor);
    }
}
