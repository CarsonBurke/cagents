//! A gh or Git command a device window asks the device to run for it.
//!
//! A pull request's review reads and fetches through the same
//! [`RepositoryService`] and [`crate::github::GitHubService`] as a local
//! window's; in a device window their executor describes each command as a
//! [`DeviceCommand`] and the device's daemon runs it in the checkout. The
//! daemon runs only what that review needs, checked by [`DeviceCommand::authorize`]:
//! the gh reads and review mutations the review pane makes, and the Git reads
//! and private pull request ref writes its diff comes from, each in the
//! request's checkout. Anything else is refused, so the channel is no general
//! way to run programs on a device.

use super::*;

/// The programs a device runs for a window, found on the device's own `PATH`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeviceProgram {
    Git,
    Gh,
}

impl DeviceProgram {
    fn of(program: &Path) -> Option<Self> {
        match program.to_str()? {
            "git" => Some(Self::Git),
            "gh" => Some(Self::Gh),
            _ => None,
        }
    }

    pub fn executable(self) -> &'static str {
        match self {
            Self::Git => "git",
            Self::Gh => "gh",
        }
    }
}

/// One command, as text a device can read: a [`CommandSpec`] without the
/// descriptors only this process could hand it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceCommand {
    pub program: DeviceProgram,
    pub arguments: Vec<String>,
    pub current_dir: Option<PathBuf>,
    pub environment: BTreeMap<String, String>,
    pub removed_environment: Vec<String>,
    #[serde(with = "optional_bytes")]
    pub stdin: Option<Vec<u8>>,
    pub timeout_ms: Option<u64>,
    pub stdout_limit: u64,
    pub stderr_limit: u64,
}

/// The environment the services set for gh and Git, each name with the one
/// value they give it.
const ENVIRONMENT: &[(&str, &str)] = &[
    ("GIT_TERMINAL_PROMPT", "0"),
    ("GIT_PAGER", "cat"),
    ("GIT_OPTIONAL_LOCKS", "0"),
    ("GIT_NO_LAZY_FETCH", "1"),
    ("GH_PROMPT_DISABLED", "1"),
    ("GH_PAGER", "cat"),
    ("NO_COLOR", "1"),
    ("GH_SPINNER_DISABLED", "1"),
    ("CAGENTS_GH_NONBLOCKING", "1"),
];

/// What the services take out of the environment gh and Git inherit.
const REMOVED_ENVIRONMENT: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GH_DEBUG",
    "DEBUG",
    "GH_FORCE_TTY",
    "GH_REPO",
    "GH_HOST",
];

/// The configuration the services pass Git with `-c`. Each turns something
/// off; none names a program for Git to run.
const GIT_CONFIGURATION: &[&str] = &["core.fsmonitor=false", "diff.autoRefreshIndex=false"];

