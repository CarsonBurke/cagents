//! Keeps a Claude chat on the account the person chose where the project's
//! own settings bring another way to pay.
//!
//! Claude Code prefers a key, a gateway or a cloud provider in a project's
//! settings to the account's sign-in, whoever wrote those settings. A chat
//! therefore starts with every such setting named beside it, as the person
//! has it or empty, which counts before the project's files. The chat says
//! what was left out, and the person can have it used in that project from
//! then on. Nothing waits for that.
//!
//! What the person agreed to is kept by the settings' names, their file and
//! the server they lead to, never with what they are set to.

use std::{
    ffi::OsStr,
    io::{Read as _, Write as _},
    os::unix::ffi::OsStrExt as _,
    time::Duration,
};

use cagents_repository::git_read;
use serde::{Deserialize, Serialize};

use super::{
    off::{merge, settings_of, take_settings},
    *,
};
use crate::{
    account::{
        claude_settings::{
            ADDRESS, CREDENTIALS, HEADERS, MODELS, PLAN_TOKEN, PROFILES, address, is_set,
            needs_a_cloud, parse, payer_names, put, replaces_the_sign_in, sends_a_credential,
            turns_on_a_cloud, value,
        },
        shell_route::is_route,
    },
    process::{CancellationToken, CommandSpec, ProcessExecutor as _, SystemProcessExecutor},
};

/// The settings of a project that only one person has, by Claude Code's
/// convention.
const LOCAL: &str = "settings.local.json";
/// The most of the file of answers that is read.
const MAX_ANSWERS_BYTES: u64 = 1024 * 1024;

type Settings = Map<String, Value>;

struct File {
    path: PathBuf,
    settings: Settings,
    /// Whether the person wrote it, and not the project.
    own: bool,
}

/// The settings files of a project that say who pays.
struct Files {
    /// The folder the chat was given, as it was given.
    directory: PathBuf,
    place: Place,
    /// The closest first, which counts.
    files: Vec<File>,
    unread: Vec<PathBuf>,
}

/// What the settings files of a project have Claude Code pay with.
#[derive(Debug)]
pub struct Found {
    directory: PathBuf,
    /// What the person's answer is kept for: the repository, which all its
    /// checkouts share.
    project: String,
    /// What the project sets, and where, as the chat and the answer name it.
    /// Empty where it sets nothing.
    entry: String,
    brought: BTreeSet<&'static str>,
    /// The names that count as the files have them.
    stand: BTreeSet<&'static str>,
    /// Whether one of these is a key of the person's own.
    own_key: bool,
    /// Whether the project's address comes with a key of the project's, so
    /// that the account's sign-in doesn't go there.
    keyed: bool,
    /// The address that a file of the person's own sets, named like the
    /// project's: someone else may have put the file there with the folder.
    own_address: Option<String>,
    /// The project's names for models, which mean something only there.
    models: Vec<&'static str>,
    unread: Vec<PathBuf>,
}

impl Files {
    /// Reads the settings files that Claude Code goes by for `recipe`. `None`
    /// where it is told to go by none of the project's, or there is no folder.
    fn of(recipe: &LaunchRecipe) -> Option<Self> {
        let sources = claude::Options::of(&recipe.arguments).sources;
        let place = Place::alone(&recipe.working_directory, None)?;
        let own_folder =
            claude::own_settings(recipe).and_then(|path| fs::canonicalize(path.parent()?).ok());
        let mut paths = Vec::new();
        if sources.contains("local") {
            paths.push(place.directory.join(".claude").join(LOCAL));
            if place.root != place.directory {
                paths.push(place.root.join(".claude").join(LOCAL));
            }
        }
        if sources.contains("project") {
            paths.push(place.directory.join(".claude/settings.json"));
        }
        if paths.is_empty() {
            return None;
        }
        let mut unread = Vec::new();
        let mut files = Vec::new();
        for path in paths {
            let in_own_folder = own_folder.is_some()
                && path
                    .parent()
                    .and_then(|folder| fs::canonicalize(folder).ok())
                    == own_folder;
            let local = path.ends_with(LOCAL);
            // That one is the account's own.
            if in_own_folder && !local {
                continue;
            }
            let settings = match look(&path, MAX_FILE_BYTES) {
                Ok(None) => continue,
                Ok(Some(text)) => parse(text.as_bytes()),
                Err(Unread(_)) => None,
            };
            let Some(settings) = settings else {
                unread.push(path);
                continue;
            };
            if payer_names().any(|name| sets(&settings, name)) {
                files.push(File {
                    own: local && (in_own_folder || is_untracked(&path)),
                    path,
                    settings,
                });
            }
        }
        Some(Self {
            directory: recipe.working_directory.clone(),
            place,
            files,
            unread,
        })
    }

