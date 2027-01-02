use cagents_ui::ui_controls::CommonAction;
use std::io::IsTerminal;
use std::os::unix::process::CommandExt;

use cagents::instance::ui_options::{Options, parse};
use cagents::instance::{
    CONFIRM_DAEMON_STOP_MODE as CONFIRM_DAEMON_STOP, DEVICE_RECONNECT_MODE as DEVICE_RECONNECT,
    STARTUP_ERROR_MODE as STARTUP_ERROR, STARTUP_UPDATE_MODE as STARTUP_UPDATE,
    STARTUP_WAIT_MODE as STARTUP_WAIT,
};
use cagents::window_words::{Facts, Inherited, Program, Word};
use cagents_ui::take_over::{self, Hold, Succession, Words};
use cagents_ui_kit::design::space;
use cosmic::{Core, app::cosmic::Cosmic, iced};

// The hot-reload root compiles this file with the application's modules, tests
// included, so the refusal doesn't belong there.
#[cfg(all(test, not(feature = "hot-reload")))]
cagents::refuse_filtered_test_run!();

const PRODUCT: &str = "cagents-ui";
const DEFAULT_LOG_FILTER: &str = "cagents=info,warn";
/// argv has a hard size limit and a dialog cannot show a novel either.
const MAX_REPORTED_ERROR_BYTES: usize = 2048;

/// Why a window didn't open, as far as it changes what its dialog advises.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StartupTrouble {
    Failed,
    /// The daemon had not finished starting when the window stopped waiting:
    /// nothing failed, and Retry waits for it again.
    StillStarting,
    /// A daemon or window of another login session has the saved work.
    OpenElsewhere,
    /// The disk had no room for what opening it writes.
    DiskFull,
    /// Only a newer release can use what is saved here.
    NewerStore,
    /// An update stopped partway, and no daemon starts until it is abandoned.
    UpdateInterrupted,
    /// The same of an update from before a restart, unless another computer
    /// that shares the data is still at it: nothing here can tell which.
    UpdateFromAnotherBoot,
}

impl StartupTrouble {
    const ALL: [Self; 7] = [
        Self::Failed,
        Self::StillStarting,
        Self::OpenElsewhere,
        Self::DiskFull,
        Self::NewerStore,
        Self::UpdateInterrupted,
        Self::UpdateFromAnotherBoot,
    ];

    fn of(error: &(dyn std::error::Error + 'static)) -> Self {
        if cagents::terminal_ipc::says_disk_is_full(&error.to_string()) {
            Self::DiskFull
        } else if cagents::instance::state_claim::state_in_use(error)
            .is_some_and(cagents::instance::state_claim::StateInUse::served_elsewhere)
        {
            Self::OpenElsewhere
        } else if let Some(trouble) = Self::of_start(error) {
            trouble
        } else if cagents::instance::is_daemon_still_starting(error) {
            Self::StillStarting
        } else {
            Self::Failed
        }
    }

    /// The trouble that kept the background service from starting, if it was
    /// named.
    fn of_start(error: &(dyn std::error::Error + 'static)) -> Option<Self> {
        use cagents::terminal::HostedTerminalStartError;
        std::iter::successors(Some(error), |&error| error.source()).find_map(|error| {
            match error.downcast_ref::<HostedTerminalStartError>()? {
                HostedTerminalStartError::NewerStore => Some(Self::NewerStore),
                HostedTerminalStartError::UpdateInterrupted => Some(Self::UpdateInterrupted),
                HostedTerminalStartError::UpdateFromAnotherBoot => {
                    Some(Self::UpdateFromAnotherBoot)
                }
                _ => None,
            }
        })
    }

    /// How the failing process names it to the dialog's.
    fn argument(self) -> &'static str {
        match self {
            Self::Failed => "--failed",
            Self::StillStarting => "--still-starting",
            Self::OpenElsewhere => "--open-elsewhere",
            Self::DiskFull => "--disk-full",
            Self::NewerStore => "--newer-store",
            Self::UpdateInterrupted => "--update-interrupted",
            Self::UpdateFromAnotherBoot => "--update-from-another-boot",
        }
    }

    /// The trouble that `argument` names.
    fn named(argument: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|trouble| trouble.argument() == argument)
    }

    /// What the dialog's main button does about it.
    fn action(self) -> &'static str {
        match self {
            Self::UpdateInterrupted | Self::UpdateFromAnotherBoot => "Open cagents",
            _ => CommonAction::TryAgain.label(),
        }
    }

    /// The dialog's title, what happened and what to do about it.
    fn words(self, message: &str) -> (&'static str, String, Vec<&'static str>) {
        match self {
            Self::Failed => (
                "cagents could not start",
                message.to_owned(),
                vec![
                    "Press Try again to start cagents once more. Close leaves no window open.",
                    "If it keeps happening, report it with this message and what cagents diagnostics prints in a terminal. That includes your home folder's path, but no project names or chats.",
                ],
            ),
            Self::StillStarting => (
                "cagents is taking longer than usual to start",
                sentence(message),
                vec!["Press Try again to wait for it once more. Close leaves no window open."],
            ),
            Self::OpenElsewhere => (
                "cagents is already open in another session",
                message.to_owned(),
                vec!["Press Try again to look once more. Close leaves no window open."],
            ),
            Self::DiskFull => (
                "cagents needs some disk space to open",
                cagents::terminal_ipc::DISK_FULL.to_owned(),
                vec![
                    "Everything saved so far is kept, and opens again once there is space.",
                ],
            ),
            Self::NewerStore => (
                "cagents has to be updated to open",
                "A newer version of cagents saved your projects and chats, and this version can't open them. Nothing was changed.".to_owned(),
                vec!["Install the latest version of cagents, then press Try again."],
            ),
            Self::UpdateInterrupted => (
                "An update was interrupted",
                "cagents stopped while an update was reopening your chats. Your projects and chats are kept.".to_owned(),
                vec![
                    "Open cagents sets the update aside. Chats are under Resume chat in the + menu. Terminals that were running may need to be started again.",
                ],
            ),
            Self::UpdateFromAnotherBoot => (
                "An update was interrupted",
                "This happened before this computer last restarted, or on another computer that uses the same cagents data folder. Your projects and chats are kept.".to_owned(),
                vec![
                    "If another computer uses that folder, close cagents there first. It may still be updating.",
                    "Open cagents sets the update aside. Chats are under Resume chat in the + menu. Terminals that were running need to be started again.",
                    // After an update from 0.2.19, which kept no stops, all of
                    // them wait for the person, and not every chat says so.
                    "Agents that were cut off go on by themselves or wait for you.",
                ],
            ),
        }
    }
}
/// Opens the standalone native component gallery window for design-system
/// visual checks (`cagents-ui --component-gallery [--theme <key>]`).
const COMPONENT_GALLERY: &str = "--component-gallery";
/// A daemon admission this long is worth explaining. Shorter ones pass for
/// ordinary startup, as when this window starts the daemon itself.
const STARTUP_WAIT_NOTICE_DELAY: std::time::Duration = std::time::Duration::from_secs(2);
const STARTUP_WAIT_UPDATE: &str = "--update";
const STARTUP_WAIT_DEVICE: &str = "--device";

cagents::stamp_version!();

/// Whether a display is named for this process. Only Linux has sessions
/// without one that can still start programs, such as a login over SSH.
fn has_desktop() -> bool {
    !cfg!(target_os = "linux")
        || ["WAYLAND_DISPLAY", "WAYLAND_SOCKET", "DISPLAY"]
            .iter()
            .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()))
}

pub(crate) fn main() -> std::process::ExitCode {
    main_with_before_start(|| Ok(()))
}

/// Development hosts may prepare a replacement after argv and helper modes
/// settle. Production startup delegates a no-op and keeps the same behavior.
pub(crate) fn main_with_before_start(
    before_start: impl FnOnce() -> Result<(), Box<dyn std::error::Error>>,
) -> std::process::ExitCode {
    // Before anything else opens a descriptor that could have the number of
    // one that was handed over.
    // SAFETY: first statements of main, before any thread exists.
    let inherited = unsafe { Inherited::take() };
    // SAFETY: as above.
    unsafe {
        cagents::account::detach_inherited_selections();
        cagents::agent::detach_session_environment();
    }
    // Before any mode dispatch. A starting window refuses beside any process
    // still named `cagents-ui`. The helper modes never take the window lease,
    // so they would not otherwise rename themselves, and a window refused at
    // an update fence keeps the old name until it exits. Best effort: a
    // window repeats this when it takes the lease and reports failure there.
    let _ = cagents::instance::mark_lease_capable_process();
    if let Some(code) = cagents::file_read::hook() {
        return code;
    }
    // The document render helper answers before anything else exists. Its
    // stdout is a binary page frame, so a tracing subscriber, a panic hook
    // writing a crash record, the window lease or the launcher handshake
    // putting a single line there would corrupt the page the reader is
    // waiting for. The scrolling viewer keeps this process for later pages.
    if let Some(code) = cagents_ui::document_render::hook() {
        return code;
    }
    cagents_ui_kit::installed_fonts::install();
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    // The standalone dialogs write their result to stdout and the tray shows
    // that text verbatim. They inherit the launcher handshake variable from
    // the daemon that spawned them, so the startup protocol must stay off
    // here: otherwise a "ready"/"error: ..." line lands inside the status the
    // user reads as the outcome of their shutdown request.
    let standalone = arguments.first().is_some_and(|argument| {
        argument == CONFIRM_DAEMON_STOP
            || argument == DEVICE_RECONNECT
            || argument == STARTUP_ERROR
            || argument == STARTUP_UPDATE
            || argument == STARTUP_WAIT
            || argument == COMPONENT_GALLERY
    });
    if arguments.first().map(String::as_str) == Some(cagents::instance::WATCH_WINDOW_MODE) {
        cagents::instance::install_panic_hook(PRODUCT);
        cagents::instance::install_tracing(PRODUCT, DEFAULT_LOG_FILTER);
        return report(watch_window(inherited, &arguments[1..]));
    }
    if standalone {
        cagents::instance::install_panic_hook(PRODUCT);
        cagents::instance::install_tracing(PRODUCT, DEFAULT_LOG_FILTER);
        return report(run_internal(&arguments));
    }
    // A rate limit this window meets pauses the daemon and the agents on
    // the account too, and theirs pause this window.
    cagents::github::polling::share_cooldowns();
    // A window's sessions to devices go through SSH connections it shares
    // with the user's other windows, and it may start them.
    cagents::device::lead_shared_ssh_masters();

    // A fixture seed writes this window's store and exits; it opens no window.
    if arguments.first().map(String::as_str) == Some(cagents_fixture_workspace::SEED_FLAG) {
        return match seed_fixture_window(&arguments[1..]) {
            Ok(summary) => {
                println!("{summary}");
                std::process::ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("{PRODUCT}: {error}");
                std::process::ExitCode::FAILURE
            }
        };
    }

    if arguments == [cagents::update::UI_FIRST_FRAME_PROBE] {
        return report(probe_first_frame());
    }

    // Argv is settled before the handshake below is armed. A mistyped flag is
    // a shell mistake, not a startup failure: routing it through
    // `report_startup_failure` answered the launcher with an error and, on a
    // redirected stderr, opened a detached dialog for a typo.
    let options = match parse(&arguments) {
        Ok(Some(options)) => options,
        Ok(None) => return std::process::ExitCode::SUCCESS,
        Err(error) => return report(Err(error)),
    };
    #[cfg(target_os = "linux")]
    if inherited.wayland.is_none() && inherited.words.is_none() {
        // SAFETY: no thread has been started yet.
        unsafe { cagents_ui::window_keeper::become_keeper(&arguments, &inherited) };
    }
    #[cfg(target_os = "macos")]
    if let Err(error) = cagents::instance::connect_ui_launcher() {
        return report(Err(error.into()));
    }
    if let Err(error) = before_start() {
        return report(Err(error));
    }
    // SAFETY: no thread has been started yet.
    let ask_login_shell_again = unsafe { cagents::account::probe::login_path::adopt_in_window() };

    // Diagnostics come before every other statement. The startup sequence
    // below - window lease, session store, activation socket, daemon launch,
    // checkpoint restore - is exactly the region whose failures used to be
    // unobservable, because the subscriber was installed after it.
    cagents::instance::install_panic_hook(PRODUCT);
    cagents::instance::install_tracing(PRODUCT, DEFAULT_LOG_FILTER);
    tracing::info!(version = cagents::version(), "starting cagents-ui");
    // The sidebar reads a worktree's status after each edit in it, and the
    // Repository pane after each change it shows.
    cagents::repository::PrivateIndexes::enable();

    let main_thread = std::thread::current().id();
    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic| {
        // Text that made the shaper panic is drawn another way: no crash, and
        // nothing the launcher waiting for this window should hear of.
        if cosmic::iced::advanced::graphics::text::cosmic_text::is_containing_panics() {
            let _recovered = cagents::instance::recovered_panic_scope();
            previous_hook(panic);
            return;
        }
        // The launcher is blocked reading the startup handshake; a main-thread
        // panic has to release it before this process dies. The crash record
        // itself is written by the hook installed above, which runs next.
        if std::thread::current().id() == main_thread {
            let _ = cagents::instance::report_ui_startup(&Err(if has_desktop() {
                format!("UI initialization failed: {panic}")
            } else {
                "there is no desktop to open a window on. Open cagents from a terminal in your \
                 graphical session; over SSH, use the other commands in `cagents --help`"
                    .to_owned()
            }));
        }
        previous_hook(panic);
    }));

    #[cfg(target_os = "linux")]
    let browser_cleanup = cagents_ui::browser::ProcessShutdown;
    let send_diagnostics = cagents::diagnostics::start_chat_send_writer()
        .inspect_err(|_| eprintln!("{PRODUCT}: chat send diagnostics are unavailable"))
        .ok();
    if let Some(ask) = ask_login_shell_again {
        std::thread::spawn(ask);
    }
    let caller_reports_startup_failure = options.caller_reports_startup_failure;
    let result = run(options, inherited, false);
    drop(send_diagnostics);
    if let Err(error) = &result
        && let Some(take_over::Told(why)) = error.downcast_ref()
    {
        tracing::warn!(%error, "this program can't have the window");
        // Any other status counts as a crash of this version.
        return if why.is::<take_over::Unreached>() {
            std::process::ExitCode::SUCCESS
        } else {
            std::process::ExitCode::FAILURE
        };
    }
    // Whatever ended startup explains itself from here; the wait is over.
    cagents::instance::dismiss_startup_wait_notice();
    #[cfg(target_os = "linux")]
    if result.is_err() && cagents_ui::window_keeper::is_gone() {
        tracing::error!("the window's keeper ended; opening the window without one");
        drop(browser_cleanup);
        let error = cagents_ui::window_keeper::go_on_alone(&arguments);
        tracing::error!(%error, "could not open the window again");
    }
    match &result {
        Err(error) if cagents::instance::is_update_in_progress(error.as_ref()) => {
            // Expected coordinator ownership is not a crash. Preserve the
            // original public launch context in a capability-free payload.
            if let Ok(Some(options)) = parse(&arguments)
                && options.restore_policy != cagents::instance::WindowRestorePolicy::ExistingOnly
            {
                let request = cagents_ui::startup_window::Request::new(
                    options.new_window,
                    options.slot.map(str::to_owned),
                    options.source.map(str::to_owned),
                    options.device.map(str::to_owned),
                    options.device_window_scoped,
                );
                match request {
                    Ok(request) if spawn_startup_update_dialog(&request).is_ok() => (),
                    _ => tracing::error!("could not open the update progress window"),
                }
            }
            let _ = cagents::instance::report_ui_startup(&Err("an update is in progress".into()));
        }
        // The window was already on screen, so this ended a running app, not
        // its startup: no startup dialog, and a message saying what happened.
        Err(error) if cagents::instance::ui_window_opened() => {
            let reason = cagents_ui::window_system::stopped_reason(error.as_ref());
            tracing::error!(error = reason, "cagents-ui stopped");
            // Answers a launcher still waiting on the startup gate; a no-op
            // once the gate has reported.
            let _ = cagents::instance::report_ui_startup(&Err(format!("stopped: {reason}")));
            return report(Err(format!("stopped: {reason}").into()));
        }
        Err(error) => report_startup_failure(
            error.as_ref(),
            StartupTrouble::of(error.as_ref()),
            caller_reports_startup_failure,
        ),
        // The window reports readiness from its first frame, so reaching here
        // with the handshake unclaimed means no window ever opened.
        Ok(()) => {
            let _ = cagents::instance::report_ui_startup(&Err(
                "UI exited before opening its window".into(),
            ));
        }
    }
    report(result)
}

