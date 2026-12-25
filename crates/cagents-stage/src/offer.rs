//! Offers a version only once it has shown on this computer, with copies of
//! what is stored here, that it works.

use crate::{Error, Event, Result, Stager, failed, newer};
use cagents_install::Tree;
use serde::Deserialize;
use std::{
    fs::{self, File},
    io::{self, Read},
    os::unix::{fs::DirBuilderExt, process::CommandExt},
    path::Path,
    process::{Command, ExitStatus, Stdio},
    thread,
    time::{Duration, Instant},
};

/// `cagentsd --try-out FOLDER` copies the stores into the empty FOLDER, starts
/// on the copies as it would on the real ones, and says how that went in one
/// line of JSON. With `--back` it starts on the copies an earlier try-out left
/// there, its own or another version's, and writes to them: the way back has
/// to work too, with what is stored on this very computer.
pub const TRY_OUT: &str = "--try-out";
pub const BACK: &str = "--back";
/// The first version that knows both.
const KNOWS_BACK: &str = "0.2.20-0";

/// Each starts from the disk, finds its libraries and says what it is.
const PROGRAMS: [&str; 4] = ["cagents", "cagentsd", "cagents-ui", "ceditor"];
/// The first start of a program can take long: macOS looks at all of it.
const START_LIMIT: Duration = Duration::from_secs(60);
/// It lets everything else on the computer go first.
const TRY_OUT_LIMIT: Duration = Duration::from_secs(180);
const LOOK_EVERY: Duration = Duration::from_millis(20);
/// How long a version that did not work here is left alone, unless somebody
/// asks for it or there is another one.
const PAUSE: Duration = Duration::from_secs(24 * 60 * 60);
const ANSWER_LIMIT: u64 = 64 << 10;

/// Why a version is not offered.
struct Refusal {
    /// One sentence for a person.
    reason: String,
    /// What a program said about it.
    detail: String,
    /// Whether it is not the version's fault, as with a full disk.
    passing: bool,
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
        let only = self.only_one()?;
        let offered = self
            .prepare(&only, report)
            .and_then(|tree| tree.map(|tree| self.try_out(tree, report)).transpose());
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
        // Copies of private things, so they are gone again whatever happens;
        // after a power cut, the next attempt deletes them.
        let folder = install.incoming().join("try-out");
        empty(&folder)?;
        let tried = works_here(&current, &tree, &folder);
        remove(&folder)?;

        let lock = install.lock()?;
        if install.current()?.name() != current.name() {
            // It was tried out together with one that is not selected now.
            return Err(Error::Busy);
        }
        match tried {
            Ok(()) => {
                install.update_state(&lock, |state| {
                    if let Some(staged) = &mut state.staged {
                        staged.tried = staged.tree == tree.name();
                    }
                })?;
                install.set_next(&lock, Some(&tree))?;
                Ok(tree)
            }
            Err(refusal) => {
                if !refusal.passing {
                    install.refuse(&lock, &tree, &refusal.reason, Some(PAUSE))?;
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
        let current = install.current()?;
        let state = install.state();
        let after = |version: &str| newer(version, current.version());
        // A damaged list, or a folder somebody deleted, is no version either.
        let stands = match install.next() {
            Ok(None) => true,
            Ok(Some(next)) => {
                after(next.version()).unwrap_or(false)
                    && !state.refuses(next.name(), next.version())
                    && next.complete().is_ok()
            }
            Err(_) => false,
        };
        if !stands {
            install.set_next(&lock, None)?;
        }
        if let Some(wanted) = &state.wanted
            && !after(&wanted.version).unwrap_or(false)
        {
            install.update_state(&lock, |state| state.wanted = None)?;
        }
        install.write_starter(&lock)?;
        install.collect(lock)?;
        Ok(())
    }
}

/// Lets everything else on the computer go first, for this process and those
/// it starts from now on. Never so far back that it gets no turn at all.
pub fn let_others_go_first() {
    // SAFETY: both calls take plain numbers and concern this process alone.
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, 0, 19);
        // The last in the ordinary class of who may use the disk.
        #[cfg(target_os = "linux")]
        libc::syscall(libc::SYS_ioprio_set, 1, 0, (2 << 13) | 7);
    }
}

