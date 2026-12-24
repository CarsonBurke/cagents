//! `cagents mobile phones`, `allow` and `remove`: which phones may act for
//! the person here, as the desktop's phone menu shows and changes it.

use std::path::Path;

use serde_json::json;

use super::{AppError, CommandOutput, control_daemon_client};
use cagents::{
    control::{ControlClient, grammar::mobile_notify::MobileCommand},
    mobile::{
        access::{self, Ability, Allowed, AllowedPhone},
        pairing::{self, AuthorizedKeys, Phone},
        phones::{self, Paired},
    },
};

pub(super) fn execute(command: MobileCommand) -> Result<CommandOutput, AppError> {
    let keys = AuthorizedKeys::of_user().map_err(error)?;
    let phones = keys
        .phones()
        .map_err(|cause| error(format!("Could not read {}: {cause}", keys.path().display())))?;
    match command {
        MobileCommand::Phones => {
            let mut daemon = control_daemon_client()?;
            let recorded = phones::recorded(&mut daemon).map_err(error)?;
            let paired = phones::paired(&mut daemon, phones).map_err(error)?;
            Ok(list(&paired, &recorded))
        }
        MobileCommand::Allow { phone, follow_only } => {
            let cli = pairing::installed_cli().map_err(error)?;
            allow(
                &mut control_daemon_client()?,
                &keys,
                &phones,
                &phone,
                follow_only,
                &cli,
            )
        }
        MobileCommand::Remove { phone } => {
            let daemon = control_daemon_client().map_err(|error| error.message);
            remove(daemon, &keys, &phones, &phone)
        }
        MobileCommand::Notify { .. } => unreachable!("handled by mobile_notify"),
    }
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
            phones::allow_paired(daemon, keys, phone, &allowed, cli).map_err(error)?;
            (Some(phone.name.as_str()), fingerprint, None)
        }
        // Set up in a file only sshd reads, or not yet.
        Err(_) if access::is_fingerprint(wanted) => {
            let runs = pairing::bridge_command_for(cli, wanted).map_err(error)?;
            phones::allow(daemon, wanted, &allowed).map_err(error)?;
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
    Ok(CommandOutput {
        command: "mobile.allow",
        data: json!({
            "name": name,
            "phone": phone,
            "allowed": allowed,
            "command": runs,
        }),
        human,
    })
}

fn remove(
    daemon: Result<ControlClient, String>,
    keys: &AuthorizedKeys,
    paired: &[Phone],
    wanted: &str,
) -> Result<CommandOutput, AppError> {
    let (name, phone) = match phones::find(paired.iter(), wanted) {
        Ok(phone) => {
            phones::remove(daemon, keys, &phone.key).map_err(error)?;
            (Some(phone.name.as_str()), phone.key.fingerprint())
        }
        Err(_) if access::is_fingerprint(wanted) => {
            phones::disallow(daemon, wanted).map_err(error)?;
            (None, wanted.to_owned())
        }
        Err(message) => return Err(error(message)),
    };
    Ok(CommandOutput {
        command: "mobile.remove",
        human: format!("{} can no longer connect.", name.unwrap_or(&phone)),
        data: json!({ "name": name, "phone": phone }),
    })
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
}
