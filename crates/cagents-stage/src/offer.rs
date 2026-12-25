//! Offers a version only once it has shown on this computer, with copies of
//! what is stored here, that it works.

use crate::{Error, Event, Result, Stager, failed, newer, only_one};
use cagents_install::{Install, Lock, State, Tree, Wanted};
use serde::Deserialize;
use std::{
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom},
    os::unix::{fs::DirBuilderExt, process::CommandExt},
    path::Path,
    process::{Child, Command, ExitStatus, Stdio},
    thread,
    time::{Duration, Instant},
};

/// `cagentsd --try-out FOLDER` copies the stores into the empty FOLDER, starts
/// on the copies as it would on the real ones, and says how that went in one
/// line of JSON. With `--back` it starts on the copies an earlier try-out left
/// there, its own or another version's, and writes to them: the way back has
/// to work too, with what is stored on this very computer.
///
/// Its standard input stays open for as long as somebody waits for the answer.
/// Once it is closed nobody does, and it ends at once.
pub const TRY_OUT: &str = "--try-out";
pub const BACK: &str = "--back";
/// The first version that knows both.
const KNOWS_BACK: &str = "0.2.20-0";

/// Without these there is no cagents. Each starts from the disk, finds its
/// libraries and says what it is.
const ESSENTIAL: [&str; 2] = ["cagents", "cagentsd"];
/// These may need what a computer does not have, such as the libraries of a
/// screen. They have to start only where those of the installed version do.
const FURTHER: [&str; 4] = [
    "cagents-ui",
    "ceditor",
    "cagents-dictate",
    "browser/cagents-browser",
];
/// The first start of a program can take long: macOS looks at all of it.
const START_LIMIT: Duration = Duration::from_secs(60);
/// It lets everything else on the computer go first.
const TRY_OUT_LIMIT: Duration = Duration::from_secs(180);
/// The folder below `incoming` for all of it.
const TRIED_IN: &str = "try-out";
const LOOK_EVERY: Duration = Duration::from_millis(20);
/// How long a version that did not work here is left alone, unless somebody
/// asks for it or there is another one.
const PAUSE: Duration = Duration::from_secs(24 * 60 * 60);
/// The same for one that did not finish, perhaps only because the computer had
/// much to do. Every attempt takes minutes and copies all that is stored.
const SHORT_PAUSE: Duration = Duration::from_secs(3 * 60 * 60);
/// From here on an attempt took long, also one that says it may work another
/// time.
const LONG: Duration = Duration::from_secs(60);
/// The answer comes last.
const ANSWER_LIMIT: u64 = 64 << 10;
const ERRORS_LIMIT: u64 = 4 << 10;

/// Why a version is not offered.
struct Refusal {
    /// One sentence for a person.
    reason: String,
    /// What a program said about it.
    detail: String,
    /// How long it is left alone. Not at all if it is not the version's fault,
    /// as with a full disk.
    pause: Option<Duration>,
}

#[derive(Deserialize)]
struct Answer {
    ok: bool,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    passing: bool,
}

