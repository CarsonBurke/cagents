//! `cagents remote-access`: letting paired computers reach this one's SSH
//! server through `cagents-link serve`, which a systemd user unit keeps
//! running. docs/computer-links.md says what that lets whom do.
//!
//! What decides who gets in is the list in `access.json`, which
//! `cagents-link` reads, and the keys in `authorized_keys`, which sshd reads.
//! A computer is added to both only once the person has said at both
//! computers that the codes match, and removed from the first before the
//! second.
use super::*;
use cagents::{
    control::grammar::remote_access::RemoteAccessCommand,
    device::link::{self, PeerId},
    mobile::pairing::{AuthorizedKeys, PublicKey, computer_name},
};
use cagents_link::{
    access::{Access, Computer},
    link::ENDPOINT_KEY,
    pairing::{FromServe, Grant, Invitation, MESSAGE_LIMIT, PairingFailure, Status, ToServe},
};
use std::{
    io::{BufRead, BufReader},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, UdpSocket},
    os::unix::net::UnixStream,
};

mod unit;

/// How long `cagents-link` may take to answer what needs no person.
const ANSWER: Duration = Duration::from_secs(5);

pub(super) fn execute(command: RemoteAccessCommand) -> Result<CommandOutput, AppError> {
    match command {
        RemoteAccessCommand::On {
            relay,
            no_relay,
            address,
            no_address,
            port,
            ssh_port,
        } => on(Changes {
            relays: (no_relay || !relay.is_empty()).then_some(relay),
            addresses: (no_address || !address.is_empty()).then_some(address),
            udp_port: port,
            ssh_port,
        }),
        RemoteAccessCommand::Off => off(),
        RemoteAccessCommand::Status => status(),
        RemoteAccessCommand::Invite => invite(),
        RemoteAccessCommand::Remove { computer } => remove(&computer),
    }
}

pub(super) fn failed(error: impl std::fmt::Display) -> AppError {
    AppError::new("remote_access", error)
}

/// Where the settings file is, for `cagents-link` to read whether links are
/// on.
pub(super) fn settings_path() -> Result<PathBuf, AppError> {
    cagents::instance::settings_path().ok_or_else(|| failed("No settings directory is available"))
}

pub(super) fn save_setting(on: bool) -> Result<(), AppError> {
    let path = settings_path()?;
    cagents::settings::save_computer_links(&path, on)
        .map_err(|error| failed(format!("Cannot save {}: {error}", path.display())))
}

/// `cagents-link` beside this executable.
pub(super) fn link_program() -> Result<PathBuf, AppError> {
    let program = cagents::companion::Product::Link
        .beside_current()
        .map_err(failed)?;
    if program.is_file() {
        Ok(program)
    } else {
        Err(failed(format!(
            "This installation of cagents can't link computers: it has no {}",
            program.display()
        )))
    }
}