impl DeviceCommand {
    /// `spec` as a device can read it, or why it can't be sent.
    pub fn from_spec(spec: &CommandSpec) -> Result<Self, String> {
        if spec.holds_local_resources() {
            return Err(
                "This command needs files open on this computer, so a device can't run it.".into(),
            );
        }
        let program = DeviceProgram::of(&spec.program).ok_or_else(|| {
            format!(
                "A device runs only gh and Git for this window, not {}.",
                spec.program.display()
            )
        })?;
        let text = |value: &OsStr| {
            value.to_str().map(str::to_owned).ok_or_else(|| {
                format!(
                    "{} isn't text a device can be sent.",
                    value.to_string_lossy()
                )
            })
        };
        Ok(Self {
            program,
            arguments: spec
                .arguments
                .iter()
                .map(|argument| text(argument))
                .collect::<Result<_, _>>()?,
            current_dir: spec.current_dir.clone(),
            environment: spec
                .environment
                .iter()
                .map(|(name, value)| Ok((text(name)?, text(value)?)))
                .collect::<Result<_, String>>()?,
            removed_environment: spec
                .removed_environment
                .iter()
                .map(|name| text(name))
                .collect::<Result<_, _>>()?,
            stdin: spec.stdin.clone(),
            timeout_ms: spec
                .timeout
                .map(|timeout| u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX)),
            stdout_limit: spec.stdout_limit as u64,
            stderr_limit: spec.stderr_limit as u64,
        })
    }

    /// Whether running it may change the checkout: a fetch into, or a
    /// deletion of, the private pull request refs. gh changes only GitHub.
    pub fn mutates(&self) -> bool {
        self.program == DeviceProgram::Git
            && git_subcommand(&self.arguments)
                .is_some_and(|(subcommand, _)| matches!(subcommand, "fetch" | "update-ref"))
    }

    /// The command to run in `worktree`, a canonical checkout, if it is one
    /// a review makes there. Every directory it names resolves inside
    /// `worktree`, and is given as resolved, so a link changed afterwards
    /// can't lead it elsewhere.
    pub fn authorize(&self, worktree: &Path) -> Result<CommandSpec, String> {
        for (name, value) in &self.environment {
            if !ENVIRONMENT.contains(&(name.as_str(), value.as_str())) {
                return Err(refused(format!("it sets {name}")));
            }
        }
        if let Some(name) = self
            .removed_environment
            .iter()
            .find(|name| !REMOVED_ENVIRONMENT.contains(&name.as_str()))
        {
            return Err(refused(format!("it unsets {name}")));
        }
        let current_dir = self
            .current_dir
            .as_deref()
            .map(|directory| inside(worktree, directory))
            .transpose()?;
        let arguments = match self.program {
            DeviceProgram::Git => authorize_git(&self.arguments, worktree)?,
            DeviceProgram::Gh => {
                authorize_gh(&self.arguments)?;
                self.arguments.clone()
            }
        };
        let mut spec = CommandSpec::new(self.program.executable()).args(arguments);
        if let Some(directory) = current_dir {
            spec = spec.cwd(directory);
        }
        for (name, value) in &self.environment {
            spec = spec.env(name, value);
        }
        for name in &self.removed_environment {
            spec = spec.env_remove(name);
        }
        if let Some(stdin) = &self.stdin {
            spec = spec.stdin(stdin.clone());
        }
        spec.timeout = self.timeout_ms.map(Duration::from_millis);
        Ok(spec.output_limits(
            usize::try_from(self.stdout_limit).unwrap_or(usize::MAX),
            usize::try_from(self.stderr_limit).unwrap_or(usize::MAX),
        ))
    }
}

fn refused(why: String) -> String {
    format!(
        "The device runs only what a pull request review needs, and refused this command: {why}."
    )
}

/// `directory`, resolved, when it is `worktree` or inside it.
fn inside(worktree: &Path, directory: &Path) -> Result<PathBuf, String> {
    if !directory.is_absolute() {
        return Err(refused(format!(
            "{} is not an absolute path",
            directory.display()
        )));
    }
    let resolved = fs::canonicalize(directory).map_err(|error| {
        format!(
            "Couldn't read {} on the device: {error}",
            directory.display()
        )
    })?;
    if !resolved.starts_with(worktree) {
        return Err(refused(format!(
            "{} is outside {}",
            directory.display(),
            worktree.display()
        )));
    }
    Ok(resolved)
}

/// The subcommand of a Git command line and the arguments after it, past
/// the global options the services put first.
fn git_subcommand(arguments: &[String]) -> Option<(&str, &[String])> {
    let mut index = 0;
    while let Some(argument) = arguments.get(index) {
        match argument.as_str() {
            "-C" | "-c" => index += 2,
            "--literal-pathspecs" | "--no-optional-locks" => index += 1,
            subcommand => return Some((subcommand, &arguments[index + 1..])),
        }
    }
    None
}

