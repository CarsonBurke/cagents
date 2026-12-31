//! `cagents device`: links between this computer and its saved devices, and
//! whether sessions here may use them. See [`cagents::device_trust`].

use super::*;
use cagents::automations::prompts::remote::{Answerer, Answering};
use cagents::device_trust::{DeviceRelayStatus, LinkKey, LinkStatus, RelayState, Reply, Request};

use cagents::control::grammar::devices::*;

pub(super) fn execute(command: DeviceCommand) -> Result<CommandOutput, AppError> {
    if let DeviceCommand::Update {
        name,
        yes,
        wait_for_idle,
        interrupt: _,
        check,
        follow,
        before,
        controlled,
    } = command
    {
        if check {
            return check_update(&name);
        }
        let run = if follow {
            Run::Follow { before }
        } else {
            Run::Update(cagents::device::provision::Options { yes, wait_for_idle })
        };
        return update(&name, run, controlled);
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
    let mut local = authenticated_daemon_client()?;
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
            let (bots, prompts) = super::automations::devices::linked(&mut local, &name);
            Ok(CommandOutput {
                command: "device.link",
                data: json!({ "device": name, "host": device.host, "agents_allowed": allow_agents, "permission_prompts": bots }),
                human: if allow_agents {
                    format!(
                        "Linked {name}. Agents on this computer may use it and list the chats and terminals running there, whose titles can quote a first prompt.{prompts}"
                    )
                } else {
                    format!(
                        "Linked {name}. No agent here may use it yet; allow it with `cagents device allow-agents {name}`.{prompts}"
                    )
                },
            })
        }
        DeviceCommand::Update { .. } | DeviceCommand::RetireWindow { .. } => {
            unreachable!("handled before the local daemon")
        }
        DeviceCommand::Answering { stop } => answering(&mut local, stop.as_deref()),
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

/// What `cagents device update` does about the device's update.
enum Run {
    Update(cagents::device::provision::Options),
    /// Only finds out how the one under way ends.
    Follow {
        before: Option<String>,
    },
}

/// `cagents device update`: needs no daemon on this computer, only the
/// device's SSH connection and this computer's installed build.
fn update(name: &str, run: Run, controlled: bool) -> Result<CommandOutput, AppError> {
    use cagents::device::provision::{self, Outcome, Step};
    let device = saved(name)?;
    cagents::device::select(Some(name)).map_err(|error| AppError::new("device", error))?;
    let mut version = cagents::version().to_owned();
    let terminal = io::stderr().is_terminal();
    let control = std::sync::Arc::new(provision::Control::default());
    if controlled {
        let (control, name) = (control.clone(), name.to_owned());
        std::thread::Builder::new()
            .name("device-update-control".into())
            .spawn(move || {
                if cancel_when_asked(io::stdin().lock(), &control)
                    == provision::Cancelling::OnceUnpacked
                {
                    say(format_args!("Cancelling once {name} finishes unpacking…\n"));
                }
            })
            .map_err(|error| AppError::new("device", error))?;
    }
    // Without a terminal, such as under the app, each tenth is a line of its own.
    let mut reported_tenth = None;
    let mut note = None;
    let mut progress = |step: Step| {
        let line = match step {
            Step::Inspecting => format!("Checking {name}…"),
            Step::Sending { read, total } => {
                let percent = read.saturating_mul(100) / total.max(1);
                if terminal {
                    let end = if percent >= 100 { "\n" } else { "" };
                    say(format_args!(
                        "\rSending cagents {version} to {name}: {percent}%{end}"
                    ));
                } else if reported_tenth.replace(percent / 10) != Some(percent / 10) {
                    say(format_args!(
                        "Sending cagents {version} to {name}: {percent}%\n"
                    ));
                }
                return;
            }
            Step::Installing => format!("Unpacking cagents {version} on {name}…"),
            Step::Upgrading => {
                format!("Handing {name}'s background service over to cagents {version}…")
            }
            Step::Committed => {
                if controlled {
                    // The result follows on a line of its own.
                    print_event(&json!({ "event": "cancel", "available": false }));
                }
                return;
            }
            Step::LinkLost => {
                format!("Lost the connection to {name}. It may still be updating; looking again…")
            }
            Step::Following => format!("{name} is still updating…"),
            Step::Verifying => format!("Connecting to {name}…"),
            Step::Note(text) => {
                note = Some(text.to_owned());
                text.to_owned()
            }
        };
        say(format_args!("{line}\n"));
    };
    let outcome = match run {
        Run::Update(options) => provision::update(&device, options, &control, &mut progress),
        Run::Follow { before } => provision::follow(&device, before, &control, &mut progress),
    }
    .map_err(update_error)?;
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
        Outcome::Cancelled(cancelled) => ("cancelled", None, cancelled.describe(name)),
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
            // Only a cancellation is told in these words by the app.
            "message": (state == "cancelled").then_some(&human),
        }),
        human,
    })
}

