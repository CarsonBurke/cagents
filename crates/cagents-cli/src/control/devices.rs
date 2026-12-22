//! `cagents device`: links between this computer and its saved devices, and
//! whether sessions here may use them. See [`cagents::device_trust`].

use super::*;
use cagents::automations::{
    Request as AutomationRequest, Response as AutomationResponse, prompts::PromptDevice,
};
use cagents::device_trust::{DeviceRelayStatus, LinkKey, LinkStatus, RelayState, Reply, Request};

use cagents::control::grammar::devices::*;

pub(super) fn execute(command: DeviceCommand) -> Result<CommandOutput, AppError> {
    if let DeviceCommand::Update {
        name,
        yes,
        wait_for_idle,
        interrupt: _,
        check,
    } = command
    {
        if check {
            return check_update(&name);
        }
        return update(
            &name,
            cagents::device::provision::Options { yes, wait_for_idle },
        );
    }
    if let DeviceCommand::RetireWindow {
        slot,
        offline_data_dir,
        apply_offline,
        legacy_fresh,
    } = command
    {
        return retire_window(&offline_data_dir, &slot, apply_offline, legacy_fresh);
    }
    // This computer's daemon first: selecting the device routes every later
    // connection there.
    let mut local = control_daemon_client()?;
    if let DeviceCommand::AllowPrompts { name } = command {
        return set_prompts_allowed(&mut local, name, true);
    }
    if let DeviceCommand::DenyPrompts { name } = command {
        return set_prompts_allowed(&mut local, name, false);
    }
    let mut trust = |request| local.device_trust(request).map_err(protocol_error);
    match command {
        DeviceCommand::List => {
            let links = trust(Request::Links)?;
            let relay = local
                .device_relay_statuses()
                .ok()
                .flatten()
                .unwrap_or_default();
            let prompts =
                prompt_devices(&mut local, AutomationRequest::PromptDevices).unwrap_or_default();
            list(&links, &relay, &prompts)
        }
        DeviceCommand::Link { name, allow_agents } => {
            let device = saved(&name)?;
            let peer = link_peer(&links(trust(Request::Links)?), &name);
            let key = LinkKey::generate().map_err(|error| AppError::new("device", error))?;
            on_device(&name, |remote| {
                remote.device_trust(Request::RegisterPeer {
                    peer,
                    label: label(),
                    key: key.clone(),
                })
            })?;
            trust(Request::SaveLink {
                device: name.clone(),
                peer,
                key,
                agents_allowed: allow_agents,
            })?;
            Ok(CommandOutput {
                command: "device.link",
                data: json!({ "device": name, "host": device.host, "agents_allowed": allow_agents }),
                human: if allow_agents {
                    format!("Linked {name}. Sessions on this computer may use it.")
                } else {
                    format!(
                        "Linked {name}. No session here may use it yet; allow it with `cagents device allow-agents {name}`."
                    )
                },
            })
        }
        DeviceCommand::Update { .. }
        | DeviceCommand::RetireWindow { .. }
        | DeviceCommand::AllowPrompts { .. }
        | DeviceCommand::DenyPrompts { .. } => unreachable!("handled above"),
        DeviceCommand::AllowAgents { name } => set_allowed(&mut trust, name, true),
        DeviceCommand::DenyAgents { name } => set_allowed(&mut trust, name, false),
        DeviceCommand::Unlink { name } => {
            let Reply::Removed { peer } = trust(Request::RemoveLink {
                device: name.clone(),
            })?
            else {
                return Err(AppError::new("device", "unexpected reply to unlinking"));
            };
            let Some(peer) = peer else {
                return Err(AppError::new(
                    "device",
                    format!("{name} is not linked to this computer"),
                ));
            };
            // The key is gone here, so nothing can sign for this link again;
            // forgetting it on the device only tidies up.
            let forgotten = on_device(&name, |remote| {
                remote.device_trust(Request::ForgetPeer { peer })
            });
            let human = match &forgotten {
                Ok(()) => format!("Unlinked {name}."),
                Err(error) => format!(
                    "Unlinked {name} here. {name} could not be reached to forget this computer ({}); it can no longer act for sessions here either way.",
                    error.message
                ),
            };
            Ok(CommandOutput {
                command: "device.unlink",
                data: json!({ "device": name, "device_forgot": forgotten.is_ok() }),
                human,
            })
        }
    }
}

