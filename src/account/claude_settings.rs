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
/// The variable holding a plan's own long-lived token.
pub(crate) const PLAN_TOKEN: &str = "CLAUDE_CODE_OAUTH_TOKEN";
/// The setting naming a command that prints a key.
const KEY_HELPER: &str = "apiKeyHelper";
/// The keys and tokens that can be meant for a gateway.
#[cfg(any(feature = "ui", feature = "host"))]
pub(crate) const CREDENTIALS: [&str; 3] = ["ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_API_KEY", KEY_HELPER];
/// The object of environment variables Claude Code sets for itself.
const ENVIRONMENT: &str = "env";

/// The settings that decide by themselves what Claude Code's work is charged
/// to, the one it prefers first. See docs/user-guide.md, "Account credential
/// isolation", for the source.
#[cfg(any(test, feature = "ui", feature = "host"))]
pub(super) const DECIDING: [&str; 12] = [
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "CLAUDE_CODE_USE_MANTLE",
    "CLAUDE_CODE_USE_ANTHROPIC_AWS",
    "CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_API_KEY",
    KEY_HELPER,
    PLAN_TOKEN,
    "ANTHROPIC_PROFILE",
    "ANTHROPIC_FEDERATION_RULE_ID",
];

/// Where requests go, and what goes with them. They would send the new
/// sign-in to that address.
const GATEWAY: [&str; 2] = [ADDRESS, HEADERS];
pub(crate) const ADDRESS: &str = "ANTHROPIC_BASE_URL";
pub(crate) const HEADERS: &str = "ANTHROPIC_CUSTOM_HEADERS";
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
/// The headers that say who asks, and so who pays. Any other one a gateway
/// may want goes along with the account's own sign-in.
#[cfg(any(test, feature = "ui", feature = "host"))]
const CREDENTIAL_HEADERS: [&str; 3] = ["authorization", "x-api-key", "proxy-authorization"];
/// The settings that leave open who is charged: they have requests, or the
/// sign-in itself, go through another address, or can put another credential
/// on them. `forceLoginMethod` isn't one: it moves nothing, and which sign-in
/// it led to is for the check of the account to say.
const REDIRECTS: [&str; 4] = [ADDRESS, LOGIN_GATEWAY, HEADERS_HELPER, HEADERS];
/// The variable that names the folder of profiles. The one active in there can
/// come before the account's sign-in.
#[cfg(any(feature = "ui", feature = "host"))]
pub(crate) const PROFILES: &str = "ANTHROPIC_CONFIG_DIR";
// The names here, and those in `credential_overrides`, are all that the
// documentation of Claude Code gave for who pays and where requests go, as of
// 2.1.317: code.claude.com/docs/en/env-vars, and "Authentication and
// providers" in code.claude.com/docs/en/settings-reference. Names that only
// choose a region or service tier, or prove who the computer is to a
// federation rule, aren't among them.
/// The settings naming a command that signs in to a cloud provider.
const CLOUD_SIGN_INS: [&str; 3] = ["awsAuthRefresh", "awsCredentialExport", "gcpAuthRefresh"];
/// The variables that say where a cloud provider's requests go.
#[cfg(any(feature = "ui", feature = "host"))]
const CLOUD_ADDRESSES: [&str; 7] = [
    "ANTHROPIC_BEDROCK_BASE_URL",
    "ANTHROPIC_BEDROCK_MANTLE_BASE_URL",
    "ANTHROPIC_AWS_BASE_URL",
    "ANTHROPIC_GOOGLE_CLOUD_BASE_URL",
    "ANTHROPIC_VERTEX_BASE_URL",
    "ANTHROPIC_FOUNDRY_BASE_URL",
    FOUNDRY_RESOURCE,
];
/// The variable that names the server of a Foundry account by its first part.
#[cfg(any(feature = "ui", feature = "host"))]
const FOUNDRY_RESOURCE: &str = "ANTHROPIC_FOUNDRY_RESOURCE";
/// The variables that say who pays a cloud provider, or that a gateway signs
/// in to it, among those that only Claude Code reads. The cloud's own, such as
/// an AWS profile or access key, are for the project's tools too.
#[cfg(any(feature = "ui", feature = "host"))]
const CLOUD_PAYERS: [&str; 15] = [
    "AWS_BEARER_TOKEN_BEDROCK",
    "ANTHROPIC_AWS_API_KEY",
    "ANTHROPIC_AWS_WORKSPACE_ID",
    "ANTHROPIC_VERTEX_PROJECT_ID",
    "ANTHROPIC_GOOGLE_CLOUD_PROJECT",
    "ANTHROPIC_GOOGLE_CLOUD_WORKSPACE_ID",
    "ANTHROPIC_WORKSPACE_ID",
    "ANTHROPIC_FOUNDRY_AUTH_TOKEN",
    "ANTHROPIC_FOUNDRY_API_KEY",
    "CLAUDE_CODE_SKIP_BEDROCK_AUTH",
    "CLAUDE_CODE_SKIP_MANTLE_AUTH",
    "CLAUDE_CODE_SKIP_ANTHROPIC_AWS_AUTH",
    "CLAUDE_CODE_SKIP_VERTEX_AUTH",
    "CLAUDE_CODE_SKIP_ANTHROPIC_GOOGLE_CLOUD_AUTH",
    "CLAUDE_CODE_SKIP_FOUNDRY_AUTH",
];
/// The setting that names the model.
pub(crate) const MODEL: &str = "model";
/// The settings that name a model. A cloud provider or gateway has names of
/// its own, which mean nothing to a plan.
pub(crate) const MODELS: [&str; 10] = [
    MODEL,
    "ANTHROPIC_MODEL",
    "ANTHROPIC_DEFAULT_MODEL",
    "ANTHROPIC_SMALL_FAST_MODEL",
    "ANTHROPIC_DEFAULT_OPUS_MODEL",
    "ANTHROPIC_DEFAULT_SONNET_MODEL",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL",
    "ANTHROPIC_DEFAULT_FABLE_MODEL",
    "ANTHROPIC_CUSTOM_MODEL_OPTION",
    "CLAUDE_CODE_SUBAGENT_MODEL",
];
/// Those of [`MODELS`] that an environment can set.
#[cfg(any(feature = "ui", feature = "host"))]
pub(super) fn model_variables() -> impl Iterator<Item = &'static str> {
    MODELS.into_iter().filter(|name| !TOP_LEVEL.contains(name))
}