/// Waits for `cancel` or the end of `input`, whose writer has gone, and
/// cancels the update.
fn cancel_when_asked(
    input: impl io::BufRead,
    control: &cagents::device::provision::Control,
) -> cagents::device::provision::Cancelling {
    let _ = input
        .lines()
        .map_while(Result::ok)
        .find(|line| line.trim() == "cancel");
    control.cancel()
}

/// Writes progress, which an update outlives: whoever read it may have gone,
/// and the device must still be left in order.
fn say(progress: std::fmt::Arguments) {
    write_or_drop(io::stderr().lock(), progress);
}

fn print_event(event: &Value) {
    write_or_drop(io::stdout().lock(), format_args!("{event}\n"));
}

fn write_or_drop(mut to: impl io::Write, text: std::fmt::Arguments) {
    let _ = to.write_fmt(text).and_then(|()| to.flush());
}

/// An update whose end isn't known is a kind of its own, with what a later
/// `--follow` needs to find out.
fn update_error(error: io::Error) -> AppError {
    match error.downcast::<cagents::device::provision::Unsettled>() {
        Ok(unsettled) => AppError {
            kind: "device_update_unsettled",
            message: unsettled.to_string(),
            details: Some(json!({ "lost": unsettled.lost, "before": unsettled.before })),
        },
        Err(error) => AppError::new("device", error),
    }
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
            format!(
                "Agents on this computer may now use {name} and list the chats and terminals running there, whose titles can quote a first prompt."
            )
        } else {
            format!(
                "Agents on this computer may no longer use {name}. Agents they started there keep running."
            )
        },
    })
}

/// The linked computers whose bots answer the prompts here, once `stop` is
/// stopped.
fn answering(client: &mut ControlClient, stop: Option<&str>) -> Result<CommandOutput, AppError> {
    let mut ask = |request| {
        client
            .device_answerers(request)
            .map_err(protocol_error)?
            .ok_or_else(|| {
                AppError::new(
                    "unsupported",
                    "The running daemon is too old to say which computers answer the prompts here. Restart cagents to update it.",
                )
            })
    };
    let mut answerers = ask(Answering::Read)?;
    let mut stopped = None;
    if let Some(stop) = stop {
        let computer = named(&answerers, stop)?.clone();
        answerers = ask(Answering::Stop {
            peer: computer.peer,
        })?;
        stopped = Some(computer);
    }
    let human = match &stopped {
        Some(computer) => format!(
            "{} no longer answers the permission prompts here.\nTo let it answer again, go to that computer and choose this device for its bot.",
            cagents::hidden_text::shown_line(&computer.computer)
        ),
        None => list_answerers(&answerers),
    };
    Ok(CommandOutput {
        command: "device.answering",
        data: json!({ "stopped": stopped.map(|computer| computer.peer), "computers": answerers }),
        human,
    })
}

/// The one of `answerers` that `name` is the name or ID of.
fn named<'a>(answerers: &'a [Answerer], name: &str) -> Result<&'a Answerer, AppError> {
    let is = |answerer: &&Answerer| {
        answerer.peer.to_string() == name
            || cagents::hidden_text::shown_line(&answerer.computer) == name
    };
    let mut named = answerers.iter().filter(is);
    match (named.next(), named.next()) {
        (Some(one), None) => Ok(one),
        (Some(_), Some(_)) => Err(AppError::new(
            "device",
            format!(
                "More than one computer here is named {name}. Give its ID instead, from `cagents device answering`."
            ),
        )),
        (None, _) => Err(AppError::new(
            "device",
            format!(
                "No computer named {name} answers the permission prompts here. See `cagents device answering`."
            ),
        )),
    }
}

