use std::{
    io::{self, IsTerminal},
    path::Path,
};

use serde_json::json;

use super::{AppError, CommandOutput, control_daemon_client};
use cagents::{
    mobile::{
        notify::{self, Detail, Settings},
        pairing::{AuthorizedKeys, NotificationTopicError},
    },
    notifications::TestOutcome,
};

use cagents::control::grammar::mobile_notify::*;

pub(super) fn execute(command: MobileCommand, json: bool) -> Result<CommandOutput, AppError> {
    let path =
        notify::settings_path().ok_or_else(|| error("Cannot find mobile notification settings"))?;
    let keys =
        || AuthorizedKeys::of_user().map_err(|_| error("Could not find your phone pairings"));
    execute_on(command, &path, keys, json)
}

fn execute_on(
    MobileCommand::Notify { command }: MobileCommand,
    path: &Path,
    keys: impl Fn() -> Result<AuthorizedKeys, AppError>,
    json: bool,
) -> Result<CommandOutput, AppError> {
    match command {
        NotifyCommand::Status => Ok(status(
            "mobile.notify.status",
            &Settings::load(path).map_err(error)?,
            &keys,
        )),
        NotifyCommand::Set {
            enabled,
            server,
            detail,
            finished,
            phone,
        } => {
            let server = server
                .as_deref()
                .map(notify::relay_origin)
                .transpose()
                .map_err(error)?;
            let settings = Settings::update(path, |settings| {
                if let Some(server) = server {
                    settings.server = server;
                }
                if let Some(enabled) = enabled {
                    settings.enabled = enabled;
                }
                if let Some(detail) = detail {
                    settings.detail = match detail {
                        DetailArg::Generic => Detail::Generic,
                        DetailArg::Titles => Detail::Titles,
                    };
                }
                if let Some(finished) = finished {
                    settings.finished = finished;
                }
                if let Some(phone) = phone {
                    let keys = keys().map_err(|_| "Could not find your phone pairings")?;
                    let phones = keys
                        .phones()
                        .map_err(|_| "Could not read your phone pairings")?;
                    let restricted = phones.iter().filter(|candidate| candidate.restricted);
                    let selected = if let Some(exact) = restricted
                        .clone()
                        .find(|candidate| candidate.key.fingerprint() == phone)
                    {
                        exact
                    } else {
                        let mut matches = restricted.filter(|candidate| candidate.name == phone);
                        let selected = matches
                            .next()
                            .ok_or("No paired phone matches that name or fingerprint")?;
                        if matches.any(|candidate| candidate.key != selected.key) {
                            return Err(
                                "More than one phone has that name. Use its SSH fingerprint."
                                    .into(),
                            );
                        }
                        selected
                    };
                    settings.phone_generation =
                        Some(keys.prepare_notification_phone(&selected.key)?);
                    settings.phone = Some(selected.key.fingerprint());
                }
                if settings.enabled {
                    paired_topic(settings, &keys).map_err(|error| error.message)?;
                }
                Ok(())
            })
            .map_err(error)?;
            Ok(status("mobile.notify.set", &settings, &keys))
        }
        NotifyCommand::Subscribe => {
            if json || !io::stdout().is_terminal() {
                return Err(error(
                    "Show the private topic in an interactive terminal without --json",
                ));
            }
            let settings = Settings::load(path).map_err(error)?;
            let topic = paired_topic(&settings, &keys)?;
            Ok(CommandOutput {
                command: "mobile.notify.subscribe",
                data: json!({}),
                human: format!("Server  {}\nTopic   {topic}", settings.server),
            })
        }
        NotifyCommand::Test => {
            if !Settings::load(path).map_err(error)?.enabled {
                return Err(error("Enable mobile notifications before sending a test"));
            }
            match control_daemon_client()?
                .send_test_mobile_notification()
                .map_err(error)?
            {
                TestOutcome::Sent => Ok(CommandOutput {
                    command: "mobile.notify.test",
                    data: json!({"accepted": true}),
                    human: "The relay accepted the test notification".into(),
                }),
                TestOutcome::Unavailable(message) => Err(error(message)),
                TestOutcome::TimedOut => Err(error("The mobile notification test timed out")),
            }
        }
    }
}

fn paired_topic(
    settings: &Settings,
    keys: &impl Fn() -> Result<AuthorizedKeys, AppError>,
) -> Result<String, AppError> {
    let (phone, generation) = settings.selected_phone().map_err(error)?;
    keys()?
        .notification_topic(phone, generation, &settings.server)
        .map_err(error)
}