fn retire_window(
    data: &Path,
    slot: &str,
    apply: bool,
    legacy_fresh: bool,
) -> Result<CommandOutput, AppError> {
    use cagents::device::window_retirement::{self, ARCHIVE_DIRECTORY, Status};

    let status = window_retirement::retire(data, slot, apply, legacy_fresh)
        .map_err(|error| AppError::new("device.retire-window", error))?;
    let archive = data.join(ARCHIVE_DIRECTORY);
    let directory = archive.display();
    let (state, human) = match status {
        Status::Pending => (
            "pending",
            format!("Would archive window {slot} in {directory}"),
        ),
        Status::Archived => ("archived", format!("Archived window {slot} in {directory}")),
        Status::AlreadyArchived => (
            "already_archived",
            format!("Window {slot} is already archived in {directory}"),
        ),
    };
    Ok(CommandOutput {
        command: "device.retire-window",
        data: json!({ "slot": slot, "archive": archive, "state": state }),
        human,
    })
}

/// `cagents device update --check`: what an update would do, from the same
/// inspection, with nothing sent.
fn check_update(name: &str) -> Result<CommandOutput, AppError> {
    use cagents::device::provision::Check;
    let device = saved(name)?;
    cagents::device::select(Some(name)).map_err(|error| AppError::new("device", error))?;
    let (check, note) = cagents::device::provision::check(&device)
        .map_err(|error| AppError::new("device", error))?;
    let ours = cagents::terminal_ipc::PROTOCOL_VERSION;
    let (state, protocol, human) = match check {
        Check::Compatible => (
            "compatible",
            None,
            format!("{name} can already be used from this computer (protocol {ours})."),
        ),
        Check::Update { protocol } => (
            "update",
            protocol,
            format!(
                "{name} runs an older cagents{}; `cagents device update {name}` installs this computer's version there.",
                protocol.map_or_else(String::new, |protocol| format!(" (protocol {protocol})"))
            ),
        ),
        Check::UpdateWhenStopped { protocol } => (
            "update_when_stopped",
            Some(protocol),
            cagents::device::Incompatible {
                device: name.to_owned(),
                actual: protocol,
            }
            .to_string(),
        ),
        Check::Install => (
            "install",
            None,
            format!(
                "{name} has no cagents; `cagents device update {name}` installs this computer's version there."
            ),
        ),
        Check::Newer { protocol } => (
            "newer",
            Some(protocol),
            format!(
                "{name} runs a newer cagents (protocol {protocol}) than this computer (protocol {ours}); update cagents on this computer."
            ),
        ),
    };
    Ok(CommandOutput {
        command: "device.update.check",
        data: json!({
            "device": name,
            "state": state,
            "protocol": protocol,
            "expected": ours,
            "note": note,
        }),
        human: match &note {
            Some(note) => format!("{human}\n{note}"),
            None => human,
        },
    })
}

/// `cagents device update`: needs no daemon on this computer, only the
/// device's SSH connection and this computer's installed build.
fn update(
    name: &str,
    options: cagents::device::provision::Options,
) -> Result<CommandOutput, AppError> {
    use cagents::device::provision::{Outcome, Step};
    let device = saved(name)?;
    cagents::device::select(Some(name)).map_err(|error| AppError::new("device", error))?;
    let mut version = cagents::version().to_owned();
    let terminal = io::stderr().is_terminal();
    // Without a terminal, such as under the app, each tenth is a line of its own.
    let mut reported_tenth = None;
    let mut note = None;
    let mut progress = |step: Step| {
        let line = match step {
            Step::Inspecting => format!("Checking {name}…"),
            Step::Sending { read, total } => {
                let percent = read.saturating_mul(100) / total.max(1);
                if terminal {
                    eprint!("\rSending cagents {version} to {name}: {percent}%");
                    if percent >= 100 {
                        eprintln!();
                    }
                } else if reported_tenth.replace(percent / 10) != Some(percent / 10) {
                    eprintln!("Sending cagents {version} to {name}: {percent}%");
                }
                return;
            }
            Step::Installing => format!("Unpacking cagents {version} on {name}…"),
            Step::Upgrading => format!("Handing {name}'s daemon over to cagents {version}…"),
            Step::Verifying => format!("Connecting to {name}…"),
            Step::Note(text) => {
                note = Some(text.to_owned());
                text.to_owned()
            }
        };
        eprintln!("{line}");
    };
    let outcome = cagents::device::provision::update(&device, options, &mut progress)
        .map_err(|error| AppError::new("device", error))?;
    let protocol = cagents::terminal_ipc::PROTOCOL_VERSION;
    let (state, sent, human) = match outcome {
        Outcome::AlreadyCompatible { running: true } => (
            "compatible",
            None,
            format!(
                "{name} already runs a daemon this computer can use (protocol {protocol}). Nothing changed."
            ),
        ),
        Outcome::AlreadyCompatible { running: false } => (
            "compatible",
            None,
            format!("{name}'s cagents already uses protocol {protocol}. Nothing changed."),
        ),
        Outcome::Updated {
            sent,
            version: installed,
        } => {
            version = installed;
            (
                "updated",
                sent,
                format!("Updated cagents to {version} on {name}."),
            )
        }
        Outcome::Installed { sent } => (
            "installed",
            Some(sent),
            format!("Installed cagents {version} on {name}. Its daemon starts when you connect."),
        ),
    };
    Ok(CommandOutput {
        command: "device.update",
        data: json!({
            "device": name,
            "state": state,
            "version": version,
            "protocol": protocol,
            "sent_bytes": sent,
            // Already printed with the progress, for the app to keep.
            "note": note,
        }),
        human,
    })
}