/// Starts every program of `tree`, and lets it and the `current` version take
/// turns with copies of the stores in `folder`.
fn works_here(current: &Tree, tree: &Tree, folder: &Path) -> Result<(), Refusal> {
    let version = tree.version();
    for name in PROGRAMS {
        let program = tree.program(name);
        if !program.exists() {
            continue;
        }
        let ran = run(Command::new(&program).arg("--version"), folder, START_LIMIT)?;
        if !ran.status.success() || ran.output.trim() != format!("{name} {version}") {
            return Err(Refusal {
                reason: match missing_library(&ran.output) {
                    Some(library) => format!(
                        "cagents {version} needs {library}, which this computer does not have"
                    ),
                    None => format!("cagents {version} does not start on this computer"),
                },
                detail: format!("{name}: {} {}", ran.status, ran.output.trim()),
                passing: false,
            });
        }
    }
    let stores = folder.join("stores");
    let private = fs::DirBuilder::new().mode(0o700).create(&stores);
    private.map_err(|error| here(&stores, &error))?;
    let try_out = |tree: &Tree| {
        let mut command = Command::new(tree.program("cagentsd"));
        command.arg(TRY_OUT).arg(&stores);
        command
    };
    let unusable = format!("cagents {version} cannot use what is stored on this computer");
    ask(&mut try_out(tree), folder, &unusable)?;
    // And once more, as after the computer was restarted.
    ask(try_out(tree).arg(BACK), folder, &unusable)?;
    if newer(KNOWS_BACK, current.version()).unwrap_or(true) {
        return Ok(());
    }
    ask(
        try_out(current).arg(BACK),
        folder,
        &format!("there would be no way back from cagents {version}"),
    )
}

/// Runs a try-out and reads its answer. One that gives none says `otherwise`.
fn ask(command: &mut Command, folder: &Path, otherwise: &str) -> Result<(), Refusal> {
    let ran = run(command, folder, TRY_OUT_LIMIT)?;
    let answer = ran
        .output
        .lines()
        .rev()
        .find_map(|line| serde_json::from_str::<Answer>(line).ok());
    match answer {
        Some(answer) if answer.ok && ran.status.success() => Ok(()),
        answer => Err(Refusal {
            passing: answer.as_ref().is_some_and(|answer| answer.passing),
            reason: answer
                .and_then(|answer| answer.reason)
                .unwrap_or_else(|| otherwise.to_owned()),
            detail: format!("{} {}", ran.status, ran.output.trim()),
        }),
    }
}

struct Ran {
    status: ExitStatus,
    /// What it printed, on both streams.
    output: String,
}

/// Runs a program to its end, or ends it and all it started after `limit`.
fn run(command: &mut Command, folder: &Path, limit: Duration) -> Result<Ran, Refusal> {
    // A file, since nobody has to read it while the program runs, and one
    // that something it started keeps open holds nothing up.
    let path = folder.join("output");
    let output = File::create(&path).map_err(|error| here(&path, &error))?;
    let errors = output.try_clone().map_err(|error| here(&path, &error))?;
    let program = command.get_program().to_owned();
    let mut child = match command
        .stdin(Stdio::null())
        .stdout(output)
        .stderr(errors)
        .process_group(0)
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            return Err(Refusal {
                reason: "the new version does not start on this computer".into(),
                detail: format!("{}: {error}", program.display()),
                // Too many processes, no memory, or a file somebody still
                // has open, and not a program made for another computer.
                passing: matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::OutOfMemory
                        | io::ErrorKind::ExecutableFileBusy
                ),
            });
        }
    };
    let deadline = Instant::now() + limit;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => thread::sleep(LOOK_EVERY),
            ended => {
                // SAFETY: the group is the child's own, and the child has not
                // been waited for, so nothing else can have its number.
                unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL) };
                let _ = child.wait();
                let detail = match ended {
                    Err(error) => error.to_string(),
                    Ok(_) => format!("{} did not end", program.display()),
                };
                return Err(Refusal {
                    reason: "the new version took too long to try out".into(),
                    detail,
                    // Perhaps only because the computer has much to do.
                    passing: true,
                });
            }
        }
    };
    let mut bytes = Vec::new();
    File::open(&path)
        .and_then(|file| file.take(ANSWER_LIMIT).read_to_end(&mut bytes))
        .map_err(|error| here(&path, &error))?;
    Ok(Ran {
        status,
        output: String::from_utf8_lossy(&bytes).into_owned(),
    })
}

/// The library a program could not be started without, in the words of the
/// loaders of Linux and macOS.
fn missing_library(output: &str) -> Option<&str> {
    let name = |after: &str, before: &str| {
        let (_, rest) = output.split_once(after)?;
        let (path, _) = rest.split_once(before)?;
        let name = path.rsplit('/').next()?.trim();
        (!name.is_empty() && !name.contains(char::is_whitespace)).then_some(name)
    };
    name("error while loading shared libraries: ", ":")
        .or_else(|| name("Library not loaded: ", "\n"))
}

/// Something is wrong with this computer rather than with the new version.
fn here(path: &Path, error: &io::Error) -> Refusal {
    Refusal {
        reason: "the new version could not be tried out".into(),
        detail: format!("{}: {error}", path.display()),
        passing: true,
    }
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
