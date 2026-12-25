//! Reads which repositories this computer's projects come from, for a window
//! that lists them beside another computer's (#5592).
//!
//! A project is read once and again only when a file that decides its answer
//! changed, or when a window connects: some, such as those an SSH
//! configuration includes, can't be watched. Whatever can't be told for
//! certain is said to be unread, and then the window matches nothing with it.

use crate::{
    file_watch::{self, Observed, Target},
    process::{
        CancellationToken, CommandSpec, ProcessExecutor, ProcessFailureKind, ProcessOutput,
        SystemProcessExecutor,
    },
    project_catalog::origin::{FetchUrl, SshHost, Unproven},
    project_location::git_directories,
    project_origins::{History, LeftOut, MAX_ROOTS, Origin, Project, READING, is_object_id},
    repository::git_read,
};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    ffi::OsStr,
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc::SyncSender},
    time::{Duration, Instant},
};

/// Long enough for Git to read its configuration, or a list of branches, from
/// a slow disk, and for `ssh` to run a `Match exec` command.
const SHORT: Duration = Duration::from_secs(5);

/// Long enough to walk every commit of a large repository.
const WALK: Duration = Duration::from_secs(30);

/// When what couldn't be read is tried again while nothing about it changes.
const RETRY: Duration = Duration::from_secs(30 * 60);

/// What `git rev-parse --local-env-vars` lists. Each can make Git read another
/// repository than the one it is started in, or other settings, and the daemon
/// may have been started by a program that set some for itself.
const LOCAL_ENVIRONMENT: [&str; 15] = [
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_OBJECT_DIRECTORY",
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_GRAFT_FILE",
    "GIT_INDEX_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_REPLACE_REF_BASE",
    "GIT_PREFIX",
    "GIT_SHALLOW_FILE",
    "GIT_COMMON_DIR",
];

/// Has Git reach a server by another command than `ssh`, which may read other
/// settings than `ssh -G` does.
const OTHER_SSH: [&str; 2] = ["GIT_SSH", "GIT_SSH_COMMAND"];

/// A project in this computer's registry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::host) struct Registered {
    pub(in crate::host) path: PathBuf,
    pub(in crate::host) closed: bool,
    /// Whether a reply can list it. What decides if it is a second clone is
    /// told either way.
    pub(in crate::host) listed: bool,
}

#[derive(Default)]
pub(in crate::host) struct Origins {
    cache: Mutex<Cache>,
    waiting: Arc<Mutex<BTreeMap<uuid::Uuid, SyncSender<()>>>>,
}

#[derive(Default)]
struct Cache {
    projects: BTreeMap<PathBuf, Known>,
    /// What `ssh` said of each address, by its arguments. The user and the
    /// port change the answer as the host does.
    ssh: HashMap<Vec<String>, Option<SshHost>>,
    /// The settings every project shares, as they were when it was read.
    settings: Vec<Observed>,
}

#[derive(Default)]
struct Known {
    /// Its own files, as they were when it was read.
    files: Vec<Observed>,
    origin: Option<(Origin, Instant)>,
    history: Option<Past>,
}

/// A history as last read.
struct Past {
    told: History,
    /// What a later read starts from, unless there was nothing to walk.
    walked: Option<Walked>,
    /// Whether nothing asked for another look at the branches since.
    current: bool,
    read_at: Instant,
}

/// The first commits that `tips` go back to. A commit made since is looked
/// into from there, not from the beginning.
#[derive(Clone)]
struct Walked {
    tips: BTreeSet<String>,
    roots: BTreeSet<String>,
}

fn lock<T>(state: &Mutex<T>) -> MutexGuard<'_, T> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One request's wait for the projects to change.
pub(in crate::host) struct Waiting {
    waiting: Arc<Mutex<BTreeMap<uuid::Uuid, SyncSender<()>>>>,
    id: uuid::Uuid,
}

impl Drop for Waiting {
    fn drop(&mut self) {
        lock(&self.waiting).remove(&self.id);
    }
}

impl Origins {
    /// A project was opened, closed or opened again. Only signals: the caller
    /// holds the host.
    pub(in crate::host) fn projects_changed(&self) {
        for wake in lock(&self.waiting).values() {
            // A full channel already holds a wake.
            let _ = wake.try_send(());
        }
    }

