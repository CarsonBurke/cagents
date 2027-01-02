//! Who is signed in, for the providers whose probe doesn't say: asked of each
//! one's own client.
//!
//! `agy login --status` and Muse's server name the address, and `opencode
//! auth list` the services that OpenCode is signed in to. The answer only
//! names the account. Whether its sign-in works is for the probe to say, so a
//! client that can't be asked, fails or answers in some other way changes
//! nothing: the account keeps the name it has.
//!
//! Muse and OpenCode answer from what they keep. Antigravity renews its
//! sign-in with Google to answer, so it is only asked when the answer is
//! wanted (see [`asks_antigravity`]).
use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex, PoisonError},
    time::Duration,
};

use serde_json::{Value, json};
use tokio::{process::Command, time::Instant};

use super::{
    AccountAdmission, Identity, Probed, Session, UsageStatus, after_close, codex_response,
    run_and_read,
};
use crate::{
    account::{Account, SignInName, cache::Cache, login_activity::ProcessKind},
    agent::Provider,
};

/// How long a client has to answer.
const TIMEOUT: Duration = Duration::from_secs(5);
/// What a check keeps of its time to return what it found before the answer.
const GRACE: Duration = Duration::from_secs(1);
/// How often Antigravity is asked before its silence is taken for an answer.
const TRIES: u8 = 3;

/// What a client said of who is signed in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Reading {
    Named(SignInName),
    /// Someone is, whom it has no name for, as with an API key.
    Unnamed,
    /// It didn't say, or wasn't asked.
    Unknown,
}

/// What earlier checks found for an account.
#[derive(Default)]
pub(super) struct Earlier {
    name: Option<SignInName>,
    signed_out: bool,
    /// When they last found it.
    pub observed_at: Option<u64>,
}

impl Earlier {
    /// What the shared record has under an account's key.
    pub async fn read(cache: Option<(&Cache, &str)>) -> Self {
        let Some((cache, key)) = cache else {
            return Self::default();
        };
        let (cache, key) = (cache.clone(), key.to_owned());
        tokio::task::spawn_blocking(move || cache.load(super::now_ms()).remove(&key))
            .await
            .ok()
            .flatten()
            .map(|entry| Self {
                signed_out: entry.snapshot.status == UsageStatus::NeedsLogin,
                observed_at: Some(entry.snapshot.observed_at),
                name: entry.identity.and_then(|identity| identity.sign_in_name),
            })
            .unwrap_or_default()
    }
}

/// Names the login that `probed` answered for. A signed-out account goes on
/// by the name it had.
pub(super) fn name(mut probed: Probed, reading: Reading, earlier: Earlier) -> Probed {
    let signed_out = probed.snapshot.status == UsageStatus::NeedsLogin;
    let name = match reading {
        Reading::Named(name) => Some(name),
        // It may be somebody other than last time.
        Reading::Unnamed if !signed_out => None,
        Reading::Unnamed | Reading::Unknown => earlier.name,
    };
    if name.is_some() || probed.identity.is_some() {
        probed
            .identity
            .get_or_insert_with(Identity::default)
            .sign_in_name = name;
    }
    probed
}

/// What this process has asked Antigravity of one account since somebody
/// last signed in to it.
#[derive(Default)]
struct Asked {
    signed_in: bool,
    /// How often it didn't say.
    tries: u8,
    /// What it said, until the next sign-in.
    answer: Option<Reading>,
    /// The record, by its time, that was there when it was last asked.
    record: Option<u64>,
}

impl Asked {
    /// Whether to ask now, should the check find the account signed in.
    /// `earlier` takes the name of an answer that the record went without.
    fn due(&mut self, earlier: &mut Earlier) -> bool {
        let same_record = earlier.observed_at.is_some() && earlier.observed_at == self.record;
        // To be signed in again, somebody has to sign in. A check that
        // doesn't get to replace the record finds it signed out once more.
        if earlier.signed_out && !same_record {
            *self = Self::after_sign_in();
        }
        match &self.answer {
            // An older cagents that shares the record leaves the name out.
            Some(Reading::Named(name)) if same_record || earlier.name.is_none() => {
                earlier.name = Some(name.clone());
            }
            Some(Reading::Unnamed) if same_record => earlier.name = None,
            _ => {}
        }
        self.answer.is_none() && self.tries < TRIES && (self.signed_in || earlier.name.is_none())
    }