/// Claude Code's own names for a model, which mean one everywhere.
const MODEL_ALIASES: [&str; 8] = [
    "default", "best", "inherit", "fable", "opus", "opusplan", "sonnet", "haiku",
];
/// The names above that are settings themselves. The others are variables in
/// [`ENVIRONMENT`].
const TOP_LEVEL: [&str; 9] = [
    KEY_HELPER,
    HEADERS_HELPER,
    CLOUD_SIGN_INS[0],
    CLOUD_SIGN_INS[1],
    CLOUD_SIGN_INS[2],
    LOGIN_METHOD,
    LOGIN_ORGANIZATION,
    LOGIN_GATEWAY,
    MODEL,
];

/// The settings in `bytes`, or `None` when they aren't a JSON object. An
/// empty file sets nothing.
pub(crate) fn parse(bytes: &[u8]) -> Option<Map<String, Value>> {
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Some(Map::new());
    }
    serde_json::from_slice(bytes).ok()
}

/// What `settings` give `name`, even where that is nothing to act on.
pub(crate) fn value<'a>(settings: &'a Map<String, Value>, name: &str) -> Option<&'a Value> {
    if TOP_LEVEL.contains(&name) {
        settings.get(name)
    } else {
        settings.get(ENVIRONMENT)?.get(name)
    }
}

/// Whether `settings` gives `name` a value Claude Code would act on. An empty
/// one is no key, and a cloud provider's switch can be turned off.
pub(crate) fn is_set(settings: &Map<String, Value>, name: &str) -> bool {
    let text = match value(settings, name) {
        Some(Value::String(text)) => Cow::Borrowed(text.as_str()),
        Some(Value::Number(number)) => Cow::Owned(number.to_string()),
        Some(Value::Bool(on)) => Cow::Borrowed(if *on { "true" } else { "false" }),
        Some(Value::Null | Value::Array(_) | Value::Object(_)) | None => return false,
    };
    takes_effect(name, &text)
}

