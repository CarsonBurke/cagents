//! `DEVICE:HANDLE` names a session or agent on a saved device, as
//! `--device DEVICE` with the bare handle does. Neither a name nor an ID has a
//! colon, so nothing on this computer is named so.

use std::collections::BTreeMap;

use cagents::{
    agent_execution::{
        Authority, Lineage,
        directory::{Member, Relation, Scope, Surface},
    },
    control::grammar::agents::AgentCommand,
    device_trust::{DeviceSessions, ElsewhereRow},
};

use super::{AppError, TopCommand};

/// The handles `command` names sessions, agents or runs by.
pub(super) fn handles(command: &mut TopCommand) -> &mut [String] {
    use std::slice::from_mut;
    match command {
        TopCommand::Send(arguments) => from_mut(&mut arguments.send.to),
        TopCommand::Ask(arguments) => from_mut(&mut arguments.send.to),
        TopCommand::Transcript(arguments) => from_mut(&mut arguments.session),
        TopCommand::Compact(arguments) => &mut arguments.sessions,
        TopCommand::Resume(arguments) => &mut arguments.sessions,
        TopCommand::Agent { command } => match command {
            AgentCommand::Send { agent, .. }
            | AgentCommand::Answer { agent, .. }
            | AgentCommand::Interrupt { agent, .. }
            | AgentCommand::Set { agent, .. } => from_mut(agent),
            AgentCommand::Requests { agent, .. } => agent.as_mut_slice(),
            AgentCommand::Status { agents, .. } | AgentCommand::Close { agents, .. } => agents,
            AgentCommand::Wait { handles, .. } => handles,
            _ => &mut [],
        },
        _ => &mut [],
    }
}

/// Takes the device out of the handles that name one, leaving what that device
/// knows them by. `None` where none does, so `chosen`, the caller's own choice
/// of device, stands. `known` says which names are devices.
pub(super) fn take(
    command: &mut TopCommand,
    chosen: Option<&str>,
    known: impl Fn(&str) -> Result<bool, AppError>,
) -> Result<Option<String>, AppError> {
    let handles = handles(command);
    let named = |handle: &String| {
        handle
            .split_once(':')
            .map(|(device, handle)| (device.to_owned(), handle.to_owned()))
    };
    let Some((device, _)) = handles.iter().find_map(named) else {
        return Ok(None);
    };
    if let Some(chosen) = chosen
        && chosen != device
    {
        return Err(AppError::new(
            "device",
            format!(
                "{device:?} before the name and `--device {chosen}` choose different computers"
            ),
        ));
    }
    if device != "local" && !known(&device)? {
        return Err(AppError::new("device", cagents::device::not_saved(&device)));
    }
    let mut bare = Vec::with_capacity(handles.len());
    for handle in handles.iter() {
        match named(handle) {
            Some((other, handle)) if other == device => bare.push(handle),
            _ => {
                return Err(AppError::new(
                    "device",
                    "Name sessions on one computer at a time",
                ));
            }
        }
    }
    for (handle, bare) in handles.iter_mut().zip(bare) {
        *handle = bare;
    }
    Ok(Some(device))
}

/// The fewest characters of an ID that name what has it.
const MIN_ID: usize = 4;
/// How the service refuses a whole ID that no agent the caller may see has.
const NO_AGENT: &str = "No agent has the ID ";
/// The most of a list a refusal gives.
const NAMED: usize = 5;

/// Where `message` says that nothing goes by one of `handles`, says instead
/// what does on the computer the command looked on. Otherwise adds how to name
/// what a linked device lists by it, or else how to name something on a saved
/// device.
pub(super) fn locate(message: &mut String, handles: &[String]) {
    let Some(missing) = Missing::from(message, handles) else {
        return;
    };
    // The other commands take any session there, so they miss none.
    if missing.takes == Takes::OwnAgent
        && let Some(found) = missing.here(&sessions_here(), &super::format::program())
    {
        *message = found;
        return;
    }
    let saved = saved();
    if saved.is_empty() {
        return;
    }
    let listed = listed();
    // An older run's whole ID is refused as an unknown agent's is, so only a
    // listing tells that one is elsewhere.
    let hint = if message.starts_with(NO_AGENT) {
        match missing.found(&saved, &listed) {
            Some(hint) => hint,
            None => return,
        }
    } else {
        missing.hint(&saved, &listed)
    };
    message.truncate(message.trim_end_matches('.').len());
    message.push_str(&hint);
}

