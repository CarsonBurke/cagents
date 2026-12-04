//! The pull requests a conversation points at, read from what its agents and
//! its user actually did: the commands they ran and what those printed, the
//! tools they called, and the prose they wrote. Nothing here asks an agent to
//! declare anything, and nothing here contacts a forge; a reference names a
//! pull request only as precisely as the transcript does, and resolving a
//! number or a branch to a pull request is the forge poller's job.

use crate::chat::coordination::shell;
use crate::github_identity::{GitHubRepoKey, PullRequestKey};
use serde::{Deserialize, Serialize};

pub mod scope;
#[cfg(test)]
mod tests;

pub use crate::work::Relation;

/// A pull request as precisely as the transcript names it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Reference {
    /// A full URL, or `owner/repo#N`, or a number qualified by `--repo`.
    PullRequest(PullRequestKeyOrd),
    /// `#N` or a bare number: the conversation's own repository, and only if
    /// the forge says it is a pull request rather than an issue.
    Number(u64),
    /// `#N` written in prose, where it means the conversation's own
    /// repository's only if what was written points nowhere else: the
    /// message, which names these repositories, and the rest of the
    /// conversation, which may name number `N` in another. A command's bare
    /// number runs in the conversation's own repository, so it is a
    /// [`Self::Number`].
    Bare {
        number: u64,
        /// The first two repositories the message names, by `owner/repo#N`,
        /// a pull request's or issue's address or API path, or `gh -R`, as
        /// [`scope::Scope`] reads them; or, when `numbered`, the first two it
        /// names number `N` in, which it then means whatever the rest of the
        /// conversation named.
        message: Box<[RepoKeyOrd]>,
        numbered: bool,
    },
    /// The pull request whose head is this branch.
    Branch {
        /// The repository the branch was pushed to, when the output said.
        repository: Option<RepoKeyOrd>,
        name: String,
    },
    /// Whatever branch is checked out in the command's directory, as for
    /// `gh pr merge` or `git push` without a branch. `None` is the
    /// conversation's own working directory.
    CurrentBranch { directory: Option<String> },
}

/// One thing the conversation did that points at a pull request.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Signal {
    pub reference: Reference,
    pub relation: Relation,
}

/// [`GitHubRepoKey`] ordered by its fields, so references sort and dedupe.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct RepoKeyOrd {
    pub host: String,
    pub port: Option<u16>,
    pub owner: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct PullRequestKeyOrd {
    pub repository: RepoKeyOrd,
    pub number: u64,
}

impl From<&GitHubRepoKey> for RepoKeyOrd {
    /// Owner and name compare case-insensitively on GitHub, so they are kept
    /// in one spelling here; the forge answers with its canonical one.
    fn from(key: &GitHubRepoKey) -> Self {
        Self {
            host: key.host.to_ascii_lowercase(),
            port: key.port,
            owner: key.owner.to_ascii_lowercase(),
            name: key.name.to_ascii_lowercase(),
        }
    }
}

impl From<&RepoKeyOrd> for GitHubRepoKey {
    fn from(key: &RepoKeyOrd) -> Self {
        Self {
            host: key.host.clone(),
            port: key.port,
            owner: key.owner.clone(),
            name: key.name.clone(),
        }
    }
}

impl From<&PullRequestKey> for PullRequestKeyOrd {
    fn from(key: &PullRequestKey) -> Self {
        Self {
            repository: (&key.repository).into(),
            number: key.number,
        }
    }
}

impl From<&PullRequestKeyOrd> for PullRequestKey {
    fn from(key: &PullRequestKeyOrd) -> Self {
        Self {
            repository: (&key.repository).into(),
            number: key.number,
        }
    }
}

fn signal(reference: Reference, relation: Relation) -> Signal {
    Signal {
        reference,
        relation,
    }
}

fn key_reference(key: &PullRequestKey) -> Reference {
    Reference::PullRequest(key.into())
}