/// Asks the person here `question`; anything but yes is no.
pub(super) fn ask(question: &str) -> Result<bool, AppError> {
    eprint!("{question} [y/N] ");
    io::stderr().flush().map_err(failed)?;
    let mut answer = String::new();
    io::stdin().read_line(&mut answer).map_err(failed)?;
    Ok(matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

/// The running `cagents-link serve`.
struct Serve {
    stream: BufReader<UnixStream>,
}

impl Serve {
    /// `None` when it isn't running.
    fn connect() -> Result<Option<Self>, AppError> {
        let socket = link::socket("serve").map_err(failed)?;
        match UnixStream::connect(&socket) {
            Ok(stream) => Ok(Some(Self {
                stream: BufReader::new(stream),
            })),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                Ok(None)
            }
            Err(error) => Err(failed(format!("Cannot reach cagents-link: {error}"))),
        }
    }

    fn tell(&mut self, message: &ToServe) -> io::Result<()> {
        send(self.stream.get_mut(), message)
    }

    /// Its next message, however long that takes when `within` is `None`.
    fn hear(&mut self, within: Option<Duration>) -> io::Result<FromServe> {
        self.stream.get_ref().set_read_timeout(within)?;
        receive(&mut self.stream)
    }

    fn status() -> Result<Option<Status>, AppError> {
        let Some(mut serve) = Self::connect()? else {
            return Ok(None);
        };
        serve.tell(&ToServe::Status).map_err(failed)?;
        match serve.hear(Some(ANSWER)).map_err(failed)? {
            FromServe::Status(status) => Ok(Some(status)),
            _ => Err(failed("cagents-link gave an unexpected answer")),
        }
    }

    /// Has it apply the list as saved now, which it otherwise does within
    /// seconds. Says whether one was there to.
    fn reload() -> Result<bool, AppError> {
        let Some(mut serve) = Self::connect()? else {
            return Ok(false);
        };
        serve.tell(&ToServe::Reload).map_err(failed)?;
        match serve.hear(Some(ANSWER)).map_err(failed)? {
            FromServe::Reloaded => Ok(true),
            _ => Err(failed("cagents-link gave an unexpected answer")),
        }
    }
}

/// Writes one message of `cagents-link`'s protocols.
pub(super) fn send(writer: &mut impl Write, message: &impl Serialize) -> io::Result<()> {
    let mut line = serde_json::to_vec(message).map_err(io::Error::other)?;
    line.push(b'\n');
    writer.write_all(&line)?;
    writer.flush()
}

/// Reads one message of `cagents-link`'s protocols.
pub(super) fn receive<T: serde::de::DeserializeOwned>(reader: &mut impl BufRead) -> io::Result<T> {
    let mut line = Vec::new();
    reader
        .take(MESSAGE_LIMIT as u64)
        .read_until(b'\n', &mut line)?;
    if line.last() != Some(&b'\n') {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    serde_json::from_slice(&line).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

/// What `on` was told to change.
#[derive(Default)]
struct Changes {
    relays: Option<Vec<String>>,
    addresses: Option<Vec<SocketAddr>>,
    udp_port: Option<u16>,
    ssh_port: Option<u16>,
}

impl Changes {
    /// Applies them. Says whether a computer paired before would look for
    /// this one where it no longer is.
    fn apply(self, access: &mut Access) -> bool {
        let before = access.clone();
        access.enabled = true;
        if let Some(relays) = self.relays {
            access.relays = relays;
        }
        if let Some(addresses) = self.addresses {
            access.addresses = addresses;
        }
        access.udp_port = self.udp_port.unwrap_or(access.udp_port);
        access.ssh_port = self.ssh_port.unwrap_or(access.ssh_port);
        !access.computers.is_empty()
            && (before.relays != access.relays
                || before.addresses != access.addresses
                || before.udp_port != access.udp_port)
    }
}

pub(super) fn check_relay(text: &str) -> Result<(), AppError> {
    let valid = url::Url::parse(text).is_ok_and(|url| {
        url.scheme() == "https"
            && url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
    });
    if valid {
        Ok(())
    } else {
        Err(failed(format!(
            "{text} is not a relay's address, which looks like https://relay.example.com"
        )))
    }
}

/// A UDP port nothing here uses, above those that systems hand out by
/// themselves, so that it is still free after a restart.
fn free_port() -> io::Result<u16> {
    const FIRST: u16 = 61_000;
    let mut result = Err(io::Error::other("no UDP port is free"));
    for _ in 0..20 {
        let random = uuid::Uuid::new_v4().as_u128() % u128::from(u16::MAX - FIRST);
        let port = FIRST + random as u16;
        result = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port)).map(|_| port);
        if result.is_ok() {
            break;
        }
    }
    result
}

fn on(changes: Changes) -> Result<CommandOutput, AppError> {
    if !cfg!(target_os = "linux") {
        return Err(failed(
            "Letting other computers in runs as a systemd user unit, which only Linux has. This computer can still reach others: see `cagents device pair`",
        ));
    }
    if cagents::instance::IS_DEVELOPMENT {
        return Err(failed(
            "A development build installs no systemd unit; run its `cagents-link serve` yourself",
        ));
    }
    for relay in changes.relays.iter().flatten() {
        check_relay(relay)?;
    }
    let program = unit::program()?;
    let directory = link::access().map_err(failed)?;
    cagents::secure_file::prepare_private_directory(&directory).map_err(failed)?;
    if !directory.join(ENDPOINT_KEY).try_exists().map_err(failed)? {
        cagents_link::link::new_endpoint_key(&directory).map_err(failed)?;
    }
    let udp_port = changes.udp_port;
    let moved = Access::update(
        &directory,
        || {
            Ok(Access {
                enabled: true,
                ssh_port: 22,
                udp_port: match udp_port {
                    Some(port) => port,
                    None => free_port()?,
                },
                relays: Vec::new(),
                addresses: Vec::new(),
                computers: Vec::new(),
            })
        },
        |access| changes.apply(access),
    )
    .map_err(failed)?;
    save_setting(true)?;
    let contents = unit::render(
        &program,
        &directory,
        &link::socket("serve").map_err(failed)?,
        &settings_path()?,
    )?;
    unit::install(&contents)?;
    let deadline = Instant::now() + ANSWER;
    while Serve::connect()?.is_none() {
        if Instant::now() >= deadline {
            return Err(failed(format!(
                "Remote access is on, but cagents-link didn't start. `journalctl --user -u {}` says why",
                unit::NAME
            )));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let mut output = status()?;
    if moved {
        output.data["paired_computers_need_pairing_again"] = json!(true);
        output.human.push_str(
            "\nThe computers already paired still look for this one where it was. Pair one again if it no longer gets through.",
        );
    }
    Ok(output)
}

/// The list as saved, or `None` if remote access was never turned on here.
fn saved() -> Result<Option<Access>, AppError> {
    match Access::read(&link::access().map_err(failed)?) {
        Ok(access) => Ok(Some(access)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(failed(format!("Cannot read who may connect: {error}"))),
    }
}

fn change<T>(change: impl FnOnce(&mut Access) -> T) -> Result<T, AppError> {
    Access::update(
        &link::access().map_err(failed)?,
        || Err(io::Error::other("remote access was never turned on here")),
        change,
    )
    .map_err(failed)
}

fn off() -> Result<CommandOutput, AppError> {
    let saved = saved().and_then(|access| match access {
        Some(_) => change(|access| access.enabled = false),
        None => Ok(()),
    });
    // Stopping the unit ends every connection all the same, and a list that
    // can't be read must not keep it running.
    let _ = Serve::reload();
    unit::remove()?;
    saved.map_err(|error| {
        failed(format!(
            "Remote access is stopped, but that couldn't be saved with the list of paired computers: {}",
            error.message
        ))
    })?;
    Ok(CommandOutput {
        command: "remote_access.off",
        data: json!({ "enabled": false }),
        human: "Remote access is off. No paired computer can reach this one.".into(),
    })
}

/// Whether an SSH server answers at `port` here, as `cagents-link` tries it.
fn ssh_answers(port: u16) -> bool {
    [
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(Ipv6Addr::LOCALHOST),
    ]
    .into_iter()
    .any(|address| {
        let mut greeting = [0; 4];
        TcpStream::connect_timeout(&SocketAddr::new(address, port), Duration::from_secs(1))
            .and_then(|mut stream| {
                stream.set_read_timeout(Some(Duration::from_secs(2)))?;
                stream.read_exact(&mut greeting)
            })
            .is_ok()
            && greeting == *b"SSH-"
    })
}

fn status() -> Result<CommandOutput, AppError> {
    let Some(access) = saved()? else {
        return Ok(CommandOutput {
            command: "remote_access.status",
            data: json!({ "enabled": false, "running": false, "computers": [] }),
            human: "Remote access is off. `cagents remote-access on` lets computers you pair reach this one.".into(),
        });
    };
    let links =
        cagents::settings::boolean_preference(&settings_path()?, cagents_link::SETTING, false)
            .map_err(failed)?;
    let running = Serve::status()?;
    let ssh = ssh_answers(access.ssh_port);
    let linger = boot::linger();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |time| time.as_secs());
    Ok(CommandOutput {
        command: "remote_access.status",
        data: json!({
            "enabled": access.enabled,
            "links_enabled": links,
            "running": running.is_some(),
            "id": running.as_ref().map(|status| status.id),
            "addresses": running.as_ref().map(|status| &status.addresses),
            "relays": running.as_ref().map(|status| &status.relays),
            "udp_port": access.udp_port,
            "ssh_port": access.ssh_port,
            "ssh_server_answers": ssh,
            "linger": linger,
            "computers": access.computers.iter().map(|computer| json!({
                "name": computer.name,
                "id": computer.id,
                "paired": computer.paired,
                "connected": running
                    .as_ref()
                    .is_some_and(|status| status.connected.contains(&computer.id)),
            })).collect::<Vec<_>>(),
        }),
        human: describe(&access, links, running.as_ref(), ssh, linger, now),
    })
}

fn describe(
    access: &Access,
    links: bool,
    running: Option<&Status>,
    ssh: bool,
    linger: Option<bool>,
    now: u64,
) -> String {
    let mut lines = vec![match (access.enabled && links, running) {
        (true, Some(_)) => "Remote access is on: the computers paired below can sign in here.".to_owned(),
        (true, None) => {
            "Remote access is on but not running, so nothing can connect. `cagents remote-access on` starts it again.".to_owned()
        }
        (false, _) if access.enabled => {
            "Links to other computers are turned off, so nothing can connect. `cagents remote-access on` turns them on.".to_owned()
        }
        (false, _) => {
            "Remote access is off. `cagents remote-access on` lets the computers paired below reach this one.".to_owned()
        }
    }];
    if access.enabled {
        if let Some(status) = running {
            let addresses = status.addresses.iter().map(ToString::to_string);
            lines.push(format!(
                "Listening at UDP {}.",
                addresses.collect::<Vec<_>>().join(", ")
            ));
            if status.relays.is_empty() {
                lines.push("No relay is set: only computers that can send to one of those addresses get through.".to_owned());
            }
            lines.extend(
                status
                    .relays
                    .iter()
                    .map(|relay| match (relay.connected, &relay.error) {
                        (true, _) => format!("Waiting at the relay {}.", relay.url),
                        (false, Some(error)) => {
                            format!("Not connected to the relay {}: {error}", relay.url)
                        }
                        (false, None) => format!("Connecting to the relay {}.", relay.url),
                    }),
            );
        }
        if !ssh {
            lines.push(format!(
                "No SSH server answers on this computer at port {}. Install and start one, such as OpenSSH's sshd, or give its port with --ssh-port.",
                access.ssh_port
            ));
        }
        if linger == Some(false) {
            lines.push("This starts only once you log in here. `loginctl enable-linger` has it start with the computer.".to_owned());
        }
    }
    if access.computers.is_empty() {
        lines.push("No computer is paired. `cagents remote-access invite` pairs one.".to_owned());
    } else {
        lines.push(format!("\n{:<24}  {:<12}  {}", "COMPUTER", "ID", "PAIRED"));
        lines.extend(access.computers.iter().map(|computer| {
            let connected = running.is_some_and(|status| status.connected.contains(&computer.id));
            format!(
                "{:<24}  {:<12}  {}{}",
                computer.name,
                short(computer.id),
                format::relative_time(computer.paired * 1000, now * 1000),
                if connected { ", connected now" } else { "" }
            )
        }));
    }
    lines.join("\n")
}

/// Enough of an ID to tell a person's own computers apart.
fn short(id: PeerId) -> String {
    id.to_string()[..12].to_owned()
}

/// The account that computers sign in to: the one this runs as.
fn user() -> Result<String, AppError> {
    let output = Command::new("id")
        .arg("-un")
        .stdin(Stdio::null())
        .output()
        .map_err(failed)?;
    let name = String::from_utf8(output.stdout).map_err(failed)?;
    let name = name.trim();
    if output.status.success() && !name.is_empty() {
        Ok(name.to_owned())
    } else {
        Err(failed("This account has no name to sign in to"))
    }
}

/// The public host keys of this computer's SSH server.
fn host_keys(directory: &Path) -> Vec<String> {
    let mut keys: Vec<_> = std::fs::read_dir(directory)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("ssh_host_") && name.ends_with("_key.pub"))
        })
        .filter_map(|path| cagents::mobile::pairing::host_key(&path).ok())
        .map(|key| key.openssh())
        .collect();
    keys.sort();
    keys
}