/// The saved devices something missing here might be on: none when the command
/// already looked on one.
fn saved() -> Vec<String> {
    if cagents::device::is_remote() {
        return Vec::new();
    }
    let devices = cagents::device::list().unwrap_or_default();
    devices.into_iter().map(|device| device.name).collect()
}

/// The sessions the caller can list on the computer the command looked on.
fn sessions_here() -> Vec<Member> {
    super::connect_existing_daemon_client(&super::effective_authority())
        .and_then(|mut client| super::sessions::read_with(&mut client, Scope::All))
        .map(|read| read.caller.into_iter().chain(read.sessions).collect())
        .unwrap_or_default()
}

/// What runs on the linked devices agents here may use, as far as the daemon
/// that refused the handle can say.
fn listed() -> Vec<DeviceSessions> {
    super::connect_existing_daemon_client(&super::effective_authority())
        .ok()
        .and_then(|mut client| client.elsewhere(Authority::from_environment()).ok()?)
        .unwrap_or_default()
}

/// What a command takes a handle for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Takes {
    /// A session or agent, by an ID or the agent's name.
    Recipient,
    /// One of the caller's agents or their runs, by an ID or the agent's name.
    OwnAgent,
    /// A session or agent, by an ID alone.
    Id,
}

/// A handle this computer has nothing by.
pub(super) struct Missing {
    handle: String,
    takes: Takes,
}

impl Missing {
    /// The one of `handles` that `message` says is not here, if it does and
    /// the command could take it on another computer.
    pub(super) fn from(message: &str, handles: &[String]) -> Option<Self> {
        const NOT_HERE: &[(&str, Takes)] = &[
            ("No open agent or run of yours goes by ", Takes::OwnAgent),
            (NO_AGENT, Takes::OwnAgent),
            ("No recipient matches ", Takes::Recipient),
            (
                cagents::agent_execution::transcript::NO_SESSION,
                Takes::Recipient,
            ),
            // `compact` takes only IDs; `resume` also takes agent names.
            ("No session or agent matches ", Takes::Id),
        ];
        // After the program, which a refusal names with the device by now.
        const RESUME_SUFFIX: &str = " resume` lists the stopped sessions you can resume";
        let (mut takes, rest) = NOT_HERE
            .iter()
            .find_map(|(start, takes)| Some((*takes, message.strip_prefix(start)?)))?;
        if takes == Takes::Id && rest.ends_with(RESUME_SUFFIX) {
            takes = Takes::Recipient;
        }
        let plain = |handle: &String| handle.trim().to_ascii_lowercase();
        let handle = match handles {
            // It gives the whole ID, whatever part of it was typed.
            [_, ..] if message.starts_with(NO_AGENT) => rest.to_ascii_lowercase(),
            [only] => plain(only),
            many => {
                let rest = rest.trim_start().to_ascii_lowercase();
                many.iter()
                    .map(plain)
                    .find(|handle| rest.starts_with(&format!("{handle};")))?
            }
        };
        let id = |handle: &str| {
            handle
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
        };
        (takes != Takes::Id || id(&handle)).then_some(Self { handle, takes })
    }

    /// What goes by it among the `listed` sessions of the computer it was
    /// looked for on, other than the caller's own agents, and the command of
    /// `program` that takes it.
    fn here(&self, listed: &[Member], program: &str) -> Option<String> {
        let handle = &self.handle;
        let starts = |id: String| handle.len() >= MIN_ID && id.starts_with(handle.as_str());
        let found: Vec<&Member> = listed
            .iter()
            .filter(|member| {
                let session = &member.session;
                let agent = session.delegation.as_ref().map(|agent| agent.agent);
                session.provider.is_some()
                    && session.relation != Relation::Child
                    && (starts(session.id.to_string())
                        || starts(session.lineage.to_string())
                        || agent.is_some_and(|agent| starts(agent.to_string())))
            })
            .collect();
        let member = match found.as_slice() {
            [] => return None,
            [only] => only,
            many => {
                return Some(format!(
                    "{handle} starts the IDs of {} chats and terminals, and of no agent or run of yours; `{program} ls --all` lists them",
                    many.len()
                ));
            }
        };
        let session = &member.session;
        let is = match (session.relation, &session.delegation, session.surface) {
            (Relation::Myself, ..) => "this conversation",
            (_, Some(_), _) => "an agent you didn't start",
            (_, None, Surface::Chat) => "a chat",
            (_, None, Surface::Terminal) => "a terminal",
        };
        Some(format!(
            "{handle} is {is}, not an agent or run of yours; `{program} transcript {handle}` reads its conversation"
        ))
    }