/// A shell command a provider ran, with what it printed. `succeeded` is
/// `None` while it runs or when the provider does not say.
pub fn command(command: &str, output: &str, succeeded: Option<bool>) -> Vec<Signal> {
    let mut signals = Vec::new();
    script(command, output, succeeded, true, 0, &mut signals);
    dedupe(signals)
}

fn script(
    command: &str,
    output: &str,
    succeeded: Option<bool>,
    owns_result: bool,
    depth: u8,
    signals: &mut Vec<Signal>,
) {
    let Some((commands, final_status)) = shell::commands_without_stdin(command) else {
        // There is no reliable command boundary. Explicit addresses still
        // name work, but do not establish which operation ran.
        for key in pull_request_urls(command)
            .into_iter()
            .chain(pull_request_urls(before_provider_trailer(output).0))
        {
            signals.push(signal(key_reference(&key), Relation::Mentioned));
        }
        return;
    };
    let mut directory = None;
    let result_source = if owns_result && final_status {
        result_source(&commands)
    } else {
        None
    };
    for (index, simple) in commands.into_iter().enumerate() {
        let words = strip_assignments(&simple.argv);
        let owns_result = result_source == Some(index);
        if let Some(inner) = shell::script(&words) {
            if depth < 2 {
                // A directory change inside the wrapper cannot change ours.
                script(inner, output, succeeded, owns_result, depth + 1, signals);
            }
            continue;
        }
        for word in &simple.argv {
            for key in pull_request_urls(word) {
                signals.push(signal(key_reference(&key), Relation::Mentioned));
            }
        }
        let Some((program, rest)) = words.split_first() else {
            continue;
        };
        match program_name(program) {
            "cd" => directory = rest.first().cloned(),
            "git" => git(rest, output, succeeded, &directory, signals),
            "gh" => gh(rest, output, succeeded, owns_result, &directory, signals),
            _ => {}
        }
    }
}

/// The final command normally supplies the result. A plain `cat` can expose
/// its input unchanged, and `gh pr view --web` opens a browser without
/// printing a competing PR URL.
fn result_source(commands: &[shell::Simple]) -> Option<usize> {
    use shell::{NextResult, Stdin};

    let (last, earlier) = commands.split_last()?;
    if let Some((previous, prefix)) = earlier.split_last() {
        let passed_through = match (previous.next_result, last.argv.as_slice()) {
            (NextResult::Pipe, [cat]) => {
                program_name(cat) == "cat"
                    && last.stdin == Stdin::Pipe
                    // `cat` can succeed after a failed create. A preceding
                    // command could supply the only URL in the combined log.
                    && prefix.iter().all(|command| {
                        command.argv.first().is_some_and(|word| word == "cd")
                            && command.next_result == NextResult::OnSuccess
                    })
            }
            (NextResult::OnSuccess, [gh, pr, view, web]) => {
                program_name(gh) == "gh"
                    && pr == "pr"
                    && view == "view"
                    && matches!(web.as_str(), "--web" | "--web=true" | "-w")
            }
            _ => false,
        };
        if passed_through {
            return Some(prefix.len());
        }
    }
    Some(earlier.len())
}

/// What a shell command or tool call among a conversation's items points
/// at, read as [`command`] and [`tool`] read one, or `None` while it has not
/// settled or when `content` is no call. A command is read with its output,
/// and as failed when it exited nonzero; one that only read, searched or
/// listed files names no work.
pub fn call(content: &crate::chat::ItemContent) -> Option<Vec<Signal>> {
    use crate::chat::{CommandAction, ItemContent, ToolStatus};
    match content {
        ItemContent::Command {
            command,
            working_directory,
            action,
            status,
            exit_code,
            output,
            ..
        } => {
            if status.is_live() {
                return None;
            }
            // Reads, searches and listings name files, not work.
            if *action != CommandAction::Run {
                return Some(Vec::new());
            }
            let script = if working_directory.is_empty() {
                command.clone()
            } else {
                format!("cd {} && {command}", shell_quote(working_directory))
            };
            let succeeded = match status {
                ToolStatus::Succeeded => Some(exit_code.is_none_or(|code| code == 0)),
                ToolStatus::Failed => Some(false),
                _ => exit_code.map(|code| code == 0),
            };
            Some(self::command(&script, output, succeeded))
        }
        ItemContent::Tool {
            name,
            input,
            output,
            status,
        } => (!status.is_live()).then(|| tool(name, input, output)),
        _ => None,
    }
}

