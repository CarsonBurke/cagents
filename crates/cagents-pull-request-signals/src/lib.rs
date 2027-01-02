//! The pull requests a conversation points at, read from what its agents and
//! its user actually did: the commands they ran and what those printed, the
//! tools they called, and the prose they wrote. Nothing here asks an agent to
//! declare anything, and nothing here contacts a forge; a reference names a
//! pull request only as precisely as the transcript does, and resolving a
//! number or a branch to a pull request is the forge poller's job.

// Track the configured checkout identity in compiler dep-info, including when
// another worktree's source mtimes predate the shared cached artifact.
const _: Option<&str> = option_env!("CAGENTS_CHECKOUT_ROOT");

use cagents::chat::shell::{self, OutputLink, Simple, Stdin};
use cagents::github_identity::{GitHubRepoKey, PullRequestKey, repository_selector};
use serde::{Deserialize, Serialize};

pub mod scope;
#[cfg(test)]
mod tests;

pub use cagents::{
    github_identity::{issue_urls, pull_request_urls},
    work::Relation,
};

/// A pull request as precisely as the transcript names it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Reference {
    /// A full URL, or `owner/repo#N`, or a number qualified by `--repo`.
    PullRequest(PullRequestKeyOrd),
    /// An issue's address in prose. GitHub shares numbers between issues
    /// and pull requests, so it names whichever the forge says that number
    /// is, and, like [`Self::Number`], a pull request only once it says so.
    Issue(PullRequestKeyOrd),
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
    /// Where the command went first, by `cd` or `git -C`, for a branch or
    /// number that names no repository: it is in the one there.
    pub directory: Option<String>,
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
        directory: None,
    }
}

/// What a command that went to `directory` points at.
fn signal_in(directory: &Option<String>, reference: Reference, relation: Relation) -> Signal {
    let unnamed = matches!(
        reference,
        Reference::Number(_)
            | Reference::Branch {
                repository: None,
                ..
            }
    );
    Signal {
        directory: directory.clone().filter(|_| unnamed),
        ..signal(reference, relation)
    }
}

/// Where a command that goes to `next` from `directory` ends up.
fn entered(directory: Option<String>, next: &str) -> String {
    match directory {
        Some(directory) if !next.starts_with('~') => {
            let entered = std::path::Path::new(&directory).join(next);
            entered.to_string_lossy().into_owned()
        }
        _ => next.to_owned(),
    }
}

fn key_reference(key: &PullRequestKey) -> Reference {
    Reference::PullRequest(key.into())
}

/// A shell command a provider ran, with what it printed. `succeeded` is
/// `None` while it runs or when the provider does not say.
pub fn command(command: &str, output: &str, succeeded: Option<bool>) -> Vec<Signal> {
    let mut signals = ran(command, Some(output), succeeded);
    // A commit points at no pull request.
    signals.retain(|signal| signal.relation != Relation::Edited);
    dedupe(signals)
}

/// What [`command`] reads, and the branches the command committed to, as
/// edited.
pub fn work(command: &str, output: &str, succeeded: Option<bool>) -> Vec<Signal> {
    dedupe(ran(command, Some(output), succeeded))
}

/// What [`work`] reads of a command that is only known to have ended: what
/// it printed went elsewhere, as a background command's does.
pub fn unseen_work(command: &str, succeeded: Option<bool>) -> Vec<Signal> {
    dedupe(ran(command, None, succeeded))
}

fn ran(command: &str, output: Option<&str>, succeeded: Option<bool>) -> Vec<Signal> {
    let mut signals = Vec::new();
    script(
        command,
        output,
        succeeded,
        None,
        0,
        Shares {
            owns_result: true,
            only_gh: names_gh_once(command),
            alone: true,
        },
        &mut signals,
    );
    // Any pull request URL in the command itself, such as `curl` or
    // `gh api` against one, at least names it.
    for key in pull_request_urls(command) {
        signals.push(signal(key_reference(&key), Relation::Mentioned));
    }
    signals
}

/// Whose a script's exit status and output are.
#[derive(Clone, Copy)]
struct Shares {
    /// Its last command's are its own.
    owns_result: bool,
    /// No other `gh` could have printed any of the output.
    only_gh: bool,
    /// Nothing beside it could have printed what looks like Git's report.
    alone: bool,
}