fn status(
    command: &'static str,
    settings: &Settings,
    keys: &impl Fn() -> Result<AuthorizedKeys, AppError>,
) -> CommandOutput {
    let enabled = if settings.enabled { "on" } else { "off" };
    let detail = match settings.detail {
        Detail::Generic => "generic",
        Detail::Titles => "titles",
    };
    let phone_selected = settings.phone.is_some();
    let phone_problem = settings.phone.as_deref().and_then(|phone| match keys() {
        Ok(keys) => keys
            .notification_topic_for_selection(phone, settings.phone_generation, &settings.server)
            .err()
            .map(|problem| (problem.message().to_owned(), recovery(problem))),
        Err(error) => Some((
            error.message,
            "Run this command on the computer and under the user account that paired the phone.",
        )),
    });
    let phone_ready = phone_selected && phone_problem.is_none();
    let mut human = format!(
        "Mobile notifications  {enabled}\nServer                {}\nDetail                {detail}\nSuccessful runs       {}\nPhone selected        {}",
        settings.server,
        if settings.finished { "on" } else { "off" },
        if phone_selected { "yes" } else { "no" },
    );
    if let Some((problem, recovery)) = &phone_problem {
        human.push_str(&format!("\nPhone setup           {problem}\n{recovery}"));
    } else if phone_ready {
        human.push_str("\nPhone setup           ready");
    }
    CommandOutput {
        command,
        data: json!({
            "enabled": settings.enabled,
            "server": settings.server,
            "detail": detail,
            "finished": settings.finished,
            "phone_selected": phone_selected,
            "phone_ready": phone_ready,
            "phone_problem": phone_problem.map(|(message, _)| message),
        }),
        human,
    }
}

fn recovery(problem: NotificationTopicError) -> &'static str {
    use NotificationTopicError::*;

    match problem {
        PairingsUnreadable => {
            "Check that ~/.ssh/authorized_keys is a readable file you own, then run status again."
        }
        PhoneUnpaired => {
            "If the phone is still listed in cagents, remove it first. Pair the phone in cagents on this computer. Then run cagents mobile notify set --phone PHONE and subscribe again."
        }
        ConsentMissing | ConsentOutdated | TopicMissing => {
            "Run cagents mobile notify set --phone PHONE and subscribe again."
        }
        TopicUnreadable => {
            "Remove the phone from cagents. Check that ~/.ssh/cagents-notify is a private directory you own. If the phone's topic entry remains there as a file, link, or directory, move it aside. Pair the phone again, then run cagents mobile notify set --phone PHONE and subscribe again."
        }
    }
}

