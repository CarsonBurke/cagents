//! Whether a native chat trusts the project it works in.
//!
//! Claude Code, Codex and Muse each hold part of a project's own
//! configuration back until a person trusts the folder. A terminal shows the
//! provider's own question. A chat has nowhere to show it, so adding a
//! project to cagents counts as trusting it, unless the person turned that
//! off and answers for each project instead.
//!
//! The trust lasts for one chat's process: it is passed with the launch, and
//! nothing is written to the provider's own record, which its terminal reads
//! too. What the person already answered there is left to stand, unless they
//! turned the project off in cagents: see [`off`]. Antigravity and Oh My Pi
//! hold nothing back in a chat.

// Track the configured checkout identity in compiler dep-info, including when
// another worktree's source mtimes predate the shared cached artifact.
const _: Option<&str> = option_env!("CAGENTS_CHECKOUT_ROOT");

use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::{Path, PathBuf},
};

use serde_json::{Map, Value, json};

use cagents::{
    agent::Provider,
    chat::{DeliveryKind, Item, ItemContent, Role, fresh},
    model::LaunchRecipe,
    model::ProjectKind,
    settings::AppSettings,
    workspace_model::ModelProject,
};

pub mod draft_permission;
mod kept;
mod off;
pub mod payer;

pub use kept::KeptLimits;
pub use off::{
    Asked, ClaudeOff, joined_server, start_claude_off, start_codex_off, start_off,
    without_servers_around,
};

/// The largest project file read. A larger one is left to the provider.
const MAX_FILE_BYTES: u64 = 1024 * 1024;

/// The most a launch carries of a project's configuration on its command
/// line. Linux refuses a start with one argument of 128 KiB.
const MAX_HANDED_BYTES: usize = 96 * 1024;

/// How many names a list of what a project brings spells out.
const NAMES_SHOWN: usize = 4;

/// The most of Codex's own words or of a path a chat repeats, in characters.
const MAX_WORDS: usize = 300;

/// The most of a name a project chose that a chat repeats, in characters.
const MAX_NAME: usize = 80;

/// Where a chat works in a project the person added.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    /// The project, as cagents records it. The person's answer is kept by it.
    /// A checkout that can't be confirmed to be the project's is kept by its
    /// own path, so an answer for either says nothing of the other.
    pub project: PathBuf,
    /// The directory the chat starts in.
    directory: PathBuf,
    /// The checkout around it, or the folder itself outside Git.
    checkout: PathBuf,
    /// The repository's primary working tree, which every checkout of it
    /// shares, or the folder itself outside Git.
    root: PathBuf,
    /// The primary working tree beside a linked worktree, whose hooks Codex
    /// runs in the worktree. `None` where the checkout is the primary one, or
    /// the repository has none, as a bare one, a submodule's or one made with
    /// `--separate-git-dir`.
    primary: Option<PathBuf>,
    /// The project the checkout seems to be of, confirmed or not. A no for it
    /// counts for the checkout too.
    claimed: PathBuf,
    /// The person's no that holds here, where one does.
    off: Option<No>,
    /// The one that holds around it, where the person trusts the project
    /// itself.
    off_around: Option<No>,
    standing: Standing,
}

/// A no that holds for a chat.
#[derive(Debug, Clone, PartialEq, Eq)]
struct No {
    /// The nearest folder the person turned off.
    folder: PathBuf,
    /// The folders around the chat's own from the furthest one that is off,
    /// each after those around it. What their files forbid still counts.
    around: Vec<PathBuf>,
}

/// How sure it is that a checkout is one of the project's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Standing {
    Confirmed,
    /// The repository doesn't name the checkout as its own.
    Unconfirmed,
    /// What Git keeps about the checkout can't be read.
    Unreadable,
}

impl Place {
    /// The project `directory` is in, if the person added it.
    ///
    /// A checkout belongs to the Git project whose common directory it
    /// shares, or to a folder project that is the repository's primary
    /// working tree. A primary working tree counts only when its `.git` is
    /// the repository's own directory, not a file or link that borrows
    /// another's, and a linked worktree only when the repository names it
    /// back. One that seems to be a project's and can't be confirmed is a
    /// place of its own, see [`Self::confirmed`]. Outside any checkout, only
    /// the folder itself counts. A repository nested in a project is not part
    /// of it, and `home` never counts, because every program writes there.
    pub fn of(directory: &Path, projects: &[ModelProject], home: Option<&Path>) -> Option<Self> {
        let directory = fs::canonicalize(directory).ok()?;
        let added = |kind: ProjectKind, path: &Path| {
            projects
                .iter()
                .find(|project| project.kind == kind && project.repository == path)
                .map(|project| project.repository.clone())
        };
        let place = match checkout_around(&directory).map(Path::to_path_buf) {
            Some(checkout) => {
                let (project, root, primary, standing) =
                    match cagents::project_location::git_directories(&checkout) {
                        Some(git) => {
                            let primary = primary(&git.common);
                            let root = if git.private == git.common {
                                checkout.clone()
                            } else {
                                primary.clone().unwrap_or_else(|| git.common.clone())
                            };
                            let project = added(ProjectKind::Git, &git.common)
                                .or_else(|| added(ProjectKind::Folder, &root))
                                .or_else(|| added(ProjectKind::Folder, &checkout))?;
                            (project, root, primary, standing(&checkout, &git))
                        }
                        None => {
                            // Git's own files don't say whose checkout it is,
                            // so it may be the project's its `.git` names, or
                            // part of the one around it.
                            let around = || {
                                let around = checkout_around(checkout.parent()?)?;
                                Self::of(around, projects, home).map(|place| place.project)
                            };
                            let project = named_repositories(&checkout)
                                .iter()
                                .find_map(|repository| added(ProjectKind::Git, repository))
                                .or_else(|| added(ProjectKind::Folder, &checkout))
                                .or_else(around)?;
                            (project, checkout.clone(), None, Standing::Unreadable)
                        }
                    };
                if standing == Standing::Confirmed {
                    Self {
                        claimed: project.clone(),
                        project,
                        root,
                        primary: primary.filter(|primary| *primary != checkout),
                        checkout,
                        directory,
                        off: None,
                        off_around: None,
                        standing,
                    }
                } else {
                    // Codex takes the hooks from where the `.git` file leads.
                    let linked =
                        fs::metadata(checkout.join(".git")).is_ok_and(|marker| marker.is_file());
                    Self {
                        claimed: project,
                        project: checkout.clone(),
                        root: checkout.clone(),
                        primary: primary.filter(|primary| linked && *primary != checkout),
                        checkout,
                        directory,
                        off: None,
                        off_around: None,
                        standing,
                    }
                }
            }
            None => Self {
                project: added(ProjectKind::Folder, &directory)?,
                claimed: directory.clone(),
                checkout: directory.clone(),
                root: directory.clone(),
                primary: None,
                directory,
                off: None,
                off_around: None,
                standing: Standing::Confirmed,
            },
        };
        let home = home.and_then(|home| fs::canonicalize(home).ok());
        (home.as_ref() != Some(&place.root) && home.as_ref() != Some(&place.checkout))
            .then_some(place)
    }

    /// The checkout around `directory` by itself, for where nothing can say
    /// whose project it is. `home` never counts, as in [`Self::of`].
    pub fn alone(directory: &Path, home: Option<&Path>) -> Option<Self> {
        let directory = fs::canonicalize(directory).ok()?;
        let (checkout, root, primary) = directory
            .ancestors()
            .find_map(|ancestor| {
                let git = cagents::project_location::git_directories(ancestor)?;
                let checkout = ancestor.to_path_buf();
                if git.private == git.common {
                    return Some((checkout.clone(), checkout, None));
                }
                let primary = primary(&git.common);
                let root = primary.clone().unwrap_or(git.common);
                Some((checkout, root, primary))
            })
            .unwrap_or_else(|| (directory.clone(), directory.clone(), None));
        let home = home.and_then(|home| fs::canonicalize(home).ok());
        (home.as_ref() != Some(&checkout)).then(|| Self {
            claimed: checkout.clone(),
            project: checkout.clone(),
            root,
            primary,
            checkout,
            directory,
            off: None,
            off_around: None,
            standing: Standing::Unconfirmed,
        })
    }

    /// Where a chat in `directory` works if it is off, by
    /// [`Self::turned_off_by`]. Their own `home` counts here too, since a no
    /// only ever takes something away. Without `settings` to read a no from,
    /// each of `projects` may be off.
    pub fn off(
        directory: &Path,
        projects: &[ModelProject],
        home: Option<&Path>,
        settings: Option<&AppSettings>,
    ) -> Option<Self> {
        let place = Self::of(directory, projects, home).or_else(|| Self::alone(directory, None))?;
        let off = place.turned_off_by(|folder| match settings {
            Some(settings) => answer(settings, folder),
            None => projects
                .iter()
                .any(|project| project.repository == folder)
                .then_some(false),
        })?;
        Some(Self {
            off: Some(off),
            ..place
        })
    }

    /// The same place, where the person trusts the project itself, with what
    /// is off around it: that stays off.
    pub fn with_off_around(self, settings: &AppSettings) -> Self {
        let no = |folder: &Path| answer(settings, folder).filter(|trusted| !trusted);
        Self {
            off_around: self.turned_off_by(no),
            ..self
        }
    }

    /// Whether something is off around a project the person trusts.
    pub fn is_off_around(&self) -> bool {
        self.off_around.is_some()
    }

    /// The place of `folder` in the settings' list: a repository of `projects`
    /// as its worktrees have it, and any other as a chat started there does.
    fn listed(folder: &Path, projects: &[ModelProject], home: Option<&Path>) -> Option<Self> {
        let repository = |project: &ModelProject| {
            project.kind == ProjectKind::Git && project.repository == folder
        };
        if !projects.iter().any(repository) {
            return Self::of(folder, projects, home).or_else(|| Self::alone(folder, None));
        }
        let common = fs::canonicalize(folder).ok()?;
        let checkout = primary(&common).unwrap_or(common);
        Some(Self {
            project: folder.to_path_buf(),
            claimed: folder.to_path_buf(),
            directory: checkout.clone(),
            root: checkout.clone(),
            checkout,
            primary: None,
            off: None,
            off_around: None,
            standing: Standing::Confirmed,
        })
    }

