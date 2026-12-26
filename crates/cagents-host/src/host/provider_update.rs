//! Updates only installs enrolled into this instance's versioned storage.

mod omp;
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
            managed::{Candidate, Install, Method, storage_limit_bytes},
            omp_policy,
        },
        registry::Store,
    },
    agent::Provider,
    process::clock::{SleepWatch, since_boot},
    terminal_ipc::{ClientRequest, ProtocolError, ProtocolErrorCode},
};

use super::state::{HostLock, SharedHost};
use semver::Version;

const INTERVAL: Duration = Duration::from_secs(4 * 60 * 60);
/// How often the wait compares boot time so sleep counts toward [`INTERVAL`].
const WAIT_TICK: Duration = Duration::from_secs(30);
/// A sleep at least this long is logged when the scheduler catches up on wake.
const NAP: Duration = Duration::from_secs(60);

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
    let install = Method::for_provider(provider).and_then(Install::discover);
    run_on_path(host, provider, operation, path.as_deref(), install).await
}

async fn run_on_path(
    host: &SharedHost,
    provider: Provider,
    operation: Operation,
    path: Option<&OsStr>,
    install: Option<Install>,
) -> ProviderStatus {
    let mut status = if operation.schedules()
        || (provider == Provider::Omp && matches!(operation, Operation::Manage))
    {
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
    let name = install.method.name();
    if install.method == Method::Omp && !omp::Source::supported() {
        return finish(
            status,
            (
                ProviderUpdateResult::Skipped,
                Some("Managed Oh My Pi is available on x86-64 Linux with glibc".into()),
            ),
        );
    }
    if !matches!(operation, Operation::Manage) && !install.selected(status.executable.as_deref()) {
        return finish(
            status,
            (
                ProviderUpdateResult::Skipped,
                Some(format!(
                    "The daemon's PATH does not select its managed {name} installation"
                )),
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
                    Some(format!("An update check for {name} is already running")),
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
        tracing::warn!(provider = name, %error, "could not record last provider update check");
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

    let method = install.method;
    let name = method.name();
    let program = method.provider().executable();
    let manage = matches!(operation, Operation::Manage);
    let prior = install.active().map_err(detail)?;
    let present = match install.validate_launcher() {
        Ok(()) => true,
        Err(error) if error.kind() == io::ErrorKind::NotFound && manage => false,
        Err(error) => return Err(detail(error)),
    };
    if let Some(binary) = prior.as_ref().filter(|_| present) {
        *status = install.status(binary.clone());
        let reported = probe::managed_provider_version(install, binary, path).await?;
        verify_path_version(install, binary, &reported)?;
        if manage {
            let detail = ensure_catalog(host, install, path, &reported).await;
            status.version = Some(reported);
            return Ok((Current, detail));
        }
        status.version = Some(reported);
    } else if !manage {
        return Err(format!(
            "The managed {name} launcher has no verified selection"
        ));
    }

    let policy = Policy::read(method, operation.schedules())?;
    let channel = match policy.channel(operation.schedules()) {
        Ok(channel) => channel,
        Err(message) => return Ok((Skipped, Some(message.into()))),
    };
    let stage = install.stage().map_err(detail)?;
    let (version, release) = Release::find(method, channel, path, stage.path()).await?;
    if let Some(installed) = &status.version
        && present
    {
        match version.cmp(&method.parse_version(installed)?) {
            std::cmp::Ordering::Less => {
                return Ok((
                    Skipped,
                    Some(format!(
                        "The {name} {channel} channel selected older release {version}"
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
            Some(format!("{name} version settings exclude {version}")),
        ));
    }

    let artifact = release.artifact(&version, stage.path()).await?;
    let (executable, new_path) =
        if let Some((binary, _)) = install.retained(&version).map_err(detail)? {
            artifact.verify(&binary)?;
            (binary, false)
        } else {
            if let Some(reason) = storage_pressure(install, artifact.size())? {
                return Ok((Deferred, Some(reason)));
            }
            (artifact.download(&version, stage.path()).await?, true)
        };
    let reported = probe::managed_provider_version(install, &executable, path).await?;
    if reported != version.to_string() {
        return Err(format!("{name} {version} reported version {reported}"));
    }
    // Policy and launch selection may change while downloading. The only
    // operation under the daemon's admission fence is publishing the link.
    let refreshed = probe::refresh_search_path().await;
    let path = refreshed.as_deref();
    if Policy::read(method, operation.schedules())? != policy
        || (operation.schedules() && !automatic_enabled())
    {
        return Ok((
            Deferred,
            Some(format!("{name} update settings changed during the check")),
        ));
    }
    if !manage && !install.selected(probe::find_executable(program, path).as_deref()) {
        return Ok((
            Deferred,
            Some(format!(
                "The daemon's {name} launcher changed during the check"
            )),
        ));
    }
    if new_path && let Some(reason) = storage_pressure(install, artifact.size())? {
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

fn verify_path_version(install: &Install, binary: &Path, reported: &str) -> Result<(), String> {
    let expected = install.selected_version(binary)?;
    if reported != expected.to_string() {
        let name = install.method.name();
        return Err(format!(
            "The {name} binary reported {reported} instead of {expected}"
        ));
    }
    Ok(())
}

#[derive(PartialEq, Eq)]
enum Policy {
    Claude(policy::Policy),
    Omp(omp_policy::Policy),
}

impl Policy {
    fn read(method: Method, automatic: bool) -> Result<Self, String> {
        match method {
            Method::Claude => policy::Policy::read().map(Self::Claude),
            Method::Omp => omp_policy::Policy::read(automatic).map(Self::Omp),
        }
    }

    fn channel(&self, automatic: bool) -> Result<&'static str, &'static str> {
        match self {
            Self::Claude(policy) => policy.channel(automatic),
            Self::Omp(policy) => policy.allows(automatic).map(|()| "stable"),
        }
    }

    fn allows(&self, version: &Version) -> bool {
        match self {
            Self::Claude(policy) => policy.allows(version),
            Self::Omp(_) => true,
        }
    }
}

enum Release {
    Claude(release::Source),
    Omp(omp::Source, omp::Artifact),
}

impl Release {
    async fn find(
        method: Method,
        channel: &str,
        path: Option<&OsStr>,
        stage: &Path,
    ) -> Result<(Version, Self), String> {
        match method {
            Method::Claude => {
                let source = release::Source::discover(path)?;
                let version = source.version(channel, stage).await?;
                Ok((version, Self::Claude(source)))
            }
            Method::Omp => {
                let source = omp::Source::discover(path)?;
                let (version, artifact) = source.release(stage).await?;
                Ok((version, Self::Omp(source, artifact)))
            }
        }
    }

    async fn artifact(self, version: &Version, stage: &Path) -> Result<Artifact, String> {
        match self {
            Self::Claude(source) => {
                let artifact = source.artifact(version, stage).await?;
                Ok(Artifact::Claude(source, artifact))
            }
            Self::Omp(source, artifact) => Ok(Artifact::Omp(source, artifact)),
        }
    }
}

enum Artifact {
    Claude(release::Source, release::Artifact),
    Omp(omp::Source, omp::Artifact),
}

impl Artifact {
    fn size(&self) -> u64 {
        match self {
            Self::Claude(_, artifact) => artifact.size,
            Self::Omp(_, artifact) => artifact.size,
        }
    }

    fn verify(&self, binary: &Path) -> Result<(), String> {
        match self {
            Self::Claude(_, artifact) => artifact.verify(binary),
            Self::Omp(_, artifact) => artifact.verify(binary),
        }
    }

    async fn download(
        &self,
        version: &Version,
        stage: &Path,
    ) -> Result<std::path::PathBuf, String> {
        match self {
            Self::Claude(source, artifact) => source.download(version, stage, artifact).await,
            Self::Omp(source, artifact) => source.download(stage, artifact).await,
        }
    }
}

fn activate(
    host: &SharedHost,
    install: &Install,
    stage: &Path,
    binary: &Candidate,
    operation: Operation,
) -> Result<(), String> {
    let gate = Arc::clone(host.control_gate());
    let _shared = gate.shared();
    super::client::ensure_control_open(host).map_err(|error| error.message)?;
    let provider = install.method.provider();
    let request = match operation {
        Operation::Manage => ClientRequest::ProviderManage { provider },
        Operation::Update | Operation::Scheduled => ClientRequest::ProviderUpdate { provider },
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
    let provider = install.method.provider();
    if !install.selected(probe::find_executable(provider.executable(), path).as_deref()) {
        return Some(format!(
            "Put {} first on your PATH to use the managed {}",
            launcher.parent().unwrap().display(),
            install.method.name()
        ));
    }
    // OMP reports its models from each running RPC process.
    if provider != Provider::Claude {
        return None;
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
    let install = Install::discover(Method::for_provider(detected.provider)?)
        .filter(|install| install.selected(detected.executable.as_deref()))?;
    let name = install.method.name();
    let binary = (|| {
        install.validate_launcher().map_err(detail)?;
        install
            .active()
            .map_err(detail)?
            .ok_or_else(|| format!("The managed {name} launcher has no selected version"))
    })();
    let mut status = match binary {
        Ok(binary) => {
            let mut status = install.status(binary.clone());
            match probe::managed_provider_version(&install, &binary, path).await {
                Ok(version) => {
                    status.error = verify_path_version(&install, &binary, &version).err();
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
        tracing::warn!(provider = name, %error, "could not read the last provider update check");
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
            "Managed {} has {retained} published bytes. This version needs {candidate_bytes} more and would exceed the {limit}-byte limit. Raise provider_cli_storage_limit_mib in settings.toml to allow more space", install.method.name()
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

struct NextCheck {
    due: Duration,
}

impl NextCheck {
    fn after(now: Duration, interval: Duration) -> Self {
        Self {
            due: now.saturating_add(interval),
        }
    }

    fn next_wait(&self, now: Duration, tick: Duration) -> Option<Duration> {
        let remaining = self.due.saturating_sub(now);
        (!remaining.is_zero()).then(|| remaining.min(tick))
    }
}

async fn wait_for_next_check(interval: Duration) {
    let mut sleeps = SleepWatch::new(NAP);
    wait_for_interval(
        interval,
        WAIT_TICK,
        || {
            if let Some(slept) = sleeps.slept() {
                tracing::debug!(?slept, "provider update scheduler noticed wake from sleep");
            }
            since_boot().ok()
        },
        tokio::time::sleep,
    )
    .await;
}

async fn wait_for_interval<F>(
    interval: Duration,
    tick: Duration,
    mut read_boot: impl FnMut() -> Option<Duration>,
    mut sleep: impl FnMut(Duration) -> F,
) where
    F: std::future::Future<Output = ()>,
{
    let Some(start) = read_boot() else {
        sleep(interval).await;
        return;
    };
    let schedule = NextCheck::after(start, interval);
    let fallback_deadline = tokio::time::Instant::now() + interval;
    loop {
        let Some(now) = read_boot() else {
            let remaining =
                fallback_deadline.saturating_duration_since(tokio::time::Instant::now());
            if !remaining.is_zero() {
                sleep(remaining).await;
            }
            return;
        };
        let Some(wait) = schedule.next_wait(now, tick) else {
            return;
        };
        sleep(wait).await;
    }
}

async fn periodically(host: &Weak<HostLock>) {
    loop {
        let Some(shared) = host.upgrade() else { return };
        for method in Method::ALL {
            if let Some(install) = Install::discover(method)
                && install.launcher().is_file()
                && automatic_enabled()
            {
                let path = probe::refresh_search_path().await;
                tokio::select! {
                    _ = run_on_path(&shared, method.provider(), Operation::Scheduled, path.as_deref(), Some(install)) => {}
                    () = wait_for_close(&shared) => return,
                }
            }
        }
        drop(shared);
        wait_for_next_check(INTERVAL).await;
    }
}

#[cfg(test)]
mod sleep_wait_tests {
    use super::{INTERVAL, NextCheck, WAIT_TICK, wait_for_interval};
    use std::{
        cell::{Cell, RefCell},
        collections::VecDeque,
        time::Duration,
    };

    #[test]
    fn next_check_counts_boot_time_across_sleep() {
        let start = Duration::from_secs(1_000);
        let schedule = NextCheck::after(start, INTERVAL);
        assert_eq!(schedule.next_wait(start, WAIT_TICK), Some(WAIT_TICK));
        assert_eq!(
            schedule.next_wait(start + INTERVAL - Duration::from_secs(12), WAIT_TICK),
            Some(Duration::from_secs(12))
        );
        assert_eq!(schedule.next_wait(start + INTERVAL, WAIT_TICK), None);
        assert_eq!(
            schedule.next_wait(start + INTERVAL + Duration::from_secs(3_600), WAIT_TICK),
            None
        );
    }

    #[tokio::test]
    async fn wait_for_interval_wakes_promptly_after_sleep_past_interval() {
        let start = Duration::from_secs(1_000);
        // Simulate 30s awake, then a 5-hour computer sleep during the next tick.
        let mut readings = VecDeque::from([
            Some(start),
            Some(start),
            Some(start + WAIT_TICK),
            Some(start + WAIT_TICK + Duration::from_secs(5 * 60 * 60)),
        ]);
        let slept = RefCell::new(Vec::new());
        wait_for_interval(
            INTERVAL,
            WAIT_TICK,
            || readings.pop_front().flatten(),
            |duration| {
                slept.borrow_mut().push(duration);
                std::future::ready(())
            },
        )
        .await;
        assert_eq!(*slept.borrow(), vec![WAIT_TICK, WAIT_TICK]);
    }

    #[tokio::test]
    async fn wait_for_interval_counts_partial_sleep_toward_remaining_interval() {
        let start = Duration::from_secs(500);
        let now = Cell::new(start);
        let slept = RefCell::new(Vec::new());
        let mut ticks = 0_u32;
        wait_for_interval(
            Duration::from_secs(120),
            WAIT_TICK,
            || Some(now.get()),
            |duration| {
                slept.borrow_mut().push(duration);
                ticks += 1;
                // First tick sees a 70s sleep in addition to the 30s tick (100s total).
                let advance = if ticks == 1 {
                    duration + Duration::from_secs(70)
                } else {
                    duration
                };
                now.set(now.get() + advance);
                std::future::ready(())
            },
        )
        .await;
        assert_eq!(*slept.borrow(), vec![WAIT_TICK, Duration::from_secs(20)]);
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::{Install, Method, Operation, Provider, ProviderUpdateResult, run_on_path};
    use crate::account::provider_install::ProviderInstallMethod;
    use std::{fs, os::unix::fs::PermissionsExt};

    #[tokio::test]
    async fn scheduled_update_does_not_run_a_shadowing_executable() {
        if !crate::host::user_fixture::enter() {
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
                method: Method::Claude,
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
