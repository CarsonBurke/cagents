//! Startup handshake and staged-owner selection for desktop companions.
use super::REMOTE_HANDSHAKE_TIMEOUT;
use crate::instance::{
    self, UI_LAUNCH_DEVICE_FAILURE_ENV, UI_LAUNCH_DEVICE_FAILURE_PREFIX, UI_LAUNCH_ERROR_PREFIX,
    UI_LAUNCH_HANDSHAKE_ENV, UI_LAUNCH_PANE_NOTES_ENV, UI_LAUNCH_PANE_NOTES_PREFIX,
    UI_LAUNCH_READY, UI_LAUNCH_RECOVERY_INCOMPLETE_PREFIX, UI_LAUNCH_RECOVERY_PROGRESS_PREFIX,
};
use std::{
    ffi::OsStr,
    fs,
    io::{self, Read},
    os::{
        fd::AsFd,
        unix::{
            fs::{MetadataExt as _, OpenOptionsExt},
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::{ChildStdout, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

#[cfg(target_os = "macos")]
mod darwin_ui;

const UI_LAUNCH_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
pub const MAX_UI_LAUNCH_HANDSHAKE_BYTES: usize = 4096;
/// Desktop launches need the same matched owner as CLI launches while a staged
/// update is pending. Internal helpers and remote devices do not use this route.
pub fn staged_ui_executable(
    #[cfg(target_os = "macos")] show_progress: &mut dyn FnMut(),
) -> io::Result<Option<PathBuf>> {
    // A CLI launch authenticated its exact image over a close-on-exec socket.
    // Its CLI already handles Ready recovery before selecting which app to open.
    #[cfg(target_os = "macos")]
    let ready_launch = (!crate::instance::ui_launch_handshake_requested())
        .then_some(crate::install_guard::ReadyLaunch::Window(show_progress));
    crate::install_guard::staged_owner_bin(
        &crate::process::current_executable()?,
        true,
        #[cfg(target_os = "macos")]
        ready_launch,
    )
    .map(|bin| bin.map(|bin| bin.join(crate::companion::Product::Ui.file_name())))
}

/// Keep the bundled editor matched to the runtime preserved by staging.
/// The first editor-bearing release can still edit files when the old
/// installation has no editor to open.
pub fn staged_editor_executable() -> io::Result<Option<PathBuf>> {
    let executable = crate::process::current_executable()?;
    let Some(bin) = crate::install_guard::staged_owner_bin(
        &executable,
        false,
        #[cfg(target_os = "macos")]
        None,
    )?
    else {
        return Ok(None);
    };
    let editor = bin.join(crate::companion::Product::Editor.file_name());
    match fs::symlink_metadata(&editor) {
        Ok(metadata)
            if metadata.is_file()
                && metadata.mode() & 0o111 != 0
                && metadata.mode() & 0o022 == 0
                && crate::install_guard::trusted_executable_owner(metadata.uid()) => {}
        Ok(_) => return Err(io::Error::other("invalid staged Ceditor executable")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    }
    match crate::install_guard::staged_owner_bin(
        &executable,
        true,
        #[cfg(target_os = "macos")]
        None,
    )? {
        Some(owner) if owner == bin => Ok(Some(editor)),
        Some(_) => Err(io::Error::other(
            "the staged runtime owner changed; reopen Ceditor",
        )),
        None => Ok(None),
    }
}

/// How long `cagents ui` waits for a device window to start. The window
/// acknowledges only after reaching its device, which may take the whole
/// remote handshake, and then starts as any window does. Giving up sooner
/// would replace the window's own account of a slow or unreachable device
/// with a bare timeout (#4486).
fn remote_ui_launch_timeout() -> Duration {
    REMOTE_HANDSHAKE_TIMEOUT + UI_LAUNCH_HANDSHAKE_TIMEOUT
}

/// Whether `command` starts a window on a device, which every launch of one
/// names with `--device`. The name `local` is this computer.
fn opens_device_window(command: &Command) -> bool {
    command
        .get_args()
        .skip_while(|argument| *argument != "--device")
        .nth(1)
        .is_some_and(|device| device != "local")
}

/// Whether the window `command` opens starts the background service if none
/// runs. One on a device never does, nor one an update opens again.
fn may_start_daemon(command: &Command) -> bool {
    !crate::device::is_remote()
        && !opens_device_window(command)
        && !command
            .get_args()
            .any(|argument| argument == instance::RESTORE_EXISTING_ONLY_ARGUMENT)
}

/// The development runner's foreground UI writes to this file. Its other
/// windows reopen it in append mode while stdout remains the startup protocol.
fn ui_launch_stderr(command: &Command) -> Stdio {
    let path = command
        .get_envs()
        .find(|(key, _)| *key == instance::DEVELOPMENT_UI_LOG_ENV)
        .map_or_else(
            || std::env::var_os(instance::DEVELOPMENT_UI_LOG_ENV),
            |(_, value)| value.map(OsStr::to_os_string),
        );
    if let Some(path) = path
        && instance::IS_DEVELOPMENT
        && Path::new(&path).is_absolute()
    {
        match std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .custom_flags(libc::O_NONBLOCK)
            .open(&path)
        {
            Ok(file) => return Stdio::from(file),
            Err(error) => eprintln!(
                "cagents: cannot append to UI log {}: {error}",
                Path::new(&path).display()
            ),
        }
    }
    Stdio::null()
}

pub fn spawn_ui_process(command: &mut Command) -> io::Result<Option<String>> {
    crate::install_guard::sanitize_child_environment(command);
    // Capture the budget before spawning: the child can consume the checkpoint
    // while restoring, but the launcher must retain its full startup allowance.
    // Remote windows attach to an already-running device daemon. Its handoff
    // budget is not stored on the client, whose repository filesystem is gated.
    // What the child opens decides, not what this process selected: a device
    // window opened from this computer reaches its device all the same.
    let mut timeout = ui_launch_timeout(opens_device_window(command))?;
    // It says itself why the service didn't start, unless it is ended first.
    if may_start_daemon(command) {
        timeout =
            timeout.max(crate::terminal::LAUNCHED_DAEMON_TIMEOUT + UI_LAUNCH_HANDSHAKE_TIMEOUT);
    }
    // The window finishes that first, and says so.
    if crate::update::package_upgrade_waits() {
        timeout += crate::update::PACKAGE_UPGRADE_LIMIT;
    }
    command
        .env_remove(instance::UI_LAUNCH_FROM_APP_ENV)
        .env(UI_LAUNCH_HANDSHAKE_ENV, "1")
        .env(instance::UI_LAUNCH_RECOVERY_PROGRESS_ENV, "1")
        .env(UI_LAUNCH_PANE_NOTES_ENV, "1")
        .env(UI_LAUNCH_DEVICE_FAILURE_ENV, "1");
    #[cfg(target_os = "macos")]
    if let Some(bundle) = crate::update::stable_ui_bundle(
        Path::new(command.get_program()),
        &crate::process::current_executable()?,
    )
    .map_err(io::Error::other)?
    {
        return darwin_ui::launch(command, &bundle, timeout);
    }
    let stderr = ui_launch_stderr(command);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(stderr)
        .process_group(0);
    // SAFETY: the hook performs only the close_range syscall before exec.
    unsafe {
        command.pre_exec(crate::daemon::seal_inherited_descriptors);
    }
    crate::descriptor_limit::inherit(command);
    let mut child = command.spawn()?;
    let mut stdout = child.stdout.take();
    let result = stdout
        .as_mut()
        .ok_or_else(|| io::Error::other("cagents-ui handshake pipe was not created"))
        .and_then(|stdout| read_ui_launch_handshake(stdout, timeout));
    let result = finish_ui_launch(child, result, stdout);
    // The loader reports a missing library only on the program's stderr.
    #[cfg(target_os = "linux")]
    if let Err(error) = &result
        && error.kind() == io::ErrorKind::UnexpectedEof
    {
        let missing = missing_libraries(Path::new(command.get_program()));
        if !missing.is_empty() {
            let message = missing_libraries_message(&missing);
            tell_desktop(&message);
            return Err(io::Error::other(message));
        }
    }
    result
}

/// The window program `program`, to run beside this process and outlive it.
#[cfg(feature = "ui")]
pub(crate) fn window_program(program: &crate::window_words::Program) -> Command {
    let mut command = Command::new(&program.program);
    command.args(&program.arguments);
    crate::install_guard::sanitize_child_environment(&mut command);
    for name in [
        instance::UI_LAUNCH_FROM_APP_ENV,
        UI_LAUNCH_HANDSHAKE_ENV,
        instance::UI_LAUNCH_RECOVERY_PROGRESS_ENV,
        UI_LAUNCH_PANE_NOTES_ENV,
        UI_LAUNCH_DEVICE_FAILURE_ENV,
        // Whoever opened this process's window allowed that one to come up.
        "XDG_ACTIVATION_TOKEN",
        "DESKTOP_STARTUP_ID",
    ] {
        command.env_remove(name);
    }
    let stderr = ui_launch_stderr(&command);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr)
        .process_group(0);
    // SAFETY: the hook performs only the close_range syscall before exec.
    unsafe {
        command.pre_exec(crate::daemon::seal_inherited_descriptors);
    }
    crate::descriptor_limit::inherit(&mut command);
    command
}

pub(crate) fn ui_launch_timeout(device_window: bool) -> io::Result<Duration> {
    // A launcher on a device can't read the local handoff budget.
    if crate::device::is_remote() {
        return Ok(remote_ui_launch_timeout());
    }
    let local = crate::upgrade::handoff::startup_timeout().map_err(io::Error::other)?
        + UI_LAUNCH_HANDSHAKE_TIMEOUT;
    Ok(if device_window {
        local.max(remote_ui_launch_timeout())
    } else {
        local
    })
}

fn finish_ui_launch(
    mut child: std::process::Child,
    result: io::Result<Option<String>>,
    stdout: Option<ChildStdout>,
) -> io::Result<Option<String>> {
    if let Err(error) = result {
        if error
            .to_string()
            .starts_with(UI_LAUNCH_RECOVERY_INCOMPLETE_PREFIX)
        {
            // A visible window can still offer exact-session recovery. Keep its
            // drafts and controls available while the updater reports failure.
            thread::spawn(move || {
                // A late final acknowledgement must not hit BrokenPipe and
                // turn an otherwise usable recovery window into a failed UI.
                if let Some(mut stdout) = stdout {
                    let mut buffer = [0; 256];
                    loop {
                        match stdout.read(&mut buffer) {
                            Ok(0) => break,
                            Ok(_) => {}
                            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                                if crate::descriptor::wait_for_activity(
                                    stdout.as_fd(),
                                    libc::POLLIN,
                                    None,
                                )
                                .is_err()
                                {
                                    break;
                                }
                            }
                            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                            Err(_) => break,
                        }
                    }
                }
                let _ = child.wait();
            });
            return Err(error);
        }
        if child.try_wait().ok().flatten().is_none() {
            let _ = child.kill();
        }
        let _ = child.wait();
        return Err(error);
    }
    thread::spawn(move || {
        let _ = child.wait();
    });
    result
}

/// The shared libraries `program` needs and this computer doesn't have, as
/// the loader finds them. It lists them without running the program.
#[cfg(target_os = "linux")]
fn missing_libraries(program: &Path) -> Vec<String> {
    Command::new(program)
        .env("LD_TRACE_LOADED_OBJECTS", "1")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map(|output| absent_libraries(&String::from_utf8_lossy(&output.stdout)))
        .unwrap_or_default()
}

#[cfg(target_os = "linux")]
fn absent_libraries(listing: &str) -> Vec<String> {
    let mut names: Vec<String> = listing
        .lines()
        .filter_map(|line| line.trim().strip_suffix("=> not found"))
        .map(|name| name.trim().to_owned())
        .collect();
    names.sort();
    names.dedup();
    names
}

#[cfg(target_os = "linux")]
fn missing_libraries_message(missing: &[String]) -> String {
    let (noun, pronoun) = if missing.len() == 1 {
        ("a library", "it")
    } else {
        ("libraries", "them")
    };
    format!(
        "this computer is missing {noun} cagents needs: {}. Install {pronoun} with your system's \
         package manager, then open cagents again",
        missing.join(", ")
    )
}

/// Shows why no window opened to someone who used the application menu, where
/// nothing printed is seen. The window itself can't: it never ran.
#[cfg(target_os = "linux")]
pub fn tell_desktop(message: &str) {
    use std::io::IsTerminal as _;
    if io::stderr().is_terminal()
        || ["WAYLAND_DISPLAY", "DISPLAY"]
            .iter()
            .all(|name| std::env::var_os(name).is_none_or(|value| value.is_empty()))
    {
        return;
    }
    let tools: [(&str, &[&str]); 3] = [
        (
            "zenity",
            &["--error", "--no-markup", "--title=cagents", "--text"],
        ),
        ("kdialog", &["--title", "cagents", "--error"]),
        (
            "notify-send",
            &["--app-name=cagents", "cagents didn't open"],
        ),
    ];
    for (tool, arguments) in tools {
        let shown = Command::new(tool)
            .args(arguments)
            .arg(message)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn();
        if shown.is_ok() {
            return;
        }
    }
}

pub(crate) fn ui_recovery_deadline(started: Instant, deadline: Instant, items: u64) -> Instant {
    deadline.max(started + UI_LAUNCH_HANDSHAKE_TIMEOUT + Duration::from_secs(30 * items))
}

pub(crate) fn read_ui_launch_handshake(
    response_stream: &mut (impl Read + AsFd),
    timeout: Duration,
) -> io::Result<Option<String>> {
    crate::descriptor::set_nonblocking(response_stream.as_fd())?;

    let started = Instant::now();
    let mut deadline = started + timeout;
    let mut recovery_announced = false;
    let mut response = Vec::new();
    let mut buffer = [0_u8; 256];
    loop {
        match response_stream.read(&mut buffer) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "cagents-ui exited before acknowledging startup",
                ));
            }
            Ok(read) => {
                response.extend_from_slice(&buffer[..read]);
                if response.len() > MAX_UI_LAUNCH_HANDSHAKE_BYTES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "cagents-ui startup response was too large",
                    ));
                }
                while let Some(newline) = response.iter().position(|byte| *byte == b'\n') {
                    let remaining = response.split_off(newline + 1);
                    response.truncate(newline);
                    if let Some(items) = parse_ui_recovery_progress(&response)? {
                        if recovery_announced {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "cagents-ui announced recovery inventory more than once",
                            ));
                        }
                        recovery_announced = true;
                        // The daemon may have consumed the checkpoint before
                        // this window starts. Its saved-pane inventory supplies
                        // one bounded allowance, never an endless keepalive.
                        deadline = ui_recovery_deadline(started, deadline, items);
                        response = remaining;
                        continue;
                    }
                    return parse_ui_launch_handshake(&response);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                if !crate::descriptor::wait_for_activity(
                    response_stream.as_fd(),
                    libc::POLLIN,
                    Some(deadline),
                )? {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        if recovery_announced {
                            format!(
                                "{UI_LAUNCH_RECOVERY_INCOMPLETE_PREFIX}Saved conversations are still recovering. The window was kept open; inspect its recovery notices before retrying the update"
                            )
                        } else {
                            format!(
                                "cagents-ui did not acknowledge initialization within {timeout:?}"
                            )
                        },
                    ));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