    /// The no that holds for a chat here, by the answers the person recorded,
    /// which `answer` looks up. This alone decides it, for chats and for what
    /// Settings shows.
    ///
    /// Their nearest answer counts. A no reaches inwards, to every folder,
    /// submodule and repository in the one it is for, and to the worktrees of
    /// those, wherever they are kept. A yes holds against one from further out
    /// only for exactly this project or checkout, and only where nothing is
    /// unclear about whose the checkout is. Trusting projects by itself is no
    /// answer.
    fn turned_off_by(&self, answer: impl Fn(&Path) -> Option<bool>) -> Option<No> {
        let no = |folder: &Path| {
            (answer(folder) == Some(false))
                .then(|| cagents::workspace_model::primary_checkout(folder).to_path_buf())
        };
        // By its own path, or as a checkout of a repository.
        let turned_off = |folder: &Path| {
            no(folder).or_else(|| {
                repositories(folder)
                    .iter()
                    .find_map(|repository| no(repository))
            })
        };
        let mut folder = self
            .directories()
            .into_iter()
            .rev()
            .find_map(&turned_off)
            .or_else(|| no(&self.project))
            .or_else(|| no(&self.claimed));
        let yes = self.confirmed()
            && [&self.checkout, &self.project]
                .into_iter()
                .any(|folder| answer(folder) == Some(true));
        if folder.is_none() && yes {
            return None;
        }
        // What is around the repository of a checkout is around that too: its
        // worktrees may be kept anywhere.
        let mut innermost = vec![self.directory.clone()];
        let mut around = Vec::new();
        let mut next = 0;
        while let Some(line) = innermost.get(next).cloned() {
            next += 1;
            for repository in line.ancestors().flat_map(repositories) {
                let repository = cagents::workspace_model::primary_checkout(&repository);
                if !innermost.iter().any(|known| known.starts_with(repository)) {
                    innermost.push(repository.to_path_buf());
                }
            }
            let mut furthest = None;
            for ancestor in line.ancestors() {
                if let Some(off) = turned_off(ancestor) {
                    folder.get_or_insert(off);
                    furthest = Some(ancestor);
                }
            }
            if let Some(furthest) = furthest.filter(|furthest| !self.is_own(furthest)) {
                let mut folders: Vec<_> = line
                    .ancestors()
                    .take_while(|ancestor| ancestor.starts_with(furthest))
                    .map(Path::to_path_buf)
                    .collect();
                folders.reverse();
                folders.append(&mut around);
                around = folders;
            }
        }
        folder.map(|folder| No { folder, around })
    }

    /// Whether `folder` is the project itself or in the chat's checkout,
    /// rather than around it.
    fn is_own(&self, folder: &Path) -> bool {
        let main = cagents::workspace_model::primary_checkout;
        folder.starts_with(&self.checkout)
            || !self.checkout.starts_with(folder)
                && [&*self.root, main(&self.project), main(&self.claimed)].contains(&folder)
    }

    /// Whether the checkout is known to be the project's. One that isn't is
    /// never trusted along with it, only by an answer for the checkout itself.
    pub fn confirmed(&self) -> bool {
        self.standing == Standing::Confirmed
    }

    /// Whether a no holds here, by [`Self::turned_off_by`].
    pub fn is_off(&self, settings: &AppSettings) -> bool {
        self.off.is_some()
            || self
                .turned_off_by(|folder| answer(settings, folder))
                .is_some()
    }

    /// Whether what the project brings may run, by the person's choice in
    /// cagents alone: `Some(false)` where they turned it off, `Some(true)`
    /// where they trust it, by an answer or because trusting is automatic, and
    /// `None` where they haven't answered or nothing confirms whose the
    /// checkout is. Only `Some(true)` is a yes.
    ///
    /// Where [`Self::of`] finds no place, there is nothing to answer for: the
    /// folder isn't the person's project, or can't be looked at. A caller runs
    /// nothing of it then either, and has no switch to offer. One whose
    /// settings can't be read takes that for `Some(false)`: they may hold a no.
    pub fn allowed(&self, settings: &AppSettings) -> Option<bool> {
        if self.is_off(settings) {
            return Some(false);
        }
        // Trusting the person's projects says nothing of a checkout that can't
        // be confirmed to be one's.
        let trusted = answer(settings, &self.checkout) == Some(true)
            || (self.confirmed() && settings.trusts_project(&self.project) == Some(true));
        trusted.then_some(true)
    }

    /// The checkout around the chat's directory, or the folder itself.
    pub fn checkout(&self) -> &Path {
        &self.checkout
    }

    /// The directories from the checkout down to where the chat starts.
    fn directories(&self) -> Vec<&Path> {
        let mut directories: Vec<_> = self
            .directory
            .ancestors()
            .take_while(|ancestor| ancestor.starts_with(&self.checkout))
            .collect();
        directories.reverse();
        directories
    }

    /// The directories whose files may forbid something while the project is
    /// off: those around it that are off too, and [`Self::directories`].
    fn limiting(&self) -> Vec<&Path> {
        let own = self.directories();
        let mut limiting = Vec::new();
        for folder in self.off.iter().flat_map(|off| &off.around) {
            let folder = folder.as_path();
            if !own.contains(&folder) && !limiting.contains(&folder) {
                limiting.push(folder);
            }
        }
        limiting.extend(own);
        limiting
    }

    /// The folder the person turned off that the project is off with, where it
    /// isn't the project itself.
    fn off_with(&self) -> Option<&Path> {
        let project = cagents::workspace_model::primary_checkout(&self.project);
        self.off
            .as_ref()
            .map(|off| off.folder.as_path())
            .filter(|folder| ![&*self.checkout, &*self.root, project].contains(folder))
    }

    /// The names a provider's record may know one of `directories` by: its
    /// own, and the way `written` spells it through a symbolic link.
    fn spellings(&self, written: &Path, directories: &[&Path]) -> BTreeSet<String> {
        let linked = written
            .ancestors()
            .filter(|path| path.is_absolute())
            .filter(|path| {
                fs::canonicalize(path).is_ok_and(|path| directories.contains(&path.as_path()))
            });
        directories
            .iter()
            .copied()
            .chain(linked)
            .filter_map(|path| path.to_str().map(str::to_owned))
            .collect()
    }
}

/// Whether a chat in `directory` is off, for what only has the settings to
/// tell. An answer counts there whether or not its folder is a project still.
pub fn is_off_around(directory: &Path, home: Option<&Path>, settings: &AppSettings) -> bool {
    off_around(directory, home, settings).is_some()
}

/// Where a chat in `directory` works if it is off, by [`is_off_around`].
fn off_around(directory: &Path, home: Option<&Path>, settings: &AppSettings) -> Option<Place> {
    let answered: Vec<_> = answered(settings, true)
        .chain(answered(settings, false))
        .collect();
    Place::off(directory, &answered, home, Some(settings))
}

/// Whether new chats trust `folder`, one the settings list, by the person's
/// choice in cagents, and the other folder it is off with, where it is.
///
/// The first is `None` where they haven't answered and trusting isn't
/// automatic. What a provider doesn't hold back runs there, unlike where the
/// project is off. A folder that can't be looked at may be off with another,
/// so it is never said to be unanswered.
pub fn listed(
    folder: &Path,
    projects: &[ModelProject],
    home: Option<&Path>,
    settings: &AppSettings,
) -> (Option<bool>, Option<PathBuf>) {
    let place = Place::listed(folder, projects, home);
    let off = place
        .as_ref()
        .and_then(|place| place.turned_off_by(|folder| answer(settings, folder)));
    let trusted = if off.is_some() {
        Some(false)
    } else {
        settings.trusts_project(folder).or_else(|| match &place {
            // A yes for the project it is a checkout of counts for it too.
            Some(place) if place.standing != Standing::Unreadable => place.allowed(settings),
            _ => Some(false),
        })
    };
    let own = cagents::workspace_model::primary_checkout(folder);
    let off_with = off.map(|off| off.folder).filter(|folder| folder != own);
    (trusted, off_with)
}

/// The repositories `folder` is a checkout of, by the directories an answer
/// for one may be kept under.
fn repositories(folder: &Path) -> Vec<PathBuf> {
    if !cagents::git_marker::present(&folder.join(".git")).unwrap_or(true) {
        return Vec::new();
    }
    match cagents::project_location::git_directories(folder) {
        Some(git) => {
            let primary = primary(&git.common);
            [Some(git.common), primary].into_iter().flatten().collect()
        }
        // Git's own files don't say whose checkout it is.
        None => named_repositories(folder),
    }
}

/// The nearest directory at or above `directory` that Git takes for a
/// checkout. A `.git` that can't be looked at counts: Git stops there too.
fn checkout_around(directory: &Path) -> Option<&Path> {
    directory
        .ancestors()
        .find(|ancestor| cagents::git_marker::present(&ancestor.join(".git")).unwrap_or(true))
}

/// Whether the repository whose directories are `git` has `checkout`.
fn standing(checkout: &Path, git: &cagents::project_location::GitDirectories) -> Standing {
    let marker = checkout.join(".git");
    let metadata = fs::symlink_metadata(&marker);
    if git.private == git.common {
        let own = metadata.is_ok_and(|metadata| metadata.is_dir()) && marker == git.common;
        return if own {
            Standing::Confirmed
        } else {
            Standing::Unconfirmed
        };
    }
    // A link to a worktree's `.git` file borrows it as much as a copy does.
    if metadata.is_ok_and(|metadata| !metadata.is_file()) {
        return Standing::Unconfirmed;
    }
    if matches!(
        cagents::workspace_model::canonical_checkout(&git.common, checkout),
        Ok(Some(_))
    ) {
        return Standing::Confirmed;
    }
    match look(&git.private.join("gitdir"), MAX_FILE_BYTES) {
        Ok(_) => Standing::Unconfirmed,
        Err(Unread(_)) => Standing::Unreadable,
    }
}

/// The repositories `checkout` may be of by what its `.git` names, for where
/// nothing there can be read: that directory, and the one a linked worktree's
/// is kept in.
fn named_repositories(checkout: &Path) -> Vec<PathBuf> {
    let marker = checkout.join(".git");
    let named = if fs::metadata(&marker).is_ok_and(|metadata| metadata.is_dir()) {
        marker
    } else {
        let Some(text) = read(&marker) else {
            return Vec::new();
        };
        let Some(named) = text.strip_prefix("gitdir: ") else {
            return Vec::new();
        };
        checkout.join(named.trim_end_matches(['\r', '\n']))
    };
    // As far as it exists, by the name the project is kept under.
    let found = named.ancestors().find_map(|ancestor| {
        let below = named.strip_prefix(ancestor).ok()?;
        Some(fs::canonicalize(ancestor).ok()?.join(below))
    });
    let named = found.unwrap_or(named);
    let linked = named
        .parent()
        .filter(|parent| parent.file_name().is_some_and(|name| name == "worktrees"))
        .and_then(Path::parent)
        .map(Path::to_path_buf);
    [Some(named), linked].into_iter().flatten().collect()
}

/// The directory Codex knows the repository whose Git directory is `common`
/// by: the one whose `.git` is that directory, or names it, as where a bare
/// repository is kept in a hidden folder beside its worktrees. `None` where
/// there is none.
fn primary(common: &Path) -> Option<PathBuf> {
    common
        .parent()
        .filter(|parent| {
            cagents::project_location::git_directories(parent)
                .is_some_and(|git| git.common == common)
        })
        .map(Path::to_path_buf)
}

/// What a chat does about the trust of its project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// The person answered the provider, or it asks nothing in a chat.
    ProvidersOwn,
    /// The provider's own record can't be read, and may hold an answer. It is
    /// left to the provider too.
    RecordUnread(PathBuf),
    Trust,
    /// The person said no.
    Refuse,
    /// Trusting isn't automatic, and the person hasn't answered.
    Ask,
}

/// The settings read, unless what they say about trust can't be used. A value
/// that can't be must not turn into the default, which trusts.
pub fn readable(read: cagents::settings::FileRead) -> Option<AppSettings> {
    if let Some(problem) = &read.problem
        && problem.hides_trust()
    {
        tracing::warn!(details = %problem.details, "Cannot read whether to trust projects");
        return None;
    }
    Some(read.settings.unwrap_or_default())
}

/// The model `recipe` itself or `provider`'s settings on this machine start it
/// on, skipping project settings when the project is off or cagents' settings
/// cannot be read.
pub fn draft_model_configured(recipe: &LaunchRecipe, provider: Provider) -> Option<String> {
    cagents::chat::draft_model::configured(recipe, provider, || {
        // A chat starts without the files of a project that is off.
        // Settings that can't be read may say so of any.
        own_settings().is_none_or(|settings| {
            let home = recipe.environment.get("HOME").map(Path::new);
            is_off_around(&recipe.working_directory, home, &settings)
        })
    })
}

