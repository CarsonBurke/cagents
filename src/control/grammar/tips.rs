//! What a usage error says to run instead, where clap's own suggestion, by
//! spelling alone, would name nothing or the wrong command.

use clap::{
    Command, Error,
    error::{ContextKind, ContextValue, ErrorKind},
};
use std::ffi::OsString;

/// Words for one action, the commonest names first. A command that has one of
/// them is offered for another.
const SAME_ACTION: [&[&str]; 7] = [
    &[
        "spawn", "create", "open", "link", "add", "new", "start", "launch", "file", "make",
    ],
    &[
        "interrupt",
        "cancel",
        "close",
        "stop",
        "kill",
        "end",
        "abort",
        "terminate",
    ],
    &[
        "remove", "rm", "close", "discard", "unlink", "delete", "destroy",
    ],
    &["edit", "update", "set", "change", "modify", "configure"],
    &["send", "message", "tell", "prompt", "ask", "reply"],
    &["show", "info", "status", "get", "view", "describe", "read"],
    &["list", "ls", "phones", "all"],
];

/// Words that mean another command than [`SAME_ACTION`] finds beside them:
/// the commands they were typed after, the words, and what to run.
const ELSEWHERE: &[(&str, &[&str], &str)] = &[
    ("", &["status", "list"], "sessions"),
    ("", &["spawn", "start", "run"], "agent spawn"),
    ("", &["wait"], "agent wait"),
    ("", &["interrupt"], "agent interrupt"),
    ("", &["read", "show", "log", "logs"], "transcript"),
    ("", &["version"], "--version"),
    (
        "agent",
        &["log", "logs", "transcript", "history", "read"],
        "transcript",
    ),
    ("agent", &["resume", "reopen"], "resume"),
    ("agent", &["result", "output"], "agent status"),
    ("agent", &["model", "models"], "models"),
    ("account", &["usage", "status"], "account info"),
    ("account", &["use", "switch"], "account default"),
    ("account", &["model", "models"], "models"),
    ("provider", &["model", "models"], "models"),
    ("automation", &["start", "trigger"], "automation run-now"),
    ("automation", &["log", "logs"], "automation history"),
    ("chat", &["list", "ls", "status"], "sessions"),
    ("command", &["start"], "command run"),
    ("gh", &["pr", "checks"], "gh pr-status"),
    ("gh", &["issue"], "gh issue-status"),
    ("linear", &["show", "get", "view"], "linear issue"),
    ("terminal", &["output", "log", "logs"], "terminal snapshot"),
    ("terminal", &["send", "type"], "terminal write"),
    ("work comments", &["list", "ls", "show"], "work comments"),
    ("work steward", &["list", "ls", "show"], "work steward"),
];

/// `error`, from parsing `arguments`, with a command that does what they ask
/// where one is known, or that prints the ID they lack.
pub(super) fn with_tip(mut error: Error, grammar: &Command, arguments: &[OsString]) -> Error {
    let tip = match error.kind() {
        ErrorKind::InvalidSubcommand => {
            let Some(ContextValue::String(word)) = error.get(ContextKind::InvalidSubcommand) else {
                return error;
            };
            let (command, path) = reached(grammar, arguments);
            match instead(command, &path, word) {
                found if found.is_empty() => return error,
                found => {
                    error.remove(ContextKind::SuggestedSubcommand);
                    let commands: Vec<_> = found
                        .iter()
                        .map(|command| format!("`cagents {command}`"))
                        .collect();
                    format!("use {}", commands.join(" or "))
                }
            }
        }
        ErrorKind::ValueValidation => {
            let (Some(ContextValue::String(argument)), Some(ContextValue::String(value))) = (
                error.get(ContextKind::InvalidArg),
                error.get(ContextKind::InvalidValue),
            ) else {
                return error;
            };
            // Clap keeps what refused the value only as text.
            let Err(refusal) = uuid::Uuid::parse_str(value) else {
                return error;
            };
            if !error.to_string().contains(&refusal.to_string()) {
                return error;
            }
            let (_, path) = reached(grammar, arguments);
            match listing(grammar, &path, argument) {
                Some(command) => {
                    format!("it takes the whole ID, as `cagents {command}` prints it")
                }
                None => "it takes the whole ID".to_owned(),
            }
        }
        _ => return error,
    };
    error.insert(
        ContextKind::Suggested,
        ContextValue::StyledStrs(vec![tip.into()]),
    );
    error
}

/// The command that `arguments` reach and its path below `cagents`, whether
/// or not they ask for its help.
fn reached<'a>(grammar: &'a Command, arguments: &[OsString]) -> (&'a Command, Vec<&'a str>) {
    let mut command = grammar;
    let mut path = Vec::new();
    for argument in arguments.iter().skip(1) {
        if argument == "help" {
            continue;
        }
        if let Some(next) = command.find_subcommand(argument) {
            command = next;
            path.push(next.get_name());
        }
    }
    (command, path)
}