    /// Wakes `wake` on [`projects_changed`](Self::projects_changed).
    pub(in crate::host) fn wait(&self, wake: SyncSender<()>) -> Waiting {
        let id = uuid::Uuid::new_v4();
        lock(&self.waiting).insert(id, wake);
        Waiting {
            waiting: Arc::clone(&self.waiting),
            id,
        }
    }

    /// What is known of `projects`, with the histories of those `histories`
    /// names, and, if it names any, of those that can't be listed. Reads only
    /// what changed, and everything when `fresh`. What isn't read when
    /// [`READING`] is over, or once `cancel` is cancelled, is unread for now.
    ///
    /// One request reads at a time. Another then finds most of it read, and
    /// has as long for the rest.
    pub(in crate::host) fn read(
        &self,
        projects: &[Registered],
        histories: &BTreeSet<PathBuf>,
        fresh: bool,
        cancel: &CancellationToken,
    ) -> (Vec<Project>, BTreeSet<LeftOut>) {
        self.read_with(projects, histories, fresh, || Reader::new(cancel))
    }

    fn read_with<'a>(
        &self,
        projects: &[Registered],
        histories: &BTreeSet<PathBuf>,
        fresh: bool,
        reader: impl FnOnce() -> Reader<'a>,
    ) -> (Vec<Project>, BTreeSet<LeftOut>) {
        let mut cache = lock(&self.cache);
        // Its time begins now, not while another request was reading.
        let reader = &reader();
        let Cache {
            projects: kept,
            ssh,
            settings,
        } = &mut *cache;
        // Seen before anything is read, so that a change meanwhile is noticed
        // the next time.
        let now = stamps(&settings_files());
        if fresh || *settings != now {
            *settings = now;
            ssh.clear();
            for known in kept.values_mut() {
                known.origin = None;
            }
        }
        if fresh {
            for past in kept.values_mut().filter_map(|known| known.history.as_mut()) {
                past.current = false;
            }
        }
        kept.retain(|path, _| projects.iter().any(|project| project.path == *path));
        let mut told = Vec::with_capacity(projects.len());
        let mut left_out = BTreeSet::new();
        for Registered {
            path,
            closed,
            listed,
        } in projects
        {
            let known = kept.entry(path.clone()).or_default();
            let place = Place::of(path);
            let files = stamps(&place.files(path));
            if known.files != files {
                known.files = files;
                known.origin = None;
                if let Some(past) = &mut known.history {
                    past.current = false;
                }
            }
            let origin = known.origin(&place, ssh, reader);
            let asked = if *listed {
                histories.contains(path)
            } else {
                !histories.is_empty()
            };
            let history = match &place {
                Place::Git(directory) if asked => known.history(directory, reader),
                _ => History::Unread,
            };
            if *listed {
                told.push(Project {
                    path: path.clone(),
                    closed: *closed,
                    origin,
                    history,
                });
            } else {
                left_out.insert(LeftOut { origin, history });
            }
        }
        (told, left_out)
    }
}

impl Known {
    fn origin(
        &mut self,
        place: &Place,
        ssh: &mut HashMap<Vec<String>, Option<SshHost>>,
        reader: &Reader<'_>,
    ) -> Origin {
        if let Some((origin, read_at)) = &self.origin
            && (*origin != Origin::Unread || read_at.elapsed() < RETRY)
        {
            return origin.clone();
        }
        let origin = match place {
            Place::Missing => Origin::Missing,
            Place::Folder => Origin::Folder,
            Place::Unread => Origin::Unread,
            Place::Git(directory) => Origin::of(&reader.origin(directory, ssh)),
        };
        // Cut short, it says nothing of the project.
        if !reader.is_over() {
            self.origin = Some((origin.clone(), Instant::now()));
        }
        origin
    }

    fn history(&mut self, directory: &Path, reader: &Reader<'_>) -> History {
        if let Some(past) = &self.history
            && past.current
            && (past.told != History::Unread || past.read_at.elapsed() < RETRY)
        {
            return past.told.clone();
        }
        let before = self.history.as_ref().and_then(|past| past.walked.clone());
        let read = reader.history(directory, before.as_ref());
        if reader.is_over() {
            return History::Unread;
        }
        let (told, walked) = match read {
            Some(Read::Shallow) => (History::Shallow, None),
            Some(Read::Walked(walked)) if walked.roots.len() > MAX_ROOTS => {
                (History::Unread, Some(walked))
            }
            Some(Read::Walked(walked)) => (History::Roots(walked.roots.clone()), Some(walked)),
            None => (History::Unread, before),
        };
        self.history = Some(Past {
            told: told.clone(),
            walked,
            current: true,
            read_at: Instant::now(),
        });
        told
    }
}