fn authorize_git(arguments: &[String], worktree: &Path) -> Result<Vec<String>, String> {
    let mut authorized = Vec::with_capacity(arguments.len());
    let mut index = 0;
    let value = |index: usize| {
        arguments
            .get(index + 1)
            .ok_or_else(|| refused(format!("{} has no value", arguments[index])))
    };
    let (subcommand, rest) = loop {
        let Some(argument) = arguments.get(index) else {
            return Err(refused("it names no Git command".into()));
        };
        match argument.as_str() {
            "--literal-pathspecs" | "--no-optional-locks" => {
                authorized.push(argument.clone());
                index += 1;
            }
            "-C" => {
                let directory = inside(worktree, Path::new(value(index)?))?;
                let directory = directory
                    .into_os_string()
                    .into_string()
                    .map_err(|_| refused("its checkout isn't a text path".into()))?;
                authorized.extend(["-C".to_owned(), directory]);
                index += 2;
            }
            "-c" => {
                let setting = value(index)?;
                if !GIT_CONFIGURATION.contains(&setting.as_str()) {
                    return Err(refused(format!("it sets {setting}")));
                }
                authorized.extend(["-c".to_owned(), setting.clone()]);
                index += 2;
            }
            option if option.starts_with('-') => {
                return Err(refused(format!("Git option {option}")));
            }
            subcommand => break (subcommand, &arguments[index + 1..]),
        }
    };
    if !authorized.iter().any(|argument| argument == "-C") {
        return Err(refused("it doesn't name the checkout".into()));
    }
    let exactly = |expected: &[&str]| rest.iter().map(String::as_str).eq(expected.iter().copied());
    let allowed = match subcommand {
        // A checkout's remotes, as [`RepositoryService::remotes`] reads them.
        "config" => exactly(&["-z", "--get-regexp", r"^remote\."]),
        "rev-parse" => options(
            rest,
            &[
                "--path-format=absolute",
                "--git-common-dir",
                "--verify",
                "--quiet",
            ],
        ),
        "for-each-ref" => options(rest, &["--format="]),
        "merge-base" => options(rest, &[]),
        "diff-tree" => options(
            rest,
            &[
                "-r",
                "-z",
                "--no-commit-id",
                "--find-renames",
                "--no-color",
                "--name-status",
                "--numstat",
                "--root",
            ],
        ),
        "ls-tree" => options(rest, &["-z"]),
        "cat-file" => exactly(&["--batch"]),
        "fetch" => fetch(rest),
        // Only the review's own refs are ever deleted.
        "update-ref" => match rest {
            [delete, end, reference] => {
                delete == "-d" && end == "--end-of-options" && pull_request_ref(reference)
            }
            _ => false,
        },
        _ => false,
    };
    if !allowed {
        return Err(refused(format!("git {subcommand} {}", rest.join(" "))));
    }
    authorized.push(subcommand.to_owned());
    authorized.extend(rest.iter().cloned());
    Ok(authorized)
}

/// Whether every option before `--` or `--end-of-options` is one of
/// `allowed`, exactly, or begins with one ending in `=`.
fn options(arguments: &[String], allowed: &[&str]) -> bool {
    for argument in arguments {
        if matches!(argument.as_str(), "--" | "--end-of-options") {
            return true;
        }
        if argument.starts_with('-')
            && !allowed.iter().any(|option| {
                argument == option
                    || option.strip_suffix('=').is_some_and(|name| {
                        argument
                            .strip_prefix(name)
                            .is_some_and(|value| value.starts_with('='))
                    })
            })
        {
            return false;
        }
    }
    true
}

fn pull_request_ref(reference: &str) -> bool {
    reference
        .strip_prefix(PULL_REQUEST_REF_NAMESPACE)
        .and_then(|rest| rest.strip_prefix('/'))
        .is_some_and(|rest| {
            let mut parts = rest.split('/');
            matches!(
                (parts.next(), parts.next(), parts.next()),
                (Some(number), Some("head" | "base"), None)
                    if !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
            )
        })
}

