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
//! too. What the person already answered there is left to stand. Antigravity
//! and Oh My Pi hold nothing back in a chat.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

use serde_json::{Map, Value, json};

use crate::{
    agent::Provider, chat::fresh, model::LaunchRecipe, model::ProjectKind, settings::AppSettings,
    workspace_model::ModelProject,
};

/// The largest project file read. A larger one is left to the provider.
const MAX_FILE_BYTES: u64 = 1024 * 1024;

/// The most a launch carries of a project's configuration on its command
/// line. Linux refuses a start with one argument of 128 KiB.
const MAX_HANDED_BYTES: usize = 96 * 1024;

/// How many names a list of what a project brings spells out.
const NAMES_SHOWN: usize = 4;

/// Where a chat works in a project the person added.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    /// The project, as cagents records it. The person's answer is kept by it.
    pub project: PathBuf,
    /// The directory the chat starts in.
    directory: PathBuf,
    /// The checkout around it, or the folder itself outside Git.
    checkout: PathBuf,
    /// The repository's primary working tree, which every checkout of it
    /// shares, or the folder itself outside Git.
    root: PathBuf,
}

impl Place {
    /// The project `directory` is in, if the person added it.
    ///
    /// A checkout belongs to the Git project whose common directory it
    /// shares, or to a folder project that is the repository's primary
    /// working tree. A primary working tree counts only when its `.git` is
    /// the repository's own directory, not a file or link that borrows
    /// another's. Outside any checkout, only the folder itself counts. A
    /// repository nested in a project is not part of it, and `home` never
    /// counts, because every program writes there. A linked worktree counts
    /// only when the repository names it back.
    pub fn of(directory: &Path, projects: &[ModelProject], home: Option<&Path>) -> Option<Self> {
        let directory = fs::canonicalize(directory).ok()?;
        let added = |kind: ProjectKind, path: &Path| {
            projects
                .iter()
                .find(|project| project.kind == kind && project.repository == path)
                .map(|project| project.repository.clone())
        };
        let checkout = directory.ancestors().find_map(|ancestor| {
            crate::project_location::git_directories(ancestor).map(|git| (ancestor, git))
        });
        let place = match checkout {
            Some((checkout, git)) => {
                let root = if git.private == git.common {
                    let marker = checkout.join(".git");
                    let own = fs::symlink_metadata(&marker).is_ok_and(|metadata| metadata.is_dir());
                    if !own || marker != git.common {
                        return None;
                    }
                    checkout.to_path_buf()
                } else {
                    let linked = crate::workspace_model::canonical_checkout(&git.common, checkout);
                    if !matches!(linked, Ok(Some(_))) {
                        return None;
                    }
                    primary_root(&git.common)
                };
                Self {
                    project: added(ProjectKind::Git, &git.common)
                        .or_else(|| added(ProjectKind::Folder, &root))?,
                    checkout: checkout.to_path_buf(),
                    root,
                    directory,
                }
            }
            None => Self {
                project: added(ProjectKind::Folder, &directory)?,
                checkout: directory.clone(),
                root: directory.clone(),
                directory,
            },
        };
        let home = home.and_then(|home| fs::canonicalize(home).ok());
        (home.as_ref() != Some(&place.root) && home.as_ref() != Some(&place.checkout))
            .then_some(place)
    }

