//! `cagents device pair`: the dialling side of pairing two computers.
//!
//! `cagents-link pair` speaks to the other computer; this asks the person,
//! and saves what the other computer granted. Everything is prepared in a
//! directory of its own, which takes its place among the links only once the
//! other computer knows the two are paired.
use super::super::remote_access::{
    ask, check_relay, link_program, receive, save_setting, send, settings_path,
};
use super::*;
use cagents::{
    device::{
        Device,
        link::{self, PeerId},
    },
    mobile::pairing::{PublicKey, computer_name},
};
use cagents_link::{
    failure::Failure,
    link::{KNOWN_HOSTS, Link, SSH_KEY},
    pairing::{FromPair, Grant, Invitation, PairingFailure, ToPair},
};
use std::{
    io::{BufRead, BufReader},
    process::{Child, ChildStdin, ChildStdout},
};

/// What starts the name of a directory where a pairing is prepared.
const PREPARING: &str = ".pairing-";
/// Longer than a pairing can take: one this old was interrupted.
const INTERRUPTED: Duration = Duration::from_secs(60 * 60);

fn failed(error: impl std::fmt::Display) -> AppError {
    AppError::new("device", error)
}

pub(super) fn switch(on: bool) -> Result<CommandOutput, AppError> {
    save_setting(on)?;
    Ok(CommandOutput {
        command: "device.pairing",
        data: json!({ "enabled": on }),
        human: if on {
            "Links to paired computers are on. `cagents device pair` pairs one.".into()
        } else {
            "Links to paired computers are off. Open ones end within seconds, in both directions."
                .into()
        },
    })
}

pub(super) fn pair(name: Option<String>) -> Result<CommandOutput, AppError> {
    let settings = settings_path()?;
    let on = cagents::settings::boolean_preference(&settings, cagents_link::SETTING, false)
        .map_err(failed)?;
    if !on {
        return Err(failed(format!("Not paired: {}", Failure::Off)));
    }
    let program = link_program()?;
    if let Some(name) = &name {
        cagents::device::validate_name(name).map_err(failed)?;
    }
    eprintln!("Run `cagents remote-access invite` on the other computer, and paste what it shows:");
    let invitation = read_invitation(&mut io::stdin().lock())?;
    invitation
        .relays
        .iter()
        .try_for_each(|url| check_relay(url))?;
    let peer = invitation.endpoint;
    let there = computer_name(&invitation.name);
    let device = Device::paired(
        name.unwrap_or_else(|| device_name(&there)),
        peer,
        "cagents".into(),
    );
    let same_name = cagents::device::list()
        .map_err(failed)?
        .into_iter()
        .find(|saved| saved.name == device.name);
    if let Some(saved) = same_name
        && saved != device
    {
        return Err(failed(format!(
            "You already have a device named {}. Give {there} another name with --name, and invite this computer again",
            device.name
        )));
    }

    let links = link::links().map_err(failed)?;
    cagents::secure_file::prepare_private_directory(&links).map_err(failed)?;
    remove_interrupted(&links);
    // Created readable by its owner alone, and removed unless it is kept.
    let prepared = tempfile::Builder::new()
        .prefix(PREPARING)
        .tempdir_in(&links)
        .map_err(failed)?;
    cagents_link::link::new_endpoint_key(prepared.path()).map_err(failed)?;
    let ssh_key = new_ssh_key(&prepared.path().join(SSH_KEY))?;

    eprintln!("Connecting to {there}…");
    let mut pairing = Pairing::start(&program, prepared.path(), &settings)?;
    pairing.tell(&ToPair::Start {
        invitation: invitation.clone(),
        name: label(),
        ssh_key: ssh_key.openssh(),
    });
    let FromPair::Code { code } = pairing.hear()? else {
        return Err(not_paired(PairingFailure::Interrupted));
    };
    eprintln!("\n{there} should show this code:\n\n    {code}\n");
    if !ask("Does it show the same code?")? {
        // Dropping it tells the other computer.
        return Err(failed("Declined. Nothing was paired"));
    }
    pairing.tell(&ToPair::Confirm);
    eprintln!("Confirm it on {there} too.");
    let FromPair::Accepted(grant) = pairing.hear()? else {
        return Err(not_paired(PairingFailure::Interrupted));
    };
    save_grant(prepared.path(), peer, &device.host, grant)?;
    pairing.tell(&ToPair::Saved);
    let FromPair::Paired = pairing.hear()? else {
        return Err(not_paired(PairingFailure::Interrupted));
    };

    // The tunnel has the same key, and the two must not run at once.
    drop(pairing);

    replace(prepared, &link::directory(peer).map_err(failed)?)
        .and_then(|()| cagents::device::save(device.clone()))
        .map_err(|error| {
            failed(format!(
                "{there} let this computer in, but it couldn't be saved here: {error}. Remove this computer there with `cagents remote-access remove`, then pair the two again"
            ))
        })?;
    let name = &device.name;
    let problem = link::try_sign_in(&device).err();
    Ok(CommandOutput {
        command: "device.pair",
        data: json!({ "device": name, "id": peer, "sign_in_error": problem }),
        human: match &problem {
            None => format!(
                "Paired with {there}. Open it with `cagents --device {name} ui`, or choose {name} in the app's device menu."
            ),
            Some(problem) => format!(
                "Paired with {there}, saved as {name}, but signing in to it doesn't work yet: {problem}"
            ),
        },
    })
}

