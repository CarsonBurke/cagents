//! Which version's service runs on this computer, and whether this window
//! goes to that version's program because of it.

use std::{
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use cagents::{
    instance::{OwnedLock, owned_lock, runtime_directory},
    pinned_process::PinnedProcess,
    terminal_ipc::any_version::{self, Accepted, Answer, Ask, Hello},
};

const ANSWER: Duration = Duration::from_secs(2);
/// How long a service that ended is expected back soon.
const SOON: Duration = Duration::from_secs(10);
/// Between two looks for one that isn't.
const LATER: Duration = Duration::from_secs(5);
/// What the window the person works in is ahead of the others.
const OTHERS_WAIT: Duration = Duration::from_secs(1);

/// A program of another version, which this window's service belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Wanted {
    /// The run of the service, by its process number.
    pub(super) run: u32,
    pub(super) program: PathBuf,
}

impl Wanted {
    /// The folder of the version it belongs to.
    pub(super) fn tree(&self) -> Option<&Path> {
        self.program.ancestors().nth(2)
    }
}

/// Decides which program a window belongs to.
#[derive(Debug, Default)]
pub(super) struct Following {
    /// Nothing for a program that belongs to no version, as a source build,
    /// which follows none.
    own: Option<PathBuf>,
    /// The run whose program was tried: one that failed would fail again, and
    /// a window that shows it each time is worse than one that stays behind.
    tried: Option<u32>,
    wanted: Option<Wanted>,
    /// What was wanted, while its program gets ready.
    asked: Option<Wanted>,
}

impl Following {
    pub(super) fn new(own: Option<PathBuf>, tried: Option<u32>) -> Self {
        Self {
            own,
            tried,
            ..Self::default()
        }
    }

    /// Whether it can ever want anything.
    pub(super) fn follows(&self) -> bool {
        self.own.is_some()
    }

    /// The program this window should go to and hasn't asked for.
    pub(super) fn wanted(&self) -> Option<&Wanted> {
        self.wanted.as_ref()
    }

    /// What was asked for last, unless it failed or was called off.
    pub(super) fn asked(&self) -> Option<&Wanted> {
        self.asked.as_ref()
    }

    /// See [`cagents::window_words::TRIED`].
    pub(super) fn tried(&self) -> Option<u32> {
        self.tried
    }

    /// Takes in that `service` serves this computer now, and whether that
    /// changes what is wanted or makes what was asked for the wrong program.
    pub(super) fn meets(&mut self, service: &Hello) -> bool {
        let wanted = self.program_for(service);
        let mistaken = self
            .asked
            .take_if(|asked| asked.run != service.pid)
            .is_some();
        let changed = mistaken || wanted != self.wanted;
        self.wanted = wanted;
        changed
    }

    fn program_for(&self, service: &Hello) -> Option<Wanted> {
        let own = self.own.as_ref()?;
        let tree = service.tree.as_ref().filter(|tree| *tree != own)?;
        if !service.serving || self.tried == Some(service.pid) {
            return None;
        }
        let program = tree.join("bin/cagents-ui");
        runnable(&program).then_some(Wanted {
            run: service.pid,
            program,
        })
    }

    /// The program wanted now is asked for, and isn't a second time for the
    /// same run.
    pub(super) fn asks(&mut self) -> Option<Wanted> {
        let wanted = self.wanted.take()?;
        self.tried = Some(wanted.run);
        self.asked = Some(wanted.clone());
        Some(wanted)
    }

    /// The version whose program crashed before this one was started for the
    /// window: that of the run it tried, or else its own. Nothing if another
    /// service than that runs by now.
    pub(super) fn crashed_before(&self, service: &Hello) -> Option<PathBuf> {
        match self.tried {
            Some(run) if run == service.pid => service.tree.clone(),
            Some(_) => None,
            None => self.own.clone(),
        }
    }

    /// What was asked for is called off here, with nothing wrong with it.
    pub(super) fn calls_off(&mut self) {
        if let Some(asked) = self.asked.take() {
            self.tried = None;
            self.wanted.get_or_insert(asked);
        }
    }

    /// Marks the run that was just called off (`run`) as failed if no newer
    /// service has replaced it, returning its version folder so the service
    /// can hear of its crash.
    pub(super) fn failed_run(&mut self, run: u32) -> Option<PathBuf> {
        let wanted = self.wanted.take_if(|wanted| wanted.run == run)?;
        self.tried = Some(run);
        wanted.tree().map(Path::to_owned)
    }

    /// Nothing came of what was asked for.
    pub(super) fn failed(&mut self) {
        self.asked = None;
    }
}

