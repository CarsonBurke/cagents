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

use std::path::Path;

use toml::{Table, Value};

use super::home::read_configuration;

/// The file, in a Codex home, that this module reads.
pub const FILE: &str = "config.toml";
/// The table of model providers, which can hold their tokens. One takes work
/// only where `model_provider` names it.
const PROVIDERS: &str = "model_providers";
/// The settings that move work off the account's login, or its requests to
/// another address. A profile can set each of them too.
const DECIDING: [&str; 3] = ["model_provider", "openai_base_url", "chatgpt_base_url"];
/// Codex's own model provider, which uses the account's login.
const OWN_PROVIDER: &str = "openai";

/// The settings in `bytes`, or `None` where they aren't TOML, which Codex
/// can't start with either.
fn parse(bytes: &[u8]) -> Option<Table> {
    toml::from_str(std::str::from_utf8(bytes).ok()?).ok()
}

fn sets(table: &Table, name: &str) -> bool {
    match table.get(name) {
        Some(Value::String(text)) => {
            !text.trim().is_empty() && !(name == "model_provider" && text == OWN_PROVIDER)
        }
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

/// Whether a home that links these settings has its work go somewhere other
/// than to its own login.
pub(super) fn redirects(bytes: &[u8]) -> bool {
    parse(bytes).is_some_and(|settings| DECIDING.iter().any(|name| is_set(&settings, name)))
}

/// What a new account's own `config.toml` holds, given the reader's: the same
/// bytes, unless they set any of these.
pub(super) fn for_new_account(bytes: Vec<u8>) -> std::io::Result<Vec<u8>> {
    let Some(mut settings) = parse(&bytes) else {
        return Ok(bytes);
    };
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
        .map_err(|_| std::io::Error::other("Codex's config.toml could not be copied"))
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
            "not toml",
        ] {
            let (linked, _, left_out) = added(settings, CodexConfig::Shared);
            assert!(linked, "{settings}");
            assert!(left_out.is_empty(), "{settings}");
        }
        let (linked, copy, _) = added("model = \"kept\" # why\n", CodexConfig::Copy);
        assert!(!linked);
        assert_eq!(copy, "model = \"kept\" # why\n");
    }
}
