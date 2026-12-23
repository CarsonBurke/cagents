//! What a Codex approval's terms say, in words.
//!
//! Each shape is read whole or not at all: terms this version doesn't know,
//! or knows only part of, read as Codex sent them, so a person never agrees
//! to something the request leaves unsaid.

use super::*;
use serde::Deserialize;

/// The most characters of a remembered rule its label shows. The terms under
/// the answers have all of it.
const NAMED_RULE_CHARS: usize = 40;

/// The answers to a request, no two with the same label.
pub(super) fn choices<'a>(
    decisions: impl IntoIterator<Item = (&'a String, &'a Value)>,
) -> Vec<Choice> {
    let mut choices: Vec<_> = decisions
        .into_iter()
        .map(|(id, value)| Choice {
            id: id.clone(),
            label: decision_label(id, value),
            description: decision_terms(id, value),
        })
        .collect();
    // Two long rules can share both the ends their labels show, and a rule
    // this version can't read has no name to show.
    let labels: Vec<_> = choices.iter().map(|choice| choice.label.clone()).collect();
    for (index, choice) in choices.iter_mut().enumerate() {
        let same = |labels: &[String]| {
            labels
                .iter()
                .filter(|label| **label == choice.label)
                .count()
        };
        if same(&labels) > 1 {
            choice.label = format!("{} ({})", labels[index], same(&labels[..=index]));
        }
    }
    choices
}

/// What a decision is called.
fn decision_label(id: &str, value: &Value) -> String {
    // A decision with terms is an object keyed by its name.
    let mut names = value.as_object().into_iter().flatten().map(|(key, _)| key);
    let name = match (value.as_str(), names.next(), names.next()) {
        (Some(name), ..) => name,
        (None, Some(name), None) => name,
        // Several terms have no name of their own, so they are named by what
        // they hold, unless the adapter named the decision itself.
        (None, Some(first), Some(second)) if offered(id) => {
            return [words(first), words(second)]
                .into_iter()
                .chain(names.map(|name| words(name)))
                .collect::<Vec<_>>()
                .join(", ");
        }
        _ => id,
    };
    match name {
        "accept" => "Allow once",
        "acceptForSession" => "Allow for session",
        "decline" | "deny" => "Deny",
        "cancel" => "Deny and cancel",
        "grant-turn" => "Grant for this turn",
        "grant-session" => "Grant for session",
        "submit" => "Submit answers",
        "acceptWithExecpolicyAmendment" => {
            return match command_rule(value) {
                Some(command) => {
                    format!(
                        "{} {}",
                        chat::ALLOW_AND_REMEMBER,
                        shortened_middle(&command)
                    )
                }
                None => chat::ALLOW_AND_REMEMBER.into(),
            };
        }
        "applyNetworkPolicyAmendment" => {
            return match network_rule(value) {
                Some(NetworkRule { host, action }) => {
                    let remember = match action {
                        NetworkAction::Allow => chat::ALLOW_AND_REMEMBER,
                        NetworkAction::Deny => chat::DENY_AND_REMEMBER,
                    };
                    format!("{remember} {}", shortened_start(&host))
                }
                None => words(name),
            };
        }
        // A decision this version doesn't know is named by its own words:
        // `{"acceptWithFilePolicy": …}` is offered as Accept with file
        // policy.
        other => return words(other),
    }
    .into()
}

/// `text` with its middle left out where it is long: a command's program is at
/// its start, and what it acts on is usually at its end.
fn shortened_middle(text: &str) -> String {
    let count = text.chars().count();
    if count <= NAMED_RULE_CHARS {
        return text.into();
    }
    let tail = (NAMED_RULE_CHARS - 1) / 2;
    text.chars()
        .take(NAMED_RULE_CHARS - 1 - tail)
        .chain(std::iter::once('…'))
        .chain(text.chars().skip(count - tail))
        .collect()
}