fn runnable(program: &Path) -> bool {
    program
        .metadata()
        .is_ok_and(|file| file.is_file() && file.permissions().mode() & 0o111 != 0)
}

/// Tells `met` of each run of the service behind `socket` that serves, until
/// it no longer wants to know. A run that serves costs nothing until it ends.
pub(super) fn watch(
    socket: PathBuf,
    mut met: impl FnMut(Hello) -> bool + Send + 'static,
) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("window-follow".into())
        .spawn(move || {
            let mut missing = Instant::now();
            loop {
                let Some((service, process)) = serving(&socket) else {
                    std::thread::sleep(pause(missing.elapsed()));
                    continue;
                };
                if !met(service) {
                    return;
                }
                loop {
                    match process.wait_for_exit(Duration::from_secs(3600)) {
                        Ok(true) => break,
                        Ok(false) => {}
                        Err(error) => {
                            tracing::warn!(%error, "could not wait for the background service");
                            std::thread::sleep(LATER);
                            break;
                        }
                    }
                }
                missing = Instant::now();
            }
        })
        .map(drop)
}

/// Tells the service behind `socket` that a window's program of the version in
/// `tree` crashed, and `how`. While that version is on trial, the one before
/// it takes its place again.
pub(super) fn tell_of_crash(socket: PathBuf, tree: PathBuf, how: &str) -> std::io::Result<()> {
    let ask = Ask {
        to: Some(tree),
        why: Some(clause(how)),
        ..Ask::new(any_version::WINDOW_FAILED)
    };
    std::thread::Builder::new()
        .name("window-crash-told".into())
        .spawn(
            move || match any_version::ask(&socket, &ask, Instant::now() + ANSWER) {
                Ok(Answer {
                    window_failed: Some(Accepted { accepted }),
                    ..
                }) => {
                    tracing::info!(accepted, "the background service heard of a window's crash");
                }
                Ok(answer) => {
                    tracing::warn!(?answer, "the background service takes no word of a crash");
                }
                Err(error) => tracing::warn!(%error, "nobody was told of a window's crash"),
            },
        )
        .map(drop)
}

/// `how` as the service puts it into a sentence of its own. A program that
/// can't start says why in a whole one.
fn clause(how: &str) -> String {
    let how = how.trim().trim_end_matches('.');
    let mut letters = how.chars();
    match (letters.next(), letters.next()) {
        // Not a name in capitals.
        (Some(first), Some(second)) if !second.is_uppercase() => {
            first.to_lowercase().chain(how.chars().skip(1)).collect()
        }
        _ => how.to_owned(),
    }
}

fn pause(missing: Duration) -> Duration {
    if missing < SOON {
        (missing / 2).clamp(Duration::from_millis(25), Duration::from_millis(250))
    } else {
        LATER
    }
}

pub(super) fn serving_hello(socket: &Path) -> Option<Hello> {
    serving(socket).map(|(service, _)| service)
}

fn serving(socket: &Path) -> Option<(Hello, PinnedProcess)> {
    let ask = || {
        any_version::hello(socket, Instant::now() + ANSWER)
            .ok()
            .filter(|service| service.serving)
    };
    let process = PinnedProcess::open(ask()?.pid).ok()?;
    // The number may have gone to another process before it was pinned.
    let service = ask()?;
    (service.pid == process.pid()).then_some((service, process))
}

/// Held by the window that goes to its next program: only one does at a time,
/// so that many windows don't start as many programs at once.
#[derive(Debug, Default)]
pub struct Turn {
    _lock: Option<OwnedLock>,
}

/// Waits for this window's turn, and calls `then` with it.
pub(super) fn turn(focused: bool, then: impl FnOnce(Turn) + Send + 'static) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("window-turn".into())
        .spawn(move || {
            if !focused {
                std::thread::sleep(OTHERS_WAIT);
            }
            let lock = runtime_directory()
                .and_then(|runtime| owned_lock(&runtime.join("window-turn.lock"), libc::LOCK_EX));
            then(Turn {
                // Better all at once than never.
                _lock: lock
                    .inspect_err(|error| {
                        tracing::warn!(%error, "windows don't wait for each other");
                    })
                    .ok(),
            });
        })
        .map(drop)
}

#[cfg(test)]
mod tests {
    use std::{
        fs::Permissions,
        io::{Read as _, Write as _},
        os::unix::net::UnixListener,
        sync::{Arc, Mutex},
    };

    use super::*;

    struct Versions(tempfile::TempDir);