fn invite() -> Result<CommandOutput, AppError> {
    let access = saved()?.filter(|access| access.enabled).ok_or_else(|| {
        failed("Remote access is off. Turn it on with `cagents remote-access on`, then invite a computer")
    })?;
    let Some(mut serve) = Serve::connect()? else {
        return Err(failed(
            "Remote access isn't running. `cagents remote-access on` starts it again",
        ));
    };
    let user = user()?;
    let host_keys = host_keys(Path::new("/etc/ssh"));
    if host_keys.is_empty() {
        return Err(failed(
            "This computer's SSH server has no host key in /etc/ssh. Install and start one, such as OpenSSH's sshd, then try again",
        ));
    }
    let keys = AuthorizedKeys::of_user().map_err(failed)?;
    if let Some(reason) = keys.unwritable() {
        return Err(failed(reason));
    }
    let interrupted = |_| pairing_failed(PairingFailure::Interrupted);
    serve
        .tell(&ToServe::Invite {
            name: devices::label(),
        })
        .map_err(interrupted)?;
    let (text, invitation) = match serve.hear(Some(ANSWER)).map_err(interrupted)? {
        FromServe::Invitation { text } => {
            let invitation = Invitation::decode(&text)
                .ok_or_else(|| failed("cagents-link gave an unexpected answer"))?;
            (text, invitation)
        }
        FromServe::Failed { reason } => return Err(pairing_failed(reason)),
        _ => return Err(pairing_failed(PairingFailure::Interrupted)),
    };
    eprintln!(
        "On the other computer, run `cagents device pair` and paste this:\n\n{text}\n\nIt works once, for {} minutes. Whoever pairs with it can sign in here as {user}, so send it only to yourself.\nWaiting for the other computer. Press Ctrl+C to withdraw it.",
        cagents_link::pairing::INVITATION_LASTS.as_secs() / 60
    );
    let (id, name, ssh_key, code) = match serve.hear(None).map_err(interrupted)? {
        FromServe::Request {
            id,
            name,
            ssh_key,
            code,
        } => (id, name, ssh_key, code),
        FromServe::Failed { reason } => return Err(pairing_failed(reason)),
        _ => return Err(pairing_failed(PairingFailure::Interrupted)),
    };
    // The other computer chose these.
    let name = distinct(&computer_name(&name), &access.computers);
    let key = PublicKey::parse(&ssh_key)
        .filter(PublicKey::is_ed25519)
        .ok_or_else(|| failed("That computer sent a key this one can't use. Nothing was paired"))?;
    eprintln!(
        "\n{name} wants to sign in here as {user}. It should show this code:\n\n    {code}\n"
    );
    let accept = ask("Does it show the same code?")?;
    serve
        .tell(&ToServe::Answer { accept })
        .map_err(interrupted)?;
    if !accept {
        return Err(failed("Declined. Nothing was paired"));
    }
    eprintln!("Confirm it on {name} too.");
    match serve.hear(None).map_err(interrupted)? {
        FromServe::Confirmed => {}
        FromServe::Failed { reason } => return Err(pairing_failed(reason)),
        _ => return Err(pairing_failed(PairingFailure::Interrupted)),
    }

    // Nothing is let in before the other computer has saved this, so ending
    // the command while that takes leaves nothing behind.
    let grant = Grant {
        user,
        host_keys,
        relays: invitation.relays,
        addresses: invitation.addresses,
    };
    serve.tell(&ToServe::Grant(grant)).map_err(interrupted)?;
    match serve.hear(None).map_err(interrupted)? {
        FromServe::Saved => {}
        FromServe::Failed { reason } => return Err(pairing_failed(reason)),
        _ => return Err(pairing_failed(PairingFailure::Interrupted)),
    }

    let name = admit(
        &keys,
        Computer {
            id,
            name,
            ssh_key: key.openssh(),
            paired: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |time| time.as_secs()),
        },
        &key,
    )?;
    let paired = serve
        .tell(&ToServe::Listed)
        .and_then(|()| serve.hear(Some(ANSWER)))
        .map_err(interrupted)
        .and_then(|answer| match answer {
            FromServe::Paired => Ok(()),
            FromServe::Failed { reason } => Err(pairing_failed(reason)),
            _ => Err(pairing_failed(PairingFailure::Interrupted)),
        });
    if let Err(mut error) = paired {
        if let Err(kept) = withdraw(&keys, id, &key) {
            error.message = format!(
                "{} Its access could not be taken back: {}",
                error.message, kept.message
            );
        }
        return Err(error);
    }
    Ok(CommandOutput {
        command: "remote_access.invite",
        data: json!({ "name": name, "id": id }),
        human: format!(
            "Paired. {name} can sign in here until you run `cagents remote-access remove {}`.",
            short(id)
        ),
    })
}