impl Stager<'_> {
    /// Gets the newest version ready to run and offers it, as
    /// [`Install::next`](cagents_install::Install::next). Returns `None` when
    /// there is nothing newer that can be used here.
    pub fn offer(&self, report: &mut dyn FnMut(Event)) -> Result<Option<Tree>> {
        let only = only_one(self.install)?;
        // Copies of private things, which an attempt that was cut short left.
        remove(&self.install.incoming().join(TRIED_IN))?;
        let offered = self
            .prepare(&only, report)
            .and_then(|tree| tree.map(|tree| self.try_out(tree, report)).transpose());
        if let Err(spoiled @ Error::Spoiled { tree, version }) = &offered {
            // Fetching it once more every hour would not make it better.
            let reason = spoiled.to_string();
            let refused = self.install.lock().and_then(|lock| {
                self.install
                    .refuse_named(&lock, tree, version, &reason, Some(PAUSE))
            });
            if let Err(error) = refused {
                tracing::warn!(%error, "could not remember a version that is spoiled");
            }
        }
        if let Err(error) = self.tidy() {
            tracing::warn!(%error, "could not tidy up the installation");
        }
        offered
    }

    /// Offers `tree` if it works here.
    fn try_out(&self, tree: Tree, report: &mut dyn FnMut(Event)) -> Result<Tree> {
        let install = self.install;
        if install
            .next()?
            .is_some_and(|next| next.name() == tree.name())
        {
            return Ok(tree);
        }
        report(Event::Trying {
            version: tree.version().to_owned(),
        });
        let current = install.current()?;
        let folder = install.incoming().join(TRIED_IN);
        empty(&folder)?;
        let trial = Trial {
            current: &current,
            tree: &tree,
            folder: &folder,
        };
        let tried = trial.works_here();
        remove(&folder)?;

        let lock = install.lock()?;
        if install.current()?.name() != current.name() {
            // It was tried out together with one that is not selected now.
            return Err(Error::Busy);
        }
        match tried {
            Ok(()) => {
                let mut refused = false;
                install.update_state(&lock, |state| {
                    if state.refuses(tree.name(), tree.version()) {
                        refused = true;
                        return;
                    }
                    if let Some(staged) = &mut state.staged {
                        staged.tried = staged.tree == tree.name();
                    }
                    state
                        .failed
                        .retain(|failed| failed.tree != tree.name() || failed.retry.is_none());
                })?;
                if refused {
                    return Err(Error::Busy);
                }
                install.set_next(&lock, Some(&tree))?;
                Ok(tree)
            }
            Err(refusal) => {
                if refusal.pause.is_some() {
                    install.refuse(&lock, &tree, &refusal.reason, refusal.pause)?;
                }
                Err(Error::Unfit {
                    version: tree.version().to_owned(),
                    reason: refusal.reason,
                    detail: refusal.detail,
                })
            }
        }
    }

    /// Takes back an offer that is none any more, and deletes the versions
    /// nobody needs.
    fn tidy(&self) -> Result<()> {
        let install = self.install;
        let lock = install.lock()?;
        // Without a network, what was offered last.
        let state = install.state();
        let latest = state.checked.as_ref();
        let latest = latest.and_then(|checked| checked.version.as_deref());
        self.take_back(&lock, &state, latest)?;
        // One that is not offered is forgotten by the next look, which asks
        // what is offered then: it may be newer than what this one knows.
        if let Some(wanted) = &state.wanted
            && !newer(&wanted.version, install.current()?.version()).unwrap_or(false)
        {
            self.forget(&lock, wanted)?;
        }
        install.write_starter(&lock)?;
        install.collect(lock)?;
        Ok(())
    }

    /// Forgets that somebody pressed a button for a version.
    pub(crate) fn forget(&self, lock: &Lock, press: &Wanted) -> Result<()> {
        // Somebody may want another one since.
        self.install.update_state(lock, |state| {
            state.wanted.take_if(|wanted| wanted == press);
        })?;
        Ok(())
    }

    /// Forgets an offer that is none any more while `latest` is what everybody
    /// is offered.
    pub(crate) fn take_back(&self, lock: &Lock, state: &State, latest: Option<&str>) -> Result<()> {
        let install = self.install;
        let current = install.current()?;
        // A damaged list, or a folder somebody deleted, is no version either.
        let stands = match install.next() {
            Ok(None) => true,
            Ok(Some(next)) => {
                newer(next.version(), current.version()).unwrap_or(false)
                    && !state.refuses(next.name(), next.version())
                    && latest.is_none_or(|latest| self.offered(state, next.version(), latest))
                    && next.complete().is_ok()
            }
            Err(_) => false,
        };
        if !stands {
            install.set_next(lock, None)?;
        }
        Ok(())
    }
}

/// Deletes the copies of what is stored that an attempt left which was cut
/// short, unless one is going on.
pub fn forget_copies(install: &Install) -> Result<()> {
    let _only = match only_one(install) {
        Err(Error::Busy) => return Ok(()),
        only => only?,
    };
    remove(&install.incoming().join(TRIED_IN))
}

/// Lets everything else on the computer go first. Never so far back that it
/// gets no turn at all. Call it before anything else: on Linux it concerns the
/// thread that calls it and what that one starts from then on.
pub fn let_others_go_first() {
    // SAFETY: both calls take plain numbers and concern nobody else.
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, 0, 19);
        // The last in the ordinary class of who may use the disk.
        #[cfg(target_os = "linux")]
        libc::syscall(libc::SYS_ioprio_set, 1, 0, (2 << 13) | 7);
    }
}

/// A version that is being tried out beside the `current` one.
struct Trial<'a> {
    current: &'a Tree,
    tree: &'a Tree,
    folder: &'a Path,
}

