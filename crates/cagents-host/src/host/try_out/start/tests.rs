use super::*;
use crate::terminal_ipc::{
    ProtocolErrorCode,
    any_version::{Answer, Hello, write_any_version},
};
use std::{fs, io::Write as _, path::PathBuf};

const NAME: &str = "host::try_out::start::tests::a_service_on_the_copies";
const MODE: &str = "CAGENTS_TEST_SERVICE_ON_COPIES";
const DIRECTORY: &str = "CAGENTS_TEST_COPIES";

/// The program that the other tests start in place of `cagentsd`. By itself it
/// tests nothing.
#[test]
fn a_service_on_the_copies() {
    let (Ok(mode), Some(directory)) = (std::env::var(MODE), std::env::var_os(DIRECTORY)) else {
        return;
    };
    // Ends with whoever started it, as the real one does.
    thread::spawn(|| {
        let _ = io::copy(&mut io::stdin().lock(), &mut io::sink());
        std::process::exit(0);
    });
    let directory = PathBuf::from(directory);
    let starts = directory.join("starts");
    writeln!(
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&starts)
            .unwrap(),
        "{}",
        std::process::id()
    )
    .unwrap();
    let again = pids(&directory).len() > 1;
    let runtime = directory.join(RUNTIME);
    // What a start leaves in its runtime directory is gone after a reboot.
    assert_eq!(fs::read_dir(&runtime).unwrap().count(), 0);
    match mode.as_str() {
        "fails" => std::process::exit(1),
        "refuses the store" => std::process::exit(NEWER_STORE_EXIT.into()),
        "fails after a reboot" if again => std::process::exit(1),
        "is killed" => {
            // SAFETY: raising a signal in this process has no memory effects.
            unsafe { libc::raise(libc::SIGKILL) };
        }
        _ => {}
    }
    let listener = crate::descriptor::bind(runtime.join(SOCKET)).unwrap();
    for asked in 0.. {
        let (mut stream, _) = listener.accept().unwrap();
        let hello = Hello {
            serving: asked > 1 && mode != "never serves",
            ..Hello::default()
        };
        // Whoever asked may be gone.
        let _ = write_any_version(
            &mut stream,
            &Answer {
                hello: Some(hello),
                ..Answer::default()
            },
        );
    }
}

fn pids(directory: &Path) -> Vec<libc::pid_t> {
    fs::read_to_string(directory.join("starts"))
        .unwrap_or_default()
        .lines()
        .map(|pid| pid.parse().unwrap())
        .collect()
}

/// What starting such services says, and how many there were.
fn starting(
    mode: &str,
    patience: Duration,
    window: fn(&Path) -> Result<(), ControlError>,
) -> (Result<(), Refusal>, usize) {
    let directory = tempfile::tempdir().unwrap();
    let tried = Start {
        command: &|directory| {
            let mut command = Command::new(std::env::current_exe()?);
            command
                .args(["--exact", NAME, "--nocapture"])
                .env(MODE, mode)
                .env(DIRECTORY, directory);
            Ok(command)
        },
        window,
        patience,
    }
    .twice(directory.path());
    let pids = pids(directory.path());
    for pid in &pids {
        // SAFETY: signal 0 only asks whether the process exists.
        assert_eq!(unsafe { libc::kill(*pid, 0) }, -1, "a service goes on");
    }
    (tried, pids.len())
}

const LONG: Duration = Duration::from_secs(30);

#[test]
fn a_version_that_serves_a_window_after_each_of_two_starts_is_good() {
    let window = |socket: &Path| {
        assert!(socket.exists());
        Ok(())
    };
    let (tried, starts) = starting("serves", LONG, window);
    tried.unwrap();
    assert_eq!(starts, 2);
}

#[test]
fn a_version_that_does_not_come_up_is_refused_for_what_it_did() {
    let opens = |_: &Path| Ok(());
    for (mode, patience, starts, passing, reason) in [
        ("fails", LONG, 1, false, "ends when it starts"),
        ("refuses the store", LONG, 1, false, "can't use"),
        (
            "fails after a reboot",
            LONG,
            2,
            false,
            "ends when it starts",
        ),
        ("is killed", LONG, 1, true, "ends when it starts"),
        (
            "never serves",
            Duration::from_secs(5),
            1,
            true,
            "takes too long",
        ),
    ] {
        let (tried, started) = starting(mode, patience, opens);
        let refusal = tried.unwrap_err();
        assert_eq!((refusal.passing, started), (passing, starts), "{mode}");
        assert!(
            refusal.reason.contains(reason),
            "{mode}: {}",
            refusal.reason
        );
    }
}

#[test]
fn a_window_that_cannot_open_refuses_the_version_without_quoting_what_is_saved() {
    let refused = |_: &Path| {
        Err(ControlError::Remote {
            code: ProtocolErrorCode::Internal,
            message: "unknown state \"for nobody else\"".to_owned(),
            retryable: false,
        })
    };
    let (tried, _) = starting("serves", LONG, refused);
    let refusal = tried.unwrap_err();
    assert!(!refusal.passing);
    assert!(refusal.reason.contains("opens no window"));
    assert!(!refusal.reason.contains("nobody"), "{}", refusal.reason);
}

#[test]
fn a_window_that_only_takes_time_is_no_fault_of_the_version() {
    let late = |_: &Path| Err(ControlError::TerminalListTimeout);
    assert!(starting("serves", LONG, late).0.unwrap_err().passing);

    let busy = ControlError::Remote {
        code: ProtocolErrorCode::Internal,
        message: String::new(),
        retryable: true,
    };
    assert!(takes_time(&ControlError::NotSent(Box::new(busy))));
    assert!(takes_time(&ControlError::Connect(
        io::ErrorKind::TimedOut.into()
    )));
    assert!(!takes_time(&ControlError::Connect(
        io::ErrorKind::ConnectionRefused.into()
    )));
}