/// Lets `computer` in with `key`, and returns the name it got here.
fn admit(keys: &AuthorizedKeys, computer: Computer, key: &PublicKey) -> Result<String, AppError> {
    let id = computer.id;
    let name = change(|access| list(access, computer))?
        .ok_or_else(|| failed("Not paired: that computer used the ID of one already paired"))?;
    if let Err(error) = keys.add_computer(key, &name) {
        unlist(id)?;
        return Err(failed(format!("Not paired: {error}")));
    }
    Ok(name)
}

/// Lists `computer`, under a name no other has, unless its ID already is.
/// Every pairing makes new keys, and one entry for each ID is what lets
/// removing it remove every key that came with it.
fn list(access: &mut Access, computer: Computer) -> Option<String> {
    if access
        .computers
        .iter()
        .any(|listed| listed.id == computer.id)
    {
        return None;
    }
    let name = distinct(&computer.name, &access.computers);
    access.computers.push(Computer {
        name: name.clone(),
        ..computer
    });
    Some(name)
}

/// Ends the access of the computer `id`: the tunnel first, which is what lets
/// its connections in, then its key. Says whether its connections have ended,
/// which they otherwise do within seconds.
fn withdraw(keys: &AuthorizedKeys, id: PeerId, key: &PublicKey) -> Result<bool, AppError> {
    let unlisted = unlist(id);
    keys.remove_computer(key).map_err(failed).and(unlisted)
}