/// Whether Claude Code acts on the variable `name` having the value `text`.
pub(super) fn takes_effect(name: &str, text: &str) -> bool {
    let text = text.trim();
    // Claude's own address is no gateway.
    #[cfg(any(feature = "ui", feature = "host"))]
    if name == ADDRESS
        && text
            .trim_end_matches('/')
            .eq_ignore_ascii_case(super::probe::CLAUDE_ADDRESS)
    {
        return false;
    }
    if name.starts_with("CLAUDE_CODE_USE_") {
        ["1", "true", "yes", "on"]
            .iter()
            .any(|on| text.eq_ignore_ascii_case(on))
    } else if name == LOGIN_METHOD {
        !text.is_empty() && text != PLAN_LOGIN
    } else if MODELS.contains(&name) {
        // An alias can come with a context size, as in `opus[1m]`.
        let model = text.split_once('[').map_or(text, |(model, _)| model);
        !model.is_empty()
            && !MODEL_ALIASES
                .iter()
                .any(|alias| model.eq_ignore_ascii_case(alias))
    } else {
        !text.is_empty()
    }
}

/// The settings that say who pays for a chat and where its requests go, and
/// count for one that is already signed in.
#[cfg(any(feature = "ui", feature = "host"))]
pub(crate) fn payer_names() -> impl Iterator<Item = &'static str> {
    credential_overrides(Provider::Claude)
        .iter()
        .copied()
        // A provider that Claude Code only takes from its settings.
        .chain(["CLAUDE_CODE_USE_GATEWAY", KEY_HELPER])
        .chain(GATEWAY)
        .chain([HEADERS_HELPER, PROFILES])
        .chain(CLOUD_PAYERS)
        .chain(CLOUD_ADDRESSES)
        .chain(CLOUD_SIGN_INS)
}

/// Whether `name` is one of [`payer_names`] that says nothing of who pays
/// until a cloud provider [is on](turns_on_a_cloud).
#[cfg(any(feature = "ui", feature = "host"))]
pub(crate) fn needs_a_cloud(name: &str) -> bool {
    CLOUD_PAYERS.contains(&name)
        || CLOUD_ADDRESSES.contains(&name)
        || CLOUD_SIGN_INS.contains(&name)
}

/// Whether `settings` have a cloud provider do the work, or a profile or
/// federation rule sign in, which may name a workspace too.
#[cfg(any(feature = "ui", feature = "host"))]
pub(crate) fn turns_on_a_cloud(settings: &Map<String, Value>) -> bool {
    credential_overrides(Provider::Claude).iter().any(|name| {
        (name.starts_with("CLAUDE_CODE_USE_")
            || matches!(*name, "ANTHROPIC_PROFILE" | "ANTHROPIC_FEDERATION_RULE_ID"))
            && is_set(settings, name)
    })
}

/// The address `settings` give by `name`, where that is one that says where
/// requests go. It may hold a password.
#[cfg(any(feature = "ui", feature = "host"))]
pub(crate) fn address(settings: &Map<String, Value>, name: &str) -> Option<String> {
    let address = value(settings, name)?.as_str()?.trim();
    if name == FOUNDRY_RESOURCE {
        Some(format!("https://{address}.services.ai.azure.com"))
    } else {
        (name == ADDRESS || CLOUD_ADDRESSES.contains(&name)).then(|| address.to_owned())
    }
}

