//! Updates only installs enrolled into this instance's versioned storage.

mod policy;
mod release;

use std::{
    ffi::OsStr,
    io,
    path::Path,
    sync::{Arc, Weak},
    thread::{self, JoinHandle},
    time::Duration,
};

use crate::{
    account::{
        cache::Cache,
        home::Homes,
        probe,
        provider_install::{
            ProviderStatus, ProviderUpdateResult,
            claude_storage::{Candidate, Install, parse_version, storage_limit_bytes},
            read_version,
        },
        registry::Store,
    },
    agent::Provider,
    terminal_ipc::{ClientRequest, ProtocolError, ProtocolErrorCode},
};

use super::state::{HostLock, SharedHost};
use policy::Policy;
use release::Source;

const INTERVAL: Duration = Duration::from_secs(4 * 60 * 60);

#[derive(Clone, Copy)]
pub(super) enum Operation {
    Manage,
    Update,
    Scheduled,
}

impl Operation {
    fn schedules(self) -> bool {
        matches!(self, Self::Scheduled)
    }
}

type Report = (ProviderUpdateResult, Option<String>);

fn runtime() -> io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
}

pub(super) fn request(
    host: &SharedHost,
    provider: Provider,
    operation: Operation,
) -> Result<Vec<ProviderStatus>, ProtocolError> {
    let runtime = runtime().map_err(|error| {
        ProtocolError::new(ProtocolErrorCode::Internal, error.to_string(), false)
    })?;
    runtime.block_on(async {
        tokio::select! {
            status = run(host, provider, operation) => Ok(vec![status]),
            () = wait_for_close(host) => Err(ProtocolError::new(
                ProtocolErrorCode::TerminalUnavailable,
                "The daemon stopped the provider update check",
                true,
            )),
        }
    })
}