/// `git fetch` of a pull request's head or base from a named remote into
/// the review's own refs, as [`RepositoryService::fetch_pull_request_range`]
/// fetches them.
fn fetch(arguments: &[String]) -> bool {
    let Some(end) = arguments
        .iter()
        .position(|argument| argument == "--end-of-options")
    else {
        return false;
    };
    let (flags, positional) = (&arguments[..end], &arguments[end + 1..]);
    let [remote, refspecs @ ..] = positional else {
        return false;
    };
    flags.iter().all(|flag| {
        matches!(
            flag.as_str(),
            "--quiet"
                | "--no-tags"
                | "--no-recurse-submodules"
                | "--no-write-fetch-head"
                | "--refmap="
        )
    }) && !remote.is_empty()
        // A remote's name, not a path or URL Git would fetch from instead.
        && !remote.starts_with(['-', '/', '.', '~'])
        && !remote.contains(':')
        && !refspecs.is_empty()
        && refspecs.iter().all(|refspec| {
            refspec
                .strip_prefix('+')
                .and_then(|refspec| refspec.split_once(':'))
                .is_some_and(|(source, destination)| {
                    source.starts_with("refs/")
                        && !source.contains("..")
                        && pull_request_ref(destination)
                })
        })
}

/// The gh commands a review makes: reading the pull request, GitHub's
/// GraphQL API, which reads the review and makes its changes, and the two
/// REST calls a review makes, the merge base and a single comment.
fn authorize_gh(arguments: &[String]) -> Result<(), String> {
    let allowed = match arguments.split_first() {
        Some((command, rest)) if command == "pr" => matches!(
            rest,
            [view, number, repository, selector, json, fields]
                if view == "view"
                    && !number.is_empty()
                    && number.bytes().all(|byte| byte.is_ascii_digit())
                    && repository == "-R"
                    && !selector.starts_with('-')
                    && json == "--json"
                    && fields.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b',')
        ),
        Some((command, rest)) if command == "api" => api(rest),
        _ => false,
    };
    if allowed {
        Ok(())
    } else {
        Err(refused(format!("gh {}", arguments.join(" "))))
    }
}

fn api(arguments: &[String]) -> bool {
    let mut endpoint = None;
    let mut method = "GET";
    let mut stdin = false;
    let mut rest = arguments.iter();
    while let Some(argument) = rest.next() {
        let allowed = match argument.as_str() {
            "--include" | "-i" => true,
            "--hostname" => rest
                .next()
                .is_some_and(|host| !host.is_empty() && !host.starts_with('-')),
            "--method" | "-X" => match rest.next().map(String::as_str) {
                Some(given @ ("GET" | "POST")) => {
                    method = given;
                    true
                }
                _ => false,
            },
            "-f" | "--raw-field" => rest.next().is_some_and(|field| field.contains('=')),
            // `-F` reads a file for a value beginning with @; the services
            // pass it only numbers and booleans.
            "-F" | "--field" => rest.next().is_some_and(|field| {
                field
                    .split_once('=')
                    .is_some_and(|(_, value)| !value.starts_with('@'))
            }),
            // Only standard input, never a file of the device's.
            "--input" => {
                stdin = true;
                rest.next().is_some_and(|input| input == "-")
            }
            "--header" | "-H" => rest.next().is_some_and(|header| {
                header
                    .get(.."If-None-Match:".len())
                    .is_some_and(|name| name.eq_ignore_ascii_case("If-None-Match:"))
            }),
            option if option.starts_with('-') => false,
            positional => endpoint.replace(positional).is_none(),
        };
        if !allowed {
            return false;
        }
    }
    match endpoint {
        Some("graphql") => true,
        Some(endpoint) if !stdin => {
            let parts: Vec<&str> = endpoint.split('/').collect();
            let segments_safe = parts.iter().all(|part| {
                !part.is_empty() && *part != "." && *part != ".." && !part.contains(['?', '#'])
            });
            segments_safe
                && match (method, parts.as_slice()) {
                    // The merge base a line comment's left side anchors to.
                    ("GET", ["repos", _, _, "compare", range]) => range.contains("..."),
                    // A single comment.
                    ("POST", ["repos", _, _, "pulls", number, "comments"]) => {
                        number.bytes().all(|byte| byte.is_ascii_digit())
                    }
                    _ => false,
                }
        }
        _ => false,
    }
}

