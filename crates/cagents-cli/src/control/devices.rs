//! `cagents device`: links between this computer and its saved devices, and
//! whether sessions here may use them. See [`cagents::device_trust`].

use super::*;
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
    if let DeviceCommand::Add {
        name,
        host,
        executable,
    } = command
    {
        return add(&name, &host, &executable);
    }
    // This computer's daemon first: selecting the device routes every later
    // connection there.
    let mut local = control_daemon_client()?;
    let mut trust = |request| local.device_trust(request).map_err(protocol_error);
    match command {
        DeviceCommand::List => {
            let links = trust(Request::Links)?;
            let relay = local
                .device_relay_statuses()
                .ok()
                .flatten()
                .unwrap_or_default();
            list(&links, &relay)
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
                    format!("Linked {name}. Agents on this computer may use it.")
                } else {
                    format!(
                        "Linked {name}. No agent here may use it yet; allow it with `cagents device allow-agents {name}`."
                    )
                },
            })
        }
        DeviceCommand::Add { .. }
        | DeviceCommand::Update { .. }
        | DeviceCommand::RetireWindow { .. } => {
            unreachable!("handled before the local daemon")
        }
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
                    "Unlinked {name} here. {name} could not be reached to forget this computer ({}); it can no longer act for agents here either way.",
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

/// Saves a device as the Connect dialog does, for when no window is at hand.
fn add(name: &str, host: &str, executable: &str) -> Result<CommandOutput, AppError> {
    let device = new_device(name, host, executable)?;
    cagents::device::add(device.clone()).map_err(|error| AppError::new("device", error))?;
    Ok(CommandOutput {
        command: "device.add",
        data: json!({
            "device": device.name,
            "host": device.host,
            "executable": device.executable,
        }),
        human: format!(
            "Added {name}, at {}. Nothing has connected to it yet; open its window with `cagents --device {name} ui`.",
            device.host,
            name = device.name,
        ),
    })
}