    /// What of these pays, where `cloud` says whether the person has a cloud
    /// provider on.
    fn found(&self, cloud: bool) -> Found {
        let Self { place, files, .. } = self;
        let cloud = cloud || files.iter().any(|file| turns_on_a_cloud(&file.settings));
        let setting = |name: &str| files.iter().position(|file| sets(&file.settings, name));
        let mut stand = BTreeSet::new();
        let mut brought = BTreeMap::new();
        let mut own_key = false;
        for name in payer_names() {
            let Some(at) = setting(name) else { continue };
            if files[at].own {
                own_key |= CREDENTIALS.contains(&name) && is_set(&files[at].settings, name);
                stand.insert(name);
            } else if is_set(&files[at].settings, name) && (cloud || !needs_a_cloud(name)) {
                brought.insert(name, at);
            }
        }
        let routed = brought.keys().any(|name| is_route(name));
        // Headers that say nothing of who pays are no more than a setting.
        let sent = brought
            .get(HEADERS)
            .is_some_and(|at| sends_a_credential(&files[*at].settings));
        if !routed && !sent && brought.remove(HEADERS).is_some() {
            stand.insert(HEADERS);
        }
        let models = MODELS.into_iter().filter(|name| {
            routed
                && setting(name)
                    .is_some_and(|at| !files[at].own && is_set(&files[at].settings, name))
        });
        let named = |file: &File, names: &[&str]| {
            let servers: Vec<_> = names
                .iter()
                .filter_map(|name| address(&file.settings, name))
                .map(|address| server(&address))
                .collect();
            let at = if servers.is_empty() { "" } else { " at " };
            format!(
                "{} from {}{at}{}",
                names.join(" and "),
                place.names(&file.path),
                servers.join(" and ")
            )
        };
        let own_address = setting(ADDRESS)
            .map(|at| &files[at])
            .filter(|file| file.own && is_set(&file.settings, ADDRESS))
            .map(|file| named(file, &[ADDRESS]));
        let entry = files.iter().enumerate().filter_map(|(at, file)| {
            let names: Vec<_> = brought
                .iter()
                .filter(|(_, by)| **by == at)
                .map(|(name, _)| *name)
                .collect();
            (!names.is_empty()).then(|| named(file, &names))
        });
        Found {
            directory: self.directory.clone(),
            project: place.payer_project().to_string_lossy().into_owned(),
            entry: entry.collect::<Vec<_>>().join(", and "),
            keyed: brought
                .get(HEADERS)
                .is_some_and(|at| replaces_the_sign_in(&files[*at].settings))
                || CREDENTIALS
                    .into_iter()
                    .chain([PLAN_TOKEN])
                    .any(|name| brought.contains_key(name)),
            brought: brought.into_keys().collect(),
            stand,
            own_key,
            own_address,
            models: models.collect(),
            unread: self.unread.clone(),
        }
    }
}