/// What a project's path holds.
enum Place {
    /// The Git directory its checkouts share.
    Git(PathBuf),
    Folder,
    Missing,
    Unread,
}

impl Place {
    fn of(path: &Path) -> Self {
        match path.metadata() {
            Ok(_) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                return Self::Missing;
            }
            Err(_) => return Self::Unread,
        }
        if git_read::is_git_directory(path) {
            return Self::Git(path.to_owned());
        }
        match git_directories(path) {
            Some(directories) => Self::Git(directories.common),
            // A `.git` that leads nowhere, or can't be read.
            None if path.join(".git").symlink_metadata().is_ok() => Self::Unread,
            None => Self::Folder,
        }
    }

    /// The files whose change changes what the project at `path` is, or how
    /// far its history goes back.
    fn files(&self, path: &Path) -> Vec<PathBuf> {
        match self {
            Self::Git(directory) => ["config", "config.worktree", "shallow"]
                .iter()
                .map(|name| directory.join(name))
                .collect(),
            Self::Folder | Self::Missing | Self::Unread => vec![path.to_owned()],
        }
    }
}

/// What to watch so that a change to the answer about `projects` is noticed.
/// Not the files that Git's or SSH's settings include.
pub(in crate::host) fn watched(projects: &[Registered]) -> Vec<Target> {
    let own = projects.iter().flat_map(|Registered { path, .. }| {
        let place = Place::of(path);
        // A folder changes with every file in it, and is still one.
        if matches!(place, Place::Folder) {
            Vec::new()
        } else {
            place.files(path)
        }
    });
    settings_files()
        .into_iter()
        .chain(own)
        .map(Target::File)
        .collect()
}

fn stamps(files: &[PathBuf]) -> Vec<Observed> {
    files.iter().map(|file| file_watch::stamp(file)).collect()
}

/// Where the settings that every repository shares are kept, of Git and of
/// SSH.
fn settings_files() -> Vec<PathBuf> {
    let mut files = vec![
        PathBuf::from("/etc/gitconfig"),
        PathBuf::from("/etc/ssh/ssh_config"),
    ];
    let home = directories::BaseDirs::new().map(|dirs| dirs.home_dir().to_owned());
    if let Some(home) = &home {
        files.push(home.join(".ssh/config"));
    }
    if let Some(global) = std::env::var_os("GIT_CONFIG_GLOBAL") {
        files.push(global.into());
        return files;
    }
    files.extend(home.iter().map(|home| home.join(".gitconfig")));
    files.extend(
        std::env::var_os("XDG_CONFIG_HOME")
            .filter(|directory| !directory.is_empty())
            .map(PathBuf::from)
            .or_else(|| Some(home?.join(".config")))
            .map(|directory| directory.join("git/config")),
    );
    files.retain(|file| file.is_absolute());
    files
}

enum Read {
    Shallow,
    Walked(Walked),
}

/// Runs the reads of one round.
struct Reader<'a> {
    cancel: &'a CancellationToken,
    until: Instant,
    short: Duration,
    git: PathBuf,
    ssh: PathBuf,
}

impl<'a> Reader<'a> {
    fn new(cancel: &'a CancellationToken) -> Self {
        Self {
            cancel,
            until: Instant::now() + READING,
            short: SHORT,
            git: "git".into(),
            ssh: "ssh".into(),
        }
    }

    fn is_over(&self) -> bool {
        self.cancel.is_cancelled() || Instant::now() >= self.until
    }

    /// Runs `command`, for at most `limit`. `None` when it didn't end by
    /// itself.
    fn run(&self, command: CommandSpec, limit: Duration) -> Option<ProcessOutput> {
        if self.is_over() {
            return None;
        }
        let left = self.until.saturating_duration_since(Instant::now());
        let command = alone(command).timeout(limit.min(left));
        match SystemProcessExecutor.execute(&command, self.cancel) {
            Ok(output) => Some(output),
            Err(failure) => {
                // Not what it printed, which can name an address.
                if failure.kind != ProcessFailureKind::Cancelled {
                    tracing::debug!(
                        kind = ?failure.kind,
                        "a project's origin could not be read for now"
                    );
                }
                None
            }
        }
    }