/// `host` with its start left out where it is long: its end says whose it is.
fn shortened_start(host: &str) -> String {
    let count = host.chars().count();
    if count <= NAMED_RULE_CHARS {
        return host.into();
    }
    std::iter::once('…')
        .chain(host.chars().skip(count - (NAMED_RULE_CHARS - 1)))
        .collect()
}

/// Whether a decision is one Codex offered, known here by its place among
/// them, rather than one the adapter offers of its own.
fn offered(id: &str) -> bool {
    id.starts_with("decision-")
}

/// What a decision Codex offers does beyond answering this request; empty for
/// one that only answers it. The adapter's own decisions grant what the
/// request itself lists, for as long as their labels say.
pub(super) fn decision_terms(id: &str, value: &Value) -> String {
    let Some(decision) = value.as_object().filter(|_| offered(id)) else {
        return String::new();
    };
    if let Some(command) = command_rule(value) {
        return format!("Remembers commands starting with: {command}");
    }
    if let Some(NetworkRule { host, action }) = network_rule(value) {
        return match action {
            NetworkAction::Allow => format!("Remembers to allow network access to {host}"),
            NetworkAction::Deny => format!("Remembers to refuse network access to {host}"),
        };
    }
    match decision.values().next() {
        Some(terms) if decision.len() == 1 => crate::chat::readable::value(terms),
        _ => crate::chat::readable::value(value),
    }
}