/// `word` as one shell word.
pub fn shell_quote(word: &str) -> String {
    if !word.is_empty()
        && word
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_./:=@+,%".contains(&byte))
    {
        word.to_owned()
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

/// A tool call other than a shell command, such as a forge MCP server's.
pub fn tool(name: &str, input: &str, output: &str) -> Vec<Signal> {
    let lower = name.to_ascii_lowercase();
    let mut signals = Vec::new();
    let forge = lower.contains("pull_request") || lower.contains("pullrequest");
    if forge {
        let relation = if lower.contains("create") {
            Relation::Created
        } else if lower.contains("merge") || lower.contains("update") {
            Relation::Updated
        } else if lower.contains("review") || lower.contains("comment") {
            Relation::Reviewed
        } else {
            Relation::Mentioned
        };
        if relation == Relation::Created {
            // The new pull request is the one the output links to.
            for key in pull_request_urls(output) {
                signals.push(signal(key_reference(&key), Relation::Created));
            }
        } else if let Some(key) = json_pull_request(input) {
            signals.push(signal(key_reference(&key), relation));
        }
    }
    for key in pull_request_urls(input) {
        signals.push(signal(key_reference(&key), Relation::Mentioned));
    }
    dedupe(signals)
}

/// Prose the user or an agent wrote, or a report delivered to the
/// conversation. Fenced and inline code are skipped for `#N`, where a number
/// is as likely a colour or a line as a pull request; URLs count anywhere.
pub fn prose(text: &str) -> Vec<Signal> {
    let mut signals = pull_request_urls(text)
        .into_iter()
        .map(|key| signal(key_reference(&key), Relation::Mentioned))
        .collect::<Vec<_>>();
    for line in outside_code(text) {
        hash_references(&line, &mut signals);
    }
    if signals
        .iter()
        .any(|signal| matches!(signal.reference, Reference::Number(_)))
    {
        let scope = scope::Scope::of(text, false);
        // Only whether every repository counted is the chat's own matters,
        // which two that differ already answer.
        let first_two = |repositories: &mut dyn Iterator<Item = &scope::Qualifier>| {
            repositories
                .filter_map(|(owner, name)| {
                    GitHubRepoKey::new("github.com", None, &**owner, &**name).ok()
                })
                .map(|repository| RepoKeyOrd::from(&repository))
                .take(2)
                .collect::<Box<[RepoKeyOrd]>>()
        };
        let named = first_two(&mut scope.repositories.iter());
        for signal in &mut signals {
            if let Reference::Number(number) = signal.reference {
                let numbering = first_two(&mut scope.numbering(number));
                let numbered = !numbering.is_empty();
                signal.reference = Reference::Bare {
                    number,
                    message: if numbered { numbering } else { named.clone() },
                    numbered,
                };
            }
        }
    }
    dedupe(signals)
}

fn dedupe(mut signals: Vec<Signal>) -> Vec<Signal> {
    signals.sort_by(|a, b| {
        a.reference
            .cmp(&b.reference)
            .then(a.relation.cmp(&b.relation))
    });
    signals.dedup_by(|later, earlier| later.reference == earlier.reference);
    signals
}

fn program_name(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

fn strip_assignments(words: &[String]) -> Vec<String> {
    let mut words = words
        .iter()
        .skip_while(|word| {
            word.split_once('=').is_some_and(|(name, _)| {
                !name.is_empty()
                    && name
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            })
        })
        .cloned()
        .collect::<Vec<_>>();
    // `env A=B git push`, `command git`, `exec gh`.
    while words
        .first()
        .is_some_and(|word| matches!(word.as_str(), "env" | "command" | "exec" | "time"))
    {
        words.remove(0);
        words = strip_assignments(&words);
    }
    words
}

fn git(
    args: &[String],
    output: &str,
    succeeded: Option<bool>,
    directory: &Option<String>,
    signals: &mut Vec<Signal>,
) {
    let mut directory = directory.clone();
    let mut index = 0;
    // Global options before the subcommand.
    while let Some(arg) = args.get(index) {
        match arg.as_str() {
            "-C" => {
                directory = args.get(index + 1).cloned();
                index += 2;
            }
            "-c" | "--git-dir" | "--work-tree" | "--namespace" => index += 2,
            arg if arg.starts_with('-') => index += 1,
            _ => break,
        }
    }
    let Some(subcommand) = args.get(index) else {
        return;
    };
    let rest = &args[index + 1..];
    match subcommand.as_str() {
        "push" => push(rest, output, succeeded, directory, signals),
        "checkout" | "switch" => {
            if let Some(branch) = checkout_branch(rest) {
                signals.push(signal(
                    Reference::Branch {
                        repository: None,
                        name: branch,
                    },
                    Relation::CheckedOut,
                ));
            }
        }
        "worktree" if rest.first().map(String::as_str) == Some("add") => {
            if let Some(branch) = worktree_branch(&rest[1..]) {
                signals.push(signal(
                    Reference::Branch {
                        repository: None,
                        name: branch,
                    },
                    Relation::CheckedOut,
                ));
            }
        }
        _ => {}
    }
}

/// The branch `git checkout`/`git switch` lands on, if it plainly names one.
/// A path after `--`, a detached commit or `-` (the previous branch) does not.
fn checkout_branch(args: &[String]) -> Option<String> {
    let mut created = None;
    let mut positional = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--" => return created,
            "-b" | "-B" | "-c" | "-C" | "--orphan" => created = iter.next().cloned(),
            "--track" | "-t" | "--detach" | "-d" => {}
            arg if arg.starts_with('-') => {}
            arg => {
                if positional.is_none() {
                    positional = Some(arg.to_owned());
                }
            }
        }
    }
    created
        .or(positional)
        .filter(|branch| plausible_branch(branch))
        .map(|branch| strip_remote_prefix(&branch))
}

fn worktree_branch(args: &[String]) -> Option<String> {
    let mut created = None;
    let mut positionals = Vec::new();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-b" | "-B" => created = iter.next().cloned(),
            "--reason" => {
                iter.next();
            }
            arg if arg.starts_with('-') => {}
            arg => positionals.push(arg.to_owned()),
        }
    }
    created
        .or_else(|| positionals.get(1).cloned())
        .filter(|branch| plausible_branch(branch))
        .map(|branch| strip_remote_prefix(&branch))
}

