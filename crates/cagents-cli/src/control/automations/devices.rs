//! `cagents bot devices`: which linked devices' permission prompts an
//! automation here answers. See [`cagents::automations::prompts::devices`].

use super::*;
use cagents::{
    automations::{
        When,
        prompts::devices::{
            Device, Devices, Linked, ONLY_EVERY_PROJECT, Reply, Request as Ask, Standing,
            not_linked,
        },
    },
    chat::permission_mode,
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
    let named = match &choice {
        Choice::Every(named) | Choice::These(named) => named.clone(),
        Choice::Read | Choice::None => Vec::new(),
    };
    let mut ask = |request| match client
        .prompt_devices(request)
        .map_err(|error| with_devices_hint(protocol_error(error), &named))?
    {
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
    let choosing = |every, devices, again| Ask::Choose {
        automation: id,
        every,
        devices,
        again,
    };
    let reads = matches!(choice, Choice::Read);
    let devices = match choice {
        Choice::Read => ask(Ask::Read { automation: id })?,
        Choice::None => ask(choosing(false, Vec::new(), Vec::new()))?,
        Choice::These(named) => ask(choosing(false, named.clone(), named))?,
        Choice::Every(again) => {
            let linked = ask(Ask::Read { automation: id })?;
            // The daemon leaves out one stopped since. One built from main
            // before `again` would take in any that is named.
            let linked = linked.devices.into_iter();
            let linked = linked.filter(|device| device.standing != Standing::Stopped);
            let linked = linked.map(|device| device.device).chain(again.clone());
            ask(choosing(true, linked.collect(), again))?
        }
    };
    // Last, so that an agent hears first that this is the person's to choose:
    // the bot itself it may only read in its own project.
    let shown = client.automation_with_visibility(context.authority.clone(), Request::Show { id });
    let bot = match shown {
        Ok(Response::Automation(bot)) => Some(bot),
        _ => None,
    };
    // Choosing any was refused by the daemon, which lets them be read.
    if reads
        && let Some(bot) = &bot
        && !bot
            .definition
            .all_triggers()
            .any(When::answers_every_project)
    {
        return Err(AppError::new("invalid_request", ONLY_EVERY_PROJECT));
    }
    let paused = bot
        .as_ref()
        .map(|bot| !bot.enabled || bot.blocked.is_some());
    let agent = bot.as_ref().map(|bot| &bot.definition.agent);
    let mode = agent.and_then(|agent| agent.permission_mode.as_deref());
    let mut human = human(&devices);
    if let (Some(bot), Some(paused), Some(agent)) = (&bot, paused, agent) {
        let access = mode.map(|mode| permission_mode::spec_label(agent.provider, mode));
        let decides = decides(&bot.definition.name, paused, access);
        human = format!("{decides}\n{human}");
    }
    Ok(CommandOutput {
        command: "automation.devices",
        data: json!({
            "automation": id,
            "name": bot.as_ref().map(|bot| &bot.definition.name),
            "paused": paused,
            "permission_mode": mode,
            "every": devices.every,
            "devices": devices.devices,
        }),
        human,
    })
}

/// `error`, and how to see which devices are linked if one of `named` isn't.
fn with_devices_hint(mut error: AppError, named: &[String]) -> AppError {
    const HINT: &str = "`cagents device list` shows the devices that are.";
    let mut named = named.iter();
    // A daemon from before says it itself.
    if named.any(|device| error.message.contains(&not_linked(device)))
        && !error.message.contains(HINT)
    {
        error.message = format!("{} {HINT}", error.message);
    }
    error
}

/// What choosing a device for the bot `name` agrees to.
fn decides(name: &str, paused: bool, access: Option<&str>) -> String {
    let name = cagents::hidden_text::shown_line(name);
    let access = access.map_or_else(|| "its agent's default".into(), super::super::format::plain);
    if paused {
        format!(
            "{name} is paused. Once on, it decides permission prompts on this computer, with permissions: {access}"
        )
    } else {
        format!("{name} decides permission prompts on this computer, with permissions: {access}")
    }
}

fn human(devices: &Devices) -> String {
    let mut lines = Vec::new();
    if devices.every {
        lines.push("It answers every device you link.".to_owned());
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
/// automations that answer every device, as data and as text. Neither where
/// there are none.
pub(in crate::control) fn linked(client: &mut ControlClient, device: &str) -> (Value, String) {
    let linked = client.prompt_devices(Ask::Linked {
        device: device.into(),
    });
    match linked {
        Ok(Some(Reply::Linked(linked))) => (json!(linked), says(&linked, device)),
        // One too old to answer other devices has nothing to say.
        Ok(_) => (Value::Null, String::new()),
        Err(error) => (
            json!({ "error": error.to_string() }),
            format!(
                "\nA bot that answers every device can't decide {device}'s permission prompts yet ({error}). Choose {device} with `cagents bot devices`, in a terminal outside cagents."
            ),
        ),
    }
}

fn says(linked: &Linked, device: &str) -> String {
    // The one that decides, or would if it were on.
    let Some(name) = linked.automations.first() else {
        return String::new();
    };
    let name = cagents::hidden_text::shown_line(name);
    if !linked.confirmed {
        format!(
            "\n{name} can't decide its permission prompts until you choose {device} with `cagents bot devices`, in a terminal outside cagents."
        )
    } else if linked.paused {
        format!(
            "\n{name} is paused. Once on, it may decide {device}'s permission prompts on this computer."
        )
    } else {
        format!("\n{name} may now decide its permission prompts on this computer.")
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
    fn the_devices_say_how_each_stands() {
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
        assert_eq!(
            human(&linked),
            "It answers every device you link.\n\
             laptop: chosen\n\
             media-box: stopped on the device\n\
             new: waiting for you to choose it\n\
             old: chosen, not told yet, needs a cagents update there\n\
             hint: `--every NAME` chooses one it was stopped on again"
        );
        assert_eq!(
            decides("Reviewer", false, Some("Full access")),
            "Reviewer decides permission prompts on this computer, with permissions: Full access"
        );
        assert_eq!(
            decides("Reviewer", true, None),
            "Reviewer is paused. Once on, it decides permission prompts on this computer, with permissions: its agent's default"
        );
    }

    #[test]
    fn one_not_linked_says_how_to_see_which_are() {
        let told = |message: &str| {
            let error = AppError::new("protocol", message);
            with_devices_hint(error, &["laptop".into(), "elsewhere".into()]).message
        };
        let hinted = "elsewhere is not linked to this computer. `cagents device list` shows the devices that are.";
        assert_eq!(told("elsewhere is not linked to this computer."), hinted);
        assert_eq!(told(hinted), hinted);
        assert_eq!(told("The store is busy."), "The store is busy.");
    }

    #[test]
    fn linking_names_only_the_bot_that_decides() {
        let said = |automations: &[&str], confirmed, paused| {
            let linked = Linked {
                automations: automations.iter().map(|&name| name.into()).collect(),
                confirmed,
                paused,
            };
            says(&linked, "laptop")
        };
        let two = ["Reviewer", "Other"];
        assert_eq!(
            said(&two, true, false),
            "\nReviewer may now decide its permission prompts on this computer."
        );
        assert_eq!(
            said(&two, false, false),
            "\nReviewer can't decide its permission prompts until you choose laptop with `cagents bot devices`, in a terminal outside cagents."
        );
        assert_eq!(
            said(&two, true, true),
            "\nReviewer is paused. Once on, it may decide laptop's permission prompts on this computer."
        );
        assert_eq!(said(&[], true, false), "");
    }
}
