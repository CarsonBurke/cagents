//! `cagents mobile phones`, `allow` and `remove`: which phones may act for
//! the person here, as the desktop's phone menu shows and changes it. And
//! `introduce` and `withdraw`, which another of their computers runs here.

use std::{
    io::{self, Read},
    path::Path,
};

use serde_json::json;

use super::{AppError, CommandOutput, authenticated_daemon_client};
use cagents::{
    control::{ControlClient, grammar::mobile_notify::MobileCommand},
    device::{DeviceId, resolve_local_device_id},
    mobile::{
        access::{self, Ability, Allowed, AllowedPhone},
        introductions::{self, Introductions, Unsettled, Withdrawal},
        pairing::{self, AuthorizedKeys, Phone},
        phones::{self, AccessRecord, Paired},
        reach,
    },
};

pub(super) fn execute(command: MobileCommand) -> Result<CommandOutput, AppError> {
    let keys = AuthorizedKeys::of_user().map_err(error)?;
    let phones = keys
        .phones()
        .map_err(|cause| error(format!("Could not read {}: {cause}", keys.path().display())))?;
    let introduced = introductions::path();
    match command {
        MobileCommand::Phones => {
            let mut daemon = authenticated_daemon_client()?;
            let recorded = phones::recorded(&mut daemon).map_err(error)?;
            let paired = phones::paired(&mut daemon, phones).map_err(error)?;
            Ok(list(&paired, &recorded))
        }
        MobileCommand::Allow { phone, follow_only } => {
            let cli = pairing::installed_cli().map_err(error)?;
            allow(
                &mut authenticated_daemon_client()?,
                &keys,
                &phones,
                &phone,
                follow_only,
                &cli,
                introduced.as_deref(),
            )
        }
        MobileCommand::Remove { phone } => {
            let daemon = authenticated_daemon_client().map_err(|error| error.message);
            remove(daemon, &keys, &phones, &phone, introduced.as_deref())
        }
        MobileCommand::Introduce => {
            let introduced = introduced.ok_or_else(nowhere)?;
            let received = introductions::receive(
                &introduced,
                &mut authenticated_daemon_client()?,
                own_id(),
                &keys,
                &pairing::installed_cli().map_err(error)?,
                &request()?,
                reach::network,
            )
            .map_err(error)?;
            Ok(CommandOutput {
                command: "mobile.introduce",
                human: if received.refused {
                    "The phone was changed here since, so it isn't allowed more."
                } else {
                    "The phone is allowed."
                }
                .into(),
                data: serde_json::to_value(received).map_err(error)?,
            })
        }
        MobileCommand::Withdraw => {
            let introduced = introduced.ok_or_else(nowhere)?;
            let (key, withdrawn) = introductions::give_up(
                &introduced,
                &mut authenticated_daemon_client()?,
                own_id(),
                &keys,
                &request()?,
            )
            .map_err(error)?;
            if withdrawn.removed {
                phones::forget_pushes(&key);
            }
            Ok(CommandOutput {
                command: "mobile.withdraw",
                data: serde_json::to_value(withdrawn).map_err(error)?,
                human: if withdrawn.removed {
                    "The phone can no longer connect."
                } else if withdrawn.allowed {
                    "The phone was paired here separately, so it is still allowed."
                } else {
                    "The phone wasn't introduced here, so nothing changed."
                }
                .into(),
            })
        }
        MobileCommand::Notify { .. } => unreachable!("handled by mobile_notify"),
    }
}

/// This computer's ID, as the other one saved it.
fn own_id() -> Option<DeviceId> {
    resolve_local_device_id().ok().flatten()
}

/// The other computer's request, of which no more is read than one can hold.
fn request() -> Result<Vec<u8>, AppError> {
    let mut request = Vec::new();
    io::stdin()
        .lock()
        .take(introductions::MAX_REQUEST as u64 + 1)
        .read_to_end(&mut request)
        .map_err(error)?;
    Ok(request)
}

fn nowhere() -> AppError {
    error("There is no directory to keep introduced phones in.")
}

