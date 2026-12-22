//! Records Claude Code's workspace trust for a Claude launch into a
//! registered project, in the configuration that launch reads; see
//! [`crate::account::home::trust`]. A launch never fails over trust: Claude
//! then behaves as it would have without it, and the next launch retries.

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    path::Path,
};

use crate::account::home::trust;

use super::SharedHost;

pub(super) fn record(
    host: &SharedHost,
    cwd: &Path,
    environment: &BTreeMap<String, String>,
    unset: &BTreeSet<String>,
    inherit: bool,
) {
    let effective = |name: &str| {
        if unset.contains(name) {
            None
        } else {
            environment
                .get(name)
                .map(OsString::from)
                .or_else(|| inherit.then(|| std::env::var_os(name)).flatten())
        }
    };
    let Some(configuration) = trust::configuration(cwd, effective) else {
        return;
    };
    if !may_write(&configuration) {
        return;
    }
    let projects = match super::agent_execution::registry(host).and_then(|registry| {
        registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .projects()
    }) {
        Ok(projects) => projects,
        Err(error) => {
            tracing::warn!(%error, "Cannot read registered projects to record Claude Code trust");
            return;
        }
    };
    let Some(directory) = trust::trusted_directory(cwd, &projects) else {
        return;
    };
    if effective("HOME")
        .and_then(|home| std::fs::canonicalize(cwd.join(home)).ok())
        .is_some_and(|home| home == directory)
    {
        return;
    }
    if let Err(error) = trust::record(&configuration, &directory) {
        tracing::warn!(
            kind = ?error.kind(),
            "Cannot record Claude Code trust for a registered project"
        );
    }
}

/// Unit tests launch with whatever environment their fixture carries, so
/// they write only configurations inside the temporary directory, never the
/// developer's own.
#[cfg(not(test))]
fn may_write(_: &Path) -> bool {
    true
}