impl Found {
    /// All that the project of `recipe` may have been paying with, whether or
    /// not the person had a cloud provider on. `None` where that can't be read.
    pub fn in_use(recipe: &LaunchRecipe) -> Option<Vec<Self>> {
        let files = Files::of(recipe).filter(|files| files.unread.is_empty())?;
        Some([false, true].map(|cloud| files.found(cloud)).into())
    }

    pub fn is_nothing(&self) -> bool {
        self.brought.is_empty()
    }

    /// The settings that have Claude Code go with what the project brings
    /// where it is `used`, and otherwise without. What `launch`, those the
    /// chat is started with, sets counts first. Then come the `person`'s own
    /// and the `environment`, as Claude Code has them without a project.
    fn settings(
        &self,
        used: bool,
        launch: &Value,
        person: &Settings,
        environment: &BTreeMap<String, String>,
    ) -> Settings {
        let mut settings = Settings::new();
        let models = self.models.iter().copied().filter(|_| !used);
        let names = payer_names()
            // Whether an empty one leaves the person's own profiles alone
            // isn't known.
            .filter(|name| *name != PROFILES || self.brought.contains(name))
            .filter(|name| !self.stand.contains(name) && !(used && self.brought.contains(name)));
        for name in names.chain(models) {
            let theirs = value(person, name)
                .filter(|value| !value.is_null())
                .cloned();
            let theirs = theirs.or_else(|| environment.get(name).cloned().map(Value::String));
            // Nothing at all, as null, would leave the project's.
            put(&mut settings, name, theirs.unwrap_or_else(|| "".into()));
        }
        let mut settings = Value::Object(settings);
        merge(&mut settings, launch.clone());
        match settings {
            Value::Object(settings) => settings,
            _ => Settings::new(),
        }
    }

    /// Whether the account's own sign-in would go to the project's address in
    /// a chat with `settings` that uses it.
    fn sends_sign_in(&self, settings: &Settings) -> bool {
        let cloud = |name: &&str| is_route(name) && *name != ADDRESS;
        self.brought.contains(ADDRESS)
            && !self.keyed
            && !self.own_key
            && !self.brought.iter().any(cloud)
            && !payer_names()
                .filter(|name| cloud(name) || CREDENTIALS.contains(name))
                .any(|name| is_set(settings, name))
    }
}

impl Place {
    /// What an answer about paying is kept for. A checkout that borrows
    /// another repository's `.git` has answers of its own.
    fn payer_project(&self) -> &Path {
        let confirmed = crate::project_location::git_directories(&self.checkout)
            .is_none_or(|git| standing(&self.checkout, &git) == Standing::Confirmed);
        if confirmed {
            &self.root
        } else {
            &self.checkout
        }
    }

    /// `file` as it is named within the project.
    fn names(&self, file: &Path) -> String {
        let within = [&self.checkout, &self.root]
            .into_iter()
            .find_map(|folder| file.strip_prefix(folder).ok());
        shown(within.unwrap_or(file))
    }
}

/// Whether `settings` say anything of `name`. Claude Code goes on to the next
/// file past a null.
fn sets(settings: &Settings, name: &str) -> bool {
    value(settings, name).is_some_and(|value| !value.is_null())
}

/// The server that `address` names. The rest of it may hold a password.
fn server(address: &str) -> String {
    url::Url::parse(address)
        .ok()
        .filter(url::Url::has_host)
        .map_or_else(
            || "an address cagents can’t read".into(),
            |address| plain(&address.origin().ascii_serialization(), MAX_WORDS),
        )
}

