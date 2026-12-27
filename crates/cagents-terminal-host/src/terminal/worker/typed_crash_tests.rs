//! A real program behind a real holder gets what is typed while the process
//! that owns the terminal is killed again and again.

use std::{
    collections::BTreeSet,
    fs,
    io::{BufRead, BufReader, Read, Write},
    path::Path,
    process::{Child, Stdio},
};

use super::{tests::shell_session, *};
use crate::{
    terminal::typing::{Known, TypedInput, TypingReply},
    test_timing::EVENTUALLY,
};

const FIXTURE: &str = "CAGENTS_TYPED_CRASH_FIXTURE";
/// Set for a daemon that only measures.
const COST: &str = "CAGENTS_TYPED_COST_FIXTURE";
const NAME: &str =
    "terminal::worker::typed_crash_tests::what_is_typed_survives_killed_daemons_exactly_once";
const DAEMONS: usize = 8;
/// What each daemon answers for, and what it is killed with on the way.
const ANSWERED: u64 = 40;
const UNANSWERED: u64 = 12;

fn letter(action: KeyAction) -> KeyInput {
    KeyInput {
        action,
        key: TerminalKey::Character('a'),
        modifiers: KeyModifiers::default(),
        text: Some("a".into()),
        unshifted_codepoint: Some('a'),
    }
}

/// Holds the terminal under `directory`, starting it if there is none, and
/// types what it reads.
fn daemon(directory: &Path) -> ! {
    let name = Uuid::new_v4().to_string();
    let proof = crate::model::HostSessionProof {
        host_session_id: crate::model::HostSessionId::new(name.clone()),
        boot_id: crate::daemon::read_boot_id().unwrap(),
        host_incarnation: crate::model::HostIncarnation::new(name),
    };
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let holders = paths.directory.join("holders");
    let records = crate::terminal::holder::discover(&holders, &proof.boot_id).unwrap();
    let (mut recovery, adoption) = if let [record] = records.as_slice() {
        let socket = crate::terminal::holder::socket(&holders, record.terminal);
        let (mut recovery, _) = holder::inspect(&socket, record, &proof).unwrap();
        recovery.previous_sources.push(recovery.source.clone());
        (recovery, Some(socket))
    } else {
        // Raw, and with releases reported.
        let mut source =
            shell_session("stty raw -echo; printf '\\033[>11uready'; exec cat >> \"$RECEIVED\"");
        source.launch.environment.insert(
            "RECEIVED".into(),
            directory.join("received").to_string_lossy().into_owned(),
        );
        (
            crate::terminal::holder::Recovery {
                source,
                previous_sources: Vec::new(),
                relaunches: Vec::new(),
                options: crate::terminal::TerminalSpawnOptions::default(),
                execution_environment: None,
                execution_recipe: None,
                archived_history: None,
                launched_ceiling: None,
            },
            None,
        )
    };
    recovery.source.continuity = crate::model::TerminalContinuity::DetachedSameBoot {
        host_session_id: proof.host_session_id,
        boot_id: proof.boot_id,
        host_incarnation: proof.host_incarnation,
    };
    let adopted = adoption.is_some();
    let handle = TerminalHandle::spawn(
        recovery.source.clone(),
        TerminalConfig {
            holder_recovery: Some(recovery),
            adoption,
            ..TerminalConfig::default()
        },
        |_| {},
    )
    .unwrap();
    super::tests::wait_for_text(
        &handle,
        if adopted && !cfg!(any(target_os = "linux", target_os = "macos")) {
            "Earlier terminal output was not kept"
        } else {
            "ready"
        },
    );
    if std::env::var_os(COST).is_some() {
        measure(&handle, &directory.join("received"));
    }
    for line in std::io::stdin().lines() {
        let (input, typing): (Option<TypedInput>, InputNumber) = {
            let (input, execution, writer, number, first) =
                serde_json::from_str(&line.unwrap()).unwrap();
            (
                input,
                InputNumber {
                    execution,
                    writer,
                    number,
                    after: 0,
                    first,
                },
            )
        };
        let reply = match input {
            Some(input) => {
                match handle.claim_input(typing).unwrap() {
                    Claimed::New(claim) => handle.type_in(input, claim).unwrap(),
                    Claimed::Taken => {}
                    Claimed::Missing => panic!("{typing:?} follows nothing"),
                }
                handle.typing(typing.writer)
            }
            None => handle.begin_typing(typing.writer, typing.first),
        };
        let TypingReply {
            execution, known, ..
        } = reply.unwrap();
        let reply = (execution, known.before, known.through, known.uncertain);
        println!("\ntyped {}", serde_json::to_string(&reply).unwrap());
    }
    panic!("its parent kills it");
}