/// `output` is `None` when nobody saw it.
fn script(
    command: &str,
    output: Option<&str>,
    succeeded: Option<bool>,
    mut directory: Option<String>,
    depth: usize,
    shares: Shares,
    signals: &mut Vec<Signal>,
) {
    let (commands, result, looped) = match shell::simple_commands(command, depth) {
        Some((commands, result)) => (commands, result, false),
        None => {
            if shares.owns_result {
                let output = output.unwrap_or_default();
                for key in pull_request_urls(output_before_metadata(output).0) {
                    signals.push(signal(key_reference(&key), Relation::Mentioned));
                }
            }
            // A loop over words the line spells out did the same for each.
            // Which pass printed what isn't known, and only the last one's
            // failure shows in the line's.
            let Some(passes) = shell::loop_passes(command, depth) else {
                return;
            };
            (passes, None, true)
        }
    };
    // A pass that was cut short, or that was the last, can't be told.
    let jumps = looped
        && commands.iter().any(|command| {
            command_words(&command.argv).first().is_some_and(|word| {
                matches!(word.as_str(), "break" | "continue" | "exit" | "return")
            })
        });
    let status_known = result.is_some();
    let result = result
        .filter(|_| shares.owns_result)
        .map(|index| result_source(&commands, index));
    let mut relays = commands
        .iter()
        .enumerate()
        .filter(|(_, command)| !speaks_for_itself(command))
        .map(|(index, _)| index);
    let relays = (relays.next(), relays.next());
    // Where each subshell we are in was started from.
    let mut outside = Vec::new();
    for (index, simple) in commands.iter().enumerate() {
        let left = index.checked_sub(1).map_or(0, |last| commands[last].closes);
        for _ in 0..left {
            if let Some(before) = outside.pop() {
                directory = before;
            }
        }
        outside.extend(std::iter::repeat_n(directory.clone(), simple.opens));
        let words = command_words(&simple.argv);
        let Some((program, rest)) = words.split_first() else {
            continue;
        };
        let owns_result = result == Some(index);
        // A status speaks only for the commands that had to work for it.
        let succeeded = succeeded
            .filter(|worked| !worked || (!jumps && needed(&commands, index, output, status_known)));
        // After `||` it may not have run.
        let only_gh = shares.only_gh && !simple.guarded && !looped;
        let alone = shares.alone
            && !simple.runs_hidden
            && match relays {
                (None, _) => true,
                (Some(only), None) => only == index,
                _ => false,
            };
        match program_name(program) {
            "cd" => {
                if let Some(next) = rest.first() {
                    directory = Some(entered(directory, next));
                }
            }
            "git" => {
                let report = Report {
                    output: output.unwrap_or_default(),
                    alone,
                    ran: !jumps && surely_ran(&commands, index, looped),
                };
                git(rest, report, succeeded, &directory, signals);
            }
            "gh" => {
                let output = output.unwrap_or_default();
                let printed = if owns_result {
                    Printed::Last(output)
                } else if only_gh {
                    Printed::Somewhere(output)
                } else {
                    Printed::Unknown
                };
                gh(rest, printed, succeeded, &directory, signals);
            }
            _ if depth < 2 => {
                if let Some(inner) = shell::script(words) {
                    // It starts where we are, and going elsewhere in it
                    // doesn't move us.
                    let directory = directory.clone();
                    script(
                        inner,
                        output,
                        succeeded,
                        directory,
                        depth + 1,
                        Shares {
                            owns_result,
                            only_gh,
                            alone,
                        },
                        signals,
                    );
                }
            }
            _ => {}
        }
    }
}

/// Whether the line could only succeed if command `index` ran and did. What
/// it printed is in `output`, unless nobody saw it; `status_known` says
/// whether the line's status is known to be its last command's.
fn needed(commands: &[Simple], index: usize, output: Option<&str>, status_known: bool) -> bool {
    let piped = |index: usize| {
        commands
            .get(index + 1)
            .is_some_and(|next| next.stdin == Stdin::Pipe)
    };
    if commands[index].guarded
        || (commands[index].grouped && !status_known)
        || (piped(index) && !passed_on(commands, index, output))
    {
        return false;
    }
    // Each pipeline from its own to the last has to work for the next.
    let mut at = index;
    loop {
        while piped(at) {
            at += 1;
            // A subshell's pipe covers all of it.
            if commands[index].grouped {
                return false;
            }
        }
        if at + 1 == commands.len() {
            return !commands[at].background;
        }
        if !commands[at].required {
            return false;
        }
        at += 1;
    }
}

/// Whether what command `index` said of a failure would be in `output`,
/// although it is piped through others, which can succeed when it fails:
/// they pass on what they are given, and there was nothing.
fn passed_on(commands: &[Simple], index: usize, output: Option<&str>) -> bool {
    output.is_some_and(|output| output_before_metadata(output).0.trim().is_empty())
        && commands[index + 1..]
            .iter()
            .take_while(|command| command.stdin == Stdin::Pipe)
            .all(|filter| {
                !filter.hides_output
                    && !filter.writes
                    && command_words(&filter.argv)
                        .first()
                        .is_some_and(|word| matches!(program_name(word), "cat" | "tail" | "head"))
            })
}

/// Whether command `index` ran whatever the commands before it printed: it
/// waits for none but those that prepare a commit or push. What the line's
/// loop waits for, each of its passes does.
fn surely_ran(commands: &[Simple], index: usize, looped: bool) -> bool {
    !commands[index].guarded
        && commands[..index]
            .iter()
            .rev()
            .take_while(|command| looped || command.required)
            .filter(|command| command.required)
            .all(|command| {
                !command.guarded
                    && command_words(&command.argv)
                        .first()
                        .is_some_and(|word| matches!(program_name(word), "cd" | "git"))
            })
}

/// Whether nothing `command` prints could be text from elsewhere that reads
/// as Git's report of a commit or push, as a file, a log or a comment can.
/// A filter passes on only what it is given.
fn speaks_for_itself(command: &Simple) -> bool {
    if command.runs_hidden {
        return false;
    }
    let words = command_words(&command.argv);
    let Some((program, rest)) = words.split_first() else {
        return true;
    };
    // Written to a file, as a pull request's text often is, it prints nothing.
    let to_file = command.hides_output && command.writes;
    let operands = || rest.iter().filter(|word| !word.starts_with('-'));
    match program_name(program) {
        "cd" | "pwd" | "true" | "false" | ":" | "test" | "[" | "sleep" | "wait" | "exit"
        | "break" | "continue" | "return" | "set" | "mkdir" | "touch" | "rm" | "mv" | "cp" => true,
        "echo" | "printf" => !rest.iter().any(|word| shell::substitutes(word)),
        "cat" if to_file => true,
        "cat" | "tail" | "head" => {
            command.stdin == Stdin::Pipe
                && operands().all(|word| word.bytes().all(|byte| byte.is_ascii_digit()))
        }
        "grep" | "sed" => command.stdin == Stdin::Pipe && operands().count() <= 1,
        "git" => match subcommand(rest) {
            Some((subcommand, args)) => match subcommand.as_str() {
                "add" | "branch" | "checkout" | "commit" | "config" | "fetch" | "merge" | "mv"
                | "pull" | "rebase" | "remote" | "reset" | "restore" | "rev-parse" | "rm"
                | "status" | "switch" | "worktree" => true,
                // Its report reads as that of a push that happened.
                "push" => !only_tries(args),
                _ => false,
            },
            None => true,
        },
        "gh" => matches!(
            rest,
            [pr, subcommand, ..] if pr == "pr" && matches!(
                subcommand.as_str(),
                "create" | "new" | "edit" | "ready" | "merge" | "close" | "reopen" | "comment"
            )
        ),
        _ => false,
    }
}