fn plausible_branch(branch: &str) -> bool {
    !branch.is_empty()
        && branch != "-"
        && branch != "."
        && branch != "HEAD"
        && !branch.starts_with('@')
        && !branch.contains("..")
        && !(branch.len() >= 7 && branch.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

fn strip_remote_prefix(branch: &str) -> String {
    for remote in ["origin/", "upstream/"] {
        if let Some(name) = branch.strip_prefix(remote) {
            return name.to_owned();
        }
    }
    branch.to_owned()
}

fn push(
    args: &[String],
    output: &str,
    succeeded: Option<bool>,
    directory: Option<String>,
    signals: &mut Vec<Signal>,
) {
    let reported = pushed_branches(output);
    if !reported.is_empty() {
        for (repository, name) in reported {
            signals.push(signal(
                Reference::Branch {
                    repository: repository.as_ref().map(Into::into),
                    name,
                },
                Relation::Pushed,
            ));
        }
        return;
    }
    // Quiet or filtered output: only a push that is known to have worked
    // says what it pushed through its arguments.
    if succeeded != Some(true) || output_says_nothing_pushed(output) {
        return;
    }
    let mut positionals = Vec::new();
    let mut deleting = false;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--delete" | "-d" | "--tags" | "--mirror" | "--all" | "--dry-run" | "-n" => {
                deleting = true
            }
            "--repo" | "--push-option" | "-o" | "--receive-pack" | "--exec" => {
                iter.next();
            }
            arg if arg.starts_with('-') => {}
            arg => positionals.push(arg.to_owned()),
        }
    }
    if deleting {
        return;
    }
    let refspecs = positionals.iter().skip(1).collect::<Vec<_>>();
    if refspecs.is_empty() {
        signals.push(signal(
            Reference::CurrentBranch { directory },
            Relation::Pushed,
        ));
        return;
    }
    for refspec in refspecs {
        let refspec = refspec.trim_start_matches('+');
        let destination = refspec.rsplit_once(':').map_or(refspec, |(_, to)| to);
        let destination = destination
            .strip_prefix("refs/heads/")
            .unwrap_or(destination);
        if destination == "HEAD" || destination.is_empty() {
            signals.push(signal(
                Reference::CurrentBranch {
                    directory: directory.clone(),
                },
                Relation::Pushed,
            ));
        } else if plausible_branch(destination) && !destination.starts_with("refs/") {
            signals.push(signal(
                Reference::Branch {
                    repository: None,
                    name: destination.to_owned(),
                },
                Relation::Pushed,
            ));
        }
    }
}