/// Times keys from the request to the byte that the program passes on, by
/// turns without a number and with one.
fn measure(handle: &TerminalHandle, received: &Path) -> ! {
    const KEYS: u64 = 4000;
    let mut received = fs::File::open(received).unwrap();
    let writer = Uuid::new_v4();
    handle.begin_typing(writer, 1).unwrap();
    let mut times = [Vec::new(), Vec::new()];
    for number in 1..=KEYS {
        for (numbered, times) in times.iter_mut().enumerate() {
            let input = TypedInput::Bytes(vec![b'a']);
            let began = Instant::now();
            let claim = if numbered == 0 {
                InputClaim::default()
            } else {
                let number = InputNumber {
                    execution: None,
                    writer,
                    number,
                    after: 0,
                    first: number,
                };
                match handle.claim_input(number).unwrap() {
                    Claimed::New(claim) => claim,
                    other => panic!("{number:?}: {other:?}"),
                }
            };
            handle.type_in(input, claim).unwrap();
            handle.typing(writer).unwrap();
            received.read_exact(&mut [0]).unwrap();
            times.push(began.elapsed());
        }
    }
    for (kind, times) in ["without a number", "with one"].into_iter().zip(&mut times) {
        times.sort_unstable();
        let at = |percent: usize| times[times.len() * percent / 100];
        println!(
            "\ncost {kind}: median {:?}, 95% {:?}, 99% {:?}, longest {:?}",
            at(50),
            at(95),
            at(99),
            times.last().unwrap()
        );
    }
    std::process::exit(0);
}

struct Daemon {
    process: Child,
    replies: std::io::Lines<BufReader<std::process::ChildStdout>>,
}

impl Daemon {
    fn start(directory: &Path) -> Self {
        Self::with(directory, |_| {})
    }