    fn after_sign_in() -> Self {
        Self {
            signed_in: true,
            ..Self::default()
        }
    }

    fn answered(&mut self, reading: &Reading, record: Option<u64>) {
        self.record = record;
        match reading {
            Reading::Unknown => self.tries += 1,
            Reading::Named(_) | Reading::Unnamed => self.answer = Some(reading.clone()),
        }
    }
}

static ASKED: LazyLock<Mutex<HashMap<String, Asked>>> = LazyLock::new(Mutex::default);

fn asked<T>(key: &str, act: impl FnOnce(&mut Asked) -> T) -> T {
    let mut asked = ASKED.lock().unwrap_or_else(PoisonError::into_inner);
    act(asked.entry(key.to_owned()).or_default())
}

/// Somebody signed in to `account`, maybe somebody else.
pub(super) fn signed_in(account: &Account) {
    if account.provider == Provider::Antigravity
        && let Some(key) = account.cache_key()
    {
        asked(&key, |asked| *asked = Asked::after_sign_in());
    }
}

/// Whether a check that finds the account under `key` signed in asks
/// Antigravity whose sign-in it is: after someone signed in, and while the
/// account has no name. It is not asked with every check, which would renew
/// the sign-in each time beside the sessions that use it.
pub(super) fn asks_antigravity(key: &str, earlier: &mut Earlier) -> bool {
    asked(key, |asked| asked.due(earlier))
}

/// Whose sign-in Antigravity of `version` uses, by `command`, its CLI for the
/// account under `key`, whose record is of `observed_at`.
pub(super) async fn antigravity(
    mut command: Command,
    version: Option<&str>,
    (key, observed_at): (&str, Option<u64>),
    deadline: Instant,
) -> Reading {
    // An older one could start a sign-in.
    if !version.is_some_and(crate::agent::antigravity::reports_sign_in) {
        return Reading::Unknown;
    }
    command
        .args(["login", "--status"])
        .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true");
    super::scrub(&mut command, super::SHELL_SCRUBBED_ENVIRONMENT);
    let reading = printed(command, deadline, antigravity_status).await;
    asked(key, |asked| asked.answered(&reading, observed_at));
    reading
}

/// What OpenCode is signed in to, by `command`, its CLI.
pub(super) async fn opencode(mut command: Command, deadline: Instant) -> Reading {
    command.args(["auth", "list"]);
    printed(command, deadline, opencode_logins).await
}

/// Whose sign-in Muse uses, by `command`, its CLI. The method is one that
/// Muse calls experimental, and a server without it refuses.
pub(super) async fn muse(mut command: Command, deadline: Instant) -> Reading {
    command.args(["serve", "--no-session-log"]);
    let asked = async {
        let mut session = Session::spawn(command).await?;
        let account = muse_account(&mut session).await;
        after_close(account, session.close()).await
    };
    match tokio::time::timeout_at(limit(deadline), asked).await {
        Ok(Ok(account)) => muse_login(&account),
        _ => Reading::Unknown,
    }
}

async fn muse_account(session: &mut Session) -> Result<Value, String> {
    let refused = |_| "Muse didn't say who is signed in".to_owned();
    session
        .send(
            &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
                "clientInfo": {"name": "cagents", "version": env!("CARGO_PKG_VERSION")},
                "capabilities": {"experimentalApi": true},
            }}),
        )
        .await?;
    codex_response(session, 1).await?.map_err(refused)?;
    session
        .send(&json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}))
        .await?;
    session
        .send(&json!({"jsonrpc": "2.0", "id": 2, "method": "account/read", "params": {}}))
        .await?;
    codex_response(session, 2).await?.map_err(refused)
}