/// Whether cagents' settings on this machine say which projects are off. A
/// value there that can't be used may be a no.
pub fn answers_readable() -> bool {
    own_settings().is_some()
}

/// cagents' own settings on this machine, `None` where what they say about
/// trust can't be read.
fn own_settings() -> Option<AppSettings> {
    let path = cagents::instance::settings_path()?;
    readable(cagents::settings::read_file(&path))
}

/// The folders the person turned off, whether or not they are projects still.
pub fn turned_off(settings: &AppSettings) -> impl Iterator<Item = ModelProject> {
    answered(settings, false)
}

/// The folders the person gave this answer for.
fn answered(settings: &AppSettings, trusted: bool) -> impl Iterator<Item = ModelProject> {
    settings
        .project_trust
        .iter()
        .filter(move |(_, answer)| **answer == trusted)
        .flat_map(|(folder, _)| {
            [ProjectKind::Git, ProjectKind::Folder].map(|kind| ModelProject {
                repository: folder.into(),
                name: folder.clone(),
                kind,
                ordinal: 0,
            })
        })
}

/// Decides for a chat of `recipe` in `place`. The person's no comes before
/// their answer to the provider, and a provider that asks nothing still says
/// what it can't leave out.
pub fn decide(
    provider: Provider,
    recipe: &LaunchRecipe,
    place: &Place,
    settings: &AppSettings,
) -> Decision {
    let allowed = place.allowed(settings);
    if allowed == Some(false) {
        return Decision::Refuse;
    }
    let answered = match provider {
        Provider::Claude => claude::recorded(recipe, place),
        Provider::Codex => codex::recorded(recipe, place, Path::new(codex::SYSTEM)),
        Provider::Muse => muse::recorded(recipe, place),
        // `vibe-acp` takes no answer on its command line, so Mistral Vibe goes
        // by its own record: see `held_back`.
        _ => return Decision::ProvidersOwn,
    };
    match answered {
        Ok(true) => return Decision::ProvidersOwn,
        Ok(false) => {}
        Err(Unread(record)) => return Decision::RecordUnread(record),
    }
    if allowed == Some(true) {
        Decision::Trust
    } else {
        Decision::Ask
    }
}

/// The person's own answer for `folder`, a project or a checkout.
fn answer(settings: &AppSettings, folder: &Path) -> Option<bool> {
    settings
        .project_trust
        .get(folder.to_string_lossy().as_ref())
        .copied()
}

/// What trusting a project switches on for a chat, as far as it can be told.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Brings {
    /// What was found, each in a few words.
    pub found: Vec<String>,
    /// What is there and couldn't be read. It may bring more.
    unread: BTreeSet<PathBuf>,
}

impl Brings {
    /// Whether the project is known to bring nothing the provider holds back.
    pub fn is_nothing(&self) -> bool {
        self.found.is_empty() && self.unread.is_empty()
    }

    /// Says what couldn't be read. `None` when everything could.
    pub fn unread(&self) -> Option<String> {
        let names: Vec<_> = self.unread.iter().map(|path| shown(path)).collect();
        let brings = if self.found.is_empty() {
            "what the project brings"
        } else {
            "what else the project brings"
        };
        (!names.is_empty()).then(|| {
            format!(
                "cagents couldn’t read {}, so it can’t tell {brings}.",
                enumerated(&names)
            )
        })
    }

    /// The row of a chat that started without any of it. `remedy` says why,
    /// and how to have it.
    pub fn left_out(&self, remedy: &str) -> Item {
        let mut body = if self.found.is_empty() {
            "This chat started without some of what the project may bring.".to_owned()
        } else {
            format!(
                "This chat started without these from the project: {}.",
                self.found.join(", ")
            )
        };
        for sentence in self.unread().as_deref().into_iter().chain([remedy]) {
            body.push(' ');
            body.push_str(sentence);
        }
        notice("This project isn’t trusted", body)
    }

    /// The row of a chat whose provider decides, because its `record` of what
    /// the person answered can't be read. `None` where nothing depends on it.
    pub fn record_unread(&self, provider: Provider, record: &Path) -> Option<Item> {
        (!self.is_nothing()).then(|| {
            let provider = provider.label();
            notice(
                "Your answer about this project couldn’t be read",
                format!(
                    "cagents couldn’t read {}, where you may have answered {provider}. It leaves the project to {provider}, so what the project brings may be off.",
                    shown(record)
                ),
            )
        })
    }

    /// The row of a chat that trusts the project, though not all it brings
    /// could be read. `None` when it could.
    pub fn trusted_unread(&self) -> Option<Item> {
        let unread = self.unread()?;
        Some(notice(
            "Part of this project couldn’t be read",
            format!("This chat trusts the project. {unread}"),
        ))
    }
}

/// What a provider that goes by its own record alone, as Mistral Vibe does,
/// holds back from a chat because that doesn't say to trust the project. `None`
/// where it holds nothing back, or where that can't be told.
pub fn held_back(provider: Provider, recipe: &LaunchRecipe, place: &Place) -> Option<Brings> {
    (provider == Provider::Vibe && vibe::trusted(recipe) == Some(false))
        .then(|| vibe::brings(recipe, place))
        .filter(|brings| !brings.is_nothing())
}

/// What a chat of `provider` still runs of a project the person hasn't answered
/// for. Codex and Muse hold hooks and MCP servers back until then.
pub fn still_runs(provider: Provider, recipe: &LaunchRecipe) -> Option<String> {
    (provider == Provider::Claude && claude::runs_the_rest(&recipe.arguments))
        .then(|| "Its hooks, variables, helpers and other MCP servers still run.".into())
}

/// The row of a chat that started while the person's projects couldn't be read.
pub fn projects_unread() -> Item {
    notice(
        "Your projects couldn’t be read",
        "cagents couldn’t tell whether this folder is one of your projects, so it didn’t trust it for this chat.".into(),
    )
}

/// The row of a Codex chat that doesn't go by the stricter modes a project, or
/// the person's own configuration, asks for, though Codex was told them.
pub fn limits_not_taken() -> Item {
    Item {
        id: "cagents-project-limits-not-taken".into(),
        ..notice(
            "A stricter mode isn’t kept",
            "This chat asked for a stricter permission mode, which Codex didn’t take. The mode beside the message box is the one it has.".into(),
        )
    }
}

/// The row of a Codex chat that a goal or a waiting message set going before
/// anything could hold it to its project's limits.
pub fn reads_until_chosen() -> Item {
    Item {
        id: "cagents-project-reads-until-chosen".into(),
        ..notice(
            "This chat can only read files for now",
            "A goal or a waiting message sets this chat going as soon as it opens, and its project is off. Choose a mode in the chat to let it do more.".into(),
        )
    }
}

/// The row of a resumed Codex chat whose project is off, for what it was saved
/// with that can have come from the project and that nothing takes away: a
/// `mode` nobody is known to have picked, a permission `profile`, and `folders`
/// it can write to. `None` without any.
pub fn kept_from_project(mode: bool, profile: Option<&str>, folders: &[&str]) -> Option<Item> {
    let quoted = |name: &str| format!("“{}”", plain(name, MAX_NAME));
    let mode = mode.then(|| {
        "Its permission mode allows more than your own Codex configuration, and may come from the project. Choose a mode in the chat to keep or change it.".to_owned()
    });
    let profile = profile.map(|profile| {
        format!(
            "Codex keeps the permission profile {} for it, which your own configuration doesn’t choose. Choose a mode in the chat to leave it.",
            quoted(profile)
        )
    });
    let folders = (!folders.is_empty()).then(|| {
        let names: Vec<_> = folders.iter().map(|folder| quoted(folder)).collect();
        format!(
            "Codex saved {} with the chat, so commands can write there in any mode that lets them write files. Start a new chat to end that.",
            enumerated(&names)
        )
    });
    let sentences: Vec<_> = mode.into_iter().chain(profile).chain(folders).collect();
    (!sentences.is_empty()).then(|| Item {
        id: "cagents-project-kept".into(),
        ..notice(
            "This chat may still have more from the project",
            sentences.join(" "),
        )
    })
}

/// The row about a chat's project. A chat has one, whichever process shows it.
fn notice(summary: &str, body: String) -> Item {
    Item {
        id: "cagents-project-not-trusted".into(),
        role: Role::System,
        content: ItemContent::Delivery {
            kind: DeliveryKind::Notice,
            from: String::new(),
            sender: String::new(),
            summary: summary.into(),
            body,
        },
        started_at: None,
        at: None,
    }
}

/// What trusting `place` switches on for a chat of `recipe`.
pub fn brings(provider: Provider, recipe: &LaunchRecipe, place: &Place) -> Brings {
    let mut brings = match provider {
        Provider::Claude => claude::Project::read(recipe, place).describe(),
        Provider::Codex => codex::brings(place),
        Provider::Muse => muse::brings(recipe, place),
        Provider::Vibe => vibe::brings(recipe, place),
        _ => return Brings::default(),
    };
    if place.standing == Standing::Unreadable {
        // Nor can it be told which other checkout's files count.
        brings.unread.insert(place.checkout.join(".git"));
    }
    brings
}

/// The options that make one Claude Code process treat `place` as trusted.
/// `arguments` are the ones it already has. Claude Code has no option that
/// trusts a folder, so what it would hold back is handed to it instead.
pub fn trust_claude(arguments: &mut Vec<String>, recipe: &LaunchRecipe, place: &Place) {
    claude::Project::read(recipe, place).hand_over(arguments);
}

/// What a Codex thread in `directory` is told when nothing can say whether its
/// project is trusted. `None` where the person answered Codex.
pub fn codex_undecided(recipe: &LaunchRecipe, directory: &Path) -> Option<CodexTrust> {
    let place = Place::alone(directory, None)?;
    // One that can't be read may hold an answer.
    if codex::recorded(recipe, &place, Path::new(codex::SYSTEM)).unwrap_or(true) {
        codex_unanswered(recipe, &place)
    } else {
        Some(codex_trust(recipe, &place, false))
    }
}

/// What a Codex thread is told where the person answered for a directory above
/// the one it starts in. Codex looks for an answer in that one and the primary
/// checkout only, and finding none records the project as trusted.
pub fn codex_unanswered(recipe: &LaunchRecipe, place: &Place) -> Option<CodexTrust> {
    let system = Path::new(codex::SYSTEM);
    let consulted = [place.directory.as_path(), place.root.as_path()];
    let answered = codex::answered(recipe, place, &consulted, system).unwrap_or(true);
    (!answered).then(|| {
        let codex::Modes { values, left } = codex::modes(recipe, place, false, system);
        CodexTrust {
            projects: json!({
                (place.directory.to_string_lossy()): { "trust_level": "untrusted" }
            }),
            modes: values,
            left,
            ..CodexTrust::default()
        }
    })
}

