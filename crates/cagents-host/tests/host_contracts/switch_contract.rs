//! Another version of the daemon takes the place of a running one. Nobody is
//! turned away meanwhile, what runs goes on, and a version that doesn't do
//! leaves the one from before in its place.

use crate::comes_back_contract::{SOON, Service, identity, kill_and_see_it_gone};
use cagents::{
    control::ControlClient,
    daemon::supervision::TRIAL_ENV,
    model::{LaunchRecipe, TerminalContinuity, TerminalId, TerminalSession},
    terminal_ipc::any_version::{self, Answer, Ask, Hello, STATUS, STOP, Status, UPDATE},
};
use std::{
    collections::BTreeMap,
    fs,
    os::unix::{fs::PermissionsExt, net::UnixStream},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

const LOOK_AGAIN: Duration = Duration::from_millis(20);

/// The folder of a version, beside the program under test so that a link to it
/// is enough. Darwin tells a process only one of its program's names, so there
/// each version has a file of its own.
struct Version(tempfile::TempDir);

impl Version {
    fn new(fill: impl FnOnce(&Path)) -> Self {
        let beside = crate::cli::cagentsd().parent().unwrap();
        let tree = tempfile::Builder::new()
            .prefix("switch-contract-")
            .tempdir_in(beside.canonicalize().unwrap())
            .unwrap();
        fs::create_dir(tree.path().join("bin")).unwrap();
        fill(&tree.path().join("bin/cagentsd"));
        Self(tree)
    }

    fn that_works() -> Self {
        Self::new(|program| {
            let built = crate::cli::cagentsd().canonicalize().unwrap();
            if cfg!(target_os = "macos") {
                fs::copy(built, program).unwrap();
            } else {
                fs::hard_link(built, program).unwrap();
            }
        })
    }

    fn that_ends_at_once() -> Self {
        Self::new(|program| {
            fs::write(program, "#!/bin/sh\nexit 1\n").unwrap();
            fs::set_permissions(program, fs::Permissions::from_mode(0o755)).unwrap();
        })
    }

    fn tree(&self) -> &Path {
        self.0.path()
    }
}

impl Service {
    fn ask(&self, ask: &Ask) -> Result<Answer, any_version::AskError> {
        any_version::ask(&self.socket(), ask, Instant::now() + SOON)
    }

    /// Asks until there is an answer: a service that lets go closes the
    /// connection on a question.
    fn answer(&self, ask: &Ask) -> Answer {
        self.eventually("an answer", || self.ask(ask).ok())
    }

    fn status(&self) -> Status {
        self.answer(&Ask::new(STATUS)).status.unwrap()
    }

    fn hello(&self) -> Hello {
        self.eventually("a greeting", || {
            any_version::hello(&self.socket(), Instant::now() + SOON).ok()
        })
    }

    fn update(&self, tree: &Path) {
        let answer = self.answer(&Ask {
            to: Some(tree.to_owned()),
            ..Ask::new(UPDATE)
        });
        assert!(
            answer
                .update
                .as_ref()
                .is_some_and(|accepted| accepted.accepted),
            "{answer:?}: {}",
            self.log()
        );
    }

    fn eventually<T>(&self, what: &str, mut look: impl FnMut() -> Option<T>) -> T {
        let deadline = Instant::now() + SOON;
        loop {
            if let Some(found) = look() {
                return found;
            }
            assert!(Instant::now() < deadline, "no {what}: {}", self.log());
            thread::sleep(LOOK_AGAIN);
        }
    }

    /// Why the last version that was asked for isn't used.
    fn failure(&self, tree: &Path) -> String {
        let failed = self.eventually("word of the update", || self.status().update_failed);
        assert_eq!(failed.to, tree);
        failed.why
    }
}

/// A terminal that says back what it hears.
struct Echo(TerminalId);

impl Echo {
    fn start(service: &Service) -> Self {
        let directory = service.fixture.root.path().join("project");
        let recipe = LaunchRecipe {
            program: "/bin/sh".into(),
            arguments: vec![
                "-c".into(),
                r#"while IFS= read -r line; do printf '%s heard %s\n' "$$" "$line"; done"#.into(),
            ],
            working_directory: directory,
            environment: BTreeMap::new(),
            unset_environment: Default::default(),
        };
        let session = TerminalSession {
            id: TerminalId::new(),
            launch: recipe.clone(),
            owned_codex_listener: None,
            predecessor: None,
            recovery_origin: None,
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::RelaunchAvailable {
                recipe,
                last_exit: None,
            },
        };
        let id = session.id;
        ControlClient::connect(&service.socket())
            .unwrap()
            .spawn(session, Default::default())
            .unwrap();
        Self(id)
    }

    fn says_back(&self, service: &Service, word: &str) {
        let mut control = service.eventually("connection", || {
            let mut control = ControlClient::connect(&service.socket()).ok()?;
            control
                .write(self.0, format!("{word}\n").into_bytes())
                .ok()?;
            Some(control)
        });
        control
            .wait_for_text(self.0, &format!("heard {word}"), SOON)
            .unwrap_or_else(|error| panic!("{word}: {error}: {}", service.log()));
    }

    /// What it has said so far, as whoever looks at it now sees it.
    fn shows(&self, service: &Service, text: &str) {
        ControlClient::connect(&service.socket())
            .unwrap()
            .wait_for_text(self.0, text, SOON)
            .unwrap_or_else(|error| panic!("{text}: {error}: {}", service.log()));
    }
}

/// Connects again and again, as windows and commands do.
struct Callers {
    done: Arc<AtomicBool>,
    calling: thread::JoinHandle<Result<Duration, String>>,
}

impl Callers {
    fn start(socket: PathBuf) -> Self {
        let done = Arc::new(AtomicBool::new(false));
        let calling = thread::spawn({
            let done = Arc::clone(&done);
            move || {
                let (mut longest, mut answered) = (Duration::ZERO, Instant::now());
                while !done.load(Ordering::Relaxed) {
                    let mut connection = UnixStream::connect(&socket)
                        .map_err(|error| format!("a caller was turned away: {error}"))?;
                    let deadline = Instant::now() + SOON;
                    if any_version::ask_on(&mut connection, &Ask::new(STATUS), deadline).is_ok() {
                        longest = longest.max(answered.elapsed());
                        answered = Instant::now();
                    }
                    thread::sleep(LOOK_AGAIN);
                }
                Ok(longest)
            }
        });
        Self { done, calling }
    }

    /// The longest that nobody got an answer.
    fn stop(self) -> Duration {
        self.done.store(true, Ordering::Relaxed);
        self.calling.join().unwrap().unwrap()
    }
}

#[test]
fn another_version_takes_the_place_of_a_running_one() {
    let service = Service::start_with(|daemon| {
        daemon.env(TRIAL_ENV, "3");
    });
    let first = service.first.id();
    let supervisor = service.supervisor();
    let socket = identity(&service.socket());
    assert_eq!(service.hello().tree, None);
    let echo = Echo::start(&service);
    echo.says_back(&service, "before");
    let version = Version::that_works();
    let callers = Callers::start(service.socket());

    // Whoever is connected hears what goes on, until this one lets go.
    let mut connection = UnixStream::connect(service.socket()).unwrap();
    service.update(version.tree());
    if let Ok(answer) =
        any_version::ask_on(&mut connection, &Ask::new(STATUS), Instant::now() + SOON)
    {
        assert_eq!(
            answer.status.unwrap().updating.as_deref(),
            Some(version.tree())
        );
    }
    let second = service.served_by_another_than(first);

    let hello = service.hello();
    assert_eq!(hello.pid, second);
    assert_eq!(hello.tree.as_deref(), Some(version.tree()));
    assert_eq!(identity(&service.socket()), socket);
    echo.says_back(&service, "after");
    echo.shows(&service, "heard before");
    let longest = callers.stop();
    eprintln!("nobody got an answer for {longest:?}: {}", service.log());
    let status = service.status();
    assert_eq!((status.updating, status.update_failed), (None, None));

    // Once it is kept, it has a supervisor of its own version, which brings
    // that version back.
    let own = service.eventually("supervisor of its own", || {
        Some(service.supervisor()).filter(|now| *now != supervisor)
    });
    assert_eq!(service.hello().pid, second);
    kill_and_see_it_gone(second);
    service.served_by_another_than(second);
    assert_eq!(service.hello().tree.as_deref(), Some(version.tree()));
    assert_eq!(service.supervisor(), own);
    echo.says_back(&service, "again");
}

#[test]
fn a_version_that_ends_in_its_trial_leaves_the_one_before() {
    let service = Service::start();
    let socket = identity(&service.socket());
    let echo = Echo::start(&service);
    echo.says_back(&service, "before");
    let version = Version::that_works();

    service.update(version.tree());
    let second = service.served_by_another_than(service.first.id());
    assert_eq!(service.hello().tree.as_deref(), Some(version.tree()));
    kill_and_see_it_gone(second);
    service.served_by_another_than(second);

    assert_eq!(service.hello().tree, None);
    let why = service.failure(version.tree());
    assert!(why.starts_with("it ended"), "{why}");
    assert_eq!(identity(&service.socket()), socket);
    echo.says_back(&service, "after");
    echo.shows(&service, "heard before");
}

#[test]
fn a_trial_goes_on_when_its_supervisor_is_killed() {
    let service = Service::start_with(|daemon| {
        daemon.env(TRIAL_ENV, "20");
    });
    let supervisor = service.supervisor();
    let echo = Echo::start(&service);
    echo.says_back(&service, "before");
    let version = Version::that_works();

    service.update(version.tree());
    let second = service.served_by_another_than(service.first.id());
    kill_and_see_it_gone(supervisor);
    // The next one is of the version on trial, and still brings the one from
    // before back.
    service.eventually("another supervisor", || {
        Some(service.supervisor()).filter(|now| *now != supervisor)
    });
    kill_and_see_it_gone(second);
    service.served_by_another_than(second);

    assert_eq!(service.hello().tree, None);
    let why = service.failure(version.tree());
    assert!(why.starts_with("it ended"), "{why}");
    echo.says_back(&service, "after");
}

#[test]
fn a_version_that_does_not_start_changes_nothing() {
    let service = Service::start();
    let first = service.first.id();
    let nowhere = service.answer(&Ask {
        to: Some(service.fixture.root.path().join("nowhere")),
        ..Ask::new(UPDATE)
    });
    assert!(nowhere.refused.is_some(), "{nowhere:?}");

    let version = Version::that_ends_at_once();
    service.update(version.tree());
    let why = service.failure(version.tree());
    // A test beside this one that starts a process in this moment still has
    // the script open for writing.
    assert!(
        why.starts_with("it ended before it was ready") || why.starts_with("it can't be started"),
        "{why}"
    );
    assert_eq!(service.hello().pid, first);
    assert_eq!(service.status().updating, None);
}

#[test]
fn a_service_that_is_told_to_stop_during_an_update_stays_away() {
    let mut service = Service::start();
    let version = Version::that_works();
    service.update(version.tree());
    service.eventually("stop", || {
        service
            .ask(&Ask {
                anyway: true,
                ..Ask::new(STOP)
            })
            .ok()?
            .stop
    });
    service.assert_stays_away();
}