/// Checked against Muse 1.5.5. The label is an address for a login alone: of
/// a key, it says where it is kept.
fn muse_login(account: &Value) -> Reading {
    match account["state"].as_str() {
        Some("accountLogin") => account["label"]
            .as_str()
            .and_then(address)
            .map_or(Reading::Unnamed, Reading::Named),
        Some("apiKey" | "envKey") => Reading::Unnamed,
        _ => Reading::Unknown,
    }
}

/// When a client asked now has to have answered, in a check that is to be done
/// by `deadline`.
fn limit(deadline: Instant) -> Instant {
    let now = Instant::now();
    (now + TIMEOUT).min(deadline.checked_sub(GRACE).unwrap_or(now))
}

/// What `read` makes of all that `command` prints.
async fn printed(command: Command, deadline: Instant, read: fn(&str) -> Reading) -> Reading {
    let output = run_and_read(
        command,
        AccountAdmission::Launch,
        Some(ProcessKind::LoginStatus),
        |output| Ok(std::str::from_utf8(output).map_or(Reading::Unknown, read)),
    );
    match tokio::time::timeout_at(limit(deadline), output).await {
        Ok(Ok(reading)) => reading,
        _ => Reading::Unknown,
    }
}

/// Antigravity 1.6.7 prints "Signed in as me@example.com (Google OAuth).", or
/// "Signed in (Google OAuth)." where it couldn't learn the address. Signed
/// out, or unable to reach Google, it only complains.
fn antigravity_status(output: &str) -> Reading {
    let Some(login) = output
        .lines()
        .find_map(|line| line.trim().strip_prefix("Signed in"))
    else {
        return Reading::Unknown;
    };
    if let Some(who) = login.strip_prefix(" as ") {
        let who = who.split(" (").next().unwrap_or_default();
        return address(who.trim_end_matches('.')).map_or(Reading::Unknown, Reading::Named);
    }
    if login == "." || login.starts_with(" (") {
        Reading::Unnamed
    } else {
        Reading::Unknown
    }
}

/// The logins among what OpenCode 1.17 lists. Each is a line with a bullet,
/// the service's name, and dimmed after it the kind of sign-in. A last line
/// counts them. The keys its environment holds follow in a list of their own.
fn opencode_logins(output: &str) -> Reading {
    const DIM: &str = "\u{1b}[90m";
    let mut lines = output
        .lines()
        .skip_while(|line| !line.contains("Credentials"))
        .skip(1);
    let mut services = Vec::new();
    for line in &mut lines {
        if let Some((_, login)) = line.split_once('●') {
            let service = match login.split_once(DIM) {
                Some((service, _)) => service,
                None => login.trim_end().rsplit_once(' ').unwrap_or((login, "")).0,
            };
            let Some(service) = shown(service) else {
                return Reading::Unknown;
            };
            services.push(service.to_owned());
        } else if let Some((_, total)) = line.split_once('└') {
            let total = total.split_whitespace().next();
            return match total.and_then(|total| total.parse::<usize>().ok()) {
                Some(0) if services.is_empty() => Reading::Unnamed,
                Some(total) if total == services.len() => {
                    Reading::Named(SignInName::Services(services))
                }
                _ => Reading::Unknown,
            };
        }
    }
    Reading::Unknown
}

fn address(value: &str) -> Option<SignInName> {
    let value = shown(value)?;
    let (name, domain) = value.rsplit_once('@')?;
    let address = !name.is_empty() && !domain.is_empty() && !value.contains(char::is_whitespace);
    address.then(|| SignInName::Address(value.to_owned()))
}