/// The sandbox and approval policy a new Codex thread of `recipe` starts with
/// where neither its launch nor a configuration chooses them, by their names
/// in `thread/start`. One that something else chooses, or that can't be told,
/// is left out. `system` is where the computer's administrator configures
/// Codex.
///
/// It is what [`codex_trust`] and [`codex_unanswered`] send. In a project the
/// person answered Codex about they send nothing, and Codex goes by the answer.
/// Neither holds in a project that is off in cagents.
fn codex_starts_in(recipe: &LaunchRecipe, system: &Path) -> BTreeMap<&'static str, &'static str> {
    let Some(place) = Place::alone(&recipe.working_directory, None) else {
        return BTreeMap::new();
    };
    let (sandbox, approval) = match codex::answer(recipe, &place, system) {
        codex::Answer::None => codex::UNKNOWN_FOLDER,
        codex::Answer::Trusted => ("workspace-write", "on-request"),
        codex::Answer::Untrusted => ("workspace-write", "untrusted"),
        codex::Answer::Unclear => return BTreeMap::new(),
    };
    let Ok(mut own) = codex::Own::read(recipe, system) else {
        return BTreeMap::new();
    };
    // Whether the project is trusted isn't known here, so what its own
    // configuration chooses is left out too.
    for directory in place.directories() {
        let Ok(mut configuration) = codex::table(&directory.join(".codex/config.toml")) else {
            return BTreeMap::new();
        };
        configuration.remove("profile");
        own.configurations.push(configuration);
    }
    own.defaults_with(sandbox, approval)
}

/// The options that let Codex load a configuration with a policy it no longer
/// takes from one, and still takes for a thread.
pub const CODEX_ALWAYS_ASKS: [&str; 2] = ["-c", "approval_policy=\"on-request\""];

/// Whether the configuration Codex goes by for a chat of `recipe` asks before
/// most commands, with `approval_policy = "untrusted"`. Codex 0.150 and later
/// refuse that value in a file, and don't even start where the person's own
/// configuration has it, so a chat takes [`CODEX_ALWAYS_ASKS`] and asks for
/// the policy with its thread. `place` is the project whose configuration
/// counts too where Codex trusts it: for this chat, or by its own record.
pub fn codex_always_asks(recipe: &LaunchRecipe, place: Option<&Place>, trusted_here: bool) -> bool {
    codex::always_asks(recipe, place, trusted_here, Path::new(codex::SYSTEM))
}

/// The project's Codex configuration that would keep a chat trusting it from
/// starting, because Codex can't read it.
pub fn codex_unreadable(place: &Place) -> Option<PathBuf> {
    codex::configurations(place)
        .into_iter()
        .find(|path| codex::table(path).is_err())
}

/// What settles a project's trust for one Codex thread.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CodexTrust {
    /// Codex's `projects` configuration.
    pub projects: Value,
    /// The sandbox and approval policy to start the thread with where its
    /// launch names none, by their names in `thread/start`.
    pub modes: BTreeMap<&'static str, &'static str>,
    /// Those that hold in place of looser ones, also when it is resumed. None
    /// is stricter than a mode somebody asked for with the launch.
    pub limits: BTreeMap<&'static str, &'static str>,
    /// Those of the limits a resume itself is sent with. Each is the strictest
    /// mode there is, so it needs no look at the one the thread has. A goal or
    /// a waiting message can go on as soon as the thread is back.
    pub resumed: BTreeMap<&'static str, &'static str>,
    /// What else holds for the sandbox a resumed thread was saved with, where
    /// the project is off.
    pub saved: Option<SavedSandbox>,
    /// More of the thread's configuration. The sandbox's part of it is for a
    /// new thread: Codex gives up the one a thread was saved with for it.
    pub settings: Map<String, Value>,
    /// The project's settings that may limit the chat and couldn't be kept.
    pub left: BTreeSet<String>,
    /// These without the mode somebody picked for the conversation, where that
    /// takes the place of some of them. See [`KeptLimits`].
    pub unpicked: Option<Box<CodexTrust>>,
}

/// What a project that is off leaves of the sandbox and modes a Codex thread was
/// saved with, which can have come from the project's own file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SavedSandbox {
    /// The sandbox its launch names, where the person's own may allow more:
    /// Codex goes by that one if it can't restore the thread's.
    pub mode: Option<&'static str>,
    /// The loosest sandbox and approval policy it is known to have without the
    /// project, by their names in `thread/start`. One that may be any, or that
    /// can't be told, isn't here.
    pub known: BTreeMap<&'static str, &'static str>,
    /// Settings of a sandbox that writes to the project, by their names in
    /// `thread/settings/update`.
    pub workspace: BTreeMap<&'static str, bool>,
    /// The permission profiles the person's own configuration goes by.
    pub profiles: BTreeSet<String>,
    /// The folders, besides its own, that the person's configuration or the
    /// launch lets the chat write to.
    pub folders: BTreeSet<PathBuf>,
}

impl CodexTrust {
    /// Whether the thread's own configuration trusts its project.
    pub fn trusts(&self) -> bool {
        let projects = self.projects.as_object();
        projects.is_some_and(|projects| {
            projects
                .values()
                .any(|project| project["trust_level"] == "trusted")
        })
    }

    /// The configuration a thread is started, resumed or forked with.
    pub fn configuration(&self) -> Map<String, Value> {
        let mut configuration = self.settings.clone();
        configuration.insert("projects".into(), self.projects.clone());
        configuration
    }

    /// The options that tell a whole Codex server which folders aren't trusted.
    /// They go before its command. A yes is for the thread alone: another one
    /// on the server doesn't get it, and Codex refuses what it can't take of a
    /// trusted project's configuration as it starts the thread, which can then
    /// start without.
    pub fn options(&self) -> [String; 2] {
        // One table, because Codex splits a longer name at every dot, and a
        // path has some. JSON quotes text as TOML does but for one character.
        let quoted = |text: &str| {
            Value::String(text.into())
                .to_string()
                .replace('\u{7f}', "\\u007F")
        };
        let projects: Vec<_> = self
            .projects
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(_, project)| project["trust_level"] == "untrusted")
            .map(|(path, _)| format!(r#"{}={{trust_level="untrusted"}}"#, quoted(path)))
            .collect();
        ["-c".into(), format!("projects={{{}}}", projects.join(","))]
    }

    /// Says which of the project's limits the thread may go without.
    pub fn left(&self) -> Option<String> {
        not_passed_on(&self.left)
    }
}

/// Says that `settings` of the project may limit a chat, which goes without.
fn not_passed_on(settings: &BTreeSet<String>) -> Option<String> {
    let names: Vec<_> = settings
        .iter()
        .map(|name| format!("“{}”", plain(name, MAX_NAME)))
        .collect();
    (!names.is_empty()).then(|| {
        format!(
            "The project may also limit the chat with {}, which cagents couldn’t pass on.",
            enumerated(&names)
        )
    })
}

/// Settles `place`'s trust for one Codex thread of `recipe`. An untrusted
/// thread is told so too: left unsaid, Codex records a folder it may write to
/// as trusted.
pub fn codex_trust(recipe: &LaunchRecipe, place: &Place, trusted: bool) -> CodexTrust {
    let codex::Modes { values, left } =
        codex::modes(recipe, place, trusted, Path::new(codex::SYSTEM));
    CodexTrust {
        projects: codex::told(recipe, place, trusted),
        modes: values,
        left,
        ..CodexTrust::default()
    }
}

/// How Codex refuses to start or resume a thread whose configuration it can't
/// use, in 0.157.1 and 0.159.3. What follows is the reason, usually as
/// `FILE:LINE:COLUMN: reason`.
const CODEX_REFUSES: &str = "failed to load configuration: ";

/// How a Codex thread starts once Codex refused it over the project's own
/// configuration, which it reads only in a project it trusts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexFallback {
    trust: CodexTrust,
    place: Place,
}

impl CodexFallback {
    pub fn new(recipe: &LaunchRecipe, place: &Place) -> Self {
        Self {
            trust: codex_trust(recipe, place, false),
            place: place.clone(),
        }
    }

    /// Whether `refusal`, Codex's answer to a thread, is about configuration.
    pub fn applies_to(refusal: &str) -> bool {
        refusal.starts_with(CODEX_REFUSES)
    }

    /// What the thread is told instead, and the row that says why.
    pub fn without_project(self, refusal: &str) -> (CodexTrust, Item) {
        let reason = codex::refused(&self.place, refusal);
        let mut remedy = format!("{reason} Once it is corrected, a new chat has them.");
        if let Some(left) = self.trust.left() {
            remedy = format!("{left} {remedy}");
        }
        let notice = codex::brings(&self.place).left_out(&remedy);
        (self.trust, notice)
    }
}

/// A path as cagents' own sentences name it.
pub fn shown(path: &Path) -> String {
    plain(&path.display().to_string(), MAX_WORDS)
}

/// `text` from a project or a provider as a part of cagents' own sentences: on
/// their line, in their direction, and of at most `limit` characters.
fn plain(text: &str, limit: usize) -> String {
    let mut characters = text.chars().map(|character| match character {
        '\u{61c}'
        | '\u{200b}'..='\u{200f}'
        | '\u{2028}'..='\u{202e}'
        | '\u{2066}'..='\u{2069}'
        | '\u{feff}' => ' ',
        character if character.is_control() => ' ',
        character => character,
    });
    let mut shown: String = characters.by_ref().take(limit).collect();
    if characters.next().is_some() {
        shown.push('…');
    }
    shown
}

/// Whether `text` seems to hold a password or key. Options are read by other
/// programs on the computer, so none that does goes there.
fn holds_secret(text: &str) -> bool {
    cagents::chat::redact_credentials(text).is_some()
        || cagents_os::credentials::without_credentials(text) != text
}

fn read(path: &Path) -> Option<String> {
    read_up_to(path, MAX_FILE_BYTES)
}

fn read_up_to(path: &Path, limit: u64) -> Option<String> {
    use std::io::Read as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    // A FIFO in place of the file must not hold the launch.
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY | libc::O_CLOEXEC)
        .open(path)
        .ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > limit {
        return None;
    }
    let mut text = String::new();
    file.take(limit).read_to_string(&mut text).ok()?;
    Some(text)
}

/// A file or folder that is there, or may be, and can't be read.
#[derive(Debug)]
struct Unread(PathBuf);

/// The text of the file at `path`, `None` where there is no file.
fn look(path: &Path, limit: u64) -> Result<Option<String>, Unread> {
    match read_up_to(path, limit) {
        Some(text) => Ok(Some(text)),
        None if fs::symlink_metadata(path).is_err_and(|error| absent(&error)) => Ok(None),
        None => Err(Unread(path.to_path_buf())),
    }
}