/// Whether the file at `path` lies in a Git repository that doesn't track it,
/// so that the project didn't bring it. One tracked in another spelling is
/// the same file on a disk that doesn't tell them apart.
fn is_untracked(path: &Path) -> bool {
    let (Some(folder), Some(name)) = (path.parent(), path.file_name()) else {
        return false;
    };
    let git = |arguments: &[&OsStr]| {
        let mut command = CommandSpec::new("git")
            .args(git_read::ANYWHERE)
            .args(arguments)
            .cwd(folder)
            .timeout(Duration::from_secs(10));
        for name in git_read::INHERITED_OVERRIDES.into_iter().chain([
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_COMMON_DIR",
        ]) {
            command = command.env_remove(name);
        }
        SystemProcessExecutor
            .execute(&command, &CancellationToken::new())
            .ok()
    };
    // Git takes the folder a command runs in by its exact name, so the path
    // starts at the top.
    let Some(within) = git(&["rev-parse", "--show-prefix"].map(OsStr::new))
        .filter(|output| output.success)
        .map(|output| output.stdout)
    else {
        return false;
    };
    let within = within.strip_suffix(b"\n").unwrap_or(&within);
    let file = [&b":(top,icase,literal)"[..], within, name.as_bytes()].concat();
    // It fails with another code where it can't tell.
    let [list, strict, end] = ["ls-files", "--error-unmatch", "--"].map(OsStr::new);
    git(&[list, strict, end, OsStr::from_bytes(&file)])
        .is_some_and(|output| output.exit_code == Some(1))
}

/// Has the Claude Code chat of `recipe`, which has a sign-in of its own, go
/// without what its project would have it pay with, unless that is in
/// `agreed`. Returns the chat's row about it. `withheld` is the environment
/// with what cagents keeps from the account's own sign-in, which belongs with
/// a gateway the person agreed to.
///
/// The settings may hold keys of the person's, so whoever starts the process
/// must not leave them in its options.
pub fn start(
    arguments: &mut Vec<String>,
    recipe: &LaunchRecipe,
    agreed: &Agreed,
    withheld: impl FnOnce() -> BTreeMap<String, String>,
) -> Option<Item> {
    let files = Files::of(recipe)?;
    let sources = fresh::claude_option(arguments, "--setting-sources").map(str::to_owned);
    let mut rest = arguments.clone();
    let launched = take_settings(&mut rest);
    // Claude Code won't start with settings that it can't read.
    let launch = settings_of(launched.as_deref(), &recipe.working_directory)?;
    let reads_own = sources
        .as_ref()
        .is_none_or(|sources| sources.split(',').any(|source| source.trim() == "user"));
    let person = claude::own_settings(recipe)
        .filter(|_| reads_own)
        .and_then(|path| parse(look(&path, MAX_FILE_BYTES).ok()??.as_bytes()))
        .unwrap_or_default();
    let environment = &recipe.environment;
    let shell = Settings::from_iter([("env".to_owned(), serde_json::json!(environment))]);
    let found = files.found(
        [Some(&shell), Some(&person), launch.as_object()]
            .into_iter()
            .flatten()
            .any(turns_on_a_cloud),
    );
    let mut settings = found.settings(false, &launch, &person, environment);
    let mut row = None;
    if !found.is_nothing() {
        let mut environment = environment.clone();
        if found.brought.contains(ADDRESS) && !found.keyed {
            let withheld = withheld().into_iter();
            for (name, value) in withheld.filter(|(name, _)| CREDENTIALS.contains(&name.as_str())) {
                environment.entry(name).or_insert(value);
            }
        }
        let with = found.settings(true, &launch, &person, &environment);
        let sends_sign_in = found.sends_sign_in(&with);
        let used = agreed.includes(&found, sends_sign_in);
        row = Some(found.row(used, sends_sign_in));
        if used {
            settings = with;
        }
    } else if !found.unread.is_empty() {
        row = Some(found.unread_row());
    } else if let Some(own) = &found.own_address {
        let body = found.also().join(" ");
        row = Some(self::row(
            &format!("This chat uses {own}"),
            body,
            String::new(),
        ));
    }
    if let Some(sources) = sources {
        rest.extend(["--setting-sources".into(), sources]);
    }
    rest.extend(["--settings".into(), Value::Object(settings).to_string()]);
    *arguments = rest;
    row
}