impl Trial<'_> {
    /// Starts every program, and lets both versions take turns with copies of
    /// the stores.
    fn works_here(&self) -> Result<(), Refusal> {
        for name in ESSENTIAL {
            self.starts(self.tree, name)?;
        }
        for name in FURTHER {
            if !self.tree.program(name).exists() {
                continue;
            }
            if let Err(refusal) = self.starts(self.tree, name) {
                // Only if that one certainly does not start either.
                let before = self.current.program(name).exists();
                let fails = |refusal: Refusal| refusal.pause == Some(PAUSE);
                if before && !self.starts(self.current, name).is_err_and(fails) {
                    return Err(refusal);
                }
                tracing::warn!(
                    name,
                    detail = refusal.detail,
                    "a program does not start here, but neither did the one before"
                );
            }
        }
        let version = self.tree.version();
        let stores = self.folder.join("stores");
        let private = fs::DirBuilder::new().mode(0o700).create(&stores);
        private.map_err(|error| self.here(&stores, &error))?;
        let try_out = |tree: &Tree| {
            let mut command = Command::new(tree.program("cagentsd"));
            command.arg(TRY_OUT).arg(&stores);
            command
        };
        let unusable = format!("cagents {version} cannot use what is stored on this computer");
        self.ask(&mut try_out(self.tree), &unusable)?;
        // And once more, as after the computer was restarted.
        self.ask(try_out(self.tree).arg(BACK), &unusable)?;
        if newer(KNOWS_BACK, self.current.version()).unwrap_or(true) {
            return Ok(());
        }
        self.ask(
            try_out(self.current).arg(BACK),
            &format!("there would be no way back from cagents {version}"),
        )
    }

    /// Whether the program `name` of `tree` starts and says that it is the one.
    fn starts(&self, tree: &Tree, name: &str) -> Result<(), Refusal> {
        let version = tree.version();
        let otherwise = format!("cagents {version} does not start on this computer");
        let mut command = Command::new(tree.program(name));
        let ran = self.run(command.arg("--version"), START_LIMIT, &otherwise)?;
        let name = name.rsplit('/').next().unwrap_or(name);
        if ran.status.success() && ran.output.trim() == format!("{name} {version}") {
            return Ok(());
        }
        Err(Refusal {
            reason: match missing_library(&ran.errors) {
                Some(library) => {
                    format!("cagents {version} needs {library}, which this computer does not have")
                }
                None => otherwise,
            },
            detail: format!("{name}: {}", ran.detail()),
            pause: Some(PAUSE),
        })
    }

    /// Runs a try-out and reads its answer. One that gives none says
    /// `otherwise`.
    fn ask(&self, command: &mut Command, otherwise: &str) -> Result<(), Refusal> {
        let started = Instant::now();
        let ran = self.run(command, TRY_OUT_LIMIT, otherwise)?;
        let long = started.elapsed() >= LONG;
        let answer = ran
            .output
            .lines()
            .rev()
            .find_map(|line| serde_json::from_str::<Answer>(line).ok());
        match answer {
            Some(answer) if answer.ok && ran.status.success() => Ok(()),
            answer => {
                let passing = answer.as_ref().is_some_and(|answer| answer.passing);
                Err(Refusal {
                    pause: if passing {
                        long.then_some(SHORT_PAUSE)
                    } else {
                        Some(PAUSE)
                    },
                    reason: answer
                        .and_then(|answer| answer.reason)
                        .unwrap_or_else(|| otherwise.to_owned()),
                    detail: ran.detail(),
                })
            }
        }
    }

    /// Runs a program to its end, or for `limit`, and ends all it started. One
    /// that cannot be started at all says `otherwise`.
    fn run(&self, command: &mut Command, limit: Duration, otherwise: &str) -> Result<Ran, Refusal> {
        // Files, since nobody has to read them while the program runs, and one
        // that something it started keeps open holds nothing up.
        let [output, errors] = ["output", "errors"].map(|name| self.folder.join(name));
        let create = |path: &Path| File::create(path).map_err(|error| self.here(path, &error));
        command
            .stdin(Stdio::piped())
            .stdout(create(&output)?)
            .stderr(create(&errors)?)
            .process_group(0);
        #[cfg(target_os = "linux")]
        end_with_this_one(command);
        let program = command.get_program().to_owned();
        let mut child = command.spawn().map_err(|error| Refusal {
            reason: otherwise.to_owned(),
            detail: format!("{}: {error}", program.display()),
            // Too many processes, no memory, or a file somebody still has
            // open, and not a program made for another computer.
            pause: (!matches!(
                error.kind(),
                io::ErrorKind::WouldBlock
                    | io::ErrorKind::OutOfMemory
                    | io::ErrorKind::ExecutableFileBusy
            ))
            .then_some(PAUSE),
        })?;
        let ended = wait(&child, limit);
        // SAFETY: the group is the child's own, and the child has not been
        // waited for, so nothing else can have its number.
        unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL) };
        // Only now is its input closed.
        let status = child.wait();
        let ran = ended.and_then(|ended| {
            Ok(Ran {
                status: status?,
                output: last(&output, ANSWER_LIMIT)?,
                errors: last(&errors, ERRORS_LIMIT)?,
                ended,
            })
        });
        let ran = ran.map_err(|error| self.here(Path::new(&program), &error))?;
        if !ran.ended {
            return Err(Refusal {
                reason: format!("trying out cagents {} took too long", self.tree.version()),
                detail: format!("{} did not end: {}", program.display(), ran.detail()),
                pause: Some(SHORT_PAUSE),
            });
        }
        Ok(ran)
    }

    /// Something is wrong with this computer rather than with the version.
    fn here(&self, path: &Path, error: &io::Error) -> Refusal {
        Refusal {
            reason: format!("cagents {} could not be tried out", self.tree.version()),
            detail: format!("{}: {error}", path.display()),
            pause: None,
        }
    }
}

