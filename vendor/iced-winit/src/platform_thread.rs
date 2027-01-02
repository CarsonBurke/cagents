//! A thread of the shell's own that speaks on winit's connection to the
//! display server.

use std::thread::JoinHandle;

/// Runs `run` on a new thread that lets go of `display` last, after what `run`
/// made and what it captured.
///
/// Libraries reach winit's connection through a pointer, which keeps nothing
/// open. Winit disconnects once the last handle of the display goes, and the
/// shell's goes as its window closes, while this thread may still be letting go
/// of its surfaces. Each of those sends a request as it does.
pub fn spawn<D, T>(
    display: D,
    run: impl FnOnce() -> T + Send + 'static,
) -> JoinHandle<T>
where
    D: Send + 'static,
    T: Send + 'static,
{
    std::thread::spawn(move || {
        let ended = run();
        drop(display);
        ended
    })
}
