//! A window whose process outlives the program that draws it, on Wayland.
//!
//! `cagents-ui` turns into `cagents keep-window`, which holds the window and
//! starts `cagents-ui` again behind it. See `cagents-window-keeper`.

use std::{
    env,
    os::{
        fd::OwnedFd,
        unix::{net::UnixStream, process::CommandExt as _},
    },
    process::Command,
    sync::atomic::{AtomicBool, Ordering},
};

/// `1` gives every window opened from here on a keeper. Without it none has
/// one, until keepers have proven themselves.
const WANTED: &str = "CAGENTS_KEEPER";
/// From a keeper that couldn't do its work: this program is to go on alone.
const REFUSED: &str = "CAGENTS_NO_KEEPER";

static BEHIND: AtomicBool = AtomicBool::new(false);

/// Becomes the keeper of the window that `arguments` open. Returns when it is
/// to have none.
pub fn become_keeper(arguments: &[String]) {
    let is_set = |name| env::var_os(name).is_some_and(|value| !value.is_empty());
    let wanted = env::var_os(WANTED).is_some_and(|value| value == "1");
    if !wanted || is_behind() || is_set(REFUSED) {
        return;
    }
    // Somebody else's connection can't be made again after a failure.
    if !is_set("WAYLAND_DISPLAY") || is_set("WAYLAND_SOCKET") {
        return;
    }
    let error = match cagents::process::current_executable() {
        Ok(program) => Command::new(program.with_file_name("cagents"))
            .arg("keep-window")
            .arg(&program)
            .args(arguments)
            .exec(),
        Err(error) => error,
    };
    eprintln!("cagents-ui: this window goes without a keeper: {error}");
}

/// Draws over `display`, the connection a keeper gave this program.
pub fn draw_behind(display: OwnedFd) {
    BEHIND.store(true, Ordering::Relaxed);
    winit_wayland::connect_over(UnixStream::from(display));
}

/// Whether this program draws a keeper's window.
pub fn is_behind() -> bool {
    BEHIND.load(Ordering::Relaxed)
}