/// Whether `error` says there is nothing at a path, rather than that it can't
/// be looked at.
fn absent(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

/// The JSON file at `path`, null where there is none.
fn look_json(path: &Path, limit: u64) -> Result<Value, Unread> {
    look(path, limit)?.map_or(Ok(Value::Null), |text| {
        serde_json::from_str(&text).map_err(|_| Unread(path.to_path_buf()))
    })
}

fn has_entries(directory: &Path) -> Result<bool, Unread> {
    let unread = || Unread(directory.to_path_buf());
    match fs::read_dir(directory) {
        Ok(mut entries) => match entries.next() {
            Some(entry) => entry.map(|_| true).map_err(|_| unread()),
            None => Ok(false),
        },
        Err(error) if absent(&error) => Ok(false),
        Err(_) => Err(unread()),
    }
}

fn is_file(path: &Path) -> Result<bool, Unread> {
    match fs::metadata(path) {
        Ok(metadata) => Ok(metadata.is_file()),
        Err(error) if absent(&error) => Ok(false),
        Err(_) => Err(Unread(path.to_path_buf())),
    }
}

/// What was looked for, or nothing where it can't be read, which `unread`
/// then keeps.
fn noted<T: Default>(unread: &mut BTreeSet<PathBuf>, looked: Result<T, Unread>) -> T {
    looked.unwrap_or_else(|Unread(path)| {
        unread.insert(path);
        T::default()
    })
}

/// The directory a launch gives in `variable`, as an absolute path.
fn directory_from(recipe: &LaunchRecipe, variable: &str) -> Option<PathBuf> {
    recipe
        .environment
        .get(variable)
        .filter(|value| !value.is_empty() && !recipe.unset_environment.contains(variable))
        .map(|value| recipe.working_directory.join(value))
}

/// "a", "a and b", "a, b, c, d and 2 more".
fn enumerated(names: &[String]) -> String {
    let shown = &names[..names.len().min(NAMES_SHOWN)];
    match (shown, names.len() - shown.len()) {
        ([first @ .., last], 0) if !first.is_empty() => format!("{} and {last}", first.join(", ")),
        (shown, 0) => shown.concat(),
        (shown, more) => format!("{} and {more} more", shown.join(", ")),
    }
}

/// "MCP server docs", "MCP servers docs and wiki".
fn servers(names: &BTreeSet<String>) -> Option<String> {
    let names: Vec<_> = names.iter().map(|name| plain(name, MAX_NAME)).collect();
    match names.as_slice() {
        [] => None,
        [only] => Some(format!("MCP server {only}")),
        names => Some(format!("MCP servers {}", enumerated(names))),
    }
}

fn counted(count: usize, one: &str, many: &str) -> Option<String> {
    match count {
        0 => None,
        1 => Some(format!("1 {one}")),
        count => Some(format!("{count} {many}")),
    }
}

mod claude {
    use super::*;

    /// The tools whose permission rules name paths. A leading `/` there
    /// means the directory of the settings the rule is written in.
    const PATH_TOOLS: [&str; 7] = [
        "Edit",
        "Read",
        "Write",
        "MultiEdit",
        "NotebookEdit",
        "Glob",
        "Grep",
    ];

    /// What Claude Code holds back in a project nobody trusted. Its hooks,
    /// variables and other MCP servers run in a chat either way.
    #[derive(Debug, Default, PartialEq, Eq)]
    pub(super) struct Project {
        allow: Vec<String>,
        directories: Vec<String>,
        /// MCP servers that run a command for their headers, and the files
        /// that name them, the closest last.
        servers: BTreeSet<String>,
        configurations: Vec<Configuration>,
        /// The files that couldn't be read.
        unread: BTreeSet<PathBuf>,
    }

    #[derive(Debug, PartialEq, Eq)]
    enum Configuration {
        /// Every server in the file is on, so the file itself can be named.
        File(PathBuf),
        /// The person turned some off. These are the others.
        Servers(Value),
    }

    /// The largest `.claude.json` read. It grows with every project used.
    const MAX_RECORD_BYTES: u64 = 32 * 1024 * 1024;

    pub(super) fn recorded(recipe: &LaunchRecipe, place: &Place) -> Result<bool, Unread> {
        // Unread, it may hold an answer, or turn one of the servers off.
        let projects = records(recipe)?;
        Ok(place
            .directory
            .ancestors()
            .chain([place.root.as_path()])
            .any(|directory| {
                directory.to_str().is_some_and(|key| {
                    projects.get(key).is_some_and(|project| {
                        project["hasTrustDialogAccepted"].as_bool() == Some(true)
                    })
                })
            }))
    }

    /// What Claude Code recorded of each project, none where it has no
    /// record. An error when there is one that can't be read.
    pub(super) fn records(recipe: &LaunchRecipe) -> Result<Map<String, Value>, Unread> {
        let Some(home) =
            directory_from(recipe, "CLAUDE_CONFIG_DIR").or_else(|| directory_from(recipe, "HOME"))
        else {
            return Ok(Map::new());
        };
        let mut record = look_json(&home.join(".claude.json"), MAX_RECORD_BYTES)?;
        Ok(match record.get_mut("projects") {
            Some(Value::Object(projects)) => std::mem::take(projects),
            _ => Map::new(),
        })
    }

    impl Project {
        pub(super) fn read(recipe: &LaunchRecipe, place: &Place) -> Self {
            let options = Options::of(&recipe.arguments);
            let mut project = Self::default();
            if options.is_reduced {
                return project;
            }
            let mut settings = Vec::new();
            for (source, name) in [
                ("project", "settings.json"),
                ("local", "settings.local.json"),
            ] {
                if options.sources.contains(source) {
                    let path = place.directory.join(".claude").join(name);
                    settings.push(noted(&mut project.unread, look_json(&path, MAX_FILE_BYTES)));
                }
            }
            let mut room = MAX_HANDED_BYTES;
            for settings in &settings {
                let permissions = &settings["permissions"];
                for rule in strings(&permissions["allow"]) {
                    // A command approved with a key in it asks again. A rule
                    // that starts like an option would be read as one.
                    if rule.is_empty()
                        || rule.starts_with('-')
                        || rule.contains('\0')
                        || holds_secret(rule.strip_suffix(":*)").unwrap_or(rule))
                    {
                        continue;
                    }
                    let rule = anchored(rule, &place.directory);
                    if !project.allow.contains(&rule) && fits(&mut room, &rule) {
                        project.allow.push(rule);
                    }
                }
                for directory in strings(&permissions["additionalDirectories"]) {
                    if directory.is_empty() || directory.contains('\0') {
                        continue;
                    }
                    let own = directory
                        .strip_prefix('~')
                        .filter(|rest| rest.is_empty() || rest.starts_with('/'));
                    let directory = if let Some(rest) = own {
                        let Some(home) = directory_from(recipe, "HOME") else {
                            continue;
                        };
                        home.join(rest.trim_start_matches('/'))
                            .to_string_lossy()
                            .into_owned()
                    } else {
                        let joined = place.directory.join(directory);
                        joined.to_string_lossy().into_owned()
                    };
                    if !project.directories.contains(&directory) && fits(&mut room, &directory) {
                        project.directories.push(directory);
                    }
                }
            }
            if options.takes_project_servers {
                let mut off: BTreeSet<String> = settings
                    .iter()
                    .flat_map(|settings| strings(&settings["disabledMcpjsonServers"]))
                    .map(str::to_owned)
                    .collect();
                match turned_off(recipe, place) {
                    Ok(turned_off) => {
                        off.extend(turned_off);
                        project.read_servers(place, &off, &mut room);
                    }
                    // Unread, the person's own settings may turn any of them
                    // off, which matters only where there are some.
                    Err(Unread(path)) => {
                        let mut others = Self::default();
                        others.read_servers(place, &off, &mut room);
                        project.unread.append(&mut others.unread);
                        if !others.servers.is_empty() {
                            project.unread.insert(path);
                        }
                    }
                }
            }
            project
        }

        fn read_servers(&mut self, place: &Place, off: &BTreeSet<String>, room: &mut usize) {
            for directory in place.directories() {
                let path = directory.join(".mcp.json");
                let mut file = noted(&mut self.unread, look_json(&path, MAX_FILE_BYTES));
                let Some(Value::Object(servers)) = file.get_mut("mcpServers").map(Value::take)
                else {
                    continue;
                };
                let asks = |server: &Value| server["headersHelper"].is_string();
                if servers.keys().any(|name| off.contains(name)) {
                    // The rest are named one by one, on a command line other
                    // programs can read, so none that holds a secret.
                    let on: Map<String, Value> = servers
                        .into_iter()
                        .filter(|(name, server)| {
                            !off.contains(name)
                                && asks(server)
                                && !holds_secret(name)
                                && shows_no_secret(server)
                        })
                        .collect();
                    let names: Vec<_> = on.keys().cloned().collect();
                    let on = json!({ "mcpServers": on });
                    if !names.is_empty() && fits(room, &on.to_string()) {
                        self.servers.extend(names);
                        self.configurations.push(Configuration::Servers(on));
                    }
                } else if servers.values().any(asks) {
                    self.servers.extend(
                        servers
                            .iter()
                            .filter(|(_, server)| asks(server))
                            .map(|(name, _)| name.clone()),
                    );
                    self.configurations.push(Configuration::File(path));
                }
            }
        }

        pub(super) fn describe(self) -> Brings {
            let found = [
                counted(self.allow.len(), "permission rule", "permission rules"),
                counted(self.directories.len(), "extra folder", "extra folders"),
                servers(&self.servers),
            ];
            Brings {
                found: found.into_iter().flatten().collect(),
                unread: self.unread,
            }
        }

        pub(super) fn hand_over(self, arguments: &mut Vec<String>) {
            // As options, not settings: those a chat's settings hold are its
            // own rules, which the panel offers to remove and a resume keeps.
            // Every rule that asks or denies still wins over these.
            if !self.allow.is_empty() {
                arguments.push("--allowedTools".into());
                arguments.extend(self.allow);
            }
            if !self.directories.is_empty() {
                arguments.push("--add-dir".into());
                arguments.extend(self.directories);
            }
            for configuration in self.configurations {
                let value = match configuration {
                    Configuration::File(path) => path.to_string_lossy().into_owned(),
                    Configuration::Servers(servers) => servers.to_string(),
                };
                arguments.extend(["--mcp-config".into(), value]);
            }
        }
    }

    /// Whether `text` still fits on the command line, and takes its place.
    fn fits(room: &mut usize, text: &str) -> bool {
        // Each argument ends in a byte of its own.
        let left = room.checked_sub(text.len() + 1);
        if left.is_none() {
            tracing::warn!("A project's configuration is too large to hand over whole");
        }
        *room = left.unwrap_or(*room);
        left.is_some()
    }

    /// Whether an MCP server that runs a command for its headers can be
    /// written on the command line: it says nothing but where it is and the
    /// command, and neither holds a key.
    fn shows_no_secret(server: &Value) -> bool {
        server.as_object().is_some_and(|server| {
            server.iter().all(|(name, value)| {
                matches!(name.as_str(), "type" | "url" | "headersHelper")
                    && value.as_str().is_some_and(|value| {
                        !holds_secret(value) && (name != "url" || !value.contains(['?', '@']))
                    })
            })
        })
    }

    /// `rule` as it reads from another settings file: `Edit(/src/**)` means
    /// the project's own `src`, so it is written out from the root.
    pub(super) fn anchored(rule: &str, directory: &Path) -> String {
        rule.split_once('(')
            .filter(|(tool, path)| {
                PATH_TOOLS.contains(tool) && path.starts_with('/') && !path.starts_with("//")
            })
            .map_or_else(
                || rule.to_owned(),
                |(tool, path)| format!("{tool}(/{}{path}", directory.display()),
            )
    }

    /// The person's own settings file.
    pub(super) fn own_settings(recipe: &LaunchRecipe) -> Option<PathBuf> {
        let home = directory_from(recipe, "CLAUDE_CONFIG_DIR")
            .or_else(|| Some(directory_from(recipe, "HOME")?.join(".claude")))?;
        Some(home.join("settings.json"))
    }

    /// The project's MCP servers the person turned off for themselves.
    fn turned_off(recipe: &LaunchRecipe, place: &Place) -> Result<Vec<String>, Unread> {
        let own = own_settings(recipe)
            .map(|path| look_json(&path, MAX_FILE_BYTES))
            .transpose()?;
        let recorded = records(recipe)?;
        let here = [&place.directory, &place.checkout, &place.root]
            .into_iter()
            .filter_map(|directory| recorded.get(directory.to_str()?));
        Ok(own
            .iter()
            .chain(here)
            .flat_map(|source| strings(&source["disabledMcpjsonServers"]))
            .map(str::to_owned)
            .collect())
    }

    pub(super) fn strings(value: &Value) -> impl Iterator<Item = &str> {
        value
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
    }

    /// Whether a launch with `arguments` leaves the project's hooks and MCP
    /// servers to Claude Code, which runs most of them without trust.
    pub(super) fn runs_the_rest(arguments: &[String]) -> bool {
        let options = Options::of(arguments);
        !options.is_reduced && options.takes_project_servers
    }

    /// What a launch's own options leave of a project's configuration.
    pub(super) struct Options<'a> {
        pub(super) sources: BTreeSet<&'a str>,
        /// Also true where a switch may leave them out.
        pub(super) takes_project_servers: bool,
        /// Whether a switch leaves out most of what isn't named with the
        /// launch, which trust adds nothing to. Claude Code still goes by the
        /// project's settings files then, such as their variables.
        is_reduced: bool,
    }

    impl<'a> Options<'a> {
        pub(super) fn of(arguments: &'a [String]) -> Self {
            let mut options = Self {
                sources: BTreeSet::from(["project", "local"]),
                takes_project_servers: true,
                is_reduced: false,
            };
            let mut arguments = arguments.iter().peekable();
            while let Some(argument) = arguments.next() {
                let (flag, inline) = argument
                    .split_once('=')
                    .map_or((argument.as_str(), None), |(flag, value)| {
                        (flag, Some(value))
                    });
                match fresh::claude_arity(flag) {
                    Some(fresh::ArgumentArity::Value) => {
                        let value = inline.or_else(|| arguments.next().map(String::as_str));
                        if flag == "--setting-sources" {
                            options.sources = value
                                .unwrap_or_default()
                                .split(',')
                                .map(str::trim)
                                .collect();
                            options.takes_project_servers = options.sources.contains("project");
                        }
                    }
                    Some(fresh::ArgumentArity::Values) if inline.is_none() => {
                        while arguments.next_if(|value| !value.starts_with('-')).is_some() {}
                    }
                    _ if matches!(flag, "--bare" | "--safe-mode") => options.is_reduced = true,
                    _ if flag == "--strict-mcp-config" => options.takes_project_servers = false,
                    _ => {}
                }
            }
            options
        }
    }
}

