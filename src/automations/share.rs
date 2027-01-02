//! Automations as a file people give each other.
//!
//! The file says what an automation does and nothing of where it came from:
//! no account, ID, history or path of this computer. Its types are its own
//! rather than the saved ones, so that a change to what is stored can neither
//! change the format nor put something new in a file.
//!
//! Whoever wrote a file may mean harm. [`read`] takes only what this version
//! knows and could save, and nothing it returns is on: what a file would run
//! is for the person to read first.

use std::path::Path;

use serde::{Deserialize, Serialize};
use url::Url;
use uuid::Uuid;

use super::{BotOptions, CommandChoice, Definition, PromptScope, SessionMode, When, schedule};
use crate::{
    agent::Provider,
    agent_execution::{Spec, Surface, Target},
    chat::{ImageReference, attachment_assets},
    hidden_text::{is_hidden, shown_line},
};

/// The most a file may hold, which bounds what reading one takes: two of the
/// largest images there are, or many of an ordinary size.
pub const MAX_FILE_BYTES: usize = 96 * 1024 * 1024;
pub const MAX_AUTOMATIONS: usize = 100;

const FORMAT: &str = "cagents-automations";
/// Raise it when what is already in a file changes its meaning. A new field or
/// kind needn't: a version that doesn't know it refuses the file and says to
/// update.
const VERSION: u32 = 1;
/// For what is only matched or read, such as a project's name.
const MAX_LINE_BYTES: usize = 512;
/// A refusal quotes the file, which may hold anything.
const MAX_REFUSAL_CHARS: usize = 300;

/// Said once to whoever exports: all of it that may be private.
pub const HOLDS_AS_WRITTEN: &str = "The file names their projects and Git remotes, with the path of one on \
     a server of your own, and has their instructions, with the images in them, and commands as written. Read it before \
     you share it.";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    format: String,
    version: u32,
    automations: Vec<Shared>,
}

/// One automation in a file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Shared {
    pub name: String,
    /// Where it works; none for one that works without a project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<Project>,
    /// What starts it, the first being its primary trigger.
    triggers: Vec<Trigger>,
    pub instructions: String,
    /// The images its instructions name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<Image>,
    /// The saved command its instructions were taken from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<Command>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    precheck: Option<Precheck>,
    #[serde(with = "provider_name")]
    provider: Provider,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    permission_mode: Option<String>,
    /// Whether its agent works in a terminal rather than a chat.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    terminal: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reuse_chat: Option<Reuse>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Project {
    pub name: String,
    /// Which repository it is, as [`remote_identity`] says it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<String>,
}

/// An image in instructions, whole: what a file names elsewhere would be read
/// on the computer that imports it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Image {
    /// The instructions call it `[Image N]`.
    pub number: u64,
    pub name: String,
    #[serde(with = "base64_data")]
    pub data: std::sync::Arc<[u8]>,
}

impl std::fmt::Debug for Image {
    fn fmt(&self, to: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            to,
            "Image {} {:?}, {} bytes",
            self.number,
            self.name,
            self.data.len()
        )
    }
}

impl Image {
    fn check(&self) -> Result<(), String> {
        let number = self.number;
        if number == 0 || self.name.len() > 256 || self.name.chars().any(char::is_control) {
            return Err("an image in its instructions has no proper number or name".into());
        }
        if self.data.len() as u64 > attachment_assets::MAX_IMAGE_BYTES {
            return Err(format!(
                "Image {number} in its instructions is larger than {} MiB",
                attachment_assets::MAX_IMAGE_BYTES / 1024 / 1024
            ));
        }
        attachment_assets::image_extension(&self.data)
            .map(drop)
            .ok_or_else(|| {
                format!("Image {number} in its instructions isn't a PNG, JPEG, GIF or WebP image")
            })
    }
}

mod base64_data {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use serde::{Deserialize as _, Deserializer, Serializer};
    use std::sync::Arc;

