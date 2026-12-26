#![cfg(target_os = "linux")]
//! A starting window refuses to run beside any process still named
//! `cagents-ui`, which is how it recognizes a UI that predates the
//! session-store lease. Helper modes of the current executable never take that
//! lease, so they must rename themselves before dispatch or they block every
//! window for as long as they are open (#2021).

use std::{
    ffi::CString,
    fs,
    io::{Read, Write},
    os::unix::{ffi::OsStrExt, fs::OpenOptionsExt},
    process::{Child, Command, ExitStatus, Stdio},
    thread,
    time::{Duration, Instant},
};

/// Own only this test's original helper. The normal protocol has a deadline;
/// failure cleanup retains the child through its original wait rather than
/// abandoning it during an assertion unwind.
struct Helper(Child);

impl Helper {
    fn wait_until(&mut self, deadline: Instant) -> std::io::Result<ExitStatus> {
        loop {
            if let Some(status) = self.0.try_wait()? {
                return Ok(status);
            }
            if Instant::now() >= deadline {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "render helper did not finish after its document was closed",
                ));
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(Some(_))) {
            return;
        }
        // This is the original Child, with no other reaper or ownership
        // transfer. Signal no descendant or process group. These best-effort
        // failure operations never establish a passing cleanup receipt.
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn a_running_helper_mode_is_not_mistaken_for_a_legacy_window() {
    let directory = tempfile::tempdir().unwrap();
    let document = directory.path().join("document.pdf");
    let path = CString::new(document.as_os_str().as_bytes()).unwrap();
    // SAFETY: `path` is a live NUL-terminated string for the whole call.
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);

    // The render helper opens the document after dispatching on its mode. A
    // FIFO without a writer holds it there, alive, until this test writes.
    let mut helper = Helper(
        Command::new(env!("CARGO_BIN_EXE_cagents-ui"))
            .args(["--internal-render-page"])
            .arg(&document)
            .args(["0", "original", "1"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );

    // Opening the write end without blocking succeeds only once a reader is
    // waiting in open, which proves the helper is past its mode dispatch.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut writer = loop {
        match fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&document)
        {
            Ok(writer) => break writer,
            Err(error) if error.raw_os_error() == Some(libc::ENXIO) => {
                assert!(
                    Instant::now() < deadline,
                    "helper never opened the document"
                );
                assert!(
                    helper.0.try_wait().unwrap().is_none(),
                    "helper exited early"
                );
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("{error}"),
        }
    };

    let name = fs::read_to_string(format!("/proc/{}/comm", helper.0.id())).unwrap();
    writer.write_all(b"not a pdf").unwrap();
    drop(writer);
    helper
        .wait_until(Instant::now() + Duration::from_secs(5))
        .unwrap();
    assert_ne!(name.trim_end(), "cagents-ui");
}

/// The window draws no Mermaid diagram itself: this mode does, answering with
/// the size and the SVG document, and nothing else, on standard output.
#[test]
fn a_helper_lays_out_a_diagram() {
    let run = |tone: &str, source: &str| {
        let mut helper = Helper(
            Command::new(env!("CARGO_BIN_EXE_cagents-ui"))
                .args(["--internal-render-diagram", tone])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let mut input = helper.0.stdin.take().unwrap();
        input.write_all(source.as_bytes()).unwrap();
        drop(input);
        let (mut reply, mut problem) = (Vec::new(), String::new());
        let mut output = helper.0.stdout.take().unwrap();
        let mut errors = helper.0.stderr.take().unwrap();
        output.read_to_end(&mut reply).unwrap();
        errors.read_to_string(&mut problem).unwrap();
        let status = helper
            .wait_until(Instant::now() + Duration::from_secs(10))
            .unwrap();
        (status.code(), reply, problem)
    };

    let (status, reply, problem) = run("dark", "flowchart LR\n  A[First] --> B[Second]\n");
    assert_eq!(status, Some(0), "{problem}");
    let (width, rest) = reply.split_first_chunk().unwrap();
    let (height, svg) = rest.split_first_chunk().unwrap();
    assert!(f32::from_le_bytes(*width) > 0.0);
    assert!(f32::from_le_bytes(*height) > 0.0);
    let svg = std::str::from_utf8(svg).unwrap();
    assert!(svg.starts_with("<svg") && svg.contains("Second"), "{svg}");

    let (status, reply, problem) = run("light", "this is not a diagram");
    assert_eq!(status, Some(3));
    assert!(reply.is_empty());
    assert!(!problem.trim().is_empty());
}