async fn wait_for_close(host: &SharedHost) {
    loop {
        if crate::daemon::termination_requested()
            || super::client::ensure_control_open(host).is_err()
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

async fn run(host: &SharedHost, provider: Provider, operation: Operation) -> ProviderStatus {
    let path = probe::refresh_search_path().await;
    let install = (provider == Provider::Claude)
        .then(Install::discover)
        .flatten();
    run_on_path(host, provider, operation, path.as_deref(), install).await
}

async fn run_on_path(
    host: &SharedHost,
    provider: Provider,
    operation: Operation,
    path: Option<&OsStr>,
    install: Option<Install>,
) -> ProviderStatus {
    let mut status = if operation.schedules() {
        // Check the PATH entry before automatic maintenance runs any provider code.
        ProviderStatus::locate_on_path(provider, path)
    } else {
        super::provider_status::inspect(provider, path).await
    };
    let Some(install) = install else {
        return finish(
            status,
            (
                ProviderUpdateResult::Skipped,
                Some("Use this installation's own update method".into()),
            ),
        );
    };
    if !matches!(operation, Operation::Manage) && !install.selected(status.executable.as_deref()) {
        return finish(
            status,
            (
                ProviderUpdateResult::Skipped,
                Some(
                    "The daemon's PATH does not select its managed Claude Code installation".into(),
                ),
            ),
        );
    }
    let _lock = match install.lock() {
        Ok(lock) => lock,
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
            return finish(
                status,
                (
                    ProviderUpdateResult::Deferred,
                    Some("A Claude Code update check is already running".into()),
                ),
            );
        }
        Err(error) => return finish(status, failure(error)),
    };
    let result = async {
        install.clean_staging().map_err(detail)?;
        update(host, &install, path, operation, &mut status).await
    }
    .await
    .unwrap_or_else(failure);
    status = finish(status, result);
    if let Err(error) = install.save(&status) {
        tracing::warn!(%error, "could not record last Claude Code update check");
    }
    status
}

async fn update(
    host: &SharedHost,
    install: &Install,
    path: Option<&OsStr>,
    operation: Operation,
    status: &mut ProviderStatus,
) -> Result<Report, String> {
    use ProviderUpdateResult::{Current, Deferred, Skipped, Updated};

    let manage = matches!(operation, Operation::Manage);
    let prior = install.active().map_err(detail)?;
    let present = match install.validate_launcher() {
        Ok(()) => true,
        Err(error) if error.kind() == io::ErrorKind::NotFound && manage => false,
        Err(error) => return Err(detail(error)),
    };
    if let Some(binary) = prior.as_ref().filter(|_| present) {
        *status = install.status(binary.clone());
        let reported = read_version(Provider::Claude, binary, path).await?;
        verify_path_version(binary, &reported)?;
        if manage {
            let detail = ensure_catalog(host, install, path, &reported).await;
            status.version = Some(reported);
            return Ok((Current, detail));
        }
        status.version = Some(reported);
    } else if !manage {
        return Err("The managed Claude Code launcher has no verified selection".into());
    }

    let policy = Policy::read()?;
    let channel = match policy.channel(operation.schedules()) {
        Ok(channel) => channel,
        Err(message) => return Ok((Skipped, Some(message.into()))),
    };
    let stage = install.stage().map_err(detail)?;
    let source = Source::discover(path)?;
    let version = source.version(channel, stage.path()).await?;
    if let Some(installed) = &status.version
        && present
    {
        match version.cmp(&parse_version(installed)?) {
            std::cmp::Ordering::Less => {
                return Ok((
                    Skipped,
                    Some(format!(
                        "The Claude Code {channel} channel selected older release {version}"
                    )),
                ));
            }
            std::cmp::Ordering::Equal => {
                let detail = ensure_catalog(host, install, path, installed).await;
                return Ok((Current, detail));
            }
            std::cmp::Ordering::Greater => {}
        }
    }
    if !policy.allows(&version) {
        return Ok((
            Skipped,
            Some(format!("Claude Code version settings exclude {version}")),
        ));
    }

    let artifact = source.artifact(&version, stage.path()).await?;
    let (executable, new_path) =
        if let Some((binary, _)) = install.retained(&version).map_err(detail)? {
            artifact.verify(&binary)?;
            (binary, false)
        } else {
            if let Some(reason) = storage_pressure(install, artifact.size)? {
                return Ok((Deferred, Some(reason)));
            }
            (
                source.download(&version, stage.path(), &artifact).await?,
                true,
            )
        };
    let reported = read_version(Provider::Claude, &executable, path).await?;
    if reported != version.to_string() {
        return Err(format!("Claude Code {version} reported version {reported}"));
    }
    // Policy and launch selection may change while downloading. The only
    // operation under the daemon's admission fence is publishing the link.
    let refreshed = probe::refresh_search_path().await;
    let path = refreshed.as_deref();
    if Policy::read()? != policy || (operation.schedules() && !automatic_enabled()) {
        return Ok((
            Deferred,
            Some("Claude Code update settings changed during the check".into()),
        ));
    }
    if !manage && !install.selected(probe::find_executable("claude", path).as_deref()) {
        return Ok((
            Deferred,
            Some("The daemon's Claude Code launcher changed during the check".into()),
        ));
    }
    if new_path && let Some(reason) = storage_pressure(install, artifact.size)? {
        return Ok((Deferred, Some(reason)));
    }
    let binary = install
        .prepare_candidate(&version, new_path.then_some(executable))
        .map_err(detail)?;
    activate(host, install, stage.path(), &binary, operation)?;

    *status = install.status(binary.path.clone());
    let detail = ensure_catalog(host, install, path, &reported).await;
    status.version = Some(reported);
    Ok((Updated, detail))
}

fn verify_path_version(binary: &Path, reported: &str) -> Result<(), String> {
    let expected = binary
        .parent()
        .and_then(Path::file_name)
        .and_then(OsStr::to_str);
    if expected != Some(reported) {
        return Err(format!(
            "The Claude Code binary reported {reported} instead of {}",
            expected.unwrap_or("its installed version")
        ));
    }
    Ok(())
}

fn activate(
    host: &SharedHost,
    install: &Install,
    stage: &Path,
    binary: &Candidate,
    operation: Operation,
) -> Result<(), String> {
    let gate = Arc::clone(&host.lock().unwrap_or_else(|p| p.into_inner()).control_gate);
    let _shared = gate.shared();
    super::client::ensure_control_open(host).map_err(|error| error.message)?;
    let request = match operation {
        Operation::Manage => ClientRequest::ProviderManage {
            provider: Provider::Claude,
        },
        Operation::Update | Operation::Scheduled => ClientRequest::ProviderUpdate {
            provider: Provider::Claude,
        },
    };
    super::recovery_admission::admit(host, &request).map_err(|error| error.message)?;
    install.activate(stage, binary).map_err(detail)
}

async fn refresh_catalog(
    host: &SharedHost,
    program: &Path,
    path: Option<&OsStr>,
    cache: &Cache,
    version: &str,
) -> Result<(), String> {
    let account = Store::installation()
        .ok_or("Accounts are unavailable")?
        .load()
        .map_err(detail)?
        .default_account(Provider::Claude, Homes::installation().as_ref());
    super::account_lifecycle::ensure_paths(host, account.resolved_home())
        .map_err(|error| error.message)?;
    probe::refresh_claude_catalog(&account, program, path, cache, version).await
}

async fn ensure_catalog(
    host: &SharedHost,
    install: &Install,
    path: Option<&OsStr>,
    version: &str,
) -> Option<String> {
    let launcher = install.launcher();
    if !install.selected(probe::find_executable("claude", path).as_deref()) {
        return Some(format!(
            "Put {} first on your PATH to use the managed Claude Code",
            launcher.parent().unwrap().display()
        ));
    }
    let result = async {
        let cache = Cache::installation().ok_or("The model catalog cache is unavailable")?;
        if cache.managed_claude_catalog_is_current(version) {
            return Ok(());
        }
        refresh_catalog(host, &launcher, path, &cache, version).await
    }
    .await;
    result
        .err()
        .map(|error| format!("Could not refresh the Claude Code model catalog: {error}"))
}

fn finish(mut status: ProviderStatus, (result, message): Report) -> ProviderStatus {
    status.last_checked_at = crate::chat::now_ms();
    status.last_result = Some(result);
    status.error = message;
    status
}

fn failure(error: impl std::fmt::Display) -> Report {
    (ProviderUpdateResult::Failed, Some(detail(error)))
}

fn detail(error: impl std::fmt::Display) -> String {
    error.to_string()
}

pub(super) async fn inspect_managed(
    detected: &ProviderStatus,
    path: Option<&OsStr>,
) -> Option<ProviderStatus> {
    let install = Install::discover().filter(|install| {
        detected.provider == Provider::Claude && install.selected(detected.executable.as_deref())
    })?;
    let binary = (|| {
        install.validate_launcher().map_err(detail)?;
        install
            .active()
            .map_err(detail)?
            .ok_or_else(|| "The managed Claude Code launcher has no selected version".to_owned())
    })();
    let mut status = match binary {
        Ok(binary) => {
            let mut status = install.status(binary.clone());
            match read_version(Provider::Claude, &binary, path).await {
                Ok(version) => {
                    status.error = verify_path_version(&binary, &version).err();
                    status.version = Some(version);
                }
                Err(error) => status.error = Some(error),
            }
            status
        }
        Err(error) => {
            let mut status = detected.clone();
            status.install_method =
                crate::account::provider_install::ProviderInstallMethod::CagentsManaged;
            status.resolved_executable = None;
            status.error = Some(error);
            status
        }
    };
    if let Err(error) = install.history(&mut status) {
        tracing::warn!(%error, "could not read the last Claude Code update check");
    }
    Some(status)
}

fn storage_pressure(install: &Install, candidate_bytes: u64) -> Result<Option<String>, String> {
    let limit = storage_limit_bytes().map_err(detail)?;
    let retained = install
        .published()
        .map_err(detail)?
        .iter()
        .fold(0_u64, |total, version| total.saturating_add(version.bytes));
    Ok((candidate_bytes > limit.saturating_sub(retained)).then(|| {
        format!(
            "Managed Claude Code has {retained} published bytes. This version needs {candidate_bytes} more and would exceed the {limit}-byte limit. Raise provider_cli_storage_limit_mib in settings.toml to allow more space"
        )
    }))
}

fn automatic_enabled() -> bool {
    crate::instance::settings_path()
        .and_then(|path| crate::settings::load(path).ok())
        .is_some_and(|settings| settings.update_providers_automatically)
}

pub(super) struct Scheduler {
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    worker: Option<JoinHandle<()>>,
}

impl Drop for Scheduler {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Scheduler {
    pub(super) fn start(host: Weak<HostLock>) -> io::Result<Self> {
        let runtime = runtime()?;
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let worker = thread::Builder::new()
            .name("cagents-provider-updates".into())
            .spawn(move || {
                runtime.block_on(async {
                    tokio::select! {
                        _ = stopped => {}
                        () = periodically(&host) => {}
                    }
                });
            })?;
        Ok(Self {
            stop: Some(stop),
            worker: Some(worker),
        })
    }
}

async fn periodically(host: &Weak<HostLock>) {
    loop {
        let Some(shared) = host.upgrade() else { return };
        if Install::discover().is_some_and(|install| install.launcher().is_file())
            && automatic_enabled()
        {
            tokio::select! {
                _ = run(&shared, Provider::Claude, Operation::Scheduled) => {}
                () = wait_for_close(&shared) => return,
            }
        }
        drop(shared);
        tokio::time::sleep(INTERVAL).await;
    }
}

#[cfg(all(test, target_os = "linux"))]
#[path = "../../../../tests/support/user_fixture.rs"]
mod user_fixture;

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::{Install, Operation, Provider, ProviderUpdateResult, run_on_path};
    use crate::account::provider_install::ProviderInstallMethod;
    use std::{fs, os::unix::fs::PermissionsExt};

    #[tokio::test]
    async fn scheduled_update_does_not_run_a_shadowing_executable() {
        if !super::user_fixture::enter() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let directory = root
            .path()
            .join("lib/node_modules/@anthropic-ai/claude-code/bin");
        fs::create_dir_all(&directory).unwrap();
        let program = directory.join("claude");
        let marker = directory.join("ran");
        fs::write(
            &program,
            r#"#!/bin/sh
: > "${0%/*}/ran"
test "$*" = --version || exit 1
printf '3.1.0 (Claude Code)\n'
"#,
        )
        .unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
        let install_root = root.path().join("managed-claude");
        fs::create_dir_all(install_root.join("bin")).unwrap();
        fs::copy(&program, install_root.join("bin/claude")).unwrap();
        let search_path = std::env::join_paths([directory, install_root.join("bin")]).unwrap();
        let path = Some(search_path.as_os_str());
        let install = || {
            Some(Install {
                root: install_root.clone(),
            })
        };
        let host = super::super::service::test_host();

        let scheduled = run_on_path(
            &host,
            Provider::Claude,
            Operation::Scheduled,
            path,
            install(),
        )
        .await;
        assert_eq!(scheduled.last_result, Some(ProviderUpdateResult::Skipped));
        assert_eq!(scheduled.executable.as_deref(), Some(program.as_path()));
        assert_eq!(scheduled.install_method, ProviderInstallMethod::Unknown);
        assert_eq!(scheduled.version, None);
        assert!(!marker.exists());
        assert!(!install_root.join("bin/ran").exists());
        assert!(!install_root.join("update.lock").exists());

        let requested =
            run_on_path(&host, Provider::Claude, Operation::Update, path, install()).await;
        assert_eq!(requested.last_result, Some(ProviderUpdateResult::Skipped));
        assert_eq!(
            requested.install_method,
            ProviderInstallMethod::Npm {
                prefix: root.path().canonicalize().unwrap(),
            }
        );
        assert_eq!(requested.version.as_deref(), Some("3.1.0"));
        assert!(marker.exists());
    }
}
