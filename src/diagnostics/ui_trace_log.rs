//! Where a UI started with `CAGENTS_UI_TRACE` writes its log.
//!
//! The UI thread logs most of what a stall is diagnosed from. Writing those
//! lines itself, it would wait whenever the disk or pipe behind stderr is
//! busy, for seconds at a time, and the trace would report its own wait as the
//! work it was timing. One thread writes them instead, in the order they were
//! logged. Lines still queued when the process ends are lost, so a UI that is
//! not being traced writes its own.
use std::{
    io::{self, Write},
    sync::{LazyLock, mpsc},
};

/// Whether this is a development build asked to trace its UI thread.
pub fn requested() -> bool {
    cfg!(feature = "development") && std::env::var_os("CAGENTS_UI_TRACE").is_some()
}

/// Logs a whole line, or several, without waiting for them to be written.
/// Each ends with its own line break.
pub fn write(lines: Vec<u8>) {
    static QUEUE: LazyLock<Option<mpsc::Sender<Vec<u8>>>> =
        LazyLock::new(|| queue(io::stderr()).ok());
    if let Some(queue) = &*QUEUE {
        let _ = queue.send(lines);
    }
}

/// Logs that the window opened one more connection to its device, as
/// `ui-trace device connection N` with how many it has opened so far. Between
/// two latency lines, they say how many a step took, and so how many times it
/// waited for one to be set up.
pub fn device_connection() {
    static OPENED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    static REQUESTED: LazyLock<bool> = LazyLock::new(requested);
    if *REQUESTED {
        let opened = OPENED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        write(format!("ui-trace device connection {opened}\n").into_bytes());
    }
}

/// Queues for `log` what is sent, on a thread that ends with the sender.
fn queue(mut log: impl Write + Send + 'static) -> io::Result<mpsc::Sender<Vec<u8>>> {
    let (sender, queued) = mpsc::channel::<Vec<u8>>();
    std::thread::Builder::new()
        .name("ui-trace".to_owned())
        .spawn(move || {
            while let Ok(mut text) = queued.recv() {
                for lines in queued.try_iter() {
                    text.extend(lines);
                }
                let _ = log.write_all(&text);
            }
        })?;
    Ok(sender)
}

/// The queue as the tracing subscriber's writer, which is given each event as
/// one formatted line.
pub(crate) struct Writer;

impl Write for Writer {
    fn write(&mut self, line: &[u8]) -> io::Result<usize> {
        write(line.to_vec());
        Ok(line.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A log that takes nothing until told to, then passes on what it takes.
    struct Busy(mpsc::Receiver<()>, mpsc::Sender<Vec<u8>>);

    impl Write for Busy {
        fn write(&mut self, text: &[u8]) -> io::Result<usize> {
            let _ = self.0.recv();
            let _ = self.1.send(text.to_vec());
            Ok(text.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_busy_log_holds_up_no_line_and_keeps_their_order() {
        let (free, busy) = mpsc::channel();
        let (written, log) = mpsc::channel();
        let queue = queue(Busy(busy, written)).unwrap();
        // The log takes nothing yet, so these would wait for it for ever.
        for line in ["first\n", "second\n", "third\n"] {
            queue.send(line.as_bytes().to_vec()).unwrap();
        }
        drop(queue);
        drop(free);
        assert_eq!(
            log.iter().flatten().collect::<Vec<_>>(),
            b"first\nsecond\nthird\n"
        );
    }
}