fn parse_ui_recovery_progress(response: &[u8]) -> io::Result<Option<u64>> {
    let response = std::str::from_utf8(response)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let Some(count) = response.strip_prefix(UI_LAUNCH_RECOVERY_PROGRESS_PREFIX) else {
        return Ok(None);
    };
    // Use the same inventory bound as the durable handoff.
    let count = count
        .parse::<u64>()
        .ok()
        .filter(|count| *count <= crate::upgrade::handoff::MAX_SESSIONS as u64)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "cagents-ui reported an invalid recovery inventory",
            )
        })?;
    Ok(Some(count))
}

fn parse_ui_launch_handshake(response: &[u8]) -> io::Result<Option<String>> {
    let response = std::str::from_utf8(response)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    if response == UI_LAUNCH_READY {
        return Ok(None);
    }
    if let Some(notes) = response.strip_prefix(UI_LAUNCH_PANE_NOTES_PREFIX) {
        return Ok(Some(notes.to_owned()));
    }
    if let Some(json) = response.strip_prefix(UI_LAUNCH_DEVICE_FAILURE_PREFIX) {
        let failure: crate::device::StartupFailure = serde_json::from_str(json)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        return Err(io::Error::other(failure));
    }
    if let Some(message) = response.strip_prefix(UI_LAUNCH_ERROR_PREFIX) {
        return Err(io::Error::other(message.to_owned()));
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "cagents-ui returned an invalid startup response",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Write, os::unix::net::UnixStream};

    #[test]
    fn a_device_startup_failure_keeps_its_kind_without_reading_the_message() {
        use crate::device::{
            ConnectionDiagnostics, ConnectionPath, Reachability, StartupFailure, startup_failure,
        };

        let connection = Some(ConnectionDiagnostics {
            path: ConnectionPath::Relayed,
            rtt_ms: Some(80),
        });
        let failure = StartupFailure {
            reachability: Reachability::Unreachable,
            device: "office".into(),
            host: None,
            connection,
            message: "peer offline".into(),
        };
        let result = Err(failure.message.as_str());
        let line = instance::ui_launch_message(result, false, Some(&failure));
        let old_line = instance::ui_launch_message(result, false, None);
        assert_eq!(old_line, "error: peer offline");
        let old_error = parse_ui_launch_handshake(old_line.as_bytes()).unwrap_err();
        assert!(startup_failure(&old_error).is_none());
        assert_eq!(old_error.to_string(), "peer offline");
        let error = parse_ui_launch_handshake(line.as_bytes()).unwrap_err();
        assert_eq!(error.to_string(), "peer offline");
        let error = startup_failure(&error).unwrap();
        assert_eq!(error.reachability, Reachability::Unreachable);
        assert_eq!(error.device, "office");
        assert!(error.host.is_none());
        assert_eq!(error.connection, connection);
    }

    #[test]
    fn remote_ui_launch_does_not_read_a_local_daemon_handoff() {
        const CHILD: &str = "CAGENTS_TEST_REMOTE_UI_LAUNCH";
        const TEST: &str =
            "control::launch::tests::remote_ui_launch_does_not_read_a_local_daemon_handoff";
        if std::env::var_os(CHILD).is_none() {
            let root = tempfile::tempdir().unwrap();
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture"])
                .env(CHILD, "1")
                .env("XDG_CONFIG_HOME", root.path().join("config"))
                .env("XDG_DATA_HOME", root.path().join("data"))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            return;
        }
        crate::device::save(crate::device::Device {
            name: "launch-test".into(),
            host: "build-host".into(),
            executable: "cagents".into(),
        })
        .unwrap();
        crate::device::select(Some("launch-test")).unwrap();
        let mut command = Command::new("sh");
        command.args([
            "-c",
            "printf '%s\\n' \"$1\"",
            "launch-test",
            UI_LAUNCH_READY,
        ]);
        spawn_ui_process(&mut command).unwrap();
    }
    #[test]
    fn ui_launcher_advertises_recovery_progress_support() {
        let mut command = Command::new("sh");
        command
            .args([
                "-c",
                "test \"$CAGENTS_UI_LAUNCH_RECOVERY_PROGRESS\" = 1 || exit 94; printf 'ready\\n'",
            ])
            .env_remove("CAGENTS_UI_LAUNCH_RECOVERY_PROGRESS");
        spawn_ui_process(&mut command).unwrap();
    }

    #[test]
    fn ui_launcher_appends_diagnostics_without_mixing_them_into_the_handshake() {
        let directory = tempfile::tempdir().unwrap();
        let log = directory.path().join("UI diagnostics.log");
        std::fs::write(&log, "original window\n").unwrap();

        for text in ["switched device", "second window"] {
            let mut command = Command::new("sh");
            command
                .args([
                    "-c",
                    r#"printf '%s\n' "$1" >&2; printf 'ready\n'"#,
                    "ui",
                    text,
                ])
                .env(instance::DEVELOPMENT_UI_LOG_ENV, &log);
            assert_eq!(spawn_ui_process(&mut command).unwrap(), None);
        }

        assert_eq!(
            std::fs::read_to_string(log).unwrap(),
            "original window\nswitched device\nsecond window\n"
        );
    }

    #[test]
    fn ui_launcher_accepts_pane_notes_as_a_successful_launch() {
        let mut command = Command::new("sh");
        command.args([
            "-c",
            "test \"$CAGENTS_UI_LAUNCH_PANE_NOTES\" = 1 || exit 94; printf 'recovering: 2\\nready-with-pane-notes: One pane could not reconnect. Another is still reconnecting.\\n'",
        ]);
        assert_eq!(
            spawn_ui_process(&mut command).unwrap().as_deref(),
            Some("One pane could not reconnect. Another is still reconnecting.")
        );
    }

    #[test]
    fn ui_launch_handshake_keeps_buffered_readiness_after_socket_close() {
        let (mut parent, mut window) = UnixStream::pair().unwrap();
        window
            .write_all(b"recovering: 1\nready-with-pane-notes: Exact pane kept.\n")
            .unwrap();
        drop(window);
        assert_eq!(
            read_ui_launch_handshake(&mut parent, Duration::from_secs(5)).unwrap(),
            Some("Exact pane kept.".into())
        );
    }

    #[test]
    fn ui_launch_handshake_waits_for_saved_pane_recovery() {
        // The announcement is already in the pipe when the base window starts,
        // and `ready` is released only after that window has passed, so only
        // the recovery allowance can admit it.
        let window = Duration::from_millis(20);
        let directory = tempfile::tempdir().unwrap();
        let announced = directory.path().join("announced");
        let mut child = Command::new("sh")
            .args([
                "-c",
                "printf 'recovering: 1\\n'; : > \"$1\"; read -r _; printf 'ready\\n'",
                "fixture",
            ])
            .arg(&announced)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let mut release = child.stdin.take().unwrap();
        let hang_guard = Instant::now() + Duration::from_secs(60);
        while !announced.exists() {
            assert!(
                Instant::now() < hang_guard,
                "fixture never announced recovery"
            );
            thread::sleep(Duration::from_millis(5));
        }
        // Start the clock before the releaser so a descheduled test thread
        // cannot shorten the measured interval below the release delay.
        let started = Instant::now();
        let releaser = thread::spawn(move || {
            thread::sleep(window * 2);
            release.write_all(b"\n").unwrap();
        });
        let result = read_ui_launch_handshake(&mut stdout, window);
        assert!(
            started.elapsed() > window,
            "ready arrived inside the base window"
        );
        releaser.join().unwrap();
        child.wait().unwrap();
        result.unwrap();
    }

    #[test]
    fn ui_launch_recovery_inventory_is_bounded_and_announced_once() {
        assert_eq!(
            parse_ui_recovery_progress(b"recovering: 5120").unwrap(),
            Some(5120)
        );
        assert_eq!(parse_ui_recovery_progress(b"ready").unwrap(), None);
        for invalid in ["recovering: 5121", "recovering: -1", "recovering: unknown"] {
            assert_eq!(
                parse_ui_recovery_progress(invalid.as_bytes())
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidData
            );
        }
        for (response, valid) in [
            ("recovering: 0\\nready\\n", true),
            ("recovering: 0\\nrecovering: 0\\nready\\n", false),
        ] {
            let mut child = Command::new("printf")
                .arg(response)
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut stdout = child.stdout.take().unwrap();
            // A hang guard: each response is complete before EOF, so only
            // its content decides the result.
            let result = read_ui_launch_handshake(&mut stdout, Duration::from_secs(60));
            child.wait().unwrap();
            assert_eq!(result.is_ok(), valid);
        }
    }

    #[test]
    fn ui_launch_recovery_keeps_the_pipe_for_a_late_acknowledgement() {
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("late-ready-written");
        let mut child = Command::new("sh")
            .args(["-c", "printf 'recovering: 1\\nerror: recovery-incomplete: still reconnecting\\n'; sleep 0.1; printf 'ready\\n' || exit 44; printf usable > \"$1\"", "fixture"])
            .arg(&marker)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdout = child.stdout.take().unwrap();
        // Hang guards: the incomplete-recovery line ends the read, and the
        // late acknowledgement follows it on its own.
        let result = read_ui_launch_handshake(&mut stdout, Duration::from_secs(60));
        assert!(
            result
                .as_ref()
                .unwrap_err()
                .to_string()
                .starts_with(UI_LAUNCH_RECOVERY_INCOMPLETE_PREFIX)
        );
        finish_ui_launch(child, result, Some(stdout)).unwrap_err();
        let deadline = Instant::now() + Duration::from_secs(60);
        while !marker.is_file() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            marker.is_file(),
            "the late final receipt must retain a reader"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn missing_libraries_are_named_with_what_to_do() {
        let missing = absent_libraries(
            "\tlinux-vdso.so.1 (0x00007ffd)\n\tlibxkbcommon.so.0 => not found\n\tlibc.so.6 => \
             /lib64/libc.so.6 (0x00007f)\n",
        );
        assert_eq!(missing, ["libxkbcommon.so.0"]);
        assert_eq!(
            missing_libraries_message(&missing),
            "this computer is missing a library cagents needs: libxkbcommon.so.0. Install it with \
             your system's package manager, then open cagents again"
        );
        assert!(missing_libraries(&std::env::current_exe().unwrap()).is_empty());
    }

    #[test]
    fn incomplete_pane_recovery_keeps_the_window_alive() {
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("window-still-usable");
        let child = Command::new("sh")
            .args(["-c", "sleep 0.1; printf usable > \"$1\"", "fixture"])
            .arg(&marker)
            .spawn()
            .unwrap();
        let error = finish_ui_launch(
            child,
            Err(io::Error::other(format!(
                "{UI_LAUNCH_RECOVERY_INCOMPLETE_PREFIX}one pane unavailable"
            ))),
            None,
        )
        .unwrap_err();
        assert!(error.to_string().contains("one pane unavailable"));
        let deadline = Instant::now() + Duration::from_secs(5);
        while !marker.is_file() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            marker.is_file(),
            "the recovery window must survive the launcher's error"
        );

        let failed_marker = directory.path().join("initialization-failed");
        let child = Command::new("sh")
            .args(["-c", "sleep 0.1; printf invalid > \"$1\"", "fixture"])
            .arg(&failed_marker)
            .spawn()
            .unwrap();
        finish_ui_launch(child, Err(io::Error::other("initialization failed")), None).unwrap_err();
        thread::sleep(Duration::from_millis(200));
        assert!(
            !failed_marker.exists(),
            "ordinary failed initialization still terminates its child"
        );
    }

    #[test]
    fn ui_launch_handshake_surfaces_child_startup_errors() {
        parse_ui_launch_handshake(UI_LAUNCH_READY.as_bytes()).unwrap();

        let error = parse_ui_launch_handshake(
            format!("{UI_LAUNCH_ERROR_PREFIX}upgrade the peer package").as_bytes(),
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "upgrade the peer package");
        assert_eq!(
            parse_ui_launch_handshake(b"unknown").unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        let already_running = parse_ui_launch_handshake(
            format!(
                "{UI_LAUNCH_ERROR_PREFIX}{}",
                instance::ApplicationLeaseError::AlreadyRunning
            )
            .as_bytes(),
        )
        .unwrap_err();
        assert_eq!(
            already_running.to_string(),
            instance::ApplicationLeaseError::AlreadyRunning.to_string()
        );
    }

    #[test]
    fn a_device_window_gets_the_remote_handshake_budget() {
        assert!(remote_ui_launch_timeout() > REMOTE_HANDSHAKE_TIMEOUT);
        let mut window = Command::new("cagents-ui");
        window.args(["--device", "build-host", "--device-window-scoped"]);
        assert!(opens_device_window(&window));
        let mut local = Command::new("cagents-ui");
        local.args(["--new-window", "--window", "device-build-host"]);
        assert!(!opens_device_window(&local));
        let mut chosen = Command::new("cagents-ui");
        chosen.args(["--device", "local", "--window", "work"]);
        assert!(!opens_device_window(&chosen));
        assert!(may_start_daemon(&local));
        assert!(may_start_daemon(&chosen));
        assert!(!may_start_daemon(&window));
        // An update that opens windows again goes back if they don't come up.
        local.arg(instance::RESTORE_EXISTING_ONLY_ARGUMENT);
        assert!(!may_start_daemon(&local));
    }
}
