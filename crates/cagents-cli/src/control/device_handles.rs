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
/// knows them by. `None` where none does, so the caller's own choice of device
/// stands. `known` says which names are devices.
pub(super) fn take(
    command: &mut TopCommand,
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

/// `error`, saying where else to look when this computer has nothing by the
/// name given and `devices` might.
pub(super) fn elsewhere(mut error: AppError, devices: &[String]) -> AppError {
    const NOT_HERE: &[&str] = &[
        "No recipient matches ",
        "No session or agent matches ",
        cagents::agent_execution::transcript::NO_SESSION,
        "No agent or run of yours starts with ",
    ];
    let Some(first) = devices.first() else {
        return error;
    };
    if NOT_HERE
        .iter()
        .any(|start| error.message.starts_with(start))
    {
        let mut names = devices
            .iter()
            .take(5)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        if devices.len() > 5 {
            names.push_str(" and others");
        }
        error.message.push_str(&format!(
            ". On another computer ({names}), write it `{first}:NAME`; `cagents --device {first} ls --all` lists what runs there"
        ));
    }
    error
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
        let mut command = parse(arguments);
        let device = take(&mut command, |name| Ok(name == "studio" || name == "lab"))
            .map_err(|error| error.message)?;
        Ok((device, handles(&mut command).to_vec()))
    }

    #[test]
    fn a_handle_can_name_the_device_it_is_on() {
        let studio = || Some("studio".to_owned());
        for arguments in [
            &["send", "studio:tests", "hi"][..],
            &["ask", "studio:tests", "hi"],
            &["transcript", "studio:tests"],
            &["compact", "studio:tests"],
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
        let missing =
            || AppError::new("agent", "No recipient matches \"tests\". Use an agent name");
        let devices = ["studio".to_owned(), "lab".to_owned()];
        let message = elsewhere(missing(), &devices).message;
        assert!(
            message.contains("(studio, lab)") && message.contains("`studio:NAME`"),
            "{message}"
        );
        assert_eq!(elsewhere(missing(), &[]).message, missing().message);
        let other = AppError::new("agent", "The background service is stopping");
        assert!(!elsewhere(other, &devices).message.contains("studio"));
    }
}