    impl Versions {
        fn of(names: &[&str]) -> Self {
            let versions = tempfile::tempdir().unwrap();
            for name in names {
                let bin = versions.path().join(name).join("bin");
                std::fs::create_dir_all(&bin).unwrap();
                let program = bin.join("cagents-ui");
                std::fs::write(&program, "").unwrap();
                std::fs::set_permissions(&program, Permissions::from_mode(0o755)).unwrap();
            }
            Self(versions)
        }

        fn tree(&self, name: &str) -> PathBuf {
            self.0.path().join(name)
        }

        fn service(&self, name: &str, pid: u32) -> Hello {
            Hello {
                tree: Some(self.tree(name)),
                pid,
                serving: true,
                ..Hello::default()
            }
        }

        fn wanted(&self, name: &str, run: u32) -> Wanted {
            Wanted {
                run,
                program: self.tree(name).join("bin/cagents-ui"),
            }
        }
    }

    #[test]
    fn a_window_belongs_to_the_version_of_its_service() {
        let versions = Versions::of(&["1", "2"]);
        let mut following = Following::new(Some(versions.tree("1")), None);
        assert!(!following.meets(&versions.service("1", 10)));
        assert_eq!(following.wanted(), None);

        assert!(following.meets(&versions.service("2", 11)));
        assert_eq!(following.wanted(), Some(&versions.wanted("2", 11)));
    }

    /// The menu starts the program `current` names, which stays the version
    /// before until the new service was healthy for a minute.
    #[test]
    fn a_window_opened_before_current_moves_goes_to_the_first_service_it_meets() {
        let versions = Versions::of(&["old", "new"]);
        std::os::unix::fs::symlink("old", versions.tree("current")).unwrap();
        let program = versions.tree("current").join("bin/cagents-ui");
        let own = program.canonicalize().unwrap();
        let own = own.ancestors().nth(2).unwrap();
        let mut following = Following::new(Some(own.to_owned()), None);
        assert!(following.meets(&versions.service("new", 10)));
        assert_eq!(following.asks(), Some(versions.wanted("new", 10)));
    }

    #[test]
    fn a_run_is_tried_once_and_the_next_one_anew() {
        let versions = Versions::of(&["1", "2"]);
        let mut following = Following::new(Some(versions.tree("1")), None);
        following.meets(&versions.service("2", 10));
        assert_eq!(following.asks(), Some(versions.wanted("2", 10)));
        following.failed();
        assert!(!following.meets(&versions.service("2", 10)));
        assert_eq!(following.asks(), None);
        assert!(following.meets(&versions.service("2", 11)));

        // A window that came back because the other program crashed.
        let mut back = Following::new(Some(versions.tree("1")), Some(10));
        assert!(!back.meets(&versions.service("2", 10)));
        assert!(back.meets(&versions.service("2", 11)));
    }

    /// The version before serves again, in a new run: whatever was tried for
    /// another one is no reason to stay.
    #[test]
    fn a_window_goes_back_with_its_service() {
        let versions = Versions::of(&["1", "2"]);
        let mut following = Following::new(Some(versions.tree("2")), Some(10));
        assert!(!following.meets(&versions.service("2", 11)));
        assert!(following.meets(&versions.service("1", 12)));
        assert_eq!(following.asks(), Some(versions.wanted("1", 12)));
    }

    #[test]
    fn a_service_that_changes_again_changes_what_is_wanted() {
        let versions = Versions::of(&["1", "2", "3"]);
        let mut following = Following::new(Some(versions.tree("1")), None);
        following.meets(&versions.service("2", 10));
        following.asks().unwrap();
        assert!(following.meets(&versions.service("3", 11)));
        assert_eq!(following.wanted(), Some(&versions.wanted("3", 11)));

        // Back to its own while the other one's program gets ready.
        following.asks().unwrap();
        assert!(following.meets(&versions.service("1", 12)));
        assert_eq!(following.wanted(), None);
    }

    /// The person had something open that would have been lost.
    #[test]
    fn what_was_called_off_here_is_asked_for_later() {
        let versions = Versions::of(&["1", "2"]);
        let mut following = Following::new(Some(versions.tree("1")), None);
        following.meets(&versions.service("2", 10));
        following.asks().unwrap();
        following.calls_off();
        assert_eq!(following.asks(), Some(versions.wanted("2", 10)));
    }