/// What a command approval asks for beyond its command and where it runs,
/// each on a line of its own.
pub(super) fn approval_details(details: serde_json::Map<String, Value>) -> String {
    details
        .into_iter()
        .map(|(key, value)| match key.as_str() {
            "networkApprovalContext" => NetworkAccess::deserialize(&value)
                .ok()
                .filter(|access| one_line(&access.host))
                .map_or_else(
                    || raw(&key, &value),
                    |access| {
                        format!(
                            "Network access: {} over {}",
                            access.host,
                            access.protocol.name()
                        )
                    },
                ),
            "additionalPermissions" => {
                format!("Additional permissions:\n{}", permissions_in_words(&value))
            }
            "environmentId" if value.as_str().is_some_and(one_line) => format!(
                "Runs in environment: {}",
                value.as_str().unwrap_or_default()
            ),
            "kind" if value == "writeStdin" => {
                "Sends this as input to a command that is already running".into()
            }
            "kind" if value == "humanCommand" => {
                "Managed checkpoint: a person has to decide each time".into()
            }
            _ => raw(&key, &value),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// A permission profile Codex asks for, each permission on a line of its own.
pub(super) fn permissions_in_words(value: &Value) -> String {
    Profile::deserialize(value)
        .ok()
        .map(Profile::lines)
        .filter(|lines| !lines.is_empty() && lines.iter().all(|line| one_line(line)))
        .map_or_else(
            || crate::chat::readable::value(value),
            |lines| lines.join("\n"),
        )
}

/// Whether `text` stays on the line it is written into and shows all it holds.
/// A name that breaks out of its line, turns it around or hides part of itself
/// could pass for other terms, so it reads as Codex sent it.
fn one_line(text: &str) -> bool {
    !text.chars().any(|c| {
        c.is_control()
            || crate::notifications::presentation::hides(c)
            || matches!(c, '\u{2028}' | '\u{2029}')
    })
}

/// A detail this version has no words for, under its own name.
fn raw(key: &str, value: &Value) -> String {
    crate::chat::readable::value(&json!({ key: value }))
}

/// A camelCase protocol name as words: `acceptForSession` reads as Accept
/// for session.
fn words(name: &str) -> String {
    let mut words = String::with_capacity(name.len() + 4);
    for (index, c) in name.chars().enumerate() {
        if index == 0 {
            words.extend(c.to_uppercase());
        } else if c.is_uppercase() {
            words.push(' ');
            words.extend(c.to_lowercase());
        } else {
            words.push(c);
        }
    }
    words
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rule {
    #[serde(rename = "acceptWithExecpolicyAmendment")]
    accept: Prefix,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Prefix {
    #[serde(rename = "execpolicy_amendment")]
    command: Vec<String>,
}

/// The start of every command a decision would remember to allow, as it would
/// be typed.
fn command_rule(value: &Value) -> Option<String> {
    let Rule {
        accept: Prefix { command },
    } = Rule::deserialize(value).ok()?;
    (!command.is_empty() && command.iter().all(|word| one_line(word))).then(|| {
        command
            .iter()
            .map(|word| crate::pull_request_signals::shell_quote(word))
            .collect::<Vec<_>>()
            .join(" ")
    })
}

fn network_rule(value: &Value) -> Option<NetworkRule> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Decision {
        #[serde(rename = "applyNetworkPolicyAmendment")]
        apply: Amendment,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Amendment {
        #[serde(rename = "network_policy_amendment")]
        rule: NetworkRule,
    }
    Decision::deserialize(value)
        .ok()
        .map(|decision| decision.apply.rule)
        .filter(|rule| one_line(&rule.host))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NetworkRule {
    host: String,
    action: NetworkAction,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum NetworkAction {
    Allow,
    Deny,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NetworkAccess {
    host: String,
    protocol: NetworkProtocol,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
enum NetworkProtocol {
    Http,
    Https,
    Socks5Tcp,
    Socks5Udp,
}

impl NetworkProtocol {
    fn name(self) -> &'static str {
        match self {
            Self::Http => "HTTP",
            Self::Https => "HTTPS",
            Self::Socks5Tcp => "SOCKS5 (TCP)",
            Self::Socks5Udp => "SOCKS5 (UDP)",
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Profile {
    file_system: Option<FileSystem>,
    network: Option<Network>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Network {
    enabled: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct FileSystem {
    entries: Option<Vec<Entry>>,
    glob_scan_max_depth: Option<u64>,
    read: Option<Vec<String>>,
    write: Option<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    access: Access,
    path: Place,
}

#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "lowercase")]
enum Access {
    Read,
    Write,
    Deny,
}

impl Access {
    fn to(self, place: &str) -> String {
        match self {
            Self::Read => format!("Read {place}"),
            Self::Write => format!("Write {place}"),
            Self::Deny => format!("No access to {place}"),
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Place {
    Path { path: String },
    GlobPattern { pattern: String },
    Special { value: Special },
}

/// The places Codex names rather than spells out. Its `unknown` and `minimal`
/// ones have no plain meaning here, so a profile with one reads as sent.
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Special {
    Root {},
    ProjectRoots { subpath: Option<String> },
    Tmpdir {},
    SlashTmp {},
}

impl Place {
    fn name(self) -> String {
        match self {
            Self::Path { path } => path,
            Self::GlobPattern { pattern } => format!("files matching {pattern}"),
            Self::Special { value } => match value {
                Special::Root {} => "the whole file system".into(),
                Special::ProjectRoots { subpath: None } => "the project folder".into(),
                Special::ProjectRoots {
                    subpath: Some(subpath),
                } => format!("{subpath} in the project folder"),
                Special::Tmpdir {} => "the temporary folder".into(),
                Special::SlashTmp {} => "/tmp".into(),
            },
        }
    }
}

impl Profile {
    fn lines(self) -> Vec<String> {
        let mut lines = Vec::new();
        match self.network.and_then(|network| network.enabled) {
            Some(true) => lines.push("Use the network".into()),
            Some(false) => lines.push("No network access".into()),
            None => {}
        }
        let Some(files) = self.file_system else {
            return lines;
        };
        for (access, paths) in [(Access::Read, files.read), (Access::Write, files.write)] {
            lines.extend(paths.into_iter().flatten().map(|path| access.to(&path)));
        }
        lines.extend(
            files
                .entries
                .into_iter()
                .flatten()
                .map(|entry| entry.access.to(&entry.path.name())),
        );
        if let Some(depth) = files.glob_scan_max_depth {
            lines.push(format!("Patterns match up to {depth} folders deep"));
        }
        lines
    }
}