/// Also a program that does not notice that its input was closed ends with
/// this process.
#[cfg(target_os = "linux")]
fn end_with_this_one(command: &mut Command) {
    let ask = || {
        // SAFETY: the call takes plain numbers, and may be made after a fork.
        unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong) };
        Ok(())
    };
    // SAFETY: it only makes that one call.
    unsafe { command.pre_exec(ask) };
}

struct Ran {
    status: ExitStatus,
    /// Whether it ended by itself.
    ended: bool,
    output: String,
    errors: String,
}

impl Ran {
    fn detail(&self) -> String {
        let output = self.output.trim();
        let start = output.len().saturating_sub(ERRORS_LIMIT as usize);
        let output = &output[output.floor_char_boundary(start)..];
        let status = self.status.to_string();
        let said = [status.as_str(), output, self.errors.trim()];
        said.into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("; ")
    }
}

/// Waits until `child` ended, or for `limit`, and says whether it did. Its
/// number stays its own: it is not asked how it ended yet.
fn wait(child: &Child, limit: Duration) -> io::Result<bool> {
    let deadline = Instant::now() + limit;
    loop {
        // SAFETY: all zeros is a value of this plain structure.
        let mut ended: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: the child is this process's own, and the structure lives
        // until after the call.
        let answer = unsafe {
            libc::waitid(
                libc::P_PID,
                child.id() as libc::id_t,
                &mut ended,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if answer == -1 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        } else if ended.si_signo != 0 {
            return Ok(true);
        }
        if Instant::now() >= deadline {
            return Ok(false);
        }
        thread::sleep(LOOK_EVERY);
    }
}

/// The last `limit` bytes of a file, as text.
fn last(path: &Path, limit: u64) -> io::Result<String> {
    let mut file = File::open(path)?;
    let length = file.metadata()?.len();
    file.seek(SeekFrom::Start(length.saturating_sub(limit)))?;
    let mut bytes = Vec::new();
    file.take(limit).read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// The library a program could not be started without, in the words of the
/// loaders of Linux and macOS.
fn missing_library(errors: &str) -> Option<&str> {
    let name = |after: &str, before: &str| {
        let (_, rest) = errors.split_once(after)?;
        let (path, _) = rest.split_once(before)?;
        let name = path.rsplit('/').next()?.trim();
        (!name.is_empty() && !name.contains(char::is_whitespace)).then_some(name)
    };
    name("error while loading shared libraries: ", ":")
        .or_else(|| name("Library not loaded: ", "\n"))
}

fn empty(folder: &Path) -> Result<()> {
    remove(folder)?;
    fs::DirBuilder::new()
        .mode(0o700)
        .create(folder)
        .map_err(|error| failed(folder, &error))
}

fn remove(folder: &Path) -> Result<()> {
    match fs::remove_dir_all(folder) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(failed(folder, &error)),
        _ => Ok(()),
    }
}

#[cfg(test)]
#[path = "offer_tests.rs"]
mod tests;
