//! What a Codex `config.toml` sets about who its work is charged to and where
//! its requests go.
//!
//! A new account's home links the reader's own `config.toml`, so that an edit
//! reaches every account. A model provider or an address set there would then
//! take the new account's work, whichever login the reader gives it. Such an
//! account gets a copy without them instead; one the reader already has keeps
//! its link.
//!
//! Only the *names* of settings leave this module, never a value.

use std::{io, path::Path};

use toml::{Table, Value};

use super::home::read_configuration;

/// The file, in a Codex home, that this module reads.
pub const FILE: &str = "config.toml";
/// The table of model providers, which can hold their tokens. One takes work
/// only where `model_provider` names it.
const PROVIDERS: &str = "model_providers";
/// The settings that move work off the account's login, or its requests to
/// another address. A profile can set each of them too.
const DECIDING: [&str; 4] = [
    "model_provider",
    "openai_base_url",
    "chatgpt_base_url",
    LOGIN_METHOD,
];
/// Codex's own model provider, which uses the account's login.
const OWN_PROVIDER: &str = "openai";
/// The setting that allows one way to sign in, and the way that isn't a plan.
const LOGIN_METHOD: &str = "forced_login_method";
const KEY_LOGIN: &str = "api";

/// The settings in `bytes`, or `None` where they aren't TOML, which Codex
/// can't start with either.
fn parse(bytes: &[u8]) -> Option<Table> {
    toml::from_str(std::str::from_utf8(bytes).ok()?).ok()
}

/// The same for an account being added. Once corrected, a file that can't be
/// read now could send the account's work anywhere, without a word about it.
fn parse_for_new_account(bytes: &[u8]) -> io::Result<Table> {
    parse(bytes).ok_or_else(|| {
        // Nothing of the file goes into the message: it may hold a token.
        io::Error::new(
            io::ErrorKind::InvalidData,
            "Codex's config.toml is not valid TOML, so cagents can't tell where it would send the account's work. Correct it, then add the account again",
        )
    })
}

fn sets(table: &Table, name: &str) -> bool {
    match table.get(name) {
        Some(Value::String(text)) => match name {
            "model_provider" => !text.trim().is_empty() && text != OWN_PROVIDER,
            LOGIN_METHOD => text == KEY_LOGIN,
            _ => !text.trim().is_empty(),
        },
        Some(Value::Table(entries)) => !entries.is_empty(),
        Some(_) | None => false,
    }
}

/// Whether the settings or one of their profiles give `name` a value that
/// changes anything.
fn is_set(settings: &Table, name: &str) -> bool {
    sets(settings, name)
        || settings
            .get("profiles")
            .and_then(Value::as_table)
            .is_some_and(|profiles| {
                profiles
                    .values()
                    .filter_map(Value::as_table)
                    .any(|profile| sets(profile, name))
            })
}

fn not_copied(settings: &Table) -> Vec<&'static str> {
    DECIDING
        .into_iter()
        .chain([PROVIDERS])
        .filter(|name| is_set(settings, name))
        .collect()
}

/// Whether `setting` is one of Codex's that move work or requests elsewhere,
/// as [`deciding`] names them. `chatgpt_base_url` isn't: only the sign-in and
/// what is read of the account go there, and the work goes where it went.
pub fn sends_elsewhere(setting: &str) -> bool {
    ["model_provider", "openai_base_url"].contains(&setting)
}

/// What an account whose settings set `setting` says of itself.
pub fn label(setting: &str) -> &'static str {
    if setting == "model_provider" {
        "Uses another provider"
    } else {
        "Uses another address"
    }
}

/// The setting by which `home`'s own settings, which it may link, have its
/// work or requests go elsewhere, at the top or in the profile they select.
/// An error when they can't be read, which says nothing either way. Reads the
/// file, so never on the interface thread.
#[cfg(any(test, feature = "ui", feature = "host"))]
pub(super) fn deciding(home: &Path) -> io::Result<Option<&'static str>> {
    let Some(bytes) = read_configuration(&home.join(FILE))? else {
        return Ok(None);
    };
    // Nothing of the file goes into the message: it may hold a token.
    let settings = parse(&bytes).ok_or(io::ErrorKind::InvalidData)?;
    let profile = settings
        .get("profile")
        .and_then(Value::as_str)
        .and_then(|name| settings.get("profiles")?.get(name)?.as_table());
    Ok(DECIDING
        .into_iter()
        .filter(|name| sends_elsewhere(name))
        // The profile outranks the rest.
        .find(|name| {
            profile
                .filter(|profile| profile.contains_key(*name))
                .map_or_else(|| sets(&settings, name), |profile| sets(profile, name))
        }))
}