/// The commands, below `cagents`, that do what `word` asks of `command`.
fn instead(command: &Command, path: &[&str], word: &str) -> Vec<String> {
    let word = word.to_ascii_lowercase();
    let path = path.join(" ");
    let below = |name: &str| format!("{path} {name}").trim().to_owned();
    if let Some((.., other)) = ELSEWHERE
        .iter()
        .find(|(after, words, _)| *after == path && words.contains(&word.as_str()))
    {
        return vec![(*other).to_owned()];
    }
    // `cagents agents` for `cagents agent`, and `cagents command` for
    // `cagents commands`.
    let plural = format!("{word}s");
    let number = command.get_subcommands().find(|subcommand| {
        let name = subcommand.get_name();
        !subcommand.is_hide_set() && (word.strip_suffix('s') == Some(name) || plural == name)
    });
    if let Some(subcommand) = number {
        return vec![below(subcommand.get_name())];
    }
    let known = |words: &[&str]| -> Vec<String> {
        words
            .iter()
            .filter(|name| {
                command
                    .find_subcommand(name)
                    .is_some_and(|found| !found.is_hide_set() && found.get_name() == **name)
            })
            .take(2)
            .map(|name| below(name))
            .collect()
    };
    let mut asked = false;
    for words in SAME_ACTION {
        // One that shows nothing by itself may still list, and the reverse.
        let reading = words.contains(&"show") || words.contains(&"list");
        if words.contains(&word.as_str()) || asked && reading {
            let found = known(words);
            if !found.is_empty() {
                return found;
            }
            asked |= reading;
        }
    }
    if asked {
        known(&["status"])
    } else {
        Vec::new()
    }
}

/// The listing that prints the IDs `argument` of the command at `path` takes.
fn listing(grammar: &Command, path: &[&str], argument: &str) -> Option<String> {
    let argument = argument.to_ascii_lowercase();
    let named = [
        ("firing", "automation history"),
        ("session", "sessions --json --fields id"),
    ];
    if let Some((_, command)) = named.iter().find(|(name, _)| argument.contains(name)) {
        return Some((*command).to_owned());
    }
    // An option's ID is seldom of what the command itself manages.
    if argument.starts_with('-') {
        return None;
    }
    let (verb, parents) = path.split_last()?;
    let lists = match *verb {
        "proposals" | "approve" | "decline" | "reject" => "proposals",
        _ => "list",
    };
    let parent = parents
        .iter()
        .try_fold(grammar, |command, name| command.find_subcommand(name))?;
    parent
        .find_subcommand(lists)
        .map(|_| format!("{} {lists}", parents.join(" ")))
}

#[cfg(test)]
mod tests {
    use super::super::Cli;

    fn refusal(arguments: &str) -> String {
        let error = Cli::parse_arguments(["cagents"].into_iter().chain(arguments.split(' ')))
            .expect_err(arguments);
        assert_eq!(error.exit_code(), 2, "{arguments}");
        error.to_string()
    }

    #[test]
    fn a_command_by_another_name_is_answered_with_the_one_that_exists() {
        for (typed, tip) in [
            ("agent launch", "`cagents agent spawn`"),
            ("--json agent launch", "`cagents agent spawn`"),
            ("agent help launch", "`cagents agent spawn`"),
            (
                "agent stop",
                "`cagents agent interrupt` or `cagents agent close`",
            ),
            ("agent show", "`cagents agent status`"),
            ("agent logs", "`cagents transcript`"),
            ("agent models", "`cagents models`"),
            ("account models", "`cagents models`"),
            ("provider models", "`cagents models`"),
            ("daemons", "`cagents daemon`"),
            ("status", "`cagents sessions`"),
            ("account usage", "`cagents account info`"),
            ("channel add", "`cagents channel spawn`"),
            ("channel show", "`cagents channel list`"),
            ("candidates file", "`cagents candidates create`"),
            ("pane show", "`cagents pane list`"),
            ("terminal launch", "`cagents terminal spawn`"),
            ("terminal logs", "`cagents terminal snapshot`"),
            ("project add", "`cagents project open`"),
            ("mobile status", "`cagents mobile phones`"),
            ("work delete", "`cagents work rm`"),
            ("work comments list", "`cagents work comments`"),
        ] {
            let error = refusal(typed);
            assert!(
                error.contains(&format!("\n  tip: use {tip}\n")),
                "{typed}: {error}"
            );
            assert!(!error.contains("similar"), "{typed}: {error}");
        }
        // A slip of the fingers is still answered by spelling.
        let slip = refusal("agent spwan");
        assert!(
            slip.contains("'spawn'") && !slip.contains("tip: use"),
            "{slip}"
        );
        assert!(!refusal("agent frobnicate").contains("tip: use"));
    }