    /// How to name it on the `saved` devices whose `listed` sessions have it.
    fn found(&self, saved: &[String], listed: &[DeviceSessions]) -> Option<String> {
        let mut found: Vec<String> = listed
            .iter()
            .filter(|device| saved.contains(&device.device))
            .flat_map(|device| self.on(device))
            .collect();
        match found.as_slice() {
            [] => None,
            [only] => Some(format!(
                ". It is on another computer: write `{only}` instead"
            )),
            many => {
                let more = many.len() > NAMED;
                found.truncate(NAMED);
                let mut choices = format!("`{}`", found.join("` or `"));
                if more {
                    choices.push_str(" or another that `cagents ls --all` lists");
                }
                Some(format!(
                    ". More than one on another computer matches it: write {choices} instead"
                ))
            }
        }
    }

    /// How to name it on one of the `saved` devices, going by the sessions
    /// `listed` of the linked ones.
    fn hint(&self, saved: &[String], listed: &[DeviceSessions]) -> String {
        if let Some(found) = self.found(saved, listed) {
            return found;
        }
        if let [only] = saved {
            return format!(
                ". If it is on {only}, write `{}` instead; `{} ls --all` lists what runs there",
                on(only, &self.handle),
                super::format::device_program(only)
            );
        }
        let mut names = saved[..saved.len().min(NAMED)].join(", ");
        if saved.len() > NAMED {
            names.push_str(" and others");
        }
        format!(
            ". If it is on another computer ({names}), write that computer's name and a colon before it, as in `DEVICE:{}`; `cagents --device DEVICE ls --all` lists what runs there",
            self.handle
        )
    }

    /// What names it on `device`, by the full ID where the handle would name
    /// more than one session there.
    fn on(&self, device: &DeviceSessions) -> Vec<String> {
        let found: BTreeMap<Lineage, String> = device
            .rows
            .iter()
            .filter(|listed| self.names(listed))
            .map(|ElsewhereRow { row, .. }| {
                let id = match row.agent {
                    Some(agent) if self.takes == Takes::OwnAgent => agent.to_string(),
                    _ => row.session.to_string(),
                };
                (row.lineage, id)
            })
            .collect();
        if found.len() == 1 {
            return vec![on(&device.device, &self.handle)];
        }
        found.values().map(|id| on(&device.device, id)).collect()
    }

    /// Whether the command that missed it would take it for `listed` there.
    fn names(&self, ElsewhereRow { row, yours }: &ElsewhereRow) -> bool {
        let starts = |id: String| self.handle.len() >= MIN_ID && id.starts_with(&self.handle);
        let named = self.takes != Takes::Id && row.name.as_deref() == Some(self.handle.as_str());
        let agent = named || row.agent.is_some_and(|agent| starts(agent.to_string()));
        if self.takes == Takes::OwnAgent {
            return *yours && (agent || row.run.is_some_and(|run| starts(run.to_string())));
        }
        // No command that takes a handle takes a plain shell's.
        let shell = row.terminal && row.provider.is_none();
        !shell && (agent || starts(row.session.to_string()) || starts(row.lineage.to_string()))
    }
}

