//! The matched CLI and the real host loop, using offline provider releases.
use super::{DaemonAdmission, fixture_test::MATCHED_HELPER, user_fixture};
use cagents::{
    account::{
        cache::Cache,
        probe::login_path::ADOPTED_ENV,
        provider_install::{
            ProviderInstallMethod, ProviderStatus, ProviderStorage, ProviderUpdateResult,
        },
    },
    agent::Provider,
    agent_execution::AUTHORITY_ENV,
    control::ControlClient,
    instance::{RUNTIME_SUBDIRECTORY, STORAGE_NAME},
    model::{
        CardId, CardKind, CardState, Existence, LaunchRecipe, TerminalId, WorkspaceState,
        current_boot_id,
    },
    persistence::{SnapshotBase, StateStore},
    process::{
        CancellationToken, CommandSpec, ProcessExecutor, ProcessOutput, SystemProcessExecutor,
    },
    settings::{self, AppSettings},
    terminal::TerminalSpawnOptions,
    terminal_ipc::{SOCKET_FILE_NAME, StartupState, TerminalDescriptor},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs,
    io::Write,
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

const DAEMON_OWNER: &str = "CAGENTS_TEST_PROVIDER_DAEMON_OWNER";
const CHECK_HOSTED_PEER: &str = "CAGENTS_TEST_PROVIDER_CHECK_HOSTED_PEER";

const CLI_PATH: &str = "CAGENTS_TEST_PROVIDER_CLI";

fn matched_cli() -> PathBuf {
    let cli = match std::env::var_os(CLI_PATH) {
        Some(path) => PathBuf::from(path),
        None => {
            let helper =
                std::env::var_os(MATCHED_HELPER).expect("run the host test through the build gate");
            // The gate resolves both artifacts through Cargo and verifies
            // that the CLI is beside the daemon helper.
            PathBuf::from(helper).with_file_name("cagents")
        }
    };
    assert!(
        cli.is_absolute() && cli.is_file(),
        "matched CLI missing at {}; run through the build gate or set {CLI_PATH} to the same-head CLI's absolute path",
        cli.display()
    );
    cli
}

fn enter_user() -> bool {
    user_fixture::enter_with_env(
        std::iter::once((CLI_PATH, matched_cli().into_os_string()))
            .chain(crate::retained_fixture::owner_env()),
    )
}

/// The daemon is a fresh copy of this harness so test-only peer admission
/// cannot appear in a shipped executable. The test owner and its direct,
/// matched CLI children are the only synthetic User callers on its socket.
fn enter_daemon_contract() -> bool {
    if let Ok(owner) = std::env::var(DAEMON_OWNER) {
        let owner = owner.parse::<u32>().unwrap();
        assert_eq!(unsafe { libc::getppid() }.cast_unsigned(), owner);
        let cli = fs::metadata(matched_cli()).unwrap();
        let admission = DaemonAdmission {
            _guard: cagents::instance::DaemonAdmissionGuard::acquire().unwrap(),
            lease: None,
            retirement_owned_by_updater: false,
            standby: None,
            fixture_provider_scheduler: true,
            fixture_user: Some(Arc::new(move |peer| {
                if unsafe { libc::getppid() }.cast_unsigned() != owner {
                    return false;
                }
                if peer.pid == owner {
                    return true;
                }
                let proc_dir = PathBuf::from(format!("/proc/{}", peer.pid));
                let direct_child =
                    fs::read_to_string(proc_dir.join("status")).is_ok_and(|status| {
                        status.lines().any(|line| {
                            line.strip_prefix("PPid:")
                                .and_then(|value| value.trim().parse().ok())
                                == Some(owner)
                        })
                    });
                direct_child
                    && fs::metadata(proc_dir.join("exe"))
                        .is_ok_and(|image| (image.dev(), image.ino()) == (cli.dev(), cli.ino()))
            })),
        };
        if let Some(report) = std::env::var_os(CHECK_HOSTED_PEER) {
            // This CLI starts as an ordinary child of the private daemon. Its
            // own socket identifies it as hosted without a session credential.
            thread::spawn(move || {
                let paths = cagents::daemon::RuntimePaths::discover().unwrap();
                until(
                    || daemon_ready(&paths.socket),
                    "hosted peer probe readiness",
                );
                let output = Command::new(matched_cli())
                    .args([
                        "--device",
                        "local",
                        "--no-start",
                        "--json",
                        "provider",
                        "manage",
                        "claude",
                    ])
                    .output()
                    .unwrap();
                let evidence = json!({
                    "exit_code": output.status.code(),
                    "stderr": String::from_utf8_lossy(&output.stderr),
                });
                let report = PathBuf::from(report);
                let pending = report.with_extension("pending");
                fs::write(&pending, evidence.to_string()).unwrap();
                fs::rename(pending, report).unwrap();
            });
        }
        super::run(admission).unwrap();
        return false;
    }

    !crate::retained_fixture::run_isolated() && enter_user()
}

const CURL: &str = r#"#!/bin/sh
set -eu
while [ "$#" -gt 0 ]; do
    case "$1" in
        https://downloads.claude.ai/claude-code-releases/*)
            request=${1#https://downloads.claude.ai/claude-code-releases/} ;;
        https://build.stencil.so/api/products/omp/latest/linux-x86_64\?channel=stable)
            request=omp.json ;;
        https://dl.stencil.so/omp)
            request=omp ;;
    esac
    shift
done
releases="$HOME/../releases"
case "$request" in
    latest|stable|*/manifest.json|*/manifest.json.sig) ;;
    omp.json)
        : > "$releases/omp-metadata-read" ;;
    omp)
        : > "$releases/omp-binary-read"
        if [ -f "$releases/block-omp" ]; then
            : > "$releases/omp-downloading"
            attempts=0
            while [ ! -f "$releases/omp-proceed" ] && [ "$attempts" -lt 200 ]; do
                /bin/sleep 0.05
                attempts=$((attempts + 1))
            done
            test -f "$releases/omp-proceed"
        fi ;;
    2.0.0/linux-*/claude)
        : > "$releases/downloading"
        attempts=0
        while [ ! -f "$releases/proceed" ] && [ "$attempts" -lt 400 ]; do
            /bin/sleep 0.05
            attempts=$((attempts + 1))
        done
        test -f "$releases/proceed"
        request=2.0.0/claude ;;
    */linux-*/claude)
        request=${request%%/*}/claude
        : > "$releases/$request.downloaded" ;;
    *) exit 90 ;;
esac
/bin/cat -- "$releases/$request"
"#;

const CLAUDE: &str = r#"#!/bin/sh
set -eu
case "$1" in
    --version) printf '%s (Claude Code)\n' "$version" ;;
    hold)
        test "$DISABLE_UPDATES" = 1
        : > "$2"
        read -r proceed
        test "$proceed" = proceed
        test -r "$0"
        printf '%s\n' "$version" ;;
    -p)
        test "$DISABLE_UPDATES" = 1
        test ! -e "$HOME/../releases/reject-catalog"
        read -r init
        case "$init" in *cagents-usage-initialize*) ;; *) exit 91 ;; esac
        printf '{"type":"control_response","response":{"subtype":"success","request_id":"cagents-usage-initialize","response":{"models":[{"value":"fixture-%s","displayName":"Fixture model"}]}}}\n' "$version"
        /bin/cat >/dev/null ;;
    *) exit 92 ;;
esac
"#;

struct OwnedChild(Child);

impl Drop for OwnedChild {
    fn drop(&mut self) {
        // These are direct fixture children; reaping also prevents signaling
        // a recycled PID. Closing a provider's stdin releases its hold.
        self.0.stdin.take();
        if self.0.try_wait().ok().flatten().is_none() {
            unsafe { libc::kill(self.0.id() as libc::pid_t, libc::SIGTERM) };
            let deadline = Instant::now() + Duration::from_secs(3);
            while self.0.try_wait().ok().flatten().is_none() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(20));
            }
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Fixture(tempfile::TempDir);

#[derive(Clone, Copy)]
enum Operation {
    Manage,
    Update,
}

impl Fixture {
    fn new() -> Self {
        let fixture = Self(tempfile::tempdir().unwrap());
        for directory in [
            "home", "config", "data", "cache", "state", "run", "tmp", "bin", "releases",
        ] {
            fs::DirBuilder::new()
                .mode(0o700)
                .create(fixture.path(directory))
                .unwrap();
        }
        let config = fixture.path("config").join(STORAGE_NAME);
        fs::DirBuilder::new().mode(0o700).create(&config).unwrap();
        fixture.settings(AppSettings::default().provider_cli_storage_limit_mib);
        executable(&fixture.path("bin/curl"), CURL);
        executable(
            &fixture.path("bin/gpgv"),
            "#!/bin/sh\ntest -s \"$4\" && test -s \"$6\" && test \"$(/bin/cat -- \"$5\")\" = 'test signature'\n",
        );
        for name in ["agy", "claude", "codex", "muse", "muse-upstream", "omp"] {
            executable(
                &fixture.path(&format!("bin/{name}")),
                "#!/bin/sh\necho 0.1.0\n",
            );
        }
        fixture
    }

    fn path(&self, leaf: &str) -> PathBuf {
        self.0.path().join(leaf)
    }

    fn install(&self) -> PathBuf {
        self.path("data")
            .join(STORAGE_NAME)
            .join("provider-clis/claude")
    }

    fn environment(&self) -> Vec<(&'static str, OsString)> {
        let mut variables: Vec<_> = [
            ("HOME", "home"),
            ("CLAUDE_CONFIG_DIR", "home/.claude"),
            ("CODEX_HOME", "home/.codex"),
            ("XDG_CONFIG_HOME", "config"),
            ("XDG_DATA_HOME", "data"),
            ("XDG_CACHE_HOME", "cache"),
            ("XDG_STATE_HOME", "state"),
            ("XDG_RUNTIME_DIR", "run"),
            ("TMPDIR", "tmp"),
        ]
        .into_iter()
        .map(|(name, leaf)| (name, self.path(leaf).into_os_string()))
        .collect();
        variables.push((ADOPTED_ENV, "1".into()));
        variables.push(("HTTPS_PROXY", "http://127.0.0.1:1".into()));
        let mut paths = Vec::new();
        if self.path("use-managed-bin").is_file() {
            paths.push(self.install().join("bin"));
        }
        if self.path("use-managed-omp").is_file() {
            paths.push(self.install().with_file_name("omp").join("bin"));
        }
        if self.path("use-omp-pin").is_file() {
            paths.push(self.path("pin"));
        }
        paths.extend([self.path("bin"), "/usr/bin".into(), "/bin".into()]);
        variables.push(("PATH", std::env::join_paths(paths).unwrap()));
        variables
    }

    fn start(&self) -> OwnedChild {
        self.start_daemon(None)
    }

    fn start_daemon(&self, hosted_peer_report: Option<&Path>) -> OwnedChild {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                thread::current().name().unwrap(),
                "--nocapture",
                "--test-threads=1",
            ])
            .env_clear()
            .envs(self.environment())
            .env(CLI_PATH, matched_cli())
            .env(DAEMON_OWNER, std::process::id().to_string())
            .current_dir(self.0.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(fs::File::create(self.path("daemon.log")).unwrap());
        if let Some(report) = hosted_peer_report {
            command.env(CHECK_HOSTED_PEER, report);
        }
        let mut daemon = OwnedChild(command.spawn().unwrap());
        until(
            || {
                assert!(
                    daemon.0.try_wait().unwrap().is_none(),
                    "{}",
                    fs::read_to_string(self.path("daemon.log")).unwrap()
                );
                daemon_ready(&self.socket())
            },
            "private daemon readiness",
        );
        daemon
    }

    fn socket(&self) -> PathBuf {
        self.path("run")
            .join(RUNTIME_SUBDIRECTORY)
            .join(SOCKET_FILE_NAME)
    }

    fn observer(&self) -> ControlClient {
        ControlClient::connect(&self.socket()).unwrap()
    }

    fn settings(&self, limit_mib: u32) {
        let settings = AppSettings {
            update_providers_automatically: false,
            provider_cli_storage_limit_mib: limit_mib,
            ..AppSettings::default()
        };
        settings::save(
            self.path("config").join(STORAGE_NAME).join("settings.toml"),
            &settings,
        )
        .unwrap();
    }

    fn storage(&self, clean: bool) -> Result<ProviderStorage, Value> {
        self.provider_storage("claude", clean)
    }

    fn provider_storage(&self, provider: &str, clean: bool) -> Result<ProviderStorage, Value> {
        let mut args = vec!["storage", provider];
        if clean {
            args.push("--clean");
        }
        let output = self.cli(&args);
        if output.exit_code != Some(0) {
            let response: Value = serde_json::from_slice(&output.stderr).unwrap();
            return Err(response["error"].clone());
        }
        let response: Value = serde_json::from_slice(&output.stdout).unwrap();
        Ok(serde_json::from_value(response["data"].clone()).unwrap())
    }

    fn cli(&self, args: &[&str]) -> ProcessOutput {
        self.cli_as("local", None, args)
    }

    fn cli_as(&self, device: &str, authority_marker: Option<&str>, args: &[&str]) -> ProcessOutput {
        let mut command = CommandSpec::new(matched_cli())
            .args(["--device", device, "--no-start", "--json", "provider"])
            .args(args.iter().copied())
            .cwd(self.0.path())
            .timeout(Duration::from_secs(35))
            .output_limits(64 * 1024, 64 * 1024);
        for (name, _) in std::env::vars_os() {
            command = command.env_remove(name);
        }
        for (name, value) in self.environment() {
            command = command.env(name, value);
        }
        if let Some(marker) = authority_marker {
            command = command.env(marker, "fixture-hosted");
        }
        SystemProcessExecutor
            .execute(&command, &CancellationToken::new())
            .unwrap()
    }

    fn maintain(&self, operation: Operation) -> ProviderStatus {
        self.maintain_provider(operation, "claude")
    }

    fn maintain_provider(&self, operation: Operation, provider: &str) -> ProviderStatus {
        let operation = match operation {
            Operation::Manage => "manage",
            Operation::Update => "update",
        };
        let output = self.cli(&[operation, provider]);
        let response: Value = serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|error| panic!("{error}: {}", String::from_utf8_lossy(&output.stderr)));
        let status: ProviderStatus =
            serde_json::from_value(response["data"]["providers"][0].clone()).unwrap();
        let (outcome, code) = match status.last_result {
            Some(ProviderUpdateResult::Failed) => ("failed", 4),
            Some(ProviderUpdateResult::Deferred) => ("pending", 3),
            _ => ("succeeded", 0),
        };
        assert_eq!(response["data"]["outcome"], outcome);
        assert_eq!(output.exit_code, Some(code));
        status
    }

    fn status(&self) -> ProviderStatus {
        self.provider_status(Provider::Claude)
    }

    fn provider_status(&self, provider: Provider) -> ProviderStatus {
        self.observer()
            .provider_status()
            .unwrap()
            .into_iter()
            .find(|status| status.provider == provider)
            .unwrap()
    }

    fn expose(&self, version: &str, reported_version: &str) {
        self.expose_with_padding(version, reported_version, 0);
    }

    fn expose_with_padding(&self, version: &str, reported_version: &str, padding: usize) {
        let source = self.path("releases");
        let release = source.join(version);
        fs::create_dir(&release).unwrap();
        let mut binary = CLAUDE.replacen(
            "set -eu\n",
            &format!("set -eu\nversion={reported_version}\n"),
            1,
        );
        if padding != 0 {
            binary.push('#');
            binary.push_str(&"x".repeat(padding));
            binary.push('\n');
        }
        fs::write(release.join("claude"), &binary).unwrap();
        fs::write(release.join("manifest.json.sig"), "test signature\n").unwrap();
        let artifact = json!({"binary": "claude", "checksum": format!("{:x}", Sha256::digest(binary.as_bytes())), "size": binary.len()});
        let manifest = json!({"version": version, "platforms": {"linux-x64": artifact, "linux-arm64": artifact}});
        fs::write(release.join("manifest.json"), manifest.to_string()).unwrap();
        fs::write(source.join("latest"), version).unwrap();
        fs::write(source.join("stable"), version).unwrap();
    }

    fn launcher(&self) -> Command {
        let mut command = Command::new(self.install().join("bin/claude"));
        command.env_clear().envs(self.environment());
        command
    }

    fn cache(&self) -> Cache {
        Cache::at(self.path("cache").join(STORAGE_NAME))
    }

    fn catalog_id(&self) -> String {
        self.cache().catalogs(cagents::chat::now_ms().unwrap())[&Provider::Claude].models[0]
            .id
            .clone()
    }
}

fn executable(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

fn daemon_ready(socket: &Path) -> bool {
    ControlClient::connect(socket)
        .ok()
        .and_then(|mut client| client.startup_state().ok())
        == Some(StartupState::Ready)
}

fn until(mut ready: impl FnMut() -> bool, detail: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ready() {
        assert!(Instant::now() < deadline, "timed out waiting for {detail}");
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn the_daemon_keeps_running_claude_versions_and_preserves_update_failures() {
    use ProviderUpdateResult::{Current, Deferred, Failed, Skipped, Updated};

    if !enter_daemon_contract() {
        return;
    }
    let fixture = Fixture::new();
    fixture.expose("1.0.0", "1.0.0");
    let report = fixture.path("hosted-peer.json");
    let daemon = fixture.start_daemon(Some(&report));
    until(|| report.is_file(), "hosted peer refusal");
    let evidence: Value = serde_json::from_slice(&fs::read(report).unwrap()).unwrap();
    assert_eq!(evidence["exit_code"], 1, "{evidence}");
    let refusal: Value = serde_json::from_str(evidence["stderr"].as_str().unwrap()).unwrap();
    assert_eq!(
        refusal["error"]["details"]["code"], "permission_denied",
        "{refusal}"
    );
    assert!(
        refusal["error"]["message"]
            .as_str()
            .unwrap()
            .contains("This connection requires its hosted session's authority"),
        "{refusal}"
    );
    assert!(!fixture.install().exists());

    let external = fixture.maintain(Operation::Update);
    assert_eq!(external.last_result, Some(Skipped));
    assert_eq!(external.version.as_deref(), Some("0.1.0"));
    assert!(!fixture.install().exists());
    let managed = fixture.maintain(Operation::Manage);
    assert_eq!(managed.last_result, Some(Updated), "{managed:?}");
    assert_eq!(
        managed.install_method,
        ProviderInstallMethod::CagentsManaged
    );
    assert_eq!(managed.version.as_deref(), Some("1.0.0"));
    assert!(
        managed
            .error
            .as_deref()
            .unwrap()
            .contains("first on your PATH")
    );
    assert_eq!(fixture.status().version.as_deref(), Some("0.1.0"));

    fs::write(fixture.path("use-managed-bin"), "").unwrap();
    drop(daemon);
    let daemon = fixture.start();
    let managed = fixture.maintain(Operation::Update);
    assert_eq!(managed.last_result, Some(Current), "{managed:?}");
    assert_eq!(fixture.status(), managed);
    assert_eq!(fixture.catalog_id(), "fixture-1.0.0");

    let ready = fixture.path("provider-running");
    let mut running = OwnedChild(
        fixture
            .launcher()
            .arg("hold")
            .arg(&ready)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    until(|| ready.is_file(), "old provider entry point");
    fixture.expose("2.0.0", "2.0.0");
    thread::scope(|scope| {
        let update = scope.spawn(|| fixture.maintain(Operation::Update));
        until(
            || fixture.path("releases/downloading").is_file(),
            "update download",
        );
        assert_eq!(
            fixture.maintain(Operation::Update).last_result,
            Some(Deferred)
        );
        assert_eq!(fixture.status(), managed);
        for clean in [false, true] {
            assert_eq!(
                fixture.storage(clean).unwrap_err()["kind"],
                "provider_storage_busy"
            );
        }
        let settings = fixture.path("home/.claude/settings.json");
        fs::create_dir_all(settings.parent().unwrap()).unwrap();
        fs::write(&settings, r#"{"requiredMaximumVersion":"1.0.0"}"#).unwrap();
        fs::write(fixture.path("releases/proceed"), "").unwrap();
        let deferred = update.join().unwrap();
        assert_eq!(deferred.last_result, Some(Deferred), "{deferred:?}");
        assert_eq!(deferred.version.as_deref(), Some("1.0.0"));
        assert!(
            deferred.error.unwrap().contains("settings changed"),
            "expected the eligibility decision to defer publication"
        );
        assert!(!fixture.install().join("versions/2.0.0").exists());
        fs::remove_file(settings).unwrap();
    });
    let updated = fixture.maintain(Operation::Update);
    assert_eq!(updated.last_result, Some(Updated), "{updated:?}");
    assert_eq!(updated.version.as_deref(), Some("2.0.0"));

    running
        .0
        .stdin
        .take()
        .unwrap()
        .write_all(b"proceed\n")
        .unwrap();
    until(
        || running.0.try_wait().unwrap().is_some(),
        "old provider release",
    );
    assert!(running.0.wait().unwrap().success());
    let old = std::io::read_to_string(running.0.stdout.take().unwrap()).unwrap();
    assert_eq!(old, "1.0.0\n");
    let new = fixture.launcher().arg("--version").output().unwrap();
    assert!(new.status.success());
    assert_eq!(new.stdout, b"2.0.0 (Claude Code)\n");
    assert_eq!(fixture.catalog_id(), "fixture-2.0.0");

    fixture.expose("3.0.0", "3.5.0");
    let failed = fixture.maintain(Operation::Update);
    assert_eq!(failed.last_result, Some(Failed), "{failed:?}");
    assert!(
        failed
            .error
            .as_deref()
            .unwrap()
            .contains("Claude Code 3.0.0 reported version 3.5.0")
    );
    assert_eq!(failed.version.as_deref(), Some("2.0.0"));
    assert!(!fixture.install().join("versions/3.0.0").exists());
    drop(daemon);
    let daemon = fixture.start();
    assert_eq!(fixture.status(), failed);
    assert_eq!(fixture.catalog_id(), "fixture-2.0.0");

    fixture.expose("4.0.0", "4.0.0");
    let reject_catalog = fixture.path("releases/reject-catalog");
    fs::write(&reject_catalog, "").unwrap();
    let updated = fixture.maintain(Operation::Update);
    assert_eq!(updated.last_result, Some(Updated), "{updated:?}");
    assert!(
        updated
            .error
            .as_deref()
            .unwrap()
            .contains("Could not refresh")
    );
    assert_eq!(fixture.catalog_id(), "fixture-2.0.0");
    fs::remove_file(reject_catalog).unwrap();
    let repaired = fixture.maintain(Operation::Update);
    assert_eq!(repaired.last_result, Some(Current), "{repaired:?}");
    assert_eq!(repaired.error, None);
    assert_eq!(fixture.catalog_id(), "fixture-4.0.0");

    // The install and its last successful check stay while the cache is
    // evicted. Checking the same release must rebuild the missing catalog.
    fs::remove_file(fixture.cache().path()).unwrap();
    assert_eq!(fixture.status(), repaired);
    let rediscovered = fixture.maintain(Operation::Update);
    assert_eq!(rediscovered.last_result, Some(Current), "{rediscovered:?}");
    assert_eq!(rediscovered.error, None);
    assert_eq!(fixture.catalog_id(), "fixture-4.0.0");

    drop(daemon);
    fixture.expose("5.0.0", "5.0.0");
    fs::remove_file(
        fixture
            .path("config")
            .join(STORAGE_NAME)
            .join("settings.toml"),
    )
    .unwrap();
    let _daemon = fixture.start();
    until(
        || fixture.cache().managed_claude_catalog_is_current("5.0.0"),
        "scheduled provider activation and catalog refresh",
    );
    assert_eq!(fixture.status().version.as_deref(), Some("5.0.0"));
    assert_eq!(fixture.catalog_id(), "fixture-5.0.0");
}

#[test]
fn hosted_provider_storage_inspection_leaves_settings_and_installation_untouched() {
    if !enter_user() {
        return;
    }
    let fixture = Fixture::new();
    let config = fixture.path("config").join(STORAGE_NAME);
    let toml = config.join("settings.toml");
    let config_lock = config.join("settings.toml.lock");
    fs::remove_file(&toml).unwrap();
    fs::remove_file(&config_lock).unwrap();
    fs::set_permissions(&config, fs::Permissions::from_mode(0o750)).unwrap();
    let legacy = config.join("settings.json");
    let legacy_contents = br#"{"terminal_font_size":18.0,"default_column_fraction":0.65}"#;
    fs::write(&legacy, legacy_contents).unwrap();
    fs::set_permissions(&legacy, fs::Permissions::from_mode(0o640)).unwrap();

    let inspect = || {
        let output = fixture.cli_as("local", Some(AUTHORITY_ENV), &["storage", "claude"]);
        assert_eq!(
            output.exit_code,
            Some(0),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let response: Value = serde_json::from_slice(&output.stdout).unwrap();
        serde_json::from_value::<ProviderStorage>(response["data"].clone()).unwrap()
    };
    let stamp = |path: &Path| {
        let metadata = fs::symlink_metadata(path).unwrap();
        (metadata.mode(), metadata.ctime(), metadata.ctime_nsec())
    };
    let config_before = stamp(&config);
    let legacy_before = stamp(&legacy);
    let storage = inspect();
    assert!(storage.published.is_empty());
    assert_eq!(
        storage.limit_bytes,
        u64::from(AppSettings::default().provider_cli_storage_limit_mib) * 1024 * 1024
    );
    assert!(!fixture.install().exists());
    assert!(!fixture.socket().exists());
    assert_eq!(fs::read(&legacy).unwrap(), legacy_contents);
    assert_eq!(stamp(&legacy), legacy_before);
    assert_eq!(stamp(&config), config_before);
    assert!(!toml.exists() && !config_lock.exists());

    let install = fixture.install();
    let stage = install.join(".stage-Ab1cd2");
    fs::create_dir_all(&stage).unwrap();
    fs::set_permissions(&install, fs::Permissions::from_mode(0o750)).unwrap();
    let install_before = stamp(&install);
    let update_lock = install.join("update.lock");
    assert_eq!(inspect().staging_directories, 1);
    assert!(!update_lock.exists());
    assert_eq!(stamp(&install), install_before);
    assert_eq!(stamp(&legacy), legacy_before);
    assert!(!toml.exists() && !config_lock.exists());

    fixture.settings(3);
    fs::remove_file(&config_lock).unwrap();
    fs::set_permissions(&config, fs::Permissions::from_mode(0o750)).unwrap();
    fs::set_permissions(&toml, fs::Permissions::from_mode(0o640)).unwrap();
    fs::write(&update_lock, b"existing update lock").unwrap();
    fs::set_permissions(&update_lock, fs::Permissions::from_mode(0o640)).unwrap();
    let before = [&config, &toml, &install, &update_lock].map(|path| stamp(path));
    assert_eq!(inspect().limit_bytes, 3 * 1024 * 1024);
    assert_eq!(
        [&config, &toml, &install, &update_lock].map(|path| stamp(path)),
        before
    );
    assert_eq!(fs::read(&update_lock).unwrap(), b"existing update lock");
    assert!(!config_lock.exists() && !fixture.socket().exists());
    assert!(stage.is_dir());
}

#[test]
fn cleanup_keeps_saved_recipes_launches_and_external_pins_at_capacity() {
    use ProviderUpdateResult::{Deferred, Updated};

    if !enter_daemon_contract() {
        return;
    }
    let fixture = Fixture::new();
    assert!(fixture.storage(false).unwrap().published.is_empty());
    assert!(!fixture.socket().exists());
    fixture.expose("1.0.0", "1.0.0");
    fs::write(fixture.path("use-managed-bin"), "").unwrap();
    let daemon = fixture.start();
    assert_eq!(
        fixture.maintain(Operation::Manage).last_result,
        Some(Updated)
    );

    let first = fixture.install().join("versions/1.0.0/claude");
    let pin = fixture.path("user-supported-pin");
    symlink(&first, &pin).unwrap();
    // The launcher can resolve the old selector before cleanup and call exec
    // afterward. Hold its resolved value across activation and restart.
    let resolved = fs::read_link(fixture.install().join("bin/.claude-executable")).unwrap();
    assert_eq!(resolved, first);

    let saved_ready = fixture.path("saved-recipe-running");
    let card = CardState {
        id: CardId::new(),
        generation: 0,
        title: "Saved provider pin".into(),
        width_fraction: 0.5,
        existence: Existence::Open,
        kind: CardKind::Terminal(
            TerminalDescriptor::relaunchable(
                TerminalId::new(),
                LaunchRecipe {
                    program: first.to_str().unwrap().into(),
                    arguments: vec!["hold".into(), saved_ready.to_str().unwrap().into()],
                    working_directory: fixture.0.path().into(),
                    environment: [("DISABLE_UPDATES".into(), "1".into())].into(),
                    unset_environment: Default::default(),
                },
                None,
            )
            .session,
        ),
    };
    let mut workspace = WorkspaceState::default();
    workspace.cards.push(card);
    let database = fixture.path("state/window.sqlite3");
    let boot = current_boot_id().unwrap();
    let store = StateStore::open(&database, boot.clone()).unwrap();
    store
        .save_workspace(
            &workspace,
            SnapshotBase {
                workspace: 0,
                cards: &BTreeMap::new(),
            },
        )
        .unwrap();
    drop(store);

    fixture.expose_with_padding("3.0.0", "3.0.0", 600 * 1024);
    assert_eq!(
        fixture.maintain(Operation::Update).last_result,
        Some(Updated)
    );
    let abandoned = fixture.install().join(".stage-Abcd12");
    fs::DirBuilder::new()
        .mode(0o755)
        .create(&abandoned)
        .unwrap();
    fs::write(abandoned.join("claude"), "partial download").unwrap();
    symlink(&first, abandoned.join("previous-selection")).unwrap();
    let cleanup = ["storage", "claude", "--clean"];
    for marker in [
        AUTHORITY_ENV,
        "CAGENTS_AGENT_TOKEN",
        "CAGENTS_SESSION_TOKEN",
    ] {
        let output = fixture.cli_as("local", Some(marker), &cleanup);
        let refusal: Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(output.exit_code, Some(1));
        assert_eq!(refusal["error"]["kind"], "permission_denied");
        assert!(abandoned.join("claude").is_file());
    }
    let output = fixture.cli_as("fixture-remote-device", None, &cleanup);
    let refusal: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(output.exit_code, Some(1));
    assert_eq!(refusal["error"]["kind"], "daemon_local_only");
    assert!(abandoned.join("claude").is_file());

    let other = fixture.install().join(".stage-not-a-candidate");
    fs::create_dir(&other).unwrap();
    drop(daemon);

    let _daemon = fixture.start();
    let before = fixture.storage(false).unwrap();
    assert_eq!(before.staging_directories, 1);
    assert_eq!(before.removed_staging_directories, 0);
    assert_eq!(
        before
            .published
            .iter()
            .map(|version| (version.version.as_str(), version.selected))
            .collect::<Vec<_>>(),
        [("1.0.0", false), ("3.0.0", true)]
    );
    let after = fixture.storage(true).unwrap();
    assert_eq!(after.published, before.published);
    assert_eq!(after.staging_directories, 0);
    assert_eq!(after.removed_staging_directories, 1);
    assert!(!abandoned.exists());
    assert!(other.is_dir());

    for executable in [pin, resolved] {
        assert_eq!(
            Command::new(executable)
                .arg("--version")
                .output()
                .unwrap()
                .stdout,
            b"1.0.0 (Claude Code)\n"
        );
    }
    let store = StateStore::open(&database, boot).unwrap();
    let workspace = store.load_workspace(workspace.id, None).unwrap().unwrap();
    let CardKind::Terminal(saved) = &workspace.cards[0].kind else {
        panic!("saved fixture lost its recipe")
    };
    let mut client = fixture.observer();
    client
        .spawn(saved.clone(), TerminalSpawnOptions::default())
        .unwrap();
    until(
        || saved_ready.is_file(),
        "pinned terminal restored from disk",
    );
    client.write(saved.id, b"proceed\n".to_vec()).unwrap();

    fixture.settings(1);
    fixture.expose_with_padding("4.0.0", "4.0.0", 600 * 1024);
    let deferred = fixture.maintain(Operation::Update);
    assert_eq!(deferred.last_result, Some(Deferred));
    assert_eq!(deferred.version.as_deref(), Some("3.0.0"));
    assert!(
        deferred
            .error
            .as_deref()
            .unwrap()
            .contains("provider_cli_storage_limit_mib")
    );
    assert_eq!(fixture.status(), deferred);
    assert!(!fixture.path("releases/4.0.0/claude.downloaded").exists());
    assert!(first.is_file());

    fixture.settings(2);
    assert_eq!(
        fixture.maintain(Operation::Update).last_result,
        Some(Updated)
    );
    assert!(fixture.path("releases/4.0.0/claude.downloaded").exists());
}

#[cfg(target_arch = "x86_64")]
mod omp {
    use super::*;
    use ProviderUpdateResult::{Deferred, Failed, Skipped, Updated};

    const BINARY: &str = r#"
case "$1" in
    --version) echo "omp/$version" ;;
    hold)
        cache="$PI_NATIVES_DIR/$version"
        /bin/mkdir -p "$cache"
        echo "$version" > "$cache/resource"
        : > "$2"
        read -r proceed
        test "$proceed" = proceed
        test -r "$0"
        /bin/cp "$cache/resource" "$2.pending"
        /bin/mv "$2.pending" "$2.finished" ;;
    *) exit 92 ;;
esac
"#;

    impl Fixture {
        fn omp_install(&self) -> PathBuf {
            self.install().with_file_name("omp")
        }

        fn expose_omp(&self, version: &str) -> PathBuf {
            let binary = format!("#!/bin/sh\nset -eu\nversion={version}\n{BINARY}");
            let path = self.path("releases/omp");
            fs::write(&path, &binary).unwrap();
            let metadata = json!({
                "build": {"product": "omp", "version": version, "channel": "stable"},
                "file": {
                    "name": "omp-linux-x64", "platform": "linux", "arch": "x86_64",
                    "size": binary.len(), "sha256": format!("{:x}", Sha256::digest(binary)),
                },
                "download": "https://dl.stencil.so/omp",
            });
            fs::write(self.path("releases/omp.json"), metadata.to_string()).unwrap();
            path
        }

        fn omp_config(&self, content: &str) {
            let config = self.path("home/.omp/agent/config.yml");
            fs::create_dir_all(config.parent().unwrap()).unwrap();
            fs::write(config, content).unwrap();
        }

        fn hold_omp(&self, name: &str) -> OwnedChild {
            let ready = self.path(name);
            let child = OwnedChild(
                Command::new(self.omp_install().join("bin/omp"))
                    .env_clear()
                    .envs(self.environment())
                    .arg("hold")
                    .arg(&ready)
                    .stdin(Stdio::piped())
                    .spawn()
                    .unwrap(),
            );
            until(|| ready.is_file(), "external OMP launch");
            child
        }

        fn assert_omp_receipt(&self, name: &str, version: &str) {
            let receipt = self.path(&format!("{name}.finished"));
            until(|| receipt.is_file(), "OMP resources after activation");
            assert_eq!(fs::read_to_string(receipt).unwrap().trim_end(), version);
            assert!(
                self.omp_install()
                    .join(format!("native-cache/{version}/{version}/resource"))
                    .is_file()
            );
        }
    }

    #[test]
    fn publication_retains_live_launches_resources_and_pins() {
        if !enter_daemon_contract() {
            return;
        }
        let fixture = Fixture::new();
        fixture.expose_omp("19.3.0");
        let original = fs::read(fixture.path("bin/omp")).unwrap();
        let daemon = fixture.start();
        let update = || fixture.maintain_provider(Operation::Update, "omp");
        let manage = || fixture.maintain_provider(Operation::Manage, "omp");
        assert_eq!(update().last_result, Some(Skipped));
        assert!(!fixture.omp_install().exists());
        let metadata_read = fixture.path("releases/omp-metadata-read");
        assert!(!metadata_read.exists());
        fixture.omp_config("update: {channel: canary}\n");
        assert_eq!(manage().last_result, Some(Skipped));
        assert!(!metadata_read.exists());

        fixture.omp_config("update: {auto: false, channel: stable}\n");
        let enrolled = manage();
        assert_eq!(enrolled.last_result, Some(Updated), "{enrolled:?}");
        assert_eq!(
            enrolled.install_method,
            ProviderInstallMethod::CagentsManaged
        );
        assert_eq!(
            fixture.provider_status(Provider::Omp).version.as_deref(),
            Some("0.1.0")
        );
        let first = enrolled.resolved_executable.unwrap();
        let selected = fixture.omp_install().join("bin/.omp-executable");
        let active = || fs::read_link(&selected).unwrap();
        let mut old = fixture.hold_omp("external-omp");

        let stage = fixture.omp_install().join(".stage-AbCd12");
        fs::create_dir(&stage).unwrap();
        fs::write(stage.join("omp"), b"interrupted download").unwrap();
        symlink(&first, stage.join("previous-selection")).unwrap();
        fs::write(fixture.path("use-managed-omp"), "").unwrap();
        drop(daemon);

        let broken = fixture.expose_omp("19.4.0");
        fs::write(broken, b"not the advertised artifact").unwrap();
        let daemon = fixture.start();
        assert_eq!(update().last_result, Some(Failed));
        assert!(!stage.exists());
        assert_eq!(active(), first);

        let candidate = fixture.expose_omp("19.4.0");
        let ready = fixture.path("hosted-omp");
        let recipe = LaunchRecipe {
            program: fixture
                .omp_install()
                .join("bin/omp")
                .to_str()
                .unwrap()
                .into(),
            arguments: vec!["hold".into(), ready.to_str().unwrap().into()],
            working_directory: fixture.0.path().into(),
            environment: Default::default(),
            unset_environment: Default::default(),
        };
        let terminal = TerminalDescriptor::relaunchable(TerminalId::new(), recipe, None).session;
        let mut client = fixture.observer();
        fs::write(fixture.path("releases/block-omp"), "").unwrap();
        thread::scope(|scope| {
            let checking = scope.spawn(update);
            until(
                || fixture.path("releases/omp-downloading").is_file(),
                "OMP release download",
            );
            client
                .spawn(terminal.clone(), TerminalSpawnOptions::default())
                .unwrap();
            until(|| ready.is_file(), "daemon terminal during OMP download");
            fixture.omp_config("update: {channel: canary}\n");
            fs::write(fixture.path("releases/omp-proceed"), "").unwrap();
            let refused = checking.join().unwrap();
            assert_eq!(refused.last_result, Some(Deferred), "{refused:?}");
            assert_eq!(active(), first);
        });

        // A stopped publication can leave a complete executable addressable
        // before the selection changes. Retry must verify and reuse its inode.
        let retained = first.with_file_name("19.4.0");
        fs::copy(candidate, &retained).unwrap();
        fs::set_permissions(&retained, fs::Permissions::from_mode(0o500)).unwrap();
        let inode = fs::metadata(&retained).unwrap().ino();
        let binary_read = fixture.path("releases/omp-binary-read");
        fs::remove_file(&binary_read).unwrap();
        fixture.omp_config("update: {auto: false, channel: stable}\n");
        let updated = update();
        assert_eq!(updated.last_result, Some(Updated), "{updated:?}");
        assert_eq!(active(), retained);
        assert_eq!(fs::metadata(retained).unwrap().ino(), inode);
        assert!(!binary_read.exists());
        let storage = fixture.provider_storage("omp", false).unwrap();
        assert_eq!(
            storage
                .published
                .iter()
                .map(|version| (version.version.as_str(), version.selected))
                .collect::<Vec<_>>(),
            [("19.3.0", false), ("19.4.0", true)]
        );

        let mut fresh = fixture.hold_omp("fresh-omp");
        for (child, name, version) in [
            (&mut old, "external-omp", "19.3.0"),
            (&mut fresh, "fresh-omp", "19.4.0"),
        ] {
            child
                .0
                .stdin
                .take()
                .unwrap()
                .write_all(b"proceed\n")
                .unwrap();
            fixture.assert_omp_receipt(name, version);
            assert!(child.0.wait().unwrap().success());
        }
        client.write(terminal.id, b"proceed\n".to_vec()).unwrap();
        fixture.assert_omp_receipt("hosted-omp", "19.3.0");

        drop(daemon);
        fs::remove_file(fixture.path("use-managed-omp")).unwrap();
        fs::create_dir(fixture.path("pin")).unwrap();
        symlink(&first, fixture.path("pin/omp")).unwrap();
        fs::write(fixture.path("use-omp-pin"), "").unwrap();
        let _daemon = fixture.start();
        let pinned = update();
        assert_eq!(pinned.last_result, Some(Skipped));
        assert_eq!(pinned.version.as_deref(), Some("19.3.0"));
        assert_eq!(active(), updated.resolved_executable.unwrap());
        assert_eq!(fs::read(fixture.path("bin/omp")).unwrap(), original);
    }

    #[test]
    fn scheduled_maintenance_requires_the_provider_opt_in() {
        if !enter_daemon_contract() {
            return;
        }
        let fixture = Fixture::new();
        fixture.expose_omp("19.3.0");
        let daemon = fixture.start();
        assert_eq!(
            fixture
                .maintain_provider(Operation::Manage, "omp")
                .last_result,
            Some(Updated)
        );
        drop(daemon);

        fixture.expose_omp("19.4.0");
        fs::remove_file(fixture.path("releases/omp-metadata-read")).unwrap();
        fs::write(fixture.path("use-managed-omp"), "").unwrap();
        fs::remove_file(
            fixture
                .path("config")
                .join(STORAGE_NAME)
                .join("settings.toml"),
        )
        .unwrap();
        fixture.omp_config("update: {auto: false, channel: stable}\n");
        let daemon = fixture.start();
        until(
            || fixture.provider_status(Provider::Omp).last_result == Some(Skipped),
            "Oh My Pi automatic opt-out",
        );
        assert!(!fixture.path("releases/omp-metadata-read").exists());
        drop(daemon);

        fixture.omp_config("update: {auto: true, channel: stable}\n");
        let _daemon = fixture.start();
        until(
            || fixture.provider_status(Provider::Omp).version.as_deref() == Some("19.4.0"),
            "Oh My Pi automatic activation",
        );
    }
}