/// Returning `Result` from `main` renders the error with `Debug`, which quotes
/// the message and escapes its newlines; usage text came out as one line of
/// literal `\n`. Every failure here is a message meant for a person to read.
fn report(result: Result<(), Box<dyn std::error::Error>>) -> std::process::ExitCode {
    cagents::diagnostics::record(cagents::diagnostics::Event::Exit {
        success: result.is_ok(),
    });
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{PRODUCT}: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

/// Makes a startup failure observable. Panics were already durable; an
/// ordinary `Err` was reported only down a pipe whose reader prints it into a
/// stderr the desktop session discards.
fn report_startup_failure(
    error: &(dyn std::error::Error + 'static),
    trouble: StartupTrouble,
    reported_by_caller: bool,
) {
    let message = error.to_string();
    let message = truncated(&message);
    tracing::error!(error = message, "cagents-ui startup failed");
    cagents::instance::report_startup_failure();
    // "Already running" is not a failure the user must be shown: the launcher
    // resolves it by activating the window that already exists.
    let already_running =
        message == cagents::instance::ApplicationLeaseError::AlreadyRunning.to_string();
    // A terminal run already prints the error. A desktop launch has none, so
    // without this the user double-clicks the icon and nothing happens.
    if !already_running
        && !reported_by_caller
        && !std::io::stderr().is_terminal()
        && cagents::instance::window_restore_policy()
            != cagents::instance::WindowRestorePolicy::ExistingOnly
    {
        // A device window explains itself as a switch to it would, rather
        // than with a dialog whose Retry opens this computer's window.
        let _ = match DEVICE_WINDOW.get() {
            Some((device, slot)) => {
                spawn_device_reconnect(&cagents_ui::app::DeviceReconnectRequest {
                    device: device.clone(),
                    slot: slot.clone(),
                    reason: within_bytes(message, MAX_RECONNECT_REASON_BYTES).to_owned(),
                    reachability: error
                        .downcast_ref::<std::io::Error>()
                        .and_then(cagents::device::reachability_kind),
                    answered: DEVICE_ANSWERED.load(std::sync::atomic::Ordering::Relaxed),
                })
            }
            None => spawn_startup_error_dialog(message, trouble),
        };
    }
    // Reported last: the launcher kills this process as soon as it reads a
    // handshake error, so the dialog has to be detached before then.
    let _ = cagents::instance::report_ui_startup_failure(error, message);
}

/// An error message, which starts in lower case, as a sentence of its own.
fn sentence(message: &str) -> String {
    let mut characters = message.chars();
    characters.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(characters).collect::<String>() + "."
    })
}

/// What the reconnect screen accepts of a reason, in bytes. Its payload
/// limit allows for every byte of it escaped.
const MAX_RECONNECT_REASON_BYTES: usize = 2048;
const MAX_RECONNECT_PAYLOAD_BYTES: usize = 6 * MAX_RECONNECT_REASON_BYTES + 1024;