/// Whether `gh` stands once in a shell line, wherever a shell could run it:
/// in a substitution, after `timeout 60`, or in a wrapper's script. Text that
/// only mentions it counts too, which can only miss a pull request.
fn names_gh_once(command: &str) -> bool {
    command
        .split(|character: char| !character.is_alphanumeric() && !"_-.".contains(character))
        .filter(|word| *word == "gh")
        .count()
        == 1
}

/// Where in a script's output one of its `gh` commands printed.
enum Printed<'a> {
    /// At the end: the output and the exit status are the command's own.
    Last(&'a str),
    /// Anywhere: other commands share the output and the exit status, but
    /// the line names no other `gh`.
    Somewhere(&'a str),
    /// Another command may have printed whatever looks like its output.
    Unknown,
}

/// A plain cat can relay a create's output and `gh pr view --web` opens a
/// browser without printing a competing PR URL.
fn result_source(commands: &[Simple], index: usize) -> usize {
    let Some((previous, prefix)) = commands[..index].split_last() else {
        return index;
    };
    let last = &commands[index];
    let passes_output = match (previous.output_link, command_words(&last.argv)) {
        (OutputLink::Pipe, [cat]) => {
            program_name(cat) == "cat"
                && last.stdin == Stdin::Pipe
                // Cat can succeed after create fails. An earlier command
                // must not supply the only URL in the combined output.
                && prefix.iter().all(|command| {
                    command.output_link == OutputLink::And
                        && matches!(command.argv.as_slice(), [cd, directory] if cd == "cd" && directory != "-")
                })
        }
        (OutputLink::And, [gh, pr, view, web]) => {
            program_name(gh) == "gh"
                && pr == "pr"
                && view == "view"
                && matches!(web.as_str(), "--web" | "--web=true" | "-w")
        }
        _ => false,
    };
    if passes_output { index - 1 } else { index }
}

/// What a shell command or tool call among a conversation's items points
/// at, read as [`command`] and [`tool`] read one, or `None` while it has not
/// settled or when `content` is no call. A command is read with its output,
/// and as failed when it exited nonzero; one that only read, searched or
/// listed files names no work.
pub fn call(content: &cagents::chat::ItemContent) -> Option<Vec<Signal>> {
    use cagents::chat::{CommandAction, ItemContent, ToolStatus};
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
                format!(
                    "cd {} && {command}",
                    cagents::process::shell_quote(working_directory)
                )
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
        } => (!status.is_live()).then(|| {
            let succeeded = match status {
                ToolStatus::Succeeded => Some(true),
                ToolStatus::Failed => Some(false),
                _ => None,
            };
            tool(name, input, output, succeeded)
        }),
        _ => None,
    }
}