/// `handle` on `device` as an argument.
fn on(device: &str, handle: &str) -> String {
    use super::format::shell_word;
    if device.starts_with('-') {
        // Before a handle it would read as a flag.
        return format!("--device={} {}", shell_word(device), shell_word(handle));
    }
    shell_word(&format!("{device}:{handle}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use cagents::{
        control::grammar::Cli,
        device_trust::{DirectoryRow, RelayState, RowOwner, RowState},
        model::TerminalId,
    };

    fn parse(arguments: &[&str]) -> TopCommand {
        Cli::parse_arguments(std::iter::once(&"cagents").chain(arguments))
            .unwrap()
            .command
    }

    fn taken(arguments: &[&str]) -> Result<(Option<String>, Vec<String>), String> {
        taken_on(None, arguments)
    }

    fn taken_on(
        chosen: Option<&str>,
        arguments: &[&str],
    ) -> Result<(Option<String>, Vec<String>), String> {
        let mut command = parse(arguments);
        let known = |name: &str| Ok(name == "studio" || name == "lab");
        let device = take(&mut command, chosen, known).map_err(|error| error.message)?;
        Ok((device, handles(&mut command).to_vec()))
    }

    #[test]
    fn a_handle_agrees_with_the_device_chosen_for_the_command() {
        let send = ["send", "studio:tests", "hi"];
        assert_eq!(
            taken_on(Some("studio"), &send).unwrap(),
            (Some("studio".to_owned()), vec!["tests".to_owned()])
        );
        assert!(taken_on(Some("lab"), &send).is_err());
    }

    #[test]
    fn a_handle_can_name_the_device_it_is_on() {
        let studio = || Some("studio".to_owned());
        for arguments in [
            &["send", "studio:tests", "hi"][..],
            &["ask", "studio:tests", "hi"],
            &["transcript", "studio:tests"],
            &["compact", "studio:tests"],
            &["resume", "studio:tests"],
            &["agent", "send", "studio:tests", "hi"],
            &["agent", "status", "studio:tests"],
            &["agent", "wait", "studio:tests"],
            &["agent", "requests", "studio:tests"],
            &["agent", "answer", "studio:tests", "r", "allow"],
            &["agent", "interrupt", "studio:tests"],
            &["agent", "set", "studio:tests", "--fast"],
            &["agent", "close", "studio:tests"],
        ] {
            assert_eq!(
                taken(arguments).unwrap(),
                (studio(), vec!["tests".to_owned()]),
                "{arguments:?}"
            );
        }
        assert_eq!(
            taken(&["agent", "wait", "studio:a", "studio:b"]).unwrap(),
            (studio(), vec!["a".to_owned(), "b".to_owned()])
        );
        assert_eq!(
            taken(&["send", "local:tests", "hi"]).unwrap(),
            (Some("local".to_owned()), vec!["tests".to_owned()])
        );
    }

    #[test]
    fn a_handle_without_a_device_is_left_as_it_is() {
        for arguments in [
            // Only the handle is read: a message may say anything.
            &["send", "tests", "studio:tests is done"][..],
            &["agent", "wait", "tests", "lint"],
            &["agent", "close", "--interrupted"],
            &["ls"],
        ] {
            assert_eq!(taken(arguments).unwrap().0, None, "{arguments:?}");
        }
    }

    #[test]
    fn handles_on_several_computers_or_an_unknown_one_are_refused() {
        for arguments in [
            &["agent", "wait", "studio:a", "lab:b"][..],
            &["agent", "wait", "a", "studio:b"],
        ] {
            assert_eq!(
                taken(arguments).unwrap_err(),
                "Name sessions on one computer at a time"
            );
        }
        let unknown = taken(&["send", "stuido:tests", "hi"]).unwrap_err();
        assert!(unknown.contains("\"stuido\""), "{unknown}");
    }

    /// What a refusal of `handle` says beyond itself.
    fn hinted(message: &str, handle: &str, saved: &[&str], listed: &[DeviceSessions]) -> String {
        let saved: Vec<String> = saved.iter().map(|&name| name.to_owned()).collect();
        Missing::from(message, &[handle.to_owned()])
            .expect("nothing here matches")
            .hint(&saved, listed)
    }

    fn device(name: &str, rows: Vec<ElsewhereRow>) -> DeviceSessions {
        DeviceSessions {
            device: name.into(),
            state: RelayState::Connected,
            rows,
            left_out: 0,
        }
    }

    /// Session `number` on a device, which an agent called `name` runs.
    fn row(number: u128, name: Option<&str>, yours: bool) -> ElsewhereRow {
        let session = TerminalId::from_uuid(uuid::Uuid::from_u128(number << 96));
        ElsewhereRow {
            row: DirectoryRow {
                session,
                lineage: Lineage(session),
                agent: None,
                run: None,
                name: name.map(str::to_owned),
                provider: Some("claude".into()),
                title: None,
                project: None,
                terminal: false,
                state: RowState::Idle,
                owner: RowOwner::Person,
                rest: None,
            },
            yours,
        }
    }

    const NO_RECIPIENT: &str = "No recipient matches \"tests\". Use an agent name";
    const NO_OWN_AGENT: &str =
        "No open agent or run of yours goes by tests; `cagents agent list` lists them";

    #[test]
    fn a_handle_missing_here_is_named_on_each_device_that_lists_it() {
        let lab = device("lab", vec![row(0x7c0f_ba49, Some("tests"), false)]);
        let nas = device("nas", vec![row(0x7c0f_ba49, None, false)]);
        let both = [lab.clone(), nas.clone()];
        let saved = ["studio", "lab", "nas"];
        assert_eq!(
            hinted(NO_RECIPIENT, "Tests", &saved, &both),
            ". It is on another computer: write `lab:tests` instead"
        );
        assert_eq!(
            hinted(NO_RECIPIENT, "7c0fba49", &saved, &both),
            ". More than one on another computer matches it: write `lab:7c0fba49` or `nas:7c0fba49` instead"
        );
        // One device's own matches are told apart by their IDs.
        let twice = [device(
            "lab",
            vec![row(0x7c0f_0001, None, false), row(0x7c0f_0002, None, false)],
        )];
        assert_eq!(
            hinted(NO_RECIPIENT, "7c0f", &saved, &twice),
            ". More than one on another computer matches it: write `lab:7c0f0001-0000-0000-0000-000000000000` or `lab:7c0f0002-0000-0000-0000-000000000000` instead"
        );
        // An agent command takes only the caller's own there.
        assert!(!hinted(NO_OWN_AGENT, "tests", &saved, &both).contains("`lab:tests`"));
        let own = [device("lab", vec![row(1, Some("tests"), true)])];
        assert!(hinted(NO_OWN_AGENT, "tests", &saved, &own).contains("`lab:tests`"));
        // Nor does any take a plain shell, or a device that isn't saved.
        let mut shell = row(0x7c0f_ba49, None, false);
        shell.row.terminal = true;
        shell.row.provider = None;
        let shell = [device("lab", vec![shell])];
        assert!(!hinted(NO_RECIPIENT, "7c0fba49", &saved, &shell).contains("`lab:"));
        assert!(!hinted(NO_RECIPIENT, "tests", &["studio"], &both).contains("`lab:"));
    }

    /// `compact` takes only IDs, so a name is not sent elsewhere; `transcript`
    /// and `resume` accept agent names, so a missing name can be hinted on
    /// another computer.
    #[test]
    fn a_command_that_takes_only_ids_is_not_sent_elsewhere_by_a_name() {
        let compact = |handle: &str| {
            format!("No session or agent matches {handle}; list them with `cagents sessions --all`")
        };
        assert!(Missing::from(&compact("tests"), &["tests".to_owned()]).is_none());
        // A compact handle containing the resume command text cannot spoof resume.
        assert!(
            Missing::from(
                &compact("`cagents resume`"),
                &["`cagents resume`".to_owned()]
            )
            .is_none()
        );
        // A name that could be an ID is still not taken for one.
        let lab = [device("lab", vec![row(0x7c0f_ba49, Some("cafe"), true)])];
        let saved = ["studio", "lab"];
        let named = hinted(&compact("cafe"), "cafe", &saved, &lab);
        assert!(!named.contains("lab:"), "{named}");
        assert_eq!(
            hinted(&compact("7c0fba49"), "7c0fba49", &saved, &lab),
            ". It is on another computer: write `lab:7c0fba49` instead"
        );

        let transcript = |handle: &str| {
            format!(
                "{} {handle}; list them with `cagents ls --all`",
                cagents::agent_execution::transcript::NO_SESSION
            )
        };
        let resume = |handle: &str| {
            format!(
                "No session or agent matches {handle}; `cagents resume` lists the stopped sessions you can resume"
            )
        };
        let tests_lab = [device("lab", vec![row(0x7c0f_ba49, Some("tests"), false)])];
        // Shown for `--device local`, the command it gives names that.
        let on_local = |handle: &str| {
            resume(handle).replace("`cagents resume`", "`cagents --device local resume`")
        };
        for refusal in [&transcript as &dyn Fn(&str) -> String, &resume, &on_local] {
            assert_eq!(
                hinted(&refusal("tests"), "tests", &saved, &tests_lab),
                ". It is on another computer: write `lab:tests` instead"
            );
        }
    }

    #[test]
    fn a_handle_no_device_lists_says_how_to_name_one_there() {
        assert_eq!(
            hinted(NO_RECIPIENT, "tests", &["studio"], &[]),
            ". If it is on studio, write `studio:tests` instead; `cagents --device studio ls --all` lists what runs there"
        );
        let several = hinted(NO_RECIPIENT, "tests", &["studio", "lab"], &[]);
        assert!(several.contains("(studio, lab)"), "{several}");
        assert!(several.contains("`DEVICE:tests`"), "{several}");
        for name in ["studio", "lab"] {
            assert!(!several.contains(&format!("{name}:")), "{several}");
        }
    }

    /// An agent command given a chat that is here is not sent looking for it
    /// on another computer.
    #[test]
    fn a_session_here_that_is_no_agent_of_the_callers_is_said_to_be_one() {
        use crate::control::sessions::tests::{entry, live};
        let listed = |relation, delegated: bool, id: u128| {
            let mut entry = entry();
            entry.id = TerminalId::from_uuid(uuid::Uuid::from_u128(id));
            entry.lineage = Lineage(entry.id);
            entry.relation = relation;
            entry.delegation = entry.delegation.filter(|_| delegated);
            live(entry)
        };
        let chat = 0x7c0f_ba49_0000_4000_8000_0000_0000_0001;
        let whole = uuid::Uuid::from_u128(chat).to_string();
        let missing = |handle: &str| {
            let message = if handle.len() == whole.len() {
                format!("No agent has the ID {handle}")
            } else {
                format!(
                    "No open agent or run of yours goes by {handle}; `cagents agent list` lists them"
                )
            };
            Missing::from(&message, &["lint".into(), handle.into()]).unwrap()
        };
        let here = |handle: &str, listed: &[Member]| missing(handle).here(listed, "cagents");
        for handle in ["7c0fba49", &whole] {
            assert_eq!(
                here(handle, &[listed(Relation::Peer, false, chat)]).unwrap(),
                format!(
                    "{handle} is a chat, not an agent or run of yours; `cagents transcript {handle}` reads its conversation"
                )
            );
        }
        assert!(
            here("7c0fba49", &[listed(Relation::Peer, true, chat)])
                .unwrap()
                .starts_with("7c0fba49 is an agent you didn't start,")
        );
        assert_eq!(
            here("7c0fba49", &[listed(Relation::Child, true, chat)]),
            None
        );
        let two = [
            listed(Relation::Peer, false, chat),
            listed(Relation::Peer, false, chat + 1),
        ];
        assert!(
            here("7c0fba49", &two)
                .unwrap()
                .contains("the IDs of 2 chats")
        );
        assert_eq!(here("99998888", &two), None);
        // A whole ID may be an older run's here, so it is sent elsewhere only
        // where a device lists it.
        let saved = ["lab".to_owned()];
        assert_eq!(missing(&whole).found(&saved, &[]), None);
    }

    #[test]
    fn a_refusal_is_read_for_the_handle_it_is_about() {
        let handles = ["lint".to_owned(), "Tests".to_owned()];
        assert_eq!(
            Missing::from(NO_OWN_AGENT, &handles).unwrap().handle,
            "tests"
        );
        assert!(Missing::from("The background service is stopping", &handles).is_none());
        assert!(Missing::from(NO_OWN_AGENT, &["lint".into(), "test".into()]).is_none());
    }
}