/// Takes `id` off the list and ends its connections, if the service answers.
fn unlist(id: PeerId) -> Result<bool, AppError> {
    change(|access| access.computers.retain(|computer| computer.id != id))?;
    Serve::reload()
}

fn pairing_failed(reason: PairingFailure) -> AppError {
    failed(format!("Not paired: {reason}"))
}

/// `name`, or with a number if a computer already has it.
fn distinct(name: &str, computers: &[Computer]) -> String {
    let taken = |name: &str| computers.iter().any(|computer| computer.name == name);
    if !taken(name) {
        return name.to_owned();
    }
    (2..)
        .map(|number| format!("{name} ({number})"))
        .find(|name| !taken(name))
        .expect("numbers don't run out")
}

/// The one computer that `wanted` names, or whose ID it starts.
fn find<'a>(computers: &'a [Computer], wanted: &str) -> Result<&'a Computer, AppError> {
    if let Some(computer) = computers.iter().find(|computer| computer.name == wanted) {
        return Ok(computer);
    }
    let mut matching = computers
        .iter()
        .filter(|computer| wanted.len() >= 6 && computer.id.to_string().starts_with(wanted));
    match (matching.next(), matching.next()) {
        (Some(computer), None) => Ok(computer),
        _ => Err(failed(format!(
            "No paired computer is named {wanted}. `cagents remote-access status` lists them"
        ))),
    }
}