/// At most `limit` bytes of `text`, ending on a character boundary.
fn within_bytes(text: &str, limit: usize) -> &str {
    let mut end = text.len().min(limit);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn truncated(message: &str) -> &str {
    match message.char_indices().nth(MAX_REPORTED_ERROR_BYTES) {
        Some((end, _)) => &message[..end],
        None => message,
    }
}

/// The device and slot of this window, when it is a device window, known
/// before it connects so that a failure to connect can say which.
static DEVICE_WINDOW: std::sync::OnceLock<(String, String)> = std::sync::OnceLock::new();

/// Whether that device has answered this process.
static DEVICE_ANSWERED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn spawn_device_reconnect(
    request: &cagents_ui::app::DeviceReconnectRequest,
) -> std::io::Result<()> {
    let payload = serde_json::to_string(request).map_err(std::io::Error::other)?;
    cagents::descriptor_limit::companion(cagents::process::current_executable()?)
        .args([DEVICE_RECONNECT, &payload])
        .env_remove(cagents::instance::UI_LAUNCH_HANDSHAKE_ENV)
        .env_remove(cagents::instance::UI_LAUNCH_RECOVERY_PROGRESS_ENV)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .process_group(0)
        .spawn()
        .map(|_| ())
}

/// Re-runs this executable as a detached dialog. The failing process cannot
/// show the dialog itself: it must answer the launcher's handshake, and the
/// launcher kills it the moment that answer is an error.
fn spawn_startup_error_dialog(message: &str, trouble: StartupTrouble) -> std::io::Result<()> {
    let mut command = cagents::descriptor_limit::companion(cagents::process::current_executable()?);
    command
        .arg(STARTUP_ERROR)
        .arg(message)
        .arg(trouble.argument());
    command
        .env_remove(cagents::instance::UI_LAUNCH_HANDSHAKE_ENV)
        .env_remove(cagents::instance::UI_LAUNCH_RECOVERY_PROGRESS_ENV)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .process_group(0)
        .spawn()
        .map(|_| ())
}

/// Explain what needs to finish before the workspace can open.
fn spawn_startup_wait_notice(kind: StartupWaitKind) -> std::io::Result<std::process::Child> {
    let executable = cagents::process::current_executable()?;
    let kind = match &kind {
        StartupWaitKind::Daemon => vec![],
        StartupWaitKind::Update => vec![STARTUP_WAIT_UPDATE],
        StartupWaitKind::Device(name) => vec![STARTUP_WAIT_DEVICE, name.as_str()],
        StartupWaitKind::Closing => vec![cagents::instance::STARTUP_WAIT_CLOSING],
    };
    cagents::instance::spawn_startup_wait_notice(&executable, &kind)
}

/// Ends this process with SIGTERM once the process that started it exits, as
/// Linux's parent death signal does. A kqueue watches the parent's exit, and
/// checking that the parent is unchanged after registering rules out watching
/// a later process that reused its pid. Darwin has no subreapers, so a parent
/// of launchd (pid 1) means the window that started this one already exited.
#[cfg(target_os = "macos")]
fn end_with_parent() -> std::io::Result<()> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    // SAFETY: getppid has no preconditions and no failure state.
    let parent = unsafe { libc::getppid() };
    if parent == 1 {
        return Err(std::io::Error::other("the waiting window has exited"));
    }
    // SAFETY: kqueue takes no arguments and returns a new descriptor or -1.
    let raw = unsafe { libc::kqueue() };
    if raw < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: a successful kqueue returned a fresh descriptor owned here.
    let queue = unsafe { OwnedFd::from_raw_fd(raw) };
    // SAFETY: F_SETFD takes an integer flag, on the descriptor owned above.
    if unsafe { libc::fcntl(queue.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
        return Err(std::io::Error::last_os_error());
    }
    let change = libc::kevent {
        ident: parent as libc::uintptr_t,
        filter: libc::EVFILT_PROC,
        flags: libc::EV_ADD | libc::EV_ONESHOT,
        fflags: libc::NOTE_EXIT,
        data: 0,
        udata: std::ptr::null_mut(),
    };
    // SAFETY: one change record that lives for the call, and no output.
    if unsafe {
        libc::kevent(
            queue.as_raw_fd(),
            &change,
            1,
            std::ptr::null_mut(),
            0,
            std::ptr::null(),
        )
    } == -1
    {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: getppid has no preconditions and no failure state.
    if unsafe { libc::getppid() } != parent {
        return Err(std::io::Error::other("the waiting window has exited"));
    }
    std::thread::Builder::new()
        .name("cagents-ui-parent".into())
        .spawn(move || {
            // SAFETY: an all-zero kevent is a valid output record.
            let mut event: libc::kevent = unsafe { std::mem::zeroed() };
            loop {
                // SAFETY: one output record that lives for the call, and a
                // null timeout waits for the parent's exit.
                let count = unsafe {
                    libc::kevent(
                        queue.as_raw_fd(),
                        std::ptr::null(),
                        0,
                        &mut event,
                        1,
                        std::ptr::null(),
                    )
                };
                // A watch that fails can no longer tell; end the notice too.
                if count != -1
                    || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted
                {
                    break;
                }
            }
            // SAFETY: signalling this process takes scalar arguments only.
            unsafe { libc::kill(libc::getpid(), libc::SIGTERM) };
        })?;
    Ok(())
}

fn spawn_startup_update_dialog(
    request: &cagents_ui::startup_window::Request,
) -> std::io::Result<()> {
    let payload = serde_json::to_string(request).map_err(std::io::Error::other)?;
    cagents::descriptor_limit::companion(cagents::process::current_executable()?)
        .args([STARTUP_UPDATE, &payload])
        .env_remove(cagents::instance::UI_LAUNCH_HANDSHAKE_ENV)
        .env_remove(cagents::instance::UI_LAUNCH_RECOVERY_PROGRESS_ENV)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .process_group(0)
        .spawn()
        .map(|_| ())
}

/// The standalone modes cagents spawns for itself. They must not touch the
/// window lease, the session store, or the launcher handshake.
fn run_internal(arguments: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    if arguments.first().map(String::as_str) == Some(COMPONENT_GALLERY) {
        return run_component_gallery(&arguments[1..]);
    }
    let mut arguments = arguments.iter().map(String::as_str).peekable();
    if arguments.peek() == Some(&STARTUP_UPDATE) {
        arguments.next();
        let payload = arguments.next().ok_or("missing startup update context")?;
        if payload.len() > 4096 || arguments.next().is_some() {
            return Err("invalid startup update context".into());
        }
        let request: cagents_ui::startup_window::Request = serde_json::from_str(payload)?;
        return cagents_ui::startup_window::run(request);
    }
    if arguments.peek() == Some(&DEVICE_RECONNECT) {
        arguments.next();
        let payload = arguments.next().ok_or("missing device window context")?;
        if payload.len() > MAX_RECONNECT_PAYLOAD_BYTES || arguments.next().is_some() {
            return Err("invalid device window context".into());
        }
        let request: cagents_ui::app::DeviceReconnectRequest = serde_json::from_str(payload)?;
        return cagents_ui::app::run_device_reconnect(request);
    }
    if arguments.peek() == Some(&STARTUP_WAIT) {
        arguments.next();
        let kind = if arguments.next_if_eq(&STARTUP_WAIT_UPDATE).is_some() {
            StartupWaitKind::Update
        } else if arguments
            .next_if_eq(&cagents::instance::STARTUP_WAIT_CLOSING)
            .is_some()
        {
            StartupWaitKind::Closing
        } else if arguments.next_if_eq(&STARTUP_WAIT_DEVICE).is_some() {
            let name = arguments.next().ok_or("missing device name")?;
            cagents::device::validate_name(name)?;
            StartupWaitKind::Device(name.to_owned())
        } else {
            StartupWaitKind::Daemon
        };
        if arguments.next().is_some() {
            return Err("invalid startup wait arguments".into());
        }
        #[cfg(target_os = "macos")]
        end_with_parent()?;
        return run_startup_wait_notice(kind);
    }
    if arguments.peek() == Some(&CONFIRM_DAEMON_STOP) {
        arguments.next();
        let payload = arguments
            .next()
            .ok_or("missing shutdown confirmation capability")?;
        if payload.len() > 4096 || arguments.next().is_some() {
            return Err("invalid shutdown confirmation capability arguments".into());
        }
        let capability: cagents::terminal::ipc::ShutdownCapability = serde_json::from_str(payload)?;
        return cagents_ui::app::run_daemon_stop_confirmation(capability);
    }
    arguments.next();
    let message = arguments.next().ok_or("missing startup error message")?;
    // Without a word for it, as from an earlier version, it is a failure.
    let named = arguments
        .peek()
        .and_then(|argument| StartupTrouble::named(argument));
    if named.is_some() {
        arguments.next();
    }
    let trouble = named.unwrap_or(StartupTrouble::Failed);
    if arguments.next().is_some() {
        return Err("invalid startup error arguments".into());
    }
    run_startup_error_dialog(message, trouble)
}

/// `--development-seed-workspace PLAN [--window SLOT]
/// [--workspace-model-identity UUID]`; see docs/fixture-workspace.md.
fn seed_fixture_window(arguments: &[String]) -> Result<String, String> {
    let mut arguments = arguments.iter().map(String::as_str);
    let plan = arguments.next().ok_or("missing fixture plan path")?;
    let mut slot = cagents::instance::PRIMARY_WINDOW;
    let mut identity = None;
    while let Some(argument) = arguments.next() {
        match argument {
            "--window" => slot = arguments.next().ok_or("missing window name")?,
            "--workspace-model-identity" => {
                let value = arguments.next().ok_or("missing workspace model identity")?;
                identity = Some(
                    value
                        .parse::<uuid::Uuid>()
                        .map_err(|error| format!("invalid workspace model identity: {error}"))?,
                );
            }
            _ => return Err(format!("unknown fixture seed argument: {argument}")),
        }
    }
    cagents_ui::app::seed_fixture_window(std::path::Path::new(plan), slot, identity)
}

/// Connects to the selected device, if any. Reaching it can take a while,
/// so a window nobody else is waiting on says it is connecting.
fn prepare_device(caller_reports_startup_failure: bool) -> std::io::Result<()> {
    let Some(device) = cagents::device::selected() else {
        return Ok(());
    };
    if caller_reports_startup_failure {
        return cagents::device::prepare();
    }
    with_wait_notice(
        StartupWaitKind::Device(device.name.clone()),
        cagents::device::prepare,
    )
    .unwrap_or_else(|| Err(std::io::Error::other("connecting to the device panicked")))
}

/// Whether startup finishes a package upgrade before opening this window. A
/// program taking a window over already follows its own version's service, and
/// must not show a wait notice before it has the window.
fn finishes_package_upgrade(
    fixture: bool,
    first_frame_probe: bool,
    takes_over: bool,
    remote: bool,
    restore_policy: cagents::instance::WindowRestorePolicy,
) -> bool {
    !fixture
        && !first_frame_probe
        && !takes_over
        && !remote
        && restore_policy != cagents::instance::WindowRestorePolicy::ExistingOnly
}

/// Replaces a version that a package manager put this one over, whose service
/// and windows may still be running.
fn finish_package_upgrade() -> Result<(), Box<dyn std::error::Error>> {
    with_wait_notice(
        StartupWaitKind::Update,
        cagents::update::finish_package_upgrade,
    )
    .ok_or("switching to the installed version panicked")??;
    Ok(())
}

/// What `work` returns, or `None` if it panicked. If it takes a while, a
/// notice says what the window waits for.
fn with_wait_notice<T: Send>(kind: StartupWaitKind, work: impl FnOnce() -> T + Send) -> Option<T> {
    std::thread::scope(|scope| {
        let (done, finished) = std::sync::mpsc::channel();
        let working = scope.spawn(move || {
            let result = work();
            let _ = done.send(());
            result
        });
        if finished.recv_timeout(STARTUP_WAIT_NOTICE_DELAY)
            == Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        {
            // Shown from this thread, which outlives startup: the notice
            // ends with the thread that started it.
            show_startup_wait_notice(kind);
        }
        working.join().ok()
    })
}

fn probe_first_frame() -> Result<(), Box<dyn std::error::Error>> {
    use std::io::Write;

    cagents_ui::update::startup::validate_probe_environment()?;
    // The shell calls this after successful presentation. Window creation and
    // RedrawRequested can both happen before the renderer has produced a frame.
    iced::runtime::frame::observe(|_| {
        let mut output = std::io::stdout().lock();
        let written = output
            .write_all(cagents::update::UI_FIRST_FRAME_RECEIPT.as_bytes())
            .and_then(|()| output.flush());
        // All stores are disposable, and this process has no hosted work.
        std::process::exit(i32::from(written.is_err()));
    });
    let options = parse(&[])?.expect("default window options");
    run(options, Inherited::default(), true)?;
    Err("UI exited before presenting its first frame".into())
}

/// Sees to the next program of the window that `arguments` open.
fn watch_window(
    inherited: Inherited,
    arguments: &[String],
) -> Result<(), Box<dyn std::error::Error>> {
    let words = inherited.words.ok_or("no window to watch")?;
    let again = Program {
        program: cagents::process::current_executable()?,
        arguments: arguments.to_vec(),
    };
    cagents_ui::window_host::watch(words, &again, inherited.tried);
    Ok(())
}

fn run(
    options: Options<'_>,
    inherited: Inherited,
    first_frame_probe: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let host = match &inherited.words {
        Some(words) => Some(cagents::window_words::on(words.try_clone()?)?.0),
        None => None,
    };
    let takes_over = options.take_over;
    open(options, inherited, first_frame_probe).map_err(|error| {
        // A keeper has no window yet that would go on without its first
        // program, so the person has to hear of that one.
        let host = host.filter(|_| takes_over);
        // `Cant` would be held against this version, and a host does nothing
        // on `Failed`, but there has to be one that has the window.
        let word = if error.is::<take_over::Unreached>() {
            Word::Failed
        } else {
            Word::Cant
        };
        let told = error.is::<take_over::NotOurs>()
            || host.is_some_and(|host| host.say(word(error.to_string())).is_ok());
        if told && !cagents::instance::ui_window_opened() {
            take_over::Told(error).into()
        } else {
            error
        }
    })
}

/// Opens the window, or takes it over from another program, and runs until it
/// closes.
fn open(
    options: Options<'_>,
    inherited: Inherited,
    first_frame_probe: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let Options {
        new_window,
        slot,
        source,
        device,
        device_window_scoped,
        restore_policy,
        caller_reports_startup_failure,
        take_over: takes_over,
    } = options;
    cagents::instance::initialize_window_restore_policy(restore_policy)?;
    let _device_cleanup = cagents::device::Cleanup;
    cagents::device::select(device)?;
    let remote_new_window = new_window && cagents::device::is_remote();
    let new_window = new_window && !remote_new_window;
    let scoped_slot = if remote_new_window {
        Some(cagents::device::fresh_window_slot())
    } else if device_window_scoped {
        slot.map(str::to_owned)
    } else {
        cagents::device::window_slot(slot)?
    };
    let slot = scoped_slot.as_deref();
    if let (Some(device), Some(slot)) = (cagents::device::selected(), slot) {
        let _ = DEVICE_WINDOW.set((device.name.clone(), slot.to_owned()));
        if let Err(error) = cagents::instance::mark_window_opening(slot) {
            tracing::warn!(%error, slot, "could not mark this window's saved state as in use");
        }
    }
    // A program that takes a window over shows nothing before it has it.
    match prepare_device(caller_reports_startup_failure || takes_over) {
        Err(error) if takes_over => return Err(take_over::Unreached(error).into()),
        prepared => prepared?,
    }
    DEVICE_ANSWERED.store(
        cagents::device::is_remote(),
        std::sync::atomic::Ordering::Relaxed,
    );
    if !first_frame_probe
        && !takes_over
        && !cagents::device::is_remote()
        && let Some(executable) = cagents::control::staged_ui_executable(
            #[cfg(target_os = "macos")]
            &mut || show_startup_wait_notice(StartupWaitKind::Update),
        )?
    {
        #[cfg(target_os = "macos")]
        cagents::instance::dismiss_startup_wait_notice_before_exec();
        // Preserve the original window arguments and any inherited pipe.
        let mut command = std::process::Command::new(executable);
        command.args(std::env::args_os().skip(1));
        inherited.hand_on(&mut command);
        return Err(command.exec().into());
    }
    if let Some(how) = &inherited.crashed {
        tracing::warn!(%how, "this window's program is started again");
    }
    // The program before it in this window ended without having been asked to,
    // and may not be gone yet.
    let follows_another = takes_over || inherited.crashed.is_some() || inherited.tried.is_some();
    // A keeper speaks with every program of its window, also with one that
    // takes nothing over.
    let keeper = inherited.wayland.is_some();
    let mut words = match inherited.words {
        Some(words) if takes_over || keeper => {
            let (speaker, listener) = cagents::window_words::on(words)?;
            Some(Words {
                speaker,
                listener,
                keeper,
            })
        }
        _ if takes_over => return Err("there is no window to take over".into()),
        _ => None,
    };
    #[cfg(target_os = "linux")]
    if let Some(display) = inherited.wayland {
        cagents_ui::window_keeper::draw_behind(display);
    }
    // An application opened from the Dock may hold 256 descriptors, and a
    // process may watch only a twelfth as many directories, which is less than
    // one project has. Linux limits watches on their own. The staged window
    // above raises its own limit, from the one this process was given.
    #[cfg(target_os = "macos")]
    cagents::descriptor_limit::raise();
    let fixture =
        cfg!(feature = "latency-harness") && std::env::var_os("CAGENTS_LATENCY_OUTPUT").is_some();
    // Before this window is one of those that close for it.
    if finishes_package_upgrade(
        fixture,
        first_frame_probe,
        takes_over,
        cagents::device::is_remote(),
        restore_policy,
    ) {
        finish_package_upgrade()?;
    }
    #[cfg(target_os = "linux")]
    let gpu_wake = std::cell::RefCell::new(None);
    let prepare_renderer = || {
        #[cfg(target_os = "linux")]
        if !first_frame_probe {
            *gpu_wake.borrow_mut() = cagents_ui::gpu_wake::start();
            cagents_ui::window_scope::start();
        }
        cagents_ui_kit::installed_fonts::read_ahead();
    };
    if takes_over && !first_frame_probe && !fixture {
        let words = words.ok_or("there is no window to take over")?;
        return run_takeover(TakeoverLaunch {
            words,
            slot: slot.map(str::to_owned),
            source: source.map(str::to_owned),
            device_window_scoped,
            restore_policy,
            tried: inherited.tried,
            crashed: inherited.crashed,
        });
    }
    let (facts, verified_takeover) = match &mut words {
        Some(words) if takes_over => {
            // The window stands still for whatever is only done once it is
            // this program's.
            prepare_renderer();
            let own = take_over::own_tree().ok_or("this program belongs to no version")?;
            let taken = words
                .take(&own)
                .map_err(|error| error as Box<dyn std::error::Error>)?;
            (taken.facts, taken.daemon_verified)
        }
        _ => (Facts::new(), false),
    };
    let startup = (|| -> Result<_, Box<dyn std::error::Error>> {
        let lease = if let (true, Some(slot)) = (follows_another, slot) {
            take_over::lease(slot, take_over::FAILED, verified_takeover)?
        } else {
            let mut notice_shown = false;
            cagents::instance::WindowLease::acquire_waiting(new_window, slot, &mut |waited| {
                if notice_shown || waited < STARTUP_WAIT_NOTICE_DELAY {
                    return;
                }
                notice_shown = true;
                show_startup_wait_notice(StartupWaitKind::Daemon);
            })?
        };
        if !first_frame_probe && let Some(dirs) = cagents::instance::project_dirs() {
            cagents_ui_kit::editor::unsaved::keep_in(dirs.data_dir().join("unsaved-edits"));
        }
        // Otherwise only the process that owns the window starts this.
        if !takes_over {
            prepare_renderer();
        }
        let device_source = if device_window_scoped && source.is_some() {
            source.map(str::to_owned)
        } else {
            cagents::device::window_slot(source)?
        };
        cagents_ui::session::SessionRuntime::initialize_window(
            device_source
                .as_deref()
                .unwrap_or(cagents::instance::PRIMARY_WINDOW),
        )?;
        cagents_ui_kit::ui_trace::startup("window lease taken");
        let (activation_tx, activation_rx) = async_channel::unbounded();
        let listener = cagents::instance::UiActivationListener::bind(activation_tx.clone())?;
        if !fixture && !first_frame_probe {
            if restore_policy == cagents::instance::WindowRestorePolicy::ExistingOnly {
                // A recovery relaunch observes the daemon the coordinator
                // verified; it cannot autostart another one on a lost socket.
                let socket = cagents::terminal_ipc::daemon_socket_path()?;
                cagents::control::ControlClient::connect(&socket)?;
            } else if takes_over {
                // The earlier program's window is still on the screen.
                cagents::terminal::ensure_daemon_ready()?;
            } else {
                with_wait_notice(
                    StartupWaitKind::Daemon,
                    cagents::terminal::ensure_daemon_ready,
                )
                .ok_or("starting the background service panicked")??;
            }
        }
        cagents_ui_kit::ui_trace::startup("daemon ready");
        // Install the signal watcher before opening the window's stores.
        // A signal during restore can then queue shutdown for the event loop.
        let termination = if first_frame_probe {
            None
        } else {
            cagents_ui::termination::TerminationRequests::install()
                .inspect_err(|error| {
                    tracing::warn!(%error, "could not start the UI shutdown signal watcher");
                })
                .ok()
        };
        #[cfg(feature = "development")]
        if let Err(error) = cagents_ui_kit::window_system::lose_graphics_on_signal() {
            tracing::warn!(%error, "SIGUSR2 won't take the graphics device away");
        }
        // Where only a window that is saved already may open, as while an
        // update is undone, or where another program can still go on with
        // them, its files stay as they are.
        let repair = !first_frame_probe
            && !takes_over
            && restore_policy != cagents::instance::WindowRestorePolicy::ExistingOnly;
        let opening = (!first_frame_probe && !fixture)
            .then(cagents_ui::session::SessionRuntime::default_database_path)
            .and_then(Result::ok)
            .and_then(|database| {
                cagents_ui::app::Opening::of(&database)
                    .inspect_err(|error| {
                        tracing::warn!(%error, "could not mark this window as opening");
                    })
                    .ok()
            });
        let restored = cagents_ui::app::Cagents::load_startup(
            first_frame_probe,
            repair,
            repair
                && opening
                    .as_ref()
                    .is_some_and(cagents_ui::app::Opening::keeps_stopping),
        );
        if restored.is_err()
            && let Some(opening) = &opening
        {
            opening.over();
        }
        let mut restored = restored?;
        // One that was opened to be new was on no device before.
        if repair && !new_window && !cagents::device::is_remote() {
            restored.note_lost_placement(slot.unwrap_or(cagents::instance::PRIMARY_WINDOW));
        }
        cagents_ui_kit::ui_trace::startup("workspace read");
        Ok((
            Hold::of(lease, listener, activation_tx),
            activation_rx,
            restored,
            termination,
            opening,
        ))
    })();
    let (hold, activation_rx, mut restored, termination, opening) = startup?;
    cagents_ui_kit::design::set_typography(restored.typography());
    // Outlives the application, which writes to the window's stores as it ends.
    let hold = std::sync::Arc::new(hold);
    let host = words.as_ref().map(|words| words.speaker.clone());
    let release_writes = std::cell::RefCell::new(if takes_over && host.is_some() {
        restored.hold_session_writes()
    } else {
        None
    });
    if cagents_ui::app::window_of(&facts).is_some_and(|window| !window.focused) {
        iced::window::open_in_background();
    }
    if !first_frame_probe && !fixture {
        restored.succession = Some(Succession::of(
            std::sync::Arc::clone(&hold),
            opening.clone(),
            inherited.tried,
            inherited.crashed,
            words,
            facts,
            None,
        )?);
    }
    let restored = std::cell::RefCell::new(Some(restored));
    let shown = std::cell::RefCell::new(opening.clone());

    // The pinned COSMIC run helper does not wire its scale_factor callback
    // into iced. Build the daemon through the public shell API so interface
    // scaling changes the actual viewport, not only Core's preference.
    type Shell = Cosmic<cagents_ui::app::Cagents>;
    cagents_ui_kit::ui_trace::install(env!("CAGENTS_UI_OPT_LEVEL") != "0");
    cosmic::icon_theme::set_default(cosmic::config::icon_theme());
    let app_id = if first_frame_probe {
        "dev.cagents.Cagents.StartupProbe"
    } else {
        cagents::instance::APPLICATION_ID
    };
    let settings = iced::Settings {
        id: Some(app_id.to_owned()),
        default_font: cagents_ui_kit::design::interface_font(),
        default_text_size: iced::Pixels(cagents_ui_kit::design::text_body() + 1.0),
        antialiasing: true,
        is_daemon: false,
        request_resize_events: false,
        ..iced::Settings::default()
    };
    let ended = iced::daemon(
        move || {
            let startup = restored.borrow_mut().take().expect("UI initialized once");
            let window_settings = startup.placed(iced::window::Settings {
                size: iced::Size::new(1440.0, 900.0),
                min_size: Some(iced::Size::new(900.0, 600.0)),
                // AppKit keeps its titlebar, transparent over the
                // client-drawn header, so the traffic lights, the window's
                // shadow and its rounded corners are its own; the application
                // leaves room for the lights and hides its own controls.
                decorations: cfg!(target_os = "macos"),
                transparent: cagents_ui::window_system::main_window_transparent(),
                resize_border: cagents_ui_kit::design::WINDOW_RESIZE_BORDER as u32,
                exit_on_close_request: false,
                // The window it takes the place of stays in sight until this
                // one has something to show.
                visible: !takes_over,
                // The startup task runs alongside window creation. Supply the
                // icon here so no update can be dropped before the window opens.
                icon: Some(cagents_ui::app::application_window_icon()),
                // Wayland's app ID and X11's class name the window's desktop
                // entry; a macOS window belongs to its application bundle.
                #[cfg(target_os = "linux")]
                platform_specific: iced::window::PlatformSpecific {
                    application_id: app_id.to_owned(),
                    ..Default::default()
                },
                #[cfg(target_os = "macos")]
                platform_specific: iced::window::PlatformSpecific {
                    title_hidden: true,
                    titlebar_transparent: true,
                    fullsize_content_view: true,
                },
                ..iced::window::Settings::default()
            });
            // On macOS, a window taking over starts hidden until its first
            // frame presents; asking AppKit for full screen before it is
            // visible fails, so succession enters native full screen once the
            // window is shown and the previous process has exited.
            let mode = if window_settings.fullscreen && !cfg!(target_os = "macos") {
                iced::window::Mode::Fullscreen
            } else {
                iced::window::Mode::Windowed
            };
            let (window, open) = iced::window::open(window_settings);
            let release_writes = release_writes.borrow_mut().take();
            let presented = if let Some(host) = host.clone() {
                let (presented_tx, presented_rx) = tokio::sync::oneshot::channel();
                iced::runtime::frame::after_next(window, move || {
                    let _ = host.say(Word::Show);
                    if let Some(release) = release_writes {
                        release.release();
                    }
                    let _ = presented_tx.send(());
                });
                iced::Task::future(presented_rx).then(|presented| {
                    if presented.is_ok() {
                        iced::Task::done(cosmic::Action::App(cagents_ui::app::window_presented()))
                    } else {
                        iced::Task::none()
                    }
                })
            } else {
                if let Some(release) = release_writes {
                    release.release();
                }
                iced::Task::none()
            };
            let open = if takes_over {
                open.then(move |window| {
                    iced::window::set_mode(window, mode).chain(iced::Task::done(window))
                })
            } else {
                open
            };
            let core = cagents_ui::window_system::starting_core(window, startup.app_theme());
            let (shell, initialize) = Shell::init((core, (Some(activation_rx.clone()), startup)));
            let opened = if first_frame_probe {
                open.discard()
            } else {
                #[cfg(target_os = "linux")]
                let mut pending_gpu_wake = gpu_wake.take();
                let mut shown = shown.take();
                open.map(move |window| {
                    if let Some(opening) = shown.take() {
                        opening.shown();
                    }
                    // Iced acknowledges the open after the compositor is ready.
                    #[cfg(target_os = "linux")]
                    drop(pending_gpu_wake.take());
                    cosmic::Action::App(cagents_ui::app::Message::StartupWindowOpened(window))
                })
            };
            (shell, iced::Task::batch([opened, presented, initialize]))
        },
        Shell::update,
        Shell::view,
    )
    .subscription(move |shell| {
        if first_frame_probe {
            iced::Subscription::none()
        } else {
            let shell = Shell::subscription(shell);
            if let Some(termination) = &termination {
                iced::Subscription::batch([
                    shell,
                    termination.subscription().map(|()| {
                        cosmic::Action::App(cagents_ui::app::Message::TerminationRequested)
                    }),
                ])
            } else {
                shell
            }
        }
    })
    .title(Shell::title)
    .style(cagents_ui::window_system::style)
    .theme(Shell::theme)
    .scale_factor(Shell::scale_factor)
    .settings(settings)
    .run();
    // A crash never gets here.
    if let Some(opening) = opening {
        opening.over();
    }
    drop(hold);
    Ok(ended?)
}

struct TakeoverLaunch {
    words: Words,
    slot: Option<String>,
    source: Option<String>,
    device_window_scoped: bool,
    restore_policy: cagents::instance::WindowRestorePolicy,
    tried: Option<u32>,
    crashed: Option<String>,
}

struct TakeoverPrepared {
    hold: std::sync::Arc<Hold>,
    activation_rx: async_channel::Receiver<cagents::instance::UiActivation>,
    termination: Option<cagents_ui::termination::TerminationRequests>,
    opening: Option<cagents_ui::app::Opening>,
    words: Words,
    facts: Facts,
    tried: Option<u32>,
    crashed: Option<String>,
}

#[derive(Debug)]
enum TakeoverMessage {
    RendererReady,
    HandoverFinished,
    EarlyEvent(cagents_ui::app::Message),
    App(cosmic::Action<cagents_ui::app::Message>),
}

type TakeoverError = Box<dyn std::error::Error + Send + Sync>;

type TakeoverAppShell = Cosmic<cagents_ui::app::Cagents>;

enum TakeoverShell {
    Preparing {
        window: iced::window::Id,
        app_id: String,
        window_opened: bool,
        buffered_handover: Option<Box<TakeoverPrepared>>,
        buffered_events: Vec<cagents_ui::app::Message>,
        #[cfg(target_os = "linux")]
        gpu_wake: Option<crossbeam_channel::Sender<()>>,
        renderer_ready: std::sync::Arc<std::sync::atomic::AtomicBool>,
        outcome: std::sync::Arc<std::sync::Mutex<Option<Result<TakeoverPrepared, TakeoverError>>>>,
        failed: std::sync::Arc<std::sync::Mutex<Option<TakeoverError>>>,
        shared_opening: std::sync::Arc<std::sync::Mutex<Option<cagents_ui::app::Opening>>>,
        shared_hold: std::sync::Arc<std::sync::Mutex<Option<std::sync::Arc<Hold>>>>,
        theme: cosmic::Theme,
    },
    Running {
        shell: Box<TakeoverAppShell>,
        termination: Option<cagents_ui::termination::TerminationRequests>,
    },
}

impl TakeoverShell {
    fn update(&mut self, message: TakeoverMessage) -> iced::Task<TakeoverMessage> {
        match (self, message) {
            (
                TakeoverShell::Preparing {
                    buffered_events, ..
                },
                TakeoverMessage::EarlyEvent(event),
            ) => {
                buffered_events.push(event);
                iced::Task::none()
            }
            (state @ TakeoverShell::Preparing { .. }, TakeoverMessage::RendererReady) => {
                let buffered = {
                    let TakeoverShell::Preparing {
                        window_opened,
                        buffered_handover,
                        #[cfg(target_os = "linux")]
                        gpu_wake,
                        renderer_ready,
                        ..
                    } = state
                    else {
                        unreachable!();
                    };
                    *window_opened = true;
                    #[cfg(target_os = "linux")]
                    drop(gpu_wake.take());
                    cagents_ui_kit::ui_trace::startup("renderer ready");
                    renderer_ready.store(true, std::sync::atomic::Ordering::Release);
                    buffered_handover.take()
                };
                if let Some(prepared) = buffered {
                    return state.activate_prepared(*prepared);
                }
                iced::Task::none()
            }
            (state @ TakeoverShell::Preparing { .. }, TakeoverMessage::HandoverFinished) => {
                let (window_opened, prepared) = {
                    let TakeoverShell::Preparing {
                        window_opened,
                        outcome,
                        failed,
                        ..
                    } = state
                    else {
                        unreachable!();
                    };
                    let prepared = outcome
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .take()
                        .unwrap_or_else(|| Err("takeover handshake ended unexpectedly".into()));
                    match prepared {
                        Ok(prepared) => (*window_opened, prepared),
                        Err(error) => {
                            *failed.lock().unwrap_or_else(|e| e.into_inner()) = Some(error);
                            return iced::exit();
                        }
                    }
                };
                if !window_opened {
                    if let TakeoverShell::Preparing {
                        buffered_handover, ..
                    } = state
                    {
                        *buffered_handover = Some(Box::new(prepared));
                    }
                    return iced::Task::none();
                }
                state.activate_prepared(prepared)
            }
            (TakeoverShell::Running { shell, .. }, TakeoverMessage::App(action)) => {
                TakeoverAppShell::update(shell, action).map(TakeoverMessage::App)
            }
            _ => iced::Task::none(),
        }
    }

    fn activate_prepared(&mut self, prepared: TakeoverPrepared) -> iced::Task<TakeoverMessage> {
        let TakeoverShell::Preparing {
            window,
            app_id,
            buffered_events,
            #[cfg(target_os = "linux")]
            gpu_wake,
            failed,
            shared_opening,
            shared_hold,
            ..
        } = self
        else {
            return iced::Task::none();
        };
        let window = *window;
        let app_id = app_id.clone();
        let buffered_events = std::mem::take(buffered_events);
        #[cfg(target_os = "linux")]
        drop(gpu_wake.take());

        let TakeoverPrepared {
            hold,
            activation_rx,
            termination,
            opening,
            words,
            facts,
            tried,
            crashed,
        } = prepared;
        *shared_hold.lock().unwrap_or_else(|e| e.into_inner()) = Some(std::sync::Arc::clone(&hold));
        *shared_opening.lock().unwrap_or_else(|e| e.into_inner()) = opening.clone();

        let restored = cagents_ui::app::Cagents::load_startup(false, false, false);
        let mut restored = match restored {
            Ok(restored) => restored,
            Err(error) => {
                if let Some(opening) = opening {
                    opening.over();
                }
                *shared_opening.lock().unwrap_or_else(|e| e.into_inner()) = None;
                *failed.lock().unwrap_or_else(|e| e.into_inner()) = Some(error.into());
                return iced::exit();
            }
        };
        cagents_ui_kit::ui_trace::startup("workspace read");
        let release_writes = restored.hold_session_writes();

        cagents_ui_kit::design::set_typography(restored.typography());
        let host = words.speaker.clone();
        let placed = restored.placed(base_window_settings(&app_id, false));
        let mode = if placed.fullscreen && !cfg!(target_os = "macos") {
            iced::window::Mode::Fullscreen
        } else {
            iced::window::Mode::Windowed
        };
        let activate_on_macos = cfg!(target_os = "macos")
            && cagents_ui::app::window_of(&facts).is_some_and(|window| window.focused);
        let reveal = cagents_ui::take_over::TakeoverReveal {
            window,
            mode,
            host,
            release_writes,
            activate_on_macos,
        };
        match Succession::of(
            std::sync::Arc::clone(&hold),
            opening.clone(),
            tried,
            crashed,
            Some(words),
            facts,
            Some(reveal),
        ) {
            Ok(succession) => restored.succession = Some(succession),
            Err(error) => {
                *failed.lock().unwrap_or_else(|e| e.into_inner()) = Some(error.into());
                return iced::exit();
            }
        }

        // Apply restored placement to the already-opened withheld window before
        // revealing it. Resize runs before maximize so un-maximizing restores
        // the saved unmaximized size instead of the 1440x900 default. Behind a
        // Wayland keeper, the keeper already owns and configures the window.
        let mut geometry_tasks = Vec::new();
        #[cfg(target_os = "linux")]
        let behind_keeper = cagents_ui::window_keeper::is_behind();
        #[cfg(not(target_os = "linux"))]
        let behind_keeper = false;
        if !behind_keeper {
            if !placed.fullscreen && placed.size != iced::Size::new(1440.0, 900.0) {
                geometry_tasks.push(iced::window::resize(window, placed.size));
            }
            if let iced::window::Position::Specific(position) = placed.position {
                geometry_tasks.push(iced::window::move_to(window, position));
            }
            if placed.maximized {
                geometry_tasks.push(iced::window::maximize(window, true));
            }
        }

        if let Some(opening) = &opening {
            opening.clone().shown();
        }
        let core = cagents_ui::window_system::starting_core(window, restored.app_theme());
        let (shell, initialize) = TakeoverAppShell::init((core, (Some(activation_rx), restored)));
        *self = TakeoverShell::Running {
            shell: Box::new(shell),
            termination,
        };
        let opened = iced::Task::done(TakeoverMessage::App(cosmic::Action::App(
            cagents_ui::app::Message::StartupWindowOpened(window),
        )));
        let lifecycle = if buffered_events.is_empty() {
            opened
        } else {
            opened.chain(
                iced::Task::stream(iced::futures::stream::iter(buffered_events))
                    .map(|event| TakeoverMessage::App(cosmic::Action::App(event))),
            )
        };
        geometry_tasks.push(lifecycle);
        geometry_tasks.push(initialize.map(TakeoverMessage::App));
        iced::Task::batch(geometry_tasks)
    }

    fn view(&self, id: iced::window::Id) -> cosmic::Element<'_, TakeoverMessage> {
        match self {
            TakeoverShell::Preparing { .. } => iced::widget::Space::new().into(),
            TakeoverShell::Running { shell, .. } => {
                TakeoverAppShell::view(shell, id).map(TakeoverMessage::App)
            }
        }
    }

    fn subscription(&self) -> iced::Subscription<TakeoverMessage> {
        match self {
            TakeoverShell::Preparing { .. } => {
                iced::event::listen_with(|event, _, event_window| {
                    cagents_ui::app::early_window_message(&event, event_window)
                        .map(TakeoverMessage::EarlyEvent)
                })
            }
            TakeoverShell::Running { shell, termination } => {
                let shell = TakeoverAppShell::subscription(shell).map(TakeoverMessage::App);
                if let Some(termination) = termination {
                    iced::Subscription::batch([
                        shell,
                        termination.subscription().map(|()| {
                            TakeoverMessage::App(cosmic::Action::App(
                                cagents_ui::app::Message::TerminationRequested,
                            ))
                        }),
                    ])
                } else {
                    shell
                }
            }
        }
    }

    fn title(&self, id: iced::window::Id) -> String {
        match self {
            TakeoverShell::Preparing { .. } => String::new(),
            TakeoverShell::Running { shell, .. } => TakeoverAppShell::title(shell, id),
        }
    }

    fn style(&self, theme: &cosmic::Theme) -> iced::theme::Style {
        match self {
            TakeoverShell::Preparing { .. } => iced::theme::Style {
                background_color: theme.cosmic().bg_color().into(),
                text_color: theme.cosmic().on_bg_color().into(),
                icon_color: theme.cosmic().on_bg_color().into(),
            },
            TakeoverShell::Running { shell, .. } => cagents_ui::window_system::style(shell, theme),
        }
    }

    fn theme(&self, id: iced::window::Id) -> cosmic::Theme {
        match self {
            TakeoverShell::Preparing { theme, .. } => theme.clone(),
            TakeoverShell::Running { shell, .. } => TakeoverAppShell::theme(shell, id),
        }
    }

    fn scale_factor(&self, id: iced::window::Id) -> f64 {
        match self {
            TakeoverShell::Preparing { .. } => 1.0,
            TakeoverShell::Running { shell, .. } => TakeoverAppShell::scale_factor(shell, id),
        }
    }
}

fn base_window_settings(app_id: &str, visible: bool) -> iced::window::Settings {
    #[cfg(not(target_os = "linux"))]
    let _ = app_id;
    iced::window::Settings {
        size: iced::Size::new(1440.0, 900.0),
        min_size: Some(iced::Size::new(900.0, 600.0)),
        // AppKit keeps its titlebar, transparent over the client-drawn header,
        // so the traffic lights, the window's shadow and its rounded corners
        // are its own; the application leaves room for the lights and hides
        // its own controls.
        decorations: cfg!(target_os = "macos"),
        transparent: cagents_ui::window_system::main_window_transparent(),
        resize_border: cagents_ui_kit::design::WINDOW_RESIZE_BORDER as u32,
        exit_on_close_request: false,
        visible,
        // Supply the icon here so no update can be dropped before the window
        // opens.
        icon: Some(cagents_ui::app::application_window_icon()),
        // Wayland's app ID and X11's class name the window's desktop entry; a
        // macOS window belongs to its application bundle.
        #[cfg(target_os = "linux")]
        platform_specific: iced::window::PlatformSpecific {
            application_id: app_id.to_owned(),
            ..Default::default()
        },
        #[cfg(target_os = "macos")]
        platform_specific: iced::window::PlatformSpecific {
            title_hidden: true,
            titlebar_transparent: true,
            fullsize_content_view: true,
        },
        ..iced::window::Settings::default()
    }
}

/// Runs a version-takeover window with pre-lease renderer initialization:
/// starts the winit event loop, withheld window, wgpu compositor, and font
/// scan BEFORE signaling `Word::Ready` to the host so the previous window
/// stays interactive instead of standing still through GPU/compositor startup.
fn run_takeover(launch: TakeoverLaunch) -> Result<(), Box<dyn std::error::Error>> {
    let TakeoverLaunch {
        mut words,
        slot,
        source,
        device_window_scoped,
        restore_policy,
        tried,
        crashed,
    } = launch;
    let own = take_over::own_tree().ok_or("this program belongs to no version")?;

    // Best-effort read-only peek at settings.toml so font defaults and window
    // transparency match before the lease is acquired. The authoritative read
    // still runs in `Cagents::load_startup` after hand-over.
    if let Ok(path) = cagents::settings::default_path()
        && let Ok(loaded) = cagents::settings::load_detailed(&path)
    {
        cagents_ui_kit::design::set_typography(
            cagents_ui_kit::design::TypographyConfig::from_settings(&loaded.settings),
        );
        cosmic::theme::start_from(cagents_ui_kit::theme::resolve_theme(
            loaded.settings.app_theme,
            &cosmic::theme::system_preference(),
        ));
    }

    #[cfg(target_os = "linux")]
    let gpu_wake = cagents_ui::gpu_wake::start();
    #[cfg(target_os = "linux")]
    cagents_ui::window_scope::start();
    cagents_ui_kit::installed_fonts::read_ahead();

    // On macOS, never activate and steal focus from another app while
    // preparing in the background; `Event::Presented` activates once shown if
    // the previous window was focused.
    #[cfg(target_os = "macos")]
    iced::window::open_in_background();

    #[cfg(feature = "development")]
    if let Err(error) = cagents_ui_kit::window_system::lose_graphics_on_signal() {
        tracing::warn!(%error, "SIGUSR2 won't take the graphics device away");
    }

    cagents_ui_kit::ui_trace::install(env!("CAGENTS_UI_OPT_LEVEL") != "0");
    cosmic::icon_theme::set_default(cosmic::config::icon_theme());
    let app_id = cagents::instance::APPLICATION_ID.to_owned();
    let settings = iced::Settings {
        id: Some(app_id.clone()),
        default_font: cagents_ui_kit::design::interface_font(),
        default_text_size: iced::Pixels(cagents_ui_kit::design::text_body() + 1.0),
        antialiasing: true,
        is_daemon: false,
        request_resize_events: false,
        ..iced::Settings::default()
    };

    let renderer_ready = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let outcome: std::sync::Arc<std::sync::Mutex<Option<Result<TakeoverPrepared, TakeoverError>>>> =
        std::sync::Arc::new(std::sync::Mutex::new(None));
    let failed: std::sync::Arc<std::sync::Mutex<Option<TakeoverError>>> =
        std::sync::Arc::new(std::sync::Mutex::new(None));
    let shared_opening: std::sync::Arc<std::sync::Mutex<Option<cagents_ui::app::Opening>>> =
        std::sync::Arc::new(std::sync::Mutex::new(None));
    let shared_hold: std::sync::Arc<std::sync::Mutex<Option<std::sync::Arc<Hold>>>> =
        std::sync::Arc::new(std::sync::Mutex::new(None));

    let (handover_tx, handover_rx) = tokio::sync::oneshot::channel::<()>();
    {
        let renderer_ready = std::sync::Arc::clone(&renderer_ready);
        let outcome = std::sync::Arc::clone(&outcome);
        std::thread::Builder::new()
            .name("takeover-handshake".into())
            .spawn(move || {
                let result = (|| -> Result<TakeoverPrepared, TakeoverError> {
                    // Wait for both the new daemon and the withheld window's
                    // wgpu compositor before sending Word::Ready, so the
                    // previous window stays interactive until we are warm.
                    // Never block `take_when_ready` on a remote daemon check so
                    // `Word::End`/`Word::Leave` is always heard immediately.
                    let daemon_ok = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                    let mut precheck_started = false;
                    let is_remote = cagents::device::is_remote();
                    let taken = words.take_when_ready(&own, || {
                        if !renderer_ready.load(std::sync::atomic::Ordering::Acquire) {
                            return false;
                        }
                        if !is_remote && !precheck_started {
                            precheck_started = true;
                            let daemon_ok = std::sync::Arc::clone(&daemon_ok);
                            let _ = std::thread::Builder::new()
                                .name("takeover-daemon-ready".into())
                                .spawn(move || {
                                    let ok = if restore_policy
                                        == cagents::instance::WindowRestorePolicy::ExistingOnly
                                    {
                                        cagents::terminal_ipc::daemon_socket_path()
                                            .ok()
                                            .is_some_and(|socket| {
                                                cagents::control::ControlClient::connect(&socket)
                                                    .is_ok()
                                            })
                                    } else {
                                        cagents::terminal::ensure_daemon_ready().is_ok()
                                    };
                                    if ok {
                                        daemon_ok.store(true, std::sync::atomic::Ordering::Release);
                                        cagents_ui_kit::ui_trace::startup("daemon ready");
                                    }
                                });
                        }
                        true
                    })?;

                    let lease = if let Some(slot) = slot.as_deref() {
                        take_over::lease(slot, take_over::FAILED, taken.daemon_verified)?
                    } else {
                        cagents::instance::WindowLease::acquire(false, None)?
                    };
                    if let Some(dirs) = cagents::instance::project_dirs() {
                        cagents_ui_kit::editor::unsaved::keep_in(
                            dirs.data_dir().join("unsaved-edits"),
                        );
                    }
                    let device_source = if device_window_scoped && source.is_some() {
                        source.clone()
                    } else {
                        cagents::device::window_slot(source.as_deref())?
                    };
                    cagents_ui::session::SessionRuntime::initialize_window(
                        device_source
                            .as_deref()
                            .unwrap_or(cagents::instance::PRIMARY_WINDOW),
                    )?;
                    cagents_ui_kit::ui_trace::startup("window lease taken");
                    let (activation_tx, activation_rx) = async_channel::unbounded();
                    let listener =
                        cagents::instance::UiActivationListener::bind(activation_tx.clone())?;
                    if !daemon_ok.load(std::sync::atomic::Ordering::Acquire) {
                        if restore_policy == cagents::instance::WindowRestorePolicy::ExistingOnly {
                            let socket = cagents::terminal_ipc::daemon_socket_path()?;
                            cagents::control::ControlClient::connect(&socket)?;
                        } else {
                            cagents::terminal::ensure_daemon_ready()?;
                        }
                        cagents_ui_kit::ui_trace::startup("daemon ready");
                    }
                    let termination = cagents_ui::termination::TerminationRequests::install()
                        .inspect_err(|error| {
                            tracing::warn!(%error, "could not start the UI shutdown signal watcher");
                        })
                        .ok();
                    let opening = cagents_ui::session::SessionRuntime::default_database_path()
                        .ok()
                        .and_then(|database| {
                            cagents_ui::app::Opening::of(&database)
                                .inspect_err(|error| {
                                    tracing::warn!(%error, "could not mark this window as opening");
                                })
                                .ok()
                        });
                    let hold = std::sync::Arc::new(Hold::of(lease, listener, activation_tx));
                    Ok(TakeoverPrepared {
                        hold,
                        activation_rx,
                        termination,
                        opening,
                        words,
                        facts: taken.facts,
                        tried,
                        crashed,
                    })
                })();
                *outcome.lock().unwrap_or_else(|e| e.into_inner()) = Some(result);
                let _ = handover_tx.send(());
            })?;
    }

    let handover_rx = std::cell::RefCell::new(Some(handover_rx));
    #[cfg(target_os = "linux")]
    let gpu_wake = std::cell::RefCell::new(gpu_wake);
    let boot_renderer_ready = std::sync::Arc::clone(&renderer_ready);
    let boot_outcome = std::sync::Arc::clone(&outcome);
    let boot_failed = std::sync::Arc::clone(&failed);
    let boot_opening = std::sync::Arc::clone(&shared_opening);
    let boot_hold = std::sync::Arc::clone(&shared_hold);
    let boot_app_id = app_id.clone();

    let ended = iced::daemon(
        move || {
            let (window, open) = iced::window::open(base_window_settings(&boot_app_id, false));
            let ready = open.map(|_| TakeoverMessage::RendererReady);
            let handover = handover_rx
                .borrow_mut()
                .take()
                .map(|rx| {
                    iced::Task::future(async move {
                        let _ = rx.await;
                        TakeoverMessage::HandoverFinished
                    })
                })
                .unwrap_or_else(iced::Task::none);
            let shell = TakeoverShell::Preparing {
                window,
                app_id: boot_app_id.clone(),
                window_opened: false,
                buffered_handover: None,
                buffered_events: Vec::new(),
                #[cfg(target_os = "linux")]
                gpu_wake: gpu_wake.borrow_mut().take(),
                renderer_ready: std::sync::Arc::clone(&boot_renderer_ready),
                outcome: std::sync::Arc::clone(&boot_outcome),
                failed: std::sync::Arc::clone(&boot_failed),
                shared_opening: std::sync::Arc::clone(&boot_opening),
                shared_hold: std::sync::Arc::clone(&boot_hold),
                theme: cosmic::theme::active(),
            };
            (shell, iced::Task::batch([ready, handover]))
        },
        TakeoverShell::update,
        TakeoverShell::view,
    )
    .subscription(TakeoverShell::subscription)
    .title(TakeoverShell::title)
    .style(TakeoverShell::style)
    .theme(TakeoverShell::theme)
    .scale_factor(TakeoverShell::scale_factor)
    .settings(settings)
    .run();

    // A crash never gets here.
    if let Some(opening) = shared_opening
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
    {
        opening.over();
    }
    drop(shared_hold.lock().unwrap_or_else(|e| e.into_inner()).take());
    if let Some(error) = failed.lock().unwrap_or_else(|e| e.into_inner()).take() {
        return Err(error as Box<dyn std::error::Error>);
    }
    Ok(ended?)
}

/// Minimal standalone shell that tells the user why nothing opened. It runs in
/// its own detached process, so it must not touch the session store or the
/// window lease the failed launch was contending for.
///
/// It can also try again. Several of the failures that reach it are
/// transient - a daemon that lost a startup race, a socket directory that was
/// momentarily unavailable, a foreign process that has since gone - and an
/// installer that has just replaced the running window with this dialog
/// leaves the user no cagents window at all once it closes. Retry re-runs the
/// launcher, which is the whole remedy for a transient failure.
struct StartupError {
    core: Core,
    message: String,
    trouble: StartupTrouble,
    /// The update this window tells the person about, and so the only one its
    /// button may set aside.
    refused: Option<cagents::upgrade::RefusedUpdate>,
    /// The update is being set aside, after which cagents opens.
    opening: bool,
    /// The person closed this window, so an answer already on its way must
    /// not open cagents.
    closing: bool,
    /// Why the last press could not even start the launcher, shown in place
    /// of a dialog that silently did nothing.
    retry_failure: Option<String>,
}

fn startup_error_text() -> cosmic::widget::Id {
    cosmic::widget::Id::new("startup-error.text")
}

#[derive(Debug, Clone)]
enum StartupErrorMessage {
    Retry,
    /// Whether the update was set aside, or why not.
    SetAside(Result<(), String>),
    Close,
}

impl StartupError {
    /// Opens cagents once nothing is in its way, or says what is.
    fn open(&mut self, cleared: Result<(), String>) -> cosmic::app::Task<StartupErrorMessage> {
        let started = cleared.and_then(|()| {
            relaunch().map_err(|error| match self.trouble {
                StartupTrouble::UpdateInterrupted | StartupTrouble::UpdateFromAnotherBoot => {
                    format!("cagents could not be opened: {error}")
                }
                _ => format!("cagents still couldn't start: {error}"),
            })
        });
        match started {
            Ok(()) => iced::exit().map(cosmic::Action::App),
            Err(error) => {
                self.retry_failure = Some(error);
                iced::widget::operation::snap_to(
                    startup_error_text(),
                    iced::widget::scrollable::RelativeOffset::START,
                )
                .map(cosmic::Action::App)
            }
        }
    }
}

impl cosmic::Application for StartupError {
    type Executor = cosmic::executor::Default;
    type Flags = (String, StartupTrouble);
    type Message = StartupErrorMessage;
    const APP_ID: &'static str = "dev.cagents.Cagents.StartupError";

    fn init(
        core: Core,
        (message, trouble): (String, StartupTrouble),
    ) -> (Self, cosmic::app::Task<StartupErrorMessage>) {
        let refused = match trouble {
            StartupTrouble::UpdateInterrupted => cagents::upgrade::RefusedUpdate::interrupted(),
            StartupTrouble::UpdateFromAnotherBoot => {
                cagents::upgrade::RefusedUpdate::from_another_boot()
            }
            _ => Ok(None),
        }
        // Without one the button only starts cagents again, which then says
        // what is in its way.
        .unwrap_or_else(|error| {
            tracing::error!(%error, "could not read the interrupted update");
            None
        });
        (
            Self {
                core,
                message,
                trouble,
                refused,
                opening: false,
                closing: false,
                retry_failure: None,
            },
            cosmic::app::Task::none(),
        )
    }

    fn core(&self) -> &Core {
        &self.core
    }

    fn core_mut(&mut self) -> &mut Core {
        &mut self.core
    }

    // The title bar's button.
    fn on_app_exit(&mut self) -> Option<StartupErrorMessage> {
        Some(StartupErrorMessage::Close)
    }

    fn on_close_requested(&self, _: iced::window::Id) -> Option<StartupErrorMessage> {
        Some(StartupErrorMessage::Close)
    }

    // The desktop's own ways to close a window, such as its shortcut.
    fn subscription(&self) -> iced::Subscription<StartupErrorMessage> {
        iced::window::close_requests().map(|_| StartupErrorMessage::Close)
    }

    fn update(&mut self, message: StartupErrorMessage) -> cosmic::app::Task<StartupErrorMessage> {
        match message {
            StartupErrorMessage::Close => {
                self.closing = true;
                // The process ends once its window is gone and a check that
                // still runs has finished. Exiting here would keep the window
                // on screen until then.
                self.core
                    .main_window_id()
                    .map_or_else(iced::exit, iced::window::close)
            }
            _ if self.closing => cosmic::app::Task::none(),
            // One more press while it was on its way.
            StartupErrorMessage::Retry if self.opening => cosmic::app::Task::none(),
            StartupErrorMessage::Retry => {
                let Some(refused) = self.refused.clone() else {
                    return self.open(Ok(()));
                };
                self.opening = true;
                self.retry_failure = None;
                // This looks at every running program, and may wait for some
                // to end.
                iced::Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || refused.abandon())
                            .await
                            .unwrap_or_else(|error| Err(error.to_string()))
                    },
                    |set_aside| cosmic::Action::App(StartupErrorMessage::SetAside(set_aside)),
                )
            }
            StartupErrorMessage::SetAside(set_aside) => {
                self.opening = false;
                self.open(set_aside)
            }
        }
    }

    fn view(&self) -> cosmic::Element<'_, StartupErrorMessage> {
        let (title, happened, advice) = self.trouble.words(&self.message);
        // The text scrolls, so that the buttons stay in the window at any text
        // size. Why the last press failed comes first, where it is seen.
        let mut text: Vec<cosmic::Element<'_, StartupErrorMessage>> = Vec::new();
        text.extend(
            self.retry_failure
                .as_deref()
                .map(|failure| cagents_ui_kit::design::body(failure).into()),
        );
        text.push(cagents_ui_kit::design::body(happened).into());
        text.extend(
            advice
                .into_iter()
                .map(|line| cagents_ui_kit::design::body(line).into()),
        );
        // The text's scrollbar lies at the window's edge, so each part keeps
        // the side margin itself.
        let margin = iced::Padding::from([0.0, space::XL]);
        let rows = vec![
            cosmic::widget::container(cagents_ui_kit::design::title(title))
                .padding(margin)
                .class(cagents_ui_kit::design::transparent())
                .into(),
            cosmic::widget::scrollable(
                cosmic::widget::container(
                    cosmic::widget::column::with_children(text).spacing(space::L),
                )
                .padding(margin),
            )
            .id(startup_error_text())
            .width(iced::Length::Fill)
            .height(iced::Length::Fill)
            .into(),
            cosmic::widget::row::with_children(vec![
                cagents_ui::ui_controls::button::primary(self.trouble.action())
                    .on_press_maybe((!self.opening).then_some(StartupErrorMessage::Retry))
                    .instead("Opening…", self.opening)
                    .focus_stop(true)
                    .into(),
                cagents_ui::ui_controls::button::secondary("Close")
                    .on_press(StartupErrorMessage::Close)
                    .into(),
            ])
            .spacing(space::S)
            .padding(margin)
            .into(),
        ];
        cosmic::widget::container(cosmic::widget::column::with_children(rows).spacing(space::L))
            .padding([space::XL, 0.0])
            .width(iced::Length::Fill)
            .height(iced::Length::Fill)
            .into()
    }
}