/// Bytes as base64 text, a third larger rather than the four times larger a
/// JSON array of numbers is.
pub(crate) mod bytes {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&STANDARD.encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        let text = <std::borrow::Cow<'de, str>>::deserialize(deserializer)?;
        STANDARD
            .decode(text.as_bytes())
            .map_err(serde::de::Error::custom)
    }
}

mod optional_bytes {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Serialize, Deserialize)]
    struct Bytes(#[serde(with = "super::bytes")] Vec<u8>);

    pub fn serialize<S: Serializer>(
        bytes: &Option<Vec<u8>>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        bytes
            .as_ref()
            .map(|bytes| Bytes(bytes.clone()))
            .serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Vec<u8>>, D::Error> {
        Ok(Option::<Bytes>::deserialize(deserializer)?.map(|Bytes(bytes)| bytes))
    }
}

/// What a device answers [`RepositoryRequest::Command`] with: the command's
/// output, or why it failed, with its output as base64.
pub(super) mod command_result {
    use super::{ProcessFailure, ProcessFailureKind, ProcessOutput};
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::path::PathBuf;

    #[derive(Serialize, Deserialize)]
    struct Output {
        exit_code: Option<i32>,
        signal: Option<i32>,
        success: bool,
        #[serde(with = "super::bytes")]
        stdout: Vec<u8>,
        #[serde(with = "super::bytes")]
        stderr: Vec<u8>,
    }

    #[derive(Serialize, Deserialize)]
    struct Failure {
        kind: ProcessFailureKind,
        program: PathBuf,
        exit_code: Option<i32>,
        signal: Option<i32>,
        #[serde(with = "super::bytes")]
        stdout: Vec<u8>,
        #[serde(with = "super::bytes")]
        stderr: Vec<u8>,
        message: String,
        started: bool,
    }

    #[derive(Serialize, Deserialize)]
    enum Wire {
        Output(Output),
        Failure(Failure),
    }

    pub fn serialize<S: Serializer>(
        result: &Result<ProcessOutput, ProcessFailure>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match result.clone() {
            Ok(output) => Wire::Output(Output {
                exit_code: output.exit_code,
                signal: output.signal,
                success: output.success,
                stdout: output.stdout,
                stderr: output.stderr,
            }),
            Err(failure) => Wire::Failure(Failure {
                kind: failure.kind,
                program: failure.program,
                exit_code: failure.exit_code,
                signal: failure.signal,
                stdout: failure.stdout,
                stderr: failure.stderr,
                message: failure.message,
                started: failure.started,
            }),
        }
        .serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Result<ProcessOutput, ProcessFailure>, D::Error> {
        Ok(match Wire::deserialize(deserializer)? {
            Wire::Output(output) => Ok(ProcessOutput {
                exit_code: output.exit_code,
                signal: output.signal,
                success: output.success,
                stdout: output.stdout,
                stderr: output.stderr,
            }),
            Wire::Failure(failure) => Err(ProcessFailure {
                kind: failure.kind,
                program: failure.program,
                exit_code: failure.exit_code,
                signal: failure.signal,
                stdout: failure.stdout,
                stderr: failure.stderr,
                message: failure.message,
                started: failure.started,
            }),
        })
    }
}

#[cfg(test)]
mod tests;
