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

/// What a request asks for, which says what its lasting answers cover.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Asked {
    /// To run a command.
    Command,
    /// To change this many files; none when Codex didn't say which.
    Files(usize),
    /// To change files, and to write anywhere in a folder from then on.
    Folder,
    /// Network access, permissions or input for a running command.
    Other,
    /// To fill in a form, or to answer questions.
    Form,
    /// To finish something on a web page.
    Page,
}

/// Answers that approve an MCP tool's call and its later ones, by what Codex
/// calls how long that lasts. Their IDs are the adapter's own.
const LASTING_TOOL_APPROVALS: [(&str, &str); 2] = [
    (chat::ALLOW_TOOL_IN_CHAT, "session"),
    (chat::ALLOW_TOOL_ALWAYS, "always"),
];

/// Whether a form's `_meta` says that it asks to approve an MCP tool's call.
/// Codex says so of its own forms, and a server can of one it sends itself.
pub(super) fn asks_for_tool(meta: &Value) -> bool {
    meta["codex_approval_kind"] == "mcp_tool_call"
}

/// Codex runs the person's connectors as one MCP server of its own.
const CONNECTORS: &str = "codex_apps";

/// A name or a sentence Codex passes on, on one line, so no part of it can
/// pass for a line of cagents' own. `None` when it says nothing.
fn passed_on(value: &Value) -> Option<String> {
    let words: Vec<_> = value.as_str()?.split_whitespace().collect();
    (!words.is_empty()).then(|| words.join(" "))
}

/// What lists and notices call a form that asks to approve an MCP tool's call.
pub(super) fn tool_title(params: &Value) -> String {
    passed_on(&params["_meta"]["tool_name"]).map_or_else(
        || "MCP tool approval".into(),
        |tool| format!("MCP tool {tool}"),
    )
}

/// What a form by which `agent` asks to approve an MCP tool's call asks, as
/// `subject`'s parts and, returned, in one text: its own words, whose tool it
/// is and what the tool would be given. Codex names the server, so that says
/// whose request this is whatever the server's own words say.
pub(super) fn tool_call(params: &Value, agent: &str, subject: &mut chat::Subject) -> String {
    let meta = &params["_meta"];
    subject.heading = format!("{agent} wants to use an MCP tool");
    subject.reason = params["message"].as_str().unwrap_or_default().trim().into();
    let mut description = passed_on(&params["message"]).unwrap_or_default();
    let mut missing = Vec::new();
    match passed_on(&meta["tool_name"]) {
        Some(tool) => {
            description.push_str(&format!("\nTool: {tool}"));
            subject.detail("Tool", tool);
        }
        None => missing.push("which tool this is"),
    }
    if params["serverName"] == CONNECTORS {
        match passed_on(&meta["connector_name"]) {
            Some(connector) => {
                description.push_str(&format!("\nConnector: {connector}"));
                subject.detail("Connector", connector);
            }
            None => missing.push("which connector this is for"),
        }
    } else {
        match passed_on(&params["serverName"]) {
            Some(server) => {
                description.push_str(&format!("\nAsked for by the MCP server {server}."));
                subject.detail("MCP server", server);
            }
            None => missing.push("which MCP server this is for"),
        }
    }
    let input = &meta["tool_params"];
    // It leaves the input out of a call without any, and so may a version
    // that doesn't send it.
    if input.is_null() {
        missing.push("what the tool would be given");
    }
    if !missing.is_empty() {
        subject.unshown = missing
            .iter()
            .map(|what| format!("Codex didn\u{2019}t say {what}."))
            .collect::<Vec<_>>()
            .join(" ");
        description.push_str(&format!("\n{}", subject.unshown));
    }
    // A surface sets the text up to the first fence as prose and the rest as
    // it is, so none of these words may open the input's early.
    let mut description = description.replace("```", "'''");
    if input.is_null() {
        return description;
    }
    let json = input.to_string();
    if crate::chat::readable::is_empty(&json) {
        subject.notes.push("The tool is given no input.".into());
        return description;
    }
    subject.literal = crate::chat::readable::value(input);
    // A lone command reads as the command, which can be blank.
    if subject.literal.trim().is_empty() {
        subject.literal = json;
    }
    description.push_str(&format!(
        "\n\n```text\n{}\n```",
        subject.literal.trim_end_matches('\n')
    ));
    description
}

/// The lasting answers Codex offers to a form, given its `_meta`: none unless
/// it asks to approve an MCP tool's call.
pub(super) fn lasting_tool_approvals(meta: &Value) -> impl Iterator<Item = (String, Value)> {
    let offers = |persist: &str| {
        asks_for_tool(meta)
            && match &meta["persist"] {
                Value::Array(offered) => offered.iter().any(|one| one == persist),
                offered => offered == persist,
            }
    };
    LASTING_TOOL_APPROVALS
        .into_iter()
        .filter(move |(_, persist)| offers(persist))
        .map(|(id, _)| (id.to_owned(), id.into()))
}