fn output_says_nothing_pushed(output: &str) -> bool {
    output.contains("Everything up-to-date") || output.contains("[rejected]")
}

/// Branches `git push` reports updating, with the repository each `To` line
/// names. Rejected, deleted and tag updates are not pushes of a branch.
fn pushed_branches(output: &str) -> Vec<(Option<GitHubRepoKey>, String)> {
    let mut branches = Vec::new();
    let mut repository = None;
    // A script's `git fetch` or `git pull` reports its updates the same way
    // under a `From` line; those are not pushes.
    let mut fetched = false;
    for line in output.lines() {
        let trimmed = line.trim();
        if let Some(remote) = trimmed.strip_prefix("To ") {
            repository = crate::github::remote_repository_key(remote.trim());
            fetched = false;
            continue;
        }
        if trimmed.starts_with("From ") {
            fetched = true;
            continue;
        }
        if fetched {
            continue;
        }
        // Human: ` * [new branch]      feat -> feat`, `   1a..2b  feat -> feat`,
        // ` + 1a...2b feat -> feat (forced update)`.
        // Porcelain: `*\trefs/heads/feat:refs/heads/feat\t[new branch]`.
        let destination = if let Some((_, right)) = trimmed.split_once(" -> ") {
            if trimmed.contains("[rejected]")
                || trimmed.contains("[remote rejected]")
                || trimmed.contains("[deleted]")
                || trimmed.contains("[new tag]")
                || trimmed.starts_with('!')
                || trimmed.starts_with('-')
            {
                continue;
            }
            let looks_like_update = trimmed.starts_with('*')
                || trimmed.starts_with('+')
                || trimmed.starts_with("[new")
                || trimmed
                    .split_whitespace()
                    .next()
                    .is_some_and(|range| range.contains(".."));
            if !looks_like_update {
                continue;
            }
            right.split_whitespace().next().unwrap_or_default()
        } else if let Some(rest) = line.strip_prefix(['*', '+', ' '])
            && let Some(rest) = rest.strip_prefix('\t')
        {
            let refs = rest.split('\t').next().unwrap_or_default();
            refs.rsplit_once(':').map_or("", |(_, to)| to)
        } else {
            continue;
        };
        let Some(name) = destination
            .strip_prefix("refs/heads/")
            .or((!destination.starts_with("refs/")).then_some(destination))
        else {
            continue;
        };
        if plausible_branch(name) {
            branches.push((repository.clone(), name.to_owned()));
        }
    }
    branches
}