    fn git<S: AsRef<OsStr>>(
        &self,
        directory: &Path,
        arguments: impl IntoIterator<Item = S>,
        input: Option<String>,
        limit: Duration,
    ) -> Option<ProcessOutput> {
        let mut command = CommandSpec::new(&self.git)
            .cwd(directory)
            // The repository's own commits, whatever stands in for them, and
            // none fetched for the question.
            .arg("--no-replace-objects")
            .args(git_read::locating(directory))
            .args(
                arguments
                    .into_iter()
                    .map(|argument| argument.as_ref().to_owned()),
            )
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_NO_LAZY_FETCH", "1");
        if let Some(input) = input {
            command = command.stdin(input);
        }
        self.run(command, limit)
    }

    /// What Git printed, if it succeeded.
    fn printed<S: AsRef<OsStr>>(
        &self,
        directory: &Path,
        arguments: impl IntoIterator<Item = S>,
    ) -> Option<String> {
        let output = self
            .git(directory, arguments, None, self.short)
            .filter(|output| output.success)?;
        String::from_utf8(output.stdout).ok()
    }

    fn origin(
        &self,
        directory: &Path,
        ssh: &mut HashMap<Vec<String>, Option<SshHost>>,
    ) -> Result<crate::project_catalog::origin::OriginIdentity, Unproven> {
        if is_submodule_directory(directory) || self.is_embedded_submodule(directory)? {
            return Err(Unproven::Submodule);
        }
        let output = self
            .git(directory, ["remote", "get-url", "origin"], None, self.short)
            .ok_or(Unproven::Unread)?;
        if !output.success {
            // Git before 2.30 has no exit status of its own for it.
            let none = output.exit_code == Some(2)
                || String::from_utf8_lossy(&output.stderr).contains("No such remote");
            return Err(if none {
                Unproven::NoOrigin
            } else {
                Unproven::Unread
            });
        }
        let url = str::from_utf8(&output.stdout).map_err(|_| Unproven::Malformed)?;
        let url = FetchUrl::parse(url.strip_suffix('\n').unwrap_or(url))?;
        let host = match url.ssh_arguments() {
            Some(arguments) if self.uses_plain_ssh(directory) => self.ssh_host(arguments, ssh),
            _ => None,
        };
        url.identity(host.as_ref())
    }

    /// Whether Git reaches servers from here with `ssh` as it is.
    fn uses_plain_ssh(&self, directory: &Path) -> bool {
        OTHER_SSH
            .iter()
            .all(|name| std::env::var_os(name).is_none())
            && self
                .git(
                    directory,
                    ["config", "--get", "core.sshCommand"],
                    None,
                    self.short,
                )
                // Its answer for a setting that isn't there.
                .is_some_and(|output| output.exit_code == Some(1))
    }

    fn ssh_host(
        &self,
        arguments: Vec<String>,
        known: &mut HashMap<Vec<String>, Option<SshHost>>,
    ) -> Option<SshHost> {
        if let Some(host) = known.get(&arguments) {
            return host.clone();
        }
        let host = self
            .run(CommandSpec::new(&self.ssh).args(&arguments), self.short)
            .filter(|output| output.success)
            .and_then(|output| String::from_utf8(output.stdout).ok())
            .and_then(|printed| SshHost::from_configuration(&printed));
        if !self.is_over() {
            known.insert(arguments, host.clone());
        }
        host
    }

    /// Whether `directory` is the `.git` folder of a submodule that keeps its
    /// own, as one added from a clone made in place does.
    fn is_embedded_submodule(&self, directory: &Path) -> Result<bool, Unproven> {
        let Some(checkout) = directory
            .parent()
            .filter(|_| directory.file_name() == Some(OsStr::new(".git")))
        else {
            return Ok(false);
        };
        let inside_another = checkout
            .ancestors()
            .skip(1)
            .any(|above| above.join(".git").symlink_metadata().is_ok());
        if !inside_another {
            return Ok(false);
        }
        self.printed(checkout, ["rev-parse", "--show-superproject-working-tree"])
            .map(|above| !above.trim_end().is_empty())
            .ok_or(Unproven::Unread)
    }

