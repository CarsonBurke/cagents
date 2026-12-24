//! The credentials a Claude home's own `settings.json` sets.
//!
//! Claude Code prefers a key, token or cloud provider from its settings to
//! the plan the home is signed in to, so a copied setting would charge the
//! work of a new account to it without anyone choosing that. A new account's
//! copy therefore leaves them out, along with the gateway they were for.
//!
//! Only the *names* of settings leave this module. A value is never stored,
//! logged or put into an error, and the reader's own file is only read.

use std::{borrow::Cow, io, path::Path};

use serde_json::{Map, Value};

use super::{credential_overrides, home::read_configuration};
use crate::agent::Provider;

/// The file, in a Claude home, that this module reads.
pub const FILE: &str = "settings.json";
/// The setting naming a command that prints a key.
const KEY_HELPER: &str = "apiKeyHelper";
/// The object of environment variables Claude Code sets for itself.
const ENVIRONMENT: &str = "env";

/// The settings that decide by themselves what Claude Code's work is charged
/// to, the one it prefers first. See docs/user-guide.md, "Account credential
/// isolation", for the source.
const DECIDING: [&str; 12] = [
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "CLAUDE_CODE_USE_MANTLE",
    "CLAUDE_CODE_USE_ANTHROPIC_AWS",
    "CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_API_KEY",
    KEY_HELPER,
    "CLAUDE_CODE_OAUTH_TOKEN",
    "ANTHROPIC_PROFILE",
    "ANTHROPIC_FEDERATION_RULE_ID",
];

/// Where a key's requests go. Without the key, they would send the plan's
/// sign-in to the key's gateway. Set without a key, they are the reader's own
/// proxy for the plan, and stay.
const GATEWAY: [&str; 2] = ["ANTHROPIC_BASE_URL", "ANTHROPIC_CUSTOM_HEADERS"];

/// The settings in `bytes`, or `None` when they aren't a JSON object. An
/// empty file sets nothing.
fn parse(bytes: &[u8]) -> Option<Map<String, Value>> {
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Some(Map::new());
    }
    serde_json::from_slice(bytes).ok()
}

/// Whether `settings` gives `name` a value Claude Code would act on. An empty
/// one is no key, and a cloud provider's switch can be turned off.
fn is_set(settings: &Map<String, Value>, name: &str) -> bool {
    let value = if name == KEY_HELPER {
        settings.get(name)
    } else {
        settings
            .get(ENVIRONMENT)
            .and_then(|environment| environment.get(name))
    };
    let text = match value {
        Some(Value::String(text)) => Cow::Borrowed(text.trim()),
        Some(Value::Number(number)) => Cow::Owned(number.to_string()),
        Some(Value::Bool(on)) => Cow::Borrowed(if *on { "true" } else { "false" }),
        Some(Value::Null | Value::Array(_) | Value::Object(_)) | None => return false,
    };
    if name.starts_with("CLAUDE_CODE_USE_") {
        ["1", "true", "yes", "on"]
            .iter()
            .any(|on| text.eq_ignore_ascii_case(on))
    } else {
        !text.is_empty()
    }
}

/// The names a new account's copy of `settings` goes without.
fn not_copied(settings: &Map<String, Value>) -> Vec<&'static str> {
    let mut names: Vec<_> = credential_overrides(Provider::Claude)
        .iter()
        .copied()
        .chain([KEY_HELPER])
        .filter(|name| is_set(settings, name))
        .collect();
    if names.iter().any(|name| DECIDING.contains(name)) {
        names.extend(GATEWAY.into_iter().filter(|name| is_set(settings, name)));
    }
    names
}

/// What a new account's `settings.json` holds, given the reader's: the same
/// bytes, unless they set a credential.
pub(super) fn for_new_account(bytes: Vec<u8>) -> io::Result<Vec<u8>> {
    let Some(mut settings) = parse(&bytes) else {
        // Nothing of the file goes into the message: it may hold a key.
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Claude's settings.json is not valid JSON, so it can't be copied without the keys it may hold. Correct it, then add the account again",
        ));
    };
    let names = not_copied(&settings);
    if names.is_empty() {
        return Ok(bytes);
    }
    for name in names {
        if name == KEY_HELPER {
            settings.remove(name);
        } else if let Some(Value::Object(environment)) = settings.get_mut(ENVIRONMENT) {
            environment.remove(name);
        }
    }
    serde_json::to_vec_pretty(&settings).map_err(io::Error::other)
}

fn read(home: &Path) -> Option<Map<String, Value>> {
    parse(&read_configuration(&home.join(FILE)).ok()??)
}