/// The device these arguments describe, or which of them can't be right.
/// Storing it checks the same without saying which.
fn new_device(
    name: &str,
    host: &str,
    executable: &str,
) -> Result<cagents::device::Device, AppError> {
    let refused = |reason: &str| Err(AppError::new("device", reason));
    let (name, host, executable) = (name.trim(), host.trim(), executable.trim());
    cagents::device::validate_name(name).map_err(|error| AppError::new("device", error))?;
    if host.is_empty() {
        return refused("Give the SSH address: user@host, or a name from ~/.ssh/config.");
    }
    if host.starts_with('-') || host.contains(char::is_whitespace) {
        return refused("Give only the SSH address. A port or other option goes in ~/.ssh/config.");
    }
    if executable.is_empty() {
        return refused("--executable needs the path of cagents on that computer.");
    }
    Ok(cagents::device::Device {
        name: name.into(),
        host: host.into(),
        executable: executable.into(),
    })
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
    let (older, blocked) = match &check {
        Check::Older { version, blocked } => (Some(version.clone()), blocked.clone()),
        _ => (None, None),
    };
    let (state, protocol, human) = match check {
        Check::Compatible => (
            "compatible",
            None,
            format!("{name} can already be used from this computer (protocol {ours})."),
        ),
        Check::Older { version, blocked } => (
            "older",
            None,
            format!(
                "{name} can already be used from this computer, but runs an older release ({version}){}",
                blocked.map_or_else(
                    || format!(
                        "; `cagents device update {name}` installs this computer's version there."
                    ),
                    |blocked| format!(". It can't be updated from here: {blocked}"),
                )
            ),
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
            "version": older,
            "blocked": blocked,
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
            Step::Upgrading => {
                format!("Handing {name}'s background service over to cagents {version}…")
            }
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
                "{name} already runs a background service this computer can use (protocol {protocol}). Nothing changed."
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
            format!(
                "Installed cagents {version} on {name}. Its background service starts when you connect."
            ),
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
            format!("Agents on this computer may now use {name}.")
        } else {
            format!(
                "Agents on this computer may no longer use {name}. Agents they started there keep running."
            )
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
    cagents::device::saved(name)
        .map_err(|error| AppError::new("device", error))?
        .ok_or_else(|| AppError::new("device", cagents::device::not_saved(name)))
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

fn list(reply: &Reply, relay: &[DeviceRelayStatus]) -> Result<CommandOutput, AppError> {
    let Reply::Links(links) = reply else {
        return Err(AppError::new("device", "unexpected reply to listing links"));
    };
    let devices =
        cagents::device::list_with_problems().map_err(|error| AppError::new("device", error))?;
    Ok(format_device_list(&devices, links, relay))
}

fn format_device_list(
    devices: &[(cagents::device::Device, Option<String>)],
    links: &[LinkStatus],
    relay: &[DeviceRelayStatus],
) -> CommandOutput {
    let rows: Vec<Value> = devices
        .iter()
        .map(|(device, problem)| {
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
            });
            if let Some(RelayState::BackingOff { reason }) = relay_state {
                row["relay_error"] = json!(reason);
            }
            if let Some(reason) = problem {
                row["problem"] = json!(reason);
            }
            row
        })
        .collect();
    let human = if devices.is_empty() {
        "No saved devices. Add one with `cagents device add NAME HOST`, or with Connect to a device… in the app.".to_owned()
    } else {
        let mut lines = vec![format!(
            "{:<16}  {:<24}  {:<12}  {}",
            "DEVICE", "SSH HOST", "AGENTS", "RELAY"
        )];
        for (device, problem) in devices {
            let link = links.iter().find(|link| link.device == device.name);
            let relay_state = link
                .filter(|link| link.agents_allowed)
                .and_then(|_| relay.iter().find(|entry| entry.device == device.name))
                .map(|entry| &entry.state);
            lines.push(format!(
                "{:<16}  {:<24}  {:<12}  {}",
                device.name,
                printable(&device.host),
                match link {
                    None => "not linked",
                    Some(link) if link.agents_allowed => "allowed",
                    Some(_) => "not allowed",
                },
                // The relay stops for the same reason, which is told in full
                // beneath the table.
                match problem {
                    Some(_) => "can't connect".to_owned(),
                    None => relay_state
                        .map_or_else(|| "-".into(), |state| printable(&relay_label(state))),
                },
            ));
        }
        for reason in devices.iter().filter_map(|(_, problem)| problem.as_ref()) {
            lines.push(format!("\n{}", printable(reason)));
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
    fn a_device_to_add_is_checked_as_the_connect_dialog_checks_it() {
        let device = new_device(" build ", " me@10.0.0.4 ", "~/.local/bin/cagents").unwrap();
        assert_eq!(device.name, "build");
        assert_eq!(device.host, "me@10.0.0.4");
        let reason =
            |name, host, executable| new_device(name, host, executable).unwrap_err().message;
        assert!(reason("local", "me@studio", "cagents").contains("local is reserved"));
        assert!(reason("my studio", "me@studio", "cagents").contains("device names"));
        assert!(reason("studio", " ", "cagents").contains("SSH address"));
        for host in ["-p22", "ssh me@studio", "me@studio -p 22"] {
            assert!(
                reason("studio", host, "cagents").contains("only the SSH address"),
                "{host}"
            );
        }
        assert!(reason("studio", "me@studio", " ").contains("--executable"));
    }

    #[test]
    fn adding_a_device_is_the_persons_and_finds_cagents_where_it_is_installed() {
        use clap::Parser as _;
        #[derive(clap::Parser)]
        struct Line {
            #[command(subcommand)]
            command: DeviceCommand,
        }
        let line = Line::try_parse_from(["device", "add", "studio", "me@studio"]).unwrap();
        assert!(line.command.changes_access());
        let DeviceCommand::Add {
            name,
            host,
            executable,
        } = line.command
        else {
            panic!("parsed as another command");
        };
        assert_eq!((name.as_str(), host.as_str()), ("studio", "me@studio"));
        assert_eq!(executable, cagents::device::INSTALLED_EXECUTABLE);
        assert!(Line::try_parse_from(["device", "add", "studio"]).is_err());
    }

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
        let differ = "The saved IDs of split differ.";
        let link = |name: &str, agents_allowed: bool| LinkStatus {
            device: name.into(),
            peer: uuid::Uuid::new_v4(),
            agents_allowed,
            linked_at: 0,
        };
        let devices = vec![
            (device("buildbox", "build.example"), None),
            (device("lab", "lab.example"), None),
            (device("legacy", "legacy.example"), None),
            (device("denied", "denied.example"), None),
            (device("plain", "plain\u{1b}[2J\n.example"), None),
            (device("split", "split.example"), Some(differ.to_owned())),
        ];
        let links = vec![
            link("buildbox", true),
            link("lab", true),
            link("legacy", true),
            link("denied", false),
            link("split", true),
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
            DeviceRelayStatus {
                device: "split".into(),
                state: RelayState::BackingOff {
                    reason: differ.into(),
                },
            },
        ];

        let out = format_device_list(&devices, &links, &relay);
        assert!(out.human.contains("RELAY"), "{}", out.human);
        assert!(out.human.contains("connected"), "{}", out.human);
        assert!(
            out.human.contains("backing off (connection refused)"),
            "{}",
            out.human
        );
        assert!(out.human.contains("waiting for update"), "{}", out.human);
        // A host typed for a connection other than SSH can hold anything.
        assert!(!out.human.contains('\u{1b}'), "{:?}", out.human);
        assert!(
            out.human.contains(r"plain\u{1b}[2J\n.example"),
            "{}",
            out.human
        );
        // Said once, in full, beneath the table.
        assert!(out.human.contains("can't connect"), "{}", out.human);
        assert!(out.human.ends_with(differ), "{}", out.human);
        assert_eq!(out.human.matches(differ).count(), 1, "{}", out.human);

        let rows = out.data["devices"].as_array().unwrap();
        assert_eq!(rows[0]["relay"], "connected");
        assert!(rows[0].get("relay_error").is_none());
        assert_eq!(rows[1]["relay"], "backing_off");
        assert_eq!(rows[1]["relay_error"], "connection refused");
        assert_eq!(rows[2]["relay"], "needs_update");
        assert!(rows[3]["relay"].is_null());
        assert!(rows[4]["relay"].is_null());
        assert!(rows[4].get("problem").is_none());
        assert_eq!(rows[5]["problem"], differ);
    }
}