fn error(error: impl std::fmt::Display) -> AppError {
    AppError::new("mobile_notification", error)
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;
    use cagents::{
        control::grammar::{Cli, TopCommand},
        mobile::pairing::PublicKey,
    };

    fn cli(args: &[&str], path: &Path, keys: &AuthorizedKeys) -> Result<CommandOutput, AppError> {
        let command = Cli::try_parse_from(
            ["cagents", "--json", "mobile", "notify"]
                .into_iter()
                .chain(args.iter().copied()),
        )
        .unwrap()
        .command;
        let TopCommand::Mobile { command } = command else {
            panic!("mobile command")
        };
        execute_on(command, path, || Ok(keys.clone()), true)
    }

    #[test]
    fn settings_and_status_keep_pairing_secrets_out_of_cli_output() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("mobile-notify.json");
        let keys = AuthorizedKeys::in_home(root.path());
        let cli = |args: &[&str]| cli(args, &path, &keys);
        let status = cli(&["status"]).unwrap();
        assert_eq!(status.data["enabled"], false);
        assert_eq!(status.data["detail"], "generic");
        assert_eq!(status.data["phone_ready"], false);
        assert!(status.data["phone_problem"].is_null());
        assert!(!path.exists());
        assert!(cli(&["test"]).is_err());
        assert!(cli(&["set", "--enabled", "true"]).is_err());
        assert!(cli(&["set", "--server", "https://ntfy.sh/sensitive"]).is_err());
        assert!(!path.exists());

        let key = PublicKey::ed25519(&[3; 32]);
        keys.add_phone(
            &key,
            "Fixture phone",
            "/fixture/cagents daemon bridge --mobile",
        )
        .unwrap();
        let server = notify::relay_origin("https://ntfy.sh").unwrap();
        let selected = cli(&[
            "set",
            "--phone",
            "Fixture phone",
            "--enabled",
            "true",
            "--detail",
            "titles",
        ])
        .unwrap();
        let settings = Settings::load(&path).unwrap();
        let (phone, generation) = settings.selected_phone().unwrap();
        let topic = keys.notification_topic(phone, generation, &server).unwrap();
        assert_eq!(selected.data["enabled"], true);
        assert_eq!(selected.data["detail"], "titles");
        assert_eq!(selected.data["phone_selected"], true);
        let status = cli(&["status"]).unwrap();
        assert_eq!(status.data["phone_ready"], true);
        assert!(status.data["phone_problem"].is_null());
        let saved = std::fs::read(&path).unwrap();
        let excessive_server = format!("https://{}.org", "x".repeat(5000));
        assert!(cli(&["set", "--server", &excessive_server]).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), saved);
        for secret in [topic.as_str(), phone] {
            assert!(!selected.human.contains(secret));
            assert!(!selected.data.to_string().contains(secret));
            assert!(!status.human.contains(secret));
            assert!(!status.data.to_string().contains(secret));
            assert!(!std::fs::read_to_string(&path).unwrap().contains(&topic));
        }
        assert!(cli(&["subscribe"]).is_err()); // --json never emits the subscription secret
        let authorization = keys.read().unwrap();
        std::fs::write(keys.path(), authorization.replace(",restrict ", " ")).unwrap();
        let unrestricted = cli(&["status"]).unwrap();
        assert_eq!(unrestricted.data["phone_ready"], false);
        assert!(unrestricted.human.contains("If the phone is still listed"));
        assert!(cli(&["set", "--phone", "Fixture phone"]).is_err());

        keys.remove_phone(&key).unwrap();
        let status = cli(&["status"]).unwrap();
        assert_eq!(status.data["enabled"], true);
        assert_eq!(status.data["phone_selected"], true);
        assert_eq!(status.data["phone_ready"], false);
        assert_eq!(
            status.data["phone_problem"],
            "The selected phone is no longer paired"
        );
        assert!(status.human.contains("Pair the phone in cagents"));
        assert!(
            status
                .human
                .contains("cagents mobile notify set --phone PHONE")
        );
        assert_eq!(std::fs::read(&path).unwrap(), saved);
        assert_eq!(
            cli(&["set", "--enabled", "false"]).unwrap().data["enabled"],
            false
        );
    }

    #[test]
    fn a_phone_paired_again_to_start_work_keeps_its_notifications() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("mobile-notify.json");
        let keys = AuthorizedKeys::in_home(root.path());
        let cli = |args: &[&str]| cli(args, &path, &keys);
        let key = PublicKey::ed25519(&[5; 32]);
        keys.add_phone(
            &key,
            "Fixture phone",
            "/fixture/cagents daemon bridge --mobile",
        )
        .unwrap();
        cli(&["set", "--phone", "Fixture phone", "--enabled", "true"]).unwrap();
        assert_eq!(cli(&["status"]).unwrap().data["phone_ready"], true);

        assert_eq!(
            keys.add_phone(
                &key,
                "Fixture phone",
                "/fixture/cagents daemon bridge --mobile --start-work",
            ),
            Ok(cagents::mobile::pairing::Added::Renewed)
        );
        let phones = keys.phones().unwrap();
        assert_eq!(phones.len(), 1);
        assert!(phones[0].starts_work);
        let status = cli(&["status"]).unwrap();
        assert_eq!(status.data["phone_ready"], true);
        assert!(status.data["phone_problem"].is_null());
        // A phone that can start work is selected by name like any other.
        cli(&["set", "--phone", "Fixture phone"]).unwrap();
        keys.remove_phone(&key).unwrap();
        assert_eq!(keys.phones().unwrap(), []);
    }

    #[test]
    fn legacy_enabled_settings_require_phone_reselection() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("mobile-notify.json");
        let keys = AuthorizedKeys::in_home(root.path());
        let key = PublicKey::ed25519(&[3; 32]);
        keys.add_phone(
            &key,
            "Fixture phone",
            "/fixture/cagents daemon bridge --mobile",
        )
        .unwrap();
        Settings::update(&path, |settings| {
            settings.enabled = true;
            settings.phone = Some(key.fingerprint());
            Ok(())
        })
        .unwrap();
        let saved = std::fs::read(&path).unwrap();
        let status = cli(&["status"], &path, &keys).unwrap();
        assert_eq!(status.data["enabled"], true);
        assert_eq!(status.data["phone_selected"], true);
        assert_eq!(status.data["phone_ready"], false);
        assert!(
            status.data["phone_problem"]
                .as_str()
                .unwrap()
                .contains("--phone")
        );
        assert!(cli(&["set", "--enabled", "true"], &path, &keys).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), saved);
        keys.remove_phone(&key).unwrap();
        let status = cli(&["status"], &path, &keys).unwrap();
        assert_eq!(
            status.data["phone_problem"],
            "The selected phone is no longer paired"
        );
        assert!(status.human.contains("Pair the phone in cagents"));
        keys.add_phone(
            &key,
            "Fixture phone",
            "/fixture/cagents daemon bridge --mobile",
        )
        .unwrap();
        cli(&["set", "--phone", "Fixture phone"], &path, &keys).unwrap();
        assert!(Settings::load(&path).unwrap().selected_phone().is_ok());
    }

    #[test]
    fn status_reports_a_same_key_repairing_until_the_phone_is_selected_again() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("mobile-notify.json");
        let keys = AuthorizedKeys::in_home(root.path());
        let key = PublicKey::ed25519(&[3; 32]);
        keys.add_phone(
            &key,
            "Fixture phone",
            "/fixture/cagents daemon bridge --mobile",
        )
        .unwrap();
        let unmarked = keys.read().unwrap();
        let cli = |args: &[&str]| cli(args, &path, &keys);
        cli(&["set", "--phone", "Fixture phone", "--enabled", "true"]).unwrap();
        let saved = std::fs::read(&path).unwrap();

        // Replacing the authorization in an older version leaves relay settings alone.
        std::fs::write(keys.path(), &unmarked).unwrap();
        let status = cli(&["status"]).unwrap();
        assert_eq!(status.data["enabled"], true);
        assert_eq!(status.data["phone_selected"], true);
        assert_eq!(status.data["phone_ready"], false);
        assert!(
            status.data["phone_problem"]
                .as_str()
                .unwrap()
                .contains("again")
        );
        assert!(
            status
                .human
                .ends_with("Run cagents mobile notify set --phone PHONE and subscribe again.")
        );
        assert_eq!(std::fs::read(&path).unwrap(), saved);
        assert_eq!(keys.read().unwrap(), unmarked);

        cli(&["set", "--phone", "Fixture phone"]).unwrap();
        let status = cli(&["status"]).unwrap();
        assert_eq!(status.data["enabled"], true);
        assert_eq!(status.data["phone_ready"], true);
        assert!(status.data["phone_problem"].is_null());
    }

    #[test]
    fn a_failed_settings_write_leaves_a_repaired_phone_unselected() {
        use std::{cell::Cell, fs};

        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config");
        let displaced_config = root.path().join("saved-config");
        let path = config.join("mobile-notify.json");
        let keys = AuthorizedKeys::in_home(root.path());
        let key = PublicKey::ed25519(&[3; 32]);
        let name = "Fixture phone";
        let fingerprint = key.fingerprint();
        keys.add_phone(&key, name, "/fixture/cagents daemon bridge --mobile")
            .unwrap();
        let unmarked = keys.read().unwrap();
        cli(&["set", "--phone", name, "--enabled", "true"], &path, &keys).unwrap();
        let saved = fs::read(&path).unwrap();
        let old = Settings::load(&path).unwrap();
        fs::write(keys.path(), unmarked).unwrap();

        let pending = Cell::new(None);
        let result = execute_on(
            MobileCommand::Notify {
                command: NotifyCommand::Set {
                    enabled: None,
                    server: None,
                    detail: None,
                    finished: None,
                    phone: Some(name.into()),
                },
            },
            &path,
            || {
                // The second lookup verifies the candidate after the pairing
                // marker is saved and before the settings file is written.
                if let Some(generation) = keys.phone_generation(&fingerprint).unwrap() {
                    pending.set(Some(generation));
                    fs::rename(&config, &displaced_config).unwrap();
                    fs::write(&config, b"blocks the settings write").unwrap();
                }
                Ok(keys.clone())
            },
            true,
        );
        fs::remove_file(&config).unwrap();
        fs::rename(&displaced_config, &config).unwrap();
        let Err(error) = result else {
            panic!("the settings write should have failed");
        };
        assert_eq!(error.message, "Could not save mobile notification settings");
        let pending = pending.get().unwrap();
        assert_ne!(Some(pending), old.phone_generation);
        assert_eq!(fs::read(&path).unwrap(), saved);
        assert_eq!(keys.phone_generation(&fingerprint), Ok(Some(pending)));
        assert!(paired_topic(&old, &|| Ok(keys.clone())).is_err());

        cli(&["set", "--phone", name], &path, &keys).unwrap();
        let current = Settings::load(&path).unwrap();
        assert_eq!(current.phone_generation, Some(pending));
        assert!(paired_topic(&current, &|| Ok(keys.clone())).is_ok());
    }

    #[test]
    fn status_distinguishes_an_unreadable_topic_from_one_reselection_can_recreate() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("mobile-notify.json");
        let keys = AuthorizedKeys::in_home(root.path());
        let key = PublicKey::ed25519(&[3; 32]);
        keys.add_phone(
            &key,
            "Fixture phone",
            "/fixture/cagents daemon bridge --mobile",
        )
        .unwrap();
        let cli = |args: &[&str]| cli(args, &path, &keys);
        cli(&["set", "--phone", "Fixture phone", "--enabled", "true"]).unwrap();
        let saved = std::fs::read(&path).unwrap();
        let authorization = keys.read().unwrap();
        let topic_path = std::fs::read_dir(keys.path().with_file_name("cagents-notify"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let corrupt = "private-data-in-an-invalid-topic-record";
        std::fs::write(&topic_path, corrupt).unwrap();

        let status = cli(&["status"]).unwrap();
        assert_eq!(status.data["enabled"], true);
        assert_eq!(status.data["phone_selected"], true);
        assert_eq!(status.data["phone_ready"], false);
        assert_eq!(
            status.data["phone_problem"],
            "The selected phone has no readable notification topic"
        );
        assert!(status.human.contains("Remove the phone from cagents."));
        assert!(
            status
                .human
                .contains("file, link, or directory, move it aside")
        );
        for secret in [corrupt, &key.fingerprint(), topic_path.to_str().unwrap()] {
            assert!(!status.human.contains(secret));
            assert!(!status.data.to_string().contains(secret));
        }
        assert!(cli(&["set", "--phone", "Fixture phone"]).is_err());
        assert_eq!(std::fs::read_to_string(&topic_path).unwrap(), corrupt);
        assert_eq!(std::fs::read(&path).unwrap(), saved);
        assert_eq!(keys.read().unwrap(), authorization);

        std::fs::remove_file(&topic_path).unwrap();
        let missing = cli(&["status"]).unwrap();
        assert_eq!(missing.data, status.data);
        assert!(
            missing
                .human
                .ends_with("Run cagents mobile notify set --phone PHONE and subscribe again.")
        );
        let ready = cli(&["set", "--phone", "Fixture phone"]).unwrap();
        assert_eq!(ready.data["enabled"], true);
        assert_eq!(ready.data["phone_ready"], true);

        // An entry that is itself a directory survives revocation.
        std::fs::remove_file(&topic_path).unwrap();
        std::fs::create_dir(&topic_path).unwrap();
        let displaced = cli(&["status"]).unwrap();
        assert_eq!(displaced.data["phone_ready"], false);
        assert!(
            displaced
                .human
                .contains("file, link, or directory, move it aside")
        );
        keys.remove_phone(&key).unwrap();
        assert!(topic_path.is_dir());
        std::fs::rename(&topic_path, topic_path.with_extension("old")).unwrap();
        keys.add_phone(
            &key,
            "Fixture phone",
            "/fixture/cagents daemon bridge --mobile",
        )
        .unwrap();
        let ready = cli(&["set", "--phone", "Fixture phone"]).unwrap();
        assert_eq!(ready.data["enabled"], true);
        assert_eq!(ready.data["phone_ready"], true);
    }

    #[test]
    fn an_exact_phone_fingerprint_takes_precedence_over_a_display_name() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("mobile-notify.json");
        let keys = AuthorizedKeys::in_home(root.path());
        let first = PublicKey::ed25519(&[3; 32]);
        let second = PublicKey::ed25519(&[4; 32]);
        let fingerprint = first.fingerprint();
        let command = "/fixture/cagents daemon bridge --mobile";
        keys.add_phone(&first, "Shared name", command).unwrap();
        keys.add_phone(&second, "Shared name", command).unwrap();
        assert!(cli(&["set", "--phone", "Shared name"], &path, &keys).is_err());

        // An existing authorized_keys entry can use an arbitrary comment.
        let contents = keys.read().unwrap();
        std::fs::write(
            keys.path(),
            format!(
                "{contents}command=\"{command}\",restrict {} {fingerprint}\n",
                second.openssh()
            ),
        )
        .unwrap();

        cli(&["set", "--phone", &fingerprint], &path, &keys).unwrap();
        assert_eq!(Settings::load(&path).unwrap().phone, Some(fingerprint));
    }
}