/// Whether a home that links these settings has its work go somewhere other
/// than to its own login.
pub(super) fn redirects(bytes: &[u8]) -> io::Result<bool> {
    let settings = parse_for_new_account(bytes)?;
    Ok(DECIDING.iter().any(|name| is_set(&settings, name)))
}

/// What a new account's own `config.toml` holds, given the reader's: the same
/// bytes, unless they set any of these.
pub(super) fn for_new_account(bytes: Vec<u8>) -> io::Result<Vec<u8>> {
    let mut settings = parse_for_new_account(&bytes)?;
    let names = not_copied(&settings);
    if names.is_empty() {
        return Ok(bytes);
    }
    for name in names {
        settings.remove(name);
        if let Some(Value::Table(profiles)) = settings.get_mut("profiles") {
            for (_, profile) in profiles.iter_mut() {
                if let Value::Table(profile) = profile {
                    profile.remove(name);
                }
            }
        }
    }
    toml::to_string(&settings)
        .map(String::into_bytes)
        // Nothing of the file goes into the message.
        .map_err(|_| io::Error::other("Codex's config.toml could not be copied"))
}

/// The names set in `system_home`'s settings that the new account at `home`
/// was made without. Reads both files, so never on the interface thread.
pub(super) fn left_out(system_home: &Path, home: &Path) -> Vec<&'static str> {
    let read = |home: &Path| parse(&read_configuration(&home.join(FILE)).ok()??);
    let Some((system, copy)) = read(system_home).zip(read(home)) else {
        return Vec::new();
    };
    let mut names = not_copied(&system);
    names.retain(|name| !is_set(&copy, name));
    names
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::{
        account::home::{self, CodexConfig, Homes},
        agent::Provider,
    };

    /// Adds an account beside a system home with these settings: whether its
    /// own are a link to them, what it reads, and what it was made without.
    fn added(settings: &str, config: CodexConfig) -> (bool, String, Vec<&'static str>) {
        let directory = tempfile::tempdir().unwrap();
        let system = directory.path().join("system");
        fs::create_dir(&system).unwrap();
        fs::write(system.join(FILE), settings).unwrap();
        let homes = Homes::at(directory.path().join("accounts"));
        let (_, home) = homes
            .create_with_config(Provider::Codex, Some(&system), config)
            .unwrap();
        assert_eq!(
            fs::read_to_string(system.join(FILE)).unwrap(),
            settings,
            "the reader's own file is never changed"
        );
        (
            fs::symlink_metadata(home.join(FILE)).unwrap().is_symlink(),
            fs::read_to_string(home.join(FILE)).unwrap(),
            home::left_out(Provider::Codex, Some(&system), &home),
        )
    }

    #[test]
    fn a_new_account_is_not_linked_to_another_model_provider() {
        let settings = r#"
model = "kept"
model_provider = "fake"
openai_base_url = "https://gateway.invalid"
chatgpt_base_url = "https://chat.invalid"

[model_providers.fake]
base_url = "https://provider.invalid"
experimental_bearer_token = "fake-token"

[profiles.work]
model_provider = "fake"
approval_policy = "on-request"

[mcp_servers.example]
command = "example-mcp"
"#;
        for config in [CodexConfig::Shared, CodexConfig::Copy] {
            let (linked, copy, left_out) = added(settings, config);
            assert!(!linked);
            assert_eq!(
                left_out,
                [
                    "model_provider",
                    "openai_base_url",
                    "chatgpt_base_url",
                    "model_providers"
                ]
            );
            assert!(
                !copy.contains("fake") && !copy.contains(".invalid"),
                "{copy}"
            );
            let copy: Table = toml::from_str(&copy).unwrap();
            assert_eq!(copy["model"].as_str(), Some("kept"));
            assert_eq!(
                copy["profiles"]["work"]["approval_policy"].as_str(),
                Some("on-request")
            );
            assert_eq!(
                copy["mcp_servers"]["example"]["command"].as_str(),
                Some("example-mcp")
            );
        }
    }

    #[test]
    fn a_profile_that_names_a_provider_is_not_linked_either() {
        let (linked, _, left_out) = added(
            "[profiles.work]\nmodel_provider = \"fake\"\n",
            CodexConfig::Shared,
        );
        assert!(!linked);
        assert_eq!(left_out, ["model_provider"]);
    }

    #[test]
    fn settings_that_leave_work_on_the_login_stay_shared() {
        for settings in [
            "model = \"kept\"\n",
            "model_provider = \"openai\"\n",
            "openai_base_url = \"\"\n",
            // Defined, and used by nothing.
            "[model_providers.fake]\nbase_url = \"https://provider.invalid\"\n",
            "forced_login_method = \"chatgpt\"\n",
        ] {
            let (linked, _, left_out) = added(settings, CodexConfig::Shared);
            assert!(linked, "{settings}");
            assert!(left_out.is_empty(), "{settings}");
        }
        let (linked, copy, _) = added("model = \"kept\" # why\n", CodexConfig::Copy);
        assert!(!linked);
        assert_eq!(copy, "model = \"kept\" # why\n");
    }

    #[test]
    fn a_required_key_sign_in_is_left_out() {
        for config in [CodexConfig::Shared, CodexConfig::Copy] {
            let (linked, copy, left_out) =
                added("model = \"kept\"\nforced_login_method = \"api\"\n", config);
            assert!(!linked);
            assert_eq!(copy, "model = \"kept\"\n");
            assert_eq!(left_out, [LOGIN_METHOD]);
        }
    }

    /// An account from before new ones went without these keeps its link, and
    /// is told apart by it.
    #[test]
    fn settings_that_send_work_elsewhere_are_named() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path();
        let named = |settings: &str| {
            fs::write(home.join(FILE), settings).unwrap();
            deciding(home).unwrap()
        };
        assert_eq!(deciding(home).unwrap(), None, "no settings at all");
        for (settings, setting) in [
            ("model_provider = \"fake\"\n", Some("model_provider")),
            (
                "openai_base_url = \"https://gateway.invalid\"\n",
                Some("openai_base_url"),
            ),
            (
                "profile = \"work\"\n[profiles.work]\nmodel_provider = \"fake\"\n",
                Some("model_provider"),
            ),
            (
                "profile = \"work\"\nmodel_provider = \"fake\"\n[profiles.work]\nmodel_provider = \"openai\"\n",
                None,
            ),
            // Selected by nothing.
            ("[profiles.work]\nmodel_provider = \"fake\"\n", None),
            ("model_provider = \"openai\"\n", None),
            ("forced_login_method = \"api\"\n", None),
            // Takes the sign-in, and none of the work.
            ("chatgpt_base_url = \"https://chat.invalid\"\n", None),
        ] {
            assert_eq!(named(settings), setting, "{settings}");
            assert!(setting.is_none_or(sends_elsewhere));
        }
        // What can't be read doesn't say that nothing is set.
        fs::write(home.join(FILE), "model_provider = \"fake-token").unwrap();
        let error = deciding(home).unwrap_err().to_string();
        assert!(!error.contains("fake-token"), "{error}");
    }

    #[test]
    fn settings_that_cannot_be_read_are_refused_without_quoting_them() {
        let directory = tempfile::tempdir().unwrap();
        let system = directory.path().join("system");
        fs::create_dir(&system).unwrap();
        let homes = Homes::at(directory.path().join("accounts"));
        for settings in [&b"model_provider = \"fake-token"[..], b"# \xff"] {
            fs::write(system.join(FILE), settings).unwrap();
            for config in [CodexConfig::Shared, CodexConfig::Copy] {
                let error = homes
                    .create_with_config(Provider::Codex, Some(&system), config)
                    .unwrap_err()
                    .to_string();
                assert!(error.contains("not valid TOML"), "{error}");
                assert!(!error.contains("fake-token"), "{error}");
                assert_eq!(home::settings_to_correct(&error), Some(FILE));
            }
        }
        // Not a file at all.
        fs::remove_file(system.join(FILE)).unwrap();
        fs::create_dir(system.join(FILE)).unwrap();
        let error = homes
            .create(Provider::Codex, Some(&system))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("Codex's config.toml can't be read"),
            "{error}"
        );
        assert!(
            !system.with_file_name("accounts").exists(),
            "no home is left"
        );
    }
}