/// Whether a `gh pr` flag takes a value. Some short flags take one in one
/// subcommand and are switches in another: `-r` is `--reviewer` to
/// `create` but `--rebase` to `merge` and `--request-changes` to `review`.
fn takes_value(subcommand: Option<&str>, flag: &str) -> bool {
    match flag {
        "-a" | "-r" => matches!(subcommand, Some("create" | "new")),
        "-m" => matches!(subcommand, Some("create" | "new" | "edit")),
        "-A" => subcommand == Some("merge"),
        "-i" => subcommand == Some("checks"),
        _ => matches!(
            flag,
            "-t" | "--title"
                | "-b"
                | "--body"
                | "-F"
                | "--body-file"
                | "-B"
                | "--base"
                | "-H"
                | "--head"
                | "-l"
                | "--label"
                | "--assignee"
                | "--reviewer"
                | "--milestone"
                | "-p"
                | "--project"
                | "--json"
                | "-q"
                | "--jq"
                | "--template"
                | "-T"
                | "--add-label"
                | "--remove-label"
                | "--add-reviewer"
                | "--remove-reviewer"
                | "--add-assignee"
                | "--remove-assignee"
                | "--add-project"
                | "--remove-project"
                | "--subject"
                | "--match-head-commit"
                | "--author-email"
                | "--branch"
                | "--remote-name"
                | "--interval"
                | "--color"
        ),
    }
}

fn gh(
    args: &[String],
    output: &str,
    succeeded: Option<bool>,
    owns_result: bool,
    directory: &Option<String>,
    signals: &mut Vec<Signal>,
) {
    let mut repository = None;
    let mut positionals = Vec::new();
    let mut creates = true;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if let Some(value) = arg
            .strip_prefix("--repo=")
            .or_else(|| arg.strip_prefix("-R").filter(|value| !value.is_empty()))
        {
            repository = repository_selector(value);
        } else if arg == "-R" || arg == "--repo" {
            repository = iter.next().and_then(|value| repository_selector(value));
        } else if arg.starts_with('-') {
            if matches!(
                arg.as_str(),
                "--dry-run" | "--dry-run=true" | "--web" | "--web=true" | "-w" | "--help" | "-h"
            ) {
                creates = false;
            }
            // Flags whose value would otherwise read as the selector. The
            // subcommand precedes its flags.
            if !arg.contains('=') && takes_value(positionals.get(1).copied(), arg) {
                iter.next();
            }
        } else {
            positionals.push(arg.as_str());
        }
    }
    if positionals.first() != Some(&"pr") {
        return;
    }
    let Some(subcommand) = positionals.get(1).copied() else {
        return;
    };
    let selector = positionals.get(2).copied();
    let relation = match subcommand {
        "create" | "new" => {
            if !owns_result || !creates {
                return;
            }
            // gh prints the URL on its own line, including when it reports
            // that the branch already has a pull request.
            let (output, reported_failure) = before_provider_trailer(output);
            let mut lines = output
                .lines()
                .rev()
                .map(str::trim)
                .filter(|line| !line.is_empty());
            if let Some(key) = lines
                .next()
                .and_then(|line| PullRequestKey::from_url(line).ok())
                && repository
                    .as_ref()
                    .is_none_or(|repo| repo.same_repository(&key.repository))
            {
                let existing = lines.next().is_some_and(|line| {
                    line.starts_with("a pull request for branch ")
                        && line.ends_with(" already exists:")
                });
                if existing {
                    signals.push(signal(key_reference(&key), Relation::Pushed));
                } else if succeeded != Some(false) && !reported_failure {
                    signals.push(signal(key_reference(&key), Relation::Created));
                }
            }
            return;
        }
        "checkout" | "co" => Relation::CheckedOut,
        "merge" | "edit" | "ready" | "close" | "reopen" | "update-branch" | "lock" | "unlock" => {
            Relation::Updated
        }
        "review" | "comment" => Relation::Reviewed,
        "view" | "diff" | "checks" => Relation::Mentioned,
        _ => return,
    };
    // A failed command still named the pull request; it only did no work.
    let relation = if succeeded == Some(false) {
        Relation::Mentioned
    } else {
        relation
    };
    let reference = match selector {
        Some(selector) => match selector_reference(selector, repository.as_ref()) {
            Some(reference) => reference,
            None => return,
        },
        None => Reference::CurrentBranch {
            directory: directory.clone(),
        },
    };
    signals.push(signal(reference, relation));
}