#[derive(Clone, PartialEq, Eq)]
enum StartupWaitKind {
    Daemon,
    Update,
    /// A device window connecting to its device.
    Device(String),
    /// `cagents ui` waiting for a closed window's process to finish.
    Closing,
}

fn show_startup_wait_notice(kind: StartupWaitKind) {
    if let Err(error) =
        cagents::instance::show_startup_wait_notice(|| spawn_startup_wait_notice(kind))
    {
        tracing::warn!(%error, "could not show the startup notice");
    }
}

/// The waiting process opens the workspace and closes this notice when it
/// does, or when startup fails.
struct StartupWait {
    core: Core,
    kind: StartupWaitKind,
}

#[derive(Debug, Clone, Copy)]
enum StartupWaitMessage {
    Hide,
}

impl cosmic::Application for StartupWait {
    type Executor = cosmic::executor::Default;
    type Flags = StartupWaitKind;
    type Message = StartupWaitMessage;
    const APP_ID: &'static str = "dev.cagents.Cagents.StartupWait";

    fn init(core: Core, kind: StartupWaitKind) -> (Self, cosmic::app::Task<StartupWaitMessage>) {
        // The spinner is the only thing on screen; let it turn at full rate.
        cagents_ui::ui_controls::animate_activity(true);
        (Self { core, kind }, cosmic::app::Task::none())
    }