/// A tool call other than a shell command, such as a forge MCP server's.
/// `succeeded` is as for [`command`].
pub fn tool(name: &str, input: &str, output: &str, succeeded: Option<bool>) -> Vec<Signal> {
    let forge_name = name.to_ascii_lowercase();
    let tool_name = own_tool_name(name);
    let lower = tool_name.to_ascii_lowercase();
    let mut signals = Vec::new();
    let forge = forge_name.contains("pull_request") || forge_name.contains("pullrequest");
    if forge {
        // `create_pull_request_review` creates no pull request.
        // `get_pull_request_reviews` only looks, as `gh pr view` does.
        let relation = if succeeded == Some(false) || only_reads(tool_name) {
            Relation::Mentioned
        } else if lower.contains("review") || lower.contains("comment") {
            Relation::Reviewed
        } else if lower.contains("create") {
            Relation::Created
        } else if lower.contains("merge") || lower.contains("update") {
            Relation::Updated
        } else {
            Relation::Mentioned
        };
        if relation == Relation::Created {
            if let Some(key) = created_pull_request(input, output) {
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

/// Strips a Codex `"server / "` or MCP `"mcp__server__"` prefix so server
/// words (`github-read-write`, `code-review`) and version suffixes (`__v2`)
/// are not misread as the tool's own name.
fn own_tool_name(name: &str) -> &str {
    let tool = name.split_once(" / ").map_or(name, |(_, tool)| tool);
    tool.strip_prefix("mcp__")
        .and_then(|rest| rest.split_once("__").map(|(_, tool)| tool))
        .unwrap_or(tool)
}

const READ_VERBS: &[&str] = &[
    "check",
    "count",
    "describe",
    "fetch",
    "find",
    "get",
    "has",
    "inspect",
    "is",
    "list",
    "lookup",
    "query",
    "read",
    "retrieve",
    "search",
    "show",
    "summarize",
    "view",
];

// Unambiguous action verbs that mutate state regardless of following nouns.
const IMPERATIVE_WRITE_VERBS: &[&str] = &[
    "add", "approve", "assign", "close", "create", "delete", "dismiss", "lock", "mark", "post",
    "publish", "remove", "reopen", "resolve", "set", "submit", "unlock", "write",
];

// Verbs that can also serve as noun modifiers (`merge_status`, `update_time`,
// `edit_history`, `comment_count`, `review_comments`, `reply_count`, `list_open`).
const CONTEXTUAL_WRITE_VERBS: &[&str] = &[
    "comment", "edit", "merge", "open", "reply", "review", "update",
];

const MODIFIED_NOUN_HEADS: &[&str] = &[
    "ability",
    "check",
    "checks",
    "comments",
    "count",
    "counts",
    "date",
    "detail",
    "details",
    "diff",
    "diffs",
    "edits",
    "event",
    "events",
    "history",
    "info",
    "list",
    "log",
    "logs",
    "mergeability",
    "metadata",
    "replies",
    "reviews",
    "state",
    "states",
    "status",
    "statuses",
    "summary",
    "thread",
    "threads",
    "time",
    "timestamp",
    "timestamps",
    "updates",
];

fn is_word_in(word: &str, list: &[&str]) -> bool {
    list.iter()
        .any(|candidate| word.eq_ignore_ascii_case(candidate))
}

fn is_conjunction(word: &str) -> bool {
    ["and", "or", "then"]
        .iter()
        .any(|conj| word.eq_ignore_ascii_case(conj))
}

fn is_write_verb_at(words: &[&str], index: usize) -> bool {
    let word = words[index];
    if is_word_in(word, IMPERATIVE_WRITE_VERBS) {
        return true;
    }
    if word.eq_ignore_ascii_case("request") {
        let is_pull_request = index > 0 && words[index - 1].eq_ignore_ascii_case("pull");
        return !is_pull_request;
    }
    if is_word_in(word, CONTEXTUAL_WRITE_VERBS) {
        let next = words.get(index + 1).copied();
        let used_as_noun_modifier = next.is_some_and(|head| is_word_in(head, MODIFIED_NOUN_HEADS));
        return !used_as_noun_modifier;
    }
    false
}

fn is_preposition(word: &str) -> bool {
    [
        "about", "after", "against", "as", "at", "between", "by", "for", "from", "in", "into",
        "of", "on", "onto", "to", "under", "with",
    ]
    .iter()
    .any(|prep| word.eq_ignore_ascii_case(prep))
}

/// Whether the forge tool `name` only looks something up, by its own verb
/// structure past any server prefix: `mcp__github__get_pull_request_comments`,
/// Codex's `github / get_pull_request`, `getPullRequestComments`,
/// `pullRequestRead`, `PRGetComments`, `pull_request_merge_status_get`, or
/// `GITHUB_GET_A_PULL_REQUEST`.
fn only_reads(name: &str) -> bool {
    let words: Vec<&str> = tool_words(own_tool_name(name)).collect();
    if words.is_empty() {
        return false;
    }

    // Coordinated compound tools (`find_and_update_pull_request`,
    // `get_pull_request_and_comment`, `get_pull_request_and_request_review`,
    // `read_and_review_pull_request`) are never pure reads when the token
    // immediately after `and`/`or`/`then` acts as a write verb, whereas
    // `get_pull_request_and_review_comments` or `..._and_merge_status` only
    // names another read noun phrase.
    for (index, word) in words.iter().enumerate() {
        if is_conjunction(word) && index + 1 < words.len() && is_write_verb_at(&words, index + 1) {
            return false;
        }
    }

    // Verb-first tools place their imperative verb before `pull`/`pullrequest`
    // (`get_pull_request_comment_reply`, `is_pull_request_merged`,
    // `GITHUB_CHECK_IF_A_PULL_REQUEST_HAS_BEEN_MERGED`, `PRGetComments`,
    // `review_pull_request_from_search`, `comment_on_pull_request_after_read`).
    let resource_start = words
        .iter()
        .position(|word| {
            ["pull", "pullrequest"]
                .iter()
                .any(|noun| word.eq_ignore_ascii_case(noun))
        })
        .unwrap_or(words.len());
    for index in 0..resource_start {
        if is_preposition(words[index]) {
            break;
        }
        if is_write_verb_at(&words, index) {
            return false;
        }
        if is_word_in(words[index], READ_VERBS) {
            return true;
        }
    }

    // Resource-first tools (`pullRequestRead`, `pull_request_review_get_by_id`,
    // `pull_request_reviews_for_user_list`, `pull_request_merge_status_get_v2_alpha`,
    // `pull_request_update_history_list`, `pull_request_view_update`,
    // `pull_request_mark_as_read`) put their verb after the `pull_request`
    // subject. Only strip trailing prepositional modifiers (`from_search`,
    // `after_read`, `as_read`, `by_id`) once an action verb has appeared so
    // `pull_request_reviews_for_user_list` keeps its trailing `list`.
    let after_subject = words[resource_start..]
        .iter()
        .position(|word| {
            !["pull", "pullrequest", "request"]
                .iter()
                .any(|noun| word.eq_ignore_ascii_case(noun))
        })
        .map_or(words.len(), |offset| resource_start + offset);
    let mut tail_end = words.len();
    let mut seen_verb = false;
    for (offset, word) in words[after_subject..].iter().enumerate() {
        if seen_verb && is_preposition(word) {
            tail_end = after_subject + offset;
            break;
        }
        let is_sub_resource_noun = ["comment", "comments", "review", "reviews"]
            .iter()
            .any(|noun| word.eq_ignore_ascii_case(noun));
        if !is_sub_resource_noun
            && (is_word_in(word, READ_VERBS)
                || is_word_in(word, IMPERATIVE_WRITE_VERBS)
                || is_write_verb_at(&words, after_subject + offset))
        {
            seen_verb = true;
        }
    }
    let action_slice = &words[after_subject..tail_end];

    // If `action_slice` starts with a transitive read verb (not `view`/`read`,
    // which also name nouns in `pull_request_view_update` / `pull_request_read_update`),
    // trailing contextual words like `reply` in `pull_request_get_comment_reply`
    // are noun objects rather than write verbs.
    let leading_transitive_read = action_slice.first().is_some_and(|word| {
        is_word_in(word, READ_VERBS)
            && !word.eq_ignore_ascii_case("read")
            && !word.eq_ignore_ascii_case("view")
    });

    let mut has_read = false;
    for index in 0..action_slice.len() {
        let word = action_slice[index];
        // In resource-first names like `pull_request_review_get_by_id` or
        // `pull_request_comment_get_by_id`, `review`/`comment` name the
        // sub-resource unless immediately followed by a conjunction (`and`/`or`/`then`).
        let followed_by_conj = action_slice
            .get(index + 1)
            .is_some_and(|next| is_conjunction(next));
        let sub_resource = !followed_by_conj
            && ["comment", "comments", "review", "reviews"]
                .iter()
                .any(|noun| word.eq_ignore_ascii_case(noun));
        if sub_resource {
            continue;
        }
        // `reply` after a `comment`/`review` sub-resource (e.g.
        // `pull_request_read_comment_reply`, `pull_request_comment_reply_get`,
        // `pull_request_review_reply_read`) is a noun when not joined by a
        // conjunction or `to`.
        let reply_noun = word.eq_ignore_ascii_case("reply")
            && index > 0
            && ["comment", "comments", "review", "reviews"]
                .iter()
                .any(|noun| action_slice[index - 1].eq_ignore_ascii_case(noun))
            && !followed_by_conj
            && !action_slice
                .get(index + 1)
                .is_some_and(|next| next.eq_ignore_ascii_case("to"));
        if reply_noun {
            continue;
        }
        if is_word_in(word, IMPERATIVE_WRITE_VERBS)
            || (!leading_transitive_read && is_write_verb_at(action_slice, index))
        {
            return false;
        }
        if is_word_in(word, READ_VERBS) {
            has_read = true;
        }
    }
    has_read
}

/// Splits a forge tool name into words across non-alphanumeric separators,
/// camelCase (`pullRequestRead` -> `pull`, `Request`, `Read`), and acronym
/// boundaries (`PRGetComments` -> `PR`, `Get`, `Comments`).
fn tool_words(tool: &str) -> impl Iterator<Item = &str> {
    tool.split(|letter: char| !letter.is_ascii_alphanumeric())
        .filter(|segment| !segment.is_empty())
        .flat_map(split_camel_and_acronym)
}

fn split_camel_and_acronym(segment: &str) -> impl Iterator<Item = &str> {
    let bytes = segment.as_bytes();
    let mut start = 0;
    let mut index = 1;
    std::iter::from_fn(move || {
        if start >= bytes.len() {
            return None;
        }
        while index < bytes.len() {
            let prev = bytes[index - 1];
            let curr = bytes[index];
            let next = bytes.get(index + 1).copied();
            let boundary = curr.is_ascii_uppercase()
                && (!prev.is_ascii_uppercase()
                    || next.is_some_and(|next| next.is_ascii_lowercase()));
            if boundary {
                let word = &segment[start..index];
                start = index;
                index += 1;
                return Some(word);
            }
            index += 1;
        }
        let word = &segment[start..];
        start = bytes.len();
        Some(word)
    })
}

/// Prose the user or an agent wrote, or a report delivered to the
/// conversation. Fenced and inline code are skipped for `#N`, where a number
/// is as likely a colour or a line as a pull request, and so is a count of
/// the message's own points (see [`scope::Scope::counts`]); URLs count
/// anywhere.
pub fn prose(text: &str) -> Vec<Signal> {
    let mut signals = pull_request_urls(text)
        .into_iter()
        .map(|key| signal(key_reference(&key), Relation::Mentioned))
        .chain(
            issue_urls(text)
                .into_iter()
                .map(|key| signal(Reference::Issue((&key).into()), Relation::Mentioned)),
        )
        .collect::<Vec<_>>();
    for line in outside_code(text) {
        hash_references(&line, &mut signals);
    }
    if signals
        .iter()
        .any(|signal| matches!(signal.reference, Reference::Number(_)))
    {
        let scope = scope::Scope::of(text, false);
        // A count of the message's own points names no pull request.
        signals.retain(
            |signal| !matches!(signal.reference, Reference::Number(number) if scope.counts(number)),
        );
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

/// Each reference once in each directory, with its strongest relation there.
fn dedupe(mut signals: Vec<Signal>) -> Vec<Signal> {
    signals.sort_by(|a, b| {
        a.reference
            .cmp(&b.reference)
            .then_with(|| a.directory.cmp(&b.directory))
            .then(a.relation.cmp(&b.relation))
    });
    signals.dedup_by(|later, earlier| {
        later.reference == earlier.reference && later.directory == earlier.directory
    });
    signals
}

fn program_name(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

fn command_words(mut words: &[String]) -> &[String] {
    // `env A=B git push`, `command git`, `exec gh`.
    while let Some((first, rest)) = words.split_first() {
        let assignment = first.split_once('=').is_some_and(|(name, _)| {
            !name.is_empty()
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        });
        if !assignment && !matches!(first.as_str(), "env" | "command" | "exec" | "time") {
            break;
        }
        words = rest;
    }
    words
}

/// What is known of the report a `git` command printed.
#[derive(Clone, Copy)]
struct Report<'a> {
    /// What the whole line printed.
    output: &'a str,
    /// What looks like Git's report in it is this command's or another's
    /// that did the same. Otherwise it may come from a file or a comment,
    /// and shows only what the command's own words bear out.
    alone: bool,
    /// See [`surely_ran`].
    ran: bool,
}

/// A `git` command's subcommand and its arguments, past the options before
/// it.
fn subcommand(args: &[String]) -> Option<(&String, &[String])> {
    let mut index = 0;
    while let Some(arg) = args.get(index) {
        match arg.as_str() {
            "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace" => index += 2,
            arg if arg.starts_with('-') => index += 1,
            _ => break,
        }
    }
    Some((args.get(index)?, &args[index + 1..]))
}

fn git(
    args: &[String],
    report: Report,
    succeeded: Option<bool>,
    directory: &Option<String>,
    signals: &mut Vec<Signal>,
) {
    let Some((subcommand, rest)) = subcommand(args) else {
        return;
    };
    let mut directory = directory.clone();
    let mut options = args[..args.len() - rest.len() - 1].iter();
    while let Some(option) = options.next() {
        match option.as_str() {
            "-C" => {
                if let Some(next) = options.next() {
                    directory = Some(entered(directory, next));
                }
            }
            "-c" | "--git-dir" | "--work-tree" | "--namespace" => {
                options.next();
            }
            _ => {}
        }
    }
    match subcommand.as_str() {
        "push" => push(rest, report, succeeded, directory, signals),
        "commit" => commit(rest, report, succeeded, directory, signals),
        "checkout" | "switch" => {
            if let Some(branch) = checkout_branch(rest) {
                signals.push(signal_in(
                    &directory,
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
                signals.push(signal_in(
                    &directory,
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

/// A commit is an edit of the branch it was made on, which it prints.
fn commit(
    args: &[String],
    report: Report,
    succeeded: Option<bool>,
    directory: Option<String>,
    signals: &mut Vec<Signal>,
) {
    let Report { output, alone, .. } = report;
    let mut committed = output
        .lines()
        .filter_map(committed_branch)
        .filter(|(_, subject)| alone || subjects(args).any(|own| own == *subject))
        .map(|(branch, _)| branch)
        .peekable();
    if committed.peek().is_some() {
        signals.extend(committed.map(|name| {
            let branch = Reference::Branch {
                repository: None,
                name: name.to_owned(),
            };
            signal_in(&directory, branch, Relation::Edited)
        }));
        return;
    }
    // Quiet or filtered output: only a commit that is known to have worked
    // says that there was one.
    if succeeded == Some(true)
        && !output.contains("nothing to commit")
        && !output.contains("added to commit")
        && !reports_failure(output)
        && !args.iter().any(|arg| arg == "--dry-run")
    {
        signals.push(signal(
            Reference::CurrentBranch { directory },
            Relation::Edited,
        ));
    }
}

/// The first line of each message `git commit` is given in its arguments.
fn subjects(args: &[String]) -> impl Iterator<Item = &str> {
    args.iter().enumerate().filter_map(|(index, arg)| {
        let message = if let Some(message) = arg.strip_prefix("--message=") {
            message
        } else if arg == "--message" {
            args.get(index + 1)?.as_str()
        } else {
            // Alone or after switches: `-m Fix`, `-am Fix`, `-mFix`.
            let flags = arg
                .strip_prefix('-')
                .filter(|flags| !flags.starts_with('-'))?;
            let (switches, message) = flags.split_once('m')?;
            if !switches.bytes().all(|flag| b"aqsnve".contains(&flag)) {
                return None;
            }
            if message.is_empty() {
                args.get(index + 1)?.as_str()
            } else {
                message
            }
        };
        let subject = message.lines().next()?.trim();
        (!subject.is_empty()).then_some(subject)
    })
}

/// The branch and subject in `[fix/login 1a2b3c4] Fix the login page`. A
/// detached head's commit is on none.
fn committed_branch(line: &str) -> Option<(&str, &str)> {
    let (summary, subject) = line.trim_start().strip_prefix('[')?.split_once(']')?;
    let (branch, commit) = summary.split_once(' ')?;
    let commit = commit.strip_prefix("(root-commit) ").unwrap_or(commit);
    let abbreviated = commit.len() >= 4 && commit.bytes().all(|byte| byte.is_ascii_hexdigit());
    (abbreviated && plausible_branch(branch)).then_some((branch, subject.trim()))
}

/// Whether a push only says what it would do.
fn only_tries(args: &[String]) -> bool {
    args.iter()
        .any(|arg| arg == "--dry-run" || has_switch(arg, 'n'))
}

/// The short options in one argument of a push, which may be given together,
/// as in `-fn`. What follows an `o` among them is its value, which is the next
/// argument where nothing does: that is what the second part says.
fn short_options(arg: &str) -> Option<(&str, bool)> {
    let flags = arg
        .strip_prefix('-')
        .filter(|rest| !rest.starts_with('-'))?;
    Some(match flags.split_once('o') {
        Some((flags, value)) => (flags, value.is_empty()),
        None => (flags, false),
    })
}

fn has_switch(arg: &str, option: char) -> bool {
    short_options(arg).is_some_and(|(flags, _)| flags.contains(option))
}

/// The branches a push's arguments name, `None` being the current one.
/// Empty if it pushes no branch, or not one that they name.
fn push_destinations(args: &[String]) -> Vec<Option<String>> {
    let mut positionals = Vec::new();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--delete" | "--tags" | "--mirror" | "--all" => return Vec::new(),
            arg if has_switch(arg, 'd') => return Vec::new(),
            "--repo" | "--push-option" | "--receive-pack" | "--exec" => {
                iter.next();
            }
            arg if short_options(arg).is_some_and(|(_, value_follows)| value_follows) => {
                iter.next();
            }
            arg if arg.starts_with('-') => {}
            arg => positionals.push(arg),
        }
    }
    let Some(refspecs) = positionals.get(1..).filter(|refspecs| !refspecs.is_empty()) else {
        return vec![None];
    };
    refspecs
        .iter()
        .map(|refspec| refspec.trim_start_matches('+'))
        // Nothing pushed to a branch deletes it.
        .filter(|refspec| refspec.len() <= 1 || !refspec.starts_with(':'))
        .filter_map(|refspec| {
            let destination = refspec.rsplit_once(':').map_or(refspec, |(_, to)| to);
            let destination = destination
                .strip_prefix("refs/heads/")
                .unwrap_or(destination);
            if matches!(destination, "HEAD" | "") {
                Some(None)
            } else {
                (plausible_branch(destination) && !destination.starts_with("refs/"))
                    .then(|| Some(destination.to_owned()))
            }
        })
        .collect()
}

fn push(
    args: &[String],
    report: Report,
    succeeded: Option<bool>,
    directory: Option<String>,
    signals: &mut Vec<Signal>,
) {
    if only_tries(args) {
        return;
    }
    let output = report.output;
    let reported = pushed_branches(output);
    if report.alone && !reported.is_empty() {
        for (repository, name) in reported {
            signals.push(signal_in(
                &directory,
                Reference::Branch {
                    repository: repository.as_ref().map(Into::into),
                    name,
                },
                Relation::Pushed,
            ));
        }
        return;
    }
    // Otherwise its arguments say what it pushed, once it is known to have
    // worked: by its status, by a report of just that branch, or, when it
    // sets the upstream, by saying so last, which is what is left of a
    // report cut to its end.
    let nothing_pushed = output_says_nothing_pushed(output);
    let worked = succeeded == Some(true) && !nothing_pushed;
    let tracks = args
        .iter()
        .any(|arg| matches!(arg.as_str(), "-u" | "--set-upstream"));
    let tracked = |name: Option<&str>| {
        tracks
            && !nothing_pushed
            && output.lines().any(|line| {
                line.trim()
                    .strip_prefix("branch '")
                    .and_then(|line| line.split_once("' set up to track "))
                    .is_some_and(|(branch, _)| report.alone || name == Some(branch))
            })
    };
    for destination in push_destinations(args) {
        let shown = match &destination {
            Some(name) => reported.iter().any(|(_, reported)| reported == name),
            // Whose report it is can't be told, but not that this pushed
            // something else.
            None => report.ran && !reported.is_empty() && !nothing_pushed,
        };
        if !(worked || shown || tracked(destination.as_deref())) {
            continue;
        }
        signals.push(match destination {
            Some(name) => signal_in(
                &directory,
                Reference::Branch {
                    repository: None,
                    name,
                },
                Relation::Pushed,
            ),
            None => signal(
                Reference::CurrentBranch {
                    directory: directory.clone(),
                },
                Relation::Pushed,
            ),
        });
    }
}

fn output_says_nothing_pushed(output: &str) -> bool {
    ["Everything up-to-date", "[rejected]", "[remote rejected]"]
        .iter()
        .any(|text| output.contains(text))
        || reports_failure(output)
}

/// Whether Git said in `output` that it gave up, as it does on a line of its
/// own even when it is quiet.
fn reports_failure(output: &str) -> bool {
    output.lines().map(str::trim_start).any(|line| {
        line.starts_with("fatal: ")
            || line.starts_with("error: ")
            || line.contains("failed to push some refs")
    })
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
            repository = cagents_repository::github::remote_repository_key(remote.trim());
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
    printed: Printed,
    succeeded: Option<bool>,
    directory: &Option<String>,
    signals: &mut Vec<Signal>,
) {
    let mut repository = None;
    let mut positionals = Vec::new();
    let mut dry_run = false;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if let Some(value) = arg
            .strip_prefix("--repo=")
            .or_else(|| arg.strip_prefix("-R").filter(|value| !value.is_empty()))
        {
            repository = repository_selector(value);
        } else if arg == "-R" || arg == "--repo" {
            repository = iter.next().and_then(|value| repository_selector(value));
        } else if matches!(arg.as_str(), "--dry-run" | "--dry-run=true") {
            dry_run = true;
        } else if arg.starts_with('-') {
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
            if dry_run {
                return;
            }
            signals.extend(created(printed, succeeded));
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
    signals.push(signal_in(directory, reference, relation));
}

/// The pull request `gh pr create` printed. It prints the address on a line
/// of its own, including when it reports that the branch already has a pull
/// request, and since 2.106 also a hint on stderr, before or after it, on how
/// to wait for that pull request.
///
/// An address inside other text is never the created one: a hint's, a body's
/// or a push's. An address on its own line is the created one if the command
/// printed last and it ends the output, or if the line names no other `gh`
/// and every hint names the same address. Only `gh` prints that hint, but its
/// other commands, such as `gh pr view`, print it too.
fn created(printed: Printed, succeeded: Option<bool>) -> Option<Signal> {
    let (before, url) = match printed {
        Printed::Last(output) => {
            let (output, reported_failure) = output_before_metadata(output);
            let (before, url) = split_last_line(output_before_hint(output));
            let failed = succeeded == Some(false) || reported_failure;
            if failed && !reports_existing(before) {
                return None;
            }
            (before, url)
        }
        // The exit status is another command's, but the hint shows that this
        // one got as far as having a pull request.
        Printed::Somewhere(output) => {
            let mut hinted = output.lines().filter_map(hinted_address);
            let url = hinted.next()?;
            // Another pull request's hint came from something else, such as
            // a log, and which of them is the created one is unknown.
            if hinted.any(|other| other != url) {
                return None;
            }
            let before = output.match_indices(url).find_map(|(start, _)| {
                let (before, after) = (&output[..start], &output[start + url.len()..]);
                let whole_line = (before.is_empty() || before.ends_with('\n'))
                    && (after.is_empty() || after.starts_with(['\r', '\n']));
                whole_line.then_some(before)
            })?;
            (before, url)
        }
        Printed::Unknown => return None,
    };
    let key = PullRequestKey::from_url(url.trim()).ok()?;
    let relation = if reports_existing(before) {
        Relation::CheckedOut
    } else {
        Relation::Created
    };
    Some(signal(key_reference(&key), relation))
}

/// Whether what `gh pr create` printed before an address says that the
/// branch already has that pull request.
fn reports_existing(before: &str) -> bool {
    before.trim_end().ends_with("already exists:")
}

/// The text before the last line, and that line.
fn split_last_line(text: &str) -> (&str, &str) {
    text.rsplit_once('\n').unwrap_or(("", text))
}

/// Remove a hint that ends the output: a `hint:` line and the indented lines
/// that continue it.
fn output_before_hint(output: &str) -> &str {
    let mut rest = output;
    loop {
        let (before, line) = split_last_line(rest);
        if line.starts_with("hint: ") {
            return before.trim_end();
        }
        if !line.starts_with("  ") || before.is_empty() {
            return output;
        }
        rest = before;
    }
}

/// The pull request a line of `gh`'s hint says how to wait for.
fn hinted_address(line: &str) -> Option<&str> {
    line.trim_start()
        .strip_prefix("gh event listen --resource ")?
        .split_whitespace()
        .next()
}

/// Remove provider framing after stdout and remember a reported exit failure.
fn output_before_metadata(mut output: &str) -> (&str, bool) {
    let mut failed = false;
    loop {
        output = output.trim_end();
        let reminder = [
            ("<usage>", "</usage>"),
            ("<system-reminder>", "</system-reminder>"),
        ]
        .into_iter()
        .find_map(|(start, end)| {
            let (body, _) = output.strip_suffix(end)?.rsplit_once(start)?;
            body.ends_with('\n').then_some(body)
        });
        if let Some(body) = reminder {
            output = body;
            continue;
        }
        let (body, line) = output.rsplit_once('\n').unwrap_or(("", output));
        let line = line.trim();
        if let Some(code) = line
            .strip_prefix("Process exited with code ")
            .or_else(|| line.strip_prefix("Exit code: "))
            .and_then(|code| code.parse::<i32>().ok())
        {
            failed |= code != 0;
        } else if !output_counter(line) {
            break;
        }
        output = body;
    }
    (output, failed)
}

fn output_counter(line: &str) -> bool {
    if let Some(time) = line.strip_prefix("Wall time: ") {
        return time
            .strip_suffix(" seconds")
            .or_else(|| time.strip_suffix('s'))
            .is_some_and(|number| {
                number
                    .parse::<f64>()
                    .is_ok_and(|value| value.is_finite() && value >= 0.0)
            });
    }
    line.strip_prefix("Original token count: ")
        .or_else(|| line.strip_prefix("Total output lines: "))
        .is_some_and(|count| count.parse::<u64>().is_ok())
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

/// `owner/repo#N` and `#N` in one line of prose, read as the chat reads a
/// reference (see [`scope::references_within`]), so every one it may link
/// is asked about: `**#12**`, `"#12"` and the second number of `#12–#14` as
/// well as `#12,` and `(#12)`.
fn hash_references(line: &str, signals: &mut Vec<Signal>) {
    for (_, reference) in scope::references_within(line, 0..line.len(), scope::MARKDOWN_DELIMITERS)
    {
        let number = reference.number;
        match reference.repository {
            None => signals.push(signal(Reference::Number(number), Relation::Mentioned)),
            Some((owner, name)) => {
                if let Ok(repository) = GitHubRepoKey::new("github.com", None, &*owner, &*name) {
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

/// The pull request a forge's tool says it created. Its `output` may repeat
/// the description, whose links are to others: the new one is the address the
/// output has for itself, or else the only one that `input` did not name.
fn created_pull_request(input: &str, output: &str) -> Option<PullRequestKey> {
    let own = |value: &serde_json::Value| {
        ["html_url", "url"]
            .iter()
            .find_map(|field| PullRequestKey::from_url(value.get(*field)?.as_str()?).ok())
    };
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(output)
        && let Some(key) = own(&value).or_else(|| own(value.get("pull_request")?))
    {
        return Some(key);
    }
    let named = pull_request_urls(input);
    let mut new = pull_request_urls(output)
        .into_iter()
        .filter(|key| !named.contains(key));
    let key = new.next()?;
    new.all(|other| other == key).then_some(key)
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

cagents::test_binary_setup!();