    /// Where `directory` is, whether or not the person added its project.
    fn unlisted(directory: &Path) -> Option<Self> {
        let directory = fs::canonicalize(directory).ok()?;
        let (checkout, root) = directory
            .ancestors()
            .find_map(|ancestor| {
                let git = crate::project_location::git_directories(ancestor)?;
                let root = if git.private == git.common {
                    ancestor.to_path_buf()
                } else {
                    primary_root(&git.common)
                };
                Some((ancestor.to_path_buf(), root))
            })
            .unwrap_or_else(|| (directory.clone(), directory.clone()));
        Some(Self {
            project: checkout.clone(),
            root,
            checkout,
            directory,
        })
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

/// The directory Codex knows the repository whose Git directory is `common`
/// by: the one whose `.git` is that directory, or names it, as where a bare
/// repository is kept in a hidden folder beside its worktrees. The Git
/// directory itself where there is none.
fn primary_root(common: &Path) -> PathBuf {
    common
        .parent()
        .filter(|parent| {
            crate::project_location::git_directories(parent).is_some_and(|git| git.common == common)
        })
        .unwrap_or(common)
        .to_path_buf()
}

/// What a chat does about the trust of its project.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// The person answered the provider, or it asks nothing in a chat.
    ProvidersOwn,
    Trust,
    /// The person said no.
    Refuse,
    /// Trusting isn't automatic, and the person hasn't answered.
    Ask,
}

/// Decides for a chat of `recipe` in `place`.
pub fn decide(
    provider: Provider,
    recipe: &LaunchRecipe,
    place: &Place,
    settings: &AppSettings,
) -> Decision {
    let answered = match provider {
        Provider::Claude => claude::recorded(recipe, place),
        Provider::Codex => codex::recorded(recipe, place, Path::new(codex::SYSTEM)),
        Provider::Muse => muse::recorded(recipe, place),
        _ => return Decision::ProvidersOwn,
    };
    if answered {
        return Decision::ProvidersOwn;
    }
    match settings.trusts_project(&place.project) {
        Some(true) => Decision::Trust,
        Some(false) => Decision::Refuse,
        None => Decision::Ask,
    }
}

/// What trusting `place` switches on for a chat of `recipe`, each in a few
/// words. Empty when the project brings nothing the provider holds back.
pub fn brings(provider: Provider, recipe: &LaunchRecipe, place: &Place) -> Vec<String> {
    match provider {
        Provider::Claude => claude::Project::read(recipe, place).describe(),
        Provider::Codex => codex::brings(place),
        Provider::Muse => muse::brings(place),
        _ => Vec::new(),
    }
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
    let place = Place::unlisted(directory)?;
    if codex::recorded(recipe, &place, Path::new(codex::SYSTEM)) {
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
    (!codex::answered(recipe, place, &consulted, system)).then(|| CodexTrust {
        projects: json!({
            (place.directory.to_string_lossy()): { "trust_level": "untrusted" }
        }),
        modes: codex::modes(recipe, place, false, system),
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
pub fn codex_starts_in(
    recipe: &LaunchRecipe,
    system: &Path,
) -> BTreeMap<&'static str, &'static str> {
    let Some(place) = Place::unlisted(&recipe.working_directory) else {
        return BTreeMap::new();
    };
    let (sandbox, approval) = match codex::answer(recipe, &place, system) {
        codex::Answer::None => codex::UNKNOWN_FOLDER,
        codex::Answer::Trusted => ("workspace-write", "on-request"),
        codex::Answer::Untrusted => ("workspace-write", "untrusted"),
        codex::Answer::Unclear => return BTreeMap::new(),
    };
    // Whether the project is trusted isn't known here, so what its own
    // configuration chooses is left out too.
    codex::unchosen(recipe, &place, true, system, sandbox, approval)
}

/// The settings in one of Codex's files, none where there is no file. `None`
/// when it can't be read.
pub fn codex_file(path: &Path) -> Option<toml::Table> {
    codex::table(path)
}

/// The project's Codex configuration that would keep a chat trusting it from
/// starting, because Codex can't read it.
pub fn codex_unreadable(place: &Place) -> Option<PathBuf> {
    codex::configurations(place)
        .into_iter()
        .find(|path| codex::table(path).is_none())
}

/// What settles a project's trust for one Codex thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexTrust {
    /// Codex's `projects` configuration.
    pub projects: Value,
    /// The sandbox and approval policy to start the thread with where its
    /// launch names none, by their names in `thread/start`.
    pub modes: BTreeMap<&'static str, &'static str>,
}

/// Settles `place`'s trust for one Codex thread of `recipe`. An untrusted
/// thread is told so too: left unsaid, Codex records a folder it may write to
/// as trusted.
pub fn codex_trust(recipe: &LaunchRecipe, place: &Place, trusted: bool) -> CodexTrust {
    let level = if trusted { "trusted" } else { "untrusted" };
    // Codex decides for each directory whose configuration it reads.
    let projects: Map<String, Value> = codex::decided(place)
        .into_iter()
        .map(|directory| {
            let directory = directory.to_string_lossy().into_owned();
            (directory, json!({ "trust_level": level }))
        })
        .collect();
    CodexTrust {
        projects: Value::Object(projects),
        modes: codex::modes(recipe, place, trusted, Path::new(codex::SYSTEM)),
    }
}

/// Whether `text` seems to hold a password or key. Options are read by other
/// programs on the computer, so none that does goes there.
fn holds_secret(text: &str) -> bool {
    crate::chat::redact_credentials(text).is_some()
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

fn read_json(path: &Path) -> Option<Value> {
    serde_json::from_str(&read(path)?).ok()
}

fn has_entries(directory: &Path) -> bool {
    fs::read_dir(directory).is_ok_and(|mut entries| entries.next().is_some())
}

/// The directory a launch gives in `variable`, as an absolute path.
fn directory_from(recipe: &LaunchRecipe, variable: &str) -> Option<PathBuf> {
    recipe
        .environment
        .get(variable)
        .filter(|value| !value.is_empty() && !recipe.unset_environment.contains(variable))
        .map(|value| recipe.working_directory.join(value))
}

/// "MCP server docs", "MCP servers docs and wiki", "MCP servers a, b, c, d
/// and 2 more".
fn servers(names: &BTreeSet<String>) -> Option<String> {
    let shown: Vec<_> = names.iter().take(NAMES_SHOWN).map(String::as_str).collect();
    let more = names.len() - shown.len();
    let listed = match (shown.as_slice(), more) {
        ([], _) => return None,
        ([only], 0) => return Some(format!("MCP server {only}")),
        ([first @ .., last], 0) => format!("{} and {last}", first.join(", ")),
        (shown, more) => format!("{} and {more} more", shown.join(", ")),
    };
    Some(format!("MCP servers {listed}"))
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

    pub(super) fn recorded(recipe: &LaunchRecipe, place: &Place) -> bool {
        let Ok(projects) = records(recipe) else {
            // It may hold an answer, or turn one of the servers off.
            return true;
        };
        place
            .directory
            .ancestors()
            .chain([place.root.as_path()])
            .any(|directory| {
                directory.to_str().is_some_and(|key| {
                    projects.get(key).is_some_and(|project| {
                        project["hasTrustDialogAccepted"].as_bool() == Some(true)
                    })
                })
            })
    }

    /// What Claude Code recorded of each project, none where it has no
    /// record. An error when there is one that can't be read.
    fn records(recipe: &LaunchRecipe) -> Result<Map<String, Value>, Unreadable> {
        let Some(home) =
            directory_from(recipe, "CLAUDE_CONFIG_DIR").or_else(|| directory_from(recipe, "HOME"))
        else {
            return Ok(Map::new());
        };
        let mut record = own_file(&home.join(".claude.json"), MAX_RECORD_BYTES)?;
        Ok(match record.get_mut("projects") {
            Some(Value::Object(projects)) => std::mem::take(projects),
            _ => Map::new(),
        })
    }

    struct Unreadable;

    /// One of the person's own files, null where there is none.
    fn own_file(path: &Path, limit: u64) -> Result<Value, Unreadable> {
        match read_up_to(path, limit) {
            Some(text) => serde_json::from_str(&text).map_err(|_| Unreadable),
            None if fs::symlink_metadata(path).is_err() => Ok(Value::Null),
            None => Err(Unreadable),
        }
    }

    impl Project {
        pub(super) fn read(recipe: &LaunchRecipe, place: &Place) -> Self {
            let Some(options) = Options::of(&recipe.arguments) else {
                return Self::default();
            };
            let mut project = Self::default();
            let mut settings = Vec::new();
            for (source, name) in [
                ("project", "settings.json"),
                ("local", "settings.local.json"),
            ] {
                if options.sources.contains(source)
                    && let Some(read) = read_json(&place.directory.join(".claude").join(name))
                {
                    settings.push(read);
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
                        || holds_secret(rule)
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
            // Unread, the person's own settings may turn any of them off.
            if options.takes_project_servers
                && let Ok(turned_off) = turned_off(recipe, place)
            {
                let mut off: BTreeSet<String> = settings
                    .iter()
                    .flat_map(|settings| strings(&settings["disabledMcpjsonServers"]))
                    .map(str::to_owned)
                    .collect();
                off.extend(turned_off);
                project.read_servers(place, &off, &mut room);
            }
            project
        }

        fn read_servers(&mut self, place: &Place, off: &BTreeSet<String>, room: &mut usize) {
            for directory in place.directories() {
                let path = directory.join(".mcp.json");
                let Some(Value::Object(servers)) =
                    read_json(&path).and_then(|mut file| Some(file.get_mut("mcpServers")?.take()))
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

        pub(super) fn describe(&self) -> Vec<String> {
            [
                counted(self.allow.len(), "permission rule", "permission rules"),
                counted(self.directories.len(), "extra folder", "extra folders"),
                servers(&self.servers),
            ]
            .into_iter()
            .flatten()
            .collect()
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
    fn anchored(rule: &str, directory: &Path) -> String {
        rule.split_once('(')
            .filter(|(tool, path)| {
                PATH_TOOLS.contains(tool) && path.starts_with('/') && !path.starts_with("//")
            })
            .map_or_else(
                || rule.to_owned(),
                |(tool, path)| format!("{tool}(/{}{path}", directory.display()),
            )
    }

    /// The project's MCP servers the person turned off for themselves.
    fn turned_off(recipe: &LaunchRecipe, place: &Place) -> Result<Vec<String>, Unreadable> {
        let own = directory_from(recipe, "CLAUDE_CONFIG_DIR")
            .or_else(|| Some(directory_from(recipe, "HOME")?.join(".claude")))
            .map(|home| own_file(&home.join("settings.json"), MAX_FILE_BYTES))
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

    fn strings(value: &Value) -> impl Iterator<Item = &str> {
        value
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
    }

    /// What a launch's own options leave of a project's configuration.
    struct Options<'a> {
        sources: BTreeSet<&'a str>,
        takes_project_servers: bool,
    }

    impl<'a> Options<'a> {
        /// `None` for a launch that leaves out all of it.
        fn of(arguments: &'a [String]) -> Option<Self> {
            let mut options = Self {
                sources: BTreeSet::from(["project", "local"]),
                takes_project_servers: true,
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
                    _ if matches!(flag, "--bare" | "--safe-mode") => return None,
                    _ if flag == "--strict-mcp-config" => options.takes_project_servers = false,
                    _ => {}
                }
            }
            Some(options)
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

    fn home(recipe: &LaunchRecipe) -> Option<PathBuf> {
        directory_from(recipe, "CODEX_HOME")
            .or_else(|| Some(directory_from(recipe, "HOME")?.join(".codex")))
    }

    /// The sandbox and approval policy Codex uses in a folder it knows
    /// nothing of, where no configuration chooses them. A trust level of
    /// either kind would otherwise let the chat write to the project, and
    /// "untrusted" would ask before nearly every command, while the person
    /// only settled what the project's own configuration may do.
    pub(super) fn modes(
        recipe: &LaunchRecipe,
        place: &Place,
        trusted: bool,
        system: &Path,
    ) -> BTreeMap<&'static str, &'static str> {
        let (sandbox, approval) = UNKNOWN_FOLDER;
        unchosen(recipe, place, trusted, system, sandbox, approval)
    }

    /// `sandbox` and `approval`, each where no configuration chooses another
    /// and policy allows it.
    pub(super) fn unchosen(
        recipe: &LaunchRecipe,
        place: &Place,
        trusted: bool,
        system: &Path,
        sandbox: &'static str,
        approval: &'static str,
    ) -> BTreeMap<&'static str, &'static str> {
        let own = home(recipe)
            .map(|home| home.join("config.toml"))
            .into_iter()
            .chain(computer(system));
        let projects = place
            .directories()
            .into_iter()
            .filter(|_| trusted)
            .map(|directory| directory.join(".codex/config.toml"));
        let requirements = system.join("requirements.toml");
        // A file that can't be read may choose either.
        let Some(mut configurations) = own.map(|path| table(&path)).collect::<Option<Vec<_>>>()
        else {
            return BTreeMap::new();
        };
        for path in projects {
            let Some(mut configuration) = table(&path) else {
                return BTreeMap::new();
            };
            // Codex takes a profile from the person's own files only.
            configuration.remove("profile");
            configurations.push(configuration);
        }
        let Some(requirements) = table(&requirements) else {
            return BTreeMap::new();
        };
        let named = |keys: &[&str]| {
            configurations
                .iter()
                .any(|configuration| keys.iter().any(|key| configuration.contains_key(*key)))
        };
        // Asking for what policy forbids would refuse the chat.
        let allowed = |list: &str, mode: &str| {
            requirements
                .get(list)
                .and_then(toml::Value::as_array)
                .is_none_or(|allowed| allowed.iter().any(|value| value.as_str() == Some(mode)))
        };
        let mut modes = BTreeMap::new();
        if !named(&[
            "sandbox_mode",
            "default_permissions",
            "permissions",
            "profile",
        ]) && !requirements.contains_key("allowed_permission_profiles")
            && allowed("allowed_sandbox_modes", sandbox)
        {
            modes.insert("sandbox", sandbox);
        }
        if !named(&["approval_policy", "profile"]) && allowed("allowed_approval_policies", approval)
        {
            modes.insert("approvalPolicy", approval);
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

    /// The primary checkout's directory for `directory` of a linked worktree.
    fn in_primary(place: &Place, directory: &Path) -> Option<PathBuf> {
        if place.root == place.checkout {
            return None;
        }
        let below = directory.strip_prefix(&place.checkout).ok()?;
        Some(place.root.join(below))
    }

    /// The project's own files Codex configures itself from, the primary
    /// checkout's among them for the hooks it takes from there.
    pub(super) fn configurations(place: &Place) -> Vec<PathBuf> {
        let directories = place.directories();
        let primary = directories
            .iter()
            .filter_map(|directory| in_primary(place, directory));
        directories
            .iter()
            .map(|directory| directory.to_path_buf())
            .chain(primary)
            .map(|directory| directory.join(".codex/config.toml"))
            .collect()
    }

    /// The file's settings, none where there is no file. `None` when it can't
    /// be read.
    pub(super) fn table(path: &Path) -> Option<toml::Table> {
        match read(path) {
            Some(text) => toml::from_str(&text).ok(),
            None => fs::symlink_metadata(path).is_err().then(toml::Table::new),
        }
    }

    pub(super) fn recorded(recipe: &LaunchRecipe, place: &Place, system: &Path) -> bool {
        answered(recipe, place, &decided(place), system)
    }

    /// Whether the person or the computer's administrator said to trust one of
    /// `directories` or not.
    pub(super) fn answered(
        recipe: &LaunchRecipe,
        place: &Place,
        directories: &[&Path],
        system: &Path,
    ) -> bool {
        let Some(home) = home(recipe) else {
            // Nowhere to look for an answer, so there may be one.
            return true;
        };
        let names = place.spellings(&recipe.working_directory, directories);
        [home.join("config.toml")]
            .into_iter()
            .chain(computer(system))
            .any(|path| {
                // One that is there and can't be read may hold an answer.
                table(&path).is_none_or(|configuration| {
                    configuration
                        .get("projects")
                        .and_then(toml::Value::as_table)
                        .is_some_and(|projects| {
                            names
                                .iter()
                                .filter_map(|name| projects.get(name))
                                .any(|project| project.get("trust_level").is_some())
                        })
                })
            })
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
            let Some(configuration) = table(&path) else {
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

    pub(super) fn brings(place: &Place) -> Vec<String> {
        let mut names = BTreeSet::new();
        let (mut settings, mut hooks, mut rules) = (false, false, false);
        for directory in place.directories() {
            // A linked worktree runs the primary checkout's hooks, not its own.
            // A configuration that can't be read may hold some.
            let hooked = in_primary(place, directory)
                .unwrap_or_else(|| directory.to_path_buf())
                .join(".codex");
            hooks |= hooked.join("hooks.json").is_file()
                || table(&hooked.join("config.toml"))
                    .is_none_or(|configuration| configuration.contains_key("hooks"));
            let directory = directory.join(".codex");
            rules |= has_entries(&directory.join("rules"));
            let configuration = table(&directory.join("config.toml"));
            settings |= configuration.is_none();
            for (key, value) in &configuration.unwrap_or_default() {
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
        [
            settings.then(|| "Codex settings".into()),
            servers(&names),
            hooks.then(|| "hooks".into()),
            rules.then(|| "command rules".into()),
        ]
        .into_iter()
        .flatten()
        .collect()
    }
}

mod muse {
    use super::*;

    pub(super) fn recorded(recipe: &LaunchRecipe, place: &Place) -> bool {
        let Some(home) = directory_from(recipe, "XDG_CONFIG_HOME")
            .or_else(|| Some(directory_from(recipe, "HOME")?.join(".config")))
        else {
            return true;
        };
        let path = home.join("muse/trust.json");
        let Some(record) = read_json(&path) else {
            // One that is there and can't be read may hold an answer.
            return fs::symlink_metadata(&path).is_ok();
        };
        place
            .spellings(
                &recipe.working_directory,
                &[&place.directory, &place.checkout],
            )
            .iter()
            .any(|key| record["projects"][key]["decision"].is_string())
    }

    pub(super) fn brings(place: &Place) -> Vec<String> {
        let (mut skills, mut rules, mut hooks, mut settings) = (false, false, false, false);
        for directory in place.directories() {
            for name in [".agents", ".muse"] {
                let directory = directory.join(name);
                skills |= ["skills", "commands", "prompts"]
                    .iter()
                    .any(|kind| has_entries(&directory.join(kind)));
                rules |= has_entries(&directory.join("rules"));
                hooks |= directory.join("hooks.json").is_file();
            }
            settings |= directory.join(".muse/config.toml").is_file();
        }
        [
            settings.then_some("Muse settings"),
            skills.then_some("skills"),
            rules.then_some("rules"),
            hooks.then_some("hooks"),
        ]
        .into_iter()
        .flatten()
        .map(str::to_owned)
        .collect()
    }
}

#[cfg(test)]
mod tests;