#[cfg(test)]
fn may_write(configuration: &Path) -> bool {
    let canonical = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    let configuration = configuration.parent().map(canonical);
    [std::env::temp_dir(), "/var/tmp".into()]
        .iter()
        .any(|root| {
            configuration
                .as_ref()
                .is_some_and(|directory| directory.starts_with(canonical(root)))
        })
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::PermissionsExt, path::PathBuf, sync::Arc};

    use super::*;
    use crate::{
        host::state::{HostLock, HostState},
        model::{BootId, HostIncarnation, HostSessionId, HostSessionProof, ProjectKind},
        terminal_ipc::ClientRequest,
    };

    const CONFIGURATION: &str = "{\n  \"numStartups\": 3\n}\n";

    struct Fixture {
        _directory: tempfile::TempDir,
        host: SharedHost,
        primary: PathBuf,
        worktree: PathBuf,
        account: PathBuf,
        claude: PathBuf,
    }

    impl Fixture {
        /// A registered repository with a linked worktree, an account home
        /// Claude has already written its configuration into, and a Claude
        /// program that exits at once.
        fn new(kind: Option<ProjectKind>) -> Self {
            let directory = crate::fixture_tempdir().unwrap();
            let root = directory.path();
            let primary = root.join("repository");
            fs::create_dir_all(&primary).unwrap();
            git(&["init", "--quiet"], &primary);
            git(
                &[
                    "-c",
                    "user.name=fixture",
                    "-c",
                    "user.email=fixture@example.invalid",
                    "commit",
                    "--quiet",
                    "--allow-empty",
                    "--message=fixture",
                ],
                &primary,
            );
            git(
                &[
                    "worktree",
                    "add",
                    "--quiet",
                    "--detach",
                    ".worktrees/feature",
                ],
                &primary,
            );
            let account = root.join("account");
            fs::create_dir_all(&account).unwrap();
            fs::write(account.join(".claude.json"), CONFIGURATION).unwrap();
            fs::set_permissions(
                account.join(".claude.json"),
                fs::Permissions::from_mode(0o600),
            )
            .unwrap();
            let claude = root.join("bin/claude");
            fs::create_dir_all(claude.parent().unwrap()).unwrap();
            fs::write(&claude, "#!/bin/sh\nexit 0\n").unwrap();
            fs::set_permissions(&claude, fs::Permissions::from_mode(0o700)).unwrap();

            let host: SharedHost = Arc::new(HostLock::new(HostState::new(HostSessionProof {
                host_session_id: HostSessionId::new("claude-trust"),
                boot_id: BootId::new("boot"),
                host_incarnation: HostIncarnation::new("incarnation"),
            })));
            let registry =
                super::super::model::Registry::at(&root.join("registry.sqlite3")).unwrap();
            host.services()
                .set_execution_registry(Some(Arc::new(std::sync::Mutex::new(registry))));
            if let Some(kind) = kind {
                let repository = match kind {
                    ProjectKind::Git => primary.join(".git"),
                    ProjectKind::Folder => primary.clone(),
                };
                super::super::agent_execution::registry(&host)
                    .unwrap()
                    .lock()
                    .unwrap()
                    .apply(&crate::workspace_model::ModelEdit::OpenProject {
                        repository,
                        name: "Fixture".into(),
                        kind,
                    })
                    .unwrap();
            }
            Self {
                worktree: primary.join(".worktrees/feature"),
                _directory: directory,
                host,
                primary,
                account,
                claude,
            }
        }

        fn environment(&self) -> BTreeMap<String, String> {
            BTreeMap::from([
                (
                    "CLAUDE_CONFIG_DIR".to_owned(),
                    self.account.to_str().unwrap().to_owned(),
                ),
                ("PATH".to_owned(), "/usr/bin:/bin".to_owned()),
            ])
        }

        fn recipe(&self) -> crate::model::LaunchRecipe {
            crate::model::LaunchRecipe {
                program: self.claude.to_str().unwrap().to_owned(),
                arguments: Vec::new(),
                working_directory: self.worktree.clone(),
                environment: self.environment(),
                unset_environment: Default::default(),
            }
        }

        fn configuration(&self) -> String {
            fs::read_to_string(self.account.join(".claude.json")).unwrap()
        }

        fn trusted(&self) -> String {
            format!(
                "{{\n  \"numStartups\": 3,\n  \"projects\": {{\n    {}: {{\n      \"hasTrustDialogAccepted\": true\n    }}\n  }}\n}}\n",
                serde_json::to_string(self.primary.to_str().unwrap()).unwrap()
            )
        }
    }

    fn git(arguments: &[&str], directory: &Path) {
        let status = std::process::Command::new("git")
            .args(arguments)
            .current_dir(directory)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "git {arguments:?}");
    }

    #[test]
    fn a_claude_chat_in_a_registered_repository_trusts_it_for_its_account() {
        let fixture = Fixture::new(Some(ProjectKind::Git));
        let session = crate::chat::Session {
            id: crate::model::TerminalId::new(),
            launch: crate::chat::Launch {
                provider: crate::agent::Provider::Claude,
                session_id: None,
                recipe: fixture.recipe(),
                draft_model: None,
            },
            proof: None,
            terminal: None,
            owned_codex_listener: None,
            native_continuity: Default::default(),
        };

        let _ = super::super::client::process_request(
            &fixture.host,
            1,
            ClientRequest::ChatStart {
                session,
                source: None,
                terminate_source: false,
                execution_environment: Default::default(),
            },
        );

        assert_eq!(fixture.configuration(), fixture.trusted());
    }

    #[test]
    fn a_claude_terminal_in_a_registered_repository_trusts_it_for_its_account() {
        let fixture = Fixture::new(Some(ProjectKind::Git));
        let recipe = fixture.recipe();
        let terminal = crate::model::TerminalSession {
            id: crate::model::TerminalId::new(),
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            continuity: crate::model::TerminalContinuity::RelaunchAvailable {
                recipe: recipe.clone(),
                last_exit: None,
            },
            launch: recipe,
            transcript_path: None,
            resume_hint: None,
        };

        let _ = super::super::client::process_request(
            &fixture.host,
            1,
            ClientRequest::Spawn {
                session: terminal,
                options: Default::default(),
            },
        );

        assert_eq!(fixture.configuration(), fixture.trusted());
    }

    #[test]
    fn another_providers_chat_leaves_claudes_configuration_alone() {
        let fixture = Fixture::new(Some(ProjectKind::Git));
        let mut recipe = fixture.recipe();
        let codex = fixture.claude.with_file_name("codex");
        fs::rename(&fixture.claude, &codex).unwrap();
        recipe.program = codex.to_str().unwrap().to_owned();
        let session = crate::chat::Session {
            id: crate::model::TerminalId::new(),
            launch: crate::chat::Launch {
                provider: crate::agent::Provider::Codex,
                session_id: None,
                recipe,
                draft_model: None,
            },
            proof: None,
            terminal: None,
            owned_codex_listener: None,
            native_continuity: Default::default(),
        };

        let _ = super::super::client::process_request(
            &fixture.host,
            1,
            ClientRequest::ChatStart {
                session,
                source: None,
                terminate_source: false,
                execution_environment: Default::default(),
            },
        );

        assert_eq!(fixture.configuration(), CONFIGURATION);
    }

    #[test]
    fn a_terminal_running_another_program_leaves_claudes_configuration_alone() {
        let fixture = Fixture::new(Some(ProjectKind::Git));
        let mut recipe = fixture.recipe();
        let shell = fixture.claude.with_file_name("shell");
        fs::rename(&fixture.claude, &shell).unwrap();
        recipe.program = shell.to_str().unwrap().to_owned();
        let terminal = crate::model::TerminalSession {
            id: crate::model::TerminalId::new(),
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            continuity: crate::model::TerminalContinuity::RelaunchAvailable {
                recipe: recipe.clone(),
                last_exit: None,
            },
            launch: recipe,
            transcript_path: None,
            resume_hint: None,
        };

        let _ = super::super::client::process_request(
            &fixture.host,
            1,
            ClientRequest::Spawn {
                session: terminal,
                options: Default::default(),
            },
        );

        assert_eq!(fixture.configuration(), CONFIGURATION);
    }

    #[test]
    fn a_launch_outside_every_registered_project_leaves_the_configuration_alone() {
        let fixture = Fixture::new(None);

        record(
            &fixture.host,
            &fixture.worktree,
            &fixture.environment(),
            &BTreeSet::new(),
            false,
        );

        assert_eq!(fixture.configuration(), CONFIGURATION);
    }

    #[test]
    fn a_registered_home_folder_is_never_recorded() {
        let fixture = Fixture::new(Some(ProjectKind::Folder));
        let mut environment = fixture.environment();
        environment.remove("CLAUDE_CONFIG_DIR");
        environment.insert(
            "HOME".to_owned(),
            fixture.primary.to_str().unwrap().to_owned(),
        );
        fs::copy(
            fixture.account.join(".claude.json"),
            fixture.primary.join(".claude.json"),
        )
        .unwrap();

        record(
            &fixture.host,
            &fixture.primary,
            &environment,
            &BTreeSet::new(),
            false,
        );

        assert_eq!(
            fs::read_to_string(fixture.primary.join(".claude.json")).unwrap(),
            CONFIGURATION
        );
    }
}