    fn with(directory: &Path, set: impl FnOnce(&mut std::process::Command)) -> Self {
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", NAME, "--nocapture"])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", directory)
            .env("XDG_RUNTIME_DIR", directory)
            .env(FIXTURE, directory)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        set(&mut command);
        let mut process = command.spawn().unwrap();
        let replies = BufReader::new(process.stdout.take().unwrap()).lines();
        Self { process, replies }
    }

    fn send(&mut self, input: Option<&TypedInput>, number: InputNumber) {
        let InputNumber {
            execution,
            writer,
            number,
            first,
            ..
        } = number;
        let request = serde_json::to_string(&(input, execution, writer, number, first)).unwrap();
        writeln!(self.process.stdin.as_ref().unwrap(), "{request}").unwrap();
    }

    fn reply(&mut self) -> TypingReply {
        let reply = self
            .replies
            .by_ref()
            .map(Result::unwrap)
            .find_map(|line| line.strip_prefix("typed ").map(str::to_owned))
            .expect("the daemon answers");
        let (execution, before, through, uncertain) = serde_json::from_str(&reply).unwrap();
        TypingReply {
            execution,
            taken: true,
            known: Known {
                before,
                through,
                uncertain,
            },
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

/// Ends the holder and its program however the test ends.
pub(super) struct Holders(PathBuf);

impl Holders {
    /// Those of a daemon whose runtime directory is `directory`.
    pub(super) fn under(directory: &Path) -> Self {
        let runtime = directory.join(crate::instance::runtime_subdirectory());
        Self(runtime.join("holders"))
    }
}

impl Drop for Holders {
    fn drop(&mut self) {
        let Ok(boot) = crate::daemon::read_boot_id() else {
            return;
        };
        for record in crate::terminal::holder::discover(&self.0, &boot).unwrap_or_default() {
            for process in [&record.root, &record.holder] {
                if process.is_current() {
                    // SAFETY: the start time names this test's own process.
                    unsafe { libc::kill(process.pid, libc::SIGKILL) };
                }
            }
        }
    }
}

#[test]
fn what_is_typed_survives_killed_daemons_exactly_once() {
    if let Some(directory) = std::env::var_os(FIXTURE) {
        daemon(Path::new(&directory));
    }
    let directory = tempfile::tempdir().unwrap();
    let _holders = Holders::under(directory.path());
    let writer = Uuid::new_v4();
    // The first input is a key that stays down until the last one.
    let last = 1 + DAEMONS as u64 * (ANSWERED + UNANSWERED) + 1;
    let input = |number: u64| match number {
        1 => TypedInput::Key(letter(KeyAction::Press)),
        // Crash history replays the kitty keyboard mode across SIGKILL on Linux and macOS.
        _ if number == last && cfg!(any(target_os = "linux", target_os = "macos")) => {
            TypedInput::HeldKey(letter(KeyAction::Release))
        }
        _ if number == last => TypedInput::Bytes(b"done\n".to_vec()),
        _ => TypedInput::Bytes(format!("{number}\n").into_bytes()),
    };
    let mut execution = None;
    let mut first = 1;
    let mut next = 1;
    let mut uncertain = BTreeSet::new();
    for daemon in 0..=DAEMONS {
        let mut host = Daemon::start(directory.path());
        let mut number = InputNumber {
            execution: None,
            writer,
            number: 0,
            after: 0,
            first,
        };
        host.send(None, number);
        let TypingReply {
            execution: runs,
            known,
            ..
        } = host.reply();
        assert_eq!(*execution.get_or_insert(runs), runs);
        assert_eq!(known.before, daemon > 0);
        if known.uncertain != 0 {
            uncertain.insert(known.uncertain);
        }
        number.execution = Some(runs);
        first = known.through + 1;
        let answered = if daemon == DAEMONS {
            last
        } else {
            (daemon as u64 + 1) * (ANSWERED + UNANSWERED) - UNANSWERED + 1
        };
        // Sends again what isn't settled, and types on.
        let unsettled = first;
        for typed in unsettled..=answered {
            number.number = typed;
            number.first = first;
            host.send(Some(&input(typed)), number);
            first = first.max(host.reply().known.through + 1);
        }
        next = next.max(answered + 1);
        if daemon == DAEMONS {
            let deadline = Instant::now() + EVENTUALLY;
            while first <= last {
                assert!(Instant::now() < deadline, "{first} was never settled");
                thread::sleep(Duration::from_millis(1));
                number.first = first;
                host.send(None, number);
                first = first.max(host.reply().known.through + 1);
            }
            break;
        }
        for typed in next..next + UNANSWERED {
            number.number = typed;
            number.first = first;
            host.send(Some(&input(typed)), number);
        }
        next += UNANSWERED;
        // Drops with a kill, wherever it is by now.
    }

    let received = directory.path().join("received");
    let expected = (2..last)
        .filter(|number| !uncertain.contains(number))
        .map(|number| number.to_string())
        .collect::<Vec<_>>();
    let end_marker = if cfg!(any(target_os = "linux", target_os = "macos")) {
        ":3u"
    } else {
        "done\n"
    };
    let deadline = Instant::now() + EVENTUALLY;
    let text = loop {
        let text = fs::read_to_string(&received).unwrap_or_default();
        if text.ends_with(end_marker) {
            break text;
        }
        assert!(Instant::now() < deadline, "no release in {text:?}");
        thread::sleep(Duration::from_millis(5));
    };
    let (press, rest) = text.split_once('u').unwrap();
    assert!(press.starts_with("\x1b[97"), "{press:?}");
    let lines = if cfg!(any(target_os = "linux", target_os = "macos")) {
        let (lines, release) = rest.rsplit_once('\n').unwrap();
        assert_eq!(release.matches('\x1b').count(), 1, "{release:?}");
        lines
    } else {
        rest.strip_suffix("done\n").unwrap()
    };
    // One that may have arrived may stand there or not, but only once.
    let mut arrived = lines.lines().collect::<Vec<_>>();
    arrived.dedup_by(|one, other| {
        let same = one == other;
        assert!(!same, "{one} arrived twice");
        same
    });
    arrived.retain(|line| {
        line.parse()
            .map_or(true, |number| !uncertain.contains(&number))
    });
    assert_eq!(arrived, expected);
    println!("{} uncertain of {last}", uncertain.len());
}

/// What the record adds to a key, where the record of a real terminal is.
#[test]
#[ignore = "a measurement; run on fw16 with --ignored --nocapture"]
fn what_a_recorded_key_costs() {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").expect("a runtime directory");
    let directory = tempfile::tempdir_in(runtime).unwrap();
    let _holders = Holders::under(directory.path());
    let received = std::ffi::CString::new(
        directory
            .path()
            .join("received")
            .into_os_string()
            .into_encoded_bytes(),
    )
    .unwrap();
    // SAFETY: the path ends in NUL and outlives the call.
    assert_eq!(unsafe { libc::mkfifo(received.as_ptr(), 0o600) }, 0);
    let mut daemon = Daemon::with(directory.path(), |command| {
        command.env(COST, "1");
    });
    let mut costs = 0;
    for line in daemon.replies.by_ref().map(Result::unwrap) {
        if let Some(cost) = line.strip_prefix("cost ") {
            println!("{cost}");
            costs += 1;
        }
    }
    assert_eq!(costs, 2);
}