/// Has `settings` give `name` this `value`.
#[cfg(any(feature = "ui", feature = "host"))]
pub(crate) fn put(settings: &mut Map<String, Value>, name: &str, value: Value) {
    if TOP_LEVEL.contains(&name) {
        settings.insert(name.to_owned(), value);
    } else if let Value::Object(environment) = settings
        .entry(ENVIRONMENT)
        .or_insert_with(|| Map::new().into())
    {
        environment.insert(name.to_owned(), value);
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

/// Whether the custom headers `settings` set carry a credential.
#[cfg(any(test, feature = "ui", feature = "host"))]
pub(crate) fn sends_a_credential(settings: &Map<String, Value>) -> bool {
    settings
        .get(ENVIRONMENT)
        .and_then(|environment| environment.get(HEADERS)?.as_str())
        .is_some_and(carry_a_credential)
}

/// Whether the custom headers `settings` set take the place of the account's
/// own sign-in. Claude Code sends that beside any other header, as measured
/// with 2.1.317.
#[cfg(any(feature = "ui", feature = "host"))]
pub(crate) fn replaces_the_sign_in(settings: &Map<String, Value>) -> bool {
    value(settings, HEADERS)
        .and_then(Value::as_str)
        .is_some_and(|headers| carry(headers, &["authorization"]))
}

/// Whether custom `headers`, lines of a name and a value, carry a credential.
#[cfg(any(test, feature = "ui", feature = "host"))]
pub(super) fn carry_a_credential(headers: &str) -> bool {
    carry(headers, &CREDENTIAL_HEADERS)
}

/// Whether custom `headers` give one of these `names` a value.
#[cfg(any(test, feature = "ui", feature = "host"))]
fn carry(headers: &str, names: &[&str]) -> bool {
    headers.lines().any(|header| {
        header.split_once(':').is_some_and(|(name, value)| {
            !value.trim().is_empty()
                && names
                    .iter()
                    .any(|credential| name.trim().eq_ignore_ascii_case(credential))
        })
    })
}

/// The setting by which `home`'s own settings charge its work to something
/// other than the login stored there, or else the one that [leaves that
/// open](redirects). A plan's own token sent elsewhere leaves it open too. An
/// error when they can't be read, which says nothing either way: what else is
/// known of the account stands. Reads the file, so never on the interface
/// thread.
#[cfg(any(test, feature = "ui", feature = "host"))]
pub(super) fn deciding(home: &Path) -> io::Result<Option<&'static str>> {
    let Some(bytes) = read_configuration(&home.join(FILE))? else {
        return Ok(None);
    };
    // Nothing of the file goes into the message: it may hold a key.
    let settings = parse(&bytes).ok_or(io::ErrorKind::InvalidData)?;
    let charged = DECIDING.into_iter().find(|name| is_set(&settings, name));
    if let Some(name) = charged.filter(|name| *name != PLAN_TOKEN) {
        return Ok(Some(name));
    }
    Ok(REDIRECTS
        .into_iter()
        .find(|name| leads_elsewhere(&settings, name))
        .or(charged))
}

/// What an account's own settings say for themselves, whatever the
/// environment sets.
#[cfg(any(feature = "ui", feature = "host"))]
#[derive(Debug, Default)]
pub(super) struct Own {
    /// They name an address, be it Claude's own, or a cloud provider, so an
    /// address from the environment has no effect.
    pub(super) placed: bool,
    /// They send requests to a gateway or cloud provider.
    pub(super) route: bool,
    /// The credential they set, or the headers that carry one.
    pub(super) credential: Option<&'static str>,
}

/// What `home`'s own settings say. Nothing where they can't be read.
#[cfg(any(feature = "ui", feature = "host"))]
pub(super) fn own(home: &Path) -> Own {
    let Some(settings) = read(home) else {
        return Own::default();
    };
    let set = |name: &&str| is_set(&settings, name);
    let (clouds, credentials): (Vec<_>, Vec<_>) = DECIDING
        .into_iter()
        .filter(set)
        .partition(|name| super::shell_route::is_route(name));
    Own {
        placed: !clouds.is_empty()
            || value(&settings, ADDRESS)
                .and_then(Value::as_str)
                .is_some_and(|address| !address.trim().is_empty()),
        route: !clouds.is_empty() || is_set(&settings, ADDRESS),
        credential: credentials
            .first()
            .copied()
            .or_else(|| sends_a_credential(&settings).then_some(HEADERS)),
    }
}

/// Whether `settings` sends requests elsewhere, or another credential with
/// them, by `name`, one of [`REDIRECTS`].
#[cfg(any(test, feature = "ui", feature = "host"))]
fn leads_elsewhere(settings: &Map<String, Value>, name: &str) -> bool {
    if name == HEADERS {
        sends_a_credential(settings)
    } else {
        is_set(settings, name)
    }
}

/// Whether `setting` is one of Claude's that leave open who is charged, as
/// [`deciding`] names them.
pub fn redirects(setting: &str) -> bool {
    REDIRECTS.contains(&setting)
}

/// What an account whose settings set `setting` says of itself, in place of
/// its usage where that no longer applies.
pub fn label(setting: &str) -> &'static str {
    if [
        PLAN_TOKEN,
        "ANTHROPIC_PROFILE",
        "ANTHROPIC_FEDERATION_RULE_ID",
    ]
    .contains(&setting)
    {
        "Uses another sign-in"
    } else if [HEADERS_HELPER, HEADERS].contains(&setting) {
        "Sends its own headers"
    } else if redirects(setting) {
        "Uses another address"
    } else if setting.starts_with("CLAUDE_CODE_USE_") {
        "Uses a cloud provider"
    } else {
        "Uses an API key"
    }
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
    fn the_setting_claude_prefers_is_the_one_charged() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path();
        let charged = |settings: &str| {
            fs::write(home.join(FILE), settings).unwrap();
            deciding(home).unwrap()
        };
        assert_eq!(deciding(home).unwrap(), None, "no settings at all");
        assert_eq!(
            charged(r#"{"apiKeyHelper":"/fake","env":{"CLAUDE_CODE_OAUTH_TOKEN":"fake"}}"#),
            Some(KEY_HELPER)
        );
        assert_eq!(
            charged(r#"{"apiKeyHelper":"/fake","env":{"ANTHROPIC_API_KEY":"fake"}}"#),
            Some("ANTHROPIC_API_KEY")
        );
        assert_eq!(
            charged(r#"{"env":{"CLAUDE_CODE_USE_VERTEX":"1","ANTHROPIC_AUTH_TOKEN":"fake"}}"#),
            Some("CLAUDE_CODE_USE_VERTEX")
        );
        assert_eq!(label("CLAUDE_CODE_USE_VERTEX"), "Uses a cloud provider");
        assert_eq!(label(KEY_HELPER), "Uses an API key");
        for other in [PLAN_TOKEN, "ANTHROPIC_PROFILE"] {
            assert_eq!(label(other), "Uses another sign-in");
        }
        // None of these decides anything by itself.
        for settings in [
            r#"{"env":{"ANTHROPIC_API_KEY":""}}"#,
            r#"{"env":{"ANTHROPIC_BASE_URL":""}}"#,
            r#"{"env":{"ANTHROPIC_CUSTOM_HEADERS":"X-Trace: fake\nAuthorization:"}}"#,
            r#"{"forceLoginMethod":"console","forceLoginOrgUUID":"fake"}"#,
            r#"{"env":{"ANTHROPIC_ORGANIZATION_ID":"fake"}}"#,
        ] {
            assert_eq!(charged(settings), None, "{settings}");
        }
        // What can't be read doesn't say that there is no key.
        fs::write(home.join(FILE), r#"{"env":{"ANTHROPIC_API_KEY":"fake-key""#).unwrap();
        let error = deciding(home).unwrap_err().to_string();
        assert!(!error.contains("fake-key"), "{error}");
        fs::remove_file(home.join(FILE)).unwrap();
        fs::create_dir(home.join(FILE)).unwrap();
        assert!(deciding(home).is_err(), "not a regular file");
    }

    #[test]
    fn a_setting_that_leaves_open_who_pays_is_named_after_one_that_does_not() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path();
        let named = |settings: &str| {
            fs::write(home.join(FILE), settings).unwrap();
            deciding(home).unwrap()
        };
        for (settings, setting, says) in [
            (
                r#"{"env":{"ANTHROPIC_BASE_URL":"https://gateway.invalid"}}"#,
                ADDRESS,
                "Uses another address",
            ),
            (
                r#"{"forceLoginGatewayUrl":"https://gateway.invalid"}"#,
                LOGIN_GATEWAY,
                "Uses another address",
            ),
            (
                r#"{"customHeadersHelper":"/fake/headers"}"#,
                HEADERS_HELPER,
                "Sends its own headers",
            ),
            (
                r#"{"env":{"ANTHROPIC_CUSTOM_HEADERS":"X-Trace: fake\nx-api-key: fake"}}"#,
                HEADERS,
                "Sends its own headers",
            ),
            (
                r#"{"env":{"CLAUDE_CODE_OAUTH_TOKEN":"fake","ANTHROPIC_BASE_URL":"https://gateway.invalid"}}"#,
                ADDRESS,
                "Uses another address",
            ),
        ] {
            assert_eq!(named(settings), Some(setting), "{settings}");
            assert!(redirects(setting));
            assert_eq!(label(setting), says);
        }
        // With a key of its own, the gateway charges that.
        let setting = named(
            r#"{"env":{"ANTHROPIC_AUTH_TOKEN":"fake","ANTHROPIC_BASE_URL":"https://gateway.invalid"}}"#,
        );
        assert_eq!(setting, Some("ANTHROPIC_AUTH_TOKEN"));
        assert!(setting.is_some_and(|setting| !redirects(setting)));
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