    #[test]
    fn a_window_stays_where_there_is_nothing_to_go_to() {
        let versions = Versions::of(&["1", "2"]);
        let mut nowhere = Following::new(None, None);
        assert!(!nowhere.follows());
        assert!(!nowhere.meets(&versions.service("2", 10)));

        let mut following = Following::new(Some(versions.tree("1")), None);
        // It starts, or stops.
        assert!(!following.meets(&Hello {
            serving: false,
            ..versions.service("2", 10)
        }));
        // It runs from a source tree.
        assert!(!following.meets(&Hello {
            tree: None,
            ..versions.service("2", 10)
        }));
        // Its version comes without a window, or was removed.
        assert!(!following.meets(&versions.service("3", 10)));
        let program = versions.tree("2").join("bin/cagents-ui");
        std::fs::set_permissions(&program, Permissions::from_mode(0o644)).unwrap();
        assert!(!following.meets(&versions.service("2", 10)));
    }

    /// A process that serves for as long as it lives.
    struct Run(std::process::Child);

    impl Run {
        fn new() -> Self {
            Self(
                std::process::Command::new("sleep")
                    .arg("600")
                    .spawn()
                    .unwrap(),
            )
        }
    }

    impl Drop for Run {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    fn each_run_of_the_service_is_met_once() {
        let versions = Versions::of(&["1", "2"]);
        let socket = versions.0.path().join("socket");
        let listener = UnixListener::bind(&socket).unwrap();
        let (first, second) = (Run::new(), Run::new());
        let serves = Arc::new(Mutex::new(versions.service("1", first.0.id())));
        let answers = Arc::clone(&serves);
        std::thread::spawn(move || {
            for client in listener.incoming() {
                let mut client = client.unwrap();
                let mut length = [0; 4];
                // Whoever only looked whether somebody listens.
                if client.read_exact(&mut length).is_err() {
                    continue;
                }
                let mut ask = vec![0; u32::from_be_bytes(length) as usize];
                client.read_exact(&mut ask).unwrap();
                let hello = serde_json::json!({ "hello": &*answers.lock().unwrap() });
                let hello = serde_json::to_vec(&hello).unwrap();
                let length = u32::try_from(hello.len()).unwrap().to_be_bytes();
                client.write_all(&[&length[..], &hello].concat()).unwrap();
            }
        });
        let (says, met) = std::sync::mpsc::channel();
        watch(socket, move |service| says.send(service.pid).is_ok()).unwrap();
        let next = || met.recv_timeout(cagents::test_timing::EVENTUALLY).unwrap();
        assert_eq!(next(), first.0.id());

        // The next one starts beside it, and serves once it has ended.
        let mut starting = versions.service("2", second.0.id());
        starting.serving = false;
        *serves.lock().unwrap() = starting;
        drop(first);
        std::thread::sleep(Duration::from_millis(100));
        assert!(met.try_recv().is_err());
        serves.lock().unwrap().serving = true;
        assert_eq!(next(), second.0.id());
    }

    #[test]
    fn the_service_hears_which_versions_window_crashed_and_how() {
        let versions = Versions::of(&["2"]);
        let socket = versions.tree("cagentsd.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        tell_of_crash(socket, versions.tree("2"), "The settings can't be read.").unwrap();
        let (mut client, _) = listener.accept().unwrap();
        let mut length = [0; 4];
        client.read_exact(&mut length).unwrap();
        let mut asked = vec![0; u32::from_be_bytes(length) as usize];
        client.read_exact(&mut asked).unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&asked).unwrap(),
            serde_json::json!({
                "ask": "window_failed",
                "to": versions.tree("2"),
                "why": "the settings can't be read",
            })
        );
        assert_eq!(
            clause("its window crashed (signal 11)"),
            "its window crashed (signal 11)"
        );
        assert_eq!(clause("GPU lost"), "GPU lost");
    }

    /// Only the service whose version it was may give way for it.
    #[test]
    fn a_crash_before_this_program_is_the_version_that_was_tried_or_its_own() {
        let versions = Versions::of(&["1", "2"]);
        let back = Following::new(Some(versions.tree("1")), Some(10));
        let crashed = |service: &str, run| back.crashed_before(&versions.service(service, run));
        assert_eq!(crashed("2", 10), Some(versions.tree("2")));
        assert_eq!(crashed("1", 11), None);

        let again = Following::new(Some(versions.tree("2")), None);
        assert_eq!(
            again.crashed_before(&versions.service("2", 10)),
            Some(versions.tree("2"))
        );
        assert_eq!(versions.wanted("2", 10).tree(), Some(&*versions.tree("2")));
    }

    #[test]
    fn a_service_is_looked_for_often_while_it_is_replaced() {
        assert_eq!(pause(Duration::ZERO), Duration::from_millis(25));
        assert_eq!(pause(SOON / 2), Duration::from_millis(250));
        assert_eq!(pause(SOON), LATER);
    }
}