/// Transcript providers can append execution metadata after stdout. Only
/// recognized framing may follow the standalone URL printed by `gh`.
fn before_provider_trailer(mut output: &str) -> (&str, bool) {
    let mut failed = false;
    loop {
        output = output.trim_end();
        if let Some(body) = [
            ("\n<usage>", "</usage>"),
            ("\n<system-reminder>", "</system-reminder>"),
        ]
        .into_iter()
        .find_map(|(open, close)| {
            output
                .strip_suffix(close)?
                .rsplit_once(open)
                .map(|(body, _)| body)
        }) {
            output = body;
            continue;
        }
        let Some((body, line)) = output.rsplit_once('\n') else {
            break;
        };
        let line = line.trim();
        if let Some(code) = line
            .strip_prefix("Process exited with code ")
            .or_else(|| line.strip_prefix("Exit code: "))
            .and_then(|code| code.trim().parse::<i32>().ok())
        {
            failed |= code != 0;
        } else if !provider_output_counter(line) {
            break;
        }
        output = body;
    }
    (output, failed)
}

fn provider_output_counter(line: &str) -> bool {
    if let Some(time) = line.strip_prefix("Wall time: ") {
        return time
            .strip_suffix(" seconds")
            .or_else(|| time.strip_suffix("s"))
            .is_some_and(|time| {
                time.parse::<f64>()
                    .is_ok_and(|time| time.is_finite() && time >= 0.0)
            });
    }
    line.strip_prefix("Original token count: ")
        .or_else(|| line.strip_prefix("Total output lines: "))
        .is_some_and(|count| count.parse::<u64>().is_ok())
}

/// `gh -R` accepts `OWNER/REPO` or `HOST/OWNER/REPO`.
fn repository_selector(value: &str) -> Option<GitHubRepoKey> {
    let parts = value.split('/').collect::<Vec<_>>();
    match parts.as_slice() {
        [owner, name] => GitHubRepoKey::new("github.com", None, *owner, *name).ok(),
        [host, owner, name] => {
            let (host, port) = match host.rsplit_once(':') {
                Some((host, port)) => (host, port.parse().ok()),
                None => (*host, None),
            };
            GitHubRepoKey::new(host, port, *owner, *name).ok()
        }
        _ => None,
    }
}

/// A `gh pr` selector: a number, a URL or a branch.
fn selector_reference(selector: &str, repository: Option<&GitHubRepoKey>) -> Option<Reference> {
    if let Some(key) = pull_request_urls(selector).into_iter().next() {
        return Some(key_reference(&key));
    }
    let digits = selector.strip_prefix('#').unwrap_or(selector);
    if let Ok(number) = digits.parse::<u64>() {
        if number == 0 {
            return None;
        }
        return Some(match repository {
            Some(repository) => Reference::PullRequest(PullRequestKeyOrd {
                repository: repository.into(),
                number,
            }),
            None => Reference::Number(number),
        });
    }
    // `OWNER:branch` names a fork's branch.
    let branch = selector.rsplit_once(':').map_or(selector, |(_, b)| b);
    plausible_branch(branch).then(|| Reference::Branch {
        repository: None,
        name: branch.to_owned(),
    })
}