fn set_allowed(
    trust: &mut impl FnMut(Request) -> Result<Reply, AppError>,
    name: String,
    allowed: bool,
) -> Result<CommandOutput, AppError> {
    trust(Request::SetAgentsAllowed {
        device: name.clone(),
        allowed,
    })?;
    Ok(CommandOutput {
        command: if allowed {
            "device.allow_agents"
        } else {
            "device.deny_agents"
        },
        data: json!({ "device": name, "agents_allowed": allowed }),
        human: if allowed {
            format!("Sessions on this computer may now use {name}.")
        } else {
            format!(
                "Sessions on this computer may no longer use {name}. Agents they started there keep running."
            )
        },
    })
}

/// Asks about, or sets, which devices' prompts automations here answer.
fn prompt_devices(
    local: &mut ControlClient,
    request: AutomationRequest,
) -> Result<Vec<PromptDevice>, AppError> {
    match local
        .automation_with_visibility(effective_authority(), request)
        .map_err(protocol_error)?
    {
        AutomationResponse::PromptDevices(devices) => Ok(devices),
        _ => Err(AppError::new("device", "unexpected reply about prompts")),
    }
}

fn set_prompts_allowed(
    local: &mut ControlClient,
    name: String,
    allowed: bool,
) -> Result<CommandOutput, AppError> {
    let request = AutomationRequest::SetPromptDevice {
        device: name.clone(),
        allowed,
    };
    prompt_devices(local, request)?;
    Ok(CommandOutput {
        command: if allowed {
            "device.allow_prompts"
        } else {
            "device.deny_prompts"
        },
        data: json!({ "device": name, "prompts_allowed": allowed }),
        human: if allowed {
            format!(
                "Automations on this computer that answer prompts in every project may now answer {name}'s."
            )
        } else {
            format!("Automations on this computer no longer answer prompts on {name}.")
        },
    })
}

/// The identity this computer links to `device` with. Linking again
/// replaces only the key: this computer keeps its identity on the device, so
/// the agents its sessions started there stay theirs.
fn link_peer(links: &[LinkStatus], device: &str) -> uuid::Uuid {
    links
        .iter()
        .find(|link| link.device == device)
        .map_or_else(uuid::Uuid::new_v4, |link| link.peer)
}

fn links(reply: Reply) -> Vec<LinkStatus> {
    match reply {
        Reply::Links(links) => links,
        _ => Vec::new(),
    }
}

fn saved(name: &str) -> Result<cagents::device::Device, AppError> {
    cagents::device::list()
        .map_err(|error| AppError::new("device", error))?
        .into_iter()
        .find(|device| device.name == name)
        .ok_or_else(|| {
            AppError::new(
                "device",
                format!(
                    "No saved device is named {name}. Add it with Connect to a device… in the app, or to {}.",
                    cagents::device::configuration_path()
                        .map(|path| path.display().to_string())
                        .unwrap_or_else(|_| "devices.json".into())
                ),
            )
        })
}