    fn core(&self) -> &Core {
        &self.core
    }

    fn core_mut(&mut self) -> &mut Core {
        &mut self.core
    }

    fn on_close_requested(&self, _: iced::window::Id) -> Option<StartupWaitMessage> {
        Some(StartupWaitMessage::Hide)
    }

    // The desktop's own ways to close a window, such as its shortcut.
    fn subscription(&self) -> iced::Subscription<StartupWaitMessage> {
        iced::window::close_requests().map(|_| StartupWaitMessage::Hide)
    }

    fn update(&mut self, message: StartupWaitMessage) -> cosmic::app::Task<StartupWaitMessage> {
        match message {
            StartupWaitMessage::Hide => iced::exit().map(cosmic::Action::App),
        }
    }

    fn view(&self) -> cosmic::Element<'_, StartupWaitMessage> {
        let (title, detail, note) = match &self.kind {
            StartupWaitKind::Daemon => (
                "Starting cagents".to_owned(),
                "The background service is still starting. Your window opens as soon as it is ready.".to_owned(),
                "Starting can take longer while it restores your chats and terminals. Hiding this message does not stop cagents from opening.",
            ),
            StartupWaitKind::Update => (
                "Finishing the update".to_owned(),
                "Your window will open after cagents restores your chats and terminals.".to_owned(),
                "The update continues if you hide this window.",
            ),
            StartupWaitKind::Device(name) => (
                format!("Connecting to {name}…"),
                format!("This window opens as soon as {name} answers."),
                "Hiding this message does not stop the window from opening.",
            ),
            StartupWaitKind::Closing => (
                "Finishing up before opening".to_owned(),
                "The window you closed is still finishing something, such as creating a worktree. cagents opens as soon as that is done.".to_owned(),
                "Hiding this message does not stop cagents from opening.",
            ),
        };
        let heading = cosmic::widget::row::with_children(vec![
            cagents_ui::ui_controls::activity_spinner(20.0, cagents_ui_kit::design::accent_color),
            cagents_ui_kit::design::title(title).into(),
        ])
        .spacing(space::M)
        .align_y(iced::Alignment::Center);
        cosmic::widget::container(
            cosmic::widget::column::with_children(vec![
                heading.into(),
                cagents_ui_kit::design::body(detail).into(),
                cagents_ui_kit::design::caption(note).into(),
                cagents_ui::ui_controls::button::secondary("Hide")
                    .on_press(StartupWaitMessage::Hide)
                    .into(),
            ])
            .spacing(space::L),
        )
        .padding(space::XL)
        .width(iced::Length::Fill)
        .height(iced::Length::Fill)
        .into()
    }
}