pub(super) fn unpair(name: &str) -> Result<CommandOutput, AppError> {
    let device = saved(name)?;
    let Some(peer) = device.peer() else {
        return Err(failed(format!(
            "{name} isn't a paired computer. cagents reaches it over SSH, as devices.json says"
        )));
    };
    cagents::device::forget(&device).map_err(failed)?;
    let used = cagents::device::list()
        .map_err(failed)?
        .iter()
        .any(|device| device.peer() == Some(peer));
    if !used {
        // Its tunnel ends once the link is gone.
        match std::fs::remove_dir_all(link::directory(peer).map_err(failed)?) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                return Err(failed(format!(
                    "{name} was forgotten, but the keys that open it couldn't be removed: {error}"
                )));
            }
            _ => {}
        }
    }
    Ok(CommandOutput {
        command: "device.unpair",
        data: json!({ "device": name, "id": peer }),
        human: format!(
            "Unpaired from {name} and deleted this computer's keys to it. It still lists this computer; `cagents remote-access remove` there takes it off."
        ),
    })
}

/// Reads until there is a whole invitation: a terminal may have wrapped it.
fn read_invitation(input: &mut impl BufRead) -> Result<Invitation, AppError> {
    let mut text = String::new();
    loop {
        let before = text.len();
        input.read_line(&mut text).map_err(failed)?;
        if let Some(invitation) = Invitation::decode(&text) {
            return Ok(invitation);
        }
        let ended = text[before..].trim().is_empty() && !text.trim().is_empty();
        if ended || text.len() == before || text.len() > cagents_link::pairing::MESSAGE_LIMIT {
            return Err(failed(
                "That isn't an invitation. Copy all of what `cagents remote-access invite` shows, which starts with cagents-link-1.",
            ));
        }
    }
}