/// Runs `request` as the user on the device `name`, over its SSH bridge.
fn on_device<T>(
    name: &str,
    request: impl FnOnce(&mut ControlClient) -> Result<T, ControlError>,
) -> Result<(), AppError> {
    cagents::device::select(Some(name)).map_err(|error| AppError::new("device", error))?;
    cagents::device::prepare().map_err(super::device_app_error)?;
    let mut remote = control_daemon_client()?;
    request(&mut remote).map_err(protocol_error)?;
    Ok(())
}

/// How the device names this computer.
fn label() -> String {
    let mut buffer = [0u8; 256];
    // SAFETY: the pointer and length describe `buffer`, which outlives the
    // call; gethostname writes at most that many bytes into it.
    if unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len()) } != 0 {
        return "another computer".into();
    }
    std::ffi::CStr::from_bytes_until_nul(&buffer)
        .ok()
        .and_then(|name| name.to_str().ok())
        .filter(|name| !name.is_empty())
        .map_or_else(|| "another computer".into(), str::to_owned)
}

const CLI_REASON_CHARS: usize = 72;

fn relay_label(state: &RelayState) -> std::borrow::Cow<'static, str> {
    match state {
        RelayState::Connecting => "connecting".into(),
        RelayState::Connected => "connected".into(),
        RelayState::BackingOff { reason } => {
            let trimmed: String = reason.split_whitespace().collect::<Vec<_>>().join(" ");
            if trimmed.is_empty() {
                "backing off".into()
            } else if trimmed.chars().count() > CLI_REASON_CHARS {
                let short: String = trimmed.chars().take(CLI_REASON_CHARS).collect();
                format!("backing off ({}…)", short.trim_end()).into()
            } else {
                format!("backing off ({trimmed})").into()
            }
        }
        RelayState::NeedsUpdate => "waiting for update".into(),
    }
}

fn relay_json_state(state: &RelayState) -> &'static str {
    match state {
        RelayState::Connecting => "connecting",
        RelayState::Connected => "connected",
        RelayState::BackingOff { .. } => "backing_off",
        RelayState::NeedsUpdate => "needs_update",
    }
}

fn list(
    reply: &Reply,
    relay: &[DeviceRelayStatus],
    prompts: &[PromptDevice],
) -> Result<CommandOutput, AppError> {
    let Reply::Links(links) = reply else {
        return Err(AppError::new("device", "unexpected reply to listing links"));
    };
    let devices = cagents::device::list().map_err(|error| AppError::new("device", error))?;
    Ok(format_device_list(&devices, links, relay, prompts))
}