fn run_startup_wait_notice(kind: StartupWaitKind) -> Result<(), Box<dyn std::error::Error>> {
    type Shell = Cosmic<StartupWait>;
    cosmic::icon_theme::set_default(cosmic::config::icon_theme());
    iced::daemon(
        move || {
            let (window, open) = iced::window::open(iced::window::Settings {
                size: iced::Size::new(620.0, 280.0),
                exit_on_close_request: false,
                icon: Some(cagents_ui::app::application_window_icon()),
                ..iced::window::Settings::default()
            });
            let core = cagents_ui::window_system::starting_core(
                window,
                cagents::settings::AppTheme::System,
            );
            let (shell, task) = Shell::init((core, kind.clone()));
            (shell, iced::Task::batch([open.discard(), task]))
        },
        Shell::update,
        Shell::view,
    )
    .subscription(Shell::subscription)
    .title(|_: &Shell, _| "cagents".to_owned())
    .style(cagents_ui::window_system::style)
    .theme(Shell::theme)
    .settings(iced::Settings {
        is_daemon: false,
        ..iced::Settings::default()
    })
    .run()?;
    Ok(())
}

/// Starts the launcher that produced this dialog, detached from it.
///
/// The launcher is the `cagents` executable installed beside this one: it is
/// what the desktop entry runs, it starts the daemon before the window, and
/// it reuses a window that did manage to open in the meantime instead of
/// opening a second one. Running `cagents-ui` directly again would skip all
/// three.
fn relaunch() -> Result<(), String> {
    let launcher = cagents::companion::Product::Cli
        .beside_current()
        .map_err(|error| error.to_string())?;
    if !launcher.is_file() {
        return Err(format!(
            "the cagents launcher was not found beside this executable at {}",
            launcher.display()
        ));
    }
    cagents::descriptor_limit::companion(launcher)
        .arg("ui")
        .env_remove(cagents::instance::UI_LAUNCH_HANDSHAKE_ENV)
        .env_remove(cagents::instance::UI_LAUNCH_RECOVERY_PROGRESS_ENV)
        .env(cagents::instance::UI_LAUNCH_FROM_APP_ENV, "1")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .process_group(0)
        .spawn()
        .map(|_| ())
        .map_err(|error| error.to_string())
}