mod codex {
    use super::*;

    /// Where the computer's administrator configures Codex.
    pub(super) const SYSTEM: &str = "/etc/codex";

    /// The sandbox and approval policy Codex uses in a folder it knows
    /// nothing of.
    pub(super) const UNKNOWN_FOLDER: (&str, &str) = ("read-only", "on-request");

    /// What Codex finds recorded of a project's trust when a chat starts.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum Answer {
        None,
        Trusted,
        Untrusted,
        /// Its files can't be read, or they say more than one thing.
        Unclear,
    }

    pub(super) fn home(recipe: &LaunchRecipe) -> Option<PathBuf> {
        directory_from(recipe, "CODEX_HOME")
            .or_else(|| Some(directory_from(recipe, "HOME")?.join(".codex")))
    }

    /// A choice of Codex's that a project's configuration may make stricter.
    pub(super) struct Choice {
        /// Its names in a configuration and in `thread/start`.
        pub(super) key: &'static str,
        pub(super) setting: &'static str,
        /// The settings that can choose it instead.
        pub(super) elsewhere: &'static [&'static str],
        /// The strictest first.
        pub(super) modes: &'static [&'static str],
        /// The list of what the computer's policy allows of it.
        allowed: &'static str,
    }

    pub(super) const SANDBOX: Choice = Choice {
        key: "sandbox_mode",
        setting: "sandbox",
        elsewhere: &["default_permissions", "permissions", "profile"],
        modes: &["read-only", "workspace-write", "danger-full-access"],
        allowed: "allowed_sandbox_modes",
    };

    pub(super) const APPROVAL: Choice = Choice {
        key: "approval_policy",
        setting: "approvalPolicy",
        elsewhere: &["profile"],
        modes: &["untrusted", "on-request", "on-failure", "never"],
        allowed: "allowed_approval_policies",
    };

    impl Choice {
        pub(super) fn rank(&self, mode: &str) -> Option<usize> {
            self.modes.iter().position(|known| *known == mode)
        }

        /// The mode at `rank` as current Codex takes it for a thread. It no
        /// longer takes "on-failure", and "on-request" is stricter.
        pub(super) fn mode(&self, rank: usize) -> &'static str {
            match self.modes[rank] {
                "on-failure" => "on-request",
                mode => mode,
            }
        }

        /// What keeps a thread from doing more than the mode at `rank`, if
        /// anything does more.
        pub(super) fn limit(&self, rank: usize) -> Option<(&'static str, &'static str)> {
            (rank + 1 < self.modes.len()).then(|| (self.setting, self.mode(rank)))
        }

        /// How strict `project` asks to be. A value cagents doesn't know may
        /// be the strictest.
        pub(super) fn asked(&self, project: &toml::Table) -> Option<usize> {
            let mode = project.get(self.key)?;
            Some(mode.as_str().and_then(|mode| self.rank(mode)).unwrap_or(0))
        }
    }

    /// A limit of the project's that can't be put in place of what the person
    /// or the computer's administrator chose.
    pub(super) struct Left;

    /// How Codex is configured apart from the project.
    pub(super) struct Own {
        /// The person's, and the computer's, whose last one is its
        /// administrator's.
        pub(super) configurations: Vec<toml::Table>,
        requirements: toml::Table,
    }

    impl Own {
        pub(super) fn read(recipe: &LaunchRecipe, system: &Path) -> Result<Self, Unread> {
            let own = home(recipe).map(|home| home.join("config.toml"));
            Ok(Self {
                configurations: own
                    .into_iter()
                    .chain(computer(system))
                    .map(|path| table(&path))
                    .collect::<Result<_, _>>()?,
                requirements: table(&system.join("requirements.toml"))?,
            })
        }

        pub(super) fn named(&self, keys: &[&str]) -> bool {
            self.configurations
                .iter()
                .any(|configuration| keys.iter().any(|key| configuration.contains_key(*key)))
        }

        /// The permission profiles it can go by.
        pub(super) fn profiles(&self) -> BTreeSet<String> {
            self.configurations
                .iter()
                .chain([&self.requirements])
                .filter_map(|configuration| configuration.get("default_permissions")?.as_str())
                .map(str::to_owned)
                .collect()
        }

        /// The setting `path` leads to.
        pub(super) fn value(&self, path: &[&str]) -> Option<&toml::Value> {
            let (first, below) = path.split_first()?;
            self.configurations.iter().find_map(|configuration| {
                below
                    .iter()
                    .try_fold(configuration.get(*first)?, |value, name| value.get(*name))
            })
        }

        /// Asking for what policy forbids would refuse the chat.
        fn allows(&self, choice: &Choice, mode: &str) -> bool {
            let profiles = choice.key == SANDBOX.key
                && self
                    .requirements
                    .contains_key("allowed_permission_profiles");
            !profiles
                && self
                    .requirements
                    .get(choice.allowed)
                    .and_then(toml::Value::as_array)
                    .is_none_or(|allowed| allowed.iter().any(|value| value.as_str() == Some(mode)))
        }

        /// The modes Codex uses in a folder it knows nothing of, where no
        /// configuration chooses them.
        pub(super) fn defaults(&self) -> BTreeMap<&'static str, &'static str> {
            let (sandbox, approval) = UNKNOWN_FOLDER;
            self.defaults_with(sandbox, approval)
        }

        /// `sandbox` and `approval`, each where no configuration chooses
        /// another and policy allows it.
        pub(super) fn defaults_with(
            &self,
            sandbox: &'static str,
            approval: &'static str,
        ) -> BTreeMap<&'static str, &'static str> {
            [(&SANDBOX, sandbox), (&APPROVAL, approval)]
                .into_iter()
                .filter(|(choice, mode)| {
                    !self.named(&[choice.key])
                        && !self.named(choice.elsewhere)
                        && self.allows(choice, mode)
                })
                .map(|(choice, mode)| (choice.setting, mode))
                .collect()
        }

        /// What the person's `choice` is, or the launch's where `launched`
        /// names one. An error where it can't be told.
        pub(super) fn rank(
            &self,
            choice: &Choice,
            launched: &Launched,
        ) -> Result<Option<usize>, Left> {
            let mode = match launched.get(choice.setting) {
                Some(mode) => *mode,
                None if self.named(choice.elsewhere) => return Err(Left),
                None => match self
                    .configurations
                    .iter()
                    .find_map(|configuration| configuration.get(choice.key))
                {
                    Some(mode) => mode.as_str().ok_or(Left)?,
                    None => return Ok(None),
                },
            };
            choice.rank(mode).map(Some).ok_or(Left)
        }

        /// The mode of `choice` to start with where the one at `wanted` is
        /// stricter than the person's own, `None` where theirs is as strict.
        /// It never takes the place of one that could be stricter in another
        /// way.
        pub(super) fn stricter(
            &self,
            choice: &Choice,
            wanted: usize,
            launched: &Launched,
        ) -> Result<Option<&'static str>, Left> {
            let mode = choice.mode(wanted);
            if wanted + 1 == choice.modes.len() {
                return Ok(None);
            }
            // Codex puts the administrator's before a thread's.
            if let Some(managed) = self
                .configurations
                .last()
                .and_then(|managed| managed.get(choice.key))
            {
                let managed = managed.as_str().and_then(|mode| choice.rank(mode));
                return if managed.is_some_and(|managed| managed <= wanted) {
                    Ok(None)
                } else {
                    Err(Left)
                };
            }
            // Only the strictest is sure to be, where nothing chose one.
            let own = self.rank(choice, launched)?.unwrap_or(1);
            if own <= wanted {
                return Ok(None);
            }
            // An agent that may never ask can't leave its sandbox either, so
            // letting it ask is stricter only where there is none.
            if choice.modes[own] == "never" {
                let sandbox = self.rank(&SANDBOX, launched)?;
                if sandbox.is_none_or(|sandbox| SANDBOX.modes[sandbox] != "danger-full-access") {
                    return Err(Left);
                }
            }
            if self.allows(choice, mode) {
                Ok(Some(mode))
            } else {
                Err(Left)
            }
        }

        /// The person's own mode of `choice` where the project's at `wanted`
        /// allows more, `None` where it doesn't. An error where theirs can't
        /// be told.
        pub(super) fn looser(
            &self,
            choice: &Choice,
            wanted: usize,
        ) -> Result<Option<&'static str>, Left> {
            // Codex puts the administrator's before a project's.
            let managed = self
                .configurations
                .last()
                .is_some_and(|managed| managed.contains_key(choice.key));
            if managed || wanted == 0 {
                return Ok(None);
            }
            let own = match self.rank(choice, &Launched::new())? {
                Some(own) => own,
                None => self
                    .defaults()
                    .get(choice.setting)
                    .and_then(|mode| choice.rank(mode))
                    .ok_or(Left)?,
            };
            if wanted <= own {
                return Ok(None);
            }
            let mode = choice.mode(own);
            if self.allows(choice, mode) {
                Ok(Some(mode))
            } else {
                Err(Left)
            }
        }

        /// The loosest mode of `choice` a thread can have without the project:
        /// the person's own, or the one at `asked`, which its launch named for
        /// somebody. `None` where that is any mode, or can't be told.
        pub(super) fn known(
            &self,
            choice: &Choice,
            asked: Option<usize>,
        ) -> Option<(&'static str, &'static str)> {
            // Codex puts the administrator's before a project's.
            let managed = self
                .configurations
                .last()
                .is_some_and(|managed| managed.contains_key(choice.key));
            if managed {
                return None;
            }
            // In a project it trusted before, Codex lets a chat write.
            let own = self.rank(choice, &Launched::new()).ok()?.unwrap_or(1);
            let rank = asked.map_or(own, |asked| asked.max(own));
            (rank + 1 < choice.modes.len()).then(|| (choice.setting, choice.modes[rank]))
        }

        /// The strictest mode of `choice`, for where what the project forbids
        /// can't be told or kept another way. It holds whatever the chat has
        /// now, also where that never asks: Codex then runs without a word
        /// what a rule of the project's would have stopped. An error where the
        /// administrator, or a profile that may be stricter, comes first.
        pub(super) fn strictest(
            &self,
            choice: &Choice,
            launched: &Launched,
        ) -> Result<&'static str, Left> {
            let mode = choice.modes[0];
            let managed = self
                .configurations
                .last()
                .and_then(|managed| managed.get(choice.key));
            let elsewhere = !launched.contains_key(choice.setting) && self.named(choice.elsewhere);
            let taken = managed.is_none_or(|managed| managed.as_str() == Some(mode));
            if taken && !elsewhere && self.allows(choice, mode) {
                Ok(mode)
            } else {
                Err(Left)
            }
        }
    }

    pub(super) fn always_asks(
        recipe: &LaunchRecipe,
        place: Option<&Place>,
        trusted_here: bool,
        system: &Path,
    ) -> bool {
        // A file that can't be read is Codex's to refuse.
        let Ok(own) = Own::read(recipe, system) else {
            return false;
        };
        let project = place
            .filter(|place| trusted_here || trusts(recipe, place, system))
            .into_iter()
            .flat_map(|place| place.directories().into_iter().rev())
            .filter_map(|directory| table(&directory.join(".codex/config.toml")).ok())
            .find_map(|configuration| configuration.get(APPROVAL.key).cloned());
        // The administrator's comes first, and no option replaces it.
        let managed = own
            .configurations
            .last()
            .is_some_and(|managed| managed.contains_key(APPROVAL.key));
        let policy = project.as_ref().or_else(|| own.value(&[APPROVAL.key]));
        let always = APPROVAL.modes[0];
        !managed
            && policy.and_then(toml::Value::as_str) == Some(always)
            && own.allows(&APPROVAL, always)
    }

    /// The modes a launch names itself, by their names in `thread/start`.
    pub(super) type Launched<'a> = BTreeMap<&'static str, &'a str>;

    /// The modes Codex's own `arguments` choose.
    pub(super) fn launched(arguments: &[String]) -> Launched<'_> {
        let mut chosen = Launched::new();
        let mut arguments = arguments.iter().map(String::as_str);
        while let Some(argument) = arguments.next() {
            let choice = match argument {
                "-s" | "--sandbox" => &SANDBOX,
                "-a" | "--ask-for-approval" => &APPROVAL,
                "--dangerously-bypass-approvals-and-sandbox" | "--yolo" => {
                    chosen.insert(SANDBOX.setting, "danger-full-access");
                    chosen.insert(APPROVAL.setting, "never");
                    continue;
                }
                "-m" | "--model" | "-c" | "--config" | "--sock" | "--remote" => {
                    arguments.next();
                    continue;
                }
                _ => continue,
            };
            if let Some(mode) = arguments.next() {
                chosen.insert(choice.setting, mode);
            }
        }
        chosen
    }

    /// The modes a thread is started with where its launch names none.
    #[derive(Debug, Default)]
    pub(super) struct Modes {
        pub(super) values: BTreeMap<&'static str, &'static str>,
        /// The project's settings that may be stricter and couldn't be kept.
        pub(super) left: BTreeSet<String>,
    }

    /// The sandbox and approval policy Codex uses in a folder it knows
    /// nothing of, where no configuration chooses them. A trust level of
    /// either kind would otherwise let the chat write to the project, and
    /// "untrusted" would ask before nearly every command, while the person
    /// only settled what the project's own configuration may do. An untrusted
    /// project's stricter choice is among them, since Codex leaves it out.
    pub(super) fn modes(
        recipe: &LaunchRecipe,
        place: &Place,
        trusted: bool,
        system: &Path,
    ) -> Modes {
        // A file that can't be read may choose either.
        let Ok(mut own) = Own::read(recipe, system) else {
            return Modes::default();
        };
        let project: Vec<_> = place
            .directories()
            .into_iter()
            .map(|directory| table(&directory.join(".codex/config.toml")))
            .collect();
        if trusted {
            for configuration in project {
                let Ok(mut configuration) = configuration else {
                    return Modes::default();
                };
                // Codex takes a profile from the person's own files only.
                configuration.remove("profile");
                own.configurations.push(configuration);
            }
            return Modes {
                values: own.defaults(),
                left: BTreeSet::new(),
            };
        }
        let mut modes = Modes {
            values: own.defaults(),
            left: BTreeSet::new(),
        };
        // What an untrusted project asks for still holds where it is stricter
        // than the person's own choice. The nearest configuration counts.
        for choice in [&SANDBOX, &APPROVAL] {
            let asked = project
                .iter()
                .rev()
                .flatten()
                .find_map(|configuration| choice.asked(configuration));
            match asked.map(|asked| own.stricter(choice, asked, &Launched::new())) {
                Some(Ok(Some(mode))) => {
                    modes.values.insert(choice.setting, mode);
                }
                Some(Err(Left)) => {
                    modes.left.insert(choice.key.into());
                }
                Some(Ok(None)) | None => {}
            }
        }
        modes
    }

    /// The files that configure Codex for everyone on the computer.
    fn computer(system: &Path) -> [PathBuf; 2] {
        ["config.toml", "managed_config.toml"].map(|name| system.join(name))
    }

    /// The directories Codex looks a project's trust up by: each whose
    /// configuration it reads, and the primary checkout.
    pub(super) fn decided(place: &Place) -> Vec<&Path> {
        let mut directories = place.directories();
        if place.root != place.checkout {
            directories.push(&place.root);
        }
        directories
    }

    /// Codex's `projects` configuration that trusts `place` or not. Codex
    /// decides for each directory whose configuration it reads.
    pub(super) fn told(recipe: &LaunchRecipe, place: &Place, trusted: bool) -> Value {
        let own = decided(place);
        // A person may have Codex look for a project further up, in what is
        // off around this one.
        let mut untrusted: Vec<_> = place
            .off
            .iter()
            .chain(&place.off_around)
            .flat_map(|off| &off.around)
            .map(PathBuf::as_path)
            .filter(|folder| !own.contains(folder))
            .collect();
        if !trusted {
            untrusted.extend(&own);
        }
        let level = |trusted| {
            let level = if trusted { "trusted" } else { "untrusted" };
            json!({ "trust_level": level })
        };
        // A yes may be recorded by the way the chat's folder was written.
        let mut told: Map<_, _> = place
            .spellings(&recipe.working_directory, &untrusted)
            .into_iter()
            .map(|name| (name, level(false)))
            .collect();
        for directory in own {
            told.insert(directory.to_string_lossy().into_owned(), level(trusted));
        }
        told.into()
    }

    /// The primary checkout's directory for `directory` of a linked worktree.
    /// `None` where the repository has no primary checkout: Codex then runs
    /// the worktree's own hooks.
    fn in_primary(place: &Place, directory: &Path) -> Option<PathBuf> {
        let below = directory.strip_prefix(&place.checkout).ok()?;
        Some(place.primary.as_ref()?.join(below))
    }

    /// The project's `config.toml` files.
    pub(super) fn configurations(place: &Place) -> Vec<PathBuf> {
        folders(place)
            .into_iter()
            .map(|folder| folder.join("config.toml"))
            .collect()
    }

    /// The project's own folders Codex configures itself from, the primary
    /// checkout's among them for the hooks it takes from there.
    fn folders(place: &Place) -> Vec<PathBuf> {
        let directories = place.directories();
        let primary = directories
            .iter()
            .filter_map(|directory| in_primary(place, directory));
        directories
            .iter()
            .map(|directory| directory.to_path_buf())
            .chain(primary)
            .map(|directory| directory.join(".codex"))
            .collect()
    }

    /// The file's settings, none where there is no file.
    pub(super) fn table(path: &Path) -> Result<toml::Table, Unread> {
        look(path, MAX_FILE_BYTES)?.map_or_else(
            || Ok(toml::Table::new()),
            |text| toml::from_str(&text).map_err(|_| Unread(path.to_path_buf())),
        )
    }

    /// Why Codex refused a thread over the project's configuration: the file
    /// and the setting where they can be told, or the file and what Codex
    /// said. Codex names a line, not its setting.
    pub(super) fn refused(place: &Place, refusal: &str) -> String {
        let reason = refusal.strip_prefix(CODEX_REFUSES).unwrap_or(refusal);
        let named = folders(place)
            .iter()
            .flat_map(|folder| ["config.toml", "hooks.json"].map(|name| folder.join(name)))
            .filter_map(|file| {
                let (before, after) = reason.split_once(file.to_str()?)?;
                Some((file, before.len(), after))
            })
            // Codex names the file first. What it says next may hold the path
            // of another, and one's path may end in another's.
            .min_by_key(|(file, at, _)| (*at, std::cmp::Reverse(file.as_os_str().len())));
        let Some((file, _, after)) = named else {
            return format!(
                "Codex can’t use the project’s configuration. It says: {}.",
                words(reason)
            );
        };
        let shown = shown(&file);
        let setting = after
            .strip_prefix(':')
            .and_then(|after| after.split(':').next()?.parse::<usize>().ok())
            .and_then(|line| setting_at(&read(&file)?, line));
        match setting {
            Some(setting) => format!(
                "Codex can’t use “{}” in {shown}.",
                plain(&setting, MAX_NAME)
            ),
            None => format!(
                "Codex can’t use {shown}. It says: {}.",
                words(after.trim_start_matches([':', ' ']))
            ),
        }
    }

    /// The first line of what Codex said, short and without a password or key.
    fn words(said: &str) -> String {
        let line = said
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or("nothing more");
        let line = cagents_os::credentials::without_credentials(line);
        let line = cagents::chat::redact_credentials(&line).unwrap_or(line);
        plain(line.trim_end_matches('.'), MAX_WORDS)
    }

    /// The setting written on `line` of the configuration `text`, counted
    /// from one. `None` where the line alone doesn't say.
    pub(super) fn setting_at(text: &str, line: usize) -> Option<String> {
        let lines: Vec<_> = text.lines().take(line).map(str::trim).collect();
        let header = |line: &str| line.starts_with('[').then(|| path(line)).flatten();
        let written = *lines.get(line.checked_sub(1)?)?;
        let mut setting = lines
            .iter()
            .rev()
            .find_map(|line| header(line))
            .unwrap_or_default();
        if header(written).is_none() {
            let (name, _) = written.split_once('=')?;
            setting.extend(path(&format!("{name}= 0"))?);
        }
        // A line of a longer text or list can look like either.
        let whole = toml::Value::Table(toml::from_str(text).ok()?);
        holds(&whole, &setting)
            .then(|| setting.join("."))
            .filter(|setting| setting.chars().count() <= MAX_WORDS)
    }

    /// The names that lead to the only setting in `text`.
    fn path(text: &str) -> Option<Vec<String>> {
        let mut table: toml::Table = toml::from_str(text).ok()?;
        let mut path = Vec::new();
        while let Some((name, value)) = table.into_iter().next() {
            path.push(name);
            table = match value {
                toml::Value::Table(table) => table,
                toml::Value::Array(mut items) => match items.pop() {
                    Some(toml::Value::Table(table)) => table,
                    _ => break,
                },
                _ => break,
            };
        }
        (!path.is_empty()).then_some(path)
    }

    fn holds(value: &toml::Value, setting: &[String]) -> bool {
        let Some((name, below)) = setting.split_first() else {
            return true;
        };
        match value {
            toml::Value::Table(table) => table.get(name).is_some_and(|value| holds(value, below)),
            toml::Value::Array(items) => items.iter().any(|item| holds(item, setting)),
            _ => false,
        }
    }

    pub(super) fn recorded(
        recipe: &LaunchRecipe,
        place: &Place,
        system: &Path,
    ) -> Result<bool, Unread> {
        answered(recipe, place, &decided(place), system)
    }

    /// Whether the person or the computer's administrator said to trust one of
    /// `directories` or not.
    pub(super) fn answered(
        recipe: &LaunchRecipe,
        place: &Place,
        directories: &[&Path],
        system: &Path,
    ) -> Result<bool, Unread> {
        if home(recipe).is_none() {
            // Nowhere to look for an answer, so there may be one.
            return Ok(true);
        }
        says(recipe, place, directories, system, |_| true)
    }

    /// What the person or the administrator answered for the two directories
    /// Codex looks an answer up by. Where they differ, which one counts is
    /// left to Codex.
    pub(super) fn answer(recipe: &LaunchRecipe, place: &Place, system: &Path) -> Answer {
        let Some(home) = home(recipe) else {
            return Answer::Unclear;
        };
        let consulted = [place.directory.as_path(), place.root.as_path()];
        let names = place.spellings(&recipe.working_directory, &consulted);
        let mut found = Answer::None;
        for path in [home.join("config.toml")]
            .into_iter()
            .chain(computer(system))
        {
            let Ok(configuration) = table(&path) else {
                return Answer::Unclear;
            };
            let Some(projects) = configuration
                .get("projects")
                .and_then(toml::Value::as_table)
            else {
                continue;
            };
            for level in names
                .iter()
                .filter_map(|name| projects.get(name)?.get("trust_level"))
            {
                let level = match level.as_str() {
                    Some("trusted") => Answer::Trusted,
                    Some("untrusted") => Answer::Untrusted,
                    _ => return Answer::Unclear,
                };
                if found != Answer::None && found != level {
                    return Answer::Unclear;
                }
                found = level;
            }
        }
        found
    }

    /// Whether Codex's own record trusts `place`. One that can't be read may.
    fn trusts(recipe: &LaunchRecipe, place: &Place, system: &Path) -> bool {
        let trusted = |level: &toml::Value| level.as_str() == Some("trusted");
        says(recipe, place, &decided(place), system, trusted).unwrap_or(true)
    }

    /// Whether a trust level Codex has for one of `directories` is `wanted`.
    fn says(
        recipe: &LaunchRecipe,
        place: &Place,
        directories: &[&Path],
        system: &Path,
        wanted: impl Fn(&toml::Value) -> bool,
    ) -> Result<bool, Unread> {
        let names = place.spellings(&recipe.working_directory, directories);
        for path in home(recipe)
            .map(|home| home.join("config.toml"))
            .into_iter()
            .chain(computer(system))
        {
            // One that is there and can't be read may hold an answer.
            let configuration = table(&path)?;
            let answered = configuration
                .get("projects")
                .and_then(toml::Value::as_table)
                .is_some_and(|projects| {
                    names
                        .iter()
                        .filter_map(|name| projects.get(name))
                        .filter_map(|project| project.get("trust_level"))
                        .any(&wanted)
                });
            if answered {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(super) fn brings(place: &Place) -> Brings {
        let mut names = BTreeSet::new();
        let mut unread = BTreeSet::new();
        let (mut settings, mut hooks, mut rules) = (false, false, false);
        for directory in place.directories() {
            // A linked worktree runs the primary checkout's hooks, not its own.
            let hooked = in_primary(place, directory)
                .unwrap_or_else(|| directory.to_path_buf())
                .join(".codex");
            hooks |= noted(&mut unread, is_file(&hooked.join("hooks.json")));
            hooks |= noted(&mut unread, table(&hooked.join("config.toml"))).contains_key("hooks");
            let directory = directory.join(".codex");
            rules |= noted(&mut unread, has_entries(&directory.join("rules")));
            for (key, value) in &noted(&mut unread, table(&directory.join("config.toml"))) {
                match key.as_str() {
                    "mcp_servers" => names.extend(
                        value
                            .as_table()
                            .into_iter()
                            .flatten()
                            .map(|(k, _)| k.clone()),
                    ),
                    "hooks" => {}
                    _ => settings = true,
                }
            }
        }
        let found = [
            settings.then(|| "Codex settings".into()),
            servers(&names),
            hooks.then(|| "hooks".into()),
            rules.then(|| "command rules".into()),
        ];
        Brings {
            found: found.into_iter().flatten().collect(),
            unread,
        }
    }
}

mod muse {
    use super::*;

    const SETTINGS: &str = "Muse settings";
    const RULES: &str = "rules";

    fn record(recipe: &LaunchRecipe) -> Option<PathBuf> {
        let home = directory_from(recipe, "XDG_CONFIG_HOME")
            .or_else(|| Some(directory_from(recipe, "HOME")?.join(".config")))?;
        Some(home.join("muse/trust.json"))
    }

    fn names(recipe: &LaunchRecipe, place: &Place) -> BTreeSet<String> {
        place.spellings(
            &recipe.working_directory,
            &[&place.directory, &place.checkout],
        )
    }

    pub(super) fn recorded(recipe: &LaunchRecipe, place: &Place) -> Result<bool, Unread> {
        let Some(record) = record(recipe) else {
            return Ok(true);
        };
        let record = look_json(&record, MAX_FILE_BYTES)?;
        Ok(names(recipe, place)
            .iter()
            .any(|key| record["projects"][key]["decision"].is_string()))
    }

    /// What may forbid something and is left out with the project, in a few
    /// words.
    pub(super) fn limits(brings: &Brings) -> Vec<String> {
        [SETTINGS, RULES]
            .into_iter()
            .filter(|name| brings.found.iter().any(|found| found == name))
            .map(|name| name.replace("Muse ", ""))
            .collect()
    }

    /// Whether the person trusted the project in Muse. `None` where it can't
    /// be told.
    pub(super) fn trusted(recipe: &LaunchRecipe, place: &Place) -> Option<bool> {
        let record = look_json(&record(recipe)?, MAX_FILE_BYTES).ok()?;
        let mut trusted = false;
        for key in names(recipe, place) {
            match record["projects"][&key]["decision"].as_str() {
                Some("trusted") => trusted = true,
                Some("untrusted") | None => {}
                Some(_) => return None,
            }
        }
        Some(trusted)
    }

    pub(super) fn brings(recipe: &LaunchRecipe, place: &Place) -> Brings {
        let mut unread = BTreeSet::new();
        let (mut skills, mut rules, mut hooks, mut settings) = (false, false, false, false);
        for directory in place.limiting() {
            if super::off::is_home_around(recipe, place, directory) {
                continue;
            }
            for name in [".agents", ".muse"] {
                let directory = directory.join(name);
                for kind in ["skills", "commands", "prompts"] {
                    skills |= noted(&mut unread, has_entries(&directory.join(kind)));
                }
                rules |= noted(&mut unread, has_entries(&directory.join("rules")));
                hooks |= noted(&mut unread, is_file(&directory.join("hooks.json")));
            }
            settings |= noted(&mut unread, is_file(&directory.join(".muse/config.toml")));
        }
        let found = [
            settings.then_some(SETTINGS),
            skills.then_some("skills"),
            rules.then_some(RULES),
            hooks.then_some("hooks"),
        ];
        Brings {
            found: found.into_iter().flatten().map(str::to_owned).collect(),
            unread,
        }
    }
}

mod vibe {
    use super::*;

    const SETTINGS: &str = "Mistral Vibe settings";

    fn record(recipe: &LaunchRecipe) -> Option<PathBuf> {
        let home = directory_from(recipe, cagents::agent::vibe::HOME_VARIABLE)
            .or_else(|| Some(directory_from(recipe, "HOME")?.join(".vibe")))?;
        Some(home.join("trusted_folders.toml"))
    }

    /// Whether Mistral Vibe trusts the project, as it was told for the folder
    /// the chat works in or for the closest one around it. It trusts none it
    /// wasn't told of. `None` where its record can't be read.
    pub(super) fn trusted(recipe: &LaunchRecipe) -> Option<bool> {
        let record = codex::table(&record(recipe)?).ok()?;
        let directory = fs::canonicalize(&recipe.working_directory)
            .unwrap_or_else(|_| recipe.working_directory.clone());
        let lists = |answer: &str, folder: &Path| {
            record
                .get(answer)
                .and_then(toml::Value::as_array)
                .is_some_and(|folders| {
                    folders
                        .iter()
                        .any(|listed| listed.as_str().map(Path::new) == Some(folder))
                })
        };
        Some(
            directory
                .ancestors()
                .find_map(|folder| {
                    lists("trusted", folder)
                        .then_some(true)
                        .or_else(|| lists("untrusted", folder).then_some(false))
                })
                .unwrap_or(false),
        )
    }

    /// What Mistral Vibe reads from a project it trusts: its settings and
    /// instructions around the folder it works in too, the rest only there.
    pub(super) fn brings(recipe: &LaunchRecipe, place: &Place) -> Brings {
        const FOLDERS: [(&str, &str); 6] = [
            (".vibe/skills", "skills"),
            (".agents/skills", "skills"),
            (".vibe/agents", "agents"),
            (".vibe/tools", "tools"),
            (".vibe/plugins", "plugins"),
            (".vibe/prompts", "prompts"),
        ];
        const FILES: [(&str, &str); 2] = [
            (".vibe/hooks.toml", "hooks"),
            (".vibe/skills.toml", "skills"),
        ];
        const FILES_AROUND: [(&str, &str); 2] = [
            (".vibe/config.toml", SETTINGS),
            ("AGENTS.md", "instructions"),
        ];
        let mut unread = BTreeSet::new();
        let mut present = BTreeSet::new();
        for directory in place.limiting() {
            if super::off::is_home_around(recipe, place, directory) {
                continue;
            }
            let here = directory == place.directory;
            for (path, name) in FOLDERS.iter().filter(|_| here) {
                if noted(&mut unread, has_entries(&directory.join(path))) {
                    present.insert(*name);
                }
            }
            for (path, name) in FILES.iter().filter(|_| here).chain(&FILES_AROUND) {
                if noted(&mut unread, is_file(&directory.join(path))) {
                    present.insert(*name);
                }
            }
        }
        // The ones that run something come first.
        let found = [
            SETTINGS,
            "hooks",
            "tools",
            "plugins",
            "agents",
            "skills",
            "prompts",
            "instructions",
        ];
        Brings {
            found: found
                .into_iter()
                .filter(|name| present.contains(name))
                .map(str::to_owned)
                .collect(),
            unread,
        }
    }
}

#[cfg(test)]
mod tests;

cagents::test_binary_setup!();