fn format_device_list(
    devices: &[cagents::device::Device],
    links: &[LinkStatus],
    relay: &[DeviceRelayStatus],
    prompts: &[PromptDevice],
) -> CommandOutput {
    let prompts = |device: &cagents::device::Device| {
        prompts
            .iter()
            .find(|grant| grant.device == device.name && grant.allowed)
    };
    let rows: Vec<Value> = devices
        .iter()
        .map(|device| {
            let link = links.iter().find(|link| link.device == device.name);
            let relay_state = link
                .filter(|link| link.agents_allowed)
                .and_then(|_| relay.iter().find(|entry| entry.device == device.name))
                .map(|entry| &entry.state);
            let mut row = json!({
                "name": device.name,
                "host": device.host,
                "linked": link.is_some(),
                "agents_allowed": link.is_some_and(|link| link.agents_allowed),
                "relay": relay_state.map(relay_json_state),
                "prompts_allowed": prompts(device).is_some(),
            });
            if let Some(RelayState::BackingOff { reason }) = relay_state {
                row["relay_error"] = json!(reason);
            }
            if let Some(state) = prompts(device).and_then(|grant| grant.state.as_ref()) {
                row["prompts_relay"] = json!(relay_json_state(state));
                if let RelayState::BackingOff { reason } = state {
                    row["prompts_relay_error"] = json!(reason);
                }
            }
            row
        })
        .collect();
    let human = if devices.is_empty() {
        "No saved devices. Add one with Connect to a device… in the app.".to_owned()
    } else {
        let mut lines = vec![format!(
            "{:<16}  {:<24}  {:<12}  {:<12}  {}",
            "DEVICE", "SSH HOST", "AGENTS", "RELAY", "PROMPTS"
        )];
        for device in devices {
            let link = links.iter().find(|link| link.device == device.name);
            let relay_state = link
                .filter(|link| link.agents_allowed)
                .and_then(|_| relay.iter().find(|entry| entry.device == device.name))
                .map(|entry| &entry.state);
            lines.push(format!(
                "{:<16}  {:<24}  {:<12}  {:<12}  {}",
                device.name,
                device.host,
                match link {
                    None => "not linked",
                    Some(link) if link.agents_allowed => "allowed",
                    Some(_) => "not allowed",
                },
                relay_state.map_or_else(|| "-".into(), relay_label),
                match (link, prompts(device)) {
                    (None, _) => "-".into(),
                    (Some(_), None) => "not allowed".into(),
                    // Nothing connects while no automation would answer them.
                    (Some(_), Some(PromptDevice { state: None, .. })) => "allowed".into(),
                    (
                        Some(_),
                        Some(PromptDevice {
                            state: Some(state), ..
                        }),
                    ) => format!("allowed, {}", relay_label(state)),
                },
            ));
        }
        lines.join("\n")
    };
    CommandOutput {
        command: "device.list",
        data: json!({ "devices": rows }),
        human,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linking_again_keeps_this_computers_identity_on_the_device() {
        let link = |device: &str| LinkStatus {
            device: device.into(),
            peer: uuid::Uuid::new_v4(),
            agents_allowed: true,
            linked_at: 0,
        };
        let links = [link("laptop"), link("fw16")];
        assert_eq!(link_peer(&links, "fw16"), links[1].peer);
        let fresh = link_peer(&links, "devx");
        assert!(links.iter().all(|link| link.peer != fresh));
        assert_ne!(fresh, link_peer(&links, "devx"));
    }

    #[test]
    fn device_list_formats_relay_states_in_human_and_json_output() {
        let device = |name: &str, host: &str| cagents::device::Device {
            name: name.into(),
            host: host.into(),
            executable: String::new(),
        };
        let link = |name: &str, agents_allowed: bool| LinkStatus {
            device: name.into(),
            peer: uuid::Uuid::new_v4(),
            agents_allowed,
            linked_at: 0,
        };
        let devices = vec![
            device("buildbox", "build.example"),
            device("lab", "lab.example"),
            device("legacy", "legacy.example"),
            device("denied", "denied.example"),
            device("plain", "plain.example"),
        ];
        let links = vec![
            link("buildbox", true),
            link("lab", true),
            link("legacy", true),
            link("denied", false),
        ];
        let relay = vec![
            DeviceRelayStatus {
                device: "buildbox".into(),
                state: RelayState::Connected,
            },
            DeviceRelayStatus {
                device: "lab".into(),
                state: RelayState::BackingOff {
                    reason: "connection refused".into(),
                },
            },
            DeviceRelayStatus {
                device: "legacy".into(),
                state: RelayState::NeedsUpdate,
            },
            DeviceRelayStatus {
                device: "denied".into(),
                state: RelayState::Connected,
            },
        ];

        let prompts = [
            ("buildbox", true, Some(RelayState::Connected)),
            ("lab", true, None),
            ("legacy", false, None),
        ]
        .map(|(device, allowed, state)| PromptDevice {
            device: device.into(),
            allowed,
            state,
        });

        let out = format_device_list(&devices, &links, &relay, &prompts);
        let ends = |row: usize, text: &str| {
            let line = out.human.lines().nth(row).unwrap();
            assert!(line.ends_with(text), "{line}");
        };
        ends(0, "PROMPTS");
        ends(1, "allowed, connected");
        ends(2, "  allowed");
        ends(3, "not allowed");
        ends(5, "-");
        assert_eq!(out.data["devices"][0]["prompts_allowed"], true);
        assert_eq!(out.data["devices"][0]["prompts_relay"], "connected");
        assert_eq!(out.data["devices"][2]["prompts_allowed"], false);

        assert!(out.human.contains("RELAY"), "{}", out.human);
        assert!(out.human.contains("connected"), "{}", out.human);
        assert!(
            out.human.contains("backing off (connection refused)"),
            "{}",
            out.human
        );
        assert!(out.human.contains("waiting for update"), "{}", out.human);

        let rows = out.data["devices"].as_array().unwrap();
        assert_eq!(rows[0]["relay"], "connected");
        assert!(rows[0].get("relay_error").is_none());
        assert_eq!(rows[1]["relay"], "backing_off");
        assert_eq!(rows[1]["relay_error"], "connection refused");
        assert_eq!(rows[2]["relay"], "needs_update");
        assert!(rows[3]["relay"].is_null());
        assert!(rows[4]["relay"].is_null());
    }
}