/// `value` if it is fit to be shown as a name: on one line, and no longer
/// than the longest address mail can be sent to.
fn shown(value: &str) -> Option<&str> {
    let value = value.trim();
    (!value.is_empty() && value.len() <= 254 && !value.contains(char::is_control)).then_some(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::UsageSnapshot;

    fn named(address: &str) -> Reading {
        Reading::Named(SignInName::Address(address.into()))
    }

    #[test]
    fn antigravity_names_an_address_or_says_it_has_none() {
        for (printed, reading) in [
            (
                "Signed in as me@example.test (Google OAuth).\n",
                named("me@example.test"),
            ),
            ("Signed in as me@example.test.\n", named("me@example.test")),
            (
                "A new version is available.\nSigned in as me@example.test (Google OAuth).\n",
                named("me@example.test"),
            ),
            ("Signed in (Google OAuth).\n", Reading::Unnamed),
            ("Signed in.\n", Reading::Unnamed),
            ("", Reading::Unknown),
            ("Signed in as nobody (Google OAuth).", Reading::Unknown),
            (
                "Signed in as me@example.test\u{1b}[0m (Google OAuth).",
                Reading::Unknown,
            ),
            ("Signed into another service", Reading::Unknown),
            ("Not signed in", Reading::Unknown),
            ("{\"status\":\"me@example.test\"}", Reading::Unknown),
        ] {
            assert_eq!(antigravity_status(printed), reading, "{printed}");
        }
    }

    #[test]
    fn muse_names_a_login_and_not_a_key() {
        for (account, reading) in [
            (
                json!({"state": "accountLogin", "label": "me@example.test"}),
                named("me@example.test"),
            ),
            (
                json!({"state": "accountLogin", "label": "Made Up"}),
                Reading::Unnamed,
            ),
            (json!({"state": "accountLogin"}), Reading::Unnamed),
            (
                json!({"state": "apiKey", "label": "stored key"}),
                Reading::Unnamed,
            ),
            (
                json!({"state": "envKey", "label": "me@example.test"}),
                Reading::Unnamed,
            ),
            (json!({"state": "loggedOut"}), Reading::Unknown),
            (
                json!({"state": "unheard of", "label": "me@example.test"}),
                Reading::Unknown,
            ),
            (Value::Null, Reading::Unknown),
        ] {
            assert_eq!(muse_login(&account), reading, "{account}");
        }
    }

    /// As OpenCode 1.17.13 prints it.
    const OPENCODE: &str = "\u{1b}[0m\n\
        ┌  Credentials \u{1b}[90m~/.local/share/opencode/record\n│\n\
        ●  OpenAI \u{1b}[90moauth\n│\n\
        ●  GitHub Copilot \u{1b}[90moauth\n│\n\
        ●  https://ai.example.test \u{1b}[90mwellknown\n│\n\
        └  3 credentials\n\n\
        ┌  Environment\n│\n\
        ●  Anthropic \u{1b}[90mANTHROPIC_API_KEY\n│\n\
        └  1 environment variable\n";

    #[test]
    fn opencode_names_what_it_is_signed_in_to_and_not_its_environment() {
        let services = Reading::Named(SignInName::Services(
            ["OpenAI", "GitHub Copilot", "https://ai.example.test"]
                .map(str::to_owned)
                .into(),
        ));
        assert_eq!(opencode_logins(OPENCODE), services);
        // Without its colours.
        let plain = OPENCODE.replace("\u{1b}[90m", "").replace("\u{1b}[0m", "");
        assert_eq!(opencode_logins(&plain), services);

        let none = "┌  Credentials ~/record\n│\n└  0 credentials\n\n┌  Environment\n│\n●  Anthropic ANTHROPIC_API_KEY\n└  1 environment variable\n";
        assert_eq!(opencode_logins(none), Reading::Unnamed);
        // No part of a list is taken for the whole.
        for cut in 0..OPENCODE.find("3 credentials").unwrap() {
            if let Some(part) = OPENCODE.get(..cut) {
                assert_eq!(opencode_logins(part), Reading::Unknown, "{cut}");
            }
        }
        let miscounted = OPENCODE.replace("3 credentials", "4 credentials");
        for other in [&miscounted, "", "OpenAI, Anthropic", "{}"] {
            assert_eq!(opencode_logins(other), Reading::Unknown, "{other}");
        }
    }

    #[test]
    fn an_account_keeps_its_name_until_its_client_gives_another() {
        let before = || SignInName::Address("before@example.test".into());
        let after = |status, reading| {
            let probed = Probed {
                identity: (status != UsageStatus::NeedsLogin).then(Identity::default),
                ..Probed::state(status, "", 1, None)
            };
            let earlier = Earlier {
                name: Some(before()),
                ..Earlier::default()
            };
            let named = name(probed, reading, earlier);
            // A name is all that it changes.
            assert_eq!(named.snapshot, UsageSnapshot::state(status, "", 1));
            named.identity.and_then(|identity| identity.sign_in_name)
        };
        let you = SignInName::Address("you@example.test".into());
        for status in [UsageStatus::Ok, UsageStatus::NeedsLogin] {
            assert_eq!(after(status, Reading::Unknown), Some(before()));
            let given = Reading::Named(you.clone());
            assert_eq!(after(status, given), Some(you.clone()));
        }
        assert_eq!(
            after(UsageStatus::NeedsLogin, Reading::Unnamed),
            Some(before())
        );
        assert_eq!(after(UsageStatus::Ok, Reading::Unnamed), None);
    }

    fn recorded(observed_at: u64, address: Option<&str>) -> Earlier {
        Earlier {
            name: address.map(|address| SignInName::Address(address.into())),
            signed_out: false,
            observed_at: Some(observed_at),
        }
    }

    #[test]
    fn antigravity_is_asked_after_a_sign_in_and_while_an_account_has_no_name() {
        let me = Some("me@example.test");
        let mut asked = Asked::default();
        assert!(!asked.due(&mut recorded(1, me)));
        assert!(asked.due(&mut recorded(1, None)));
        asked.answered(&named("me@example.test"), Some(1));
        // An older cagents has recorded the account without its name since.
        let mut earlier = recorded(2, None);
        assert!(!asked.due(&mut earlier));
        assert_eq!(earlier.name, recorded(2, me).name);

        // Somebody signed in, maybe somebody else.
        asked = Asked::after_sign_in();
        let mut tries = 0;
        while asked.due(&mut recorded(3, me)) {
            asked.answered(&Reading::Unknown, Some(3));
            tries += 1;
        }
        assert_eq!(tries, TRIES);
        assert!(!asked.due(&mut recorded(4, None)));

        // One that has no name to give is not asked for it again.
        asked = Asked::after_sign_in();
        assert!(asked.due(&mut recorded(5, None)));
        asked.answered(&Reading::Unnamed, Some(5));
        assert!(!asked.due(&mut recorded(6, None)));
    }

    /// A check that finds no limits may leave the record as it was.
    #[test]
    fn an_account_recorded_as_signed_out_is_asked_about_one_sign_in() {
        let signed_out = |observed_at| Earlier {
            signed_out: true,
            ..recorded(observed_at, Some("before@example.test"))
        };
        let mut asked = Asked::default();
        for observed_at in [1, 2] {
            let mut tries = 0;
            while asked.due(&mut signed_out(observed_at)) {
                asked.answered(&Reading::Unknown, Some(observed_at));
                tries += 1;
            }
            assert_eq!(tries, TRIES);
        }

        assert!(asked.due(&mut signed_out(3)));
        asked.answered(&named("me@example.test"), Some(3));
        let mut earlier = signed_out(3);
        assert!(!asked.due(&mut earlier));
        assert_eq!(earlier.name, recorded(3, Some("me@example.test")).name);

        assert!(asked.due(&mut signed_out(4)));
        asked.answered(&Reading::Unnamed, Some(4));
        let mut earlier = signed_out(4);
        assert!(!asked.due(&mut earlier));
        assert_eq!(earlier.name, None);
        // Another process has read the account since.
        let mut earlier = recorded(5, Some("you@example.test"));
        assert!(!asked.due(&mut earlier));
        assert_eq!(earlier.name, recorded(5, Some("you@example.test")).name);
    }
}