/// Some refusals take a paragraph and name a path. The text scrolls where this
/// isn't enough, as at a larger text size.
fn startup_error_height(message: &str) -> f32 {
    const LINE_CHARACTERS: usize = 75;
    const LINE_HEIGHT: f32 = 20.0;
    let further = (message.chars().count() / LINE_CHARACTERS).min(20) as u8;
    300.0 + LINE_HEIGHT * f32::from(further)
}

fn startup_dialog_height(trouble: StartupTrouble, message: &str) -> f32 {
    match trouble {
        // Room for what "Open cagents" says when it refuses.
        StartupTrouble::UpdateInterrupted => 520.0,
        StartupTrouble::UpdateFromAnotherBoot => 600.0,
        _ => startup_error_height(message),
    }
}

fn run_startup_error_dialog(
    message: &str,
    trouble: StartupTrouble,
) -> Result<(), Box<dyn std::error::Error>> {
    type Shell = Cosmic<StartupError>;
    let message = message.to_owned();
    let height = startup_dialog_height(trouble, &message);
    cosmic::icon_theme::set_default(cosmic::config::icon_theme());
    iced::daemon(
        move || {
            let (window, open) = iced::window::open(iced::window::Settings {
                size: iced::Size::new(620.0, height),
                exit_on_close_request: false,
                // The startup task runs alongside window creation. Supply the
                // icon here so no update can be dropped before the window opens.
                icon: Some(cagents_ui::app::application_window_icon()),
                ..iced::window::Settings::default()
            });
            let core = cagents_ui::window_system::starting_core(
                window,
                cagents::settings::AppTheme::System,
            );
            let (shell, task) = Shell::init((core, (message.clone(), trouble)));
            (shell, iced::Task::batch([open.discard(), task]))
        },
        Shell::update,
        Shell::view,
    )
    .subscription(Shell::subscription)
    .title(|_: &Shell, _| "cagents".to_owned())
    .style(cagents_ui::window_system::style)
    .theme(Shell::theme)
    .settings(iced::Settings {
        is_daemon: false,
        ..iced::Settings::default()
    })
    .run()?;
    Ok(())
}