    /// The first commits of the repository at `directory`, from what `before`
    /// already found. `None` when they couldn't be read.
    fn history(&self, directory: &Path, before: Option<&Walked>) -> Option<Read> {
        // Asked each time: fetching with a depth makes a whole clone shallow.
        match self
            .printed(directory, ["rev-parse", "--is-shallow-repository"])?
            .trim_end()
        {
            "false" => {}
            "true" => return Some(Read::Shallow),
            _ => return None,
        }
        let tips = self.tips(directory)?;
        if tips.is_empty() {
            return Some(Read::Walked(Walked {
                tips,
                roots: BTreeSet::new(),
            }));
        }
        let roots = before
            .and_then(|before| self.further(directory, before, &tips))
            .or_else(|| self.roots(directory, listed(&tips)))?;
        Some(Read::Walked(Walked { tips, roots }))
    }

    /// The commits that the branches here, those of `origin` as last fetched
    /// and `HEAD` are at.
    fn tips(&self, directory: &Path) -> Option<BTreeSet<String>> {
        let mut tips = object_ids(&self.printed(
            directory,
            [
                "for-each-ref",
                "--format=%(objectname)",
                "refs/heads",
                "refs/remotes/origin",
            ],
        )?)?;
        let head = self.git(
            directory,
            ["rev-parse", "--verify", "--quiet", "HEAD^{commit}"],
            None,
            self.short,
        )?;
        if head.success {
            tips.extend(object_ids(str::from_utf8(&head.stdout).ok()?)?);
        } else if head.exit_code != Some(1) {
            return None;
        }
        Some(tips)
    }

    /// The first commits of `tips`, looking only into commits made since
    /// `before`. `None` when a branch was taken back or removed with commits
    /// of its own, whose first may be gone with them.
    fn further(
        &self,
        directory: &Path,
        before: &Walked,
        tips: &BTreeSet<String>,
    ) -> Option<BTreeSet<String>> {
        let gone: BTreeSet<String> = before.tips.difference(tips).cloned().collect();
        if !gone.is_empty() {
            let left = self.git(
                directory,
                ["rev-list", "--max-count=1", "--stdin"],
                Some(listed(&gone) + &excluded(tips)),
                WALK,
            )?;
            if !left.success || !left.stdout.is_empty() {
                return None;
            }
        }
        let new: BTreeSet<String> = tips.difference(&before.tips).cloned().collect();
        let mut roots = before.roots.clone();
        if !new.is_empty() {
            roots.extend(self.roots(directory, listed(&new) + &excluded(&before.tips))?);
        }
        Some(roots)
    }

    fn roots(&self, directory: &Path, commits: String) -> Option<BTreeSet<String>> {
        let output = self
            .git(
                directory,
                ["rev-list", "--max-parents=0", "--stdin"],
                Some(commits),
                WALK,
            )
            .filter(|output| output.success)?;
        object_ids(str::from_utf8(&output.stdout).ok()?)
    }
}

/// `command` without what the daemon was started with that would have it
/// answer for something else.
fn alone(command: CommandSpec) -> CommandSpec {
    LOCAL_ENVIRONMENT
        .into_iter()
        .chain(OTHER_SSH)
        .fold(command, CommandSpec::env_remove)
        // Some reasons are told apart by what Git prints.
        .env("LC_ALL", "C")
}

fn listed(commits: &BTreeSet<String>) -> String {
    commits.iter().map(|commit| format!("{commit}\n")).collect()
}

fn excluded(commits: &BTreeSet<String>) -> String {
    commits
        .iter()
        .map(|commit| format!("^{commit}\n"))
        .collect()
}

/// The object IDs Git printed, one on each line. `None` if it printed
/// something else.
fn object_ids(printed: &str) -> Option<BTreeSet<String>> {
    printed
        .lines()
        .map(|line| is_object_id(line).then(|| line.to_owned()))
        .collect()
}

/// Whether `directory` is where Git keeps a submodule's repository: under
/// `modules` in another Git directory, a linked worktree's too. The submodule
/// itself doesn't say so once it is taken out of the checkout.
fn is_submodule_directory(directory: &Path) -> bool {
    directory.ancestors().skip(1).any(|above| {
        above.file_name() == Some(OsStr::new("modules"))
            && above.parent().is_some_and(git_read::is_git_directory)
    })
}

#[cfg(test)]
mod tests;
