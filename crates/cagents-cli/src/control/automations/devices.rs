//! `cagents bot devices`: which linked devices' permission prompts an
//! automation here answers. See [`cagents::automations::prompts::devices`].

use super::*;
use cagents::{
    automations::prompts::devices::{Device, Devices, Linked, Reply, Request as Ask, Standing},
    device_trust::RelayState,
};

/// What `cagents bot devices` was given to choose, if anything.
pub(super) enum Choice {
    Read,
    None,
    /// Every device, with those named here even if a person stopped it there.
    Every(Vec<String>),
    These(Vec<String>),
}

pub(super) fn execute(
    id: Uuid,
    choice: Choice,
    context: &ServiceRequestContext,
) -> Result<CommandOutput, AppError> {
    let mut client = context.connect()?;
    // So that an agent is told that this is the person's to choose.
    client
        .authenticate(context.authority.clone())
        .map_err(protocol_error)?;
    let mut ask = |request| match client.prompt_devices(request).map_err(protocol_error)? {
        Some(Reply::Devices(devices)) => Ok(devices),
        Some(Reply::Linked(_)) => Err(AppError::new(
            "protocol",
            "The daemon did not return the devices",
        )),
        None => Err(AppError::new(
            "unsupported",
            "The running daemon is too old to answer the prompts of other devices. Restart cagents to update it.",
        )),
    };
    let choose = |every, devices| Ask::Choose {
        automation: id,
        every,
        devices,
    };
    let devices = match choice {
        Choice::Read => ask(Ask::Read { automation: id })?,
        Choice::None => ask(choose(false, Vec::new()))?,
        Choice::These(devices) => ask(choose(false, devices))?,
        Choice::Every(again) => {
            let linked = ask(Ask::Read { automation: id })?;
            ask(choose(true, every(&linked, again)))?
        }
    };
    let human = human(&devices);
    Ok(CommandOutput {
        command: "automation.devices",
        data: json!({ "automation": id, "every": devices.every, "devices": devices.devices }),
        human,
    })
}

/// The devices that answering every one takes in now. One where a person
/// stopped it stays stopped unless it is named in `again`.
fn every(linked: &Devices, again: Vec<String>) -> Vec<String> {
    linked
        .devices
        .iter()
        .filter(|device| device.standing != Standing::Stopped)
        .map(|device| device.device.clone())
        .filter(|device| !again.contains(device))
        .chain(again.iter().cloned())
        .collect()
}

fn human(devices: &Devices) -> String {
    let mut lines = Vec::new();
    if devices.every {
        lines.push("Answers every device you link.".to_owned());
    }
    for device in &devices.devices {
        lines.push(format!(
            "{}: {}",
            cagents::hidden_text::shown_line(&device.device),
            standing(device)
        ));
    }
    let mut stopped = devices.devices.iter();
    if stopped.any(|device| device.standing == Standing::Stopped) {
        let again = if devices.every {
            "hint: `--every NAME` chooses one it was stopped on again"
        } else {
            "hint: name one it was stopped on along with the others to choose it again"
        };
        lines.push(again.into());
    }
    if devices.devices.is_empty() {
        lines.push("No devices are linked. Link one with `cagents device link NAME`.".into());
    }
    lines.join("\n")
}

fn standing(device: &Device) -> String {
    let connection = match &device.connection {
        Some(RelayState::NeedsUpdate) => Some("needs a cagents update there".into()),
        Some(RelayState::BackingOff { reason }) => Some(format!(
            "can't be reached: {}",
            super::super::format::plain(reason)
        )),
        Some(RelayState::Connecting | RelayState::Connected) | None => None,
    };
    let standing = match device.standing {
        Standing::NotChosen => "not chosen",
        Standing::Unconfirmed => "waiting for you to choose it",
        Standing::Telling => "chosen, not told yet",
        Standing::Allowed => "chosen",
        Standing::Stopped => "stopped on the device",
        Standing::Unknown => "unknown",
    };
    match connection {
        Some(connection) => format!("{standing}, {connection}"),
        None => standing.into(),
    }
}

/// Tells the daemon that `device` was linked, and says what that means for the
/// automations that answer every device. Empty where there are none.
pub(in crate::control) fn linked(client: &mut ControlClient, device: &str) -> String {
    let linked = client.prompt_devices(Ask::Linked {
        device: device.into(),
    });
    match linked {
        Ok(Some(Reply::Linked(linked))) => says(&linked, device),
        // One too old to answer other devices has nothing to say.
        Ok(_) => String::new(),
        Err(error) => format!(
            "\nA bot that answers every device doesn't answer {device} yet ({error}). Choose {device} under Devices on the bot."
        ),
    }
}

fn says(linked: &Linked, device: &str) -> String {
    if linked.automations.is_empty() {
        return String::new();
    }
    let names: Vec<_> = linked
        .automations
        .iter()
        .map(|name| cagents::hidden_text::shown_line(name).into_owned())
        .collect();
    let names = names.join(", ");
    if linked.confirmed {
        format!("\nIts permission prompts now go to {names}.")
    } else {
        format!(
            "\nIts permission prompts don't go to {names} until you choose {device} under Devices on the bot."
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(name: &str, standing: Standing) -> Device {
        Device {
            device: name.into(),
            standing,
            connection: None,
        }
    }

    #[test]
    fn answering_every_device_leaves_one_stopped_there_stopped() {
        let mut old = device("old", Standing::Telling);
        old.connection = Some(RelayState::NeedsUpdate);
        let linked = Devices {
            every: true,
            devices: vec![
                device("laptop", Standing::Allowed),
                device("media-box", Standing::Stopped),
                device("new", Standing::Unconfirmed),
                old,
            ],
        };
        assert_eq!(every(&linked, Vec::new()), ["laptop", "new", "old"]);
        let again = every(&linked, vec!["media-box".into()]);
        assert_eq!(again, ["laptop", "new", "old", "media-box"]);
        assert_eq!(
            human(&linked),
            "Answers every device you link.\n\
             laptop: chosen\n\
             media-box: stopped on the device\n\
             new: waiting for you to choose it\n\
             old: chosen, not told yet, needs a cagents update there\n\
             hint: `--every NAME` chooses one it was stopped on again"
        );
    }

    #[test]
    fn linking_says_whether_the_bots_answer_the_device() {
        let linked = |confirmed| Linked {
            automations: vec!["Permission reviewer".into()],
            confirmed,
        };
        assert_eq!(
            says(&linked(true), "laptop"),
            "\nIts permission prompts now go to Permission reviewer."
        );
        assert!(says(&linked(false), "laptop").contains("until you choose laptop"));
        let none = Linked {
            automations: Vec::new(),
            confirmed: true,
        };
        assert_eq!(says(&none, "laptop"), "");
    }
}
