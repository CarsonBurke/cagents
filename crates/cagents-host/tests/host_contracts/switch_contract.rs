//! Another version of the daemon takes the place of a running one. Nobody is
//! turned away meanwhile, what runs goes on, and a version that doesn't do
//! leaves the one from before in its place.

use crate::comes_back_contract::{SOON, Service, identity, kill_and_see_it_gone};
#[cfg(target_os = "linux")]
use crate::comes_back_contract::{SUPERVISOR, send};
use cagents::{
    control::ControlClient,
    daemon::supervision::TRIAL_ENV,
    model::{LaunchRecipe, TerminalContinuity, TerminalId, TerminalSession},
    terminal_ipc::any_version::{self, Answer, Ask, Hello, Refused, STATUS, STOP, Status, UPDATE},
};
use std::{
    collections::BTreeMap,
    fs,
    os::unix::{
        fs::{PermissionsExt, symlink},
        net::UnixStream,
    },
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

const LOOK_AGAIN: Duration = Duration::from_millis(20);

/// A version that waits in an installation where another one is selected. It is
/// beside the program under test so that a link to that is enough. Darwin tells
/// a process only one of its program's names, so there each version has a file
/// of its own.
struct Version {
    installation: tempfile::TempDir,
    tree: PathBuf,
}

impl Version {
    fn new(fill: impl FnOnce(&Path)) -> Self {
        let beside = crate::cli::cagentsd().parent().unwrap();
        let installation = tempfile::Builder::new()
            .prefix("switch-contract-")
            .tempdir_in(beside.canonicalize().unwrap())
            .unwrap();
        let root = installation.path();
        fs::write(root.join(".cagents-install-root"), "cagents install root\n").unwrap();
        for program in [
            "versions/one/bin/cagents",
            "versions/one/bin/cagentsd",
            "versions/one/bin/cagents-ui",
            "versions/two/bin/cagents",
            "versions/two/bin/cagents-ui",
        ] {
            let program = root.join(program);
            fs::create_dir_all(program.parent().unwrap()).unwrap();
            fs::write(&program, "").unwrap();
            fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        }
        fs::set_permissions(root.join("versions"), fs::Permissions::from_mode(0o700)).unwrap();
        symlink("versions/one", root.join("current")).unwrap();
        symlink("versions/two", root.join("next")).unwrap();
        let tree = root.join("versions/two");
        fill(&tree.join("bin/cagentsd"));
        Self { installation, tree }
    }

    /// What `link` in the installation leads to.
    fn linked(&self, link: &str) -> Option<PathBuf> {
        fs::read_link(self.installation.path().join(link)).ok()
    }

    fn that_works() -> Self {
        Self::new(place_built)
    }

    /// It starts only while there is no file `hold`.
    fn that_waits_for(hold: &Path) -> Self {
        Self::by_script(&format!(
            "while [ -e '{}' ]; do sleep 0.05; done\n",
            hold.display()
        ))
    }

    /// It does what `script` says and then works.
    fn by_script(script: &str) -> Self {
        Self::new(|program| {
            place_built(&program.with_file_name("cagentsd-itself"));
            let text = program.with_extension("text");
            let script = format!("#!/bin/sh\n{script}exec \"${{0%/*}}/cagentsd-itself\" \"$@\"\n");
            fs::write(&text, script).unwrap();
            fs::set_permissions(&text, fs::Permissions::from_mode(0o755)).unwrap();
            // Written by another process, or a test beside this one that starts
            // a process in this moment would have it open for writing.
            let copied = Command::new("cp").arg(&text).arg(program).status().unwrap();
            assert!(copied.success());
        })
    }

    /// Nobody can read the saved projects from when it starts until it has
    /// noticed that it can't. A service that is just opening them, as the one
    /// before it may be, gives them their usual mode back, so they are shut
    /// again and again.
    fn that_cannot_read_projects(service: &Service) -> Self {
        Self::by_script(&format!(
            "chmod 000 '{projects}'\n(while kill -0 $$ && ! grep -q '{noticed}' '{log}'; do \
             chmod 000 '{projects}'; sleep 0.02; done; chmod 600 '{projects}') 2>/dev/null &\n",
            projects = service.projects().display(),
            noticed = "the shared workspace is unavailable",
            log = service.fixture.root.path().join("daemon.log").display(),
        ))
    }

    fn that_ends_at_once() -> Self {
        Self::new(|program| {
            fs::write(program, "#!/bin/sh\nexit 1\n").unwrap();
            fs::set_permissions(program, fs::Permissions::from_mode(0o755)).unwrap();
        })
    }

    fn tree(&self) -> &Path {
        &self.tree
    }
}

fn place_built(program: &Path) {
    let built = crate::cli::cagentsd().canonicalize().unwrap();
    if cfg!(target_os = "macos") {
        fs::copy(built, program).unwrap();
    } else {
        fs::hard_link(built, program).unwrap();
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

    /// Asks for the version in `tree`, again as long as that can help: a
    /// service answers before its start is finished.
    fn update(&self, tree: &Path) {
        let answer = self.eventually("an answer that stays", || {
            let answer = self.answer(&Ask {
                to: Some(tree.to_owned()),
                ..Ask::new(UPDATE)
            });
            let refused = answer.refused.as_ref();
            (!refused.is_some_and(|refused| refused.retry)).then_some(answer)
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

    /// What whoever starts a service or installs holds meanwhile.
    fn launch_fence(&self) -> PathBuf {
        fs::read_dir(self.socket().ancestors().nth(2).unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.extension().is_some_and(|end| end == "update"))
            .unwrap()
    }

    fn data(&self) -> PathBuf {
        #[cfg(target_os = "macos")]
        {
            self.fixture
                .root
                .path()
                .join("home/Library/Application Support")
                .join(format!("dev.cagents.{}", cagents::instance::STORAGE_NAME))
        }
        #[cfg(not(target_os = "macos"))]
        {
            self.fixture
                .root
                .path()
                .join("data")
                .join(cagents::instance::STORAGE_NAME)
        }
    }

    /// Where the projects and chats are saved.
    fn projects(&self) -> PathBuf {
        self.data().join("workspace-model.sqlite3")
    }

    /// Has the saved projects and chats say that they are of layout `number`,
    /// and returns what they said before.
    fn change_layout(&self, number: u32) -> u32 {
        let store = rusqlite::Connection::open(self.projects()).unwrap();
        store.busy_timeout(SOON).unwrap();
        let before = store
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        store.pragma_update(None, "user_version", number).unwrap();
        before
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
        assert_eq!(failed.to.as_deref(), Some(tree));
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
        daemon.env(TRIAL_ENV, "10");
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

    // Once it is kept, it is what starts from now on, and has a supervisor of
    // its own version, which brings that version back.
    let own = service.eventually("supervisor of its own", || {
        Some(service.supervisor()).filter(|now| *now != supervisor)
    });
    assert_eq!(service.hello().pid, second);
    service.eventually("selected version", || {
        (version.linked("current") == Some("versions/two".into())).then_some(())
    });
    assert_eq!(version.linked("previous"), Some("versions/one".into()));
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
    assert_eq!(version.linked("current"), Some("versions/one".into()));
    assert_eq!(identity(&service.socket()), socket);
    echo.says_back(&service, "after");
    echo.shows(&service, "heard before");
}

/// Ends a version in its trial while `spoil` keeps the one from before from
/// going on, and returns the service once that version serves again. What
/// `spoil` did is undone by `mend` before that.
fn goes_on_without_the_one_before<T>(
    spoil: impl FnOnce(&Service) -> T,
    mend: impl FnOnce(&Service, T),
) -> (Service, Version) {
    let service = Service::start_with(|daemon| {
        daemon.env(TRIAL_ENV, "10");
    });
    let hold = service.fixture.root.path().join("hold");
    let version = Version::that_waits_for(&hold);
    service.update(version.tree());
    let second = service.served_by_another_than(service.first.id());
    // While it starts, it gives its folders their usual mode back.
    service.eventually("version that finished its start", || {
        service.hello().serving.then_some(())
    });

    fs::write(&hold, "").unwrap();
    let spoilt = spoil(&service);
    kill_and_see_it_gone(second);
    service.eventually("way on without the one from before", || {
        service.log().contains("can't go on").then_some(())
    });
    mend(&service, spoilt);
    fs::remove_file(&hold).unwrap();

    service.served_by_another_than(second);
    assert_eq!(service.hello().tree.as_deref(), Some(version.tree()));
    let trouble = service.status().trouble.unwrap();
    assert!(
        trouble.starts_with("This version goes on although it ended"),
        "{trouble}"
    );
    (service, version)
}

#[test]
fn a_version_stays_when_the_one_before_it_cannot_use_what_is_saved() {
    // For the one from before, the store is a newer version's by now. The one
    // on trial can use it, which here takes the test putting it back.
    let (service, version) = goes_on_without_the_one_before(
        |service| service.change_layout(1_000_000),
        |service, known| {
            service.change_layout(known);
        },
    );
    // Not before it has lived as long as in a trial.
    assert_eq!(version.linked("current"), Some("versions/one".into()));
    let supervisor = service.supervisor();
    service.eventually("selected version", || {
        (version.linked("current") == Some("versions/two".into())).then_some(())
    });
    // From now on it is an ordinary service, which comes back as itself.
    service.eventually("supervisor of its own", || {
        Some(service.supervisor()).filter(|now| *now != supervisor)
    });
    let third = service.hello().pid;
    kill_and_see_it_gone(third);
    service.served_by_another_than(third);
    assert_eq!(service.hello().tree.as_deref(), Some(version.tree()));
    assert_eq!(service.status().trouble, None);
}

#[test]
fn a_version_goes_on_but_is_not_selected_when_the_one_before_it_does_not_start() {
    let allow = |folder: &Path, mode| {
        fs::set_permissions(folder, fs::Permissions::from_mode(mode)).unwrap();
    };
    let (service, version) = goes_on_without_the_one_before(
        |service| allow(&service.data(), 0o000),
        |service, ()| allow(&service.data(), 0o700),
    );
    // What was in the way may pass, so the next ordinary start tries the one
    // from before. Until then this one comes back as itself.
    let third = service.hello().pid;
    kill_and_see_it_gone(third);
    service.served_by_another_than(third);
    assert_eq!(service.hello().tree.as_deref(), Some(version.tree()));
    thread::sleep(Duration::from_secs(11));
    assert_eq!(version.linked("current"), Some("versions/one".into()));
}

#[test]
fn a_version_that_ends_before_it_is_selected_leaves_that_to_the_next_one() {
    let service = Service::start_with(|daemon| {
        daemon.env(TRIAL_ENV, "5");
    });
    let version = Version::that_works();
    let root = version.installation.path();
    let writable = |mode| fs::set_permissions(root, fs::Permissions::from_mode(mode)).unwrap();
    writable(0o500);
    service.update(version.tree());
    let second = service.served_by_another_than(service.first.id());
    service.eventually("selection that failed", || {
        let log = service.log();
        log.contains("another is still what starts").then_some(())
    });
    writable(0o700);
    assert_eq!(version.linked("current"), Some("versions/one".into()));

    kill_and_see_it_gone(second);
    service.eventually("selected version", || {
        (version.linked("current") == Some("versions/two".into())).then_some(())
    });
    assert_eq!(service.hello().tree.as_deref(), Some(version.tree()));
    assert_eq!(version.linked("previous"), Some("versions/one".into()));
}

#[test]
fn a_version_that_cannot_open_the_saved_projects_leaves_the_one_before() {
    let service = Service::start();
    let version = Version::that_cannot_read_projects(&service);
    service.update(version.tree());

    let why = service.failure(version.tree());
    assert_eq!(why, "it can't open the saved projects");
    assert_eq!(service.hello().tree, None);
    assert_ne!(service.hello().pid, service.first.id());
    assert_eq!(version.linked("current"), Some("versions/one".into()));
}

#[test]
fn a_version_is_not_at_fault_for_projects_that_the_one_before_cannot_open_either() {
    let service = Service::start_with(|daemon| {
        daemon.env(TRIAL_ENV, "5");
    });
    let hold = service.fixture.root.path().join("hold");
    fs::write(&hold, "").unwrap();
    let version = Version::that_waits_for(&hold);
    service.update(version.tree());
    fs::set_permissions(service.projects(), fs::Permissions::from_mode(0o000)).unwrap();
    fs::remove_file(&hold).unwrap();

    service.eventually("selected version", || {
        (version.linked("current") == Some("versions/two".into())).then_some(())
    });
    assert_eq!(service.hello().tree.as_deref(), Some(version.tree()));
    assert_eq!(service.status().update_failed, None);
    let log = service.log();
    assert!(log.contains("the other version wasn't at fault"), "{log}");
}

/// Has the service and its supervisor go on when somebody hangs up on them.
#[cfg(target_os = "linux")]
fn outlives_its_terminal(daemon: &mut Command) {
    use std::{io, os::unix::process::CommandExt};

    // SAFETY: the hook only calls signal, which is async-signal-safe.
    unsafe {
        daemon.pre_exec(|| match libc::signal(libc::SIGHUP, libc::SIG_IGN) {
            libc::SIG_ERR => Err(io::Error::last_os_error()),
            _ => Ok(()),
        });
    }
}

/// An update in the moment in which another version stands by. The service was
/// asked to let go, and hears it once it is
/// [`continued`](Self::continue_service). The supervisor hears nothing until
/// the service has ended. Then the kernel may have it go on, but hangs up on it
/// first, which ends it unless it [`outlives_its_terminal`].
#[cfg(target_os = "linux")]
struct Between {
    service: Service,
    version: Version,
    first: u32,
    second: u32,
    supervisor: u32,
}

#[cfg(target_os = "linux")]
impl Between {
    fn of(service: Service) -> Self {
        let first = service.first.id();
        let supervisor = service.supervisor();
        let hold = service.fixture.root.path().join("hold");
        fs::write(&hold, "").unwrap();
        let version = Version::that_waits_for(&hold);
        service.wait_until_ready();
        service.update(version.tree());

        send(first, libc::SIGSTOP);
        fs::remove_file(&hold).unwrap();
        let second = service.eventually("version that stands by", || {
            // Until it runs its own program it is a copy of the supervisor,
            // with that one's name and all that it holds.
            let others = service
                .processes()
                .into_iter()
                .filter(|(pid, name)| ![first, supervisor].contains(pid) && name != SUPERVISOR);
            others
                .map(|(pid, _)| pid)
                .find(|pid| service.is_held_by(*pid))
        });
        // The service is asked right after that.
        thread::sleep(Duration::from_secs(1));
        send(supervisor, libc::SIGSTOP);
        Self {
            service,
            version,
            first,
            second,
            supervisor,
        }
    }

    fn continue_service(&self) {
        send(self.first, libc::SIGCONT);
    }

    /// Waits until the service has let go and ended.
    fn wait_until_nobody_serves(&self) {
        self.service.eventually("end of the service", || {
            let processes = self.service.processes();
            let left = processes.iter().any(|(pid, _)| *pid == self.first);
            (!left).then_some(())
        });
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_version_takes_the_place_when_the_supervisor_is_killed_between_the_two() {
    let service = Service::start();
    let echo = Echo::start(&service);
    echo.says_back(&service, "before");
    let between = Between::of(service);
    between.continue_service();
    between.wait_until_nobody_serves();
    // It may have ended with the service.
    send(between.supervisor, libc::SIGKILL);

    let service = &between.service;
    assert_eq!(
        service.served_by_another_than(between.first),
        between.second,
        "{}",
        service.log()
    );
    assert_eq!(
        service.hello().tree.as_deref(),
        Some(between.version.tree())
    );
    echo.says_back(service, "after");
    // It has a supervisor again, and is still on trial.
    assert_ne!(service.supervisor(), between.supervisor);
    service.wait_until_ready();
    kill_and_see_it_gone(between.second);
    service.served_by_another_than(between.second);
    assert_eq!(service.hello().tree, None);
}

#[cfg(target_os = "linux")]
#[test]
fn a_service_that_is_told_to_stop_between_two_versions_stays_away() {
    // Otherwise the supervisor ends before it hears anything else.
    let mut between = Between::of(Service::start_with(outlives_its_terminal));

    // Whoever stops the service then stops its supervisor, which hears that
    // once the service has ended.
    send(between.supervisor, libc::SIGTERM);
    between.continue_service();
    between.wait_until_nobody_serves();
    send(between.supervisor, libc::SIGCONT);
    between.service.assert_nobody_has_its_place();
    let log = between.service.log();
    assert!(
        log.contains("told to stop before it had the place"),
        "{log}"
    );
}

/// Whoever stops the service stops the process that the lease names.
#[cfg(target_os = "linux")]
#[test]
fn a_version_that_goes_on_alone_can_be_stopped_before_it_serves() {
    let mut between = Between::of(Service::start());
    // As a window does that starts.
    let window = fs::File::open(between.service.launch_fence()).unwrap();
    window.lock_shared().unwrap();
    kill_and_see_it_gone(between.supervisor);
    between.service.first.kill().unwrap();

    between.service.eventually("version that goes on", || {
        (between.service.recorded() == Some(between.second)).then_some(())
    });
    send(between.second, libc::SIGTERM);
    let told = Instant::now();
    between.service.assert_nobody_has_its_place();
    // By itself it gives up only after twice as long.
    assert!(
        told.elapsed() < Duration::from_secs(5),
        "{}",
        between.service.log()
    );
}

#[cfg(target_os = "linux")]
#[test]
fn an_update_that_ends_the_service_and_its_supervisor_gets_the_place_at_once() {
    let mut between = Between::of(Service::start());
    let update = fs::File::open(between.service.launch_fence()).unwrap();
    update.lock().unwrap();
    let begun = Instant::now();
    between.service.kill_for_good(between.first);
    // Otherwise it waits this long for the update to be over.
    assert!(
        begun.elapsed() < Duration::from_secs(10),
        "{}",
        between.service.log()
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_service_comes_back_when_nobody_is_left_to_take_its_place() {
    let between = Between::of(Service::start());
    kill_and_see_it_gone(between.second);
    kill_and_see_it_gone(between.supervisor);
    between.continue_service();

    let service = &between.service;
    service.served_by_another_than(between.first);
    assert_eq!(service.hello().tree, None);
    let log = service.log();
    assert!(log.contains("starting this one again"), "{log}");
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

/// Whoever installs waits until another version serves. In between, nobody
/// would be there for as long as the installer works.
#[test]
fn an_installer_that_waits_gets_no_place_between_two_versions() {
    let service = Service::start();
    let first = service.first.id();
    let version = Version::that_works();
    service.wait_until_ready();
    let installer = fs::File::open(service.launch_fence()).unwrap();
    let socket = service.socket();
    let waiting = thread::spawn(move || {
        let deadline = Instant::now() + SOON;
        loop {
            // The one that lets go has the fence first. That can be for a few
            // milliseconds only.
            while installer.try_lock().is_ok() {
                installer.unlock().unwrap();
                assert!(Instant::now() < deadline, "nobody took the fence");
                thread::sleep(Duration::from_millis(1));
            }
            installer.lock().unwrap();
            // Shorter than a version waits for the fence.
            let served = any_version::hello(&socket, Instant::now() + Duration::from_secs(5));
            installer.unlock().unwrap();
            // That one only looked who has the fence.
            if !matches!(&served, Ok(hello) if hello.pid == first) {
                return served;
            }
        }
    });
    service.update(version.tree());
    let second = service.served_by_another_than(first);
    let served = waiting.join().unwrap();
    assert!(
        matches!(&served, Ok(hello) if hello.pid == second),
        "the installer found {served:?}: {}",
        service.log()
    );
}

/// An installer keeps every service from starting while it works.
#[test]
fn a_service_lets_nobody_take_its_place_while_an_installer_works() {
    let service = Service::start();
    let first = service.first.id();
    let installer = fs::File::open(service.launch_fence()).unwrap();
    let hold = service.fixture.root.path().join("hold");
    let version = Version::that_waits_for(&hold);

    // Before that it refuses because it still starts.
    service.wait_until_ready();
    installer.lock().unwrap();
    let answer = service.answer(&Ask {
        to: Some(version.tree().to_owned()),
        ..Ask::new(UPDATE)
    });
    let refused = answer.refused.unwrap();
    assert!(refused.retry, "{refused:?}");
    assert_eq!(refused.reason.as_deref(), Some(Refused::UPDATE));
    installer.unlock().unwrap();

    // It begins after the other version was asked for.
    fs::write(&hold, "").unwrap();
    service.update(version.tree());
    installer.lock().unwrap();
    fs::remove_file(&hold).unwrap();
    service.eventually("end of the attempt", || {
        service.status().updating.is_none().then_some(())
    });
    assert_eq!(service.hello().pid, first);
    // Nothing is wrong with that version, and it can be asked for again.
    assert_eq!(service.status().update_failed, None);
    installer.unlock().unwrap();

    service.update(version.tree());
    service.served_by_another_than(first);
    assert_eq!(service.hello().tree.as_deref(), Some(version.tree()));
}

#[test]
fn going_back_during_the_first_minute_does_not_select_the_rejected_version() {
    let version = Version::that_works();
    let root = version.installation.path();
    let one = root.join("versions/one");
    let one_daemon = one.join("bin/cagentsd");
    fs::remove_file(&one_daemon).unwrap();
    place_built(&one_daemon);
    for program in ["versions/zero/bin/cagents", "versions/zero/bin/cagentsd"] {
        let program = root.join(program);
        fs::create_dir_all(program.parent().unwrap()).unwrap();
        fs::write(&program, "").unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    }
    symlink("versions/zero", root.join("previous")).unwrap();

    let service = Service::start_from(&one_daemon, |daemon| {
        daemon.env(TRIAL_ENV, "30");
    });
    let first = service.first.id();
    let supervisor = service.supervisor();
    assert_eq!(service.hello().tree.as_deref(), Some(one.as_path()));
    let echo = Echo::start(&service);
    echo.says_back(&service, "before");

    // Update to version two (on trial for 30 s).
    service.update(version.tree());
    let second = service.served_by_another_than(first);
    service.wait_until_ready();
    assert_eq!(service.hello().tree.as_deref(), Some(version.tree()));
    echo.says_back(&service, "during-trial");

    // Go back to version one before the trial ends. Version two must not be
    // kept as `current` and `previous` must stay `versions/zero`.
    service.update(&one);
    let third = service.served_by_another_than(second);
    service.wait_until_ready();
    assert_eq!(service.hello().tree.as_deref(), Some(one.as_path()));
    assert_eq!(version.linked("current"), Some("versions/one".into()));
    assert_eq!(version.linked("previous"), Some("versions/zero".into()));
    assert_eq!(service.supervisor(), supervisor);
    assert!(
        !service.log().contains("this version stays"),
        "{}",
        service.log()
    );
    echo.says_back(&service, "back");
    echo.shows(&service, "heard during-trial");

    // After returning, the supervisor still brings version one back on a crash.
    kill_and_see_it_gone(third);
    service.served_by_another_than(third);
    assert_eq!(service.hello().tree.as_deref(), Some(one.as_path()));
    assert_eq!(version.linked("current"), Some("versions/one".into()));
    assert_eq!(version.linked("previous"), Some("versions/zero".into()));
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