/// The names set in `system_home`'s settings that the new account at `home`
/// was made without. Reads both files, so never on the interface thread.
pub fn left_out(provider: Provider, system_home: Option<&Path>, home: &Path) -> Vec<&'static str> {
    if provider != Provider::Claude {
        return Vec::new();
    }
    let Some((system, copy)) = system_home.and_then(read).zip(read(home)) else {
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
    use crate::account::home::Homes;

    fn homes() -> (tempfile::TempDir, std::path::PathBuf, Homes) {
        let directory = tempfile::tempdir().unwrap();
        let system = directory.path().join("system");
        fs::create_dir(&system).unwrap();
        let homes = Homes::at(directory.path().join("accounts"));
        (directory, system, homes)
    }

    /// Adds an account beside a system home with these settings, and returns
    /// its own, with the names it was made without.
    fn added(settings: &str) -> (Value, Vec<&'static str>) {
        let (_directory, system, homes) = homes();
        fs::write(system.join(FILE), settings).unwrap();
        let (_, home) = homes.create(Provider::Claude, Some(&system)).unwrap();
        assert_eq!(
            fs::read_to_string(system.join(FILE)).unwrap(),
            settings,
            "the reader's own file is never changed"
        );
        let copy = serde_json::from_slice(&fs::read(home.join(FILE)).unwrap()).unwrap();
        (copy, left_out(Provider::Claude, Some(&system), &home))
    }

    #[test]
    fn a_new_account_is_made_without_any_credential_the_settings_set() {
        for name in credential_overrides(Provider::Claude) {
            let value = if name.starts_with("CLAUDE_CODE_USE_") {
                "1"
            } else {
                "fake-value"
            };
            let (copy, left_out) =
                added(&format!(r#"{{"env":{{"{name}":"{value}","KEPT":"yes"}}}}"#));
            assert_eq!(copy["env"], serde_json::json!({"KEPT": "yes"}), "{name}");
            assert_eq!(left_out, [*name]);
        }
        let (copy, left_out) = added(r#"{"apiKeyHelper":"/fake/helper","model":"opus"}"#);
        assert!(copy.get(KEY_HELPER).is_none());
        assert_eq!(copy["model"], "opus");
        assert_eq!(left_out, [KEY_HELPER]);
    }

    #[test]
    fn a_new_account_keeps_every_other_setting() {
        let (copy, left_out) = added(
            r#"{
                "apiKeyHelper": "/fake/helper",
                "env": {"ANTHROPIC_API_KEY": "fake-key", "EDITOR": "vi"},
                "hooks": {"PreToolUse": [{"matcher": "Bash", "hooks": [{"type": "command", "command": "first"}, {"type": "command", "command": "second"}]}]},
                "permissions": {"allow": ["Read", "Bash(ls:*)"], "deny": ["WebFetch"]},
                "statusLine": {"type": "command", "command": "status"}
            }"#,
        );
        assert_eq!(left_out, ["ANTHROPIC_API_KEY", KEY_HELPER]);
        assert_eq!(copy["env"], serde_json::json!({"EDITOR": "vi"}));
        assert_eq!(
            copy["permissions"],
            serde_json::json!({"allow": ["Read", "Bash(ls:*)"], "deny": ["WebFetch"]})
        );
        assert_eq!(copy["statusLine"]["command"], "status");
        // A daemon adds its own hook, to another event.
        let hooks = copy["hooks"]["PreToolUse"][0]["hooks"].as_array().unwrap();
        assert_eq!(hooks[0]["command"], "first");
        assert_eq!(hooks[1]["command"], "second");
    }

    #[test]
    fn a_gateway_goes_with_its_key_and_stays_without_one() {
        let (copy, left_out) = added(
            r#"{"env":{"ANTHROPIC_AUTH_TOKEN":"fake","ANTHROPIC_BASE_URL":"https://gateway.invalid","ANTHROPIC_CUSTOM_HEADERS":"X-Fake: 1"}}"#,
        );
        assert_eq!(copy["env"], serde_json::json!({}));
        assert_eq!(
            left_out,
            [
                "ANTHROPIC_AUTH_TOKEN",
                "ANTHROPIC_BASE_URL",
                "ANTHROPIC_CUSTOM_HEADERS"
            ]
        );
        let (copy, left_out) = added(r#"{"env":{"ANTHROPIC_BASE_URL":"https://proxy.invalid"}}"#);
        assert_eq!(copy["env"]["ANTHROPIC_BASE_URL"], "https://proxy.invalid");
        assert!(left_out.is_empty());
    }

    #[test]
    fn settings_without_a_credential_are_copied_as_they_are() {
        for settings in [
            "",
            " \n",
            "{ \"model\":\n\"opus\" }",
            "\u{feff}{}",
            r#"{"apiKeyHelper":" ","env":{"ANTHROPIC_API_KEY":"","ANTHROPIC_AUTH_TOKEN":null}}"#,
            r#"{"env":{"CLAUDE_CODE_USE_BEDROCK":"0","CLAUDE_CODE_USE_VERTEX":false}}"#,
        ] {
            assert_eq!(
                for_new_account(settings.as_bytes().to_vec()).unwrap(),
                settings.as_bytes()
            );
        }
    }

    #[test]
    fn settings_that_cannot_be_read_are_refused_without_quoting_them() {
        let (_directory, system, homes) = homes();
        fs::write(
            system.join(FILE),
            r#"{"env":{"ANTHROPIC_API_KEY":"fake-key""#,
        )
        .unwrap();
        let error = homes
            .create(Provider::Claude, Some(&system))
            .unwrap_err()
            .to_string();
        assert!(error.contains("settings.json is not valid JSON"), "{error}");
        assert!(!error.contains("fake-key"), "{error}");
    }
}
