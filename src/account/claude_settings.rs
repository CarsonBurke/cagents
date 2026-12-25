//! The credentials a Claude home's own `settings.json` sets.
//!
//! Claude Code prefers a key, token or cloud provider from its settings to
//! the plan the home is signed in to, so a copied setting would charge the
//! work of a new account to it without anyone choosing that. An address in the
//! settings would likewise have the new sign-in sent there. A new account's
//! copy therefore leaves all of these out, and a sign-in method or gateway the
//! settings require.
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

/// Where requests go, and what goes with them. They decide nothing about who
/// pays by themselves, but would send the new sign-in to that address.
const GATEWAY: [&str; 2] = ["ANTHROPIC_BASE_URL", "ANTHROPIC_CUSTOM_HEADERS"];
/// The setting that allows one way to sign in. The Console's, for one, is
/// charged per use.
const LOGIN_METHOD: &str = "forceLoginMethod";
/// The way that uses a plan, which the reader would choose here anyway.
const PLAN_LOGIN: &str = "claudeai";
/// The setting that has a sign-in go through a gateway.
const LOGIN_GATEWAY: &str = "forceLoginGatewayUrl";
/// The setting that allows sign-ins to one organization alone.
const LOGIN_ORGANIZATION: &str = "forceLoginOrgUUID";
/// The setting naming a command that prints headers for every request.
const HEADERS_HELPER: &str = "customHeadersHelper";
/// The names above that are settings themselves. The others are variables in
/// [`ENVIRONMENT`].
const TOP_LEVEL: [&str; 5] = [
    KEY_HELPER,
    HEADERS_HELPER,
    LOGIN_METHOD,
    LOGIN_ORGANIZATION,
    LOGIN_GATEWAY,
];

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
    let value = if TOP_LEVEL.contains(&name) {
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
    } else if name == LOGIN_METHOD {
        !text.is_empty() && text != PLAN_LOGIN
    } else {
        !text.is_empty()
    }
}

/// The names a new account's copy of `settings` goes without.
fn not_copied(settings: &Map<String, Value>) -> Vec<&'static str> {
    credential_overrides(Provider::Claude)
        .iter()
        .copied()
        .chain([KEY_HELPER])
        .chain(GATEWAY)
        .chain([
            HEADERS_HELPER,
            LOGIN_METHOD,
            LOGIN_ORGANIZATION,
            LOGIN_GATEWAY,
        ])
        .filter(|name| is_set(settings, name))
        .collect()
}

/// What a new account's `settings.json` holds, given the reader's: the same
/// bytes, unless they set any of these.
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
        if TOP_LEVEL.contains(&name) {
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
pub(super) fn left_out(system_home: &Path, home: &Path) -> Vec<&'static str> {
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
    use crate::account::home::{self, Homes};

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
        let mut copy: Value = serde_json::from_slice(&fs::read(home.join(FILE)).unwrap()).unwrap();
        // A daemon adds hooks of its own, which are no one's settings.
        if !settings.contains("hooks") {
            copy.as_object_mut().unwrap().remove("hooks");
        }
        (copy, home::left_out(Provider::Claude, Some(&system), &home))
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
    fn a_gateway_is_left_out_with_a_key_and_alone() {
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
        let (copy, left_out) = added(r#"{"customHeadersHelper":"/fake/headers","model":"opus"}"#);
        assert_eq!(copy, serde_json::json!({"model": "opus"}));
        assert_eq!(left_out, [HEADERS_HELPER]);
        let (copy, left_out) = added(r#"{"env":{"ANTHROPIC_BASE_URL":"https://proxy.invalid"}}"#);
        assert_eq!(copy["env"], serde_json::json!({}));
        assert_eq!(left_out, ["ANTHROPIC_BASE_URL"]);
    }

    #[test]
    fn a_required_sign_in_is_left_out_unless_it_uses_a_plan() {
        let (copy, left_out) = added(
            r#"{"forceLoginMethod":"console","forceLoginOrgUUID":"fake-organization","forceLoginGatewayUrl":"https://gateway.invalid","model":"opus"}"#,
        );
        assert_eq!(copy, serde_json::json!({"model": "opus"}));
        assert_eq!(left_out, [LOGIN_METHOD, LOGIN_ORGANIZATION, LOGIN_GATEWAY]);
        let (copy, left_out) = added(r#"{"forceLoginMethod":"claudeai"}"#);
        assert_eq!(copy[LOGIN_METHOD], PLAN_LOGIN);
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
        assert_eq!(home::settings_to_correct(&error), Some(FILE));
        assert!(
            !system.with_file_name("accounts").exists(),
            "no home is left"
        );
    }
}