/// What a computer calls itself, as a device's name, which takes only some
/// characters.
fn device_name(name: &str) -> String {
    let words: Vec<&str> = name
        .split(|character: char| !character.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    let mut name = words.join("-");
    name.truncate(16);
    let name = name.trim_end_matches('-');
    if cagents::device::validate_name(name).is_ok() {
        name.to_owned()
    } else {
        "computer".into()
    }
}

/// Makes a key pair at `path` and `path`.pub, and returns the public one.
fn new_ssh_key(path: &Path) -> Result<PublicKey, AppError> {
    let output = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-C", "", "-f"])
        .arg(path)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| failed(format!("Cannot run ssh-keygen: {error}")))?;
    if !output.status.success() {
        return Err(failed(format!(
            "ssh-keygen couldn't make a key: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let public = std::fs::read_to_string(path.with_extension("pub")).map_err(failed)?;
    PublicKey::parse(&public)
        .filter(PublicKey::is_ed25519)
        .ok_or_else(|| failed("ssh-keygen made a key that can't be read"))
}

/// Saves how to reach the other computer and sign in there. What it says is
/// checked first: SSH reads it.
fn save_grant(directory: &Path, peer: PeerId, alias: &str, grant: Grant) -> Result<(), AppError> {
    let Grant {
        user,
        host_keys,
        relays,
        addresses,
    } = grant;
    relays.iter().try_for_each(|url| check_relay(url))?;
    let plain = |byte: u8| byte.is_ascii_alphanumeric() || b"._-@+".contains(&byte);
    if user.is_empty() || user.len() > 64 || user.starts_with('-') || !user.bytes().all(plain) {
        return Err(failed(
            "Not paired: the other computer's account name has characters that SSH may misread",
        ));
    }
    let known_hosts: String = host_keys
        .iter()
        .filter_map(|key| PublicKey::parse(key))
        .map(|key| format!("{alias} {}\n", key.openssh()))
        .collect();
    if known_hosts.is_empty() {
        return Err(failed(
            "Not paired: the other computer sent no key for its SSH server",
        ));
    }
    cagents_link::link::write_private(&directory.join(KNOWN_HOSTS), known_hosts.as_bytes())
        .and_then(|()| {
            Link {
                peer,
                user,
                relays,
                addresses,
            }
            .write(directory)
        })
        .map_err(failed)
}

/// Moves `prepared` to `place`, in place of an earlier link to the same
/// computer.
fn replace(prepared: tempfile::TempDir, place: &Path) -> io::Result<()> {
    let links = place
        .parent()
        .ok_or_else(|| io::Error::other("a link needs a directory"))?;
    // Removed with what is moved into it.
    let earlier = tempfile::Builder::new()
        .prefix(PREPARING)
        .tempdir_in(links)?;
    match std::fs::rename(place, earlier.path().join("earlier")) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    std::fs::rename(prepared.path(), place)?;
    // There is nothing left at its old name to remove.
    let _ = prepared.keep();
    Ok(())
}

/// Removes what pairings that were killed left, whose keys open nothing.
fn remove_interrupted(links: &Path) {
    for entry in std::fs::read_dir(links).into_iter().flatten().flatten() {
        let old = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .is_ok_and(|modified| modified.elapsed().is_ok_and(|age| age > INTERRUPTED));
        if old && entry.file_name().to_string_lossy().starts_with(PREPARING) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

fn not_paired(reason: PairingFailure) -> AppError {
    failed(format!("Not paired: {reason}"))
}

/// The running `cagents-link pair`. Dropping it before the end ends the
/// pairing at the other computer too.
struct Pairing {
    child: Child,
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
}

impl Pairing {
    fn start(program: &Path, link: &Path, settings: &Path) -> Result<Self, AppError> {
        let mut child = Command::new(program)
            .arg("pair")
            .arg("--link")
            .arg(link)
            .arg("--settings")
            .arg(settings)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|error| failed(format!("Cannot run {}: {error}", program.display())))?;
        let input = child.stdin.take();
        let output = child.stdout.take().expect("its output is piped");
        Ok(Self {
            child,
            input,
            output: BufReader::new(output),
        })
    }

    /// A failure to is left for [`Self::hear`]: when it has ended, its last
    /// words say why.
    fn tell(&mut self, message: &ToPair) {
        if let Some(input) = &mut self.input {
            let _ = send(input, message);
        }
    }

    fn hear(&mut self) -> Result<FromPair, AppError> {
        match receive(&mut self.output) {
            Ok(FromPair::Failed { reason }) => Err(not_paired(reason)),
            Ok(message) => Ok(message),
            Err(_) => Err(not_paired(PairingFailure::Interrupted)),
        }
    }
}

impl Drop for Pairing {
    fn drop(&mut self) {
        // It ends by itself once told nothing more is coming.
        drop(self.input.take());
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn invitation() -> Invitation {
        Invitation {
            endpoint: PeerId::new([7; 32]),
            name: "Studio".into(),
            secret: cagents_link::pairing::Nonce::random().unwrap(),
            relays: Vec::new(),
            addresses: vec!["192.0.2.1:61001".parse().unwrap()],
        }
    }

    #[test]
    fn a_wrapped_invitation_is_read_whole_and_anything_else_refused() {
        let invitation = invitation();
        let mut text = invitation.encode().unwrap();
        text.insert(80, '\n');
        text.push('\n');
        for text in [text.clone(), format!("\n{text}")] {
            assert_eq!(
                read_invitation(&mut text.as_bytes()).unwrap(),
                invitation,
                "{text}"
            );
        }
        for text in ["", "\n", "hello\n\n", &text[..90]] {
            assert!(read_invitation(&mut text.as_bytes()).is_err(), "{text:?}");
        }
    }

    #[test]
    fn a_computers_name_becomes_a_device_name() {
        for (name, device) in [
            ("Studio", "Studio"),
            ("Marie's MacBook Pro", "Marie-s-MacBook"),
            ("local", "computer"),
            ("工作站", "computer"),
            ("build_host.lan", "build-host-lan"),
        ] {
            assert_eq!(device_name(name), device);
            cagents::device::validate_name(&device_name(name)).unwrap();
        }
    }

    #[test]
    fn what_the_other_computer_grants_is_saved_only_when_ssh_can_read_it_as_meant() {
        let directory = tempfile::tempdir().unwrap();
        let peer = PeerId::new([7; 32]);
        let key = PublicKey::ed25519(&[3; 32]).openssh();
        let save_with = |user: &str, keys: &[&str], relay: &str| {
            save_grant(
                directory.path(),
                peer,
                "alias",
                Grant {
                    user: user.into(),
                    host_keys: keys.iter().map(|key| (*key).to_owned()).collect(),
                    relays: vec![relay.into()],
                    addresses: Vec::new(),
                },
            )
        };
        let relay = "https://relay.example.com";
        let save = |user: &str, keys: &[&str]| save_with(user, keys, relay);
        for user in ["", "-oProxyCommand=x", "a b", "a\nb", "%h", "${HOME}"] {
            assert!(save(user, &[&key]).is_err(), "{user:?}");
        }
        assert!(save("me", &[]).is_err());
        assert!(save("me", &["not a key"]).is_err());
        assert!(save_with("me", &[&key], "http://relay.example.com").is_err());
        assert!(!directory.path().join(KNOWN_HOSTS).exists());

        let tail = format!("{key}\n@cert-authority * {key}");
        save("me", &[&tail]).unwrap();
        let known = directory.path().join(KNOWN_HOSTS);
        assert_eq!(
            std::fs::read_to_string(&known).unwrap(),
            format!("alias {key}\n")
        );
        assert_eq!(
            std::fs::metadata(&known).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let link = Link::read(directory.path()).unwrap();
        assert_eq!((link.user.as_str(), link.peer), ("me", peer));
        assert_eq!(link.relays, [relay]);
    }

    #[test]
    fn pairing_again_replaces_the_link_whole() {
        let links = tempfile::tempdir().unwrap();
        let place = links.path().join("id");
        for contents in ["first", "second"] {
            let prepared = tempfile::Builder::new()
                .prefix(PREPARING)
                .tempdir_in(links.path())
                .unwrap();
            std::fs::write(prepared.path().join(contents), contents).unwrap();
            replace(prepared, &place).unwrap();
        }
        let names = |directory: &Path| -> Vec<_> {
            std::fs::read_dir(directory)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect()
        };
        assert_eq!(names(&place), ["second"]);
        assert_eq!(names(links.path()), ["id"]);
    }
}