/// How long the answer `id` to an MCP tool's call lasts, as Codex reads it, or
/// None for one that answers that call alone.
pub(super) fn persistence(id: &str) -> Option<&'static str> {
    LASTING_TOOL_APPROVALS
        .into_iter()
        .find(|(known, _)| *known == id)
        .map(|(_, persist)| persist)
}

/// The answers to a request, no two with the same label.
pub(super) fn choices<'a>(
    asked: Asked,
    decisions: impl IntoIterator<Item = (&'a String, &'a Value)>,
) -> Vec<Choice> {
    let mut choices: Vec<_> = decisions
        .into_iter()
        .map(|(id, value)| Choice {
            id: id.clone(),
            label: decision_label(asked, id, value),
            description: decision_terms(asked, id, value),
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
fn decision_label(asked: Asked, id: &str, value: &Value) -> String {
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
        "accept" if asked == Asked::Folder => "Allow this folder in this chat",
        "accept" if asked == Asked::Page => "Submit",
        "accept" => chat::subject::ALLOW_ONCE,
        chat::ALLOW_TOOL_IN_CHAT => "Allow in this chat",
        chat::ALLOW_TOOL_ALWAYS => chat::ALLOW_AND_REMEMBER,
        "acceptForSession" => {
            return match asked {
                Asked::Files(1) => "Allow this file in this chat".into(),
                Asked::Files(count @ 2..) => format!("Allow these {count} files in this chat"),
                _ => "Allow in this chat".into(),
            };
        }
        "decline" if asked == Asked::Page => "Decline",
        "decline" | "deny" => chat::subject::DENY,
        "cancel" if asked == Asked::Page => "Cancel",
        "cancel" if asked == Asked::Form => "Deny and cancel",
        "cancel" => chat::subject::DENY_AND_STOP,
        "grant-turn" => "Allow for this turn",
        "grant-session" => "Allow in this chat",
        "submit" => "Submit answers",
        "acceptWithExecpolicyAmendment" => {
            return match command_rule(value) {
                Some(command) => {
                    format!(
                        "{} \u{201c}{}\u{201d}",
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

/// Where Codex keeps a rule it saves for good, which is also where it can be
/// taken back: Codex appends it to this file in the account's folder and reads
/// that file as each chat starts. The `rules` folder may be shared with other
/// accounts through a link, or be this account's alone.
const TAKE_BACK: &str = "in this chat and every new one on this Codex account, and on any other account \
     that shares its rules. \
     To take it back, remove it from rules/default.rules in the account's Codex folder.";

/// What a decision does beyond answering this request, how long that lasts
/// and where it applies; empty for one that only answers it. One that isn't
/// known says so.
fn decision_terms(asked: Asked, id: &str, value: &Value) -> String {
    match (id, value.as_str()) {
        (_, Some("accept")) if asked == Asked::Folder => {
            return chat::subject::ACCEPTS_FOLDER.into();
        }
        ("grant-turn", _) => {
            return "Codex keeps this access until it finishes this turn.".into();
        }
        (chat::ALLOW_TOOL_IN_CHAT, _) => {
            return "Allows any further call of this tool until this chat closes.".into();
        }
        (chat::ALLOW_TOOL_ALWAYS, _) => {
            return "Allows any further call of this tool, in this chat and new ones, and on any \
                    other account that shares this Codex configuration. To take it back, remove the \
                    tool\u{2019}s approval_mode from the Codex config.toml that sets up its \
                    server."
                .into();
        }
        ("grant-session", _) => {
            return "Codex keeps this access until this chat closes.".into();
        }
        (_, Some("acceptForSession")) => {
            return match asked {
                Asked::Command => "Allows this exact command again until this chat closes.",
                Asked::Files(1) => "Allows any further change to this file until this chat closes.",
                Asked::Files(2..) => {
                    "Allows any further change to these files until this chat closes."
                }
                Asked::Files(_) => {
                    "Allows any further change to the same files until this chat closes. \
                     Codex didn't say which files those are."
                }
                Asked::Folder => {
                    "Allows any further change to these files, and may allow any change in that \
                     folder, until this chat closes."
                }
                Asked::Other | Asked::Form | Asked::Page => {
                    "Allows the same request again until this chat closes."
                }
            }
            .into();
        }
        _ => {}
    }
    if !offered(id) || matches!(value.as_str(), Some("accept" | "decline" | "cancel")) {
        return String::new();
    }
    let Some(decision) = value.as_object() else {
        return chat::subject::UNKNOWN_ANSWER.into();
    };
    if let Some(command) = command_rule(value) {
        // Codex runs a command its rules allow without its sandbox.
        return format!(
            "Allows every command that starts with {command} to run without asking and outside \
             Codex's sandbox, {TAKE_BACK}"
        );
    }
    if let Some(NetworkRule { host, action }) = network_rule(value) {
        return match action {
            NetworkAction::Allow => format!("Allows network access to {host}, {TAKE_BACK}"),
            NetworkAction::Deny => format!("Refuses network access to {host}, {TAKE_BACK}"),
        };
    }
    let terms = match decision.values().next() {
        Some(terms) if decision.len() == 1 => crate::chat::readable::value(terms),
        _ => crate::chat::readable::value(value),
    };
    if terms.trim().is_empty() {
        chat::subject::UNKNOWN_ANSWER.into()
    } else {
        terms
    }
}

/// What a request can carry beyond its command that [`subject_details`] has
/// words or a name for.
const KNOWN_DETAILS: [&str; 5] = [
    "networkApprovalContext",
    "additionalPermissions",
    "cwd",
    "environmentId",
    "kind",
];

/// What a command approval asks for beyond its command and where it runs,
/// each on a line of its own, and whether any of it isn't known here.
pub(super) fn approval_details(details: serde_json::Map<String, Value>) -> String {
    let unknown = details
        .keys()
        .any(|key| !KNOWN_DETAILS.contains(&key.as_str()))
        .then(|| chat::subject::sent_unknown("Codex"));
    details
        .into_iter()
        .map(|(key, value)| match key.as_str() {
            "networkApprovalContext" => network_access(&value).map_or_else(
                || raw(&key, &value),
                |access| format!("Network access: {access}"),
            ),
            "additionalPermissions" => {
                format!("Additional permissions:\n{}", permissions_in_words(&value))
            }
            "environmentId" if value.as_str().is_some_and(one_line) => format!(
                "Runs in environment: {}",
                value.as_str().unwrap_or_default()
            ),
            "cwd" if value.as_str().is_some_and(one_line) => {
                format!("Working directory: {}", value.as_str().unwrap_or_default())
            }
            "kind" if value == "writeStdin" => {
                "Sends this as input to a command that is already running".into()
            }
            "kind" if value == "humanCommand" => {
                "Managed checkpoint: a person has to decide each time".into()
            }
            _ => raw(&key, &value),
        })
        .chain(unknown)
        .collect::<Vec<_>>()
        .join("\n")
}

/// What a command approval asks for beyond its command and where it runs, as
/// the card shows it: a sentence for what has one, and a named fact for the
/// rest. Everything in `details` is in one or the other.
pub(super) fn subject_details(
    details: serde_json::Map<String, Value>,
    subject: &mut chat::Subject,
) {
    let mut unknown = serde_json::Map::new();
    for (key, value) in details {
        match key.as_str() {
            "networkApprovalContext" => match network_access(&value) {
                Some(access) => subject.detail(chat::subject::NETWORK, access),
                None => {
                    subject.detail(chat::subject::NETWORK, crate::chat::readable::value(&value))
                }
            },
            "additionalPermissions" => {
                subject.detail("Extra access", permissions_in_words(&value));
            }
            "cwd" => subject.detail(chat::subject::FOLDER, crate::chat::readable::value(&value)),
            "environmentId" => subject.detail("Environment", crate::chat::readable::value(&value)),
            "kind" if value == "writeStdin" => subject
                .notes
                .push("This is sent as input to a command that is already running.".into()),
            "kind" if value == "humanCommand" => {
                subject.notes.push(chat::subject::PERSON_DECIDES.into())
            }
            // A later Codex's kind of request, which its card says it is.
            "kind" => subject.detail("Kind", crate::chat::readable::value(&value)),
            _ => {
                unknown.insert(key, value);
            }
        }
    }
    if !unknown.is_empty() {
        subject.also_sent(
            "Codex",
            crate::chat::readable::value(&Value::Object(unknown)),
        );
    }
}

/// A host and how it is reached, when that is all `value` says.
fn network_access(value: &Value) -> Option<String> {
    NetworkAccess::deserialize(value)
        .ok()
        .filter(|access| one_line(&access.host))
        .map(|access| format!("{} over {}", access.host, access.protocol.name()))
}

/// The answers that allow the least and that only refuse, by what Codex takes
/// each for. Its own IDs are places in a list and say nothing.
pub(super) fn plain_answers<'a>(
    decisions: impl IntoIterator<Item = (&'a String, &'a Value)>,
) -> (Option<String>, Option<String>) {
    let (mut allows, mut refuses) = (None, None);
    for (id, value) in decisions {
        match (id.as_str(), value.as_str()) {
            ("grant-turn", _) | (_, Some("accept")) => allows = Some(id.clone()),
            ("deny", _) | (_, Some("decline")) => refuses = Some(id.clone()),
            _ => {}
        }
    }
    (allows, refuses)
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
            .map(|word| crate::process::shell_quote(word))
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
