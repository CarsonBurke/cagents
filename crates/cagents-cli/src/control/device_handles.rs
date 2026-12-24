//! `DEVICE:HANDLE` names a session or agent on a saved device, as
//! `--device DEVICE` with the bare handle does. Neither a name nor an ID has a
//! colon, so nothing on this computer is named so.

use cagents::control::grammar::agents::AgentCommand;

use super::{AppError, TopCommand};

/// The handles `command` names sessions, agents or runs by.
fn handles(command: &mut TopCommand) -> &mut [String] {
    use std::slice::from_mut;
    match command {
        TopCommand::Send(arguments) => from_mut(&mut arguments.to),
        TopCommand::Ask(arguments) => from_mut(&mut arguments.send.to),
        TopCommand::Transcript(arguments) => from_mut(&mut arguments.session),
        TopCommand::Compact(arguments) => &mut arguments.sessions,
        TopCommand::Resume(arguments) => &mut arguments.sessions,
        TopCommand::Agent { command } => match command {
            AgentCommand::Send { agent, .. }
            | AgentCommand::Status { agent, .. }
            | AgentCommand::Requests { agent }
            | AgentCommand::Answer { agent, .. }
            | AgentCommand::Interrupt { agent, .. }
            | AgentCommand::Set { agent, .. } => from_mut(agent),
            AgentCommand::Close { agent, .. } => agent.as_mut_slice(),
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
        return Err(AppError::new(
            "device",
            format!(
                "No device is called {device:?}; `cagents device list` shows the ones this computer knows"
            ),
        ));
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

/// The saved devices something missing here might be on: none when the command
/// already looked on one.
pub(super) fn others() -> Vec<String> {
    if cagents::device::is_remote() {
        return Vec::new();
    }
    let devices = cagents::device::list().unwrap_or_default();
    devices.into_iter().map(|device| device.name).collect()
}

/// Adds where else to look to `message` when it says that this computer has
/// nothing by the handle given and `devices` might.
pub(super) fn elsewhere(message: &mut String, devices: &[String]) {
    const NOT_HERE: &[&str] = &[
        "No recipient matches ",
        "No session or agent matches ",
        cagents::agent_execution::transcript::NO_SESSION,
        "No open agent or run of yours is named or starts with ",
    ];
    let Some(first) = devices.first() else {
        return;
    };
    // As `cagents::control::remote_display` words a refusal.
    let said = message
        .strip_prefix("daemon rejected the request (")
        .and_then(|rest| rest.split_once("): "))
        .map_or(message.as_str(), |(_, said)| said);
    if !NOT_HERE.iter().any(|start| said.starts_with(start)) {
        return;
    }
    let mut names = devices
        .iter()
        .take(5)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if devices.len() > 5 {
        names.push_str(" and others");
    }
    message.truncate(message.trim_end_matches('.').len());
    message.push_str(&format!(
        ". If it is on another computer ({names}), write `{first}:` before it; `{} ls --all` lists what runs there",
        super::format::device_program(first)
    ));
}

#[cfg(test)]
mod tests {
    use super::*;
    use cagents::control::grammar::Cli;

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

    #[test]
    fn a_name_this_computer_lacks_says_how_to_reach_another() {
        use cagents::{control::remote_display, terminal_ipc::ProtocolErrorCode};
        let devices = ["studio".to_owned(), "lab".to_owned()];
        let told = |message: &str, devices: &[String]| {
            let mut message = message.to_owned();
            elsewhere(&mut message, devices);
            message
        };
        let missing = "No recipient matches \"tests\". Use an agent name.";
        let refused = remote_display(ProtocolErrorCode::InvalidRequest, missing, false);
        for message in [missing, refused.as_str()] {
            let hinted = told(message, &devices);
            assert!(
                hinted.contains(
                    "agent name. If it is on another computer (studio, lab), write `studio:`"
                ),
                "{hinted}"
            );
            assert_eq!(told(message, &[]), message);
        }
        let other = "The background service is stopping";
        assert_eq!(told(other, &devices), other);
    }
}