    /// The names agents try most run what they mean.
    #[test]
    fn a_common_guess_runs_the_command_it_means() {
        for (typed, command) in [
            ("message peer hi", "send peer hi"),
            ("session --all", "sessions --all"),
            ("accounts list", "account list"),
            (
                "agent start --file task.md",
                "agent spawn --prompt-file task.md",
            ),
            (
                "agent send peer --file -",
                "agent send peer --prompt-file -",
            ),
            ("channel create --title Side", "channel spawn --title Side"),
            ("terminal start", "terminal spawn"),
            ("terminal read 1a2b", "terminal snapshot 1a2b"),
            ("model list", "models list"),
            ("model neon", "models neon"),
            // Top-level plural/singular aliases
            ("devices list", "device list"),
            ("devices ls", "device list"),
            ("agents list", "agent list"),
            ("agents ls", "agent list"),
            ("providers status", "provider status"),
            ("providers list", "provider status"),
            ("providers ls", "provider status"),
            ("commands list", "command list"),
            ("commands ls", "command list"),
            ("panes list", "pane list"),
            ("panes ls", "pane list"),
            ("browsers list", "browser list"),
            ("browsers ls", "browser list"),
            (
                "artifacts rm 00000000-0000-4000-8000-000000000001",
                "artifact remove 00000000-0000-4000-8000-000000000001",
            ),
            ("candidate list", "candidates list"),
            ("candidate ls", "candidates list"),
            // Verb aliases across domains
            ("project ls", "project list"),
            ("channel ls", "channel list"),
            ("terminal ls", "terminal list"),
            ("account ls", "account list"),
            ("automation ls", "automation list"),
            ("bot ls", "automation list"),
            ("linear ls", "linear list"),
            ("linear team ls", "linear team list"),
            ("linear project ls", "linear project list"),
            ("chat image-assets ls", "chat image-assets list"),
            ("mobile list", "mobile phones"),
            ("mobile ls", "mobile phones"),
            ("account rm plan1 --yes", "account remove plan1 --yes"),
            (
                "automation rm 00000000-0000-4000-8000-000000000001 --revision 1",
                "automation remove 00000000-0000-4000-8000-000000000001 --revision 1",
            ),
            (
                "command rm review --revision 1",
                "command remove review --revision 1",
            ),
            ("mobile rm phone1", "mobile remove phone1"),
            ("work comments rm 1a2b", "work comments remove 1a2b"),
            ("work steward rm fix/login", "work steward remove fix/login"),
            (
                "chat image-assets rm 00000000-0000-4000-8000-000000000001 --sha256 abc",
                "chat image-assets remove 00000000-0000-4000-8000-000000000001 --sha256 abc",
            ),
            ("linear key rm", "linear key remove"),
            (
                "linear label rm --current bug",
                "linear label remove --current bug",
            ),
            (
                "linear relation rm 00000000-0000-4000-8000-000000000001",
                "linear relation remove 00000000-0000-4000-8000-000000000001",
            ),
            // Cross-aliased proposal rejection
            (
                "automation reject 00000000-0000-4000-8000-000000000001 --revision 1",
                "automation decline 00000000-0000-4000-8000-000000000001 --revision 1",
            ),
            (
                "bot reject 00000000-0000-4000-8000-000000000001 --revision 1",
                "automation decline 00000000-0000-4000-8000-000000000001 --revision 1",
            ),
            (
                "command decline 00000000-0000-4000-8000-000000000001 --revision 1",
                "command reject 00000000-0000-4000-8000-000000000001 --revision 1",
            ),
        ] {
            let parsed = |arguments: &str| {
                let words = ["cagents"].into_iter().chain(arguments.split(' '));
                format!("{:?}", Cli::parse_arguments(words).expect(arguments))
            };
            assert_eq!(parsed(typed), parsed(command), "{typed}");
        }
    }

    /// Every command a tip can name parses as far as its own arguments.
    #[test]
    fn tips_name_commands_that_exist() {
        let grammar = Cli::grammar();
        for (after, _, command) in super::ELSEWHERE {
            for path in [after, command] {
                if path.starts_with('-') || path.is_empty() {
                    continue;
                }
                let found = path
                    .split(' ')
                    .try_fold(&grammar, |command, name| command.find_subcommand(name));
                assert!(found.is_some_and(|found| !found.is_hide_set()), "{path}");
            }
        }
    }

    #[test]
    fn a_shortened_id_is_answered_with_what_prints_the_whole_one() {
        for (typed, listing) in [
            ("automation show 1a2b", "automation list"),
            ("automation run 1a2b", "automation history"),
            ("automation proposals 1a2b", "automation proposals"),
            (
                "automation approve 1a2b --revision 1",
                "automation proposals",
            ),
            ("command reject 1a2b --revision 1", "command proposals"),
        ] {
            let error = refusal(typed);
            let tip = format!("tip: it takes the whole ID, as `cagents {listing}` prints it");
            assert!(error.contains(&tip), "{typed}: {error}");
        }
        assert!(!refusal("agent wait x --timeout 0").contains("whole ID"));
    }
}