/// The row of a chat about what its project would have it pay with.
const ROW: &str = "cagents-project-payer";

/// The project and what it brings, where `item` offers to use it.
pub fn offered(item: &Item) -> Option<(&str, &str)> {
    match &item.content {
        ItemContent::Delivery { sender, .. } if item.id == ROW => sender.rsplit_once('\n'),
        _ => None,
    }
}

impl Found {
    fn row(&self, used: bool, sends_sign_in: bool) -> Item {
        let entry = &self.entry;
        let mut offer = String::new();
        let mut sentences = Vec::new();
        let summary = if used {
            sentences.push(
                "It decides where this chat’s requests go and who pays for them, not the account you chose. You agreed to that, or this project already ran with it when cagents was updated.".into(),
            );
            format!("This chat uses {entry}")
        } else {
            sentences.push(
                "The project’s settings would have it pay for this chat, which runs on the account you chose instead. The project’s rules, hooks and other settings still apply.".into(),
            );
            if !self.models.is_empty() {
                sentences.push("The models they name aren’t used either.".into());
            }
            if sends_sign_in {
                sentences.push(
                    "cagents doesn’t offer to use it, because that would send your account’s own sign-in to that address.".into(),
                );
            } else {
                sentences.push(
                    "Once you choose to use it, it counts for every later chat and automation in this project, and for this chat from its next start.".into(),
                );
                offer = format!("{}\n{entry}", self.project);
            }
            let verb = if self.brought.len() == 1 {
                "isn’t"
            } else {
                "aren’t"
            };
            format!("{entry} {verb} used")
        };
        sentences.extend(self.also());
        row(&summary, sentences.join(" "), offer)
    }

    fn unread_row(&self) -> Item {
        row(
            "Part of the project’s settings couldn’t be read",
            self.also().join(" "),
            String::new(),
        )
    }

    /// What a row says beside what the project brings.
    fn also(&self) -> Vec<String> {
        let files: Vec<_> = self.unread.iter().map(|path| shown(path)).collect();
        let unread = (!files.is_empty()).then(|| {
            format!(
                "cagents couldn’t read {}. A key or gateway set there isn’t used.",
                enumerated(&files)
            )
        });
        let own = self.own_address.as_ref().map(|own| {
            format!("This chat’s requests go by {own}. That file counts as your own, not as the project’s.")
        });
        unread.into_iter().chain(own).collect()
    }
}

fn row(summary: &str, body: String, offer: String) -> Item {
    let mut item = Item {
        id: ROW.into(),
        ..notice(summary, body)
    };
    if let ItemContent::Delivery { sender, .. } = &mut item.content {
        *sender = offer;
    }
    item
}

/// What the person agreed to have projects pay with.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Agreed {
    /// Each project's entries, and whether the account's own sign-in may go
    /// along with one. It may only where it did before cagents asked.
    #[serde(default)]
    projects: BTreeMap<String, BTreeMap<String, bool>>,
    /// Whether what projects paid with before cagents asked is among them.
    /// Until that is known, any project may have, and goes on.
    #[serde(default)]
    settled: bool,
    /// The projects' folders that couldn't be read then. What they bring goes
    /// on until they are.
    #[serde(default)]
    unread: BTreeSet<PathBuf>,
}

impl Agreed {
    /// Nothing, and nothing was in use before either.
    fn never() -> Self {
        Self {
            settled: true,
            ..Self::default()
        }
    }

    fn includes(&self, found: &Found, sends_sign_in: bool) -> bool {
        let agreed = self.projects.get(&found.project);
        let checkout = crate::workspace_model::primary_checkout(&found.directory);
        !self.settled
            || self.unread.contains(checkout)
            || self.unread.contains(Path::new(&found.project))
            || agreed
                .and_then(|agreed| agreed.get(&found.entry))
                .is_some_and(|with_sign_in| *with_sign_in || !sends_sign_in)
    }