fn remove(wanted: &str) -> Result<CommandOutput, AppError> {
    let computers = saved()?.map_or_else(Vec::new, |access| access.computers);
    let Computer {
        id, name, ssh_key, ..
    } = find(&computers, wanted)?.clone();
    let key = PublicKey::parse(&ssh_key)
        .ok_or_else(|| failed(format!("The key saved for {name} can't be read")));
    let keys = AuthorizedKeys::of_user().map_err(failed);
    // The list comes first and needs neither.
    let withdrawn = match (keys, key) {
        (Ok(keys), Ok(key)) => withdraw(&keys, id, &key),
        (Err(error), _) | (_, Err(error)) => unlist(id).and(Err(error)),
    };
    let ended = withdrawn.map_err(|error| {
        failed(format!(
            "{name} was removed from the computers that can connect, but not completely: {}",
            error.message
        ))
    })?;
    Ok(CommandOutput {
        command: "remote_access.remove",
        data: json!({ "name": name, "id": id }),
        human: format!(
            "{name} can no longer sign in here{}. What it started here keeps running.",
            if ended {
                ", and its connections were ended"
            } else {
                ". Any connection it still has ends within seconds"
            }
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn computer(name: &str, id: u8) -> Computer {
        Computer {
            id: PeerId::new([id; 32]),
            name: name.into(),
            ssh_key: String::new(),
            paired: 0,
        }
    }

    fn access(computers: Vec<Computer>) -> Access {
        Access {
            enabled: true,
            ssh_port: 22,
            udp_port: 61_001,
            relays: Vec::new(),
            addresses: Vec::new(),
            computers,
        }
    }

    #[test]
    fn a_computer_is_removed_by_its_name_or_enough_of_its_id_and_never_by_guess() {
        let computers = [computer("laptop", 0xab), computer("abababab", 0xcd)];
        for (wanted, id) in [
            ("laptop", 0xab),
            ("ababab", 0xab),
            // A name is meant before an ID.
            ("abababab", 0xcd),
        ] {
            assert_eq!(
                find(&computers, wanted).unwrap().id,
                PeerId::new([id; 32]),
                "{wanted}"
            );
        }
        for wanted in ["", "ab", "studio"] {
            assert!(find(&computers, wanted).is_err(), "{wanted}");
        }
        let alike = [computer("a", 0xab), computer("b", 0xab)];
        assert!(find(&alike, "ababab").is_err());
    }

    #[test]
    fn two_computers_never_share_a_name_or_an_id() {
        let mut access = access(vec![computer("laptop", 1), computer("laptop (2)", 2)]);
        for (listed, name) in [
            (computer("laptop", 3), Some("laptop (3)")),
            (computer("studio", 4), Some("studio")),
            (computer("other", 1), None),
        ] {
            assert_eq!(list(&mut access, listed).as_deref(), name);
        }
        let names: Vec<_> = access
            .computers
            .iter()
            .map(|listed| &*listed.name)
            .collect();
        assert_eq!(names, ["laptop", "laptop (2)", "laptop (3)", "studio"]);
    }

    #[test]
    fn a_relay_is_an_https_address_without_secrets() {
        assert!(check_relay("https://relay.example.com").is_ok());
        assert!(check_relay("https://relay.example.com:8443/").is_ok());
        for bad in [
            "http://relay.example.com",
            "relay.example.com",
            "https://me:secret@relay.example.com",
            "https://relay.example.com/?token=1",
        ] {
            assert!(check_relay(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn turning_it_on_again_changes_only_what_is_given() {
        let relays = || vec!["https://relay.example.com".to_owned()];
        let mut access = access(Vec::new());
        access.enabled = false;
        let given = Changes {
            relays: Some(relays()),
            ssh_port: Some(2222),
            ..Changes::default()
        };
        // Nobody is paired who would have to look elsewhere.
        assert!(!given.apply(&mut access));
        assert!(access.enabled);
        assert_eq!((access.ssh_port, access.udp_port), (2222, 61_001));
        assert_eq!(access.relays, relays());

        access.computers.push(computer("laptop", 1));
        assert!(!Changes::default().apply(&mut access));
        assert_eq!(access.relays, relays());
        let none = Changes {
            relays: Some(Vec::new()),
            ..Changes::default()
        };
        assert!(none.apply(&mut access));
        assert!(access.relays.is_empty());
    }

    #[test]
    fn status_says_what_keeps_computers_out() {
        let access = access(vec![computer("laptop", 0xab)]);
        let status = Status {
            id: PeerId::new([9; 32]),
            addresses: vec!["192.0.2.1:61001".parse().unwrap()],
            relays: Vec::new(),
            connected: vec![PeerId::new([0xab; 32])],
        };
        let well = describe(&access, true, Some(&status), true, Some(true), 60);
        assert!(well.contains("192.0.2.1:61001"), "{well}");
        assert!(well.contains("No relay is set"), "{well}");
        assert!(well.contains("connected now"), "{well}");
        assert!(!well.contains("SSH server"), "{well}");

        let no_ssh = describe(&access, true, Some(&status), false, Some(false), 60);
        assert!(no_ssh.contains("No SSH server answers"), "{no_ssh}");
        assert!(no_ssh.contains("enable-linger"), "{no_ssh}");
        let stopped = describe(&access, true, None, true, Some(true), 60);
        assert!(stopped.contains("not running"), "{stopped}");
        let switched_off = describe(&access, false, Some(&status), true, Some(true), 60);
        assert!(switched_off.contains("turned off"), "{switched_off}");
    }

    #[test]
    fn only_public_host_keys_are_sent() {
        let directory = tempfile::tempdir().unwrap();
        let key = PublicKey::ed25519(&[3; 32]).openssh();
        let commented = format!("{key} root@studio\n");
        for (name, text) in [
            ("ssh_host_ed25519_key", "PRIVATE"),
            ("ssh_host_ed25519_key.pub", commented.as_str()),
            ("ssh_host_rsa_key.pub", "not a key"),
            ("other.pub", key.as_str()),
        ] {
            std::fs::write(directory.path().join(name), text).unwrap();
        }
        assert_eq!(host_keys(directory.path()), [key]);
        assert!(host_keys(&directory.path().join("none")).is_empty());
    }
}