fn list_answerers(answerers: &[Answerer]) -> String {
    if answerers.is_empty() {
        return "No other computer answers the permission prompts here.".into();
    }
    let lines = answerers.iter().map(|answerer| {
        let bots = answerer.automations.iter();
        let bots: Vec<_> = bots
            .map(|bot| cagents::hidden_text::shown_line(bot).into_owned())
            .collect();
        format!(
            "{}: {} ({})",
            cagents::hidden_text::shown_line(&answerer.computer),
            bots.join(", "),
            answerer.peer
        )
    });
    lines
        .chain(["hint: `cagents device answering --stop COMPUTER` stops one".into()])
        .collect::<Vec<_>>()
        .join("\n")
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
        .ok_or_else(|| {
            AppError::new(
                "device",
                format!(
                    "No saved device is named {name}. Add it with “Connect to a device” in the app, or to {}.",
                    cagents::device::configuration_path()
                        .map(|path| path.display().to_string())
                        .unwrap_or_else(|_| "devices.json".into())
                ),
            )
        })
}

/// Runs `request` as the user on the device `name`, over its SSH bridge. An
/// agent with Full approvals here does so too: the device knows this
/// computer's sessions only by the link this makes or ends.
fn on_device<T>(
    name: &str,
    request: impl FnOnce(&mut ControlClient) -> Result<T, ControlError>,
) -> Result<(), AppError> {
    cagents::device::select(Some(name)).map_err(|error| AppError::new("device", error))?;
    let person = Authority::default();
    cagents::device::prepare_with(person.clone()).map_err(super::device_app_error)?;
    let mut remote = control_daemon_client_as(&person)?;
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
        "No saved devices. Add one with “Connect to a device” in the app.".to_owned()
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
    fn a_computer_is_stopped_by_its_name_unless_another_has_it() {
        let answerer = |peer, computer: &str| Answerer {
            peer: uuid::Uuid::from_u128(peer),
            computer: computer.into(),
            automations: vec!["Permission reviewer".into()],
        };
        let all = [answerer(1, "desk"), answerer(2, "desk"), answerer(3, "nuc")];
        assert_eq!(named(&all, "nuc").unwrap(), &all[2]);
        assert!(named(&all, "desk").unwrap_err().message.contains("ID"));
        let id = all[1].peer.to_string();
        assert_eq!(named(&all, &id).unwrap(), &all[1]);
        assert!(named(&all, "laptop").is_err());
        assert_eq!(
            list_answerers(&all[2..]),
            format!(
                "nuc: Permission reviewer ({})\nhint: `cagents device answering --stop COMPUTER` stops one",
                all[2].peer
            )
        );
        // A computer names itself, so it can't pass for another line.
        let hostile = [answerer(4, "nuc\nlaptop\u{202e}")];
        assert_eq!(list_answerers(&hostile).lines().count(), 2);
        assert!(!list_answerers(&hostile).contains('\u{202e}'));
    }

    #[test]
    fn a_window_cancels_by_asking_or_by_going() {
        use cagents::device::provision::{Cancelling, Control};
        for input in ["cancel\n", "wait\ncancel\nmore\n", ""] {
            assert_eq!(
                cancel_when_asked(input.as_bytes(), &Control::default()),
                Cancelling::Stopping,
                "{input:?}"
            );
        }
    }

    #[test]
    fn progress_nobody_reads_is_dropped() {
        let (reader, writer) = io::pipe().unwrap();
        write_or_drop(&writer, format_args!("Sending: 20%\n"));
        drop(reader);
        for percent in [30, 100] {
            write_or_drop(&writer, format_args!("Sending: {percent}%\n"));
        }
    }

    /// Its progress is lost with the window, and the update is cancelled.
    #[test]
    fn a_window_that_closes_midway_cancels_and_nothing_fails() {
        use cagents::device::provision::{Cancelling, Control};
        let (window, cli) = std::os::unix::net::UnixStream::pair().unwrap();
        write_or_drop(&cli, format_args!("Sending: 20%\n"));
        drop(window);
        write_or_drop(&cli, format_args!("Sending: 30%\n"));
        let control = Control::default();
        let asked = cancel_when_asked(io::BufReader::new(&cli), &control);
        assert_eq!(asked, Cancelling::Stopping);
        write_or_drop(&cli, format_args!("Update cancelled.\n"));
    }

    #[test]
    fn an_update_whose_end_is_unknown_says_what_to_follow() {
        let unsettled = cagents::device::provision::Unsettled {
            device: "build-host".into(),
            lost: true,
            before: Some("earlier".into()),
        };
        let error = update_error(unsettled.into());
        assert_eq!(error.kind, "device_update_unsettled");
        assert_eq!(
            error.details,
            Some(json!({ "lost": true, "before": "earlier" }))
        );
        assert!(!error.message.contains("did not"), "{}", error.message);
        let refused = update_error(io::Error::other("no space left"));
        assert_eq!((refused.kind, refused.details), ("device", None));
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