/// What a phone may do, to a person. An ability only a newer cagents knows
/// goes by its name.
fn words(allowed: Option<&Allowed>) -> String {
    let Some(allowed) = allowed else {
        return "not allowed".into();
    };
    let mut words = if allowed.allows(Ability::StartWork) {
        "follows, answers and starts agents".to_owned()
    } else {
        "follows and answers agents".to_owned()
    };
    words.push_str(
        match (
            allowed.allows(Ability::Publish),
            allowed.allows(Ability::Merge),
        ) {
            (true, true) => ", and commits, pushes, opens pull requests and merges them",
            (true, false) => ", and commits, pushes and opens pull requests",
            (false, true) => ", and merges pull requests",
            (false, false) => "",
        },
    );
    let unknown: Vec<_> = allowed
        .names()
        .filter(|name| !Ability::ALL.iter().any(|known| known.name() == *name))
        .collect();
    if !unknown.is_empty() {
        words.push_str(&format!(
            " (and, in a newer cagents: {})",
            unknown.join(", ")
        ));
    }
    words
}

/// The phones set up here, then those allowed with no line of their own in
/// `authorized_keys`: sshd may read another file, or removing one stopped
/// halfway.
fn list(paired: &[Paired], recorded: &[AllowedPhone]) -> CommandOutput {
    let listed = paired.iter().map(|paired| {
        (
            Some(paired.phone.name.as_str()),
            paired.phone.key.fingerprint(),
            paired.allowed.as_ref(),
        )
    });
    let elsewhere = recorded
        .iter()
        .filter(|recorded| {
            !paired
                .iter()
                .any(|paired| paired.phone.key.fingerprint() == recorded.phone)
        })
        .map(|recorded| (None, recorded.phone.clone(), Some(&recorded.allowed)));
    let all: Vec<_> = listed.chain(elsewhere).collect();
    let human = if all.is_empty() {
        "No phone is set up on this computer.".to_owned()
    } else {
        all.iter()
            .map(|(name, phone, allowed)| {
                format!(
                    "{}\n  {phone}\n  {}",
                    name.unwrap_or("Not in authorized_keys"),
                    words(*allowed)
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    CommandOutput {
        command: "mobile.phones",
        data: json!({
            "phones": all
                .iter()
                .map(|(name, phone, allowed)| json!({
                    "name": name,
                    "phone": phone,
                    "allowed": allowed,
                }))
                .collect::<Vec<_>>(),
        }),
        human,
    }
}

/// Asks the person to go by the key of a phone that isn't allowed yet.
fn unfamiliar(name: &str, fingerprint: &str, follow_only: bool) -> String {
    let follow_only = if follow_only { " --follow-only" } else { "" };
    format!(
        "{name} isn't allowed yet, and that name is only what its line in authorized_keys says. \
         If you added its key, {fingerprint}, run:\n  \
         cagents mobile allow {fingerprint}{follow_only}"
    )
}

fn allow(
    daemon: &mut ControlClient,
    keys: &AuthorizedKeys,
    paired: &[Phone],
    wanted: &str,
    follow_only: bool,
    cli: &Path,
    introduced: Option<&Path>,
) -> Result<CommandOutput, AppError> {
    let allowed = if follow_only {
        Allowed::follow()
    } else {
        Allowed::asked()
    };
    let (name, phone, runs) = match phones::find(paired.iter(), wanted) {
        Ok(phone) => {
            let fingerprint = phone.key.fingerprint();
            // Whoever writes the line chooses the name.
            if wanted != fingerprint {
                let known = phones::paired(daemon, vec![phone.clone()]).map_err(error)?;
                if known.iter().any(|paired| paired.allowed.is_none()) {
                    return Err(error(unfamiliar(&phone.name, &fingerprint, follow_only)));
                }
            }
            introductions::on_its_own(introduced, daemon, keys, &fingerprint, None, |daemon| {
                phones::allow_paired(daemon, keys, phone, &allowed, cli)
            })
            .map_err(error)?;
            (Some(phone.name.as_str()), fingerprint, None)
        }
        // Set up in a file only sshd reads, or not yet.
        Err(_) if access::is_fingerprint(wanted) => {
            let runs = pairing::bridge_command_for(cli, wanted).map_err(error)?;
            introductions::on_its_own(introduced, daemon, keys, wanted, None, |daemon| {
                phones::allow(daemon, wanted, &allowed)
            })
            .map_err(error)?;
            (None, wanted.to_owned(), Some(runs))
        }
        Err(message) => return Err(error(message)),
    };
    let mut human = format!(
        "{} is allowed: it {}.",
        name.unwrap_or(&phone),
        words(Some(&allowed))
    );
    if let Some(runs) = &runs {
        human.push_str(&format!(
            "\nIt isn't in {}. Its key must run this command:\n  {runs}",
            keys.path().display()
        ));
    }
    // A device goes on allowing what it was asked to when it let the phone in.
    let kept = match introduced.filter(|_| follow_only).map(Introductions::load) {
        Some(Ok(kept)) => kept,
        Some(Err(unreadable)) => {
            human.push_str(&format!("\n{unreadable}"));
            Introductions::default()
        }
        None => Introductions::default(),
    };
    let unchanged_on = kept.devices(&phone);
    if !unchanged_on.is_empty() {
        human.push_str(&format!(
            "\nWhat it may do on {} stays the same.",
            unchanged_on.join(", ")
        ));
    }
    let unconfirmed_on: Vec<_> = kept
        .left()
        .into_iter()
        .filter(|left| left.what == Unsettled::AllowedAgain && left.phone == phone)
        .map(|left| left.device)
        .collect();
    for device in &unconfirmed_on {
        human.push_str(&format!(
            "\n{device} hasn't confirmed it yet, and may still allow what it did. It is asked \
             again every few minutes while cagents is open."
        ));
    }
    Ok(CommandOutput {
        command: "mobile.allow",
        data: json!({
            "unchanged_on": unchanged_on,
            "unconfirmed_on": unconfirmed_on,
            "name": name,
            "phone": phone,
            "allowed": allowed,
            "command": runs,
        }),
        human,
    })
}

fn remove(
    mut daemon: Result<ControlClient, String>,
    keys: &AuthorizedKeys,
    paired: &[Phone],
    wanted: &str,
    introduced: Option<&Path>,
) -> Result<CommandOutput, AppError> {
    let (name, phone) = match phones::find(paired.iter(), wanted) {
        Ok(phone) => {
            let fingerprint = phone.key.fingerprint();
            introductions::remove(introduced, daemon, &fingerprint, |daemon| {
                phones::remove(daemon, keys, &phone.key)
            })
            .map_err(error)?;
            (Some(phone.name.clone()), fingerprint)
        }
        Err(message) => {
            let record = daemon.as_mut().map_err(|error| error.clone());
            let before = removed_before(introduced, record, keys, wanted);
            let phone = match &before {
                Some((_, phone)) => phone.clone(),
                None if access::is_fingerprint(wanted) => wanted.to_owned(),
                None => return Err(error(message)),
            };
            // It may still be recorded here, if removing it stopped halfway.
            introductions::remove(introduced, daemon, &phone, |daemon| {
                phones::disallow(daemon, &phone).map(drop)
            })
            .map_err(error)?;
            (before.map(|(name, _)| name), phone)
        }
    };
    let withdrawal = match introduced {
        Some(path) => {
            let known = cagents::device::known().unwrap_or_default();
            introductions::withdraw_left(path, Some(&phone), &known, &cagents::device::run_cli)
                .map_err(error)?
        }
        None => Withdrawal::default(),
    };
    let left = &withdrawal.left;
    let mut human = format!(
        "{} can no longer connect.",
        name.as_deref().unwrap_or(&phone)
    );
    for separate in &withdrawal.separate {
        human.push_str(&format!("\n{}", separate.paired_separately()));
    }
    for (left, reason) in left {
        human.push_str(&format!("\nStill allowed on {}. {reason}", left.device));
    }
    if !left.is_empty() {
        human.push_str(&format!(
            "\nTo try again, run:\n  cagents mobile remove {phone}"
        ));
    }
    let still_allowed: Vec<_> = left.iter().map(|(left, _)| &left.device).collect();
    let paired_separately: Vec<_> = withdrawal
        .separate
        .iter()
        .map(|left| &left.device)
        .collect();
    Ok(CommandOutput {
        command: "mobile.remove",
        data: json!({
            "name": name,
            "phone": phone,
            "still_allowed": still_allowed,
            "paired_separately": paired_separately,
        }),
        human,
    })
}

/// The name and key fingerprint of the one phone already removed here that
/// `wanted` names and a device may still let in.
fn removed_before(
    introduced: Option<&Path>,
    daemon: Result<impl AccessRecord, String>,
    keys: &AuthorizedKeys,
    wanted: &str,
) -> Option<(String, String)> {
    let kept = Introductions::load(introduced?).ok()?;
    let mut left = kept.caught_up(move || daemon, keys).left();
    // One paired again since goes by the name it has now.
    let paired = keys.phones().ok()?;
    left.retain(|left| {
        left.what == Unsettled::Removal
            && (left.phone == wanted || left.phone_name == wanted)
            && !paired
                .iter()
                .any(|paired| paired.key.fingerprint() == left.phone)
    });
    let found = left.pop()?;
    left.iter()
        .all(|left| left.phone == found.phone)
        .then_some((found.phone_name, found.phone))
}

fn error(error: impl std::fmt::Display) -> AppError {
    AppError::new("mobile_phones", error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cagents::mobile::pairing::PublicKey;

    #[test]
    fn a_listed_phone_says_what_it_may_do_and_one_without_a_line_is_not_hidden() {
        let root = tempfile::tempdir().unwrap();
        let keys = AuthorizedKeys::in_home(root.path());
        let (mine, stray) = (PublicKey::ed25519(&[1; 32]), PublicKey::ed25519(&[2; 32]));
        let command = pairing::bridge_command(Path::new("/x/cagents"), &mine).unwrap();
        keys.add_phone(&mine, "Pixel 9", &command).unwrap();
        let paired = [Paired {
            phone: keys.phones().unwrap().remove(0),
            allowed: None,
        }];
        let recorded = [AllowedPhone {
            phone: stray.fingerprint(),
            allowed: Allowed::asked(),
        }];
        assert_eq!(
            list(&paired, &recorded).data,
            json!({ "phones": [
                { "name": "Pixel 9", "phone": mine.fingerprint(), "allowed": null },
                { "name": null, "phone": stray.fingerprint(), "allowed": ["merge", "publish", "start_work"] },
            ]})
        );
        assert_eq!(list(&[], &[]).data, json!({ "phones": [] }));
    }

    #[test]
    fn a_phone_removed_here_is_found_by_its_name_while_a_device_still_lets_it_in() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("phones.json");
        let key = PublicKey::ed25519(&[1; 32]);
        let left = |state: &str| {
            json!({ "given": { key.fingerprint(): {
                "name": "Pixel 9",
                "key": key.openssh(),
                "devices": { "6a0d4c2e-9b1f-4e57-8c3a-7d2e1f0b9a46": {
                    "device": { "name": "laptop", "host": "laptop", "executable": "cagents" },
                    "state": state,
                } },
            } } })
            .to_string()
        };
        let keys = AuthorizedKeys::in_home(root.path());
        let removed_before = |record: Result<&[&PublicKey], String>, wanted: &str| {
            let record =
                record.map(|allowed| Record(allowed.iter().map(|key| key.fingerprint()).collect()));
            removed_before(Some(&path), record, &keys, wanted)
        };
        cagents::mobile::push::write_private(&path, left("withdrawing").as_bytes()).unwrap();
        let found = Some(("Pixel 9".to_owned(), key.fingerprint()));
        assert_eq!(removed_before(Ok(&[]), "Pixel 9"), found);
        assert_eq!(removed_before(Ok(&[]), &key.fingerprint()), found);
        assert_eq!(removed_before(Ok(&[]), "Galaxy"), None);

        // Its removal couldn't be noted: it is gone from here all the same.
        cagents::mobile::push::write_private(&path, left("asked").as_bytes()).unwrap();
        assert_eq!(removed_before(Ok(&[]), "Pixel 9"), found);
        assert_eq!(removed_before(Ok(&[&key]), "Pixel 9"), None);
        assert_eq!(removed_before(Err("cut off".into()), "Pixel 9"), None);

        // Paired again under another name, it isn't meant by the old one.
        cagents::mobile::push::write_private(&path, left("withdrawing").as_bytes()).unwrap();
        let command = pairing::bridge_command(Path::new("/x/cagents"), &key).unwrap();
        keys.add_phone(&key, "Pixel 10", &command).unwrap();
        assert_eq!(removed_before(Ok(&[&key]), "Pixel 9"), None);
    }

    /// A daemon that allows the phones with these key fingerprints.
    struct Record(Vec<String>);

    impl AccessRecord for Record {
        fn phone_access(
            &mut self,
            request: access::Request,
        ) -> Result<Option<access::Reply>, String> {
            assert!(matches!(request, access::Request::List));
            let phones = self.0.iter().map(|phone| AllowedPhone {
                phone: phone.clone(),
                allowed: Allowed::asked(),
            });
            Ok(Some(access::Reply::Phones(phones.collect())))
        }
    }
}
