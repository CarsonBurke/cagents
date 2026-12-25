//! `keep-window PROGRAM ARGUMENTS…`: the keeper alone, to try it with any Wayland program
//! that `CAGENTS_WINDOW_KEEPER` is explained to.

#[cfg(target_os = "linux")]
fn main() {
    let mut arguments = std::env::args_os().skip(1);
    let Some(program) = arguments.next() else {
        eprintln!("usage: keep-window PROGRAM ARGUMENTS…");
        std::process::exit(2);
    };
    // SAFETY: this is the first thing the process does.
    let status = unsafe { cagents_window_keeper::run(program, arguments.collect(), &[], |_| None) };
    std::process::exit(status.unwrap_or_else(|error| {
        eprintln!("keep-window: {error}");
        1
    }));
}

#[cfg(not(target_os = "linux"))]
fn main() {}
