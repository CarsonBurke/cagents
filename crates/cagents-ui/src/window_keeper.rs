//! A window whose process outlives the program that draws it, on Wayland.
//!
//! `cagents-ui` turns into `cagents keep-window`, which holds the window and
//! starts `cagents-ui` again behind it. See `cagents-window-keeper`.

use std::{
    env, io,
    os::{
        fd::OwnedFd,
        unix::{net::UnixStream, process::CommandExt as _, process::parent_id},
    },
    process::Command,
    sync::OnceLock,
    thread,
    time::{Duration, Instant},
};

use cagents::{
    instance::{self, UI_LAUNCH_ENVIRONMENT, ui_options::TAKE_OVER_ARGUMENT},
    pinned_process::PinnedProcess,
    window_words::Inherited,
};

use crate::termination::SHUTDOWN_TIMEOUT;

/// `1` gives every window opened from here on a keeper. Without it none has
/// one, until keepers have proven themselves.
const WANTED: &str = "CAGENTS_KEEPER";
/// This program is to go on alone: a keeper couldn't do its work, or ended.
const REFUSED: &str = "CAGENTS_NO_KEEPER";

/// The process of the keeper this program draws behind.
static KEEPER: OnceLock<u32> = OnceLock::new();

/// Becomes the keeper of the window that `arguments` open, whose program gets
/// what this one inherited. Returns when it is to have none.
///
/// # Safety
///
/// Only before any other thread exists, as it changes the environment.
pub unsafe fn become_keeper(arguments: &[String], inherited: &Inherited) {
    let is_set = |name| env::var_os(name).is_some_and(|value| !value.is_empty());
    let refused = is_set(REFUSED);
    // It is about this window, not about those opened from it.
    // SAFETY: the caller's promise.
    unsafe { env::remove_var(REFUSED) };
    if refused || env::var_os(WANTED).is_none_or(|value| value != "1") {
        return;
    }
    // Somebody else's connection can't be made again after a failure.
    if !is_set("WAYLAND_DISPLAY") || is_set("WAYLAND_SOCKET") {
        return;
    }
    let error = match cagents::process::current_executable() {
        Ok(program) => {
            let mut command = Command::new(program.with_file_name("cagents"));
            command.arg("keep-window").arg(&program).args(arguments);
            Inherited {
                tried: inherited.tried,
                crashed: inherited.crashed.clone(),
                ..Inherited::default()
            }
            .hand_on(&mut command);
            command.exec()
        }
        Err(error) => error,
    };
    eprintln!("cagents-ui: this window goes without a keeper: {error}");
}

/// Draws over `display`, the connection a keeper gave this program.
pub fn draw_behind(display: OwnedFd) {
    let keeper = parent_id();
    let _ = KEEPER.set(keeper);
    winit_wayland::connect_over(UnixStream::from(display));
    let ends = thread::Builder::new()
        .name("window-keeper-ends".into())
        .spawn(move || end_after(keeper));
    if let Err(error) = ends {
        tracing::warn!(%error, "this program doesn't notice when its keeper ends");
    }
}

/// Ends this program some time after `keeper`, whose window went with it. One
/// that works has opened it again alone by then; one that hangs would hold on
/// to the window's place without showing it, and nobody could open it.
fn end_after(keeper: u32) {
    // It may have ended before it could be watched.
    if let Ok(process) = PinnedProcess::open(keeper)
        && parent_id() == keeper
    {
        while matches!(process.wait_for_exit(Duration::from_secs(3600)), Ok(false)) {}
    }
    while parent_id() == keeper {
        thread::sleep(Duration::from_millis(100));
    }
    // It goes on alone only after an ordinary end, browser pages and all.
    thread::sleep(SHUTDOWN_TIMEOUT);
    tracing::error!("the window's keeper ended and this program didn't go on alone, so it ends");
    // SAFETY: _exit takes a scalar, and runs nothing of this process, which
    // may be stuck anywhere.
    unsafe { libc::_exit(1) }
}

/// Whether this program draws a keeper's window.
pub fn is_behind() -> bool {
    KEEPER.get().is_some()
}

/// Whether the keeper ended without ending this program, once the connection
/// to the display is lost. The window went with it.
pub fn is_gone() -> bool {
    let Some(keeper) = KEEPER.get() else {
        return false;
    };
    // A process closes what it has open before its children get another parent.
    let until = Instant::now() + Duration::from_millis(500);
    while parent_id() == *keeper {
        if Instant::now() >= until {
            return false;
        }
        thread::sleep(Duration::from_millis(5));
    }
    true
}

/// Opens the window again, as `arguments` did or, once it was open, with what
/// it saved, and without a keeper. Returns only if that fails.
pub fn go_on_alone(arguments: &[String]) -> io::Error {
    let mut command = match cagents::process::current_executable() {
        Ok(program) => Command::new(program),
        Err(error) => return error,
    };
    if instance::ui_window_opened() {
        if let Some(device) = cagents::device::selected() {
            command.args(["--device", &device.name, "--device-window-scoped"]);
        }
        command.args(["--window", instance::window_slot()]);
    } else {
        // Nobody is left to take it over from.
        command.args(arguments.iter().filter(|it| *it != TAKE_OVER_ARGUMENT));
    }
    for name in UI_LAUNCH_ENVIRONMENT {
        command.env_remove(name);
    }
    command.env(REFUSED, "1").exec()
}