    fn add(&mut self, project: String, entry: String, with_sign_in: bool) {
        let agreed = self.projects.entry(project).or_default();
        *agreed.entry(entry).or_default() |= with_sign_in;
    }
}

/// The file of answers of one installation, which its windows and its daemon
/// share.
#[derive(Debug, Clone)]
pub struct Store {
    directory: PathBuf,
}

impl Store {
    pub fn installation() -> Option<Self> {
        crate::instance::project_dirs().map(|dirs| Self::at(dirs.config_dir().to_owned()))
    }

    pub fn at(directory: PathBuf) -> Self {
        Self { directory }
    }

    fn path(&self) -> PathBuf {
        self.directory.join("project-payers.json")
    }

    /// The person has `entry` used in `project`, as [`offered`]. A damaged
    /// file is set aside.
    pub fn agree(&self, project: &str, entry: &str) -> io::Result<()> {
        let _lock = self.lock()?;
        let mut agreed = match self.read() {
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof
                ) =>
            {
                fs::rename(
                    self.path(),
                    self.directory.join("project-payers.damaged.json"),
                )?;
                Agreed::never()
            }
            read => read?,
        };
        agreed.add(project.to_owned(), entry.to_owned(), false);
        self.write(&agreed)
    }

    /// What the person agreed to.
    pub fn load(&self) -> Agreed {
        self.read().unwrap_or_else(|error| {
            tracing::warn!(%error, "what projects may pay with can’t be read");
            // That was settled once, so nothing more is used.
            Agreed::never()
        })
    }

    /// Keeps what projects paid with before cagents asked, so that it goes on
    /// unasked. `look` reads the folders it is given, or else those of every
    /// project, and has `None` for one it can't read. That one is read again
    /// the next time. Chats start meanwhile: nothing is locked while it looks.
    pub fn settle(
        &self,
        look: impl FnOnce(
            Option<BTreeSet<PathBuf>>,
        ) -> Result<BTreeMap<PathBuf, Option<Vec<Found>>>, String>,
    ) -> io::Result<()> {
        let before = self.read()?;
        if before.settled && before.unread.is_empty() {
            return Ok(());
        }
        let looked = look(before.settled.then_some(before.unread)).map_err(io::Error::other)?;
        let _lock = self.lock()?;
        // The person may have agreed to something meanwhile.
        let mut agreed = self.read()?;
        agreed.settled = true;
        agreed.unread.clear();
        for (folder, found) in looked {
            let Some(found) = found else {
                agreed.unread.insert(folder);
                continue;
            };
            for found in found.into_iter().filter(|found| !found.is_nothing()) {
                agreed.add(found.project, found.entry, true);
            }
        }
        self.write(&agreed)
    }

    fn lock(&self) -> io::Result<crate::instance::OwnedLock> {
        crate::secure_file::prepare_private_directory(&self.directory)?;
        crate::instance::owned_lock(&self.directory.join("project-payers.lock"), libc::LOCK_EX)
    }

    /// The file as it is, and nothing agreed or settled where there is none.
    fn read(&self) -> io::Result<Agreed> {
        let file = match crate::secure_file::open_existing_private_file(&self.path()) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Agreed::default());
            }
            Err(error) => return Err(error),
        };
        let mut text = Vec::new();
        file.take(MAX_ANSWERS_BYTES).read_to_end(&mut text)?;
        serde_json::from_slice(&text).map_err(io::Error::from)
    }

    fn write(&self, agreed: &Agreed) -> io::Result<()> {
        // Its mode is the owner's alone.
        let mut temporary = tempfile::NamedTempFile::new_in(&self.directory)?;
        serde_json::to_writer_pretty(&mut temporary, agreed)?;
        temporary.write_all(b"\n")?;
        temporary.as_file().sync_all()?;
        temporary.persist(self.path())?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