    pub(super) fn serialize<S: Serializer>(value: &Arc<[u8]>, to: S) -> Result<S::Ok, S::Error> {
        to.serialize_str(&STANDARD.encode(value))
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(from: D) -> Result<Arc<[u8]>, D::Error> {
        let encoded = std::borrow::Cow::<str>::deserialize(from)?;
        STANDARD
            .decode(encoded.as_bytes())
            .map(Into::into)
            .map_err(|_| serde::de::Error::custom("an image's data isn't Base64"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Command {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    question: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Precheck {
    command: String,
    timeout_seconds: u32,
}

/// Goes on in the same chat, until it was idle for this long if at all.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Reuse {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    idle_minutes: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum Trigger {
    Schedule {
        pattern: Pattern,
        timezone: String,
    },
    PermissionPrompt {
        scope: Scope,
    },
    PullRequestMerged {
        scope: Scope,
    },
    StewardQueue {
        scope: Scope,
        at_once: u32,
    },
    External {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },
    ShellCommand {
        command: String,
        interval_seconds: u32,
        timeout_seconds: u32,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Scope {
    /// Its own project.
    Project,
    Everywhere,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum Pattern {
    Hourly { minute: u8 },
    Daily { hour: u8, minute: u8 },
    Weekdays { hour: u8, minute: u8 },
    Weekly { weekday: u8, hour: u8, minute: u8 },
    Cron { expression: String },
}

mod provider_name {
    use super::Provider;
    use serde::{Deserialize as _, Deserializer, Serializer};

    pub(super) fn serialize<S: Serializer>(value: &Provider, to: S) -> Result<S::Ok, S::Error> {
        to.serialize_str(value.executable())
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(from: D) -> Result<Provider, D::Error> {
        let name = String::deserialize(from)?;
        Provider::ALL
            .into_iter()
            .find(|provider| provider.executable() == name)
            .ok_or_else(|| serde::de::Error::custom(format!("unknown provider `{name}`")))
    }
}

/// The file that holds `automations`, refused where [`read`] would refuse it.
pub fn write(automations: Vec<Shared>) -> Result<String, String> {
    let file = File {
        format: FORMAT.into(),
        version: VERSION,
        automations,
    };
    let json = serde_json::to_string_pretty(&file).map_err(|error| error.to_string())?;
    // Characters that draw nothing occur only inside strings, where their
    // escapes mean the same and let a reader see them.
    let mut text = String::with_capacity(json.len() + 1);
    for character in json.chars() {
        if is_hidden(character) {
            for unit in character.encode_utf16(&mut [0; 2]) {
                text.push_str(&format!("\\u{unit:04x}"));
            }
        } else {
            text.push(character);
        }
    }
    text.push('\n');
    read(text.as_bytes())?;
    Ok(text)
}

/// The automations in the file `bytes`, each of which could be saved as it is
/// once it has a folder. A refusal can be shown on one line whatever the file
/// holds.
pub fn read(bytes: &[u8]) -> Result<Vec<Shared>, String> {
    read_file(bytes).map_err(|refusal| {
        let start: String = refusal.chars().take(MAX_REFUSAL_CHARS).collect();
        let cut = if start.len() < refusal.len() {
            "…"
        } else {
            ""
        };
        format!("{}{cut}", shown_line(&start))
    })
}

fn read_file(bytes: &[u8]) -> Result<Vec<Shared>, String> {
    /// Read before the rest, which another version may write otherwise.
    #[derive(Deserialize)]
    struct Header {
        format: String,
        version: u32,
    }
    if bytes.len() > MAX_FILE_BYTES {
        return Err(format!(
            "The file is larger than {} MiB",
            MAX_FILE_BYTES / 1024 / 1024
        ));
    }
    let header = serde_json::from_slice::<Header>(bytes)
        .ok()
        .filter(|header| header.format == FORMAT)
        .ok_or("cagents didn't export this file")?;
    if header.version != VERSION {
        return Err(if header.version > VERSION {
            "A newer cagents wrote this file. Update cagents to import it.".into()
        } else {
            format!("Unknown file version {}", header.version)
        });
    }
    let file: File = serde_json::from_slice(bytes).map_err(|error| {
        let error = error.to_string();
        if error.starts_with("unknown ") {
            format!(
                "The file has something this cagents doesn't know. Update cagents if a newer one wrote it: {error}"
            )
        } else {
            error
        }
    })?;
    if file.automations.is_empty() {
        return Err("The file has nothing to import".into());
    }
    if file.automations.len() > MAX_AUTOMATIONS {
        return Err(format!(
            "A file holds up to {MAX_AUTOMATIONS}, and this one has {}",
            file.automations.len()
        ));
    }
    for (at, shared) in file.automations.iter().enumerate() {
        shared
            .check()
            .map_err(|why| format!("Number {} in the file, “{}”: {why}", at + 1, shared.name))?;
    }
    Ok(file.automations)
}

/// What of some automations can go in a file.
pub struct Gathered {
    pub shared: Vec<Shared>,
    /// The ID of each of those.
    pub ids: Vec<Uuid>,
    /// The name of each that can't, and why.
    pub left_out: Vec<(String, String)>,
}

/// What a file can hold of `automations`, `project` being which open one a
/// repository is, and `image` what an image in instructions holds.
pub fn gather<'a>(
    automations: impl IntoIterator<Item = (Uuid, &'a Definition)>,
    mut project: impl FnMut(&Path) -> Option<Project>,
    mut image: impl FnMut(&ImageReference) -> Result<Vec<u8>, String>,
) -> Gathered {
    // Git is asked once for a project, however many work in it.
    let mut known = std::collections::HashMap::new();
    let mut gathered = Gathered {
        shared: Vec::new(),
        ids: Vec::new(),
        left_out: Vec::new(),
    };
    for (id, definition) in automations {
        let repository = &definition.agent.target.repository;
        let project = (!definition.is_project_agnostic())
            .then(|| {
                known
                    .entry(repository)
                    .or_insert_with(|| project(repository))
                    .clone()
            })
            .flatten();
        let mut one = Shared::new(definition, project);
        let images = definition.images().iter().map(|reference| {
            Ok(Image {
                number: reference.number,
                name: reference.name.clone(),
                data: image(reference)?.into(),
            })
        });
        let with_images = images.collect::<Result<_, String>>().map(|images| {
            one.images = images;
        });
        // Such as one saved before what it asks for was checked.
        match with_images.and_then(|()| one.check()) {
            Ok(()) => {
                gathered.shared.push(one);
                gathered.ids.push(id);
            }
            Err(why) => gathered.left_out.push((one.name, why)),
        }
    }
    gathered
}

/// The identity of each remote of the Git repository at `repository` that has
/// one, the preferred first.
// As `crate::repository` is, which this library's own CLI tests leave out.
#[cfg(any(feature = "ui", feature = "host", not(test)))]
pub fn remotes_of(repository: &Path) -> Vec<String> {
    let mut remotes = crate::repository::RepositoryService::system("git")
        .remotes(repository, &crate::process::CancellationToken::new())
        .unwrap_or_default();
    let preferred = crate::repository::preferred_remote(&remotes).map(str::to_owned);
    remotes.sort_by_key(|remote| Some(&remote.name) != preferred.as_ref());
    remotes
        .iter()
        .filter_map(|remote| remote_identity(remote.fetch_url.as_deref()?))
        .collect()
}

impl Shared {
    pub fn provider(&self) -> Provider {
        self.provider
    }

    /// `definition`, whose project is open as `project`, or for one that isn't
    /// is called by its folder. None is said for one that works without any.
    pub fn new(definition: &Definition, project: Option<Project>) -> Self {
        let spec = &definition.agent;
        Self {
            name: definition.name.clone(),
            project: (!definition.bot.project_agnostic).then(|| {
                project.unwrap_or_else(|| Project {
                    name: crate::workspace_model::primary_checkout(&spec.target.repository)
                        .file_name()
                        .map_or_else(
                            || "Project".into(),
                            |name| name.to_string_lossy().into_owned(),
                        ),
                    remote: None,
                })
            }),
            triggers: definition.all_triggers().map(Trigger::from).collect(),
            instructions: match &definition.command {
                Some(_) => without_folder(&definition.prompt, &spec.target.directory),
                None => definition.prompt.clone(),
            },
            images: Vec::new(),
            command: definition.command.as_ref().map(|command| Command {
                name: command.name.clone(),
                input: command.input.clone(),
                question: command.question.clone(),
            }),
            precheck: definition.precheck.as_ref().map(|precheck| Precheck {
                command: precheck.command.clone(),
                timeout_seconds: precheck.timeout_seconds,
            }),
            provider: spec.provider,
            model: spec.model.clone(),
            effort: spec.reasoning_effort.clone(),
            permission_mode: spec.permission_mode.clone(),
            terminal: spec.surface == Surface::Terminal,
            reuse_chat: (definition.session_mode == SessionMode::Reuse).then_some(Reuse {
                idle_minutes: definition.reuse_minutes,
            }),
        }
    }

    /// The automation to save, off as every new one is, whose agent works in
    /// `target`. One without a project has no use for it: the daemon makes
    /// that a folder. Its instructions are the file's own; see
    /// [`Self::follows`]. Its images are left to [`Self::with_images`].
    pub fn definition(&self, target: Target) -> Definition {
        let project_agnostic = self.project.is_none();
        let mut triggers = self.triggers.iter().map(When::from);
        Definition {
            name: self.name.clone(),
            prompt: self.instructions.clone(),
            agent: Spec {
                provider: self.provider,
                account: None,
                target: if project_agnostic {
                    no_folder()
                } else {
                    target
                },
                surface: if self.terminal {
                    Surface::Terminal
                } else {
                    Surface::Chat
                },
                model: self.model.clone(),
                permission_mode: self.permission_mode.clone(),
                reasoning_effort: self.effort.clone(),
            },
            when: triggers.next().expect("a file is read with its triggers"),
            session_mode: if self.reuse_chat.is_some() {
                SessionMode::Reuse
            } else {
                SessionMode::Fresh
            },
            reuse_minutes: self
                .reuse_chat
                .as_ref()
                .and_then(|reuse| reuse.idle_minutes),
            account_chosen: false,
            command: None,
            precheck: self.precheck.as_ref().map(|precheck| super::Precheck {
                command: precheck.command.clone(),
                timeout_seconds: precheck.timeout_seconds,
            }),
            visibility: None,
            builtin: None,
            bot: BotOptions {
                pinned: false,
                project_agnostic,
                extra_triggers: triggers.collect(),
                ..Default::default()
            },
        }
    }

    /// Its images as if they were kept, for what only tells them apart: no
    /// image store has any of these.
    pub fn unkept_images(&self) -> Vec<ImageReference> {
        self.images
            .iter()
            .map(|image| ImageReference {
                id: Uuid::from_u128(image.number.into()),
                number: image.number,
                device: Uuid::max(),
                name: image.name.clone(),
                sha256: "0".repeat(64),
                extension: "png".into(),
            })
            .collect()
    }

    /// `definition` with the images of its instructions, which are `kept` in
    /// their order here in an image store, each called what it is called there.
    /// The store keeps one picture once, however often the file has it.
    pub fn with_images(&self, mut definition: Definition, kept: Vec<ImageReference>) -> Definition {
        if kept.is_empty() || definition.command.is_some() {
            return definition;
        }
        let mut text = String::with_capacity(definition.prompt.len());
        let mut rest = definition.prompt.as_str();
        // In one pass: a new number may be the old one of another.
        while let Some((at, of, end)) = self
            .images
            .iter()
            .zip(&kept)
            .filter_map(|(image, kept)| {
                let label = format!("[Image {}]", image.number);
                rest.find(&label).map(|at| (at, kept, at + label.len()))
            })
            .min_by_key(|(at, ..)| *at)
        {
            text.push_str(&rest[..at]);
            text.push_str(&of.token());
            rest = &rest[end..];
        }
        text.push_str(rest);
        definition.prompt = text;
        let mut seen = std::collections::HashSet::new();
        let images = kept.into_iter().filter(|image| seen.insert(image.id));
        definition.bot.images = Some(images.collect());
        definition
    }

    /// The choice of the saved `command` for it to follow, as it did where it
    /// came from. Only one of the same name that says exactly what the file
    /// does: with any other, the person would read one thing and run another.
    pub fn follows(&self, command: &crate::commands::Command) -> Option<CommandChoice> {
        let named = self.command.as_ref()?;
        let says = command.definition.render_unattended(
            Path::new(HERE),
            named.input.as_deref(),
            named.question.as_deref(),
        );
        let asks = command.definition.input_label.is_some();
        (named.name == command.definition.name && says.as_ref() == Ok(&self.instructions)).then(
            || CommandChoice {
                id: command.id,
                name: named.name.clone(),
                revision: Some(command.revision),
                // One that asks nothing leaves these out of what it says, and
                // would use them unseen if it came to ask.
                input: named.input.clone().filter(|_| asks),
                question: named.question.clone().filter(|_| asks),
            },
        )
    }

    /// Whether it could be saved, once it has a folder.
    pub fn check(&self) -> Result<(), String> {
        if self.triggers.is_empty() {
            return Err("nothing starts it".into());
        }
        let line = |what: &str, text: &str| {
            if text.trim().is_empty()
                || text.len() > MAX_LINE_BYTES
                || text.chars().any(char::is_control)
            {
                Err(format!(
                    "{what} must be one line of text, up to {MAX_LINE_BYTES} bytes"
                ))
            } else {
                Ok(())
            }
        };
        if let Some(project) = &self.project {
            line("Its project's name", &project.name)?;
            if let Some(remote) = &project.remote {
                line("Its project's remote", remote)?;
            }
        }
        // Only its shape is looked at: any folder will do.
        let mut definition = self.definition(Target {
            repository: "/project".into(),
            directory: "/project".into(),
            placement: None,
        });
        if let Some(command) = &self.command {
            line("Its saved command's name", &command.name)?;
            definition.command = Some(CommandChoice {
                id: Uuid::nil(),
                name: command.name.clone(),
                revision: None,
                input: command.input.clone(),
                question: command.question.clone(),
            });
        }
        let mut numbers = std::collections::HashSet::new();
        for image in &self.images {
            image.check()?;
            if !numbers.insert(image.number) {
                return Err(format!("it has two images called Image {}", image.number));
            }
        }
        if self.command.is_some() && !self.images.is_empty() {
            return Err("a saved command's instructions have no images".into());
        }
        // How many images there are, and who may have them.
        definition = self.with_images(definition, self.unkept_images());
        definition.validate()?;
        let now = crate::chat::now_ms().unwrap_or_default();
        for schedule in definition.all_triggers().filter_map(When::schedule) {
            schedule::Compiled::new(schedule)?.next_after(now)?;
        }
        Ok(())
    }
}

fn no_folder() -> Target {
    Target {
        repository: Default::default(),
        directory: Default::default(),
        placement: None,
    }
}

/// The folder an agent starts in, as it can name it itself.
const HERE: &str = ".";

/// The `instructions` a saved command gave for `folder`, without its path: a
/// command that names its project ends with where that is.
fn without_folder(instructions: &str, folder: &Path) -> String {
    let named = |path: &str| {
        crate::prompt_data::escaped(&format!("\"project\": {}", serde_json::Value::from(path)))
    };
    match folder.to_str() {
        Some(path) => instructions.replace(&named(path), &named(HERE)),
        None => instructions.to_owned(),
    }
}

impl From<PromptScope> for Scope {
    fn from(scope: PromptScope) -> Self {
        match scope {
            PromptScope::Project => Self::Project,
            PromptScope::Everywhere => Self::Everywhere,
        }
    }
}

impl From<Scope> for PromptScope {
    fn from(scope: Scope) -> Self {
        match scope {
            Scope::Project => Self::Project,
            Scope::Everywhere => Self::Everywhere,
        }
    }
}

impl From<&When> for Trigger {
    fn from(when: &When) -> Self {
        use super::SchedulePattern;
        match when.clone() {
            When::Schedule(schedule) => Self::Schedule {
                pattern: match schedule.pattern {
                    SchedulePattern::Hourly { minute } => Pattern::Hourly { minute },
                    SchedulePattern::Daily { hour, minute } => Pattern::Daily { hour, minute },
                    SchedulePattern::Weekdays { hour, minute } => {
                        Pattern::Weekdays { hour, minute }
                    }
                    SchedulePattern::Weekly {
                        weekday,
                        hour,
                        minute,
                    } => Pattern::Weekly {
                        weekday,
                        hour,
                        minute,
                    },
                    SchedulePattern::Cron { expression } => Pattern::Cron { expression },
                },
                timezone: schedule.timezone,
            },
            When::PermissionPrompt { scope } => Self::PermissionPrompt {
                scope: scope.into(),
            },
            When::PullRequestMerged { scope } => Self::PullRequestMerged {
                scope: scope.into(),
            },
            When::StewardQueue { scope, at_once } => Self::StewardQueue {
                scope: scope.into(),
                at_once,
            },
            When::External { label } => Self::External { label },
            When::ShellCommand {
                command,
                interval_seconds,
                timeout_seconds,
            } => Self::ShellCommand {
                command,
                interval_seconds,
                timeout_seconds,
            },
        }
    }
}

impl From<&Trigger> for When {
    fn from(trigger: &Trigger) -> Self {
        use super::{Schedule, SchedulePattern};
        match trigger.clone() {
            Trigger::Schedule { pattern, timezone } => Self::Schedule(Schedule {
                pattern: match pattern {
                    Pattern::Hourly { minute } => SchedulePattern::Hourly { minute },
                    Pattern::Daily { hour, minute } => SchedulePattern::Daily { hour, minute },
                    Pattern::Weekdays { hour, minute } => {
                        SchedulePattern::Weekdays { hour, minute }
                    }
                    Pattern::Weekly {
                        weekday,
                        hour,
                        minute,
                    } => SchedulePattern::Weekly {
                        weekday,
                        hour,
                        minute,
                    },
                    Pattern::Cron { expression } => SchedulePattern::Cron { expression },
                },
                timezone,
            }),
            Trigger::PermissionPrompt { scope } => Self::PermissionPrompt {
                scope: scope.into(),
            },
            Trigger::PullRequestMerged { scope } => Self::PullRequestMerged {
                scope: scope.into(),
            },
            Trigger::StewardQueue { scope, at_once } => Self::StewardQueue {
                scope: scope.into(),
                at_once,
            },
            Trigger::External { label } => Self::External { label },
            Trigger::ShellCommand {
                command,
                interval_seconds,
                timeout_seconds,
            } => Self::ShellCommand {
                command,
                interval_seconds,
                timeout_seconds,
            },
        }
    }
}

/// Which repository a remote's `address` is, as `host/path`, the same over
/// HTTPS and SSH. It can hold no sign-in or query. On a server of the person's
/// own the path is a folder there: nothing tells it from a Git host's, and
/// without it the project isn't found again. `None` for an address that means
/// something only on this computer or its network, such as a folder, an alias
/// in the SSH configuration or an IP address.
pub fn remote_identity(address: &str) -> Option<String> {
    let url = if address.contains("://") {
        Url::parse(address).ok()?
    } else {
        // As Git reads it, a slash before the first colon makes a folder.
        let (authority, path) = address.split_once(':')?;
        if authority.contains('/') {
            return None;
        }
        Url::parse(&format!(
            "ssh://{authority}/{}",
            path.trim_start_matches('/')
        ))
        .ok()?
    };
    if !matches!(url.scheme(), "https" | "http" | "ssh" | "git") {
        return None;
    }
    let host = url.host_str()?.trim_end_matches('.');
    let public = host.contains('.')
        && !host.ends_with(".local")
        && !host.contains(':')
        && host.parse::<std::net::Ipv4Addr>().is_err();
    let path = url.path().trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let identity = format!("{host}/{path}").to_ascii_lowercase();
    (public && !path.is_empty() && identity.len() <= MAX_LINE_BYTES).then_some(identity)
}

/// An open project that an imported automation may belong to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenProject {
    pub name: String,
    /// The [`remote_identity`] of each of its remotes that has one.
    pub remotes: Vec<String>,
}

impl Project {
    /// Which of the `open` projects this is: the one with its remote, else the
    /// only one of its name. One of that name known to be another repository
    /// isn't it. `None` leaves the choice to the person.
    pub fn find(&self, open: &[OpenProject]) -> Option<usize> {
        let same = self.with_remote(open);
        if !same.is_empty() {
            return self.only(same, open);
        }
        let named = (0..open.len()).filter(|at| {
            open[*at].name == self.name && (self.remote.is_none() || open[*at].remotes.is_empty())
        });
        self.only(named.collect(), open)
    }

    /// [`Self::find`] by its remote alone, where the person said what is to
    /// be done with the rest.
    pub fn find_by_remote(&self, open: &[OpenProject]) -> Option<usize> {
        self.only(self.with_remote(open), open)
    }

    fn with_remote(&self, open: &[OpenProject]) -> Vec<usize> {
        let Some(remote) = &self.remote else {
            return Vec::new();
        };
        (0..open.len())
            .filter(|at| {
                let remotes = &open[*at].remotes;
                remotes.iter().any(|open| open.eq_ignore_ascii_case(remote))
            })
            .collect()
    }

    /// The only one `found`, or the only one of them with this name.
    fn only(&self, mut found: Vec<usize>, open: &[OpenProject]) -> Option<usize> {
        if found.len() > 1 {
            found.retain(|at| open[*at].name == self.name);
        }
        if found.len() == 1 { found.pop() } else { None }
    }
}

#[cfg(test)]
pub(super) mod tests;