/// Pull request URLs in free text: `https://HOST/OWNER/REPO/pull/N`, with or
/// without a trailing `/files`, query or fragment, and wrapped in Markdown,
/// quotes or punctuation.
pub fn pull_request_urls(text: &str) -> Vec<PullRequestKey> {
    let mut keys = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("https://") {
        let candidate = &rest[start..];
        let end = candidate
            .find(|c: char| {
                c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | '`' | ')' | ']' | '|')
            })
            .unwrap_or(candidate.len());
        let url = &candidate[..end];
        rest = &candidate[end..];
        let url = url.split(['?', '#']).next().unwrap_or(url);
        let url = url.trim_end_matches(['.', ',', ';', ':', '!', '*']);
        let Some(index) = url.find("/pull/") else {
            continue;
        };
        let after = &url[index + "/pull/".len()..];
        let number_len = after.bytes().take_while(u8::is_ascii_digit).count();
        if number_len == 0 {
            continue;
        }
        let url = &url[..index + "/pull/".len() + number_len];
        if let Ok(key) = PullRequestKey::from_url(url) {
            keys.push(key);
        }
    }
    keys
}

/// `owner/repo#N` and `#N` in one line of prose.
fn hash_references(line: &str, signals: &mut Vec<Signal>) {
    let bytes = line.as_bytes();
    for (index, _) in line.match_indices('#') {
        let digits = bytes[index + 1..]
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .count();
        if digits == 0 || digits > 7 {
            continue;
        }
        let end = index + 1 + digits;
        if bytes
            .get(end)
            .is_some_and(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
        {
            continue; // `#123abc`: a colour or an anchor
        }
        let Ok(number) = line[index + 1..end].parse::<u64>() else {
            continue;
        };
        if number == 0 {
            continue;
        }
        let before = &line[..index];
        // The token starts after the last character outside it, which may
        // take more than one byte, as a dash in `#1084–#1090` does.
        let token_start = before
            .char_indices()
            .rfind(|&(_, c)| !(c.is_ascii_alphanumeric() || matches!(c, '/' | '-' | '_' | '.')))
            .map_or(0, |(at, c)| at + c.len_utf8());
        let token = &before[token_start..];
        if token.is_empty() {
            let previous = before.chars().next_back();
            if previous.is_none_or(|c| c.is_whitespace() || matches!(c, '(' | '[' | ',' | ':')) {
                signals.push(signal(Reference::Number(number), Relation::Mentioned));
            }
        } else if let Some((owner, name)) = token.split_once('/')
            && !name.contains('/')
            && let Ok(repository) = GitHubRepoKey::new("github.com", None, owner, name)
        {
            signals.push(signal(
                Reference::PullRequest(PullRequestKeyOrd {
                    repository: (&repository).into(),
                    number,
                }),
                Relation::Mentioned,
            ));
        }
    }
}

/// The lines of Markdown outside fenced code, with inline code spans blanked.
fn outside_code(text: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut fence: Option<&str> = None;
    for line in text.lines() {
        let trimmed = line.trim_start();
        if let Some(open) = fence {
            if trimmed.starts_with(open) {
                fence = None;
            }
            continue;
        }
        if trimmed.starts_with("```") {
            fence = Some("```");
            continue;
        }
        if trimmed.starts_with("~~~") {
            fence = Some("~~~");
            continue;
        }
        let mut kept = String::with_capacity(line.len());
        let mut in_code = false;
        for c in line.chars() {
            if c == '`' {
                in_code = !in_code;
                kept.push(' ');
            } else {
                kept.push(if in_code { ' ' } else { c });
            }
        }
        lines.push(kept);
    }
    lines
}

/// `{"owner": .., "repo": .., "pull_number"|"pullNumber"|"number": ..}`, the
/// shape forge MCP tools take.
fn json_pull_request(input: &str) -> Option<PullRequestKey> {
    let value = serde_json::from_str::<serde_json::Value>(input).ok()?;
    let owner = value.get("owner")?.as_str()?;
    let name = value
        .get("repo")
        .or_else(|| value.get("repository"))?
        .as_str()?;
    let number = ["pull_number", "pullNumber", "number", "pr_number"]
        .iter()
        .find_map(|field| {
            let value = value.get(*field)?;
            value
                .as_u64()
                .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
        })?;
    let repository = GitHubRepoKey::new("github.com", None, owner, name).ok()?;
    PullRequestKey::new(repository, number).ok()
}