struct ComponentGalleryApp {
    core: Core,
    state: cagents_ui::ui_controls::gallery::GalleryState,
    system: cosmic::Theme,
}

#[derive(Debug, Clone)]
enum ComponentGalleryMsg {
    Gallery(cagents_ui::ui_controls::gallery::GalleryMessage),
    Close,
}

impl cosmic::Application for ComponentGalleryApp {
    type Executor = cosmic::executor::Default;
    type Flags = cagents::settings::AppTheme;
    type Message = ComponentGalleryMsg;
    const APP_ID: &'static str = "dev.cagents.Cagents.ComponentGallery";

    fn init(
        core: Core,
        initial_theme: cagents::settings::AppTheme,
    ) -> (Self, cosmic::app::Task<ComponentGalleryMsg>) {
        let system = cosmic::theme::system_preference();
        let resolved = cagents_ui_kit::theme::resolve_theme(initial_theme, &system);
        (
            Self {
                core,
                state: cagents_ui::ui_controls::gallery::GalleryState::with_theme(initial_theme),
                system,
            },
            cosmic::command::set_theme(resolved),
        )
    }

    fn core(&self) -> &Core {
        &self.core
    }

    fn core_mut(&mut self) -> &mut Core {
        &mut self.core
    }

    fn on_close_requested(&self, _: iced::window::Id) -> Option<ComponentGalleryMsg> {
        Some(ComponentGalleryMsg::Close)
    }

    fn update(&mut self, message: ComponentGalleryMsg) -> cosmic::app::Task<ComponentGalleryMsg> {
        match message {
            ComponentGalleryMsg::Gallery(msg) => {
                let prev = self.state.theme;
                let task = self.state.update(msg);
                if self.state.theme != prev {
                    return cosmic::command::set_theme(cagents_ui_kit::theme::resolve_theme(
                        self.state.theme,
                        &self.system,
                    ));
                }
                task.map(|msg| cosmic::Action::App(ComponentGalleryMsg::Gallery(msg)))
            }
            ComponentGalleryMsg::Close => iced::exit().map(cosmic::Action::App),
        }
    }

    fn view(&self) -> cosmic::Element<'_, ComponentGalleryMsg> {
        self.state.view().map(ComponentGalleryMsg::Gallery)
    }
}

fn run_component_gallery(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let mut initial = cagents::settings::AppTheme::CatppuccinMocha;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--theme"
            && let Some(key) = iter.next()
            && let Some(theme) = cagents::settings::AppTheme::from_key(key)
        {
            initial = theme;
        }
    }
    type Shell = Cosmic<ComponentGalleryApp>;
    cosmic::icon_theme::set_default(cosmic::config::icon_theme());
    iced::daemon(
        move || {
            let (window, open) = iced::window::open(iced::window::Settings {
                size: iced::Size::new(1320.0, 820.0),
                exit_on_close_request: false,
                icon: Some(cagents_ui::app::application_window_icon()),
                ..iced::window::Settings::default()
            });
            let core = cagents_ui::window_system::starting_core(window, initial);
            let (shell, task) = Shell::init((core, initial));
            (shell, iced::Task::batch([open.discard(), task]))
        },
        Shell::update,
        Shell::view,
    )
    .subscription(Shell::subscription)
    .title(|_: &Shell, _| "cagents — Component Gallery".to_owned())
    .style(cagents_ui::window_system::style)
    .theme(Shell::theme)
    .settings(iced::Settings {
        is_daemon: false,
        ..iced::Settings::default()
    })
    .run()?;
    Ok(())
}

#[cfg(test)]
mod startup_trouble_tests {
    use super::*;

    #[test]
    fn each_trouble_reaches_the_dialog_under_a_name_of_its_own() {
        for trouble in StartupTrouble::ALL {
            let named = StartupTrouble::ALL
                .into_iter()
                .filter(|other| other.argument() == trouble.argument());
            assert_eq!(named.count(), 1);
            assert_eq!(StartupTrouble::named(trouble.argument()), Some(trouble));
        }
    }

    #[test]
    fn a_full_disk_is_named_whichever_store_met_it() {
        for reported in [
            "database or disk is full",
            "could not open the window's layout: No space left on device (os error 28)",
            cagents::terminal_ipc::DISK_FULL,
        ] {
            let error: Box<dyn std::error::Error> = reported.into();
            let trouble = StartupTrouble::of(error.as_ref());
            assert_eq!(trouble, StartupTrouble::DiskFull);
            assert_eq!(trouble.words(reported).1, cagents::terminal_ipc::DISK_FULL);
        }
        let daemon = cagents::terminal::HostedTerminalStartError::DiskFull;
        assert_eq!(StartupTrouble::of(&daemon), StartupTrouble::DiskFull);
        let error: Box<dyn std::error::Error> = "no such file".into();
        assert_eq!(StartupTrouble::of(error.as_ref()), StartupTrouble::Failed);
    }

    #[test]
    fn what_a_newer_version_saved_asks_for_that_version() {
        let error: Box<dyn std::error::Error> =
            cagents::terminal::HostedTerminalStartError::NewerStore.into();
        let trouble = StartupTrouble::of(error.as_ref());
        assert_eq!(trouble, StartupTrouble::NewerStore);
        assert_eq!(trouble.action(), "Try again");
    }

    #[test]
    fn a_longer_message_gets_a_taller_dialog() {
        assert_eq!(startup_error_height("no such file"), 300.0);
        assert_eq!(startup_error_height(&"a".repeat(450)), 420.0);
        assert_eq!(
            startup_error_height(&"a".repeat(MAX_REPORTED_ERROR_BYTES)),
            700.0
        );
    }

    #[test]
    fn an_interrupted_update_offers_to_open_without_it() {
        let error: Box<dyn std::error::Error> =
            cagents::terminal::HostedTerminalStartError::UpdateInterrupted.into();
        let trouble = StartupTrouble::of(error.as_ref());
        assert_eq!(trouble, StartupTrouble::UpdateInterrupted);
        assert_eq!(trouble.action(), "Open cagents");
        assert_eq!(StartupTrouble::Failed.action(), "Try again");
        // In the same boot some providers' agents wait for the person.
        let (_, _, advice) = trouble.words(&error.to_string());
        assert!(!advice.iter().any(|line| line.contains("by themselves")));
    }

    #[test]
    fn an_update_from_before_a_restart_offers_to_open_without_it() {
        let error: Box<dyn std::error::Error> =
            cagents::terminal::HostedTerminalStartError::UpdateFromAnotherBoot.into();
        let trouble = StartupTrouble::of(error.as_ref());
        assert_eq!(trouble, StartupTrouble::UpdateFromAnotherBoot);
        assert_eq!(trouble.action(), "Open cagents");
        assert_eq!(
            trouble.words(&error.to_string()),
            (
                "An update was interrupted",
                "This happened before this computer last restarted, or on another computer that uses the same cagents data folder. Your projects and chats are kept.".to_owned(),
                vec![
                    "If another computer uses that folder, close cagents there first. It may still be updating.",
                    "Open cagents sets the update aside. Chats are under Resume chat in the + menu. Terminals that were running need to be started again.",
                    "Agents that were cut off go on by themselves or wait for you.",
                ],
            )
        );
    }

    /// By estimate: lines of 68 characters, and 20 points for each, between a
    /// header, a title and buttons that take 255 with their spacing.
    #[test]
    fn a_refusal_to_open_needs_no_scrolling_at_the_usual_text_size() {
        // The longest name six programs and a command with its path, or the
        // path of an ownership record that can't be read.
        let refusal = "a".repeat(600);
        for trouble in [
            StartupTrouble::UpdateInterrupted,
            StartupTrouble::UpdateFromAnotherBoot,
        ] {
            let (_, happened, advice) = trouble.words("");
            let lines: usize = [happened.as_str(), refusal.as_str()]
                .into_iter()
                .chain(advice)
                .map(|text| text.len().div_ceil(68))
                .sum();
            let needed = 255.0 + 20.0 * f32::from(u8::try_from(lines).unwrap());
            let height = startup_dialog_height(trouble, "");
            assert!(needed <= height, "{trouble:?}: {needed}");
        }
    }

    #[test]
    fn saved_work_open_elsewhere_is_said_for_a_window_and_a_background_service() {
        use cagents::instance::state_claim::{Claimant, StateInUse};
        let window = std::io::Error::other(StateInUse::by_process(Claimant::Window, 7));
        assert_eq!(StartupTrouble::of(&window), StartupTrouble::OpenElsewhere);
        let daemon = cagents::terminal::HostedTerminalStartError::StateServedElsewhere(
            StateInUse::by_process(Claimant::Daemon, 7),
        );
        assert_eq!(StartupTrouble::of(&daemon), StartupTrouble::OpenElsewhere);
    }

    #[test]
    fn a_take_over_program_does_not_finish_a_package_upgrade() {
        use cagents::instance::WindowRestorePolicy;
        assert!(finishes_package_upgrade(
            false,
            false,
            false,
            false,
            WindowRestorePolicy::Ordinary,
        ));
        assert!(!finishes_package_upgrade(
            false,
            false,
            true,
            false,
            WindowRestorePolicy::Ordinary,
        ));
        assert!(!finishes_package_upgrade(
            true,
            false,
            false,
            false,
            WindowRestorePolicy::Ordinary,
        ));
        assert!(!finishes_package_upgrade(
            false,
            true,
            false,
            false,
            WindowRestorePolicy::Ordinary,
        ));
        assert!(!finishes_package_upgrade(
            false,
            false,
            false,
            true,
            WindowRestorePolicy::Ordinary,
        ));
        assert!(!finishes_package_upgrade(
            false,
            false,
            false,
            false,
            WindowRestorePolicy::ExistingOnly,
        ));
    }
}

#[cfg(test)]
mod reconnect_payload_tests {
    use super::*;

    #[test]
    fn a_long_reason_still_fits_the_reconnect_screen() {
        let reason = "é\u{1}".repeat(4096);
        let cut = within_bytes(&reason, MAX_RECONNECT_REASON_BYTES);
        assert!(cut.len() <= MAX_RECONNECT_REASON_BYTES && reason.starts_with(cut));
        let payload = serde_json::to_string(&cagents_ui::app::DeviceReconnectRequest {
            device: "build-host".into(),
            slot: cagents::device::scoped_window_slot("build-host", "primary"),
            reason: cut.to_owned(),
            reachability: None,
            answered: false,
        })
        .unwrap();
        assert!(payload.len() <= MAX_RECONNECT_PAYLOAD_BYTES);
    }
}
